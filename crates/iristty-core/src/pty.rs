use crate::session::{SessionTransport, TransportError};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::Mutex;
use std::thread::JoinHandle;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PtyError {
    #[error("failed to initialize PTY: {0}")]
    InitFailed(String),
    #[error("failed to queue PTY write: {0}")]
    WriteFailed(String),
    #[error("failed to resize PTY: {0}")]
    ResizeFailed(String),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TerminalDimensions {
    pub cols: u16,
    pub rows: u16,
}

impl Default for TerminalDimensions {
    fn default() -> Self {
        Self { cols: 120, rows: 32 }
    }
}

pub struct LocalPtyHandle {
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    child: Mutex<Option<Box<dyn Child + Send + Sync>>>,
    write_tx: Mutex<Option<SyncSender<Vec<u8>>>>,
    writer_join: Mutex<Option<JoinHandle<()>>>,
}

impl LocalPtyHandle {
    pub fn spawn_default_shell(
        dims: TerminalDimensions,
    ) -> Result<(Self, Box<dyn Read + Send>), PtyError> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: dims.rows,
                cols: dims.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::InitFailed(e.to_string()))?;

        #[cfg(target_os = "windows")]
        let cmd = CommandBuilder::new("powershell.exe");
        #[cfg(not(target_os = "windows"))]
        let cmd = {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
            CommandBuilder::new(shell)
        };

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| PtyError::InitFailed(e.to_string()))?;
        drop(pair.slave);

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| PtyError::InitFailed(e.to_string()))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| PtyError::InitFailed(e.to_string()))?;

        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(256);
        let writer_thread = std::thread::spawn(move || {
            while let Ok(chunk) = rx.recv() {
                if writer.write_all(&chunk).is_err() {
                    break;
                }
                let _ = writer.flush();
            }
        });

        Ok((
            Self {
                master: Mutex::new(Some(pair.master)),
                child: Mutex::new(Some(child)),
                write_tx: Mutex::new(Some(tx)),
                writer_join: Mutex::new(Some(writer_thread)),
            },
            reader,
        ))
    }

    pub fn write_pty_bytes(&self, data: Vec<u8>) -> Result<(), PtyError> {
        let sender = {
            let guard = self
                .write_tx
                .lock()
                .map_err(|_| PtyError::WriteFailed("write channel lock poisoned".to_string()))?;
            guard
                .as_ref()
                .cloned()
                .ok_or_else(|| PtyError::WriteFailed("session already closed".to_string()))?
        };

        sender.try_send(data).map_err(|err| match err {
            TrySendError::Full(_) => {
                PtyError::WriteFailed("terminal input buffer is full; slow down paste".to_string())
            }
            TrySendError::Disconnected(_) => {
                PtyError::WriteFailed("terminal write worker disconnected".to_string())
            }
        })
    }

    pub fn resize_pty(&self, dims: TerminalDimensions) -> Result<(), PtyError> {
        let guard = self
            .master
            .lock()
            .map_err(|_| PtyError::ResizeFailed("master lock poisoned".to_string()))?;
        let master = guard
            .as_ref()
            .ok_or_else(|| PtyError::ResizeFailed("session already closed".to_string()))?;
        master
            .resize(PtySize {
                rows: dims.rows,
                cols: dims.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::ResizeFailed(e.to_string()))
    }

    pub fn shutdown_pty(&self) {
        if let Ok(mut tx_guard) = self.write_tx.lock() {
            tx_guard.take();
        }
        if let Ok(mut master_guard) = self.master.lock() {
            master_guard.take();
        }
        if let Ok(mut child_guard) = self.child.lock() {
            if let Some(mut child) = child_guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Ok(mut join_guard) = self.writer_join.lock() {
            if let Some(handle) = join_guard.take() {
                let _ = handle.join();
            }
        }
    }
}

impl SessionTransport for LocalPtyHandle {
    fn host_label(&self) -> &str {
        "localhost"
    }

    fn environment_tag(&self) -> Option<&str> {
        Some("local")
    }

    fn write_bytes(&self, data: Vec<u8>) -> Result<(), TransportError> {
        self.write_pty_bytes(data)
            .map_err(|e| TransportError::Io(e.to_string()))
    }

    fn resize(&self, dims: TerminalDimensions) -> Result<(), TransportError> {
        self.resize_pty(dims)
            .map_err(|e| TransportError::Io(e.to_string()))
    }

    fn shutdown(&self) {
        self.shutdown_pty();
    }
}

impl Drop for LocalPtyHandle {
    fn drop(&mut self) {
        self.shutdown_pty();
    }
}
