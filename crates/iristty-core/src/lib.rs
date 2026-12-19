pub mod diagnostics;
pub mod guardrail;
pub mod logger;
pub mod port_forward;
pub mod profiles;
pub mod pty;
pub mod serial;
pub mod session;
pub mod sftp;
pub mod sftp_manager;
pub mod sftp_safety;
pub mod ssh;

use zeroize::{Zeroize, ZeroizeOnDrop};

#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SecretBuffer {
    bytes: Vec<u8>,
}

impl SecretBuffer {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    pub fn expose(&self) -> &[u8] {
        &self.bytes
    }
}
