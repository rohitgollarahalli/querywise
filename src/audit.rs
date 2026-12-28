//! Append-only audit log: one JSON object per line for every query and every
//! refusal. The record has no field for result values, so a value can never
//! reach the file.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Longest `reason` kept in the log (characters). Database error messages can
/// quote a value (for example a duplicate key), so they are cut short.
const MAX_REASON_CHARS: usize = 300;

/// Longest `sql` and `request` kept in the log (bytes each). Longer text is
/// cut on a character boundary and `sql_truncated` / `request_truncated` is
/// set.
pub const MAX_LOGGED_TEXT_BYTES: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum AuditError {
    /// Raised before the query runs (the log cannot be opened, or the
    /// "started" line cannot be written).
    #[error("audit log unavailable: {path}: {source}; the query was not run")]
    Unavailable {
        path: PathBuf,
        source: std::io::Error,
    },
    /// A refusal could not be recorded. Nothing ran; the refusal still stands.
    #[error("audit log unavailable: {path}: {source}")]
    RefusalNotLogged {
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
    /// Shared by the "started" line and the result line of one query.
    #[serde(default)]
    pub id: String,
    /// "tui", "cli", "schema", or a client name.
    pub who: String,
    /// The natural-language request when the SQL came from the AI.
    pub request: Option<String>,
    pub sql: String,
    /// "started" (written before the query runs), then one of "ran",
    /// "blocked" (refused by the read-only policy), "timeout" (QueryWise
    /// stopped waiting; the statement may still have run on the server) or
    /// "error" (the database stopped it).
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
    /// How many result columns were replaced by masking (a count, never
    /// names or values). Absent when none were.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub masked_columns: usize,
    /// `sql` was longer than 64 KiB and was cut.
    #[serde(default)]
    pub sql_truncated: bool,
    /// `request` was longer than 64 KiB and was cut.
    #[serde(default)]
    pub request_truncated: bool,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// `text` cut to at most `max` bytes on a character boundary.
fn cut(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_string(), false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

/// A new id for one query: process id, time and a counter, so two queries
/// never share one.
pub fn new_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "{:x}-{:x}-{}",
        std::process::id(),
        nanos,
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Now as UTC RFC 3339 with milliseconds, e.g. `2026-12-28T19:53:10.521Z`.
fn rfc3339_millis_now() -> String {
    Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

impl AuditRecord {
    /// A record for a statement that has not run yet (decision "ran" until
    /// changed), with a fresh `id`.
    pub fn new(who: &str, request: Option<&str>, sql: &str) -> Self {
        let (sql, sql_cut) = cut(sql, MAX_LOGGED_TEXT_BYTES);
        let (request, request_cut) = match request {
            Some(r) => {
                let (r, c) = cut(r, MAX_LOGGED_TEXT_BYTES);
                (Some(r), c)
            }
            None => (None, false),
        };
        Self {
            ts: rfc3339_millis_now(),
            id: new_id(),
            who: who.to_string(),
            request,
            sql,
            sql_truncated: sql_cut,
            request_truncated: request_cut,
            decision: "ran".to_string(),
            reason: None,
            row_count: None,
            duration_ms: 0,
            truncated: false,
            bytes_truncated: false,
            truncated_cells: 0,
            masked_columns: 0,
        }
    }

    /// The "started" line: same fields, decision "started".
    pub fn started(mut self) -> Self {
        self.decision = "started".to_string();
        self
    }

    /// The result line for the query this "started" line announced: same id,
    /// request and sql, fresh time, decision "ran" until changed.
    pub fn result_of(started: &AuditRecord) -> Self {
        let mut rec = started.clone();
        rec.ts = rfc3339_millis_now();
        rec.decision = "ran".to_string();
        rec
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
        let file = open_log_file(&self.path).map_err(fail)?;
        let tail = file.try_clone().map_err(fail)?;
        Ok(AuditWriter {
            file: Box::new(file),
            path: self.path.clone(),
            tail: Some(tail),
            needs_newline: false,
        })
    }
}

#[cfg(unix)]
fn file_identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_identity(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

fn refuse(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, msg.to_string())
}

/// Opens the log for appending without following a symlink at `path`: it
/// looks at the path first (`lstat`), creates a missing file with `O_EXCL`
/// (which never follows a link), and after opening compares device and inode
/// with what it saw, so a path swapped for a link in between is refused. On
/// Unix, a file looser than 0600 is tightened to 0600; if that is not
/// possible (not our file) the open fails.
fn open_log_file(path: &Path) -> std::io::Result<File> {
    for _ in 0..3 {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(refuse("is a symbolic link; refusing to follow it"));
                }
                if !meta.is_file() {
                    return Err(refuse("is not a regular file"));
                }
                let file = OpenOptions::new().read(true).append(true).open(path)?;
                let opened = file.metadata()?;
                if file_identity(&opened) != file_identity(&meta) {
                    return Err(refuse("changed while it was being opened"));
                }
                tighten_mode(&file, &opened)?;
                return Ok(file);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut options = OpenOptions::new();
                options.read(true).append(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                match options.open(path) {
                    Ok(file) => return Ok(file),
                    // Someone created it just now: look at it again.
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(refuse("keeps changing while it is being opened"))
}

/// True if the file is not empty and its last byte is not a newline. A file
/// that shrank under us (truncated or rotated) counts as not torn.
fn ends_mid_line(file: &mut File) -> std::io::Result<bool> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(false);
    }
    let mut last = [0u8; 1];
    file.seek(SeekFrom::Start(len - 1))?;
    match file.read_exact(&mut last) {
        Ok(()) => Ok(last[0] != b'\n'),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

/// Held around "look at the tail, then write" so that no writer in this
/// process sees another one's line half in the file and takes it for torn.
static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(unix)]
fn tighten_mode(file: &File, meta: &std::fs::Metadata) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if meta.mode() & 0o7177 != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| {
                std::io::Error::new(
                    e.kind(),
                    format!(
                        "mode is {:o}, looser than 0600, and could not be tightened: {}",
                        meta.mode() & 0o7777,
                        e
                    ),
                )
            })?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten_mode(_file: &File, _meta: &std::fs::Metadata) -> std::io::Result<()> {
    Ok(())
}

pub struct AuditWriter {
    file: Box<dyn Write + Send>,
    path: PathBuf,
    /// A second handle on the log, to read its last byte just before each
    /// write. `None` for test sinks.
    tail: Option<File>,
    /// An earlier write from this writer failed and may have left part of
    /// its line: the next write must begin with a newline.
    needs_newline: bool,
}

#[cfg(test)]
impl AuditWriter {
    /// A writer over any sink, for tests that need a write to fail.
    pub(crate) fn with_sink(sink: Box<dyn Write + Send>, path: PathBuf) -> Self {
        Self {
            file: sink,
            path,
            tail: None,
            needs_newline: false,
        }
    }
}

impl AuditWriter {
    /// Writes the "started" line. A failure here means the query must not
    /// run, so it is reported as `Unavailable`.
    pub fn write_started(&mut self, record: &AuditRecord) -> Result<(), AuditError> {
        self.write(record).map_err(|e| match e {
            AuditError::WriteFailed { path, source } => AuditError::Unavailable { path, source },
            other => other,
        })
    }

    /// Writes a refusal's line; a failure is `RefusalNotLogged`.
    pub fn write_refusal(&mut self, record: &AuditRecord) -> Result<(), AuditError> {
        self.write(record).map_err(|e| match e {
            AuditError::WriteFailed { path, source } => {
                AuditError::RefusalNotLogged { path, source }
            }
            other => other,
        })
    }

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
        // Under the lock, a last line with no newline cannot be one of ours
        // still on its way in: it is what a crashed or failed write left
        // behind. End it first so this record starts on its own line.
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // With a real file the tail itself says whether a newline is owed
        // (that covers our own failed writes too); a test sink has no tail.
        let torn = match self.tail.as_mut() {
            // If the tail can't be read, still write the record: losing it
            // is worse than a stray blank line.
            Some(tail) => ends_mid_line(tail).unwrap_or(self.needs_newline),
            None => self.needs_newline,
        };
        if torn {
            line.insert(0, '\n');
        }
        match self.file.write_all(line.as_bytes()) {
            Ok(()) => {
                self.needs_newline = false;
                Ok(())
            }
            Err(e) => {
                self.needs_newline = true;
                Err(fail(e))
            }
        }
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

fn with_path(path: &Path, e: std::io::Error) -> std::io::Error {
    std::io::Error::new(e.kind(), format!("{}: {}", path.display(), e))
}

/// Follows a log for `audit tail --follow`. It survives rotation (the path
/// now names a different file, or the file got shorter) by reading what is
/// left of the old file and then starting the new one from its beginning; if
/// the file is deleted it waits for it to come back. It only returns whole
/// lines: a partly written line is held back until its newline arrives.
///
/// A different file at the path is detected by device and inode, which only
/// Unix exposes on stable Rust. On Windows rotation is seen only when the file
/// gets shorter or is deleted; a rename-style rotation is not detected.
pub struct Follower {
    path: PathBuf,
    file: Option<(File, Option<(u64, u64)>)>,
    offset: u64,
    /// Where to start when the file is next opened.
    open_at: u64,
    partial: Vec<u8>,
}

impl Follower {
    /// `offset` is where `tail` stopped (just after its last whole line).
    pub fn new(path: &Path, offset: u64) -> Self {
        Self {
            path: path.to_path_buf(),
            file: None,
            offset: 0,
            open_at: offset,
            partial: Vec::new(),
        }
    }

    fn drain(&mut self) -> std::io::Result<Vec<String>> {
        let Some((file, _)) = self.file.as_mut() else {
            return Ok(Vec::new());
        };
        let len = file.metadata()?.len();
        if len < self.offset {
            // Cut or rewritten in place: start over.
            self.offset = 0;
            self.partial.clear();
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        self.offset += buf.len() as u64;
        self.partial.extend_from_slice(&buf);
        let end = self
            .partial
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        let done: Vec<u8> = self.partial.drain(..end).collect();
        Ok(String::from_utf8_lossy(&done)
            .split('\n')
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// New whole lines since the last call. Errors name the path.
    pub fn poll(&mut self) -> std::io::Result<Vec<String>> {
        let path = self.path.clone();
        let err = |e| with_path(&path, e);
        let mut lines = self.drain().map_err(err)?;
        match std::fs::metadata(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Deleted: wait for it to come back, and read it from the top.
                self.file = None;
                self.open_at = 0;
                self.partial.clear();
            }
            Err(e) => return Err(err(e)),
            Ok(meta) => {
                let id = file_identity(&meta);
                let same = matches!(&self.file, Some((_, held)) if *held == id);
                if !same {
                    let file = File::open(&self.path).map_err(err)?;
                    let id = file_identity(&file.metadata().map_err(err)?);
                    self.file = Some((file, id));
                    self.offset = self.open_at;
                    self.open_at = 0;
                    self.partial.clear();
                    lines.extend(self.drain().map_err(err)?);
                }
            }
        }
        Ok(lines)
    }
}

/// Format characters that change how text is shown without being visible:
/// bidi embeddings, overrides and isolates (U+202A-202E, U+2066-2069), the
/// marks (U+200E, U+200F, U+061C), zero-width characters, line and paragraph
/// separators, invisible operators and the byte order mark.
fn is_display_format_char(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x061C | 0x180E
        | 0x200B..=0x200F
        | 0x2028..=0x202E
        | 0x2060..=0x206F
        | 0xFEFF)
}

fn plain(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || is_display_format_char(c) {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// One readable line: time, who, decision, row count, a short SQL. Control and
/// display-format characters (bidi overrides and the like) are removed so a logged query cannot drive the terminal.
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

#[cfg(test)]
mod tests {
    #[test]
    fn ts_keeps_the_millisecond_utc_format() {
        let ts = rfc3339_millis_now();
        let b = ts.as_bytes();
        assert_eq!(ts.len(), 24, "{ts}");
        assert!(
            ts.ends_with('Z') && b[4] == b'-' && b[10] == b'T' && b[19] == b'.',
            "{ts}"
        );
        assert!(ts.parse::<Timestamp>().is_ok());
    }

    use super::*;
    use std::sync::{Arc, Mutex};

    /// A sink that fails the writes listed in `fail_on` (counting from 0) and
    /// otherwise keeps what it is given, except that a failed write keeps its
    /// first half, like a disk that filled up part-way.
    struct Flaky {
        out: Arc<Mutex<Vec<u8>>>,
        calls: usize,
        fail_on: Vec<usize>,
    }

    impl Write for Flaky {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let n = self.calls;
            self.calls += 1;
            if self.fail_on.contains(&n) {
                self.out
                    .lock()
                    .unwrap()
                    .extend_from_slice(&buf[..buf.len() / 2]);
                return Err(std::io::Error::other("disk full"));
            }
            self.out.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_write_after_a_failed_write_starts_on_a_new_line() {
        let out = Arc::new(Mutex::new(Vec::new()));
        let sink = Flaky {
            out: out.clone(),
            calls: 0,
            fail_on: vec![1],
        };
        let mut w = AuditWriter::with_sink(Box::new(sink), PathBuf::from("x"));
        let rec = |sql: &str| AuditRecord::new("cli", None, sql);
        w.write(&rec("SELECT 1")).unwrap();
        assert!(w.write(&rec("SELECT 2")).is_err());
        w.write(&rec("SELECT 3")).unwrap();
        let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        let ok: Vec<String> = text
            .lines()
            .filter_map(|l| serde_json::from_str::<AuditRecord>(l).ok())
            .map(|r| r.sql)
            .collect();
        assert_eq!(ok, ["SELECT 1", "SELECT 3"], "{text}");
        assert!(
            text.lines().count() == 3,
            "torn half is its own line: {text}"
        );
    }

    #[test]
    fn two_writers_on_a_torn_log_end_it_once() {
        // Both open before either writes: only the first may add the
        // newline that ends the torn line, or a blank line follows.
        let dir = std::env::temp_dir().join(format!("qw-audit-torn2-{}", new_id()));
        let log = AuditLog::new(dir.join("audit.jsonl"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(log.path(), "{\"half\":").unwrap();
        let mut a = log.open().unwrap();
        let mut b = log.open().unwrap();
        a.write(&AuditRecord::new("cli", None, "SELECT 1")).unwrap();
        b.write(&AuditRecord::new("cli", None, "SELECT 2")).unwrap();
        let text = std::fs::read_to_string(log.path()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert_eq!(lines[0], "{\"half\":");
        assert!(lines.iter().all(|l| !l.is_empty()), "blank line: {text}");
    }

    #[test]
    fn concurrent_open_and_write_never_leaves_a_blank_line() {
        // Each query opens its own writer. An open that lands while another
        // writer's line is half in the file must not take it for a torn line.
        let dir = std::env::temp_dir().join(format!("qw-audit-race-{}", new_id()));
        let log = AuditLog::new(dir.join("audit.jsonl"));
        let sql = "SELECT 1 /* ".to_string() + &"x".repeat(1500) + " */";
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let log = log.clone();
                let sql = sql.clone();
                std::thread::spawn(move || {
                    for _ in 0..300 {
                        let mut w = log.open().unwrap();
                        w.write(&AuditRecord::new("cli", None, &sql)).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let text = std::fs::read_to_string(log.path()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(text.lines().count(), 2400);
        assert!(text.lines().all(|l| !l.is_empty()), "blank line in the log");
    }
}
