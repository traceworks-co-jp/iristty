#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use iristty_core::pty::{LocalPtyHandle, TerminalDimensions};
use iristty_hooks::{DefaultOssHooks, GuardrailDecision, SessionGuardrailHook};
use serde::Serialize;
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::{Channel, InvokeBody, Request, Response};
use tauri::{AppHandle, Manager, State};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

struct AppState {
    sessions: Mutex<HashMap<String, Arc<LocalPtyHandle>>>,
    guardrail_hook: Arc<dyn SessionGuardrailHook>,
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

    let shared_handle = Arc::new(handle);
    {
        let mut map = state
            .sessions
            .lock()
            .map_err(|_| "session map lock poisoned".to_string())?;
        map.insert(session_id.clone(), Arc::clone(&shared_handle));
    }

    let reader_session_id = session_id.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut end_reason: Option<String> = None;

        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if on_output.send(Response::new(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    end_reason = Some(err.to_string());
                    break;
                }
            }
        }

        // ストリーム終了時：セッションマップから確実に除去し、ロック解放後にプロセスを回収する
        let removed = {
            let app_state = app.state::<AppState>();
            let x = if let Ok(mut map) = app_state.sessions.lock() {
                map.remove(&reader_session_id)
            } else {
                None
            };
            x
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

    if let Ok(text) = std::str::from_utf8(&payload) {
        match state
            .guardrail_hook
            .evaluate_input("localhost", Some("local"), text)
        {
            GuardrailDecision::Allow => {}
            GuardrailDecision::Deny { reason } => {
                return Err(format!("Blocked by guardrail: {reason}"));
            }
            GuardrailDecision::RequireConfirmation { warning, .. } => {
                return Err(format!("Confirmation required: {warning}"));
            }
        }
    }

    // グローバルMapロックは Arc クローンの一瞬だけ保持し、すぐ解放する
    let handle = {
        let map = state
            .sessions
            .lock()
            .map_err(|_| "session map lock poisoned".to_string())?;
        map.get(&session_id)
            .cloned()
            .ok_or_else(|| format!("session not found: {session_id}"))?
    };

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

    tauri::Builder::default()
        .manage(AppState {
            sessions: Mutex::new(HashMap::new()),
            guardrail_hook: Arc::new(DefaultOssHooks),
            portable_mode,
            data_dir,
        })
        .invoke_handler(tauri::generate_handler![
            get_runtime_info,
            spawn_local_session,
            write_session_input,
            resize_session,
            close_session,
        ])
        .run(tauri::generate_context!())
        .expect("error while running IrisTTY desktop application");
}
