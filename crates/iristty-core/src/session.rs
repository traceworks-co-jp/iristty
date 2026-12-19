use crate::pty::TerminalDimensions;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("I/O or transport failure: {0}")]
    Io(String),
    #[error("authentication failed: {0}")]
    AuthFailed(String),
    #[error("host key verification required")]
    HostKeyUntrusted {
        host_port: String,
        algorithm: String,
        fingerprint_sha256: String,
    },
    #[error("HOST KEY MISMATCH for {host_port}! Expected {expected}, got {actual}. Possible MITM or server reinstall.")]
    HostKeyMismatch {
        host_port: String,
        expected: String,
        actual: String,
    },
    #[error("session already closed")]
    Closed,
}

/// Local PTY / SSH / Serial を統一的に扱うセッショントランスポート契約
pub trait SessionTransport: Send + Sync {
    fn host_label(&self) -> &str;
    fn environment_tag(&self) -> Option<&str>;
    fn write_bytes(&self, data: Vec<u8>) -> Result<(), TransportError>;
    fn resize(&self, dims: TerminalDimensions) -> Result<(), TransportError>;
    fn shutdown(&self);

    fn port_forwards(&self) -> Option<std::sync::Arc<crate::port_forward::PortForwardManager>> {
        None
    }

    fn sftp(&self) -> Option<std::sync::Arc<crate::sftp_manager::SftpManager>> {
        None
    }

    /// Override when shutdown has worker completion or errors to propagate to the caller.
    fn shutdown_and_wait(&self) -> Result<(), TransportError> {
        self.shutdown();
        Ok(())
    }
}
