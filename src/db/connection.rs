use super::schema::{ColumnInfo, SchemaInfo, TableInfo};
use crate::policy::{check_read_only, DbKind, PolicyError};
use anyhow::Result;
use futures_util::TryStreamExt;
use sqlx::any::{AnyPoolOptions, AnyRow};
use sqlx::pool::PoolConnection;
use sqlx::sqlite::{SqlitePoolOptions, SqliteRow};
use sqlx::{AnyPool, Column, Executor, IntoArguments, Row, SqlitePool, TypeInfo, ValueRef};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

/// Default cap on rows returned by one query.
pub const DEFAULT_MAX_ROWS: usize = 1000;
/// Default time QueryWise waits for one query before it gives up.
pub const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);

/// Errors callers may want to tell apart from a plain database error.
/// They travel inside `anyhow::Error`; use `downcast_ref::<QueryError>()`.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    /// QueryWise stopped waiting. The database may still finish the query.
    #[error(
        "query timed out after {}; the database may still finish it, so a write may still be applied",
        format_timeout(*.after)
    )]
    Timeout { after: Duration },
    /// No connection was free within the pool's acquire timeout.
    #[error("the database is still busy (maybe with an earlier query that timed out); try again in a moment")]
    Busy,
}

impl QueryError {
    pub fn is_timeout(err: &anyhow::Error) -> bool {
        matches!(
            err.downcast_ref::<QueryError>(),
            Some(QueryError::Timeout { .. })
        )
    }
}

/// Sanitizes a SQL identifier to prevent injection attacks.
/// Rejects names containing double quotes, null bytes, or backslashes
/// which could break out of quoted identifier context.
fn sanitize_identifier(name: &str) -> Result<String> {
    if name.is_empty() {
        return Err(anyhow::anyhow!("Empty identifier name"));
    }
    if name.contains('"') || name.contains('\0') || name.contains('\\') {
        return Err(anyhow::anyhow!(
            "Invalid identifier '{}': contains prohibited characters",
            name
        ));
    }
    Ok(format!("\"{}\"", name))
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
}

impl<DB: sqlx::Database> ReadOnlyGuard<DB> {
    fn new(conn: PoolConnection<DB>, close_on_drop: bool) -> Self {
        Self {
            conn: Some(conn),
            armed: true,
            close_on_drop,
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
        if let Some(mut c) = self.conn.take() {
            if self.armed && self.close_on_drop {
                c.close_on_drop();
            }
        }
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
    fn cell_text(&self, i: usize) -> String;
}

impl CellText for AnyRow {
    fn cell_text(&self, i: usize) -> String {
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
    /// Reads the value by its storage class, not by the declared column type,
    /// so a DATE column holding '2026-01-01' shows `2026-01-01` and a BOOLEAN
    /// holding 1 shows `1`.
    fn cell_text(&self, i: usize) -> String {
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
                    .connect(url)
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

        Ok(Self {
            pool,
            db_type,
            read_only: AtomicBool::new(false),
            in_memory,
            max_rows: AtomicUsize::new(DEFAULT_MAX_ROWS),
            timeout_ms: AtomicU64::new(millis_saturating(DEFAULT_STATEMENT_TIMEOUT)),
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

    fn timeout(&self) -> Duration {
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

    /// Every query from the TUI and the `-e` flag goes through here, so the
    /// read-only checks live in this one place.
    pub async fn execute_query(&self, sql: &str) -> Result<QueryResult> {
        let read_only = self.is_read_only();
        if read_only {
            let kind = DbKind::from_db_type(&self.db_type).ok_or(PolicyError::UnknownDatabase)?;
            check_read_only(sql, kind)?;
        }
        self.run(sql, read_only).await
    }

    /// Runs `sql` with only the database-level read-only layer, skipping the
    /// SQL policy. Test-only: compiled for unit tests and behind the `test-db-layer`
    /// cargo feature (off by default), so normal library users cannot reach it.
    #[cfg(any(test, feature = "test-db-layer"))]
    #[doc(hidden)]
    pub async fn execute_read_only_unchecked(&self, sql: &str) -> Result<QueryResult> {
        self.run(sql, true).await
    }

    async fn run(&self, sql: &str, read_only: bool) -> Result<QueryResult> {
        match &self.pool {
            Pool::Any(pool) => self.run_in(pool, sql, read_only).await,
            Pool::Sqlite(pool) => self.run_in(pool, sql, read_only).await,
        }
    }

    async fn run_in<DB>(
        &self,
        pool: &sqlx::Pool<DB>,
        sql: &str,
        read_only: bool,
    ) -> Result<QueryResult>
    where
        DB: sqlx::Database,
        DB::Row: CellText,
        for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
        for<'q> <DB as sqlx::Database>::Arguments<'q>: IntoArguments<'q, DB>,
    {
        let start = std::time::Instant::now();
        let max_rows = self.max_rows.load(Ordering::SeqCst);
        let timeout = self.timeout();
        // Acquire outside the timeout: the pool has its own acquire timeout,
        // and waiting for a busy pool must not be reported as a slow query.
        let conn = pool.acquire().await.map_err(|e| match e {
            sqlx::Error::PoolTimedOut => anyhow::Error::from(QueryError::Busy),
            other => other.into(),
        })?;
        let mut guard = ReadOnlyGuard::new(conn, !self.in_memory);
        // If the timeout fires, the inner future is dropped and the guard
        // stays armed, so the connection is closed instead of pooled.
        let fetched = tokio::time::timeout(
            timeout,
            self.run_on::<DB>(guard.conn(), sql, read_only, max_rows, timeout),
        )
        .await;
        let (rows, truncated) = match fetched {
            Ok((result, clean)) => {
                if clean {
                    guard.disarm();
                }
                // Postgres safe mode also sets `statement_timeout`; if the
                // server stops the query first (SQLSTATE 57014), report it as
                // the same timeout so it is not sent to the AI auto-fix.
                result.map_err(|e| {
                    let server_timeout = e
                        .downcast_ref::<sqlx::Error>()
                        .and_then(|s| s.as_database_error())
                        .and_then(|d| d.code())
                        .is_some_and(|c| c == "57014");
                    if server_timeout {
                        QueryError::Timeout { after: timeout }.into()
                    } else {
                        e
                    }
                })?
            }
            Err(_) => return Err(QueryError::Timeout { after: timeout }.into()),
        };
        let duration = start.elapsed();

        let columns: Vec<String> = if !rows.is_empty() {
            rows[0]
                .columns()
                .iter()
                .map(|c| c.name().to_string())
                .collect()
        } else {
            vec![]
        };

        let data: Vec<Vec<String>> = rows
            .iter()
            .map(|row| (0..columns.len()).map(|i| row.cell_text(i)).collect())
            .collect();

        Ok(QueryResult {
            columns,
            rows: data,
            row_count: rows.len(),
            execution_time_ms: duration.as_millis() as u64,
            truncated,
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
        read_only: bool,
        max_rows: usize,
        timeout: Duration,
    ) -> (Result<(Vec<DB::Row>, bool)>, bool)
    where
        DB: sqlx::Database,
        for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
        for<'q> <DB as sqlx::Database>::Arguments<'q>: IntoArguments<'q, DB>,
    {
        let is_sqlite = self.db_type == "sqlite";
        if is_sqlite {
            // A cancelled safe-mode run on the single in-memory connection can
            // leave the authorizer installed; start every run without it.
            if let Err(e) = set_sqlite_authorizer(&mut *conn, false, is_sqlite).await {
                return (Err(e), false);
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
            let result = collect_capped(sqlx::query::<DB>(sql).fetch(&mut *conn), max_rows).await;
            // Same reasoning as below: a cut-short stream on Postgres/MySQL
            // leaves the rest of the result in flight, so close the connection.
            let clean = is_sqlite || !matches!(result, Ok((_, true)));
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
        // raw_sql sends plain text, not a prepared statement.
        if let Err(e) = sqlx::raw_sql(&begin).execute(&mut *conn).await {
            return (Err(e.into()), false);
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
        let result = collect_capped(sqlx::query::<DB>(sql).fetch(&mut *conn), max_rows).await;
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
        if !is_sqlite && matches!(result, Ok((_, true))) {
            return (result, false);
        }
        let clean = sqlx::raw_sql(end).execute(&mut *conn).await.is_ok();
        (result, clean)
    }

    pub async fn introspect(&self) -> Result<SchemaInfo> {
        let tables = match self.db_type.as_str() {
            "postgresql" => self.introspect_postgres().await?,
            "mysql" => self.introspect_mysql().await?,
            "sqlite" => self.introspect_sqlite().await?,
            _ => vec![],
        };

        Ok(SchemaInfo {
            tables,
            db_type: self.db_type.clone(),
        })
    }

    async fn introspect_postgres(&self) -> Result<Vec<TableInfo>> {
        let Pool::Any(pool) = &self.pool else {
            anyhow::bail!("not a Postgres or MySQL connection");
        };
        let table_rows: Vec<AnyRow> = sqlx::query(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_type = 'BASE TABLE' \
             ORDER BY table_name",
        )
        .fetch_all(pool)
        .await?;

        let mut tables = Vec::new();
        for row in &table_rows {
            let table_name: String = row.try_get("table_name")?;
            let columns = self.get_postgres_columns(&table_name).await?;

            let safe_name = sanitize_identifier(&table_name)?;
            let count_row: AnyRow =
                sqlx::query(&format!("SELECT COUNT(*)::text as cnt FROM {}", safe_name))
                    .fetch_one(pool)
                    .await?;
            let count: String = count_row.try_get("cnt")?;

            tables.push(TableInfo {
                name: table_name,
                columns,
                row_count: count.parse().unwrap_or(0),
            });
        }
        Ok(tables)
    }

    async fn get_postgres_columns(&self, table: &str) -> Result<Vec<ColumnInfo>> {
        let Pool::Any(pool) = &self.pool else {
            anyhow::bail!("not a Postgres or MySQL connection");
        };
        let rows: Vec<AnyRow> = sqlx::query(
            "SELECT c.column_name, c.data_type, c.is_nullable, \
             CASE WHEN pk.column_name IS NOT NULL THEN 'YES' ELSE 'NO' END as is_pk \
             FROM information_schema.columns c \
             LEFT JOIN ( \
               SELECT kcu.column_name FROM information_schema.table_constraints tc \
               JOIN information_schema.key_column_usage kcu \
               ON tc.constraint_name = kcu.constraint_name \
               WHERE tc.constraint_type = 'PRIMARY KEY' AND tc.table_name = $1 \
             ) pk ON c.column_name = pk.column_name \
             WHERE c.table_schema = 'public' AND c.table_name = $1 \
             ORDER BY c.ordinal_position",
        )
        .bind(table)
        .fetch_all(pool)
        .await?;

        Ok(rows
            .iter()
            .map(|r| ColumnInfo {
                name: r.try_get("column_name").unwrap_or_default(),
                data_type: r.try_get("data_type").unwrap_or_default(),
                is_nullable: r.try_get::<String, _>("is_nullable").unwrap_or_default() == "YES",
                is_primary_key: r.try_get::<String, _>("is_pk").unwrap_or_default() == "YES",
            })
            .collect())
    }

    async fn introspect_mysql(&self) -> Result<Vec<TableInfo>> {
        let Pool::Any(pool) = &self.pool else {
            anyhow::bail!("not a Postgres or MySQL connection");
        };
        let table_rows: Vec<AnyRow> = sqlx::query(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = DATABASE() AND table_type = 'BASE TABLE' \
             ORDER BY table_name",
        )
        .fetch_all(pool)
        .await?;

        let mut tables = Vec::new();
        for row in &table_rows {
            let table_name: String = row.try_get("table_name")?;

            let col_rows: Vec<AnyRow> = sqlx::query(
                "SELECT column_name, data_type, is_nullable, column_key \
                 FROM information_schema.columns \
                 WHERE table_schema = DATABASE() AND table_name = ? \
                 ORDER BY ordinal_position",
            )
            .bind(&table_name)
            .fetch_all(pool)
            .await?;

            let columns: Vec<ColumnInfo> = col_rows
                .iter()
                .map(|r| ColumnInfo {
                    name: r.try_get("column_name").unwrap_or_default(),
                    data_type: r.try_get("data_type").unwrap_or_default(),
                    is_nullable: r.try_get::<String, _>("is_nullable").unwrap_or_default() == "YES",
                    is_primary_key: r.try_get::<String, _>("column_key").unwrap_or_default()
                        == "PRI",
                })
                .collect();

            let safe_name = sanitize_identifier(&table_name)?;
            let count_row: AnyRow = sqlx::query(&format!(
                "SELECT CAST(COUNT(*) AS CHAR) as cnt FROM {}",
                safe_name
            ))
            .fetch_one(pool)
            .await?;
            let count: String = count_row.try_get("cnt")?;

            tables.push(TableInfo {
                name: table_name,
                columns,
                row_count: count.parse().unwrap_or(0),
            });
        }
        Ok(tables)
    }

    async fn introspect_sqlite(&self) -> Result<Vec<TableInfo>> {
        let Pool::Sqlite(pool) = &self.pool else {
            anyhow::bail!("not a SQLite connection");
        };
        let table_rows: Vec<SqliteRow> = sqlx::query(
            "SELECT name FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
             ORDER BY name",
        )
        .fetch_all(pool)
        .await?;

        let mut tables = Vec::new();
        for row in &table_rows {
            let table_name: String = row.try_get("name")?;

            let safe_name = sanitize_identifier(&table_name)?;

            let col_rows: Vec<SqliteRow> =
                sqlx::query(&format!("PRAGMA table_info({})", safe_name))
                    .fetch_all(pool)
                    .await?;

            let columns: Vec<ColumnInfo> = col_rows
                .iter()
                .map(|r| ColumnInfo {
                    name: r.try_get("name").unwrap_or_default(),
                    data_type: r.try_get("type").unwrap_or_default(),
                    is_nullable: r.try_get::<i64, _>("notnull").unwrap_or(0) == 0,
                    is_primary_key: r.try_get::<i64, _>("pk").unwrap_or(0) > 0,
                })
                .collect();

            let count_row: SqliteRow =
                sqlx::query(&format!("SELECT COUNT(*) as cnt FROM {}", safe_name))
                    .fetch_one(pool)
                    .await?;
            let count: i64 = count_row.try_get("cnt").unwrap_or(0);

            tables.push(TableInfo {
                name: table_name,
                columns,
                row_count: count,
            });
        }
        Ok(tables)
    }
}

/// Reads rows from `stream` until it ends or one more than `max_rows` has
/// arrived (that extra row only proves there was more). The stream is dropped
/// on return, which releases the connection it borrows.
async fn collect_capped<R, S>(mut stream: S, max_rows: usize) -> Result<(Vec<R>, bool)>
where
    S: futures_util::Stream<Item = Result<R, sqlx::Error>> + Unpin,
{
    let mut rows = Vec::new();
    while let Some(row) = stream.try_next().await? {
        if rows.len() == max_rows {
            return Ok((rows, true));
        }
        rows.push(row);
    }
    Ok((rows, false))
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
}

impl QueryResult {
    /// "12 rows", or "1000 rows (cut at the row limit)" when truncated.
    pub fn rows_label(&self) -> String {
        if self.truncated {
            format!("{} rows (cut at the row limit)", self.row_count)
        } else {
            format!("{} rows", self.row_count)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_identifier_valid() {
        assert_eq!(sanitize_identifier("users").unwrap(), "\"users\"");
        assert_eq!(sanitize_identifier("my_table").unwrap(), "\"my_table\"");
    }

    #[test]
    fn test_sanitize_identifier_rejects_injection() {
        assert!(sanitize_identifier("").is_err());
        assert!(sanitize_identifier("users\"; DROP TABLE").is_err());
        assert!(sanitize_identifier("users\0evil").is_err());
        assert!(sanitize_identifier("users\\evil").is_err());
    }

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
}
