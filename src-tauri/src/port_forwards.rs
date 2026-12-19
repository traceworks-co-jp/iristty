use crate::AppState;
use iristty_core::diagnostics::LogLevel;
use iristty_core::port_forward::{ForwardConfig, ForwardError, ForwardRule, PortForwardManager};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::State;

fn manager(state: &AppState, session_id: &str) -> Result<Arc<PortForwardManager>, String> {
    let result = (|| {
        if state.exit_phase.load(Ordering::Acquire) != 0 {
            return Err("application is shutting down".to_string());
        }
        state
            .sessions
            .lock()
            .map_err(|_| "session map lock poisoned".to_string())?
            .get(session_id)
            .ok_or_else(|| "SSH session no longer exists".to_string())?
            .port_forwards()
            .ok_or_else(|| "port forwarding requires an SSH session".to_string())
    })();
    if result.is_err() {
        state.diagnostics.record(
            LogLevel::Error,
            "iristty_desktop::port_forwards",
            "port_forward.error",
            Some(session_id),
            None,
            "Port-forward command rejected",
            None,
            json!({ "code": "SESSION_UNAVAILABLE" }),
        );
    }
    result
}

fn finish<T>(
    state: &AppState,
    session_id: &str,
    result: Result<T, ForwardError>,
) -> Result<T, String> {
    result.map_err(|error| {
        state.diagnostics.record(
            LogLevel::Error,
            "iristty_desktop::port_forwards",
            "port_forward.error",
            Some(session_id),
            None,
            "Port-forward command failed",
            None,
            json!({ "code": error.code() }),
        );
        error.to_string()
    })
}

#[tauri::command]
pub async fn list_port_forwards(
    session_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<ForwardRule>, String> {
    finish(
        &state,
        &session_id,
        manager(&state, &session_id)?.list().await,
    )
}

#[tauri::command]
pub async fn add_port_forward(
    session_id: String,
    config: ForwardConfig,
    state: State<'_, AppState>,
) -> Result<ForwardRule, String> {
    finish(
        &state,
        &session_id,
        manager(&state, &session_id)?.add(config).await,
    )
}

#[tauri::command]
pub async fn start_port_forward(
    session_id: String,
    rule_id: String,
    state: State<'_, AppState>,
) -> Result<ForwardRule, String> {
    finish(
        &state,
        &session_id,
        manager(&state, &session_id)?.start(&rule_id).await,
    )
}

#[tauri::command]
pub async fn stop_port_forward(
    session_id: String,
    rule_id: String,
    state: State<'_, AppState>,
) -> Result<ForwardRule, String> {
    finish(
        &state,
        &session_id,
        manager(&state, &session_id)?.stop(&rule_id).await,
    )
}

#[tauri::command]
pub async fn delete_port_forward(
    session_id: String,
    rule_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    finish(
        &state,
        &session_id,
        manager(&state, &session_id)?.delete(&rule_id).await,
    )
}
