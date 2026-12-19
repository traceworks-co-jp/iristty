use crate::AppState;
use iristty_core::diagnostics::LogLevel;
use iristty_core::session::SessionTransport;
use iristty_core::sftp::{SftpDirectory, SftpEntry};
use iristty_core::sftp_manager::{SavePolicy, SaveReview, SftpManager, SftpRequest, SftpResponse};
use serde::Deserialize;
use serde_json::json;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{ipc::Channel, State};
use zeroize::Zeroizing;

static SIDEBAR_WIDTH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
const SIDEBAR_WIDTH_MIN: u16 = 200;
const SIDEBAR_WIDTH_MAX: u16 = 640;

#[tauri::command]
pub async fn sftp_download_destination(local: String, filename: String) -> Result<String, String> {
    let local = PathBuf::from(local);
    iristty_core::sftp_manager::validate_local_filename(&filename)?;
    let metadata = tokio::fs::metadata(&local)
        .await
        .map_err(|error| format!("cannot access the selected download folder: {error}"))?;
    if !metadata.is_dir() {
        return Err("the selected download folder is no longer a directory".into());
    }
    iristty_core::sftp_manager::download_destination(&local, &filename)
        .await?
        .into_os_string()
        .into_string()
        .map_err(|_| "local path is not valid Unicode".into())
}

#[tauri::command]
pub async fn sftp_open_download_folder(folder: String) -> Result<(), String> {
    let path = PathBuf::from(folder);
    if !path.is_absolute() {
        return Err("local folder path must be absolute".into());
    }
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|error| format!("cannot access the download folder: {error}"))?;
    if !metadata.is_dir() {
        return Err("the download folder is no longer a directory".into());
    }
    #[cfg(target_os = "windows")]
    let program = "explorer.exe";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "linux")]
    let program = "xdg-open";
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        std::process::Command::new(program)
            .arg(path)
            .spawn()
            .map_err(|error| format!("cannot open the file manager: {error}"))?;
        Ok(())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    Err("opening a file manager is not supported on this platform".into())
}

#[tauri::command]
pub fn get_sidebar_width(state: State<'_, AppState>) -> Result<Option<u16>, String> {
    let _guard = SIDEBAR_WIDTH_LOCK
        .lock()
        .map_err(|_| "sidebar settings lock poisoned")?;
    let content = match std::fs::read_to_string(state.data_dir.join("sidebar_width")) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read sidebar width: {error}")),
    };
    let width: u16 = content
        .trim()
        .parse()
        .map_err(|_| "invalid saved sidebar width")?;
    if !(SIDEBAR_WIDTH_MIN..=SIDEBAR_WIDTH_MAX).contains(&width) {
        return Err("saved sidebar width is out of range".into());
    }
    Ok(Some(width))
}

#[tauri::command]
pub fn set_sidebar_width(width: u16, state: State<'_, AppState>) -> Result<(), String> {
    if !(SIDEBAR_WIDTH_MIN..=SIDEBAR_WIDTH_MAX).contains(&width) {
        return Err("sidebar width is out of range".into());
    }
    let _guard = SIDEBAR_WIDTH_LOCK
        .lock()
        .map_err(|_| "sidebar settings lock poisoned")?;
    std::fs::write(state.data_dir.join("sidebar_width"), width.to_string())
        .map_err(|error| format!("cannot save sidebar width: {error}"))
}

fn transport(state: &AppState, session_id: &str) -> Result<Arc<dyn SessionTransport>, String> {
    if state.exit_phase.load(Ordering::Acquire) != 0 {
        return Err("application is shutting down".into());
    }
    state
        .sessions
        .lock()
        .map_err(|_| "session map lock poisoned")?
        .get(session_id)
        .cloned()
        .ok_or_else(|| "SSH session is no longer available".into())
}

fn manager(state: &AppState, session_id: &str) -> Result<Arc<SftpManager>, String> {
    transport(state, session_id)?
        .sftp()
        .ok_or_else(|| "SFTP requires an SSH session".into())
}

async fn logged<T>(
    state: &AppState,
    session_id: &str,
    operation: &'static str,
    future: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    state.diagnostics.record(
        LogLevel::Info,
        "iristty_desktop::sftp",
        "sftp.started",
        Some(session_id),
        None,
        "SFTP operation started",
        None,
        json!({ "operation": operation }),
    );
    let result = future.await;
    state.diagnostics.record(
        if result.is_ok() {
            LogLevel::Info
        } else {
            LogLevel::Error
        },
        "iristty_desktop::sftp",
        if result.is_ok() {
            "sftp.completed"
        } else {
            "sftp.error"
        },
        Some(session_id),
        None,
        if result.is_ok() {
            "SFTP operation completed"
        } else {
            "SFTP operation failed"
        },
        None,
        json!({ "operation": operation }),
    );
    result
}

#[tauri::command]
pub async fn sftp_list(
    session_id: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<SftpDirectory, String> {
    logged(&state, &session_id, "list", async {
        match manager(&state, &session_id)?
            .request(SftpRequest::List(path))
            .await?
        {
            SftpResponse::Directory(directory) => Ok(directory),
            _ => Err("unexpected SFTP response".into()),
        }
    })
    .await
}

#[tauri::command]
pub async fn sftp_stat(
    session_id: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<SftpEntry, String> {
    logged(&state, &session_id, "stat", async {
        match manager(&state, &session_id)?
            .request(SftpRequest::Stat(path))
            .await?
        {
            SftpResponse::Entry(entry) => Ok(entry),
            _ => Err("unexpected SFTP response".into()),
        }
    })
    .await
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Mutation {
    Mkdir { path: String },
    Rename { from: String, to: String },
    Remove { path: String },
    Chmod { path: String, mode: u32 },
}

#[tauri::command]
pub async fn sftp_mutate(
    session_id: String,
    action: Mutation,
    state: State<'_, AppState>,
) -> Result<(), String> {
    logged(&state, &session_id, "modify", async {
        let request = match action {
            Mutation::Mkdir { path } => SftpRequest::Mkdir(path),
            Mutation::Rename { from, to } => SftpRequest::Rename(from, to),
            Mutation::Remove { path } => SftpRequest::Remove(path),
            Mutation::Chmod { path, mode } => SftpRequest::Chmod(path, mode),
        };
        match manager(&state, &session_id)?.request(request).await? {
            SftpResponse::Done => Ok(()),
            _ => Err("unexpected SFTP response".into()),
        }
    })
    .await
}

#[tauri::command]
pub async fn sftp_read(
    session_id: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    logged(&state, &session_id, "read", async {
        match manager(&state, &session_id)?
            .request(SftpRequest::Read(path))
            .await?
        {
            SftpResponse::Text(text) => Ok(text),
            _ => Err("unexpected SFTP response".into()),
        }
    })
    .await
}

#[tauri::command]
pub async fn sftp_prepare_save(
    session_id: String,
    path: String,
    original: String,
    content: String,
    state: State<'_, AppState>,
) -> Result<SaveReview, String> {
    logged(&state, &session_id, "prepare_save", async {
        let transport = transport(&state, &session_id)?;
        let manager = transport.sftp().ok_or("SFTP requires an SSH session")?;
        let policy = SavePolicy::for_environment(transport.environment_tag());
        manager
            .prepare_save(
                path,
                Zeroizing::new(original),
                Zeroizing::new(content),
                transport.host_label().to_string(),
                policy,
            )
            .await
    })
    .await
}

#[tauri::command]
pub async fn sftp_resolve_save(
    session_id: String,
    review_id: String,
    approve: bool,
    host: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    logged(&state, &session_id, "resolve_save", async {
        manager(&state, &session_id)?
            .resolve_save(&review_id, approve, &host)
            .await
    })
    .await
}

struct TransferLease {
    manager: Arc<SftpManager>,
    id: String,
}

impl Drop for TransferLease {
    fn drop(&mut self) {
        let _ = self.manager.cancel_transfer(&self.id);
        let _ = self.manager.end_transfer(&self.id);
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Direction {
    Upload,
    Download,
}

#[tauri::command]
pub async fn sftp_transfer(
    session_id: String,
    transfer_id: String,
    direction: Direction,
    remote: String,
    local: String,
    exact_local: Option<bool>,
    progress: Channel<u64>,
    state: State<'_, AppState>,
) -> Result<u64, String> {
    logged(&state, &session_id, "transfer", async {
        let manager = manager(&state, &session_id)?;
        let cancelled = manager.begin_transfer(transfer_id.clone())?;
        let lease = TransferLease {
            manager: Arc::clone(&manager),
            id: transfer_id,
        };
        let callback = Arc::new(move |bytes| {
            let _ = progress.send(bytes);
        });
        let request = match direction {
            Direction::Upload => SftpRequest::Upload {
                remote,
                local: local.into(),
                cancelled,
                progress: callback,
            },
            Direction::Download => SftpRequest::Download {
                remote,
                local: local.into(),
                exact_local: exact_local.unwrap_or(false),
                cancelled,
                progress: callback,
            },
        };
        let result = manager.request(request).await;
        manager.end_transfer(&lease.id)?;
        match result? {
            SftpResponse::Bytes(bytes) => Ok(bytes),
            _ => Err("unexpected SFTP response".into()),
        }
    })
    .await
}

#[tauri::command]
pub async fn sftp_cancel_transfer(
    session_id: String,
    transfer_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    logged(&state, &session_id, "cancel", async {
        manager(&state, &session_id)?.cancel_transfer(&transfer_id)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn download_destination_rejects_paths_in_names_and_missing_folders() {
        let folder = std::env::temp_dir().to_string_lossy().into_owned();
        let destination = sftp_download_destination(folder.clone(), "renamed.txt".into())
            .await
            .unwrap();
        assert_eq!(
            PathBuf::from(destination),
            PathBuf::from(&folder).join("renamed.txt")
        );
        for name in [
            "../escape",
            r"folder\escape",
            "/absolute",
            "file:stream",
            "..",
        ] {
            assert!(sftp_download_destination(folder.clone(), name.into())
                .await
                .is_err());
        }
        assert!(sftp_download_destination(
            PathBuf::from(folder)
                .join("iristty-missing-folder-for-test")
                .to_string_lossy()
                .into_owned(),
            "file".into()
        )
        .await
        .is_err());
        assert!(sftp_open_download_folder("relative".into()).await.is_err());
    }
}
