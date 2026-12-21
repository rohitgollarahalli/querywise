//! Append-only audit log: one JSON object per line for every query and every
//! refusal. The record has no field for result values, so a value can never
//! reach the file.

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Longest `reason` kept in the log (characters). Database error messages can
/// quote a value (for example a duplicate key), so they are cut short.
const MAX_REASON_CHARS: usize = 300;

#[derive(Debug, Error)]
pub enum AuditError {
    /// Raised before the query runs.
    #[error("audit log unavailable ({path}): {source}; the query was not run")]
    Unavailable {
        path: PathBuf,
        source: std::io::Error,
    },
    /// Raised after the query ran: the result is dropped, not shown.
    #[error("audit log write failed ({path}): {source}; the query ran but its result is withheld")]
    WriteFailed {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// One line of the log. Deliberately has no rows, columns or values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditRecord {
    /// RFC 3339, UTC.
    pub ts: String,
    /// "tui", "cli", or a client name.
    pub who: String,
    /// The natural-language request when the SQL came from the AI.
    pub request: Option<String>,
    pub sql: String,
    /// "ran", "blocked" (refused by the read-only policy) or "error" (the
    /// database or the timeout stopped it).
    pub decision: String,
    pub reason: Option<String>,
    /// Rows returned; null unless the query ran.
    pub row_count: Option<usize>,
    pub duration_ms: u64,
    /// The row cap cut the result.
    pub truncated: bool,
    /// The result byte cap cut the result.
    pub bytes_truncated: bool,
    /// Cells shortened by the cell byte cap.
    pub truncated_cells: usize,
}

impl AuditRecord {
    pub fn new(who: &str, request: Option<&str>, sql: &str) -> Self {
        Self {
            ts: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            who: who.to_string(),
            request: request.map(str::to_string),
            sql: sql.to_string(),
            decision: "ran".to_string(),
            reason: None,
            row_count: None,
            duration_ms: 0,
            truncated: false,
            bytes_truncated: false,
            truncated_cells: 0,
        }
    }

    pub fn with_reason(mut self, decision: &str, reason: &str) -> Self {
        self.decision = decision.to_string();
        self.reason = Some(reason.chars().take(MAX_REASON_CHARS).collect());
        self
    }
}

/// `<data dir>/querywise/audit.jsonl`.
pub fn default_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("querywise").join("audit.jsonl"))
}

#[derive(Debug, Clone)]
pub struct AuditLog {
    path: PathBuf,
}

impl AuditLog {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Opens the log for appending, creating it (mode 0600 on Unix) and any
    /// missing parent directories (0700). Called before a query runs, so an
    /// unwritable log stops the query.
    pub fn open(&self) -> Result<AuditWriter, AuditError> {
        let fail = |source| AuditError::Unavailable {
            path: self.path.clone(),
            source,
        };
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let mut dirs = std::fs::DirBuilder::new();
            dirs.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                dirs.mode(0o700);
            }
            dirs.create(parent).map_err(fail)?;
        }
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&self.path).map_err(fail)?;
        Ok(AuditWriter {
            file,
            path: self.path.clone(),
        })
    }
}

pub struct AuditWriter {
    file: File,
    path: PathBuf,
}

impl AuditWriter {
    /// Writes the record as one line with a single write call; the file is
    /// opened with O_APPEND, so concurrent writers do not interleave.
    pub fn write(&mut self, record: &AuditRecord) -> Result<(), AuditError> {
        let fail = |source| AuditError::WriteFailed {
            path: self.path.clone(),
            source,
        };
        let mut line = serde_json::to_string(record)
            .map_err(|e| fail(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;
        line.push('\n');
        (&self.file).write_all(line.as_bytes()).map_err(fail)
    }
}

/// The last `n` whole lines of the file, and the offset just after the last
/// whole line (where `read_new` should continue). A half-written final line
/// is left out.
pub fn tail(path: &Path, n: usize) -> std::io::Result<(Vec<String>, u64)> {
    const CHUNK: u64 = 64 * 1024;
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut pos = len;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let step = pos.min(CHUNK);
        pos -= step;
        file.seek(SeekFrom::Start(pos))?;
        let mut chunk = vec![0u8; step as usize];
        file.read_exact(&mut chunk)?;
        chunk.extend_from_slice(&buf);
        buf = chunk;
        if pos == 0 || buf.iter().filter(|b| **b == b'\n').count() > n {
            break;
        }
    }
    let end = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    buf.truncate(end);
    let offset = pos + end as u64;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.split('\n').filter(|l| !l.is_empty()).collect();
    if pos > 0 && !lines.is_empty() {
        lines.remove(0); // may start mid-line
    }
    let skip = lines.len().saturating_sub(n);
    Ok((
        lines[skip..].iter().map(|l| l.to_string()).collect(),
        offset,
    ))
}

/// Whole lines appended after `*offset`; advances `*offset` past them. A file
/// that shrank is read again from the start.
pub fn read_new(path: &Path, offset: &mut u64) -> std::io::Result<Vec<String>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len < *offset {
        *offset = 0;
    }
    file.seek(SeekFrom::Start(*offset))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let end = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    *offset += end as u64;
    Ok(String::from_utf8_lossy(&buf[..end])
        .split('\n')
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// One readable line: time, who, decision, row count, a short SQL. Control
/// characters are removed so a logged query cannot drive the terminal.
pub fn format_line(line: &str) -> String {
    let Ok(rec) = serde_json::from_str::<AuditRecord>(line) else {
        return "(unreadable line)".to_string();
    };
    let rows = match rec.row_count {
        Some(1) => "1 row".to_string(),
        Some(n) => format!("{n} rows"),
        None => "-".to_string(),
    };
    let sql = plain(&rec.sql);
    let short = if sql.chars().count() > 80 {
        format!("{}…", sql.chars().take(80).collect::<String>())
    } else {
        sql
    };
    format!(
        "{}  {}  {}  {}  {}",
        plain(&rec.ts),
        plain(&rec.who),
        plain(&rec.decision),
        rows,
        short
    )
}
