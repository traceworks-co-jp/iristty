use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PtyError {
    #[error("failed to initialize PTY: {0}")]
    InitFailed(String),
    #[error("failed to write to PTY: {0}")]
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
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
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

        let _child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| PtyError::InitFailed(e.to_string()))?;

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| PtyError::InitFailed(e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| PtyError::InitFailed(e.to_string()))?;

        Ok((
            Self {
                master: Arc::new(Mutex::new(pair.master)),
                writer: Arc::new(Mutex::new(writer)),
            },
            reader,
        ))
    }

    pub fn write_bytes(&self, data: &[u8]) -> Result<(), PtyError> {
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| PtyError::WriteFailed("writer lock poisoned".to_string()))?;
        guard
            .write_all(data)
            .and_then(|_| guard.flush())
            .map_err(|e| PtyError::WriteFailed(e.to_string()))
    }

    pub fn resize(&self, dims: TerminalDimensions) -> Result<(), PtyError> {
        let guard = self
            .master
            .lock()
            .map_err(|_| PtyError::ResizeFailed("master lock poisoned".to_string()))?;
        guard
            .resize(PtySize {
                rows: dims.rows,
                cols: dims.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::ResizeFailed(e.to_string()))
    }
}
