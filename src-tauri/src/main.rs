#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use iristty_core::pty::{LocalPtyHandle, TerminalDimensions};
use iristty_hooks::{DefaultOssHooks, GuardrailDecision, SessionGuardrailHook};
use serde::Serialize;
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::Channel;
use tauri::State;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

struct AppState {
    sessions: Mutex<HashMap<String, LocalPtyHandle>>,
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
    on_output: Channel<Vec<u8>>,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let session_id = format!("local-{}", NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed));
    let (handle, mut reader) =
        LocalPtyHandle::spawn_default_shell(TerminalDimensions { cols, rows })
            .map_err(|e| e.to_string())?;

    {
        let mut map = state
            .sessions
            .lock()
            .map_err(|_| "session map lock poisoned".to_string())?;
        map.insert(session_id.clone(), handle);
    }

    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if on_output.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    Ok(session_id)
}

#[tauri::command]
fn write_session_input(
    session_id: String,
    data: Vec<u8>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if let Ok(text) = std::str::from_utf8(&data) {
        if let GuardrailDecision::Deny { reason } =
            state.guardrail_hook.evaluate_input("localhost", Some("local"), text)
        {
            return Err(format!("Blocked by guardrail: {reason}"));
        }
    }

    let map = state
        .sessions
        .lock()
        .map_err(|_| "session map lock poisoned".to_string())?;
    let handle = map
        .get(&session_id)
        .ok_or_else(|| format!("session not found: {session_id}"))?;
    handle.write_bytes(&data).map_err(|e| e.to_string())
}

#[tauri::command]
fn resize_session(
    session_id: String,
    cols: u16,
    rows: u16,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let map = state
        .sessions
        .lock()
        .map_err(|_| "session map lock poisoned".to_string())?;
    let handle = map
        .get(&session_id)
        .ok_or_else(|| format!("session not found: {session_id}"))?;
    handle
        .resize(TerminalDimensions { cols, rows })
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn close_session(session_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let mut map = state
        .sessions
        .lock()
        .map_err(|_| "session map lock poisoned".to_string())?;
    map.remove(&session_id);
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
