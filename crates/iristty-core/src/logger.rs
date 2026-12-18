use iristty_hooks::AuditLogHook;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use vte::{Params, Perform};

#[derive(Debug, Error)]
pub enum LoggerError {
    #[error("failed to initialize log database: {0}")]
    InitDb(String),
    #[error("failed to write log record: {0}")]
    WriteFailed(String),
    #[error("failed to query log database: {0}")]
    QueryFailed(String),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoggedSessionSummary {
    pub session_id: String,
    pub host_label: String,
    pub environment: String,
    pub started_at_ms: i64,
    pub line_count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogSearchHit {
    pub line_id: i64,
    pub session_id: String,
    pub host_label: String,
    pub environment: String,
    pub timestamp_ms: i64,
    pub clean_line: String,
}

struct LineExtractor {
    current_line: String,
    completed_lines: Vec<String>,
}

impl LineExtractor {
    fn new() -> Self {
        Self {
            current_line: String::new(),
            completed_lines: Vec::new(),
        }
    }

    fn take_completed(&mut self) -> Vec<String> {
        std::mem::take(&mut self.completed_lines)
    }

    fn flush_partial(&mut self) -> Option<String> {
        let trimmed = self.current_line.trim_end_matches('\r').to_string();
        self.current_line.clear();
        if trimmed.trim().is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }

    fn push_newline(&mut self) {
        let line = std::mem::take(&mut self.current_line);
        let cleaned = line.trim_end_matches('\r').to_string();
        if !cleaned.trim().is_empty() {
            self.completed_lines.push(cleaned);
        }
    }
}

impl Perform for LineExtractor {
    fn print(&mut self, c: char) {
        self.current_line.push(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' => self.push_newline(),
            b'\r' => {}
            0x08 | 0x7f => {
                self.current_line.pop();
            }
            _ => {}
        }
    }

    fn hook(&mut self, _params: &Params, _intermediates: &[u8], _ignore: bool, _action: char) {}
    fn put(&mut self, _byte: u8) {}
    fn unhook(&mut self) {}
    fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {}
    fn csi_dispatch(
        &mut self,
        _params: &Params,
        _intermediates: &[u8],
        _ignore: bool,
        action: char,
    ) {
        if action == 'J' || action == 'H' {
            self.push_newline();
        }
    }
    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, _byte: u8) {}
}

pub struct StructuredLogger {
    conn: Mutex<Connection>,
    audit_hook: Arc<dyn AuditLogHook>,
}

impl StructuredLogger {
    pub fn open(db_path: &Path, audit_hook: Arc<dyn AuditLogHook>) -> Result<Self, LoggerError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| LoggerError::InitDb(format!("create_dir_all failed: {e}")))?;
        }

        let conn =
            Connection::open(db_path).map_err(|e| LoggerError::InitDb(e.to_string()))?;

        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;

            CREATE TABLE IF NOT EXISTS sessions (
                session_id TEXT PRIMARY KEY,
                host_label TEXT NOT NULL,
                environment TEXT NOT NULL,
                started_at_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS log_lines (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                timestamp_ms INTEGER NOT NULL,
                clean_line TEXT NOT NULL,
                FOREIGN KEY (session_id) REFERENCES sessions(session_id)
            );

            CREATE INDEX IF NOT EXISTS idx_log_lines_session_ts
                ON log_lines(session_id, timestamp_ms);

            CREATE VIRTUAL TABLE IF NOT EXISTS log_lines_fts USING fts5(
                clean_line,
                content='log_lines',
                content_rowid='id'
            );

            CREATE TRIGGER IF NOT EXISTS log_lines_ai AFTER INSERT ON log_lines BEGIN
                INSERT INTO log_lines_fts(rowid, clean_line)
                VALUES (new.id, new.clean_line);
            END;
            ",
        )
        .map_err(|e| LoggerError::InitDb(e.to_string()))?;

        Ok(Self {
            conn: Mutex::new(conn),
            audit_hook,
        })
    }

    pub fn register_session(
        &self,
        session_id: &str,
        host_label: &str,
        environment: &str,
    ) -> Result<(), LoggerError> {
        let now_ms = current_time_ms();
        let conn = self
            .conn
            .lock()
            .map_err(|_| LoggerError::WriteFailed("db lock poisoned".to_string()))?;
        conn.execute(
            "INSERT OR IGNORE INTO sessions (session_id, host_label, environment, started_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![session_id, host_label, environment, now_ms],
        )
        .map_err(|e| LoggerError::WriteFailed(e.to_string()))?;
        Ok(())
    }

    pub fn append_lines(
        &self,
        session_id: &str,
        lines: &[String],
    ) -> Result<(), LoggerError> {
        if lines.is_empty() {
            return Ok(());
        }
        let now_ms = current_time_ms();

        {
            let conn = self
                .conn
                .lock()
                .map_err(|_| LoggerError::WriteFailed("db lock poisoned".to_string()))?;
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| LoggerError::WriteFailed(e.to_string()))?;

            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO log_lines (session_id, timestamp_ms, clean_line)
                         VALUES (?1, ?2, ?3)",
                    )
                    .map_err(|e| LoggerError::WriteFailed(e.to_string()))?;

                for line in lines {
                    stmt.execute(params![session_id, now_ms, line])
                        .map_err(|e| LoggerError::WriteFailed(e.to_string()))?;
                }
            }

            tx.commit()
                .map_err(|e| LoggerError::WriteFailed(e.to_string()))?;
        }

        for line in lines {
            let _ = self.audit_hook.on_log_chunk(session_id, now_ms, line);
        }
        Ok(())
    }

    pub fn list_sessions(&self, limit: usize) -> Result<Vec<LoggedSessionSummary>, LoggerError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| LoggerError::QueryFailed("db lock poisoned".to_string()))?;
        let mut stmt = conn
            .prepare(
                "SELECT s.session_id, s.host_label, s.environment, s.started_at_ms, COUNT(l.id)
                 FROM sessions s
                 LEFT JOIN log_lines l ON l.session_id = s.session_id
                 GROUP BY s.session_id
                 ORDER BY s.started_at_ms DESC
                 LIMIT ?1",
            )
            .map_err(|e| LoggerError::QueryFailed(e.to_string()))?;

        let rows = stmt
            .query_map(params![limit as i64], |row| {
                Ok(LoggedSessionSummary {
                    session_id: row.get(0)?,
                    host_label: row.get(1)?,
                    environment: row.get(2)?,
                    started_at_ms: row.get(3)?,
                    line_count: row.get(4)?,
                })
            })
            .map_err(|e| LoggerError::QueryFailed(e.to_string()))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| LoggerError::QueryFailed(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn search_lines(
        &self,
        query: &str,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LogSearchHit>, LoggerError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        // FTS5 の構文エラーを避けるためトークン単位でクォート結合
        let fts_query = trimmed
            .split_whitespace()
            .map(|tok| format!("\"{}\"", tok.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" AND ");

        let conn = self
            .conn
            .lock()
            .map_err(|_| LoggerError::QueryFailed("db lock poisoned".to_string()))?;

        let mut hits = Vec::new();
        if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
            let mut stmt = conn
                .prepare(
                    "SELECT l.id, l.session_id, s.host_label, s.environment, l.timestamp_ms, l.clean_line
                     FROM log_lines_fts f
                     JOIN log_lines l ON l.id = f.rowid
                     JOIN sessions s ON s.session_id = l.session_id
                     WHERE log_lines_fts MATCH ?1 AND l.session_id = ?2
                     ORDER BY l.timestamp_ms DESC, l.id DESC
                     LIMIT ?3",
                )
                .map_err(|e| LoggerError::QueryFailed(e.to_string()))?;

            let rows = stmt
                .query_map(params![fts_query, sid, limit as i64], map_hit_row)
                .map_err(|e| LoggerError::QueryFailed(e.to_string()))?;
            for row in rows {
                hits.push(row.map_err(|e| LoggerError::QueryFailed(e.to_string()))?);
            }
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT l.id, l.session_id, s.host_label, s.environment, l.timestamp_ms, l.clean_line
                     FROM log_lines_fts f
                     JOIN log_lines l ON l.id = f.rowid
                     JOIN sessions s ON s.session_id = l.session_id
                     WHERE log_lines_fts MATCH ?1
                     ORDER BY l.timestamp_ms DESC, l.id DESC
                     LIMIT ?2",
                )
                .map_err(|e| LoggerError::QueryFailed(e.to_string()))?;

            let rows = stmt
                .query_map(params![fts_query, limit as i64], map_hit_row)
                .map_err(|e| LoggerError::QueryFailed(e.to_string()))?;
            for row in rows {
                hits.push(row.map_err(|e| LoggerError::QueryFailed(e.to_string()))?);
            }
        }

        Ok(hits)
    }
}

fn map_hit_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LogSearchHit> {
    Ok(LogSearchHit {
        line_id: row.get(0)?,
        session_id: row.get(1)?,
        host_label: row.get(2)?,
        environment: row.get(3)?,
        timestamp_ms: row.get(4)?,
        clean_line: row.get(5)?,
    })
}

/// セッションごとの ANSI ストリームからクリーン行を抽出し、SQLite FTS5 へ逐次記録するワーカー
pub struct SessionLogStream {
    session_id: String,
    logger: Arc<StructuredLogger>,
    parser: vte::Parser,
    extractor: LineExtractor,
}

impl SessionLogStream {
    pub fn new(
        session_id: String,
        host_label: &str,
        environment: &str,
        logger: Arc<StructuredLogger>,
    ) -> Self {
        let _ = logger.register_session(&session_id, host_label, environment);
        Self {
            session_id,
            logger,
            parser: vte::Parser::new(),
            extractor: LineExtractor::new(),
        }
    }

    pub fn ingest_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.parser.advance(&mut self.extractor, byte);
        }
        let lines = self.extractor.take_completed();
        if !lines.is_empty() {
            let _ = self.logger.append_lines(&self.session_id, &lines);
        }
    }

    pub fn finish(&mut self) {
        if let Some(tail) = self.extractor.flush_partial() {
            let _ = self.logger.append_lines(&self.session_id, &[tail]);
        }
    }
}

fn current_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

