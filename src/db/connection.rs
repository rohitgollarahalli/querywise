use super::schema::SchemaInfo;
use crate::policy::{check_read_only, DbKind, PolicyError};
use anyhow::Result;
use futures_util::TryStreamExt;
use sqlx::any::{AnyPoolOptions, AnyRow};
use sqlx::pool::PoolConnection;
use sqlx::sqlite::{SqlitePoolOptions, SqliteRow};
use sqlx::{AnyPool, Column, Executor, IntoArguments, Row, SqlitePool, TypeInfo, ValueRef};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Default cap on rows returned by one query.
pub const DEFAULT_MAX_ROWS: usize = 1000;
/// Row cap for schema reads (one row per table or per column). Far above any
/// real catalog; if it is ever hit, `SchemaInfo::truncated` says so.
pub(crate) const CATALOG_MAX_ROWS: usize = 100_000;
/// Byte cap for one schema read.
pub(crate) const CATALOG_MAX_RESULT_BYTES: usize = 64 * 1024 * 1024;
/// Default time QueryWise waits for one query before it gives up.
pub const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Default cap on the text of one cell: 64 KiB. Longer text is cut and marked.
/// Enough for a long description or a JSON document, far below what would
/// flood a terminal or an agent's context.
pub const DEFAULT_MAX_CELL_BYTES: usize = 64 * 1024;
/// Default cap on the text of one whole result: 16 MiB. Rows after it are not
/// kept. With the default 1000 rows this is about 16 KiB a row on average.
pub const DEFAULT_MAX_RESULT_BYTES: usize = 16 * 1024 * 1024;

/// Errors callers may want to tell apart from a plain database error.
/// They travel inside `anyhow::Error`; use `downcast_ref::<QueryError>()`.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    /// QueryWise stopped waiting. A read-only run also asks the database to
    /// stop the query, best effort, so the database may still finish it.
    #[error(
        "query timed out after {}; the database may still finish it, so a write may still be applied",
        format_timeout(*.after)
    )]
    Timeout { after: Duration },
    /// No connection was free within the pool's acquire timeout.
    /// The query was refused because it uses a masked column to filter or
    /// sort (see `mask_filters` in config.toml). It never ran.
    #[error("{0}")]
    MaskedColumn(String),
    #[error("the database is still busy (maybe with an earlier query that timed out); try again in a moment")]
    Busy,
    /// MySQL / MariaDB: the server stopped the query, and not on QueryWise's
    /// account (it sets no server-side limit there). Not a timeout.
    #[error("{0}")]
    ServerStopped(&'static str),
    /// SQLite: the schema changed while the query ran, so its column names
    /// and its rows may come from two different layouts. Nothing is returned.
    #[error(
        "the database schema changed while the query ran, so the result was dropped; try again"
    )]
    SchemaChanged,
}

impl QueryError {
    pub fn is_timeout(err: &anyhow::Error) -> bool {
        matches!(
            err.downcast_ref::<QueryError>(),
            Some(QueryError::Timeout { .. })
        )
    }
}

/// Holds a pooled connection for one run. Unless the run ended cleanly and
/// `disarm` was called, dropping it closes the connection, so a cancelled,
/// timed-out, cut-short or failed run never puts a read-only, mid-transaction
/// or mid-result connection back in the pool.
///
/// Exception: an in-memory SQLite database lives and dies with its single
/// connection, so closing it would destroy all the data. There the guard
/// keeps the connection (`close_on_drop` is false) and the caller makes sure
/// `query_only` is set explicitly before every query instead.
struct ReadOnlyGuard<DB: sqlx::Database> {
    conn: Option<PoolConnection<DB>>,
    armed: bool,
    close_on_drop: bool,
    /// SQLite only: the raw handle, to interrupt a statement that is still
    /// running when the run is dropped.
    interrupt: Option<SqliteInterrupt>,
    /// Counts connections whose interrupted statement has not yet stopped.
    draining: Arc<AtomicUsize>,
    /// PostgreSQL and MySQL: how to ask the server to stop a statement.
    canceller: Option<Canceller>,
    /// The session id of this connection (backend pid or connection id),
    /// 0 until `run_on` has read it inside the run's own transaction.
    session: Arc<AtomicU64>,
    /// A statement may still be running on the server.
    running: bool,
    /// The SQL of this run, to name it when its cancel fails.
    sql: String,
}

/// A server-side cancel that could not be sent or was refused, or the note
/// that this server allows none.
#[derive(Debug, Clone, PartialEq)]
pub struct CancelFailure {
    /// The query that was to be stopped. `None` for a note about the
    /// connection as a whole.
    pub sql: Option<String>,
    pub message: String,
}

/// Sends server-side cancels for one `Database`, on a connection of its own
/// so a busy query pool cannot hold a cancel back.
#[derive(Clone)]
pub(crate) struct Canceller {
    /// One lazy connection, opened from the same URL as the query pool
    /// (same server, role and TLS settings) and closed again when idle.
    pool: AnyPool,
    db_type: String,
    /// For `Database::take_cancel_failures`.
    failures: Arc<std::sync::Mutex<Vec<CancelFailure>>>,
    /// `note_once` has spoken.
    noted: Arc<AtomicBool>,
}

impl Canceller {
    /// The cancel for the run of `sql` did not happen.
    pub(crate) fn failed(&self, sql: &str, why: &str) {
        let message = format!(
            "the query could not be cancelled on the server ({why}); it may still be running there"
        );
        if let Ok(mut f) = self.failures.lock() {
            f.push(CancelFailure {
                sql: Some(sql.to_string()),
                message,
            });
        }
    }

    /// The server gives no session id, so no query on it can be cancelled.
    /// Said once, not for every query.
    pub(crate) fn note_once(&self, why: &str) {
        if self.noted.swap(true, Ordering::SeqCst) {
            return;
        }
        let message = format!(
            "queries on this connection cannot be cancelled on the server ({why}); \
             a cancelled or timed-out query may keep running there"
        );
        if let Ok(mut f) = self.failures.lock() {
            f.push(CancelFailure { sql: None, message });
        }
    }

    /// Asks the server to stop what session `id` is running: the run of
    /// `sql`.
    async fn send(&self, id: u64, sql: &str) {
        let Some(cancel) = cancel_sql(&self.db_type, id) else {
            return;
        };
        // `cancel` is a fixed statement around a number.
        let cancel = sqlx::AssertSqlSafe(cancel);
        let is_postgres = self.db_type == "postgresql";
        let ask = async {
            if is_postgres {
                // "Each of these functions returns true if the signal was
                // successfully sent and false if sending the signal failed"
                // (https://www.postgresql.org/docs/current/functions-admin.html,
                // Server Signaling Functions). In the server source
                // (signalfuncs.c) false is the answer for a pid that is not
                // a backend process, while a role that may not signal the
                // backend gets an error, which is the `Err` case below.
                let row = sqlx::raw_sql(cancel).fetch_one(&self.pool).await?;
                Ok::<bool, sqlx::Error>(row.full_cell_text(0) == "true")
            } else {
                // KILL QUERY fails with an error instead.
                sqlx::raw_sql(cancel).execute(&self.pool).await?;
                Ok(true)
            }
        };
        match tokio::time::timeout(SERVER_CANCEL_TIMEOUT, ask).await {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => self.failed(
                sql,
                "the server could not signal the session: it was not found, or has already ended",
            ),
            Ok(Err(e)) => self.failed(sql, &e.to_string()),
            Err(_) => self.failed(sql, "no answer in time"),
        }
    }
}

/// Lives inside the task that sends a cancel. If the task is dropped before
/// it has finished (the runtime is shutting down), the cancel was lost: say
/// so on stderr, since nobody will read the failure list any more.
struct LostCancel {
    canceller: Canceller,
    sql: String,
    sent: bool,
}

impl LostCancel {
    /// The cancel went out, or its failure has been recorded.
    fn done(mut self) {
        self.sent = true;
    }
}

impl Drop for LostCancel {
    fn drop(&mut self) {
        if !self.sent {
            let why = "QueryWise was shutting down before it could be sent";
            self.canceller.failed(&self.sql, why);
            eprintln!(
                "warning: the query could not be cancelled on the server ({why}); \
                 it may still be running there"
            );
        }
    }
}

const SERVER_KILLED: &str = "the server stopped the query (KILL QUERY or a server limit)";
const SERVER_TIME_LIMIT: &str = "the server's execution time limit stopped the query";

/// The longest a server-side cancel may take (connecting plus one
/// statement). After that the query's connection is closed without it.
const SERVER_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// The statement that stops what session `id` is running, leaving the
/// session itself alone. `None` for SQLite, which is interrupted in-process.
fn cancel_sql(db_type: &str, id: u64) -> Option<String> {
    match db_type {
        "postgresql" => Some(format!("SELECT CAST(pg_cancel_backend({id}) AS TEXT)")),
        "mysql" => Some(format!("KILL QUERY {id}")),
        _ => None,
    }
}

/// Why a server stopped a statement by itself.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ServerStop {
    /// PostgreSQL `statement_timeout`, which QueryWise sets itself in a
    /// read-only run: the query's own timeout.
    Timeout,
    /// MySQL / MariaDB: someone killed the query, or a server limit did.
    Killed,
    /// MySQL `max_execution_time` or MariaDB `max_statement_time`.
    TimeLimit,
}

impl ServerStop {
    /// The error the run reports for this stop.
    fn into_error(self, timeout: Duration) -> anyhow::Error {
        match self {
            ServerStop::Timeout => QueryError::Timeout { after: timeout }.into(),
            ServerStop::Killed => QueryError::ServerStopped(SERVER_KILLED).into(),
            ServerStop::TimeLimit => QueryError::ServerStopped(SERVER_TIME_LIMIT).into(),
        }
    }
}

/// Reads a server's "statement stopped" error. `sqlstate` and
/// `mysql_number` are the structured codes of the driver error, never its
/// text.
///
/// PostgreSQL: SQLSTATE 57014 (query_canceled). MySQL and MariaDB are never
/// a `Timeout`: QueryWise sets no server-side limit there and its own
/// `KILL QUERY` only goes out after it has stopped listening, so these come
/// from somebody else. 3024 (ER_QUERY_TIMEOUT) and MariaDB's 1969
/// (ER_STATEMENT_TIMEOUT) are the server's time limit; 1317
/// (ER_QUERY_INTERRUPTED), or any other error with SQLSTATE 70100, is a
/// kill.
fn server_stop(
    db_type: &str,
    sqlstate: Option<&str>,
    mysql_number: Option<u16>,
) -> Option<ServerStop> {
    match db_type {
        "postgresql" if sqlstate == Some("57014") => Some(ServerStop::Timeout),
        "mysql" => match (mysql_number, sqlstate) {
            (Some(3024 | 1969), _) => Some(ServerStop::TimeLimit),
            (Some(1317), _) | (_, Some("70100")) => Some(ServerStop::Killed),
            _ => None,
        },
        _ => None,
    }
}

/// `server_stop` for a driver error.
fn server_stop_of(db_type: &str, e: &sqlx::Error) -> Option<ServerStop> {
    let d = e.as_database_error()?;
    let number = d
        .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
        .map(|m| m.number());
    server_stop(db_type, d.code().as_deref(), number)
}

/// The query that returns this session's id as text: the backend pid on
/// PostgreSQL, the connection id on MySQL.
fn session_id_sql(db_type: &str) -> Option<&'static str> {
    match db_type {
        "postgresql" => Some("SELECT CAST(pg_backend_pid() AS TEXT)"),
        "mysql" => Some("SELECT CAST(CONNECTION_ID() AS CHAR)"),
        _ => None,
    }
}

/// The raw SQLite connection handle, used for nothing but
/// `sqlite3_interrupt`, which SQLite documents as safe to call from any
/// thread while the connection is open. It is only used while the guard
/// still owns the pooled connection, which keeps the handle open.
struct SqliteInterrupt(std::ptr::NonNull<libsqlite3_sys::sqlite3>);

// SAFETY: see the type's documentation; the pointer is never dereferenced
// by this code, only passed to the thread-safe `sqlite3_interrupt`.
unsafe impl Send for SqliteInterrupt {}

impl SqliteInterrupt {
    fn fire(&self) {
        // SAFETY: the connection is open (the guard owns it) and
        // `sqlite3_interrupt` may be called from any thread.
        unsafe { libsqlite3_sys::sqlite3_interrupt(self.0.as_ptr()) }
    }
}

/// The raw handle of `conn` when it is a SQLite connection.
async fn sqlite_interrupt_of<C: std::any::Any>(conn: &mut C) -> Option<SqliteInterrupt> {
    let sqlite = (conn as &mut dyn std::any::Any).downcast_mut::<sqlx::SqliteConnection>()?;
    let mut handle = sqlite.lock_handle().await.ok()?;
    std::ptr::NonNull::new(handle.as_raw_handle().as_ptr()).map(SqliteInterrupt)
}

impl<DB: sqlx::Database> ReadOnlyGuard<DB> {
    fn new(conn: PoolConnection<DB>, close_on_drop: bool, draining: Arc<AtomicUsize>) -> Self {
        Self {
            conn: Some(conn),
            armed: true,
            close_on_drop,
            interrupt: None,
            draining,
            canceller: None,
            session: Arc::new(AtomicU64::new(0)),
            running: false,
            sql: String::new(),
        }
    }
    fn conn(&mut self) -> &mut DB::Connection {
        self.conn.as_mut().expect("connection present until drop")
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<DB: sqlx::Database> Drop for ReadOnlyGuard<DB> {
    fn drop(&mut self) {
        let Some(mut c) = self.conn.take() else {
            return;
        };
        if !self.armed {
            return;
        }
        // PostgreSQL and MySQL keep running a statement whose client went
        // away (a sleeping or CPU-bound query does not look at the socket).
        // Ask the server to stop it, and only then close this connection:
        // while it is open, with its transaction, the session id still
        // names this session (the id was read inside that transaction and
        // is cleared before the transaction ends, so this also holds behind
        // a transaction-mode pooler). The token lets `wait_drained` wait
        // until the cancel has been sent. Without an id (safe mode off, the
        // run was dropped before the id was read or while its transaction
        // was ending) nothing is sent and the connection is just closed.
        let id = self.session.load(Ordering::SeqCst);
        if let (true, Some(canceller)) = (self.running && id != 0, self.canceller.take()) {
            let sql = std::mem::take(&mut self.sql);
            match tokio::runtime::Handle::try_current() {
                Ok(rt) => {
                    // Out of the pool at once, so the pool can open another
                    // connection while this one waits for its cancel.
                    let conn = c.detach();
                    let token = DrainToken::new(self.draining.clone());
                    let lost = LostCancel {
                        canceller,
                        sql,
                        sent: false,
                    };
                    rt.spawn(async move {
                        lost.canceller.send(id, &lost.sql).await;
                        lost.done();
                        drop(conn);
                        drop(token);
                    });
                }
                Err(_) => {
                    canceller.failed(&sql, "no runtime to send it from");
                    // A pooled connection cannot be dropped without a
                    // runtime (sqlx panics); the bare connection can, and
                    // that closes it.
                    drop(c.detach());
                }
            }
            return;
        }
        // Set only now: the branch above detaches the connection instead,
        // and a detached one must not be marked (sqlx would then want a
        // runtime to drop what is left of it).
        if self.close_on_drop {
            c.close_on_drop();
        }
        // A SQLite statement does not stop when the future that awaits it is
        // dropped: it keeps stepping on sqlx's worker thread. Interrupt it,
        // and keep the connection (on a thread of its own, since a drop
        // cannot wait) until the worker is idle again, so `wait_drained` can
        // tell when the work has really ended.
        let Some(interrupt) = self.interrupt.take() else {
            return;
        };
        interrupt.fire();
        // The count goes down when the token drops, also if the thread
        // panics or cannot be started, so it can never stay up.
        let token = DrainToken::new(self.draining.clone());
        let rt = tokio::runtime::Handle::try_current().ok();
        // `sqlite3_interrupt` only reaches statements that are running when
        // it is called. The future can be dropped after its statement was
        // queued for sqlx's worker but before the worker began stepping it
        // (under load, or between two statements of one run); the interrupt
        // then finds nothing to stop and the statement would run to its end.
        // So the interrupt is repeated until the worker is idle. The
        // connection travels inside `Held`, whose drop switches the firing
        // off before it lets the connection go, on every path (normal end,
        // panic, or a thread that could not be started), so the raw handle
        // is never used after it is closed.
        let alive = Arc::new(std::sync::Mutex::new(true));
        let mut held = Held {
            alive: alive.clone(),
            conn: Some(c),
        };
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(5));
            match alive.lock() {
                Ok(on) if *on => interrupt.fire(),
                _ => break,
            }
        });
        std::thread::spawn(move || {
            if let Some(rt) = rt {
                // Dropping a pooled connection needs the runtime's context.
                rt.block_on(async {
                    // Waits for the worker to finish the interrupted step.
                    if let Some(sqlite) = held.conn.as_mut().and_then(|c| {
                        (&mut **c as &mut dyn std::any::Any)
                            .downcast_mut::<sqlx::SqliteConnection>()
                    }) {
                        let _ = sqlite.lock_handle().await;
                    }
                    drop(held);
                });
            } else {
                drop(held);
            }
            drop(token);
        });
    }
}

/// A connection whose statement is being interrupted again and again by a
/// side thread. Dropping it stops that thread first, then the connection.
struct Held<DB: sqlx::Database> {
    alive: Arc<std::sync::Mutex<bool>>,
    conn: Option<PoolConnection<DB>>,
}

impl<DB: sqlx::Database> Drop for Held<DB> {
    fn drop(&mut self) {
        *self.alive.lock().unwrap_or_else(|e| e.into_inner()) = false;
        drop(self.conn.take());
    }
}

/// One interrupted statement that has not gone idle yet. Counts itself in on
/// creation and out on drop.
struct DrainToken(Arc<AtomicUsize>);

impl DrainToken {
    fn new(count: Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for DrainToken {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The connection pool. SQLite uses sqlx's own driver because the Any driver
/// refuses columns declared DATE, TIME, DATETIME, TIMESTAMP or BOOLEAN while it
/// reads a row. Postgres and MySQL use the Any driver.
enum Pool {
    Any(AnyPool),
    Sqlite(SqlitePool),
}

/// Turns one cell of a result row into the text QueryWise shows.
trait CellText: Row {
    /// The whole text of cell `i`, before any size cap.
    fn full_cell_text(&self, i: usize) -> String;

    /// True when cell `i` is SQL NULL (or unreadable, which shows as NULL).
    fn is_null_cell(&self, i: usize) -> bool;

    /// Cell `i` as text, cut to at most `max_bytes` bytes of content (on a
    /// UTF-8 character boundary) plus a visible marker. The flag says whether
    /// it was cut. Binary values are shown as `<binary>`, never their bytes.
    fn cell_text(&self, i: usize, max_bytes: usize) -> (String, bool) {
        cap_cell(self.full_cell_text(i), max_bytes)
    }
}

/// Cuts `text` to at most `max_bytes` bytes without splitting a character and
/// appends a marker that names the full size.
fn cap_cell(text: String, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let total = text.len();
    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let marker = format!("… [truncated, {total} bytes in all]");
    // A new string, so the cut text's allocation is freed.
    let mut out = String::with_capacity(cut + marker.len());
    out.push_str(&text[..cut]);
    out.push_str(&marker);
    (out, true)
}

impl CellText for AnyRow {
    fn is_null_cell(&self, i: usize) -> bool {
        self.try_get_raw(i).map(|v| v.is_null()).unwrap_or(true)
    }

    fn full_cell_text(&self, i: usize) -> String {
        self.try_get_raw(i)
            .ok()
            .and_then(|v| {
                if v.is_null() {
                    Some("NULL".to_string())
                } else {
                    // Try common types
                    self.try_get::<String, _>(i)
                        .ok()
                        .or_else(|| self.try_get::<i64, _>(i).ok().map(|v| v.to_string()))
                        .or_else(|| self.try_get::<f64, _>(i).ok().map(|v| v.to_string()))
                        .or_else(|| self.try_get::<bool, _>(i).ok().map(|v| v.to_string()))
                        .or_else(|| Some("<binary>".to_string()))
                }
            })
            .unwrap_or_else(|| "NULL".to_string())
    }
}

impl CellText for SqliteRow {
    fn is_null_cell(&self, i: usize) -> bool {
        self.try_get_raw(i).map(|v| v.is_null()).unwrap_or(true)
    }

    /// Reads the value by its storage class, not by the declared column type,
    /// so a DATE column holding '2026-01-01' shows `2026-01-01` and a BOOLEAN
    /// holding 1 shows `1`.
    fn full_cell_text(&self, i: usize) -> String {
        let Ok(raw) = self.try_get_raw(i) else {
            return "NULL".to_string();
        };
        if raw.is_null() {
            return "NULL".to_string();
        }
        let text = match raw.type_info().name() {
            "INTEGER" => self.try_get::<i64, _>(i).ok().map(|v| v.to_string()),
            "REAL" => self.try_get::<f64, _>(i).ok().map(|v| v.to_string()),
            "TEXT" => self.try_get::<String, _>(i).ok(),
            _ => None,
        };
        text.unwrap_or_else(|| "<binary>".to_string())
    }
}

/// Pragmas that only read schema or run a check. Safe mode lets these through
/// even with an argument (`PRAGMA table_info(t)`, `pragma_table_info('t')`),
/// which the general "no value" rule below would otherwise refuse.
const INTROSPECTION_PRAGMAS: &[&str] = &[
    "table_info",
    "table_xinfo",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "table_list",
    "database_list",
    "collation_list",
    "function_list",
    "module_list",
    "pragma_list",
    "compile_options",
    "integrity_check",
    "quick_check",
    "foreign_key_check",
];

/// Pragmas that act (write, checkpoint, free memory) even without a value, so
/// the "no value means a plain read" rule must not let them through.
const ACTING_PRAGMAS: &[&str] = &[
    "optimize",
    "shrink_memory",
    "wal_checkpoint",
    "incremental_vacuum",
];

/// Decides whether safe mode allows `PRAGMA name [= value | (value)]`.
/// `value` is the authorizer's `arg2`: the pragma's argument, or `None`.
fn pragma_allowed(name: &str, value: Option<&str>) -> bool {
    let is = |list: &[&str]| list.iter().any(|p| name.eq_ignore_ascii_case(p));
    if name.eq_ignore_ascii_case("query_only") {
        return false;
    }
    if is(INTROSPECTION_PRAGMAS) {
        return true;
    }
    value.is_none() && !is(ACTING_PRAGMAS)
}

/// SQLite authorizer for safe-mode runs. `PRAGMA query_only` alone does not
/// stop `ATTACH` (which creates files), `VACUUM INTO` (writes a file even though
/// the database is "read only"), `PRAGMA query_only = OFF` (turns the guard
/// off) or other setting-changing pragmas (`journal_mode`, `foreign_keys`,
/// `locking_mode`, ...) that write the file or stick to the pooled connection.
/// This is installed only while a safe-mode statement runs.
/// <https://www.sqlite.org/c3ref/set_authorizer.html>
/// For `SQLITE_PRAGMA`, arg1 is the pragma name and arg2 its argument or NULL:
/// <https://www.sqlite.org/c3ref/c_alter_table.html>
unsafe extern "C" fn read_only_authorizer(
    _ctx: *mut std::os::raw::c_void,
    action: std::os::raw::c_int,
    arg1: *const std::os::raw::c_char,
    arg2: *const std::os::raw::c_char,
    _db: *const std::os::raw::c_char,
    _trigger: *const std::os::raw::c_char,
) -> std::os::raw::c_int {
    use libsqlite3_sys::{SQLITE_ATTACH, SQLITE_DENY, SQLITE_DETACH, SQLITE_OK, SQLITE_PRAGMA};
    let text = |p: *const std::os::raw::c_char| {
        (!p.is_null()).then(|| std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
    };
    match action {
        SQLITE_ATTACH | SQLITE_DETACH => SQLITE_DENY,
        SQLITE_PRAGMA => {
            let name = text(arg1).unwrap_or_default();
            if pragma_allowed(&name, text(arg2).as_deref()) {
                SQLITE_OK
            } else {
                SQLITE_DENY
            }
        }
        _ => SQLITE_OK,
    }
}

/// Installs (`on`) or removes the safe-mode authorizer on a SQLite connection;
/// does nothing for other drivers. If `is_sqlite` but the connection is not a
/// `SqliteConnection`, that is an error: skipping would silently switch the
/// layer off.
async fn set_sqlite_authorizer<C: std::any::Any>(
    conn: &mut C,
    on: bool,
    is_sqlite: bool,
) -> Result<()> {
    let Some(sqlite) = (conn as &mut dyn std::any::Any).downcast_mut::<sqlx::SqliteConnection>()
    else {
        if is_sqlite {
            anyhow::bail!("SQLite database without a SQLite connection; cannot set the authorizer");
        }
        return Ok(());
    };
    let mut handle = sqlite.lock_handle().await?;
    let raw = handle.as_raw_handle().as_ptr();
    let cb: Option<_> = if on {
        Some(read_only_authorizer as unsafe extern "C" fn(_, _, _, _, _, _) -> _)
    } else {
        None
    };
    // SAFETY: `raw` is the live connection handle, locked by `handle` for the
    // duration of the call; the callback is a plain function and uses no context.
    let rc = unsafe { libsqlite3_sys::sqlite3_set_authorizer(raw, cb, std::ptr::null_mut()) };
    if rc != libsqlite3_sys::SQLITE_OK {
        anyhow::bail!("could not set the SQLite authorizer (code {rc})");
    }
    Ok(())
}

pub struct Database {
    pool: Pool,
    pub db_type: String,
    read_only: AtomicBool,
    /// In-memory SQLite: one connection that must never be closed.
    in_memory: bool,
    max_rows: AtomicUsize,
    timeout_ms: AtomicU64,
    max_cell_bytes: AtomicUsize,
    max_result_bytes: AtomicUsize,
    /// Interrupted SQLite statements whose worker has not yet gone idle,
    /// and server-side cancels that have not been sent yet.
    draining: Arc<AtomicUsize>,
    /// PostgreSQL and MySQL only.
    canceller: Option<Canceller>,
}

impl Database {
    pub async fn connect(url: &str) -> Result<Self> {
        sqlx::any::install_default_drivers();

        let db_type = if url.starts_with("postgres") {
            "postgresql"
        } else if url.starts_with("mysql") {
            "mysql"
        } else if url.starts_with("sqlite") {
            "sqlite"
        } else {
            "unknown"
        }
        .to_string();

        // Every connection to an in-memory SQLite URL gets its own empty
        // database, so a pool larger than one would not see its own tables.
        let in_memory = db_type == "sqlite" && url.contains(":memory:");
        let max_connections = if in_memory { 1 } else { 5 };
        let acquire_timeout = std::time::Duration::from_secs(10);
        let pool = if db_type == "sqlite" {
            Pool::Sqlite(
                SqlitePoolOptions::new()
                    .max_connections(max_connections)
                    .acquire_timeout(acquire_timeout)
                    // No statement cache: a cached statement keeps the column
                    // names it was first prepared with, even when SQLite later
                    // prepares it again against a changed schema.
                    .connect_with(
                        <sqlx::sqlite::SqliteConnectOptions as std::str::FromStr>::from_str(url)?
                            .statement_cache_capacity(0),
                    )
                    .await?,
            )
        } else {
            Pool::Any(
                AnyPoolOptions::new()
                    .max_connections(max_connections)
                    .acquire_timeout(acquire_timeout)
                    .connect(url)
                    .await?,
            )
        };

        // Not connected until the first cancel needs it.
        let canceller = match &pool {
            Pool::Any(_) => Some(Canceller {
                pool: AnyPoolOptions::new()
                    .max_connections(1)
                    .acquire_timeout(SERVER_CANCEL_TIMEOUT)
                    .idle_timeout(Some(Duration::from_secs(30)))
                    .connect_lazy(url)?,
                db_type: db_type.clone(),
                failures: Arc::default(),
                noted: Arc::default(),
            }),
            Pool::Sqlite(_) => None,
        };

        Ok(Self {
            pool,
            canceller,
            db_type,
            read_only: AtomicBool::new(false),
            in_memory,
            max_rows: AtomicUsize::new(DEFAULT_MAX_ROWS),
            timeout_ms: AtomicU64::new(millis_saturating(DEFAULT_STATEMENT_TIMEOUT)),
            max_cell_bytes: AtomicUsize::new(DEFAULT_MAX_CELL_BYTES),
            max_result_bytes: AtomicUsize::new(DEFAULT_MAX_RESULT_BYTES),
            draining: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Sets the row cap and the statement timeout used by `execute_query`.
    /// A cap or timeout of zero is raised to 1 row / 1 ms, so a query can
    /// never run without a limit; callers map "unset" to the defaults.
    pub fn set_limits(&self, max_rows: usize, timeout: Duration) {
        self.max_rows.store(max_rows.max(1), Ordering::SeqCst);
        self.timeout_ms
            .store(millis_saturating(timeout).max(1), Ordering::SeqCst);
    }

    /// Sets the byte caps used by `execute_query`: the most text one cell
    /// keeps and the most text one result keeps. Zero is raised to 1 byte, so
    /// a query can never run without a limit; callers map "unset" to the
    /// defaults.
    pub fn set_byte_limits(&self, max_cell_bytes: usize, max_result_bytes: usize) {
        self.max_cell_bytes
            .store(max_cell_bytes.max(1), Ordering::SeqCst);
        self.max_result_bytes
            .store(max_result_bytes.max(1), Ordering::SeqCst);
    }

    /// Waits (at most 10 s) until every statement that was timed out or
    /// dropped has been dealt with: a SQLite statement has really stopped, a
    /// PostgreSQL or MySQL one has had its cancel sent. After a timeout or a
    /// cancel the call returns at once; this is for callers that count real
    /// work, or that are about to exit.
    pub async fn wait_drained(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while self.draining.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// `wait_drained` for a thread that is not a runtime worker: it sleeps
    /// with `std::thread::sleep`, so it needs no timer and still works while
    /// the runtime is shutting down.
    pub fn wait_drained_blocking(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while self.draining.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Server-side cancels (PostgreSQL, MySQL) that could not be sent or
    /// were refused since the last call. Ask after `wait_drained`.
    pub fn take_cancel_failures(&self) -> Vec<CancelFailure> {
        self.canceller
            .as_ref()
            .and_then(|c| c.failures.lock().ok().map(|mut f| std::mem::take(&mut *f)))
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn test_set_canceller(&mut self, c: Canceller) {
        self.canceller = Some(c);
    }

    /// Statements still being stopped (see `wait_drained`).
    #[cfg(test)]
    pub(crate) fn draining(&self) -> usize {
        self.draining.load(Ordering::SeqCst)
    }

    pub(crate) fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.load(Ordering::SeqCst))
    }

    /// Turns read-only mode on or off. While on, `execute_query` refuses
    /// anything but a single read statement (see `crate::policy`) and also
    /// asks the database to refuse writes on the connection it uses.
    pub fn set_read_only(&self, on: bool) {
        self.read_only.store(on, Ordering::SeqCst);
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only.load(Ordering::SeqCst)
    }

    /// Runs `sql` under the read-only checks, without a per-call row limit.
    /// Public for unit tests and the `test-db-layer` feature only; callers
    /// outside the crate go through `Gate`, which audits.
    #[cfg(any(test, feature = "test-db-layer"))]
    #[doc(hidden)]
    pub async fn execute_query(&self, sql: &str) -> Result<QueryResult> {
        self.execute_checked(sql, None).await
    }

    /// Every query from the TUI, the `-e` flag and the MCP server goes
    /// through here, so the read-only checks live in this one place. It stops
    /// reading after `row_limit` rows when that is lower than the configured
    /// `max_rows`; the limit can only lower the cap, never raise it, and it
    /// is applied while rows are fetched, so the rest is never read.
    ///
    /// Crate-private: callers outside the crate go through `Gate`, which
    /// audits. The `test-db-layer` feature (tests only) makes it public.
    #[cfg(not(any(test, feature = "test-db-layer")))]
    pub(crate) async fn execute_query_limited(
        &self,
        sql: &str,
        row_limit: Option<usize>,
    ) -> Result<QueryResult> {
        self.execute_checked(sql, row_limit).await
    }

    /// See the crate-private version.
    #[cfg(any(test, feature = "test-db-layer"))]
    #[doc(hidden)]
    pub async fn execute_query_limited(
        &self,
        sql: &str,
        row_limit: Option<usize>,
    ) -> Result<QueryResult> {
        self.execute_checked(sql, row_limit).await
    }

    async fn execute_checked(&self, sql: &str, row_limit: Option<usize>) -> Result<QueryResult> {
        self.policy_check(sql)?;
        self.run(sql, self.is_read_only(), row_limit).await
    }

    /// While read-only mode is on, the policy's verdict on `sql`; always Ok
    /// when it is off.
    pub(crate) fn policy_check(&self, sql: &str) -> Result<()> {
        if self.is_read_only() {
            let kind = DbKind::from_db_type(&self.db_type).ok_or(PolicyError::UnknownDatabase)?;
            check_read_only(sql, kind)?;
        }
        Ok(())
    }

    /// Runs `sql` with only the database-level read-only layer, skipping the
    /// SQL policy. Test-only: compiled for unit tests and behind the `test-db-layer`
    /// cargo feature (off by default), so normal library users cannot reach it.
    #[cfg(any(test, feature = "test-db-layer"))]
    #[doc(hidden)]
    pub async fn execute_read_only_unchecked(&self, sql: &str) -> Result<QueryResult> {
        self.run(sql, true, None).await
    }

    async fn run(
        &self,
        sql: &str,
        read_only: bool,
        row_limit: Option<usize>,
    ) -> Result<QueryResult> {
        match &self.pool {
            Pool::Any(pool) => {
                self.run_in(pool, sql, read_only, &[], false, row_limit)
                    .await
            }
            Pool::Sqlite(pool) => {
                self.run_in(pool, sql, read_only, &[], false, row_limit)
                    .await
            }
        }
    }

    async fn run_in<DB>(
        &self,
        pool: &sqlx::Pool<DB>,
        sql: &str,
        read_only: bool,
        binds: &[String],
        catalog: bool,
        row_limit: Option<usize>,
    ) -> Result<QueryResult>
    where
        DB: sqlx::Database,
        DB::Row: CellText,
        for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
        <DB as sqlx::Database>::Arguments: IntoArguments<DB>,
        for<'q> String: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
    {
        let start = std::time::Instant::now();
        let limits = if catalog {
            // A schema read must not be cut by the user's query caps; it has
            // its own, high ones, and reports when they still apply.
            Limits {
                max_rows: CATALOG_MAX_ROWS,
                max_cell_bytes: self.max_cell_bytes.load(Ordering::SeqCst),
                max_result_bytes: CATALOG_MAX_RESULT_BYTES,
            }
        } else {
            Limits {
                // A per-call limit may only lower the configured cap.
                max_rows: row_limit.map_or(self.max_rows.load(Ordering::SeqCst), |l| {
                    l.clamp(1, self.max_rows.load(Ordering::SeqCst))
                }),
                max_cell_bytes: self.max_cell_bytes.load(Ordering::SeqCst),
                max_result_bytes: self.max_result_bytes.load(Ordering::SeqCst),
            }
        };
        let timeout = self.timeout();
        // Acquire outside the timeout: the pool has its own acquire timeout,
        // and waiting for a busy pool must not be reported as a slow query.
        let conn = pool.acquire().await.map_err(|e| match e {
            sqlx::Error::PoolTimedOut => anyhow::Error::from(QueryError::Busy),
            other => other.into(),
        })?;
        let mut guard = ReadOnlyGuard::new(conn, !self.in_memory, self.draining.clone());
        guard.interrupt = sqlite_interrupt_of(guard.conn()).await;
        guard.canceller = self.canceller.clone();
        if guard.canceller.is_some() {
            guard.sql = sql.to_string();
        }
        let session = guard.session.clone();
        // If the timeout fires, the inner future is dropped and the guard
        // stays armed, so the connection is closed instead of pooled. The
        // same happens when the caller drops this call (a cancel); either
        // way `running` is still set and the guard stops the statement.
        guard.running = true;
        let fetched = tokio::time::timeout(
            timeout,
            self.run_on::<DB>(
                guard.conn(),
                sql,
                binds,
                RunOptions {
                    read_only,
                    limits,
                    timeout,
                    session: &session,
                    canceller: self.canceller.as_ref(),
                },
            ),
        )
        .await;
        if fetched.is_ok() {
            guard.running = false;
        }
        let collected = match fetched {
            Ok((result, clean)) => {
                if clean {
                    guard.disarm();
                }
                // Postgres safe mode also sets `statement_timeout`; if the
                // server stops the query first (SQLSTATE 57014), report it as
                // the same timeout so it is not sent to the AI auto-fix. A
                // MySQL server that stops a query did so for its own reasons:
                // said as that, and never as a timeout.
                result.map_err(|e| {
                    let stop = e
                        .downcast_ref::<sqlx::Error>()
                        .and_then(|s| server_stop_of(&self.db_type, s));
                    match stop {
                        Some(stop) => stop.into_error(timeout),
                        None => e,
                    }
                })?
            }
            Err(_) => return Err(QueryError::Timeout { after: timeout }.into()),
        };
        let duration = start.elapsed();

        Ok(QueryResult {
            columns: collected.columns,
            row_count: collected.rows.len(),
            rows: collected.rows,
            execution_time_ms: duration.as_millis() as u64,
            truncated: collected.rows_cut,
            bytes_truncated: collected.bytes_cut,
            truncated_cells: collected.truncated_cells,
            masked_columns: Vec::new(),
            null_cells: collected.nulls,
        })
    }

    /// Runs one query on `conn`. In read-only mode it first switches the
    /// database's own read-only switch on and afterwards puts the connection
    /// back as it was: Postgres and MySQL use a READ ONLY transaction that is
    /// always rolled back, SQLite uses `PRAGMA query_only`.
    ///
    /// Returns the result and whether the connection is clean enough to go
    /// back in the pool.
    async fn run_on<DB>(
        &self,
        conn: &mut DB::Connection,
        sql: &str,
        binds: &[String],
        options: RunOptions<'_>,
    ) -> (Result<Collected>, bool)
    where
        DB: sqlx::Database,
        DB::Row: CellText,
        for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
        <DB as sqlx::Database>::Arguments: IntoArguments<DB>,
        for<'q> String: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
    {
        let read_only = options.read_only;
        let sqlite = self.db_type == "sqlite";
        let first = self
            .run_once::<DB>(&mut *conn, sql, binds, options.clone())
            .await;
        match after_first_run(read_only, sqlite, first) {
            FirstRun::Done(r) => r,
            FirstRun::Again => {
                let again = self.run_once::<DB>(conn, sql, binds, options).await;
                after_second_run(sqlite, again)
            }
        }
    }

    async fn run_once<DB>(
        &self,
        conn: &mut DB::Connection,
        sql: &str,
        binds: &[String],
        options: RunOptions<'_>,
    ) -> (Result<Collected>, bool)
    where
        DB: sqlx::Database,
        DB::Row: CellText,
        for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
        <DB as sqlx::Database>::Arguments: IntoArguments<DB>,
        for<'q> String: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
    {
        let RunOptions {
            read_only,
            limits,
            timeout,
            session,
            canceller,
        } = options;
        let is_sqlite = self.db_type == "sqlite";
        let mut schema_before = None;
        if is_sqlite {
            // A cancelled safe-mode run on the single in-memory connection can
            // leave the authorizer installed; start every run without it.
            if let Err(e) = set_sqlite_authorizer(&mut *conn, false, is_sqlite).await {
                return (Err(e), false);
            }
            // The schema version, read on this same connection before
            // anything else about the schema. It is read again once the
            // rows are in (`schema_stable`): a change by another process
            // anywhere in between bumps it. Column names come from the
            // statement as prepared and the rows from when it steps, and
            // SQLite prepares again at step time when the schema moved, so
            // across a change they could come from two layouts.
            match sqlite_schema_version::<DB>(&mut *conn).await {
                Ok(v) => schema_before = Some(v),
                Err(e) => return (Err(e), false),
            }
            // This pooled connection may still hold the schema it loaded
            // earlier: a statement is prepared against that, and SQLite
            // notices the change only when it steps. Stepping a statement
            // that reads the schema first makes SQLite drop the old one, so
            // the query is prepared against the current one. (Reading the
            // version does not do that, and must come first: read after
            // this it could already show the newer schema while the query
            // is still prepared against the older.) Connections keep no
            // statement cache (see `connect`), because a cached statement
            // keeps the column names it was first prepared with.
            if let Err(e) = sqlx::raw_sql("SELECT 1 FROM sqlite_master LIMIT 1")
                .execute(&mut *conn)
                .await
            {
                return (Err(e.into()), false);
            }
        }
        if !read_only {
            if self.in_memory {
                // A cancelled read-only run may have left `query_only = ON` on
                // the only connection (it cannot be closed without losing the
                // data), so switch it off explicitly before a normal run.
                if let Err(e) = sqlx::raw_sql("PRAGMA query_only = OFF")
                    .execute(&mut *conn)
                    .await
                {
                    return (Err(e.into()), false);
                }
            }
            let result =
                collect_checked::<DB>(&mut *conn, sql, binds, limits, schema_before, false).await;
            // Same reasoning as below: a cut-short stream on Postgres/MySQL
            // leaves the rest of the result in flight, so close the connection.
            let clean = is_sqlite || !result.as_ref().is_ok_and(Collected::cut_short);
            return (result, clean);
        }
        let (begin, end) = match self.db_type.as_str() {
            // SET LOCAL ends with the transaction, so the server-side timeout
            // never outlives this run. It is capped at i32::MAX ms, the most
            // Postgres accepts. MySQL's max_execution_time only covers SELECT
            // and is session-wide, so it would need its own reset; MySQL
            // relies on the client-side timeout instead.
            "postgresql" => (
                format!(
                    "BEGIN READ ONLY; SET LOCAL statement_timeout = {}",
                    postgres_timeout_ms(timeout)
                ),
                "ROLLBACK",
            ),
            // DDL on MySQL commits the open transaction before it runs, so a
            // read-only transaction alone does not stop DROP or TRUNCATE. The
            // session-level setting covers the new transaction the DDL runs in.
            // The statement form (not the variable) also works on MariaDB < 11.1.
            "mysql" => (
                "SET SESSION TRANSACTION READ ONLY; START TRANSACTION READ ONLY".to_string(),
                "ROLLBACK; SET SESSION TRANSACTION READ WRITE",
            ),
            "sqlite" => (
                "PRAGMA query_only = ON".to_string(),
                "PRAGMA query_only = OFF",
            ),
            _ => return (Err(PolicyError::UnknownDatabase.into()), true),
        };
        // raw_sql sends plain text, not a prepared statement. `begin` is one of
        // the fixed statements chosen above, never user input.
        if let Err(e) = sqlx::raw_sql(sqlx::AssertSqlSafe(begin.as_str()))
            .execute(&mut *conn)
            .await
        {
            return (Err(e.into()), false);
        }
        // PostgreSQL and MySQL: read this session's id for a later cancel.
        // Inside the transaction just opened, so the id belongs to the
        // session that runs the query also behind a transaction-mode pooler,
        // and inside this run's timeout.
        if let (Some(ask), Some(canceller)) = (session_id_sql(&self.db_type), canceller) {
            match sqlx::raw_sql(ask).fetch_one(&mut *conn).await {
                // Parsed as a number: nothing else can reach the cancel.
                Ok(row) => match row.full_cell_text(0).trim().parse::<u64>() {
                    Ok(id) if id != 0 => session.store(id, Ordering::SeqCst),
                    _ => canceller.note_once("the server gave no usable session id"),
                },
                // The server answered, with an error (a proxy or a
                // compatible server without the function): the query still
                // runs, without a cancel. The failed statement aborted a
                // PostgreSQL transaction, so open it again.
                // The server stopped the id read itself: PostgreSQL's
                // statement timeout (this query's timeout), or a MySQL kill
                // or time limit. Reported as that, like the query itself
                // would be, never as a server without session ids.
                Err(e) if server_stop_of(&self.db_type, &e).is_some() => {
                    let stop = server_stop_of(&self.db_type, &e).expect("checked by the guard");
                    return (Err(stop.into_error(timeout)), false);
                }
                Err(e) if e.as_database_error().is_some() => {
                    canceller.note_once(&format!("no session id: {e}"));
                    for restart in [end, begin.as_str()] {
                        if let Err(e) = sqlx::raw_sql(sqlx::AssertSqlSafe(restart))
                            .execute(&mut *conn)
                            .await
                        {
                            return (Err(e.into()), false);
                        }
                    }
                }
                // No answer that makes sense: the connection may be out of
                // step, so stop here and the guard closes it.
                Err(e) => return (Err(e.into()), false),
            }
        }
        // Installed after `query_only` is on, because the authorizer denies
        // that pragma. In-memory databases are covered too: the authorizer is
        // per connection and removed again below.
        if is_sqlite {
            if let Err(e) = set_sqlite_authorizer(&mut *conn, true, is_sqlite).await {
                return (Err(e), false);
            }
        }
        // The stream is dropped inside `collect_capped`, before the reset below
        // runs on the same connection.
        let result =
            collect_checked::<DB>(&mut *conn, sql, binds, limits, schema_before, true).await;
        if is_sqlite
            && set_sqlite_authorizer(&mut *conn, false, is_sqlite)
                .await
                .is_err()
        {
            return (result, false);
        }
        // Postgres and MySQL keep sending the rest of a result the client
        // stopped reading, so after a cut-short run the connection is not
        // safe to reset or reuse: leave it unclean and the guard closes it.
        // SQLite finalizes the statement when the stream is dropped.
        if !is_sqlite && result.as_ref().is_ok_and(Collected::cut_short) {
            return (result, false);
        }
        let clean = end_run::<DB>(&mut *conn, end, session).await;
        (result, clean)
    }

    /// Runs a schema read (see `catalog`). Always read-only and always under
    /// the statement timeout and row cap, whatever the safe-mode switch says:
    /// loading the schema must never be able to write or to hang. Values reach
    /// the SQL only as bound parameters.
    pub(crate) async fn run_catalog(&self, sql: &str, binds: &[String]) -> Result<QueryResult> {
        match &self.pool {
            Pool::Any(pool) => self.run_in(pool, sql, true, binds, true, None).await,
            Pool::Sqlite(pool) => self.run_in(pool, sql, true, binds, true, None).await,
        }
    }

    /// Reads the schema: tables and views with their columns, through the same
    /// guarded path as queries (see `catalog`). Row counts are planner
    /// estimates, or `None` where the database has none. A table that
    /// vanishes mid-load is skipped; a failed column read keeps the table with
    /// no columns and is counted in `SchemaInfo::warnings`.
    ///
    /// Crate-private (public with the `test-db-layer` test feature): callers
    /// use `Gate::schema`, which audits the read.
    #[cfg(not(feature = "test-db-layer"))]
    pub(crate) async fn introspect(&self) -> Result<SchemaInfo> {
        super::catalog::load_schema(self).await
    }

    /// See the crate-private version; public for the `test-db-layer` feature.
    #[cfg(feature = "test-db-layer")]
    #[doc(hidden)]
    pub async fn introspect(&self) -> Result<SchemaInfo> {
        super::catalog::load_schema(self).await
    }
}

/// A query with `binds` attached in order as text parameters.
/// Ends a read-only run with `end` (ROLLBACK and the like). Returns whether
/// the connection may go back to the pool.
///
/// The session id is forgotten first, before anything is sent: once the
/// transaction is over a pooler may give the backend to another client, so a
/// run dropped from here on must not send a cancel any more.
async fn end_run<DB>(conn: &mut DB::Connection, end: &'static str, session: &AtomicU64) -> bool
where
    DB: sqlx::Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    session.store(0, Ordering::SeqCst);
    sqlx::raw_sql(end).execute(&mut *conn).await.is_ok()
}

/// SQLite's schema cookie, read on `conn`. It changes whenever any process
/// changes the schema.
async fn sqlite_schema_version<DB>(conn: &mut DB::Connection) -> Result<i64>
where
    DB: sqlx::Database,
    DB::Row: CellText,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let row = sqlx::raw_sql("PRAGMA schema_version")
        .fetch_one(&mut *conn)
        .await?;
    row.full_cell_text(0)
        .trim()
        .parse::<i64>()
        .map_err(|_| anyhow::anyhow!("could not read the SQLite schema version"))
}

/// Whether a result that has rows may be kept: `before` is the schema
/// version read before the query was prepared and `after` the one read
/// when its rows were in. An empty result has no values to give away.
fn keep_result(before: Option<i64>, after: i64, has_rows: bool) -> bool {
    !has_rows || before.is_none_or(|b| b == after)
}

/// Whether a driver error is of the kind a changed schema causes: a column
/// that is not there or does not decode as expected, a table or column that
/// no longer exists, or SQLite's own "schema has changed" (SQLITE_SCHEMA,
/// code 17). Overflow, syntax, constraint and interrupt errors are not.
fn looks_like_schema_error(e: &anyhow::Error) -> bool {
    use sqlx::Error as E;
    match e.downcast_ref::<E>() {
        Some(
            E::ColumnIndexOutOfBounds { .. }
            | E::ColumnNotFound(_)
            | E::ColumnDecode { .. }
            | E::Decode(_),
        ) => true,
        Some(E::Database(d)) => {
            is_sqlite_schema_code(e)
                || d.message().starts_with("no such column")
                || d.message().starts_with("no such table")
        }
        _ => false,
    }
}

/// SQLITE_SCHEMA: it can only mean the schema changed, whatever the version
/// read afterwards says.
fn is_sqlite_schema_code(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<sqlx::Error>(),
        Some(sqlx::Error::Database(d)) if d.code().is_some_and(|c| c == "17")
    )
}

/// SQLITE_SCHEMA from any statement of a run (also the ones that set it up)
/// is reported as a schema change. Only on SQLite: code "17" means
/// something else on other databases.
fn name_schema_code<T>(sqlite: bool, r: Result<T>) -> Result<T> {
    match r {
        Err(e) if sqlite && is_sqlite_schema_code(&e) => Err(QueryError::SchemaChanged.into()),
        r => r,
    }
}

/// What `run_on` does after the first run of a query.
enum FirstRun<T> {
    /// This is the answer.
    Done((Result<T>, bool)),
    /// Run it once more.
    Again,
}

/// Maps the first run's result and decides about the one retry: only a
/// read, only after a schema change, and only on a connection that came
/// back clean. A code 17 from a setup step (the schema refresh, the version
/// read, `query_only`) is reported as a schema change but not retried,
/// because those steps leave the connection unclean.
fn after_first_run<T>(read_only: bool, sqlite: bool, first: (Result<T>, bool)) -> FirstRun<T> {
    let first = (name_schema_code(sqlite, first.0), first.1);
    if retry_wanted(read_only, &first.0, first.1) {
        FirstRun::Again
    } else {
        FirstRun::Done(first)
    }
}

/// The retry is the last run: its result is only mapped.
fn after_second_run<T>(sqlite: bool, again: (Result<T>, bool)) -> (Result<T>, bool) {
    (name_schema_code(sqlite, again.0), again.1)
}

/// A schema-like error stays what it is unless the schema version moved
/// during the run (or it is SQLITE_SCHEMA), in which case it is reported as
/// a schema change.
fn remap_failure(e: anyhow::Error, before: i64, after: Option<i64>) -> anyhow::Error {
    if is_sqlite_schema_code(&e) || schema_moved(before, after) {
        QueryError::SchemaChanged.into()
    } else {
        e
    }
}

/// Whether a finished run is run again: only a read, only after
/// `SchemaChanged`, only when its connection came back clean. `run_on`
/// calls this once, on the first run, so there is at most one more run.
fn retry_wanted<T>(read_only: bool, first: &Result<T>, clean: bool) -> bool {
    read_only
        && clean
        && matches!(
            first,
            Err(e) if matches!(e.downcast_ref::<QueryError>(), Some(QueryError::SchemaChanged))
        )
}

/// Whether the schema version read after a failed run differs from the one
/// read before it.
fn schema_moved(before: i64, after: Option<i64>) -> bool {
    after.is_some_and(|a| a != before)
}

/// Runs one query and collects its rows. On SQLite (`before` is set) a
/// panic, or an error that looks like a schema or shape mismatch
/// (`looks_like_schema_error`), while the schema changed under the query is
/// reported as `SchemaChanged` (a read-only run only: `settle` is true
/// there), and a result is dropped if the schema moved while it was read
/// (`schema_stable`). Only schema-like errors and panics are remapped: any
/// other error, and a panic or error with the schema unchanged, stays what
/// it was. SQLITE_SCHEMA (code 17) is always a schema change.
async fn collect_checked<DB>(
    conn: &mut DB::Connection,
    sql: &str,
    binds: &[String],
    limits: Limits,
    before: Option<i64>,
    settle: bool,
) -> Result<Collected>
where
    DB: sqlx::Database,
    DB::Row: CellText,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    <DB as sqlx::Database>::Arguments: IntoArguments<DB>,
    for<'q> String: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
{
    use futures_util::FutureExt;
    let Some(b) = before else {
        return collect_capped(bound::<DB>(sql, binds).fetch(&mut *conn), limits).await;
    };
    let ran = std::panic::AssertUnwindSafe(collect_capped(
        bound::<DB>(sql, binds).fetch(&mut *conn),
        limits,
    ))
    .catch_unwind()
    .await;
    match ran {
        Ok(Ok(c)) => schema_stable::<DB>(&mut *conn, before, Ok(c)).await,
        Ok(Err(e)) => {
            if settle && looks_like_schema_error(&e) {
                let after = sqlite_schema_version::<DB>(&mut *conn).await.ok();
                return Err(remap_failure(e, b, after));
            }
            Err(e)
        }
        Err(panic) => {
            let after = if settle {
                sqlite_schema_version::<DB>(&mut *conn).await.ok()
            } else {
                None
            };
            if schema_moved(b, after) {
                Err(QueryError::SchemaChanged.into())
            } else {
                std::panic::resume_unwind(panic)
            }
        }
    }
}

/// SQLite: drops a result whose schema changed during the query (see
/// `keep_result`). Only results with rows are checked, so the user's own
/// DDL in write mode, which returns none, is not undone by this.
async fn schema_stable<DB>(
    conn: &mut DB::Connection,
    before: Option<i64>,
    result: Result<Collected>,
) -> Result<Collected>
where
    DB: sqlx::Database,
    DB::Row: CellText,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let Some(b) = before else { return result };
    let Ok(c) = result else { return result };
    if c.rows.is_empty() {
        return Ok(c);
    }
    let after = sqlite_schema_version::<DB>(&mut *conn).await?;
    if keep_result(Some(b), after, true) {
        Ok(c)
    } else {
        Err(QueryError::SchemaChanged.into())
    }
}

fn bound<'q, DB>(
    sql: &'q str,
    binds: &[String],
) -> sqlx::query::Query<'q, DB, <DB as sqlx::Database>::Arguments>
where
    DB: sqlx::Database,
    for<'a> String: sqlx::Encode<'a, DB> + sqlx::Type<DB>,
{
    // sqlx 0.9 only takes `&'static str` unless the caller vouches for the text.
    // Running the user's own SQL is the point of this client; the SQL policy
    // and the read-only layers (not string building) are what guard it.
    let mut q = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql));
    for b in binds {
        q = q.bind(b.clone());
    }
    q
}

/// The three caps one query runs under.
#[derive(Clone, Copy)]
struct Limits {
    max_rows: usize,
    max_cell_bytes: usize,
    max_result_bytes: usize,
}

/// What `collect_capped` kept, already as display text.
/// How `run_on` runs one query.
#[derive(Clone)]
struct RunOptions<'a> {
    read_only: bool,
    limits: Limits,
    timeout: Duration,
    /// Where to leave the session id (see `ReadOnlyGuard::session`).
    session: &'a AtomicU64,
    canceller: Option<&'a Canceller>,
}

struct Collected {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
    /// The row cap stopped the read: more rows existed.
    rows_cut: bool,
    /// The result byte cap stopped the read (more rows existed) or shortened
    /// cells of the first row.
    bytes_cut: bool,
    /// Cells shortened by the cell byte cap, in the rows that were kept.
    truncated_cells: usize,
    /// Which kept cells are SQL NULL, row by row.
    nulls: Vec<Vec<bool>>,
}

impl Collected {
    /// True when the stream was dropped before it ended.
    fn cut_short(&self) -> bool {
        self.rows_cut || self.bytes_cut
    }
}

/// Reads rows from `stream` until it ends, one more than `max_rows` has
/// arrived, or the next row would take the text past `max_result_bytes` (that
/// extra row only proves there was more). Each row becomes display text at
/// once, with every cell capped at `max_cell_bytes`, so the raw row is freed
/// and kept text stays under the caps. The first row is always kept, so a
/// result is never empty just because its first row is wide. The stream is
/// dropped on return, which releases the connection it borrows.
async fn collect_capped<R, S>(mut stream: S, limits: Limits) -> Result<Collected>
where
    R: CellText,
    S: futures_util::Stream<Item = Result<R, sqlx::Error>> + Unpin,
{
    let mut out = Collected {
        columns: Vec::new(),
        rows: Vec::new(),
        rows_cut: false,
        bytes_cut: false,
        truncated_cells: 0,
        nulls: Vec::new(),
    };
    let mut bytes = 0usize;
    while let Some(row) = stream.try_next().await? {
        if out.rows.len() == limits.max_rows {
            out.rows_cut = true;
            break;
        }
        if out.columns.is_empty() {
            out.columns = row.columns().iter().map(|c| c.name().to_string()).collect();
        }
        let mut cells = Vec::with_capacity(out.columns.len());
        let null_row: Vec<bool> = (0..out.columns.len())
            .map(|i| row.is_null_cell(i))
            .collect();
        let mut cut_cells = 0;
        let mut row_bytes = 0usize;
        for i in 0..out.columns.len() {
            // The first row is always kept, so bound it here: once it has
            // used the result cap, its remaining cells shrink to the marker.
            let cell_cap = if out.rows.is_empty() {
                limits
                    .max_cell_bytes
                    .min(limits.max_result_bytes.saturating_sub(row_bytes))
            } else {
                limits.max_cell_bytes
            };
            let (text, cut) = row.cell_text(i, cell_cap);
            // A cut by the reduced first-row cap is the result cap's doing:
            // count it there, not as a cell-cap cut, so the hint names the
            // limit that actually applied.
            let by_result_cap = cut && cell_cap < limits.max_cell_bytes;
            if by_result_cap {
                out.bytes_cut = true;
            }
            row_bytes = row_bytes.saturating_add(text.len());
            cut_cells += usize::from(cut && !by_result_cap);
            cells.push(text);
        }
        if !out.rows.is_empty() && bytes.saturating_add(row_bytes) > limits.max_result_bytes {
            out.bytes_cut = true;
            break;
        }
        bytes = bytes.saturating_add(row_bytes);
        out.truncated_cells += cut_cells;
        out.rows.push(cells);
        out.nulls.push(null_row);
    }
    Ok(out)
}

/// Milliseconds in `d`, saturating at `u64::MAX` instead of truncating.
fn millis_saturating(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Value for Postgres `statement_timeout` (milliseconds, at most i32::MAX).
fn postgres_timeout_ms(d: Duration) -> u64 {
    millis_saturating(d).clamp(1, i32::MAX as u64)
}

fn format_timeout(d: Duration) -> String {
    if d.subsec_millis() == 0 {
        format!("{} s", d.as_secs())
    } else {
        format!("{:.1} s", d.as_secs_f64())
    }
}

#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub row_count: usize,
    pub execution_time_ms: u64,
    /// True when the row cap stopped the query early: more rows existed.
    pub truncated: bool,
    /// True when the result byte cap applied: it stopped the query early
    /// (more rows existed) or shortened cells of the first row.
    pub bytes_truncated: bool,
    /// How many cells were shortened by the cell byte cap. Each one ends in a
    /// `… [truncated, N bytes in all]` marker.
    pub truncated_cells: usize,
    /// Names of the columns whose values were replaced by masking. Set by
    /// `Gate`; empty when no mask applied.
    pub masked_columns: Vec<String>,
    /// Which cells are SQL NULL, row by row (the text of such a cell is
    /// `NULL`, which a text value can also be). Empty when not known; a cell
    /// that masking replaced is never NULL here.
    pub null_cells: Vec<Vec<bool>>,
}

impl QueryResult {
    /// "12 rows", or "1000 rows (cut at the row limit)" when truncated. The
    /// result byte cap and shortened cells are named too.
    pub fn rows_label(&self) -> String {
        let mut notes = Vec::new();
        if self.truncated {
            notes.push("cut at the row limit".to_string());
        }
        if self.bytes_truncated {
            notes.push("cut at the result size limit".to_string());
        }
        if self.truncated_cells > 0 {
            notes.push(format!(
                "{} {} shortened at the cell size limit",
                self.truncated_cells,
                if self.truncated_cells == 1 {
                    "cell"
                } else {
                    "cells"
                }
            ));
        }
        if notes.is_empty() {
            format!("{} rows", self.row_count)
        } else {
            format!("{} rows ({})", self.row_count, notes.join("; "))
        }
    }

    /// The hint for the user when a size cap changed the result, or `None`.
    pub fn size_cap_hint(&self) -> Option<String> {
        let mut keys = Vec::new();
        if self.bytes_truncated {
            keys.push("max_result_bytes");
        }
        if self.truncated_cells > 0 {
            keys.push("max_cell_bytes");
        }
        if keys.is_empty() {
            None
        } else {
            Some(format!(
                "Results were shortened by size caps; raise {} in config.toml to see more.",
                keys.join(" or ")
            ))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn temp_db_url(name: &str) -> (std::path::PathBuf, String) {
        let path = std::env::temp_dir().join(format!(
            "querywise-conn-{}-{}-{}.db",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let url = format!("sqlite:{}?mode=rwc", path.display());
        (path, url)
    }

    fn sqlite_pool(db: &Database) -> &SqlitePool {
        match &db.pool {
            Pool::Sqlite(p) => p,
            Pool::Any(_) => panic!("expected a SQLite pool"),
        }
    }

    async fn first_cell(db: &Database, sql: &str) -> String {
        db.execute_query(sql).await.unwrap().rows[0][0].clone()
    }

    #[tokio::test]
    async fn database_layer_blocks_writes_even_if_the_policy_is_skipped() {
        let (path, url) = temp_db_url("layer2");
        let db = Database::connect(&url).await.unwrap();
        db.execute_query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
            .await
            .unwrap();
        db.execute_query("INSERT INTO t (name) VALUES ('a'), ('b')")
            .await
            .unwrap();
        // Bypasses the SQL policy on purpose: only PRAGMA query_only stands here.
        let err = db
            .execute_read_only_unchecked("DELETE FROM t")
            .await
            .unwrap_err()
            .to_string()
            .to_lowercase();
        assert!(
            err.contains("readonly") || err.contains("read-only") || err.contains("read only"),
            "{}",
            err
        );
        assert_eq!(first_cell(&db, "SELECT COUNT(*) FROM t").await, "2");
        // The pragma must not stick to the pooled connection afterwards.
        db.execute_query("INSERT INTO t (name) VALUES ('c')")
            .await
            .unwrap();
        assert_eq!(first_cell(&db, "SELECT COUNT(*) FROM t").await, "3");
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    /// A run dropped while its transaction is ending (or after) must not
    /// send a cancel: the id is gone before the end statement goes out.
    #[tokio::test]
    async fn the_session_id_is_forgotten_before_the_transaction_ends() {
        use futures_util::FutureExt;
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let mut conn = sqlite_pool(&db).acquire().await.unwrap();
        let session = AtomicU64::new(4242);
        {
            let end = end_run::<sqlx::Sqlite>(&mut conn, "PRAGMA query_only = OFF", &session);
            // Not started: the id is still there.
            assert_eq!(session.load(Ordering::SeqCst), 4242);
            // Polled once and dropped, as Esc or the timeout would.
            let _ = end.now_or_never();
        }
        assert_eq!(session.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancel_statements_take_nothing_but_a_number() {
        assert_eq!(
            cancel_sql("postgresql", 7).unwrap(),
            "SELECT CAST(pg_cancel_backend(7) AS TEXT)"
        );
        assert_eq!(cancel_sql("mysql", 7).unwrap(), "KILL QUERY 7");
        assert_eq!(cancel_sql("sqlite", 7), None);
        assert!(session_id_sql("sqlite").is_none());
    }

    #[tokio::test]
    async fn cancelled_read_only_run_does_not_leave_the_connection_read_only() {
        let (path, url) = temp_db_url("cancel");
        let db = Database::connect(&url).await.unwrap();
        db.execute_query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
            .await
            .unwrap();
        // A slow query, dropped by the timeout after PRAGMA query_only = ON.
        let slow = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3000000) SELECT count(*) FROM c";
        let r = tokio::time::timeout(
            std::time::Duration::from_millis(30),
            db.execute_read_only_unchecked(slow),
        )
        .await;
        assert!(r.is_err(), "the query should have been cancelled");
        // Check every pooled connection, not just the next one handed out.
        let mut held = Vec::new();
        for _ in 0..5 {
            held.push(sqlite_pool(&db).acquire().await.unwrap());
        }
        for conn in held.iter_mut() {
            let row = sqlx::query("PRAGMA query_only")
                .fetch_one(&mut **conn)
                .await
                .unwrap();
            let v: i64 = row.try_get(0).unwrap();
            assert_eq!(v, 0, "a pooled connection kept query_only = ON");
        }
        drop(held);
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn cancelled_read_only_run_keeps_an_in_memory_database_usable() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
            .await
            .unwrap();
        let slow = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3000000) SELECT count(*) FROM c";
        let r = tokio::time::timeout(
            std::time::Duration::from_millis(30),
            db.execute_read_only_unchecked(slow),
        )
        .await;
        assert!(r.is_err(), "the query should have been cancelled");
        // Writes work again and the earlier table survived. The cancelled
        // query may still hold the one connection for a while (slow CI), so
        // `Busy` is allowed until it lets go; any other error fails the test.
        let mut attempts = 0;
        loop {
            match db.execute_query("INSERT INTO t (name) VALUES ('a')").await {
                Ok(_) => break,
                Err(e)
                    if matches!(e.downcast_ref::<QueryError>(), Some(QueryError::Busy))
                        && attempts < 5 =>
                {
                    attempts += 1
                }
                Err(e) => panic!("{}", e),
            }
        }
        assert_eq!(first_cell(&db, "SELECT COUNT(*) FROM t").await, "1");
    }

    const SLOW: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 50000000) SELECT count(*) FROM c";

    async fn db_with_rows(url: &str, n: usize) -> Database {
        let db = Database::connect(url).await.unwrap();
        db.execute_query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
            .await
            .unwrap();
        for i in 0..n {
            db.execute_query(&format!("INSERT INTO t (name) VALUES ('r{}')", i))
                .await
                .unwrap();
        }
        db
    }

    #[tokio::test]
    async fn row_cap_truncates_and_sets_the_flag() {
        for read_only in [false, true] {
            let db = db_with_rows("sqlite::memory:", 10).await;
            db.set_limits(3, std::time::Duration::from_secs(30));
            db.set_read_only(read_only);
            let r = db
                .execute_query("SELECT id FROM t ORDER BY id")
                .await
                .unwrap();
            assert_eq!(r.rows.len(), 3, "read_only={}", read_only);
            assert_eq!(r.row_count, 3);
            assert!(r.truncated, "read_only={}", read_only);
            assert_eq!(r.rows[2][0], "3");
        }
    }

    #[tokio::test]
    async fn a_row_limit_only_lowers_the_cap() {
        let db = db_with_rows("sqlite::memory:", 10).await;
        db.set_limits(4, std::time::Duration::from_secs(30));
        for (limit, want, cut) in [
            (Some(2), 2, true),
            (Some(4), 4, true),
            (Some(5), 4, true),
            (Some(usize::MAX), 4, true),
            (Some(0), 1, true),
            (None, 4, true),
        ] {
            let r = db
                .execute_query_limited("SELECT id FROM t ORDER BY id", limit)
                .await
                .unwrap();
            assert_eq!(r.rows.len(), want, "{limit:?}");
            assert_eq!(r.truncated, cut, "{limit:?}");
        }
        let r = db
            .execute_query_limited("SELECT id FROM t WHERE id <= 2", Some(3))
            .await
            .unwrap();
        assert_eq!((r.rows.len(), r.truncated), (2, false));
    }

    #[tokio::test]
    async fn fewer_rows_than_the_cap_is_not_truncated() {
        for read_only in [false, true] {
            let db = db_with_rows("sqlite::memory:", 3).await;
            db.set_limits(3, std::time::Duration::from_secs(30));
            db.set_read_only(read_only);
            // Exactly at the cap is not truncated either.
            let r = db.execute_query("SELECT id FROM t").await.unwrap();
            assert_eq!(r.row_count, 3);
            assert!(!r.truncated, "read_only={}", read_only);
            db.set_limits(5, std::time::Duration::from_secs(30));
            let r = db.execute_query("SELECT id FROM t").await.unwrap();
            assert!(!r.truncated);
        }
    }

    #[tokio::test]
    async fn default_limits_are_1000_rows_and_30_seconds() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let r = db
            .execute_query(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 1500) SELECT x FROM c",
            )
            .await
            .unwrap();
        assert_eq!(r.row_count, 1000);
        assert!(r.truncated);
    }

    #[test]
    fn cap_cell_cuts_on_a_char_boundary_and_marks_it() {
        // "あ" is 3 bytes: a cap of 4 must fall back to 3, never split it.
        let (t, cut) = cap_cell("ああああ".to_string(), 4);
        assert!(cut);
        assert_eq!(t, "あ… [truncated, 12 bytes in all]");
        // Cap inside the first character leaves only the marker.
        let (t, cut) = cap_cell("あ".to_string(), 2);
        assert!(cut);
        assert!(t.starts_with("… [truncated"), "{t}");
        // At the cap is not cut.
        assert_eq!(cap_cell("あい".to_string(), 6), ("あい".to_string(), false));
    }

    #[test]
    fn cap_cell_frees_the_cut_memory() {
        let big = "x".repeat(1_000_000);
        let (t, cut) = cap_cell(big, 1000);
        assert!(cut);
        assert!(t.capacity() <= 1000 + 64 + 16, "capacity {}", t.capacity());
    }

    #[tokio::test]
    async fn one_wide_first_row_stays_under_the_result_cap() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let cols: Vec<String> = (0..200)
            .map(|i| format!("replace(hex(zeroblob(15000)), '0', 'a') AS c{i}"))
            .collect();
        db.set_byte_limits(1_000_000, 1024 * 1024);
        let r = db
            .execute_query(&format!("SELECT {}", cols.join(", ")))
            .await
            .unwrap();
        assert_eq!(r.rows.len(), 1);
        let total: usize = r.rows[0].iter().map(|c| c.len()).sum();
        assert!(total <= 1024 * 1024 + 200 * 64, "total {total}");
        assert!(r.bytes_truncated);
        // Every cut here came from the result cap, not the 64 KiB cell cap.
        assert_eq!(r.truncated_cells, 0);
    }

    #[tokio::test]
    async fn large_cell_is_cut_on_a_multibyte_boundary() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.set_byte_limits(10, 1_000_000);
        let r = db
            .execute_query("SELECT 'ああああああ' AS a, 'short' AS b")
            .await
            .unwrap();
        // 10 bytes falls inside the fourth "あ"; three whole ones are kept.
        assert_eq!(r.rows[0][0], "あああ… [truncated, 18 bytes in all]");
        assert_eq!(r.rows[0][1], "short");
        assert_eq!(r.truncated_cells, 1);
        assert!(!r.truncated && !r.bytes_truncated);
        assert_eq!(
            r.rows_label(),
            "1 rows (1 cell shortened at the cell size limit)"
        );
    }

    #[tokio::test]
    async fn result_stops_at_the_byte_cap_and_reports_it() {
        for read_only in [false, true] {
            let db = db_with_rows("sqlite::memory:", 10).await;
            db.set_read_only(read_only);
            // Each row of `SELECT name` is 2 or 3 bytes ('r0'..'r9' = 2).
            // Cap 7: three rows (6 bytes) fit, a fourth would make 8.
            db.set_byte_limits(1000, 7);
            let r = db
                .execute_query("SELECT name FROM t ORDER BY id")
                .await
                .unwrap();
            assert_eq!(r.row_count, 3, "read_only={read_only}");
            assert!(r.bytes_truncated, "read_only={read_only}");
            assert!(!r.truncated);
            assert!(r.rows_label().contains("cut at the result size limit"));
            assert!(r.size_cap_hint().unwrap().contains("max_result_bytes"));
            // Exactly at the cap is not cut.
            db.set_byte_limits(1000, 20);
            let r = db
                .execute_query("SELECT name FROM t ORDER BY id")
                .await
                .unwrap();
            assert_eq!(r.row_count, 10);
            assert!(!r.bytes_truncated);
            // Writes still work afterwards.
            db.set_read_only(false);
            db.execute_query("INSERT INTO t (name) VALUES ('x')")
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_wide_first_row_is_still_returned() {
        let db = db_with_rows("sqlite::memory:", 3).await;
        db.set_byte_limits(1000, 1);
        let r = db
            .execute_query("SELECT name FROM t ORDER BY id")
            .await
            .unwrap();
        assert_eq!(r.row_count, 1);
        assert!(r.bytes_truncated);
    }

    #[tokio::test]
    async fn byte_cap_defaults_apply_without_config() {
        assert_eq!(DEFAULT_MAX_CELL_BYTES, 64 * 1024);
        assert_eq!(DEFAULT_MAX_RESULT_BYTES, 16 * 1024 * 1024);
        let db = Database::connect("sqlite::memory:").await.unwrap();
        // 200000 characters: over the 64 KiB cell cap.
        let r = db
            .execute_query("SELECT hex(zeroblob(100000)) AS big")
            .await
            .unwrap();
        assert_eq!(r.truncated_cells, 1);
        assert!(r.rows[0][0].len() > DEFAULT_MAX_CELL_BYTES);
        assert!(r.rows[0][0].len() < DEFAULT_MAX_CELL_BYTES + 100);
        assert!(r.rows[0][0].ends_with("[truncated, 200000 bytes in all]"));
        // 300 rows of 60000 bytes: 279 fit in 16 MiB.
        let r = db
            .execute_query(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 300) \
                 SELECT hex(zeroblob(30000)) FROM c",
            )
            .await
            .unwrap();
        assert_eq!(r.row_count, 279);
        assert!(r.bytes_truncated);
        assert_eq!(r.truncated_cells, 0);
    }

    #[tokio::test]
    async fn binary_cells_are_shown_as_a_marker_not_their_bytes() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let r = db
            .execute_query("SELECT zeroblob(1000000) AS b")
            .await
            .unwrap();
        assert_eq!(r.rows[0][0], "<binary>");
        assert_eq!(r.truncated_cells, 0);
    }

    #[test]
    fn set_byte_limits_floors_at_one() {
        let db = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Database::connect("sqlite::memory:"))
            .unwrap();
        db.set_byte_limits(0, 0);
        assert_eq!(db.max_cell_bytes.load(Ordering::SeqCst), 1);
        assert_eq!(db.max_result_bytes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn writes_work_after_a_truncated_read_only_run() {
        let (path, url) = temp_db_url("trunc");
        let db = db_with_rows(&url, 10).await;
        db.set_limits(2, std::time::Duration::from_secs(30));
        db.set_read_only(true);
        let r = db.execute_query("SELECT id FROM t").await.unwrap();
        assert!(r.truncated);
        db.set_read_only(false);
        for _ in 0..6 {
            db.execute_query("INSERT INTO t (name) VALUES ('x')")
                .await
                .unwrap();
        }
        db.set_limits(1000, std::time::Duration::from_secs(30));
        assert_eq!(first_cell(&db, "SELECT COUNT(*) FROM t").await, "16");
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn writes_work_after_a_truncated_read_only_run_in_memory() {
        let db = db_with_rows("sqlite::memory:", 10).await;
        db.set_limits(2, std::time::Duration::from_secs(30));
        db.set_read_only(true);
        assert!(
            db.execute_query("SELECT id FROM t")
                .await
                .unwrap()
                .truncated
        );
        db.set_read_only(false);
        db.execute_query("INSERT INTO t (name) VALUES ('x')")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn slow_query_times_out_and_the_database_stays_usable() {
        for read_only in [false, true] {
            let (path, url) = temp_db_url("timeout");
            let db = db_with_rows(&url, 1).await;
            db.set_limits(1000, std::time::Duration::from_millis(100));
            db.set_read_only(read_only);
            let err = db.execute_query(SLOW).await.unwrap_err();
            assert!(QueryError::is_timeout(&err), "{}", err);
            assert!(err.to_string().contains("a write may still be applied"));
            db.set_read_only(false);
            db.set_limits(1000, std::time::Duration::from_secs(30));
            db.execute_query("INSERT INTO t (name) VALUES ('after')")
                .await
                .unwrap();
            assert_eq!(first_cell(&db, "SELECT COUNT(*) FROM t").await, "2");
            drop(db);
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn timeout_in_memory_is_typed_and_the_database_recovers() {
        let db = db_with_rows("sqlite::memory:", 1).await;
        db.set_limits(1000, std::time::Duration::from_millis(20));
        db.set_read_only(true);
        let err = db
            .execute_query(&SLOW.replace("50000000", "4000000"))
            .await
            .unwrap_err();
        assert!(QueryError::is_timeout(&err), "{}", err);
        db.set_read_only(false);
        // The cancelled query may still be finishing on the one connection
        // (it cannot be closed): the next run waits for it. Here it is short
        // enough that the next run works or reports Busy. A first query that
        // runs longer than the next timeout can still make the next run time
        // out; that case is not covered.
        db.set_limits(1000, std::time::Duration::from_secs(30));
        if let Err(e) = db
            .execute_query("INSERT INTO t (name) VALUES ('after')")
            .await
        {
            assert!(
                matches!(e.downcast_ref::<QueryError>(), Some(QueryError::Busy)),
                "{}",
                e
            );
        }
    }

    #[test]
    fn set_limits_saturates_and_floors() {
        let db = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Database::connect("sqlite::memory:"))
            .unwrap();
        db.set_limits(0, Duration::ZERO);
        assert_eq!(db.max_rows.load(Ordering::SeqCst), 1);
        assert_eq!(db.timeout_ms.load(Ordering::SeqCst), 1);
        db.set_limits(5, Duration::MAX);
        assert_eq!(db.timeout_ms.load(Ordering::SeqCst), u64::MAX);
        assert_eq!(postgres_timeout_ms(Duration::MAX), i32::MAX as u64);
        assert_eq!(postgres_timeout_ms(Duration::ZERO), 1);
        assert_eq!(postgres_timeout_ms(Duration::from_secs(5)), 5000);
    }

    async fn assert_write_refused(db: &Database) {
        let err = db
            .execute_read_only_unchecked("INSERT INTO t (name) VALUES ('sneaky')")
            .await
            .unwrap_err()
            .to_string()
            .to_lowercase();
        assert!(
            err.contains("attempt to write a readonly database"),
            "{}",
            err
        );
    }

    #[tokio::test]
    async fn read_only_still_enforced_after_a_truncated_safe_run() {
        let (path, url) = temp_db_url("ro-trunc");
        let db = db_with_rows(&url, 10).await;
        db.set_limits(2, Duration::from_secs(30));
        db.set_read_only(true);
        assert!(
            db.execute_query("SELECT id FROM t")
                .await
                .unwrap()
                .truncated
        );
        for _ in 0..6 {
            assert_write_refused(&db).await;
        }
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn read_only_still_enforced_after_a_timed_out_safe_run() {
        let (path, url) = temp_db_url("ro-timeout");
        let db = db_with_rows(&url, 1).await;
        db.set_limits(1000, Duration::from_millis(50));
        db.set_read_only(true);
        let err = db.execute_query(SLOW).await.unwrap_err();
        assert!(QueryError::is_timeout(&err), "{}", err);
        for _ in 0..6 {
            assert_write_refused(&db).await;
        }
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    // ---- the server-side cancel, without a server ----
    #[test]
    fn each_server_stop_reports_its_own_error() {
        let t = Duration::from_secs(7);
        let q = |stop: ServerStop| {
            stop.into_error(t)
                .downcast::<QueryError>()
                .expect("a QueryError")
        };
        assert!(matches!(q(ServerStop::Timeout), QueryError::Timeout { after } if after == t));
        assert!(matches!(
            q(ServerStop::Killed),
            QueryError::ServerStopped(m) if m == SERVER_KILLED
        ));
        assert!(matches!(
            q(ServerStop::TimeLimit),
            QueryError::ServerStopped(m) if m == SERVER_TIME_LIMIT
        ));
    }

    #[test]
    fn only_postgres_57014_is_the_querys_own_timeout() {
        use ServerStop::*;
        assert_eq!(
            server_stop("postgresql", Some("57014"), None),
            Some(Timeout)
        );
        // A missing function, or any other error, is no stop at all.
        assert_eq!(server_stop("postgresql", Some("42883"), None), None);
        assert_eq!(server_stop("postgresql", None, None), None);

        // MySQL / MariaDB: never a timeout of ours.
        // 1317 ER_QUERY_INTERRUPTED (a DBA's KILL QUERY).
        assert_eq!(
            server_stop("mysql", Some("70100"), Some(1317)),
            Some(Killed)
        );
        // The number is unknown: SQLSTATE 70100 alone is still a kill.
        assert_eq!(server_stop("mysql", Some("70100"), None), Some(Killed));
        // 3024 ER_QUERY_TIMEOUT (max_execution_time), SQLSTATE HY000.
        assert_eq!(
            server_stop("mysql", Some("HY000"), Some(3024)),
            Some(TimeLimit)
        );
        // MariaDB 1969 ER_STATEMENT_TIMEOUT shares SQLSTATE 70100.
        assert_eq!(
            server_stop("mysql", Some("70100"), Some(1969)),
            Some(TimeLimit)
        );
        // HY000 is the general state: without the number it says nothing.
        assert_eq!(server_stop("mysql", Some("HY000"), None), None);
        assert_eq!(server_stop("mysql", Some("42000"), Some(1305)), None);
        // 57014 means nothing on MySQL, 70100 nothing on PostgreSQL.
        assert_eq!(server_stop("mysql", Some("57014"), None), None);
        assert_eq!(server_stop("postgresql", Some("70100"), None), None);
        assert_eq!(server_stop("sqlite", Some("57014"), None), None);
    }

    #[test]
    fn a_query_the_server_stopped_is_not_a_timeout() {
        for text in [SERVER_KILLED, SERVER_TIME_LIMIT] {
            let e: anyhow::Error = QueryError::ServerStopped(text).into();
            assert!(!QueryError::is_timeout(&e));
            assert_eq!(e.to_string(), text);
            assert!(!e.to_string().contains("timed out"));
        }
    }

    pub(crate) async fn fake_canceller(db_type: &str) -> Canceller {
        sqlx::any::install_default_drivers();
        Canceller {
            pool: AnyPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(5))
                .connect("sqlite::memory:")
                .await
                .unwrap(),
            db_type: db_type.to_string(),
            failures: Arc::default(),
            noted: Arc::default(),
        }
    }

    fn failures_of(c: &Canceller) -> Vec<CancelFailure> {
        std::mem::take(&mut *c.failures.lock().unwrap())
    }

    /// A LostCancel dropped unsent records a failure naming the SQL.
    #[tokio::test]
    async fn lost_cancel_dropped_unsent_is_recorded() {
        let c = fake_canceller("postgresql").await;
        drop(LostCancel {
            canceller: c.clone(),
            sql: "SELECT 1".into(),
            sent: false,
        });
        let f = failures_of(&c);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].sql.as_deref(), Some("SELECT 1"));
        assert!(f[0].message.contains("shutting down"));
        // done(): nothing recorded
        LostCancel {
            canceller: c.clone(),
            sql: "SELECT 2".into(),
            sent: false,
        }
        .done();
        assert!(failures_of(&c).is_empty());
    }

    /// A server that errors on the cancel
    /// statement is reported with the query's SQL, never silently.
    #[tokio::test]
    async fn send_error_is_reported_for_both_servers() {
        for t in ["postgresql", "mysql"] {
            let c = fake_canceller(t).await;
            c.send(7, "SELECT sleep(9)").await;
            let f = failures_of(&c);
            assert_eq!(f.len(), 1, "{t}");
            assert_eq!(f[0].sql.as_deref(), Some("SELECT sleep(9)"));
            assert!(f[0].message.contains("could not be cancelled"));
        }
        // SQLite: no statement, no failure.
        let c = fake_canceller("sqlite").await;
        c.send(7, "x").await;
        assert!(failures_of(&c).is_empty());
    }

    /// The "no usable id" note is said once; later queries add nothing.
    #[tokio::test]
    async fn note_once_speaks_once() {
        let c = fake_canceller("postgresql").await;
        c.note_once("a");
        c.note_once("b");
        let f = failures_of(&c);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].sql, None);
        // after drain it stays silent forever (observation, not a bug claim)
        c.note_once("c");
        assert!(failures_of(&c).is_empty());
    }

    /// The cancelled connection leaves the pool before the cancel is
    /// awaited (a blocked cancel does not hold the pool's only slot), the
    /// pool's size is right afterwards, and the draining count returns to 0.
    #[tokio::test]
    async fn detach_frees_the_pool_slot_while_the_cancel_waits() {
        let (path, url) = temp_db_url("detach");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let c = fake_canceller("postgresql").await;
        // Block the cancel: its pool has one connection, held here.
        let blocker = c.pool.acquire().await.unwrap();
        let draining = Arc::new(AtomicUsize::new(0));
        let conn = pool.acquire().await.unwrap();
        let mut g = ReadOnlyGuard::<sqlx::Sqlite>::new(conn, true, draining.clone());
        g.canceller = Some(c.clone());
        g.session.store(99, Ordering::SeqCst);
        g.running = true;
        g.sql = "SELECT pg_sleep(60)".into();
        drop(g);
        assert_eq!(draining.load(Ordering::SeqCst), 1);
        assert_eq!(pool.size(), 0, "detached: pool size must drop");
        // The only slot is free at once although the cancel has not run.
        let again = tokio::time::timeout(Duration::from_millis(500), pool.acquire())
            .await
            .expect("pool slot must be free while the cancel waits")
            .unwrap();
        assert_eq!(pool.size(), 1);
        drop(again);
        drop(blocker); // let the cancel proceed (it fails on sqlite)
        for _ in 0..500 {
            if draining.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(draining.load(Ordering::SeqCst), 0);
        let f = failures_of(&c);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].sql.as_deref(), Some("SELECT pg_sleep(60)"));
        assert!(pool.size() <= 1);
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    /// With session id 0 (cleared) nothing is sent and nothing
    /// is recorded, and the connection is still closed, not pooled.
    #[tokio::test]
    async fn cleared_session_sends_no_cancel() {
        let (path, url) = temp_db_url("cleared");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let c = fake_canceller("postgresql").await;
        let draining = Arc::new(AtomicUsize::new(0));
        let conn = pool.acquire().await.unwrap();
        let mut g = ReadOnlyGuard::<sqlx::Sqlite>::new(conn, true, draining.clone());
        g.canceller = Some(c.clone());
        g.running = true;
        g.sql = "SELECT 1".into();
        drop(g);
        assert_eq!(draining.load(Ordering::SeqCst), 0);
        assert!(failures_of(&c).is_empty());
        for _ in 0..200 {
            if pool.size() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(pool.size(), 0, "closed, not returned");
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    /// No runtime -> failure recorded with the SQL, connection closed.
    #[test]
    fn no_runtime_records_failure() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (path, url) = temp_db_url("no-runtime");
        let (pool, c) = rt.block_on(async {
            (
                SqlitePoolOptions::new()
                    .max_connections(1)
                    .connect(&url)
                    .await
                    .unwrap(),
                fake_canceller("mysql").await,
            )
        });
        let conn = rt.block_on(pool.acquire()).unwrap();
        let mut g = ReadOnlyGuard::<sqlx::Sqlite>::new(conn, true, Arc::default());
        g.canceller = Some(c.clone());
        g.session.store(5, Ordering::SeqCst);
        g.running = true;
        g.sql = "SELECT 9".into();
        // No Tokio context on this thread. A pooled connection dropped here
        // would panic inside sqlx; the guard must not.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(g)));
        assert!(
            r.is_ok(),
            "the guard panicked when dropped without a runtime"
        );
        assert_eq!(pool.size(), 0, "closed, not returned");
        let f = failures_of(&c);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].sql.as_deref(), Some("SELECT 9"));
        assert!(f[0].message.contains("no runtime"));
        drop(rt);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn a_result_with_rows_is_kept_only_if_the_schema_version_did_not_move() {
        assert!(keep_result(Some(3), 3, true));
        assert!(!keep_result(Some(3), 4, true));
        // Nothing to give away in an empty result; not SQLite: no version.
        assert!(keep_result(Some(3), 4, false));
        assert!(keep_result(None, 4, true));
    }

    #[tokio::test]
    async fn a_schema_change_during_the_query_drops_the_result() {
        let (path, url) = temp_db_url("schema-moved");
        let db = Database::connect(&url).await.unwrap();
        db.execute_query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
            .await
            .unwrap();
        let other = Database::connect(&url).await.unwrap();
        let mut conn = sqlite_pool(&db).acquire().await.unwrap();
        let rows = || Collected {
            columns: vec!["id".into()],
            rows: vec![vec!["1".into()]],
            rows_cut: false,
            bytes_cut: false,
            truncated_cells: 0,
            nulls: vec![vec![false]],
        };
        let before = sqlite_schema_version::<sqlx::Sqlite>(&mut conn)
            .await
            .unwrap();
        // Unchanged: kept.
        let kept = schema_stable::<sqlx::Sqlite>(&mut conn, Some(before), Ok(rows())).await;
        assert!(kept.is_ok());
        // Another connection changes the schema "during the query".
        other
            .execute_query("ALTER TABLE t ADD COLUMN extra TEXT")
            .await
            .unwrap();
        let moved = schema_stable::<sqlx::Sqlite>(&mut conn, Some(before), Ok(rows())).await;
        let e = moved.err().expect("result dropped");
        assert!(matches!(
            e.downcast_ref::<QueryError>(),
            Some(QueryError::SchemaChanged)
        ));
        // An empty result passes whatever happened.
        let empty = Collected {
            rows: vec![],
            nulls: vec![],
            ..rows()
        };
        assert!(
            schema_stable::<sqlx::Sqlite>(&mut conn, Some(before), Ok(empty))
                .await
                .is_ok()
        );
        drop(conn);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_failure_counts_as_a_schema_change_only_if_the_version_moved() {
        assert!(schema_moved(3, Some(4)));
        assert!(!schema_moved(3, Some(3)));
        assert!(!schema_moved(3, None));
    }

    fn changed() -> Result<Collected> {
        Err(QueryError::SchemaChanged.into())
    }

    #[test]
    fn only_a_clean_read_that_met_a_schema_change_is_run_again() {
        assert!(retry_wanted(true, &changed(), true));
        // Never a write, never on a connection that is not clean.
        assert!(!retry_wanted(false, &changed(), true));
        assert!(!retry_wanted(true, &changed(), false));
        // Other errors and results are not run again.
        assert!(!retry_wanted::<u8>(
            true,
            &Err(QueryError::Busy.into()),
            true
        ));
        assert!(!retry_wanted::<u8>(true, &Err(anyhow::anyhow!("x")), true));
    }

    #[test]
    fn only_schema_like_errors_are_remapped_and_only_if_the_version_moved() {
        let shape: anyhow::Error = sqlx::Error::ColumnIndexOutOfBounds { index: 4, len: 4 }.into();
        assert!(looks_like_schema_error(&shape));
        let other: anyhow::Error = sqlx::Error::Protocol("integer overflow".into()).into();
        assert!(!looks_like_schema_error(&other));
        assert!(!looks_like_schema_error(&anyhow::anyhow!("boom")));
        // Moved: reported as a schema change. Not moved: its own error.
        let e = remap_failure(shape, 3, Some(4));
        assert!(matches!(
            e.downcast_ref::<QueryError>(),
            Some(QueryError::SchemaChanged)
        ));
        let e = remap_failure(other, 3, Some(3));
        assert!(e.downcast_ref::<QueryError>().is_none());
        assert!(e.downcast_ref::<sqlx::Error>().is_some());
    }

    #[derive(Debug)]
    struct Stub(&'static str, Option<&'static str>);
    impl std::fmt::Display for Stub {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for Stub {}
    impl sqlx::error::DatabaseError for Stub {
        fn message(&self) -> &str {
            self.0
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            self.1.map(Into::into)
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }
    fn db_err(msg: &'static str, code: Option<&'static str>) -> anyhow::Error {
        sqlx::Error::Database(Box::new(Stub(msg, code))).into()
    }

    #[test]
    fn each_kind_of_schema_error_is_recognised_and_others_are_not() {
        let boxed = || -> Box<dyn std::error::Error + Send + Sync> { "x".into() };
        assert!(looks_like_schema_error(
            &sqlx::Error::Decode(boxed()).into()
        ));
        assert!(looks_like_schema_error(
            &sqlx::Error::ColumnDecode {
                index: "0".into(),
                source: boxed()
            }
            .into()
        ));
        assert!(looks_like_schema_error(
            &sqlx::Error::ColumnNotFound("a".into()).into()
        ));
        assert!(looks_like_schema_error(&db_err("x", Some("17"))));
        assert!(!looks_like_schema_error(&db_err("x", Some("18"))));
        assert!(looks_like_schema_error(&db_err(
            "no such table: u",
            Some("1")
        )));
        assert!(looks_like_schema_error(&db_err(
            "no such column: n",
            Some("1")
        )));
        assert!(!looks_like_schema_error(&db_err(
            "integer overflow",
            Some("1")
        )));
        assert!(!looks_like_schema_error(&db_err("syntax error", None)));
    }

    #[tokio::test]
    async fn real_sqlite_missing_table_and_column_errors_are_recognised() {
        let (path, url) = temp_db_url("noexist");
        let db = Database::connect(&url).await.unwrap();
        db.execute_query("CREATE TABLE t (id INTEGER)")
            .await
            .unwrap();
        let e = db.execute_query("SELECT * FROM nope").await.unwrap_err();
        assert!(looks_like_schema_error(&e), "{e:#}");
        let e = db.execute_query("SELECT zzz FROM t").await.unwrap_err();
        assert!(looks_like_schema_error(&e), "{e:#}");
        let e = db.execute_query("SELEC 1").await.unwrap_err();
        assert!(!looks_like_schema_error(&e), "{e:#}");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sqlite_schema_code_is_a_schema_change_even_if_the_version_did_not_move() {
        for after in [Some(3), None, Some(4)] {
            let e = remap_failure(db_err("database schema has changed", Some("17")), 3, after);
            assert!(matches!(
                e.downcast_ref::<QueryError>(),
                Some(QueryError::SchemaChanged)
            ));
        }
        let e = remap_failure(db_err("integer overflow", Some("1")), 3, Some(3));
        assert!(e.downcast_ref::<QueryError>().is_none());
    }

    #[test]
    fn sqlite_schema_code_from_any_statement_becomes_a_schema_change() {
        let r: Result<()> = Err(db_err("database schema has changed", Some("17")));
        let e = name_schema_code(true, r).unwrap_err();
        assert!(matches!(
            e.downcast_ref::<QueryError>(),
            Some(QueryError::SchemaChanged)
        ));
        let r: Result<()> = Err(db_err("integer overflow", Some("1")));
        assert!(name_schema_code(true, r)
            .unwrap_err()
            .downcast_ref::<QueryError>()
            .is_none());
        assert!(name_schema_code(true, Ok(1)).is_ok());
    }

    fn is_changed<T>(r: &Result<T>) -> bool {
        matches!(
            r.as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<QueryError>()),
            Some(QueryError::SchemaChanged)
        )
    }
    fn raw17() -> Result<u8> {
        Err(db_err("database schema has changed", Some("17")))
    }

    #[test]
    fn run_on_maps_a_raw_code_17_from_the_first_run_and_retries_a_clean_read() {
        // A clean read: mapped, and run again.
        assert!(matches!(
            after_first_run(true, true, (raw17(), true)),
            FirstRun::Again
        ));
        // Setup steps leave the connection unclean: mapped, not retried.
        match after_first_run(true, true, (raw17(), false)) {
            FirstRun::Done((r, clean)) => assert!(is_changed(&r) && !clean),
            FirstRun::Again => panic!("retried an unclean connection"),
        }
        // A write: mapped, never retried.
        match after_first_run(false, true, (raw17(), true)) {
            FirstRun::Done((r, _)) => assert!(is_changed(&r)),
            FirstRun::Again => panic!("retried a write"),
        }
        // Not SQLite: code 17 is not ours to map.
        match after_first_run(true, false, (raw17(), true)) {
            FirstRun::Done((r, _)) => assert!(!is_changed(&r)),
            FirstRun::Again => panic!("retried a non-SQLite error"),
        }
        // Success is left alone.
        assert!(matches!(
            after_first_run(true, true, (Ok(1u8), true)),
            FirstRun::Done((Ok(1), true))
        ));
    }

    #[test]
    fn run_on_maps_a_raw_code_17_from_the_retry_too() {
        let (r, clean) = after_second_run(true, (raw17(), true));
        assert!(is_changed(&r) && clean);
        let (r, _) = after_second_run(true, (Ok(2u8), true));
        assert!(r.is_ok());
    }
}
