use serde::Serialize;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
const MAX_ROTATED_FILES: usize = 5;

#[derive(Debug, Error)]
pub enum DiagnosticError {
    #[error("failed to initialize diagnostic logger: {0}")]
    Init(String),
    #[error("failed to write diagnostic event: {0}")]
    Write(String),
    #[error("failed to export support bundle: {0}")]
    Bundle(String),
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorDetails {
    pub category: String,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_code: Option<i32>,
    pub kind: String,
    pub retryable: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SupportBundleResult {
    pub bundle_dir: String,
    pub copied_files: Vec<String>,
    pub event_count: usize,
}

pub struct DiagnosticLogger {
    service: String,
    version: String,
    env_mode: String,
    app_run_id: String,
    diagnostics_dir: PathBuf,
    active_log_path: PathBuf,
    op_counter: AtomicU64,
    io_lock: Mutex<()>,
}

impl DiagnosticLogger {
    pub fn open(
        data_dir: &Path,
        version: &str,
        portable_mode: bool,
    ) -> Result<Self, DiagnosticError> {
        let diagnostics_dir = data_dir.join("diagnostics");
        fs::create_dir_all(&diagnostics_dir)
            .map_err(|e| DiagnosticError::Init(format!("create_dir_all failed: {e}")))?;

        let now_ms = current_time_ms();
        let app_run_id = format!("run-{:x}", now_ms ^ (std::process::id() as u128));
        let active_log_path = diagnostics_dir.join("iristty-events.jsonl");

        let logger = Self {
            service: "iristty-desktop".to_string(),
            version: version.to_string(),
            env_mode: if portable_mode {
                "portable".to_string()
            } else {
                "standard".to_string()
            },
            app_run_id,
            diagnostics_dir,
            active_log_path,
            op_counter: AtomicU64::new(1),
            io_lock: Mutex::new(()),
        };

        logger.record(
            LogLevel::Info,
            "iristty_desktop::lifecycle",
            "app.started",
            None,
            None,
            "IrisTTY diagnostic logger initialized",
            None,
            json!({
                "data_dir": redact_path(data_dir),
                "portable_mode": portable_mode,
            }),
        );

        Ok(logger)
    }

    pub fn next_op_id(&self, prefix: &str) -> String {
        let seq = self.op_counter.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-op-{seq}")
    }

    pub fn diagnostics_dir(&self) -> &Path {
        &self.diagnostics_dir
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        level: LogLevel,
        component: &str,
        event: &str,
        session_id: Option<&str>,
        op_id: Option<&str>,
        msg: &str,
        error: Option<ErrorDetails>,
        context: Value,
    ) {
        let entry = json!({
            "ts_ms": current_time_ms(),
            "level": level,
            "service": self.service,
            "version": self.version,
            "env_mode": self.env_mode,
            "app_run_id": self.app_run_id,
            "session_id": session_id,
            "op_id": op_id,
            "component": component,
            "event": event,
            "msg": redact_secrets(msg),
            "error": error,
            "context": redact_json_value(context),
        });

        let line = match serde_json::to_string(&entry) {
            Ok(s) => s,
            Err(_) => return,
        };

        let Ok(_guard) = self.io_lock.lock() else {
            return;
        };

        self.rotate_if_needed();

        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.active_log_path)
        {
            let _ = writeln!(file, "{line}");
        }
    }

    fn rotate_if_needed(&self) {
        let Ok(meta) = fs::metadata(&self.active_log_path) else {
            return;
        };
        if meta.len() < MAX_LOG_BYTES {
            return;
        }

        let oldest = self
            .diagnostics_dir
            .join(format!("iristty-events.{MAX_ROTATED_FILES}.jsonl"));
        let _ = fs::remove_file(oldest);

        for idx in (1..MAX_ROTATED_FILES).rev() {
            let src = self
                .diagnostics_dir
                .join(format!("iristty-events.{idx}.jsonl"));
            let dst = self
                .diagnostics_dir
                .join(format!("iristty-events.{}.jsonl", idx + 1));
            if src.exists() {
                let _ = fs::rename(src, dst);
            }
        }

        let first_rotated = self.diagnostics_dir.join("iristty-events.1.jsonl");
        let _ = fs::rename(&self.active_log_path, first_rotated);
    }

    pub fn export_support_bundle(
        &self,
        data_dir: &Path,
        runtime_meta: Value,
    ) -> Result<SupportBundleResult, DiagnosticError> {
        let ts = current_time_ms();
        let bundle_dir = data_dir
            .join("support-bundles")
            .join(format!("iristty-support-{ts}"));
        fs::create_dir_all(&bundle_dir)
            .map_err(|e| DiagnosticError::Bundle(format!("create bundle dir failed: {e}")))?;

        let mut copied_files = Vec::new();
        let mut event_count = 0_usize;

        if let Ok(entries) = fs::read_dir(&self.diagnostics_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        if name.starts_with("iristty-events") && name.ends_with(".jsonl") {
                            let dst = bundle_dir.join(name);
                            if fs::copy(&path, &dst).is_ok() {
                                if let Ok(content) = fs::read_to_string(&dst) {
                                    event_count += content.lines().count();
                                }
                                copied_files.push(name.to_string());
                            }
                        }
                    }
                }
            }
        }

        let meta_path = bundle_dir.join("runtime-meta.json");
        let meta_json = serde_json::to_string_pretty(&redact_json_value(runtime_meta))
            .map_err(|e| DiagnosticError::Bundle(e.to_string()))?;
        fs::write(&meta_path, meta_json)
            .map_err(|e| DiagnosticError::Bundle(e.to_string()))?;
        copied_files.push("runtime-meta.json".to_string());

        let db_path = data_dir.join("session_logs.db");
        let db_size_bytes = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);

        let manifest = json!({
            "bundle_version": 1,
            "exported_at_ms": ts,
            "app_run_id": self.app_run_id,
            "service": self.service,
            "version": self.version,
            "env_mode": self.env_mode,
            "session_logs_db_bytes": db_size_bytes,
            "total_event_lines": event_count,
            "files": copied_files,
            "ai_triage_hint": "Analyze ERROR/WARN events chronologically by session_id and op_id, correlating transport_open os_code and prior session.closed events."
        });

        let manifest_path = bundle_dir.join("manifest.json");
        let manifest_json = serde_json::to_string_pretty(&manifest)
            .map_err(|e| DiagnosticError::Bundle(e.to_string()))?;
        fs::write(&manifest_path, manifest_json)
            .map_err(|e| DiagnosticError::Bundle(e.to_string()))?;
        copied_files.push("manifest.json".to_string());

        self.record(
            LogLevel::Info,
            "iristty_desktop::diagnostics",
            "support_bundle.exported",
            None,
            None,
            "Support bundle exported for AI/human triage",
            None,
            json!({
                "bundle_dir": redact_path(&bundle_dir),
                "files_count": copied_files.len(),
                "event_count": event_count,
            }),
        );

        Ok(SupportBundleResult {
            bundle_dir: bundle_dir.display().to_string(),
            copied_files,
            event_count,
        })
    }
}

fn redact_path(path: &Path) -> String {
    path.display().to_string()
}

fn redact_secrets(input: &str) -> String {
    let lower = input.to_lowercase();
    if lower.contains("password") || lower.contains("passphrase") || lower.contains("private key") {
        return "[REDACTED_SENSITIVE_MESSAGE]".to_string();
    }
    input.to_string()
}

fn redact_json_value(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let kl = k.to_lowercase();
                if kl.contains("password")
                    || kl.contains("passphrase")
                    || kl.contains("secret")
                    || kl.contains("token")
                    || kl.contains("private_key")
                {
                    out.insert(k, Value::String("[REDACTED]".to_string()));
                } else {
                    out.insert(k, redact_json_value(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(redact_json_value).collect()),
        other => other,
    }
}

fn current_time_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}
