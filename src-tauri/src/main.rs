#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use iristty_core::diagnostics::{DiagnosticLogger, ErrorDetails, LogLevel, SupportBundleResult};
use iristty_core::logger::{
    LogSearchHit, LoggedSessionSummary, SessionLogStream, StructuredLogger,
};
use iristty_core::profiles::{
    ConnectionProfile, ConnectionProfileInput, ConnectionProfileStore, ProfileError,
};
use iristty_core::pty::{LocalPtyHandle, TerminalDimensions};
use iristty_core::serial::{
    list_available_ports, SerialConnectRequest, SerialFlowControl, SerialParity, SerialPortInfo,
    SerialSessionHandle,
};
use iristty_core::session::{SessionTransport, TransportError};
use iristty_core::ssh::{SshAuthMethod, SshConnectRequest, SshSessionHandle};
use iristty_hooks::{DefaultOssHooks, GuardrailDecision, SessionGuardrailHook};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::{Channel, InvokeBody, Request, Response};
use tauri::{AppHandle, Manager, State};
use zeroize::Zeroizing;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

type SerialPortGate = Arc<Mutex<()>>;

struct AppState {
    sessions: Mutex<HashMap<String, Arc<dyn SessionTransport>>>,
    serial_ports: Mutex<HashMap<String, SerialPortGate>>,
    guardrail_hook: Arc<dyn SessionGuardrailHook>,
    logger: Arc<StructuredLogger>,
    diagnostics: Arc<DiagnosticLogger>,
    profiles: ConnectionProfileStore,
    portable_mode: bool,
    data_dir: PathBuf,
}

fn serial_port_key(port: &str) -> String {
    let port = port.trim();
    #[cfg(target_os = "windows")]
    {
        port.strip_prefix(r"\\.\")
            .unwrap_or(port)
            .to_ascii_uppercase()
    }
    #[cfg(not(target_os = "windows"))]
    {
        port.to_string()
    }
}

fn serial_port_gate(state: &AppState, port: &str) -> Result<SerialPortGate, String> {
    let mut ports = state
        .serial_ports
        .lock()
        .map_err(|_| "serial port registry lock poisoned".to_string())?;
    Ok(Arc::clone(
        ports
            .entry(serial_port_key(port))
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    ))
}

fn shutdown_registered_session(
    state: &AppState,
    session_id: &str,
    source: &str,
    op_id: Option<&str>,
) -> Result<bool, String> {
    let handle = state
        .sessions
        .lock()
        .map_err(|_| "session map lock poisoned".to_string())?
        .get(session_id)
        .cloned();
    let Some(handle) = handle else {
        return Ok(false);
    };
    let context = json!({ "host": handle.host_label(), "source": source });
    state.diagnostics.record(
        LogLevel::Info,
        "iristty_desktop::lifecycle",
        "session.shutdown_started",
        Some(session_id),
        op_id,
        "Waiting for session workers and transport handles to close",
        None,
        context.clone(),
    );
    if let Err(err) = handle.shutdown_and_wait() {
        state.diagnostics.record(
            LogLevel::Error,
            "iristty_desktop::lifecycle",
            "session.shutdown_failed",
            Some(session_id),
            op_id,
            &err.to_string(),
            Some(ErrorDetails {
                category: "transport_close".to_string(),
                code: "SESSION_SHUTDOWN_FAILED".to_string(),
                os_code: None,
                kind: "TransportError".to_string(),
                retryable: false,
            }),
            context,
        );
        return Err(err.to_string());
    }
    state
        .sessions
        .lock()
        .map_err(|_| "session map lock poisoned".to_string())?
        .remove(session_id);
    state.diagnostics.record(
        LogLevel::Info,
        "iristty_desktop::lifecycle",
        "session.shutdown_completed",
        Some(session_id),
        op_id,
        "Session shutdown completed",
        None,
        context,
    );
    Ok(true)
}

fn shutdown_serial_session(
    state: &AppState,
    session_id: &str,
    gate: &Mutex<()>,
    source: &str,
    op_id: Option<&str>,
) -> Result<bool, String> {
    let _guard = gate
        .lock()
        .map_err(|_| "serial port lifecycle lock poisoned".to_string())?;
    shutdown_registered_session(state, session_id, source, op_id)
}

// The caller must hold the port gate through shutdown, open, and session registration.
fn shutdown_serial_port_sessions(
    state: &AppState,
    port_name: &str,
    op_id: &str,
) -> Result<(), String> {
    let stale_handles: Vec<(String, Arc<dyn SessionTransport>)> = {
        let port_key = serial_port_key(port_name);
        let map = state
            .sessions
            .lock()
            .map_err(|_| "session map lock poisoned".to_string())?;
        map.iter()
            .filter_map(|(k, h)| {
                if k.starts_with("serial-")
                    && h.host_label()
                        .rsplit_once('@')
                        .is_some_and(|(port, _)| serial_port_key(port) == port_key)
                {
                    Some((k.clone(), Arc::clone(h)))
                } else {
                    None
                }
            })
            .collect()
    };
    for (stale_id, stale_handle) in stale_handles {
        state.diagnostics.record(
            LogLevel::Warn,
            "iristty_desktop::lifecycle",
            "session.stale_port_shutdown",
            Some(&stale_id),
            Some(op_id),
            "Shutting down lingering session on same serial port before reopen",
            None,
            json!({ "port": port_name, "host": stale_handle.host_label() }),
        );
        shutdown_registered_session(state, &stale_id, "same_port_reopen", Some(op_id))?;
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeInfo {
    version: &'static str,
    portable_mode: bool,
    data_dir: String,
    diagnostics_dir: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionClosedEvent {
    session_id: String,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SshConnectPayload {
    host: String,
    port: u16,
    username: String,
    auth_kind: String,
    password: Option<String>,
    private_key_path: Option<String>,
    passphrase: Option<String>,
    environment: Option<String>,
    cols: u16,
    rows: u16,
    trust_fingerprint_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SerialConnectPayload {
    port_name: String,
    baud_rate: u32,
    data_bits: u8,
    parity: SerialParity,
    stop_bits: u8,
    flow_control: SerialFlowControl,
    environment: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum SshSpawnOutcome {
    #[serde(rename_all = "camelCase")]
    Connected { session_id: String },
    #[serde(rename_all = "camelCase")]
    HostKeyVerificationRequired {
        host_port: String,
        algorithm: String,
        fingerprint_sha256: String,
    },
}

fn resolve_data_dir() -> (bool, PathBuf) {
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let portable = exe_dir.join("portable_data");
            if portable.is_dir() {
                return (true, portable);
            }
        }
    }
    let fallback = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("IrisTTY");
    (false, fallback)
}

#[tauri::command]
fn get_runtime_info(state: State<'_, AppState>) -> RuntimeInfo {
    RuntimeInfo {
        version: env!("CARGO_PKG_VERSION"),
        portable_mode: state.portable_mode,
        data_dir: state.data_dir.display().to_string(),
        diagnostics_dir: state.diagnostics.diagnostics_dir().display().to_string(),
    }
}

#[tauri::command]
fn open_support_bundle_dir(bundle_dir: String, state: State<'_, AppState>) -> Result<(), String> {
    let path = PathBuf::from(&bundle_dir);
    if !path.starts_with(&state.data_dir) {
        return Err("invalid bundle_dir path".to_string());
    }
    if !path.exists() {
        return Err("bundle directory does not exist".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer.exe")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("failed to launch explorer: {e}"))?;
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("failed to launch Finder: {e}"))?;
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("failed to launch file manager: {e}"))?;
    }

    Ok(())
}

#[tauri::command]
fn export_support_bundle(state: State<'_, AppState>) -> Result<SupportBundleResult, String> {
    let ports = list_available_ports()
        .map(|list| list.into_iter().map(|p| p.port_name).collect::<Vec<_>>())
        .unwrap_or_default();
    let active_sessions = state
        .sessions
        .lock()
        .map(|m| m.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();

    let runtime_meta = json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "version": env!("CARGO_PKG_VERSION"),
        "portable_mode": state.portable_mode,
        "data_dir": state.data_dir.display().to_string(),
        "available_serial_ports": ports,
        "active_sessions": active_sessions,
    });

    state
        .diagnostics
        .export_support_bundle(&state.data_dir, runtime_meta)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn record_frontend_error(
    source: String,
    message: String,
    session_id: Option<String>,
    state: State<'_, AppState>,
) {
    state.diagnostics.record(
        LogLevel::Error,
        "iristty_frontend",
        "frontend.error",
        session_id.as_deref(),
        None,
        &message,
        Some(ErrorDetails {
            category: "frontend".to_string(),
            code: "UI_UNHANDLED_ERROR".to_string(),
            os_code: None,
            kind: source,
            retryable: false,
        }),
        json!({}),
    );
}

#[tauri::command]
fn list_serial_ports() -> Result<Vec<SerialPortInfo>, String> {
    list_available_ports().map_err(|e| e.to_string())
}

fn profile_error(state: &AppState, error: ProfileError) -> String {
    state.diagnostics.record(
        LogLevel::Error,
        "iristty_core::profiles",
        if matches!(error, ProfileError::Load(_)) {
            "profile.load.failed"
        } else {
            "profile.operation.failed"
        },
        None,
        None,
        &error.to_string(),
        Some(ErrorDetails {
            category: "profile_storage".to_string(),
            code: "PROFILE_STORAGE_ERROR".to_string(),
            os_code: None,
            kind: "ProfileError".to_string(),
            retryable: true,
        }),
        json!({}),
    );
    error.to_string()
}

fn record_profile_saved(state: &AppState, profile: &ConnectionProfile, action: &str) {
    state.diagnostics.record(
        LogLevel::Info,
        "iristty_core::profiles",
        "profile.saved",
        None,
        None,
        "Connection profile saved without credentials",
        None,
        json!({ "profile_id": profile.id, "kind": profile.connection.kind(), "action": action }),
    );
}

#[tauri::command]
fn list_connection_profiles(state: State<'_, AppState>) -> Result<Vec<ConnectionProfile>, String> {
    state
        .profiles
        .list()
        .map_err(|err| profile_error(&state, err))
}

#[tauri::command]
fn upsert_connection_profile(
    profile: ConnectionProfileInput,
    state: State<'_, AppState>,
) -> Result<ConnectionProfile, String> {
    let saved = state
        .profiles
        .upsert(profile)
        .map_err(|err| profile_error(&state, err))?;
    record_profile_saved(&state, &saved, "upsert");
    Ok(saved)
}

#[tauri::command]
fn delete_connection_profile(id: String, state: State<'_, AppState>) -> Result<(), String> {
    state
        .profiles
        .delete(&id)
        .map_err(|err| profile_error(&state, err))?;
    state.diagnostics.record(
        LogLevel::Info,
        "iristty_core::profiles",
        "profile.deleted",
        None,
        None,
        "Connection profile deleted",
        None,
        json!({ "profile_id": id }),
    );
    Ok(())
}

#[tauri::command]
fn touch_connection_profile(
    id: String,
    state: State<'_, AppState>,
) -> Result<ConnectionProfile, String> {
    let saved = state
        .profiles
        .touch(&id)
        .map_err(|err| profile_error(&state, err))?;
    record_profile_saved(&state, &saved, "touch");
    Ok(saved)
}

#[tauri::command]
fn list_logged_sessions(
    limit: Option<usize>,
    state: State<'_, AppState>,
) -> Result<Vec<LoggedSessionSummary>, String> {
    state
        .logger
        .list_sessions(limit.unwrap_or(50))
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn search_session_logs(
    query: String,
    session_id: Option<String>,
    limit: Option<usize>,
    state: State<'_, AppState>,
) -> Result<Vec<LogSearchHit>, String> {
    state
        .logger
        .search_lines(&query, session_id.as_deref(), limit.unwrap_or(100))
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn spawn_local_session(
    cols: u16,
    rows: u16,
    on_output: Channel<Response>,
    on_closed: Channel<SessionClosedEvent>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let op_id = state.diagnostics.next_op_id("local");
    let session_id = format!("local-{}", NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed));
    let (handle, mut reader) =
        LocalPtyHandle::spawn_default_shell(TerminalDimensions { cols, rows }).map_err(|e| {
            state.diagnostics.record(
                LogLevel::Error,
                "iristty_core::pty",
                "local.open.failed",
                Some(&session_id),
                Some(&op_id),
                &e.to_string(),
                Some(ErrorDetails {
                    category: "transport_open".to_string(),
                    code: "LOCAL_PTY_OPEN_FAILED".to_string(),
                    os_code: None,
                    kind: "TransportError".to_string(),
                    retryable: true,
                }),
                json!({ "cols": cols, "rows": rows }),
            );
            e.to_string()
        })?;

    state.diagnostics.record(
        LogLevel::Info,
        "iristty_core::pty",
        "local.opened",
        Some(&session_id),
        Some(&op_id),
        "Local PTY session opened",
        None,
        json!({ "cols": cols, "rows": rows }),
    );

    let shared_handle: Arc<dyn SessionTransport> = Arc::new(handle);
    {
        let mut map = state
            .sessions
            .lock()
            .map_err(|_| "session map lock poisoned".to_string())?;
        map.insert(session_id.clone(), Arc::clone(&shared_handle));
    }

    let logger_arc = Arc::clone(&state.logger);
    let reader_session_id = session_id.clone();
    std::thread::spawn(move || {
        let mut log_stream =
            SessionLogStream::new(reader_session_id.clone(), "localhost", "local", logger_arc);
        let mut buf = [0u8; 8192];
        let mut end_reason: Option<String> = None;

        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = &buf[..n];
                    log_stream.ingest_bytes(chunk);
                    if on_output.send(Response::new(chunk.to_vec())).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    end_reason = Some(err.to_string());
                    break;
                }
            }
        }

        log_stream.finish();

        let removed = {
            let app_state = app.state::<AppState>();
            let res = if let Ok(mut map) = app_state.sessions.lock() {
                map.remove(&reader_session_id)
            } else {
                None
            };
            res
        };

        if let Some(h) = removed {
            h.shutdown();
            let app_state = app.state::<AppState>();
            app_state.diagnostics.record(
                if end_reason.is_some() {
                    LogLevel::Warn
                } else {
                    LogLevel::Info
                },
                "iristty_core::pty",
                "session.closed",
                Some(&reader_session_id),
                None,
                end_reason.as_deref().unwrap_or("local PTY closed"),
                None,
                json!({ "reason": end_reason }),
            );
            let _ = on_closed.send(SessionClosedEvent {
                session_id: reader_session_id,
                reason: end_reason,
            });
        }
    });

    Ok(session_id)
}

#[tauri::command]
async fn spawn_serial_session(
    payload: SerialConnectPayload,
    on_output: Channel<Response>,
    on_closed: Channel<SessionClosedEvent>,
    app: AppHandle,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        spawn_serial_session_blocking(payload, on_output, on_closed, app)
    })
    .await
    .map_err(|err| format!("serial open task failed: {err}"))?
}

fn spawn_serial_session_blocking(
    mut payload: SerialConnectPayload,
    on_output: Channel<Response>,
    on_closed: Channel<SessionClosedEvent>,
    app: AppHandle,
) -> Result<String, String> {
    let state = app.state::<AppState>();
    payload.port_name = payload.port_name.trim().to_string();
    let port_gate = serial_port_gate(&state, &payload.port_name)?;
    let _port_guard = port_gate
        .lock()
        .map_err(|_| "serial port lifecycle lock poisoned".to_string())?;
    let op_id = state.diagnostics.next_op_id("serial");
    let session_id = format!("serial-{}", NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed));
    let port_name = payload.port_name.clone();
    let baud_rate = payload.baud_rate;
    let host_label = format!("{}@{}", port_name.trim(), baud_rate);
    let env_label = payload
        .environment
        .clone()
        .unwrap_or_else(|| "development".to_string());

    let log_stream = Arc::new(Mutex::new(SessionLogStream::new(
        session_id.clone(),
        &host_label,
        &env_label,
        Arc::clone(&state.logger),
    )));
    let stream_for_output = Arc::clone(&log_stream);
    let stream_for_close = Arc::clone(&log_stream);
    let closed_session_id = session_id.clone();
    let app_for_close = app.clone();
    let gate_for_close = Arc::clone(&port_gate);

    shutdown_serial_port_sessions(&state, &port_name, &op_id)?;
    let handle = SerialSessionHandle::open_and_spawn_reader(
        SerialConnectRequest {
            port_name: payload.port_name,
            baud_rate: payload.baud_rate,
            data_bits: payload.data_bits,
            parity: payload.parity,
            stop_bits: payload.stop_bits,
            flow_control: payload.flow_control,
            environment: payload.environment,
        },
        move |bytes| {
            if let Ok(mut guard) = stream_for_output.lock() {
                guard.ingest_bytes(&bytes);
            }
            on_output.send(Response::new(bytes)).is_ok()
        },
        move |reason| {
            if let Ok(mut guard) = stream_for_close.lock() {
                guard.finish();
            }
            app_for_close.state::<AppState>().diagnostics.record(
                if reason.is_some() {
                    LogLevel::Warn
                } else {
                    LogLevel::Info
                },
                "iristty_core::serial",
                "serial.reader_stopped",
                Some(&closed_session_id),
                None,
                reason.as_deref().unwrap_or("serial reader stopped"),
                None,
                json!({ "port": port_name, "baud_rate": baud_rate, "reason": reason }),
            );
            tauri::async_runtime::spawn_blocking(move || {
                let app_state = app_for_close.state::<AppState>();
                // The opener holds this gate until the handle is registered.
                let result = shutdown_serial_session(
                    &app_state,
                    &closed_session_id,
                    &gate_for_close,
                    "serial_reader_stopped",
                    None,
                );
                let shutdown_failed = result.is_err();
                let reason = match result {
                    Ok(_) => reason,
                    Err(err) => Some(err),
                };
                app_state.diagnostics.record(
                    if reason.is_some() {
                        LogLevel::Warn
                    } else {
                        LogLevel::Info
                    },
                    "iristty_core::serial",
                    if shutdown_failed {
                        "session.close_failed"
                    } else {
                        "session.closed"
                    },
                    Some(&closed_session_id),
                    None,
                    reason.as_deref().unwrap_or("serial port closed"),
                    None,
                    json!({ "port": port_name, "baud_rate": baud_rate, "reason": reason }),
                );
                if let Err(err) = on_closed.send(SessionClosedEvent {
                    session_id: closed_session_id.clone(),
                    reason,
                }) {
                    app_state.diagnostics.record(
                        LogLevel::Warn,
                        "iristty_desktop::lifecycle",
                        "session.closed_notification_failed",
                        Some(&closed_session_id),
                        None,
                        &err.to_string(),
                        None,
                        json!({}),
                    );
                }
            });
        },
    )
    .map_err(|e| {
        let msg = e.to_string();
        let is_denied = msg.to_lowercase().contains("access is denied")
            || msg.contains("アクセスが拒否されました");
        state.diagnostics.record(
            LogLevel::Error,
            "iristty_core::serial",
            "serial.open.failed",
            Some(&session_id),
            Some(&op_id),
            &msg,
            Some(ErrorDetails {
                category: "transport_open".to_string(),
                code: if is_denied {
                    "SERIAL_ACCESS_DENIED".to_string()
                } else {
                    "SERIAL_OPEN_FAILED".to_string()
                },
                os_code: if is_denied { Some(5) } else { None },
                kind: "TransportError".to_string(),
                retryable: is_denied,
            }),
            json!({ "port": host_label, "baud_rate": baud_rate }),
        );
        msg
    })?;

    state.diagnostics.record(
        LogLevel::Info,
        "iristty_core::serial",
        "serial.opened",
        Some(&session_id),
        Some(&op_id),
        "Serial session opened",
        None,
        json!({ "port": host_label, "baud_rate": baud_rate, "environment": env_label }),
    );

    let shared: Arc<dyn SessionTransport> = Arc::new(handle);
    {
        let mut map = state
            .sessions
            .lock()
            .map_err(|_| "session map lock poisoned".to_string())?;
        map.insert(session_id.clone(), shared);
    }

    Ok(session_id)
}

#[tauri::command]
async fn spawn_ssh_session(
    mut payload: SshConnectPayload,
    on_output: Channel<Response>,
    on_closed: Channel<SessionClosedEvent>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<SshSpawnOutcome, String> {
    let op_id = state.diagnostics.next_op_id("ssh");
    let auth = match payload.auth_kind.as_str() {
        "privateKey" => {
            let raw_path = payload
                .private_key_path
                .take()
                .unwrap_or_default()
                .trim()
                .to_string();
            if raw_path.is_empty() {
                return Err("private key path is required".to_string());
            }
            let passphrase = payload
                .passphrase
                .take()
                .filter(|p| !p.is_empty())
                .map(Zeroizing::new);
            SshAuthMethod::PrivateKeyFile {
                key_path: PathBuf::from(raw_path),
                passphrase,
            }
        }
        _ => {
            let pw = Zeroizing::new(payload.password.take().unwrap_or_default());
            SshAuthMethod::Password(pw)
        }
    };

    let session_id = format!("ssh-{}", NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed));
    let known_hosts_path = state.data_dir.join("known_hosts.json");
    let closed_session_id = session_id.clone();
    let app_for_close = app.clone();
    let host_label = format!(
        "{}@{}:{}",
        payload.username.trim(),
        payload.host.trim(),
        payload.port
    );
    let env_label = payload
        .environment
        .clone()
        .unwrap_or_else(|| "development".to_string());
    let log_stream = Arc::new(Mutex::new(SessionLogStream::new(
        session_id.clone(),
        &host_label,
        &env_label,
        Arc::clone(&state.logger),
    )));
    let stream_for_output = Arc::clone(&log_stream);
    let stream_for_close = Arc::clone(&log_stream);

    let connect_req = SshConnectRequest {
        host: payload.host,
        port: payload.port,
        username: payload.username,
        environment: payload.environment,
        auth,
        dims: TerminalDimensions {
            cols: payload.cols,
            rows: payload.rows,
        },
        known_hosts_path,
        trust_fingerprint_sha256: payload.trust_fingerprint_sha256,
    };

    let handle_result = SshSessionHandle::connect_and_spawn(
        connect_req,
        move |bytes| {
            if let Ok(mut guard) = stream_for_output.lock() {
                guard.ingest_bytes(&bytes);
            }
            on_output.send(Response::new(bytes)).is_ok()
        },
        move |reason| {
            if let Ok(mut guard) = stream_for_close.lock() {
                guard.finish();
            }
            let removed = {
                let app_state = app_for_close.state::<AppState>();
                let res = if let Ok(mut map) = app_state.sessions.lock() {
                    map.remove(&closed_session_id)
                } else {
                    None
                };
                res
            };
            if let Some(h) = removed {
                h.shutdown();
                let app_state = app_for_close.state::<AppState>();
                app_state.diagnostics.record(
                    if reason.is_some() {
                        LogLevel::Warn
                    } else {
                        LogLevel::Info
                    },
                    "iristty_core::ssh",
                    "session.closed",
                    Some(&closed_session_id),
                    None,
                    reason.as_deref().unwrap_or("SSH session closed"),
                    None,
                    json!({ "reason": reason }),
                );
                let _ = on_closed.send(SessionClosedEvent {
                    session_id: closed_session_id,
                    reason,
                });
            }
        },
    )
    .await;

    match handle_result {
        Ok(ssh_handle) => {
            state.diagnostics.record(
                LogLevel::Info,
                "iristty_core::ssh",
                "ssh.opened",
                Some(&session_id),
                Some(&op_id),
                "SSH session opened",
                None,
                json!({ "target": host_label, "environment": env_label }),
            );
            let shared: Arc<dyn SessionTransport> = Arc::new(ssh_handle);
            let mut map = state
                .sessions
                .lock()
                .map_err(|_| "session map lock poisoned".to_string())?;
            map.insert(session_id.clone(), shared);
            Ok(SshSpawnOutcome::Connected { session_id })
        }
        Err(TransportError::HostKeyUntrusted {
            host_port,
            algorithm,
            fingerprint_sha256,
        }) => {
            state.diagnostics.record(
                LogLevel::Warn,
                "iristty_core::ssh",
                "ssh.tofu.required",
                Some(&session_id),
                Some(&op_id),
                "Unknown SSH host key requires user verification",
                None,
                json!({ "host_port": host_port, "algorithm": algorithm }),
            );
            Ok(SshSpawnOutcome::HostKeyVerificationRequired {
                host_port,
                algorithm,
                fingerprint_sha256,
            })
        }
        Err(err) => {
            let msg = err.to_string();
            state.diagnostics.record(
                LogLevel::Error,
                "iristty_core::ssh",
                "ssh.open.failed",
                Some(&session_id),
                Some(&op_id),
                &msg,
                Some(ErrorDetails {
                    category: "transport_open".to_string(),
                    code: "SSH_CONNECT_FAILED".to_string(),
                    os_code: None,
                    kind: "TransportError".to_string(),
                    retryable: true,
                }),
                json!({ "target": host_label }),
            );
            Err(msg)
        }
    }
}

#[tauri::command]
async fn write_session_input(
    request: Request<'_>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let session_id = request
        .headers()
        .get("x-session-id")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| "missing x-session-id IPC header".to_string())?
        .to_string();

    let payload: Vec<u8> = match request.body() {
        InvokeBody::Raw(bytes) => bytes.clone(),
        InvokeBody::Json(val) => serde_json::from_value(val.clone())
            .map_err(|e| format!("invalid input payload: {e}"))?,
    };

    let handle = {
        let map = state
            .sessions
            .lock()
            .map_err(|_| "session map lock poisoned".to_string())?;
        map.get(&session_id)
            .cloned()
            .ok_or_else(|| format!("session not found: {session_id}"))?
    };

    if let Ok(text) = std::str::from_utf8(&payload) {
        match state.guardrail_hook.evaluate_input(
            handle.host_label(),
            handle.environment_tag(),
            text,
        ) {
            GuardrailDecision::Allow => {}
            GuardrailDecision::Deny { reason } => {
                state.diagnostics.record(
                    LogLevel::Warn,
                    "iristty_hooks::guardrail",
                    "guardrail.denied",
                    Some(&session_id),
                    None,
                    &reason,
                    Some(ErrorDetails {
                        category: "guardrail".to_string(),
                        code: "INPUT_DENIED".to_string(),
                        os_code: None,
                        kind: "GuardrailDecision".to_string(),
                        retryable: false,
                    }),
                    json!({ "host": handle.host_label() }),
                );
                return Err(format!("Blocked by guardrail: {reason}"));
            }
            GuardrailDecision::RequireConfirmation { warning, .. } => {
                return Err(format!("Confirmation required: {warning}"));
            }
        }
    }

    handle.write_bytes(payload).map_err(|e| e.to_string())
}

#[tauri::command]
fn resize_session(
    session_id: String,
    cols: u16,
    rows: u16,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let handle = {
        let map = state
            .sessions
            .lock()
            .map_err(|_| "session map lock poisoned".to_string())?;
        map.get(&session_id)
            .cloned()
            .ok_or_else(|| format!("session not found: {session_id}"))?
    };
    handle
        .resize(TerminalDimensions { cols, rows })
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn close_session(session_id: String, app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        close_session_blocking(&session_id, &state)
    })
    .await
    .map_err(|err| format!("session close task failed: {err}"))?
}

fn close_session_blocking(session_id: &str, state: &AppState) -> Result<(), String> {
    let op_id = state.diagnostics.next_op_id("close");
    let handle = state
        .sessions
        .lock()
        .map_err(|_| "session map lock poisoned".to_string())?
        .get(session_id)
        .cloned();
    let gate = if session_id.starts_with("serial-") {
        handle
            .as_ref()
            .map(|handle| {
                let (port, _) = handle
                    .host_label()
                    .rsplit_once('@')
                    .ok_or_else(|| "serial session has no port label".to_string())?;
                serial_port_gate(state, port)
            })
            .transpose()?
    } else {
        None
    };
    let closed = if let Some(gate) = gate {
        shutdown_serial_session(state, session_id, &gate, "close_session", Some(&op_id))?
    } else {
        shutdown_registered_session(state, session_id, "close_session", Some(&op_id))?
    };
    if !closed {
        state.diagnostics.record(
            LogLevel::Info,
            "iristty_desktop::lifecycle",
            "close_session.missing",
            Some(session_id),
            Some(&op_id),
            "No registered session remains to close",
            None,
            json!({}),
        );
    }
    Ok(())
}

fn main() {
    let (portable_mode, data_dir) = resolve_data_dir();
    let audit_hook = Arc::new(iristty_hooks::DefaultOssHooks);
    let logger = Arc::new(
        StructuredLogger::open(&data_dir.join("session_logs.db"), audit_hook)
            .expect("failed to initialize StructuredLogger"),
    );
    let diagnostics = Arc::new(
        DiagnosticLogger::open(&data_dir, env!("CARGO_PKG_VERSION"), portable_mode)
            .expect("failed to initialize DiagnosticLogger"),
    );

    tauri::Builder::default()
        .manage(AppState {
            sessions: Mutex::new(HashMap::new()),
            serial_ports: Mutex::new(HashMap::new()),
            guardrail_hook: Arc::new(DefaultOssHooks),
            logger,
            diagnostics,
            profiles: ConnectionProfileStore::new(&data_dir),
            portable_mode,
            data_dir,
        })
        .invoke_handler(tauri::generate_handler![
            get_runtime_info,
            export_support_bundle,
            open_support_bundle_dir,
            record_frontend_error,
            list_serial_ports,
            list_connection_profiles,
            upsert_connection_profile,
            delete_connection_profile,
            touch_connection_profile,
            list_logged_sessions,
            search_session_logs,
            spawn_local_session,
            spawn_serial_session,
            spawn_ssh_session,
            write_session_input,
            resize_session,
            close_session,
        ])
        .run(tauri::generate_context!())
        .expect("error while running IrisTTY desktop application");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;

    struct TestApp {
        state: Option<Arc<AppState>>,
        path: PathBuf,
    }

    impl TestApp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "iristty-serial-lifecycle-{}-{}",
                std::process::id(),
                NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
            ));
            let state = AppState {
                sessions: Mutex::new(HashMap::new()),
                serial_ports: Mutex::new(HashMap::new()),
                guardrail_hook: Arc::new(DefaultOssHooks),
                logger: Arc::new(
                    StructuredLogger::open(
                        &path.join("session_logs.db"),
                        Arc::new(DefaultOssHooks),
                    )
                    .unwrap(),
                ),
                diagnostics: Arc::new(DiagnosticLogger::open(&path, "test", true).unwrap()),
                profiles: ConnectionProfileStore::new(&path),
                portable_mode: true,
                data_dir: path.clone(),
            };
            Self {
                state: Some(Arc::new(state)),
                path,
            }
        }

        fn state(&self) -> Arc<AppState> {
            Arc::clone(self.state.as_ref().unwrap())
        }
    }

    impl Drop for TestApp {
        fn drop(&mut self) {
            self.state.take();
            std::fs::remove_dir_all(&self.path).unwrap();
        }
    }

    struct TestTransport {
        close: Box<dyn Fn() -> Result<(), TransportError> + Send + Sync>,
    }

    impl SessionTransport for TestTransport {
        fn host_label(&self) -> &str {
            "COM3@115200"
        }

        fn environment_tag(&self) -> Option<&str> {
            None
        }

        fn write_bytes(&self, _data: Vec<u8>) -> Result<(), TransportError> {
            Ok(())
        }

        fn resize(&self, _dims: TerminalDimensions) -> Result<(), TransportError> {
            Ok(())
        }

        fn shutdown(&self) {
            self.shutdown_and_wait().unwrap();
        }

        fn shutdown_and_wait(&self) -> Result<(), TransportError> {
            (self.close)()
        }
    }

    #[test]
    fn serial_close_retains_entry_and_blocks_duplicate_close_and_reopen_until_complete() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let closes = Arc::new(AtomicUsize::new(0));
        let close_count = Arc::clone(&closes);
        state.sessions.lock().unwrap().insert(
            "serial-test".to_string(),
            Arc::new(TestTransport {
                close: Box::new(move || {
                    close_count.fetch_add(1, Ordering::Relaxed);
                    entered_tx.send(()).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                    Ok(())
                }),
            }),
        );
        let closing_state = Arc::clone(&state);
        let closing = std::thread::spawn(move || {
            close_session_blocking("serial-test", &closing_state).unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(state.sessions.lock().unwrap().contains_key("serial-test"));

        let duplicate_state = Arc::clone(&state);
        let (duplicate_tx, duplicate_rx) = mpsc::channel();
        let duplicate = std::thread::spawn(move || {
            duplicate_tx
                .send(close_session_blocking("serial-test", &duplicate_state))
                .unwrap();
        });
        let reopening_state = Arc::clone(&state);
        let (reopened_tx, reopened_rx) = mpsc::channel();
        let reopening = std::thread::spawn(move || {
            #[cfg(target_os = "windows")]
            let port = r"\\.\com3";
            #[cfg(not(target_os = "windows"))]
            let port = "COM3";
            let gate = serial_port_gate(&reopening_state, port).unwrap();
            let _guard = gate.lock().unwrap();
            shutdown_serial_port_sessions(&reopening_state, port, "reopen-test").unwrap();
            reopened_tx.send(()).unwrap();
        });
        assert!(duplicate_rx
            .recv_timeout(Duration::from_millis(100))
            .is_err());
        assert!(reopened_rx
            .recv_timeout(Duration::from_millis(100))
            .is_err());
        release_tx.send(()).unwrap();
        closing.join().unwrap();
        assert!(duplicate_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_ok());
        reopened_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        duplicate.join().unwrap();
        reopening.join().unwrap();
        assert_eq!(closes.load(Ordering::Relaxed), 1);
        assert!(!state.sessions.lock().unwrap().contains_key("serial-test"));
    }

    #[test]
    fn early_reader_callback_waits_for_registration_before_removing_session() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let gate = serial_port_gate(&state, "COM3").unwrap();
        let guard = gate.lock().unwrap();
        let closed = Arc::new(AtomicUsize::new(0));
        let callback_state = Arc::clone(&state);
        let callback_gate = Arc::clone(&gate);
        let (done_tx, done_rx) = mpsc::channel();
        let callback = std::thread::spawn(move || {
            done_tx
                .send(shutdown_serial_session(
                    &callback_state,
                    "serial-early",
                    &callback_gate,
                    "serial_reader_stopped",
                    None,
                ))
                .unwrap();
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_err());
        let close_count = Arc::clone(&closed);
        state.sessions.lock().unwrap().insert(
            "serial-early".to_string(),
            Arc::new(TestTransport {
                close: Box::new(move || {
                    close_count.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }),
            }),
        );
        drop(guard);
        assert!(done_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap());
        callback.join().unwrap();
        assert_eq!(closed.load(Ordering::Relaxed), 1);
        assert!(!state.sessions.lock().unwrap().contains_key("serial-early"));
    }

    #[test]
    fn failed_shutdown_keeps_session_registered_and_prevents_reopen() {
        let fixture = TestApp::new();
        let state = fixture.state();
        state.sessions.lock().unwrap().insert(
            "serial-failed".to_string(),
            Arc::new(TestTransport {
                close: Box::new(|| Err(TransportError::Io("worker failed".to_string()))),
            }),
        );
        assert!(close_session_blocking("serial-failed", &state).is_err());
        let gate = serial_port_gate(&state, "COM3").unwrap();
        let _guard = gate.lock().unwrap();
        assert!(shutdown_serial_port_sessions(&state, "COM3", "reopen-test").is_err());
        assert!(state.sessions.lock().unwrap().contains_key("serial-failed"));
    }
}
