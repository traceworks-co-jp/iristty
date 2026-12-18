use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HookError {
    #[error("operation blocked by policy: {reason}")]
    BlockedByPolicy { reason: String },
    #[error("hook execution failed: {0}")]
    ExecutionFailed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PolicyLockStatus {
    pub locked: bool,
    pub reason: Option<String>,
}

impl PolicyLockStatus {
    pub fn unlocked() -> Self {
        Self {
            locked: false,
            reason: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum GuardrailDecision {
    Allow,
    RequireConfirmation { warning: String, require_hostname_input: bool },
    Deny { reason: String },
}

pub trait SessionGuardrailHook: Send + Sync {
    fn evaluate_input(&self, host: &str, environment: Option<&str>, input: &str) -> GuardrailDecision;
    fn setting_lock_status(&self, setting_key: &str) -> PolicyLockStatus;
}

pub trait AuditLogHook: Send + Sync {
    fn on_log_chunk(&self, session_id: &str, timestamp_ms: i64, clean_line: &str) -> Result<(), HookError>;
}

pub struct DefaultOssHooks;

impl SessionGuardrailHook for DefaultOssHooks {
    fn evaluate_input(&self, _host: &str, _environment: Option<&str>, _input: &str) -> GuardrailDecision {
        GuardrailDecision::Allow
    }

    fn setting_lock_status(&self, _setting_key: &str) -> PolicyLockStatus {
        PolicyLockStatus::unlocked()
    }
}

impl AuditLogHook for DefaultOssHooks {
    fn on_log_chunk(&self, _session_id: &str, _timestamp_ms: i64, _clean_line: &str) -> Result<(), HookError> {
        Ok(())
    }
}
