use crate::sftp_safety::{
    editor_text, ensure_within_home, relative_path, SftpSafetyError, MAX_EDIT_BYTES,
};
use russh_sftp::client::{error::Error as ClientError, SftpSession};
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use serde::Serialize;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{watch, Semaphore};
use tokio::time::{Duration, Instant};

#[derive(Debug, Error)]
pub enum SftpError {
    #[error(transparent)]
    Safety(#[from] SftpSafetyError),
    #[error("SFTP operation failed: {0}")]
    Protocol(#[from] ClientError),
    #[error("SFTP I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("the SFTP home directory cannot be modified")]
    HomeMutation,
    #[error("destination already exists")]
    DestinationExists,
    #[error("the file size was not supplied by the server")]
    SizeUnknown,
    #[error("the path does not identify a regular file")]
    NotRegularFile,
    #[error("permission bits must be between 0000 and 7777")]
    InvalidPermissions,
    #[error("another transfer is already running")]
    TransferBusy,
    #[error("transfer cancelled")]
    Cancelled,
    #[error("transfer cancellation channel closed")]
    CancellationUnavailable,
    #[error("transfer failed ({operation}); cleanup failed ({cleanup})")]
    Cleanup { operation: String, cleanup: String },
    #[error("remote file changed since it was opened; reload before saving")]
    Conflict,
    #[error("save failed after opening the file; the remote file may be incomplete: {0}")]
    SaveMayBePartial(String),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SftpEntry {
    pub name: String,
    pub kind: SftpEntryKind,
    pub size: Option<u64>,
    pub permissions: Option<u32>,
    pub modified_at_sec: Option<u32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SftpDirectory {
    pub canonical_path: String,
    pub entries: Vec<SftpEntry>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SftpEntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

fn entry(name: String, metadata: FileAttributes) -> SftpEntry {
    let kind = match metadata.file_type() {
        russh_sftp::protocol::FileType::File => SftpEntryKind::File,
        russh_sftp::protocol::FileType::Dir => SftpEntryKind::Directory,
        russh_sftp::protocol::FileType::Symlink => SftpEntryKind::Symlink,
        russh_sftp::protocol::FileType::Other => SftpEntryKind::Other,
    };
    SftpEntry {
        name,
        kind,
        size: metadata.size,
        permissions: metadata.permissions,
        modified_at_sec: metadata.mtime,
    }
}

/// Operations are confined using server canonicalization, subject to SFTP TOCTOU races.
pub struct SftpFilesystem {
    session: SftpSession,
    home: String,
    transfer: Semaphore,
}

impl SftpFilesystem {
    pub async fn new(session: SftpSession) -> Result<Self, SftpError> {
        let home = session.canonicalize(".").await?;
        ensure_within_home(&home, &home)?;
        Ok(Self {
            session,
            home,
            transfer: Semaphore::new(1),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh_sftp::protocol::{Attrs, Data, File, Handle, Name, OpenFlags, Status, Version};
    use russh_sftp::server;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    struct Server {
        opened: Arc<Mutex<Vec<String>>>,
    }

    impl server::Handler for Server {
        type Error = StatusCode;

        fn unimplemented(&self) -> Self::Error {
            StatusCode::OpUnsupported
        }

        async fn init(
            &mut self,
            _: u32,
            _: HashMap<String, String>,
        ) -> Result<Version, Self::Error> {
            Ok(Version::new())
        }

        async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
            let resolved = match path.as_str() {
                "." => "/home/user",
                "/home/user/outside-link" => "/outside/secret",
                "/home/user/inside-link" => "/home/user/text",
                "/home/user/outside-dir/file" => "/outside/file",
                _ => &path,
            };
            Ok(Name {
                id,
                files: vec![File::dummy(resolved)],
            })
        }

        async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
            let size = match path.as_str() {
                "/home/user/oversize" => MAX_EDIT_BYTES as u64 + 1,
                "/home/user/growing" => 1,
                "/home/user/text" => 4,
                _ => return Err(StatusCode::NoSuchFile),
            };
            Ok(Attrs {
                id,
                attrs: FileAttributes {
                    size: Some(size),
                    permissions: Some(0o100644),
                    ..Default::default()
                },
            })
        }

        async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
            let mode = match path.as_str() {
                "/home/user/inside-link" => 0o120777,
                "/home/user/text" | "/home/user/existing" => 0o100644,
                _ => return Err(StatusCode::NoSuchFile),
            };
            Ok(Attrs {
                id,
                attrs: FileAttributes {
                    permissions: Some(mode),
                    ..Default::default()
                },
            })
        }

        async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
            self.opened
                .lock()
                .unwrap()
                .push(format!("remove:{filename}"));
            Ok(Status {
                id,
                status_code: StatusCode::Ok,
                error_message: String::new(),
                language_tag: String::new(),
            })
        }

        async fn rename(
            &mut self,
            id: u32,
            oldpath: String,
            newpath: String,
        ) -> Result<Status, Self::Error> {
            self.opened
                .lock()
                .unwrap()
                .push(format!("rename:{oldpath}:{newpath}"));
            Ok(Status {
                id,
                status_code: StatusCode::Ok,
                error_message: String::new(),
                language_tag: String::new(),
            })
        }

        async fn open(
            &mut self,
            id: u32,
            filename: String,
            _: OpenFlags,
            _: FileAttributes,
        ) -> Result<Handle, Self::Error> {
            self.opened.lock().unwrap().push(filename.clone());
            Ok(Handle {
                id,
                handle: filename,
            })
        }

        async fn read(
            &mut self,
            id: u32,
            handle: String,
            offset: u64,
            len: u32,
        ) -> Result<Data, Self::Error> {
            let bytes = if handle == "/home/user/growing" {
                vec![b'x'; MAX_EDIT_BYTES + 1]
            } else {
                b"text".to_vec()
            };
            let start = offset as usize;
            if start >= bytes.len() {
                return Err(StatusCode::Eof);
            }
            Ok(Data {
                id,
                data: bytes[start..(start + len as usize).min(bytes.len())].to_vec(),
            })
        }

        async fn close(&mut self, id: u32, _: String) -> Result<Status, Self::Error> {
            Ok(Status {
                id,
                status_code: StatusCode::Ok,
                error_message: String::new(),
                language_tag: String::new(),
            })
        }
    }

    async fn filesystem() -> (SftpFilesystem, Arc<Mutex<Vec<String>>>) {
        let opened = Arc::new(Mutex::new(Vec::new()));
        let (client, server_stream) = tokio::io::duplex(128 * 1024);
        server::run(
            server_stream,
            Server {
                opened: Arc::clone(&opened),
            },
        )
        .await;
        let session = SftpSession::new(client).await.unwrap();
        (SftpFilesystem::new(session).await.unwrap(), opened)
    }

    #[tokio::test]
    async fn rejects_traversal_and_outside_symlinks_before_opening() {
        let (filesystem, opened) = filesystem().await;
        for path in ["../secret", "outside-link", "outside-dir/file"] {
            assert!(filesystem.read_editor(path).await.is_err());
        }
        assert!(opened.lock().unwrap().is_empty());
        assert_eq!(filesystem.read_editor("inside-link").await.unwrap(), "text");
        assert_eq!(&*opened.lock().unwrap(), &["/home/user/text"]);
        filesystem.close().await.unwrap();
    }

    #[tokio::test]
    async fn editor_checks_both_reported_and_actual_size() {
        let (filesystem, opened) = filesystem().await;
        assert!(matches!(
            filesystem.read_editor("oversize").await,
            Err(SftpError::Safety(SftpSafetyError::TooLarge))
        ));
        assert!(opened.lock().unwrap().is_empty());
        assert!(matches!(
            filesystem.read_editor("growing").await,
            Err(SftpError::Safety(SftpSafetyError::TooLarge))
        ));
        filesystem.close().await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_stalled_transfer() {
        let (filesystem, _) = filesystem().await;
        let filesystem = Arc::new(filesystem);
        let (cancel, mut cancelled) = watch::channel(false);
        let (mut output, _unread) = tokio::io::duplex(1);
        let worker_fs = Arc::clone(&filesystem);
        let worker = tokio::spawn(async move {
            worker_fs
                .download("text", &mut output, &mut cancelled, |_| {})
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if filesystem.transfer.available_permits() == 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let (_other_cancel, mut other_cancelled) = watch::channel(false);
        let mut other_output = Vec::new();
        assert!(matches!(
            filesystem
                .download("text", &mut other_output, &mut other_cancelled, |_| {})
                .await,
            Err(SftpError::TransferBusy)
        ));
        cancel.send(true).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), worker)
                .await
                .unwrap()
                .unwrap(),
            Err(SftpError::Cancelled)
        ));
        assert_eq!(filesystem.transfer.available_permits(), 1);
        filesystem.close().await.unwrap();
    }

    #[tokio::test]
    async fn transfer_reports_exact_final_progress() {
        let (filesystem, _) = filesystem().await;
        let (_cancel, mut cancelled) = watch::channel(false);
        let mut output = Vec::new();
        let mut events = Vec::new();
        let size = filesystem
            .download("text", &mut output, &mut cancelled, |bytes| {
                events.push(bytes)
            })
            .await
            .unwrap();
        assert_eq!(size, 4);
        assert_eq!(output, b"text");
        assert_eq!(events.first(), Some(&0));
        assert_eq!(events.last(), Some(&4));
        filesystem.close().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_upload_closes_and_removes_new_partial_file() {
        let (filesystem, opened) = filesystem().await;
        let filesystem = Arc::new(filesystem);
        let (cancel, mut cancelled) = watch::channel(false);
        let (mut input, _unwritten) = tokio::io::duplex(1);
        let worker_fs = Arc::clone(&filesystem);
        let worker = tokio::spawn(async move {
            worker_fs
                .upload_new("new", &mut input, &mut cancelled, |_| {})
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !opened.lock().unwrap().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        cancel.send(true).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), worker)
                .await
                .unwrap()
                .unwrap(),
            Err(SftpError::Cancelled)
        ));
        assert_eq!(
            &*opened.lock().unwrap(),
            &["/home/user/new", "remove:/home/user/new"]
        );
        filesystem.close().await.unwrap();
    }

    #[tokio::test]
    async fn rename_and_remove_operate_on_link_not_its_target() {
        let (filesystem, operations) = filesystem().await;
        filesystem.rename("inside-link", "renamed").await.unwrap();
        filesystem.remove("inside-link").await.unwrap();
        assert_eq!(
            &*operations.lock().unwrap(),
            &[
                "rename:/home/user/inside-link:/home/user/renamed",
                "remove:/home/user/inside-link"
            ]
        );
        assert!(matches!(
            filesystem.rename("text", "existing").await,
            Err(SftpError::DestinationExists)
        ));
        assert!(matches!(
            filesystem.remove("").await,
            Err(SftpError::HomeMutation)
        ));
        filesystem.close().await.unwrap();
    }
}

impl SftpFilesystem {
    /// Sends SFTP EOF; the owner must also close and join the underlying SSH channel.
    pub async fn close(&self) -> Result<(), SftpError> {
        self.session.close().await?;
        Ok(())
    }

    fn joined(&self, path: &str) -> Result<String, SftpError> {
        let path = relative_path(path)?;
        Ok(if path.is_empty() || path == "." {
            self.home.clone()
        } else if self.home == "/" {
            format!("/{path}")
        } else {
            format!("{}/{path}", self.home)
        })
    }

    async fn existing(&self, path: &str) -> Result<String, SftpError> {
        let resolved = self.session.canonicalize(self.joined(path)?).await?;
        ensure_within_home(&self.home, &resolved)?;
        Ok(resolved)
    }

    async fn entry_path(&self, path: &str) -> Result<String, SftpError> {
        relative_path(path)?;
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        if name.is_empty() || name == "." || name == ".." {
            return Err(SftpSafetyError::InvalidPath.into());
        }
        let parent = self.existing(parent).await?;
        Ok(if parent == "/" {
            format!("/{name}")
        } else {
            format!("{parent}/{name}")
        })
    }

    async fn destination(&self, path: &str) -> Result<String, SftpError> {
        let full = self.entry_path(path).await?;
        match self.session.symlink_metadata(&full).await {
            Ok(_) => Err(SftpError::DestinationExists),
            Err(ClientError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                Ok(full)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn mutable(&self, path: &str) -> Result<String, SftpError> {
        let resolved = self.existing(path).await?;
        if resolved == self.home {
            return Err(SftpError::HomeMutation);
        }
        let entry = self.entry_path(path).await?;
        self.session.symlink_metadata(&entry).await?;
        Ok(entry)
    }

    pub async fn readdir(&self, path: &str) -> Result<SftpDirectory, SftpError> {
        let dir = self.existing(path).await?;
        let mut entries = Vec::new();
        for item in self.session.read_dir(dir.clone()).await? {
            let name = item.file_name();
            if name.contains('/') || relative_path(&name).is_err() || name == "." || name.is_empty()
            {
                return Err(SftpSafetyError::InvalidPath.into());
            }
            entries.push(entry(name, item.metadata()));
        }
        Ok(SftpDirectory {
            canonical_path: dir,
            entries,
        })
    }

    pub async fn stat(&self, path: &str) -> Result<SftpEntry, SftpError> {
        let resolved = self.existing(path).await?;
        Ok(entry(
            path.to_string(),
            self.session.metadata(resolved).await?,
        ))
    }

    pub async fn mkdir(&self, path: &str) -> Result<(), SftpError> {
        let destination = self.destination(path).await?;
        self.session.create_dir(destination).await?;
        Ok(())
    }

    pub async fn rename(&self, from: &str, to: &str) -> Result<(), SftpError> {
        let from = self.mutable(from).await?;
        let to = self.destination(to).await?;
        self.session.rename(from, to).await?;
        Ok(())
    }

    pub async fn remove(&self, path: &str) -> Result<(), SftpError> {
        let path = self.mutable(path).await?;
        let metadata = self.session.symlink_metadata(&path).await?;
        if metadata.is_dir() {
            self.session.remove_dir(path).await?;
        } else {
            self.session.remove_file(path).await?;
        }
        Ok(())
    }

    pub async fn chmod(&self, path: &str, permissions: u32) -> Result<(), SftpError> {
        if permissions > 0o7777 {
            return Err(SftpError::InvalidPermissions);
        }
        let path = self.mutable(path).await?;
        self.session
            .set_metadata(
                path,
                FileAttributes {
                    permissions: Some(permissions),
                    ..Default::default()
                },
            )
            .await?;
        Ok(())
    }

    pub async fn read_editor(&self, path: &str) -> Result<String, SftpError> {
        let path = self.existing(path).await?;
        let metadata = self.session.metadata(&path).await?;
        if !metadata.file_type().is_file() {
            return Err(SftpError::NotRegularFile);
        }
        if metadata.size.ok_or(SftpError::SizeUnknown)? > MAX_EDIT_BYTES as u64 {
            return Err(SftpSafetyError::TooLarge.into());
        }
        let file = self.session.open(path).await?;
        let mut bytes = Vec::new();
        file.take(MAX_EDIT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        Ok(editor_text(&bytes)?.to_string())
    }

    pub async fn save_editor(
        &self,
        path: &str,
        original: &str,
        content: &str,
    ) -> Result<(), SftpError> {
        editor_text(content.as_bytes())?;
        if self.read_editor(path).await? != original {
            return Err(SftpError::Conflict);
        }
        let path = self.mutable(path).await?;
        let mut file = match self
            .session
            .open_with_flags(path, OpenFlags::WRITE | OpenFlags::TRUNCATE)
            .await
        {
            Ok(file) => file,
            Err(error @ ClientError::Status(_)) => return Err(error.into()),
            Err(error) => return Err(SftpError::SaveMayBePartial(error.to_string())),
        };
        if let Err(error) = file.write_all(content.as_bytes()).await {
            let close = file.shutdown().await;
            return Err(SftpError::SaveMayBePartial(match close {
                Ok(()) => error.to_string(),
                Err(close) => format!("{error}; close failed: {close}"),
            }));
        }
        file.shutdown()
            .await
            .map_err(|error| SftpError::SaveMayBePartial(error.to_string()))?;
        Ok(())
    }

    /// The caller owns cleanup of a partially written local destination on error.
    pub async fn download<W, F>(
        &self,
        path: &str,
        destination: &mut W,
        cancel: &mut watch::Receiver<bool>,
        progress: F,
    ) -> Result<u64, SftpError>
    where
        W: AsyncWrite + Unpin,
        F: FnMut(u64),
    {
        let _permit = self
            .transfer
            .try_acquire()
            .map_err(|_| SftpError::TransferBusy)?;
        if *cancel.borrow() {
            return Err(SftpError::Cancelled);
        }
        let path = self.existing(path).await?;
        if !self.session.metadata(&path).await?.file_type().is_file() {
            return Err(SftpError::NotRegularFile);
        }
        let mut source = self.session.open(path).await?;
        let result = copy_cancellable(&mut source, destination, cancel, progress).await;
        match (result, source.shutdown().await) {
            (Ok(bytes), Ok(())) => Ok(bytes),
            (Err(error), Ok(())) => Err(error),
            (Ok(_), Err(error)) => Err(error.into()),
            (Err(error), Err(close)) => Err(SftpError::Cleanup {
                operation: error.to_string(),
                cleanup: close.to_string(),
            }),
        }
    }

    /// Creates a new remote file; existing files are never overwritten.
    pub async fn upload_new<R, F>(
        &self,
        path: &str,
        source: &mut R,
        cancel: &mut watch::Receiver<bool>,
        progress: F,
    ) -> Result<u64, SftpError>
    where
        R: AsyncRead + Unpin,
        F: FnMut(u64),
    {
        let _permit = self
            .transfer
            .try_acquire()
            .map_err(|_| SftpError::TransferBusy)?;
        if *cancel.borrow() {
            return Err(SftpError::Cancelled);
        }
        let path = self.destination(path).await?;
        let mut destination = self
            .session
            .open_with_flags(
                &path,
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
            )
            .await?;
        let result = copy_cancellable(source, &mut destination, cancel, progress).await;
        let close = destination.shutdown().await;
        let outcome = match (result, close) {
            (Ok(bytes), Ok(())) => return Ok(bytes),
            (Err(error), Ok(())) => error,
            (Ok(_), Err(error)) => SftpError::Io(error),
            (Err(error), Err(close)) => SftpError::Cleanup {
                operation: error.to_string(),
                cleanup: close.to_string(),
            },
        };
        match self.session.remove_file(path).await {
            Ok(()) => Err(outcome),
            Err(error) => Err(SftpError::Cleanup {
                operation: outcome.to_string(),
                cleanup: error.to_string(),
            }),
        }
    }
}

async fn copy_cancellable<R, W, F>(
    source: &mut R,
    destination: &mut W,
    cancel: &mut watch::Receiver<bool>,
    mut progress: F,
) -> Result<u64, SftpError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(u64),
{
    let mut buffer = [0; 32 * 1024];
    let mut transferred = 0u64;
    let mut last_update = Instant::now();
    progress(0);
    loop {
        if *cancel.borrow() {
            return Err(SftpError::Cancelled);
        }
        let size = tokio::select! {
            biased;
            result = cancel.wait_for(|cancelled| *cancelled) => return Err(if result.is_ok() { SftpError::Cancelled } else { SftpError::CancellationUnavailable }),
            result = source.read(&mut buffer) => result?,
        };
        if size == 0 {
            tokio::select! {
                biased;
                result = cancel.wait_for(|cancelled| *cancelled) => return Err(if result.is_ok() { SftpError::Cancelled } else { SftpError::CancellationUnavailable }),
                result = destination.flush() => result?,
            }
            progress(transferred);
            return Ok(transferred);
        }
        tokio::select! {
            biased;
            result = cancel.wait_for(|cancelled| *cancelled) => return Err(if result.is_ok() { SftpError::Cancelled } else { SftpError::CancellationUnavailable }),
            result = destination.write_all(&buffer[..size]) => result?,
        }
        transferred += size as u64;
        if last_update.elapsed() >= Duration::from_millis(200) {
            progress(transferred);
            last_update = Instant::now();
        }
    }
}
