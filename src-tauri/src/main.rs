#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod guardrails;
mod port_forwards;
mod sftp;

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
use iristty_hooks::{DefaultOssHooks, SessionGuardrailHook};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::{Channel, InvokeBody, Request, Response};
use tauri::{AppHandle, Manager, State};
use zeroize::Zeroizing;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

type SerialPortGate = Arc<Mutex<()>>;

struct AppState {
    exit_phase: AtomicU8,
    sessions: Mutex<HashMap<String, Arc<dyn SessionTransport>>>,
    serial_ports: Mutex<HashMap<String, SerialPortGate>>,
    guarded_inputs: Mutex<HashMap<String, guardrails::GuardedInput>>,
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
    state
        .guarded_inputs
        .lock()
        .map_err(|_| "input guard lock poisoned".to_string())?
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
        {
            let diagnostics = Arc::clone(&state.diagnostics);
            let session_id = session_id.clone();
            Arc::new(move |event: iristty_core::port_forward::ForwardEvent| {
                use iristty_core::port_forward::ForwardAction;
                let (name, level) = match event.action {
                    ForwardAction::Started => ("port_forward.started", LogLevel::Info),
                    ForwardAction::Stopped => ("port_forward.stopped", LogLevel::Info),
                    ForwardAction::Error => ("port_forward.error", LogLevel::Error),
                };
                diagnostics.record(
                    level,
                    "iristty_core::port_forward",
                    name,
                    Some(&session_id),
                    None,
                    name,
                    None,
                    json!({ "ruleId": event.rule_id, "kind": event.kind, "code": event.code }),
                );
            })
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
) -> Result<guardrails::InputOutcome, String> {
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

    let header = |name| {
        request
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
    guardrails::write(
        &state,
        &session_id,
        payload,
        header("x-input-source") == Some("paste"),
        header("x-bracketed-paste") == Some("true"),
    )
}

#[tauri::command]
fn resolve_session_input(
    session_id: String,
    review_id: String,
    cancel: bool,
    confirmed_host: String,
    apply_sanitization: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    guardrails::resolve(
        &state,
        &session_id,
        &review_id,
        cancel,
        &confirmed_host,
        apply_sanitization,
    )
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

fn shutdown_all_sessions(state: &AppState) -> Result<(), String> {
    let ids: Vec<String> = state
        .sessions
        .lock()
        .map_err(|_| "session map lock poisoned".to_string())?
        .keys()
        .cloned()
        .collect();
    let mut failures = 0;
    for id in ids {
        if close_session_blocking(&id, state).is_err() {
            failures += 1;
        }
    }
    if failures == 0 {
        Ok(())
    } else {
        Err(format!("{failures} session shutdowns failed"))
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (portable_mode, data_dir) = resolve_data_dir();
    let audit_hook = Arc::new(iristty_hooks::DefaultOssHooks);
    let logger = Arc::new(StructuredLogger::open(
        &data_dir.join("session_logs.db"),
        audit_hook,
    )?);
    let diagnostics = Arc::new(DiagnosticLogger::open(
        &data_dir,
        env!("CARGO_PKG_VERSION"),
        portable_mode,
    )?);

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState {
            exit_phase: AtomicU8::new(0),
            sessions: Mutex::new(HashMap::new()),
            serial_ports: Mutex::new(HashMap::new()),
            guarded_inputs: Mutex::new(HashMap::new()),
            guardrail_hook: Arc::new(DefaultOssHooks),
            logger,
            diagnostics,
            profiles: ConnectionProfileStore::new(&data_dir),
            portable_mode,
            data_dir,
        })
        .invoke_handler(tauri::generate_handler![
            sftp::sftp_download_destination,
            sftp::sftp_open_download_folder,
            sftp::get_sidebar_width,
            sftp::set_sidebar_width,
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
            resolve_session_input,
            resize_session,
            close_session,
            port_forwards::list_port_forwards,
            port_forwards::add_port_forward,
            port_forwards::start_port_forward,
            port_forwards::stop_port_forward,
            port_forwards::delete_port_forward,
            sftp::sftp_list,
            sftp::sftp_stat,
            sftp::sftp_mutate,
            sftp::sftp_read,
            sftp::sftp_prepare_save,
            sftp::sftp_resolve_save,
            sftp::sftp_transfer,
            sftp::sftp_cancel_transfer,
        ])
        .build(tauri::generate_context!())?;
    app.run(|app, event| {
        if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
            let state = app.state::<AppState>();
            if state.exit_phase.load(Ordering::Acquire) == 2 {
                return;
            }
            api.prevent_exit();
            if state
                .exit_phase
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let app = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    let state = app.state::<AppState>();
                    let result = shutdown_all_sessions(&state);
                    if let Err(error) = &result {
                        state.diagnostics.record(
                            LogLevel::Error,
                            "iristty_desktop::lifecycle",
                            "app.shutdown.failed",
                            None,
                            None,
                            error,
                            None,
                            json!({}),
                        );
                    }
                    state.exit_phase.store(2, Ordering::Release);
                    app.exit(if result.is_ok() { code.unwrap_or(0) } else { 1 });
                });
            }
        }
    });
    Ok(())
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
                exit_phase: AtomicU8::new(0),
                sessions: Mutex::new(HashMap::new()),
                serial_ports: Mutex::new(HashMap::new()),
                guarded_inputs: Mutex::new(HashMap::new()),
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
    fn app_shutdown_attempts_all_sessions_even_when_one_transport_fails() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let attempts = Arc::new(AtomicUsize::new(0));
        for (id, fail) in [("test-failed", true), ("test-ok", false)] {
            let attempts = Arc::clone(&attempts);
            state.sessions.lock().unwrap().insert(
                id.into(),
                Arc::new(TestTransport {
                    close: Box::new(move || {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        if fail {
                            Err(TransportError::Io("test shutdown failure".into()))
                        } else {
                            Ok(())
                        }
                    }),
                }),
            );
        }
        assert!(shutdown_all_sessions(&state).is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(!state.sessions.lock().unwrap().contains_key("test-ok"));
        assert!(state.sessions.lock().unwrap().contains_key("test-failed"));
    }

    struct InputTransport {
        writes: Mutex<Vec<Vec<u8>>>,
        production: bool,
        fail: std::sync::atomic::AtomicBool,
    }

    impl SessionTransport for InputTransport {
        fn host_label(&self) -> &str {
            "test-host"
        }
        fn environment_tag(&self) -> Option<&str> {
            Some(if self.production {
                "production"
            } else {
                "development"
            })
        }
        fn write_bytes(&self, data: Vec<u8>) -> Result<(), TransportError> {
            self.writes.lock().unwrap().push(data);
            if self.fail.load(Ordering::Relaxed) {
                Err(TransportError::Io(
                    "simulated partial write failure".to_string(),
                ))
            } else {
                Ok(())
            }
        }
        fn resize(&self, _: TerminalDimensions) -> Result<(), TransportError> {
            Ok(())
        }
        fn shutdown(&self) {}
    }

    fn input_transport(state: &AppState, production: bool) -> Arc<InputTransport> {
        let transport = Arc::new(InputTransport {
            writes: Mutex::new(Vec::new()),
            production,
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        state
            .sessions
            .lock()
            .unwrap()
            .insert("input-test".to_string(), transport.clone());
        transport
    }

    fn input_review(outcome: guardrails::InputOutcome) -> serde_json::Value {
        let outcome = serde_json::to_value(outcome).unwrap();
        assert_eq!(outcome["kind"], "review");
        outcome["review"].clone()
    }

    #[test]
    fn guardrail_focus_reports_never_prompt_on_startup_or_after_dismissing_a_review() {
        for production in [false, true] {
            let fixture = TestApp::new();
            let state = fixture.state();
            let transport = input_transport(&state, production);
            for report in ["\x1b[I", "\x1b[O", "\x1b[I"] {
                assert!(matches!(
                    guardrails::write(
                        &state,
                        "input-test",
                        report.as_bytes().to_vec(),
                        false,
                        false
                    )
                    .unwrap(),
                    guardrails::InputOutcome::Sent
                ));
            }
            assert!(!state
                .guarded_inputs
                .lock()
                .unwrap()
                .contains_key("input-test"));
            guardrails::write(&state, "input-test", b"rm -rf /".to_vec(), false, false).unwrap();
            let review = input_review(
                guardrails::write(&state, "input-test", vec![13], false, false).unwrap(),
            );
            assert_eq!(review["severity"], "block");
            for report in ["\x1b[O", "\x1b[I"] {
                assert!(matches!(
                    guardrails::write(
                        &state,
                        "input-test",
                        report.as_bytes().to_vec(),
                        false,
                        false
                    )
                    .unwrap(),
                    guardrails::InputOutcome::Sent
                ));
            }
            guardrails::resolve(
                &state,
                "input-test",
                review["id"].as_str().unwrap(),
                true,
                "",
                false,
            )
            .unwrap();
            for input in ["\x1b[I", "\u{15}", "echo ok", "\x1b[O", "\x1b[I", "\r"] {
                assert!(matches!(
                    guardrails::write(
                        &state,
                        "input-test",
                        input.as_bytes().to_vec(),
                        false,
                        false
                    )
                    .unwrap(),
                    guardrails::InputOutcome::Sent
                ));
            }
            assert!(transport
                .writes
                .lock()
                .unwrap()
                .ends_with(&[b"\r".to_vec()]));
        }
    }

    #[test]
    fn guardrail_report_exemption_never_applies_to_paste_or_mixed_command_payloads() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let transport = input_transport(&state, false);
        let pasted = input_review(
            guardrails::write(&state, "input-test", b"\x1b[I".to_vec(), true, false).unwrap(),
        );
        assert_eq!(pasted["requiresSanitization"], true);
        assert!(transport.writes.lock().unwrap().is_empty());
        guardrails::resolve(
            &state,
            "input-test",
            pasted["id"].as_str().unwrap(),
            true,
            "",
            false,
        )
        .unwrap();
        let injected = input_review(
            guardrails::write(
                &state,
                "input-test",
                b"\x1b[Irm -rf /".to_vec(),
                false,
                false,
            )
            .unwrap(),
        );
        assert_eq!(injected["severity"], "block");
        assert!(transport.writes.lock().unwrap().is_empty());
    }

    #[test]
    fn guardrail_paste_previews_preserve_clipboard_text_despite_untracked_context() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let transport = input_transport(&state, false);
        for input in ["echo stale ", "\x1b[A"] {
            guardrails::write(
                &state,
                "input-test",
                input.as_bytes().to_vec(),
                false,
                false,
            )
            .unwrap();
        }
        let clipboard = "\x1b[31mecho A\u{200b}\u{202e}\nWrite-Output ok\x1b[0m";
        let review = input_review(
            guardrails::write(
                &state,
                "input-test",
                clipboard.as_bytes().to_vec(),
                true,
                true,
            )
            .unwrap(),
        );
        assert_eq!(
            review["originalPreview"],
            iristty_core::guardrail::visible_preview(clipboard)
        );
        assert_eq!(review["sanitizedPreview"], "echo A\nWrite-Output ok");
        let findings = review["findings"].as_array().unwrap();
        let fallback = findings
            .iter()
            .position(|finding| finding == "untrackedInput")
            .unwrap();
        for expected in ["invisibleCharacters", "ansiEscape"] {
            assert!(
                findings
                    .iter()
                    .position(|finding| finding == expected)
                    .unwrap()
                    < fallback
            );
        }
        assert_eq!(transport.writes.lock().unwrap().len(), 2);
        guardrails::resolve(
            &state,
            "input-test",
            review["id"].as_str().unwrap(),
            false,
            "",
            true,
        )
        .unwrap();
        assert_eq!(
            transport.writes.lock().unwrap().last().unwrap(),
            b"\x1b[200~echo A\rWrite-Output ok\x1b[201~"
        );
    }

    #[test]
    fn guardrail_clipboard_examples_have_exact_previews_despite_untracked_shell_input() {
        for (clipboard, original, sanitized, finding) in [
            (
                "echo hello\u{200b} \u{202e}world",
                "echo hello\\u{200b} \\u{202e}world",
                "echo hello world",
                "invisibleCharacters",
            ),
            (
                "\x1b[2Jwhoami\x1b]0;injected-title\x07",
                "\\u{1b}[2Jwhoami\\u{1b}]0;injected-title\\u{7}",
                "whoami",
                "ansiEscape",
            ),
        ] {
            let fixture = TestApp::new();
            let state = fixture.state();
            let transport = input_transport(&state, false);
            guardrails::write(&state, "input-test", b"\x16".to_vec(), false, false).unwrap();
            let review = input_review(
                guardrails::write(
                    &state,
                    "input-test",
                    clipboard.as_bytes().to_vec(),
                    true,
                    false,
                )
                .unwrap(),
            );
            assert_eq!(review["originalPreview"], original);
            assert_eq!(review["sanitizedPreview"], sanitized);
            assert_eq!(review["findings"][0], finding);
            assert!(review["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "untrackedInput"));
            assert_eq!(transport.writes.lock().unwrap().concat(), b"\x16");
            guardrails::resolve(
                &state,
                "input-test",
                review["id"].as_str().unwrap(),
                false,
                "",
                true,
            )
            .unwrap();
            assert_eq!(
                transport.writes.lock().unwrap().last().unwrap(),
                sanitized.as_bytes()
            );
        }
    }

    #[test]
    fn guardrail_bracketed_paste_retains_multiline_text_until_enter() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let transport = input_transport(&state, false);
        let clipboard = "echo one\necho two\n";
        let review = input_review(
            guardrails::write(
                &state,
                "input-test",
                clipboard.as_bytes().to_vec(),
                true,
                true,
            )
            .unwrap(),
        );
        assert_eq!(review["originalPreview"], clipboard);
        assert_eq!(review["sanitizedPreview"], clipboard);
        guardrails::resolve(
            &state,
            "input-test",
            review["id"].as_str().unwrap(),
            false,
            "",
            false,
        )
        .unwrap();
        assert!(matches!(
            guardrails::write(&state, "input-test", vec![13], false, false).unwrap(),
            guardrails::InputOutcome::Sent
        ));
        assert_eq!(transport.writes.lock().unwrap().last().unwrap(), b"\r");

        let clipboard = "Remove-Item -Recurse ./build\n";
        let review = input_review(
            guardrails::write(
                &state,
                "input-test",
                clipboard.as_bytes().to_vec(),
                true,
                true,
            )
            .unwrap(),
        );
        guardrails::resolve(
            &state,
            "input-test",
            review["id"].as_str().unwrap(),
            false,
            "test-host",
            false,
        )
        .unwrap();
        let submitted =
            input_review(guardrails::write(&state, "input-test", vec![13], false, false).unwrap());
        assert_eq!(submitted["severity"], "confirmHost");
        assert!(submitted["sanitizedPreview"]
            .as_str()
            .unwrap()
            .contains(clipboard));
        assert!(!submitted["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding == "untrackedInput"));
    }

    #[test]
    fn guardrail_paste_fragment_keeps_its_preview_but_checks_existing_command_context() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let transport = input_transport(&state, false);
        guardrails::write(&state, "input-test", b"rm ".to_vec(), false, false).unwrap();
        let clipboard = "-rf /\u{200b}";
        let review = input_review(
            guardrails::write(
                &state,
                "input-test",
                clipboard.as_bytes().to_vec(),
                true,
                false,
            )
            .unwrap(),
        );
        assert_eq!(review["severity"], "block");
        assert_eq!(
            review["originalPreview"],
            iristty_core::guardrail::visible_preview(clipboard)
        );
        assert_eq!(review["sanitizedPreview"], "-rf /");
        assert_eq!(transport.writes.lock().unwrap().concat(), b"rm ");
    }

    #[test]
    fn guardrail_blocks_split_typed_commands_without_sending_enter_and_allows_editing() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let transport = input_transport(&state, false);
        for text in ["rm ", "-rf ", "/"] {
            guardrails::write(&state, "input-test", text.as_bytes().to_vec(), false, false)
                .unwrap();
        }
        let review = input_review(
            guardrails::write(&state, "input-test", b"\r".to_vec(), false, false).unwrap(),
        );
        assert_eq!(review["severity"], "block");
        assert_eq!(transport.writes.lock().unwrap().concat(), b"rm -rf /");
        let id = review["id"].as_str().unwrap();
        assert!(guardrails::resolve(&state, "input-test", id, false, "test-host", true).is_err());
        assert!(guardrails::write(&state, "input-test", b"x".to_vec(), false, false).is_err());
        guardrails::resolve(&state, "input-test", id, true, "", false).unwrap();
        for text in ["\u{15}", "echo ok", "\r"] {
            assert!(matches!(
                guardrails::write(&state, "input-test", text.as_bytes().to_vec(), false, false)
                    .unwrap(),
                guardrails::InputOutcome::Sent
            ));
        }
        shutdown_registered_session(&state, "input-test", "test", None).unwrap();
        assert!(!state
            .guarded_inputs
            .lock()
            .unwrap()
            .contains_key("input-test"));
    }

    #[test]
    fn guardrail_confirmation_is_destination_bound_and_single_use() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let transport = input_transport(&state, false);
        let review = input_review(
            guardrails::write(&state, "input-test", b"Stop-Computer".to_vec(), true, false)
                .unwrap(),
        );
        let id = review["id"].as_str().unwrap();
        assert_eq!(review["severity"], "confirmHost");
        assert!(guardrails::resolve(&state, "input-test", id, false, "wrong-host", false).is_err());
        assert!(transport.writes.lock().unwrap().is_empty());
        guardrails::resolve(&state, "input-test", id, false, "test-host", false).unwrap();
        assert!(guardrails::resolve(&state, "input-test", id, false, "test-host", false).is_err());
        assert_eq!(
            *transport.writes.lock().unwrap(),
            vec![b"Stop-Computer".to_vec()]
        );
    }

    #[test]
    fn guardrail_production_sanitization_is_explicit_and_diagnostics_exclude_input() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let transport = input_transport(&state, true);
        let input = "echo public\r\nWrite-Output ok\u{200b}\u{1b}]52;c;DUMMY_TOKEN\u{7}";
        let review = input_review(
            guardrails::write(&state, "input-test", input.as_bytes().to_vec(), true, false)
                .unwrap(),
        );
        let id = review["id"].as_str().unwrap();
        assert_eq!(review["severity"], "confirmHost");
        assert_eq!(review["requiresSanitization"], true);
        assert!(guardrails::resolve(&state, "input-test", id, false, "", true).is_err());
        assert!(guardrails::resolve(&state, "input-test", id, false, "test-host", false).is_err());
        assert!(transport.writes.lock().unwrap().is_empty());
        guardrails::resolve(&state, "input-test", id, false, "test-host", true).unwrap();
        assert_eq!(
            transport.writes.lock().unwrap()[0],
            b"echo public\rWrite-Output ok"
        );
        guardrails::write(&state, "input-test", vec![3], false, false).unwrap();
        let blocked = input_review(
            guardrails::write(
                &state,
                "input-test",
                b"Format-Volume -DriveLetter D".to_vec(),
                true,
                false,
            )
            .unwrap(),
        );
        assert_eq!(blocked["severity"], "block");
        let logs = std::fs::read_to_string(
            fixture
                .path
                .join("diagnostics")
                .join("iristty-events.jsonl"),
        )
        .unwrap();
        for event in ["guardrail.warned", "guardrail.blocked", "paste.sanitized"] {
            assert!(logs.contains(event));
        }
        for text in [
            "DUMMY_TOKEN",
            "echo public",
            "Write-Output",
            "Format-Volume",
        ] {
            assert!(!logs.contains(text), "{text}");
        }
        guardrails::resolve(
            &state,
            "input-test",
            blocked["id"].as_str().unwrap(),
            true,
            "",
            false,
        )
        .unwrap();
        let empty = input_review(
            guardrails::write(&state, "input-test", b"\x1b[2J".to_vec(), true, false).unwrap(),
        );
        assert_eq!(empty["hasSendableInput"], false);
        assert!(guardrails::resolve(
            &state,
            "input-test",
            empty["id"].as_str().unwrap(),
            false,
            "test-host",
            true
        )
        .is_err());
    }

    #[test]
    fn guardrail_preserves_bracketed_paste_and_requests_review_for_untracked_history() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let transport = input_transport(&state, false);
        let review = input_review(
            guardrails::write(
                &state,
                "input-test",
                b"echo one\necho two".to_vec(),
                true,
                true,
            )
            .unwrap(),
        );
        assert_eq!(review["severity"], "warn");
        guardrails::resolve(
            &state,
            "input-test",
            review["id"].as_str().unwrap(),
            false,
            "",
            false,
        )
        .unwrap();
        assert_eq!(
            transport.writes.lock().unwrap()[0],
            b"\x1b[200~echo one\recho two\x1b[201~"
        );
        guardrails::write(&state, "input-test", vec![3], false, false).unwrap();
        guardrails::write(&state, "input-test", b"\x1b[A".to_vec(), false, false).unwrap();
        let review = input_review(
            guardrails::write(&state, "input-test", b"\r".to_vec(), false, false).unwrap(),
        );
        assert!(review["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding == "untrackedInput"));
        assert!(review["sanitizedPreview"]
            .as_str()
            .unwrap()
            .trim()
            .is_empty());
        assert_eq!(review["hasSendableInput"], true);
    }

    #[test]
    fn guardrail_failed_confirmation_write_cannot_replay_partial_input() {
        let fixture = TestApp::new();
        let state = fixture.state();
        let transport = input_transport(&state, false);
        let review = input_review(
            guardrails::write(
                &state,
                "input-test",
                b"echo one\necho two".to_vec(),
                true,
                false,
            )
            .unwrap(),
        );
        transport.fail.store(true, Ordering::Relaxed);
        let id = review["id"].as_str().unwrap();
        assert!(guardrails::resolve(&state, "input-test", id, false, "", false).is_err());
        assert!(guardrails::resolve(&state, "input-test", id, false, "", false).is_err());
        assert_eq!(transport.writes.lock().unwrap().len(), 1);
        guardrails::resolve(&state, "input-test", id, true, "", false).unwrap();
    }

    #[test]
    fn guardrail_rechecks_extension_policy_before_a_confirmed_write() {
        struct ChangingPolicy(Arc<std::sync::atomic::AtomicBool>);
        impl SessionGuardrailHook for ChangingPolicy {
            fn evaluate_input(
                &self,
                _: &str,
                _: Option<&str>,
                _: &str,
            ) -> iristty_hooks::GuardrailDecision {
                if self.0.load(Ordering::Relaxed) {
                    iristty_hooks::GuardrailDecision::Deny {
                        reason: "DUMMY_PRIVATE_POLICY".to_string(),
                    }
                } else {
                    iristty_hooks::GuardrailDecision::RequireConfirmation {
                        warning: "DUMMY_PRIVATE_POLICY".to_string(),
                        require_hostname_input: true,
                    }
                }
            }
            fn setting_lock_status(&self, key: &str) -> iristty_hooks::PolicyLockStatus {
                DefaultOssHooks.setting_lock_status(key)
            }
        }
        let denied = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut fixture = TestApp::new();
        Arc::get_mut(fixture.state.as_mut().unwrap())
            .unwrap()
            .guardrail_hook = Arc::new(ChangingPolicy(denied.clone()));
        let state = fixture.state();
        let transport = input_transport(&state, false);
        let review = input_review(
            guardrails::write(&state, "input-test", b"echo ok".to_vec(), true, false).unwrap(),
        );
        denied.store(true, Ordering::Relaxed);
        assert!(guardrails::resolve(
            &state,
            "input-test",
            review["id"].as_str().unwrap(),
            false,
            "test-host",
            false
        )
        .is_err());
        assert!(transport.writes.lock().unwrap().is_empty());
        let logs = std::fs::read_to_string(
            fixture
                .path
                .join("diagnostics")
                .join("iristty-events.jsonl"),
        )
        .unwrap();
        assert!(logs.contains("guardrail.blocked"));
        assert!(!logs.contains("DUMMY_PRIVATE_POLICY"));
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
