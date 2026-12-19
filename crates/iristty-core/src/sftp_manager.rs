use crate::port_forward::SshConnection;
use crate::sftp::{SftpDirectory, SftpEntry, SftpError, SftpFilesystem};
use russh::{client, Channel, ChannelMsg};
use russh_sftp::client::SftpSession;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(10);
static NEXT_REVIEW: AtomicU64 = AtomicU64::new(1);

pub fn validate_local_filename(name: &str) -> Result<(), String> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', ':', '\0']) {
        return Err("invalid local filename".into());
    }
    Ok(())
}

pub async fn download_destination(local: &Path, remote: &str) -> Result<PathBuf, String> {
    if !local.is_absolute() {
        return Err("local path must be absolute".into());
    }
    let metadata = match tokio::fs::metadata(local).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(local.to_path_buf())
        }
        Err(error) => return Err(format!("cannot inspect the local download path: {error}")),
    };
    if !metadata.is_dir() {
        return Ok(local.to_path_buf());
    }
    let name = remote.rsplit('/').next().unwrap_or("");
    validate_local_filename(name)?;
    Ok(local.join(name))
}

#[cfg(test)]
mod local_path_tests {
    use super::*;

    #[tokio::test]
    async fn directory_destinations_append_only_safe_remote_names() {
        let directory = std::env::temp_dir();
        assert_eq!(
            download_destination(&directory, "docs/report.txt")
                .await
                .unwrap(),
            directory.join("report.txt")
        );
        for name in ["..", "", r"folder\escape", "file:stream"] {
            assert!(download_destination(&directory, name).await.is_err());
        }
        for name in [
            "../escape",
            "/absolute",
            r"folder\escape",
            "file:stream",
            ".",
            "..",
            "",
        ] {
            assert!(validate_local_filename(name).is_err());
        }
        assert!(download_destination(Path::new("relative"), "file")
            .await
            .is_err());
        let file = directory.join("iristty-nonexistent-destination-test");
        assert_eq!(download_destination(&file, "file").await.unwrap(), file);
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveReview {
    pub id: String,
    pub destination: String,
    pub require_host: bool,
}

#[derive(Clone, Copy)]
pub enum SavePolicy {
    Confirm,
    ConfirmDestination,
}

impl SavePolicy {
    pub fn for_environment(environment: Option<&str>) -> Self {
        match environment {
            Some("development" | "staging" | "local") => Self::Confirm,
            _ => Self::ConfirmDestination,
        }
    }

    fn requires_destination(self) -> bool {
        matches!(self, Self::ConfirmDestination)
    }
}

struct PendingSave {
    id: String,
    path: String,
    original: zeroize::Zeroizing<String>,
    content: zeroize::Zeroizing<String>,
    destination: String,
    policy: SavePolicy,
}

pub enum SftpRequest {
    List(String),
    Stat(String),
    Read(String),
    Mkdir(String),
    Rename(String, String),
    Remove(String),
    Chmod(String, u32),
    Save {
        path: String,
        original: zeroize::Zeroizing<String>,
        content: zeroize::Zeroizing<String>,
    },
    Download {
        remote: String,
        local: PathBuf,
        exact_local: bool,
        cancelled: watch::Receiver<bool>,
        progress: Arc<dyn Fn(u64) + Send + Sync>,
    },
    Upload {
        remote: String,
        local: PathBuf,
        cancelled: watch::Receiver<bool>,
        progress: Arc<dyn Fn(u64) + Send + Sync>,
    },
}

pub enum SftpResponse {
    Directory(SftpDirectory),
    Entry(SftpEntry),
    Text(String),
    Bytes(u64),
    Done,
}

struct Command {
    request: SftpRequest,
    result: oneshot::Sender<Result<SftpResponse, String>>,
}

pub struct SftpManager {
    commands: mpsc::Sender<Command>,
    stop: watch::Sender<bool>,
    transfers: Mutex<Option<(String, watch::Sender<bool>)>>,
    pending_save: Mutex<Option<PendingSave>>,
    worker: tokio::sync::Mutex<Option<JoinHandle<Result<(), String>>>>,
}

impl SftpManager {
    pub(crate) fn new(connection: SshConnection, stop: watch::Sender<bool>) -> Self {
        let (commands, receiver) = mpsc::channel(16);
        let worker = tokio::spawn(run(connection, stop.clone(), receiver));
        Self {
            commands,
            stop,
            transfers: Mutex::new(None),
            pending_save: Mutex::new(None),
            worker: tokio::sync::Mutex::new(Some(worker)),
        }
    }

    pub fn begin_transfer(&self, id: String) -> Result<watch::Receiver<bool>, String> {
        if id.is_empty() || id.len() > 128 {
            return Err("invalid transfer identifier".into());
        }
        let mut current = self
            .transfers
            .lock()
            .map_err(|_| "transfer lock poisoned")?;
        if *self.stop.borrow() {
            return Err("SSH session is closed".into());
        }
        if current.is_some() {
            return Err("another transfer is already running".into());
        }
        let (sender, receiver) = watch::channel(false);
        *current = Some((id, sender));
        Ok(receiver)
    }

    pub fn end_transfer(&self, id: &str) -> Result<(), String> {
        let mut current = self
            .transfers
            .lock()
            .map_err(|_| "transfer lock poisoned")?;
        if current.as_ref().is_some_and(|(active, _)| active == id) {
            *current = None;
        }
        Ok(())
    }

    pub fn cancel_transfer(&self, id: &str) -> Result<(), String> {
        let current = self
            .transfers
            .lock()
            .map_err(|_| "transfer lock poisoned")?;
        let (_, sender) = current
            .as_ref()
            .filter(|(active, _)| active == id)
            .ok_or("transfer is no longer active")?;
        sender.send_replace(true);
        Ok(())
    }

    pub async fn request(&self, request: SftpRequest) -> Result<SftpResponse, String> {
        if *self.stop.borrow() {
            return Err("SSH session is closed".into());
        }
        let (result, received) = oneshot::channel();
        self.commands
            .send(Command { request, result })
            .await
            .map_err(|_| "SFTP worker is closed".to_string())?;
        received
            .await
            .map_err(|_| "SFTP worker stopped before responding".to_string())?
    }

    pub async fn prepare_save(
        &self,
        path: String,
        original: zeroize::Zeroizing<String>,
        content: zeroize::Zeroizing<String>,
        destination: String,
        policy: SavePolicy,
    ) -> Result<SaveReview, String> {
        crate::sftp_safety::editor_text(content.as_bytes()).map_err(|error| error.to_string())?;
        let current = match self.request(SftpRequest::Read(path.clone())).await? {
            SftpResponse::Text(text) => zeroize::Zeroizing::new(text),
            _ => return Err("unexpected SFTP response".into()),
        };
        if *current != *original {
            return Err(SftpError::Conflict.to_string());
        }
        let mut pending = self
            .pending_save
            .lock()
            .map_err(|_| "save review lock poisoned")?;
        if *self.stop.borrow() {
            return Err("SSH session is closed".into());
        }
        if pending.is_some() {
            return Err("finish the current save confirmation first".into());
        }
        let id = format!("sftp-save-{}", NEXT_REVIEW.fetch_add(1, Ordering::Relaxed));
        *pending = Some(PendingSave {
            id: id.clone(),
            path,
            original,
            content,
            destination: destination.clone(),
            policy,
        });
        Ok(SaveReview {
            id,
            destination,
            require_host: policy.requires_destination(),
        })
    }

    pub async fn resolve_save(&self, id: &str, approve: bool, host: &str) -> Result<(), String> {
        let pending = {
            let mut slot = self
                .pending_save
                .lock()
                .map_err(|_| "save review lock poisoned")?;
            let review = slot
                .as_ref()
                .filter(|review| review.id == id)
                .ok_or("save review is no longer available")?;
            if approve && review.policy.requires_destination() && host != review.destination {
                return Err("the destination confirmation does not match".into());
            }
            slot.take().ok_or("save review is no longer available")?
        };
        if !approve {
            return Ok(());
        }
        match self
            .request(SftpRequest::Save {
                path: pending.path,
                original: pending.original,
                content: pending.content,
            })
            .await?
        {
            SftpResponse::Done => Ok(()),
            _ => Err("unexpected SFTP response".into()),
        }
    }
    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        self.stop.send_replace(true);
        let mut error = None;
        match self.transfers.lock() {
            Ok(transfers) => {
                if let Some((_, sender)) = transfers.as_ref() {
                    sender.send_replace(true);
                }
            }
            Err(_) => error = Some("transfer lock poisoned".to_string()),
        }
        match self.pending_save.lock() {
            Ok(mut pending) => {
                pending.take();
            }
            Err(_) => error = Some("save review lock poisoned".to_string()),
        }
        let worker = self.worker.lock().await.take();
        if let Some(worker) = worker {
            let result = worker
                .await
                .map_err(|error| format!("SFTP worker failed: {error}"))?;
            result?;
        }
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

struct OpenGuard {
    stop: watch::Sender<bool>,
    pending: bool,
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        if self.pending {
            self.stop.send_replace(true);
        }
    }
}

struct Connected {
    fs: SftpFilesystem,
    stop: watch::Sender<bool>,
    bridge: JoinHandle<Result<(), String>>,
}

async fn bridge(
    mut channel: Channel<client::Msg>,
    stream: tokio::io::DuplexStream,
    mut stop: watch::Receiver<bool>,
) -> Result<(), String> {
    let result = {
        let (mut incoming, mut outgoing) = tokio::io::split(stream);
        let mut writer = channel.make_writer();
        let mut reader = channel.make_reader();
        tokio::select! {
            _ = stop.wait_for(|value| *value) => Ok(()),
            result = async {
                tokio::try_join!(
                    async { tokio::io::copy(&mut incoming, &mut writer).await?; writer.shutdown().await },
                    async { tokio::io::copy(&mut reader, &mut outgoing).await?; outgoing.shutdown().await },
                )?;
                Ok::<(), std::io::Error>(())
            } => result.map_err(|error| error.to_string()),
        }
    };
    timeout(TIMEOUT, channel.close())
        .await
        .map_err(|_| "timed out closing SFTP SSH channel".to_string())?
        .map_err(|error| format!("failed to close SFTP SSH channel: {error}"))?;
    result
}

async fn connect(
    connection: &SshConnection,
    stop: &watch::Sender<bool>,
) -> Result<Connected, String> {
    let mut guard = OpenGuard {
        stop: stop.clone(),
        pending: false,
    };
    let opened = timeout(TIMEOUT, async {
        let connection = connection.lock().await;
        guard.pending = true;
        let result = connection.channel_open_session().await;
        guard.pending = false;
        result
    })
    .await;
    let mut channel = opened
        .map_err(|_| "timed out opening SFTP SSH channel".to_string())?
        .map_err(|error| format!("failed to open SFTP SSH channel: {error}"))?;
    let subsystem = timeout(TIMEOUT, async {
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|error| error.to_string())?;
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Success) => return Ok(()),
                Some(ChannelMsg::Failure) => {
                    return Err("server rejected SFTP subsystem".to_string())
                }
                Some(ChannelMsg::Close) | None => return Err("SFTP SSH channel closed".to_string()),
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| Err("timed out requesting SFTP subsystem".into()));
    if let Err(error) = subsystem {
        let close = timeout(TIMEOUT, channel.close())
            .await
            .map_err(|_| format!("{error}; timed out closing SFTP SSH channel"))?;
        close.map_err(|close| format!("{error}; closing channel failed: {close}"))?;
        return Err(error);
    }
    let (stream, peer) = tokio::io::duplex(64 * 1024);
    let (bridge_stop, bridge_stopped) = watch::channel(false);
    let bridge = tokio::spawn(bridge(channel, peer, bridge_stopped));
    let initialized = timeout(TIMEOUT, async {
        let session = SftpSession::new(stream)
            .await
            .map_err(|error| error.to_string())?;
        SftpFilesystem::new(session)
            .await
            .map_err(|error| error.to_string())
    })
    .await
    .unwrap_or_else(|_| Err("timed out initializing SFTP".into()));
    match initialized {
        Ok(fs) => Ok(Connected {
            fs,
            stop: bridge_stop,
            bridge,
        }),
        Err(error) => {
            bridge_stop.send_replace(true);
            match bridge.await {
                Ok(Ok(())) => Err(error),
                Ok(Err(close)) => Err(format!("{error}; channel cleanup failed: {close}")),
                Err(close) => Err(format!("{error}; channel task failed: {close}")),
            }
        }
    }
}

async fn execute(fs: &SftpFilesystem, request: SftpRequest) -> Result<SftpResponse, String> {
    match request {
        SftpRequest::List(path) => fs
            .readdir(&path)
            .await
            .map(SftpResponse::Directory)
            .map_err(|e| e.to_string()),
        SftpRequest::Stat(path) => fs
            .stat(&path)
            .await
            .map(SftpResponse::Entry)
            .map_err(|e| e.to_string()),
        SftpRequest::Read(path) => fs
            .read_editor(&path)
            .await
            .map(SftpResponse::Text)
            .map_err(|e| e.to_string()),
        SftpRequest::Mkdir(path) => fs
            .mkdir(&path)
            .await
            .map(|_| SftpResponse::Done)
            .map_err(|e| e.to_string()),
        SftpRequest::Rename(from, to) => fs
            .rename(&from, &to)
            .await
            .map(|_| SftpResponse::Done)
            .map_err(|e| e.to_string()),
        SftpRequest::Remove(path) => fs
            .remove(&path)
            .await
            .map(|_| SftpResponse::Done)
            .map_err(|e| e.to_string()),
        SftpRequest::Chmod(path, mode) => fs
            .chmod(&path, mode)
            .await
            .map(|_| SftpResponse::Done)
            .map_err(|e| e.to_string()),
        SftpRequest::Save {
            path,
            original,
            content,
        } => fs
            .save_editor(&path, &original, &content)
            .await
            .map(|_| SftpResponse::Done)
            .map_err(|e| e.to_string()),
        SftpRequest::Download {
            remote,
            local,
            exact_local,
            mut cancelled,
            progress,
        } => {
            if *cancelled.borrow() {
                return Err(SftpError::Cancelled.to_string());
            }
            let local = if exact_local {
                if !local.is_absolute() {
                    return Err("local path must be absolute".into());
                }
                local
            } else {
                download_destination(&local, &remote).await?
            };
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&local)
                .await
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        "local destination already exists".to_string()
                    } else {
                        format!("cannot create the local download file: {e}")
                    }
                })?;
            let result = fs
                .download(&remote, &mut file, &mut cancelled, |bytes| progress(bytes))
                .await;
            drop(file);
            match result {
                Ok(bytes) => Ok(SftpResponse::Bytes(bytes)),
                Err(error) => match tokio::fs::remove_file(local).await {
                    Ok(()) => Err(error.to_string()),
                    Err(cleanup) => Err(format!(
                        "{error}; failed to remove partial download: {cleanup}"
                    )),
                },
            }
        }
        SftpRequest::Upload {
            remote,
            local,
            mut cancelled,
            progress,
        } => {
            if *cancelled.borrow() {
                return Err(SftpError::Cancelled.to_string());
            }
            if !local.is_absolute() {
                return Err("local path must be absolute".into());
            }
            let metadata = tokio::fs::metadata(&local)
                .await
                .map_err(|e| format!("cannot access the local upload file: {e}"))?;
            if !metadata.is_file() {
                return Err("local upload path must refer to a file, not a directory".into());
            }
            let mut file = tokio::fs::File::open(local)
                .await
                .map_err(|e| format!("cannot open the local upload file: {e}"))?;
            fs.upload_new(&remote, &mut file, &mut cancelled, |bytes| progress(bytes))
                .await
                .map(SftpResponse::Bytes)
                .map_err(|e| e.to_string())
        }
    }
}

async fn run(
    connection: SshConnection,
    stop: watch::Sender<bool>,
    mut commands: mpsc::Receiver<Command>,
) -> Result<(), String> {
    let mut stopped = stop.subscribe();
    let mut connected: Option<Connected> = None;
    loop {
        if *stopped.borrow() {
            break;
        }
        let command = tokio::select! {
            biased;
            _ = stopped.wait_for(|value| *value) => break,
            command = commands.recv() => match command { Some(command) => command, None => break },
        };
        if connected.is_none() {
            match connect(&connection, &stop).await {
                Ok(session) => connected = Some(session),
                Err(error) => {
                    let _ = command.result.send(Err(error));
                    continue;
                }
            }
        }
        if *stopped.borrow() {
            let _ = command.result.send(Err("SSH session is closed".into()));
            break;
        }
        if let Some(session) = &connected {
            let result = execute(&session.fs, command.request).await;
            let _ = command.result.send(result);
        }
    }
    if let Some(session) = connected {
        let close = session.fs.close().await.map_err(|e| e.to_string());
        session.stop.send_replace(true);
        let bridge = session
            .bridge
            .await
            .map_err(|e| format!("SFTP bridge failed: {e}"))?;
        close?;
        bridge?;
    }
    Ok(())
}
