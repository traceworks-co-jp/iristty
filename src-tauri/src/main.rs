#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use iristty_core::logger::{LogSearchHit, LoggedSessionSummary, SessionLogStream, StructuredLogger};
use iristty_core::pty::{LocalPtyHandle, TerminalDimensions};
use iristty_core::session::{SessionTransport, TransportError};
use iristty_core::ssh::{SshAuthMethod, SshConnectRequest, SshSessionHandle};
use iristty_hooks::{DefaultOssHooks, GuardrailDecision, SessionGuardrailHook};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::{Channel, InvokeBody, Request, Response};
use tauri::{AppHandle, Manager, State};
use zeroize::Zeroizing;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

struct AppState {
    sessions: Mutex<HashMap<String, Arc<dyn SessionTransport>>>,
    guardrail_hook: Arc<dyn SessionGuardrailHook>,
    logger: Arc<StructuredLogger>,
    portable_mode: bool,
    data_dir: PathBuf,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeInfo {
    version: &'static str,
    portable_mode: bool,
    data_dir: String,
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

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum SshSpawnOutcome {
    #[serde(rename_all = "camelCase")]
    Connected {
        session_id: String,
    },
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
    }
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
    let session_id = format!("local-{}", NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed));
    let (handle, mut reader) =
        LocalPtyHandle::spawn_default_shell(TerminalDimensions { cols, rows })
            .map_err(|e| e.to_string())?;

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
            let _ = on_closed.send(SessionClosedEvent {
                session_id: reader_session_id,
                reason: end_reason,
            });
        }
    });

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
    let host_label = format!("{}@{}:{}", payload.username.trim(), payload.host.trim(), payload.port);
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
        }) => Ok(SshSpawnOutcome::HostKeyVerificationRequired {
            host_port,
            algorithm,
            fingerprint_sha256,
        }),
        Err(err) => Err(err.to_string()),
    }
}

#[tauri::command]
async fn write_session_input(request: Request<'_>, state: State<'_, AppState>) -> Result<(), String> {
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
async fn close_session(session_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let removed = {
        let mut map = state
            .sessions
            .lock()
            .map_err(|_| "session map lock poisoned".to_string())?;
        map.remove(&session_id)
    };
    if let Some(handle) = removed {
        tauri::async_runtime::spawn_blocking(move || {
            handle.shutdown();
        })
        .await
        .map_err(|e| e.to_string())?;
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

    tauri::Builder::default()
        .manage(AppState {
            sessions: Mutex::new(HashMap::new()),
            guardrail_hook: Arc::new(DefaultOssHooks),
            logger,
            portable_mode,
            data_dir,
        })
        .invoke_handler(tauri::generate_handler![
            get_runtime_info,
            list_logged_sessions,
            search_session_logs,
            spawn_local_session,
            spawn_ssh_session,
            write_session_input,
            resize_session,
            close_session,
        ])
        .run(tauri::generate_context!())
        .expect("error while running IrisTTY desktop application");
}
