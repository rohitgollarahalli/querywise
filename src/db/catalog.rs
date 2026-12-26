//! Schema reads: which tables and views exist, and what is in them.
//!
//! These are core functions with no UI in them, so the TUI, the `-e` flag and
//! later the MCP tools all read the schema the same way. Every statement runs
//! through [`Database::run_catalog`], the same read-only transaction, statement
//! timeout and row cap as a user query. Table and schema names reach the
//! database only as bound parameters, never as SQL text, so a name containing
//! `"`, `'`, `;` or `--` is just a name. Nothing here counts rows: the row
//! figure is the planner's estimate (`pg_class.reltuples`,
//! `information_schema.tables.table_rows`) or absent.

use super::connection::{Database, QueryError, QueryResult};
use super::schema::{ColumnInfo, SchemaInfo, TableInfo, TableKind, TableSpecial};
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// One table or view in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableEntry {
    /// `None` on SQLite, which has no schemas worth naming.
    pub schema: Option<String>,
    pub name: String,
    pub kind: TableKind,
    /// Planner estimate; `None` if the database has none.
    pub estimated_rows: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct TableList {
    pub tables: Vec<TableEntry>,
    /// True if the row cap cut the list short.
    pub truncated: bool,
}

// Filled in by the read; only tests look at some fields for now.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TableDetail {
    pub schema: Option<String>,
    pub name: String,
    pub columns: Vec<ColumnInfo>,
}

const POSTGRES_LIST: &str = "\
SELECT t.table_schema::text, t.table_name::text, t.table_type::text, \
  CASE WHEN t.table_type = 'BASE TABLE' THEN ( \
    SELECT c.reltuples::bigint::text FROM pg_catalog.pg_class c \
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
    WHERE n.nspname = t.table_schema::text AND c.relname = t.table_name::text) END \
FROM information_schema.tables t \
WHERE t.table_schema::text = ANY (current_schemas(false)::text[]) \
  AND t.table_type IN ('BASE TABLE', 'VIEW') \
ORDER BY array_position(current_schemas(false)::text[], t.table_schema::text), \
  t.table_name::text";

const MYSQL_LIST: &str = "\
SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(table_type AS CHAR), \
  CAST(table_rows AS CHAR) \
FROM information_schema.tables \
WHERE table_schema = DATABASE() AND table_type IN ('BASE TABLE', 'VIEW') \
ORDER BY table_name";

const SQLITE_LIST: &str = "\
SELECT name, type FROM sqlite_master \
WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
ORDER BY name";

/// Lists tables and views. Postgres: those in the current `search_path`, so a
/// bare name from the list works in a query. MySQL: the connected database.
pub async fn list_tables(db: &Database) -> Result<TableList> {
    let (sql, kind) = match db.db_type.as_str() {
        "postgresql" => (POSTGRES_LIST, Kind::Postgres),
        "mysql" => (MYSQL_LIST, Kind::Mysql),
        "sqlite" => (SQLITE_LIST, Kind::Sqlite),
        _ => {
            return Ok(TableList {
                tables: vec![],
                truncated: false,
            })
        }
    };
    let QueryResult {
        rows, truncated, ..
    } = db.run_catalog(sql, &[]).await?;
    let tables = rows
        .into_iter()
        .map(|r| match kind {
            Kind::Sqlite => TableEntry {
                schema: None,
                name: r[0].clone(),
                kind: table_kind(&r[1]),
                estimated_rows: None,
            },
            _ => TableEntry {
                schema: Some(r[0].clone()),
                name: r[1].clone(),
                kind: table_kind(&r[2]),
                estimated_rows: estimate(&r[3]),
            },
        })
        .collect();
    Ok(TableList { tables, truncated })
}

/// Columns by (schema, table); SQLite has no schema, so `""`.
type ColumnMap = HashMap<(String, String), Vec<ColumnInfo>>;

type Key = (String, String);

/// What the one-statement column read gave.
#[derive(Debug, Default)]
struct Columns {
    map: ColumnMap,
    /// The statement failed outright.
    failed: bool,
    /// The row cap cut the read short.
    cut: bool,
    /// The table whose rows were last when the read was cut; it may be missing
    /// some of its columns.
    partial: Option<Key>,
    /// The first error message, if the statement failed.
    error: Option<String>,
}

impl Columns {
    fn complete(&self) -> bool {
        !self.failed && !self.cut
    }
}

/// Per-table fallback reads: the columns, or the error text.
type Fallback = HashMap<Key, std::result::Result<Vec<ColumnInfo>, String>>;

/// Most per-table fallback reads in one schema load.
const FALLBACK_MAX_READS: usize = 200;
/// Consecutive timeouts or connection errors after which the fallback stops.
const FALLBACK_ABORT_AFTER: usize = 3;

/// Bounds on the per-table fallback reads.
#[derive(Debug, Clone, Copy)]
struct FallbackLimits {
    max_reads: usize,
    /// Time for all the fallback reads together.
    deadline: Duration,
    abort_after: usize,
}

impl FallbackLimits {
    /// The caps for `db`: twice its statement timeout in all.
    fn for_db(db: &Database) -> Self {
        Self {
            max_reads: FALLBACK_MAX_READS,
            deadline: db.timeout().saturating_mul(2),
            abort_after: FALLBACK_ABORT_AFTER,
        }
    }
}

/// True for errors that say the database is not answering (a timeout, no free
/// connection, a broken connection), not that one table is bad.
fn is_stuck(err: &anyhow::Error) -> bool {
    if let Some(q) = err.downcast_ref::<QueryError>() {
        // A server that stops reads by itself (a time limit, a kill) will
        // stop the next one too: counted like a timeout.
        return matches!(
            q,
            QueryError::Timeout { .. } | QueryError::Busy | QueryError::ServerStopped(_)
        );
    }
    matches!(
        err.downcast_ref::<sqlx::Error>(),
        Some(
            sqlx::Error::Io(_)
                | sqlx::Error::Tls(_)
                | sqlx::Error::PoolTimedOut
                | sqlx::Error::PoolClosed
                | sqlx::Error::WorkerCrashed
        )
    )
}

/// Reads `keys` one by one with `read`, within `lim`. Returns the reads done
/// and, if it stopped before the end, why. Tables not read are left out of
/// the result.
async fn read_fallback<F, Fut>(
    keys: Vec<Key>,
    lim: FallbackLimits,
    mut read: F,
) -> (Fallback, Option<String>)
where
    F: FnMut(Key) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<ColumnInfo>>>,
{
    let mut out = Fallback::new();
    let total = keys.len();
    let start = Instant::now();
    let mut stuck = 0;
    let mut stop = None;
    for key in keys {
        if out.len() >= lim.max_reads {
            stop = Some(format!(
                "only the first {} tables were read one by one",
                lim.max_reads
            ));
            break;
        }
        let Some(left) = lim.deadline.checked_sub(start.elapsed()) else {
            stop = Some("reading the tables one by one took too long".to_string());
            break;
        };
        let r = match tokio::time::timeout(left, read(key.clone())).await {
            Ok(r) => r,
            Err(_) => {
                stop = Some("reading the tables one by one took too long".to_string());
                break;
            }
        };
        let r = match r {
            Ok(cols) => {
                stuck = 0;
                Ok(cols)
            }
            Err(e) => {
                if is_stuck(&e) {
                    stuck += 1;
                } else {
                    stuck = 0;
                }
                let msg = format!("{e:#}");
                if stuck >= lim.abort_after {
                    out.insert(key, Err(msg));
                    stop = Some(format!(
                        "stopped after {} timeouts or connection errors in a row",
                        lim.abort_after
                    ));
                    break;
                }
                Err(msg)
            }
        };
        out.insert(key, r);
    }
    debug_assert!(out.len() <= total);
    (out, stop)
}

/// Reads the schema: the table list, then every column in one more read (the
/// fast path). If that read fails or is cut short, the tables left without
/// (all) their columns are read one by one, within [`FallbackLimits`]. Tables
/// the fallback did not reach are kept with no columns and counted.
pub async fn load_schema(db: &Database) -> Result<SchemaInfo> {
    load_schema_with(db, FallbackLimits::for_db(db)).await
}

async fn load_schema_with(db: &Database, lim: FallbackLimits) -> Result<SchemaInfo> {
    let list = list_tables(db).await?;
    let cols = all_columns(db).await;
    let keys = needing_fallback(&list, &cols);
    let (fallback, stop) = read_fallback(keys, lim, |(schema, name)| async move {
        let schema_arg = (!schema.is_empty()).then_some(schema.as_str());
        describe_table(db, schema_arg, &name)
            .await
            .map(|d| d.columns)
    })
    .await;
    let mut info = assemble(db.db_type.clone(), list, cols, fallback);
    if db.db_type == "sqlite" {
        mark_sqlite_special(db, &mut info).await;
    }
    if let Some(why) = stop {
        // The stop reason is the more useful line than the first read error.
        info.first_error = Some(format!("columns are incomplete: {why}"));
    }
    Ok(info)
}

/// SQLite virtual tables with their definition.
const SQLITE_VIRTUAL: &str = "\
SELECT name, sql FROM sqlite_master \
WHERE type = 'table' AND sql LIKE 'CREATE VIRTUAL TABLE%'";

/// What SQLite itself calls a virtual or shadow table (3.37 and later).
const SQLITE_TABLE_LIST: &str = "\
SELECT name, type FROM pragma_table_list \
WHERE schema = 'main' AND type IN ('virtual', 'shadow')";

/// Marks SQLite's virtual tables and the tables they keep their data in.
///
/// A virtual table's rows have more than one name: an FTS table with
/// `content=` reads another table, and FTS and rtree tables store their rows
/// in ordinary tables called `<name>_content`, `<name>_data`, `<name>_rowid`
/// and so on. Masking has to know, or a masked column is readable in clear
/// under the other name. A table whose name starts with a virtual table's
/// name and `_` is taken for its shadow table; that also catches a user
/// table named that way, which then is only masked more than needed.
///
/// A read that fails marks nothing from that read; the two reads overlap, so
/// either one finds the virtual tables.
async fn mark_sqlite_special(db: &Database, info: &mut SchemaInfo) {
    let mut virtuals: Vec<(String, Option<String>)> = Vec::new();
    let mut shadows: Vec<String> = Vec::new();
    if let Ok(r) = db.run_catalog(SQLITE_VIRTUAL, &[]).await {
        for row in r.rows {
            virtuals.push((row[0].clone(), Some(row[1].clone())));
        }
    }
    if let Ok(r) = db.run_catalog(SQLITE_TABLE_LIST, &[]).await {
        for row in r.rows {
            match row[1].as_str() {
                "virtual" => {
                    if !virtuals
                        .iter()
                        .any(|(n, _)| n.eq_ignore_ascii_case(&row[0]))
                    {
                        virtuals.push((row[0].clone(), None));
                    }
                }
                _ => shadows.push(row[0].clone()),
            }
        }
    }
    for t in &mut info.tables {
        if let Some((_, sql)) = virtuals
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(&t.name))
        {
            t.special = TableSpecial::Virtual { sql: sql.clone() };
            continue;
        }
        // The longest virtual table name this one continues with `_`.
        let lower = t.name.to_ascii_lowercase();
        let owner = virtuals
            .iter()
            .map(|(n, _)| n)
            .filter(|n| {
                let p = format!("{}_", n.to_ascii_lowercase());
                lower.starts_with(&p)
            })
            .max_by_key(|n| n.len());
        if let Some(owner) = owner {
            t.special = TableSpecial::Shadow {
                owner: Some(owner.clone()),
            };
        } else if shadows.iter().any(|n| n.eq_ignore_ascii_case(&t.name)) {
            t.special = TableSpecial::Shadow { owner: None };
        }
    }
}

/// Tables that need a read of their own: those with no columns (or, at a cut,
/// possibly only some) after an incomplete bulk read.
fn needing_fallback(list: &TableList, cols: &Columns) -> Vec<Key> {
    if cols.complete() {
        return vec![];
    }
    list.tables
        .iter()
        .map(|e| (e.schema.clone().unwrap_or_default(), e.name.clone()))
        .filter(|k| !cols.map.contains_key(k) || cols.partial.as_ref() == Some(k))
        .collect()
}

async fn all_columns(db: &Database) -> Columns {
    let sql = match db.db_type.as_str() {
        "postgresql" => POSTGRES_ALL_COLUMNS,
        "mysql" => MYSQL_ALL_COLUMNS,
        "sqlite" => SQLITE_ALL_COLUMNS,
        _ => return Columns::default(),
    };
    let sqlite = db.db_type == "sqlite";
    let res = match if db.db_type == "mysql" {
        run_mysql_columns(db, sql, MYSQL_ALL_COLUMNS_OLD, &[]).await
    } else {
        db.run_catalog(sql, &[]).await
    } {
        Ok(r) => r,
        Err(e) => {
            return Columns {
                failed: true,
                error: Some(format!("{e:#}")),
                ..Columns::default()
            }
        }
    };
    let mut out = Columns {
        cut: res.truncated || res.bytes_truncated,
        ..Columns::default()
    };
    for r in &res.rows {
        let (key, col) = if sqlite {
            (
                (String::new(), r[0].clone()),
                ColumnInfo {
                    name: r[1].clone(),
                    data_type: r[2].clone(),
                    is_nullable: r[3] == "0",
                    is_primary_key: r[4].parse::<i64>().unwrap_or(0) > 0,
                    masked: false,
                    generated: matches!(r[5].as_str(), "2" | "3"),
                    hidden: r[5] == "1",
                },
            )
        } else {
            (
                (r[0].clone(), r[1].clone()),
                ColumnInfo {
                    name: r[2].clone(),
                    data_type: r[3].clone(),
                    is_nullable: r[4] == "YES",
                    is_primary_key: r[5] == "YES",
                    masked: false,
                    generated: r[6] == "YES",
                    // MySQL: an INVISIBLE column, which `*` leaves out.
                    hidden: r.get(7).is_some_and(|h| h == "YES"),
                },
            )
        };
        if out.cut {
            out.partial = Some(key.clone());
        }
        out.map.entry(key).or_default().push(col);
    }
    out
}

/// Joins the table list, the bulk columns and the per-table fallback reads.
///
/// - A table with a fallback read uses it; if that read failed the table is
///   skipped and counted in `warnings`.
/// - On a complete bulk read a listed table with no columns is kept as it is
///   (no warning).
/// - A table that got only some of its columns (last at a cut) is kept and
///   counted.
/// - A table that needed a fallback read but did not get one (the fallback
///   stopped early) is kept with no columns and counted.
fn assemble(db_type: String, list: TableList, cols: Columns, mut fallback: Fallback) -> SchemaInfo {
    let complete = cols.complete();
    let mut first_error = cols.error.clone();
    let mut map = cols.map;
    let mut warnings = 0;
    let truncated = list.truncated;
    let mut tables = Vec::with_capacity(list.tables.len());
    for entry in list.tables {
        let key = (entry.schema.clone().unwrap_or_default(), entry.name.clone());
        let columns = if let Some(r) = fallback.remove(&key) {
            match r {
                Ok(c) => c,
                Err(e) => {
                    warnings += 1;
                    first_error.get_or_insert(e);
                    continue;
                }
            }
        } else {
            match map.remove(&key) {
                Some(c) => {
                    if cols.partial.as_ref() == Some(&key) {
                        warnings += 1;
                    }
                    c
                }
                None if complete => vec![],
                // Needed a fallback read and did not get one.
                None => {
                    warnings += 1;
                    vec![]
                }
            }
        };
        tables.push(TableInfo {
            name: entry.name,
            schema: entry.schema,
            kind: entry.kind,
            columns,
            row_count: entry.estimated_rows,
            special: TableSpecial::None,
        });
    }
    SchemaInfo {
        tables,
        db_type,
        truncated,
        warnings,
        first_error,
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Postgres,
    Mysql,
    Sqlite,
}

fn table_kind(s: &str) -> TableKind {
    if s.eq_ignore_ascii_case("view") {
        TableKind::View
    } else {
        TableKind::Table
    }
}

/// A planner estimate as text; `NULL`, unparsable and negative (Postgres uses
/// -1 for "never analyzed") all mean "no estimate".
fn estimate(s: &str) -> Option<i64> {
    s.parse::<i64>().ok().filter(|n| *n >= 0)
}

const POSTGRES_RESOLVE: &str = "\
SELECT table_schema::text FROM information_schema.tables \
WHERE table_name::text = $1 AND table_type IN ('BASE TABLE', 'VIEW') \
  AND table_schema::text = ANY (current_schemas(false)::text[]) \
ORDER BY array_position(current_schemas(false)::text[], table_schema::text) LIMIT 1";

const POSTGRES_EXISTS: &str = "\
SELECT 1 FROM information_schema.tables \
WHERE table_schema::text = $1 AND table_name::text = $2 \
  AND table_type IN ('BASE TABLE', 'VIEW')";

const POSTGRES_COLUMNS: &str = "\
SELECT c.column_name::text, c.data_type::text, c.is_nullable::text, \
  CASE WHEN pk.c IS NULL THEN 'NO' ELSE 'YES' END, \
  CASE WHEN c.is_generated::text = 'ALWAYS' THEN 'YES' ELSE 'NO' END \
FROM information_schema.columns c \
LEFT JOIN (SELECT DISTINCT kcu.table_schema AS s, kcu.table_name AS t, kcu.column_name AS c \
  FROM information_schema.table_constraints tc \
  JOIN information_schema.key_column_usage kcu \
    ON kcu.constraint_name = tc.constraint_name \
   AND kcu.constraint_schema = tc.constraint_schema \
   AND kcu.table_schema = tc.table_schema \
   AND kcu.table_name = tc.table_name \
  WHERE tc.constraint_type = 'PRIMARY KEY' \
    AND tc.table_schema::text = $1 AND tc.table_name::text = $2) pk \
  ON pk.s = c.table_schema AND pk.t = c.table_name AND pk.c = c.column_name \
WHERE c.table_schema::text = $1 AND c.table_name::text = $2 \
ORDER BY c.ordinal_position";

/// Every column of every listed table in one read. Row layout:
/// schema, table, column, type, nullable (YES/NO), primary key (YES/NO),
/// generated (YES/NO).
///
/// The masking analysis takes a table to have exactly the columns listed
/// here, so nothing a query can name may be left out. `information_schema.
/// columns` lists generated columns on both servers and MySQL's INVISIBLE
/// columns; PostgreSQL's system columns (`ctid`, `xmin`, ...) are not listed
/// and hold no user data.
const POSTGRES_ALL_COLUMNS: &str = "\
SELECT c.table_schema::text, c.table_name::text, c.column_name::text, c.data_type::text, \
  c.is_nullable::text, CASE WHEN pk.c IS NULL THEN 'NO' ELSE 'YES' END, \
  CASE WHEN c.is_generated::text = 'ALWAYS' THEN 'YES' ELSE 'NO' END \
FROM information_schema.columns c \
LEFT JOIN (SELECT DISTINCT kcu.table_schema AS s, kcu.table_name AS t, kcu.column_name AS c \
  FROM information_schema.table_constraints tc \
  JOIN information_schema.key_column_usage kcu \
    ON kcu.constraint_name = tc.constraint_name \
   AND kcu.constraint_schema = tc.constraint_schema \
   AND kcu.table_schema = tc.table_schema \
   AND kcu.table_name = tc.table_name \
  WHERE tc.constraint_type = 'PRIMARY KEY' \
    AND tc.table_schema::text = ANY (current_schemas(false)::text[])) pk \
  ON pk.s = c.table_schema AND pk.t = c.table_name AND pk.c = c.column_name \
JOIN information_schema.tables t \
  ON t.table_schema = c.table_schema AND t.table_name = c.table_name \
WHERE c.table_schema::text = ANY (current_schemas(false)::text[]) \
  AND t.table_type IN ('BASE TABLE', 'VIEW') \
ORDER BY array_position(current_schemas(false)::text[], c.table_schema::text), \
  c.table_name::text, c.ordinal_position";

const MYSQL_ALL_COLUMNS: &str = "\
SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(column_name AS CHAR), \
  CAST(data_type AS CHAR), CAST(is_nullable AS CHAR), \
  CASE WHEN column_key = 'PRI' THEN 'YES' ELSE 'NO' END, \
  CASE WHEN COALESCE(generation_expression, '') = '' THEN 'NO' ELSE 'YES' END, \
  CASE WHEN extra LIKE '%INVISIBLE%' THEN 'YES' ELSE 'NO' END \
FROM information_schema.columns \
WHERE table_schema = DATABASE() \
ORDER BY table_name, ordinal_position";

/// The same read for servers whose `information_schema.columns` has no
/// `generation_expression` (MySQL 5.6, MariaDB before 10.2). Generated
/// columns are read from `extra` instead, and anything that might be one
/// counts as one: `generated` only labels the column in the schema text.
const MYSQL_ALL_COLUMNS_OLD: &str = "\
SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(column_name AS CHAR), \
  CAST(data_type AS CHAR), CAST(is_nullable AS CHAR), \
  CASE WHEN column_key = 'PRI' THEN 'YES' ELSE 'NO' END, \
  CASE WHEN extra LIKE '%GENERATED%' OR extra LIKE '%VIRTUAL%' \
    OR extra LIKE '%PERSISTENT%' THEN 'YES' ELSE 'NO' END, \
  CASE WHEN extra LIKE '%INVISIBLE%' THEN 'YES' ELSE 'NO' END \
FROM information_schema.columns \
WHERE table_schema = DATABASE() \
ORDER BY table_name, ordinal_position";

/// SQLite: table-valued `pragma_table_xinfo` joined to the table list, so one
/// statement (and one snapshot) covers every table. Layout: table, column,
/// type, notnull, pk position, hidden.
///
/// `table_xinfo`, not `table_info`: the latter leaves out generated columns
/// (`hidden` 2 virtual, 3 stored) and the hidden columns of virtual tables
/// (1), all of which a query can name.
const SQLITE_ALL_COLUMNS: &str = "\
SELECT m.name, p.name, p.type, p.\"notnull\", p.pk, p.hidden \
FROM sqlite_master m, pragma_table_xinfo(m.name) p \
WHERE m.type IN ('table', 'view') AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
ORDER BY m.name, p.cid";

const MYSQL_EXISTS: &str = "\
SELECT 1 FROM information_schema.tables \
WHERE table_schema = ? AND table_name = ? \
  AND table_type IN ('BASE TABLE', 'VIEW')";

const MYSQL_COLUMNS: &str = "\
SELECT CAST(column_name AS CHAR), CAST(data_type AS CHAR), CAST(is_nullable AS CHAR), \
  CAST(column_key AS CHAR), \
  CASE WHEN COALESCE(generation_expression, '') = '' THEN 'NO' ELSE 'YES' END, \
  CASE WHEN extra LIKE '%INVISIBLE%' THEN 'YES' ELSE 'NO' END \
FROM information_schema.columns \
WHERE table_schema = ? AND table_name = ? \
ORDER BY ordinal_position";

/// See `MYSQL_ALL_COLUMNS_OLD`.
const MYSQL_COLUMNS_OLD: &str = "\
SELECT CAST(column_name AS CHAR), CAST(data_type AS CHAR), CAST(is_nullable AS CHAR), \
  CAST(column_key AS CHAR), \
  CASE WHEN extra LIKE '%GENERATED%' OR extra LIKE '%VIRTUAL%' \
    OR extra LIKE '%PERSISTENT%' THEN 'YES' ELSE 'NO' END, \
  CASE WHEN extra LIKE '%INVISIBLE%' THEN 'YES' ELSE 'NO' END \
FROM information_schema.columns \
WHERE table_schema = ? AND table_name = ? \
ORDER BY ordinal_position";

/// True for the error a server without `generation_expression` gives
/// (MySQL 1054, "Unknown column 'generation_expression' in 'field list'").
fn lacks_generation_expression(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("generation_expression") && (e.contains("unknown column") || e.contains("1054"))
}

/// Runs a MySQL column read, and the older form of it if the server does not
/// have `generation_expression`.
async fn run_mysql_columns(
    db: &Database,
    sql: &str,
    old: &str,
    binds: &[String],
) -> Result<QueryResult> {
    match db.run_catalog(sql, binds).await {
        Err(e) if lacks_generation_expression(&format!("{e:#}")) => {
            db.run_catalog(old, binds).await
        }
        other => other,
    }
}

const SQLITE_EXISTS: &str = "\
SELECT 1 FROM sqlite_master WHERE type IN ('table', 'view') AND name = ?1 COLLATE NOCASE";

const SQLITE_COLUMNS: &str = "\
SELECT name, type, \"notnull\", pk, hidden FROM pragma_table_xinfo(?1) ORDER BY cid";

/// Describes one table or view. `schema` of `None` means the current one
/// (Postgres: the first schema on the `search_path` that has the table;
/// MySQL: the connected database). An unknown table is an error and its name
/// never becomes SQL text.
pub async fn describe_table(
    db: &Database,
    schema: Option<&str>,
    table: &str,
) -> Result<TableDetail> {
    let no_such = || match schema {
        Some(s) => anyhow!("no such table: {s}.{table}"),
        None => anyhow!("no such table: {table}"),
    };
    let s = |v: &str| v.to_string();
    match db.db_type.as_str() {
        "postgresql" => {
            let schema = match schema {
                Some(s) => s.to_string(),
                None => {
                    let r = db.run_catalog(POSTGRES_RESOLVE, &[s(table)]).await?;
                    r.rows.first().ok_or_else(no_such)?[0].clone()
                }
            };
            let binds = [schema.clone(), s(table)];
            if db
                .run_catalog(POSTGRES_EXISTS, &binds)
                .await?
                .rows
                .is_empty()
            {
                return Err(no_such());
            }
            let cols = db.run_catalog(POSTGRES_COLUMNS, &binds).await?;
            Ok(detail(Some(schema), table, cols, |r| r[3] == "YES"))
        }
        "mysql" => {
            // An absent schema is the connected database.
            let schema = match schema {
                Some(s) => s.to_string(),
                None => db.run_catalog("SELECT DATABASE()", &[]).await?.rows[0][0].clone(),
            };
            let binds = [schema.clone(), s(table)];
            if db.run_catalog(MYSQL_EXISTS, &binds).await?.rows.is_empty() {
                return Err(no_such());
            }
            let cols = run_mysql_columns(db, MYSQL_COLUMNS, MYSQL_COLUMNS_OLD, &binds).await?;
            Ok(detail(Some(schema), table, cols, |r| r[3] == "PRI"))
        }
        "sqlite" => {
            if schema.is_some_and(|s| !s.eq_ignore_ascii_case("main")) {
                return Err(no_such());
            }
            let binds = [s(table)];
            if db.run_catalog(SQLITE_EXISTS, &binds).await?.rows.is_empty() {
                return Err(no_such());
            }
            let cols = db.run_catalog(SQLITE_COLUMNS, &binds).await?;
            let columns = cols
                .rows
                .iter()
                .map(|r| ColumnInfo {
                    name: r[0].clone(),
                    data_type: r[1].clone(),
                    is_nullable: r[2] == "0",
                    is_primary_key: r[3].parse::<i64>().unwrap_or(0) > 0,
                    masked: false,
                    generated: matches!(r[4].as_str(), "2" | "3"),
                    hidden: r[4] == "1",
                })
                .collect();
            Ok(TableDetail {
                schema: None,
                name: s(table),
                columns,
            })
        }
        _ => Err(no_such()),
    }
}

fn detail(
    schema: Option<String>,
    table: &str,
    cols: QueryResult,
    is_pk: impl Fn(&[String]) -> bool,
) -> TableDetail {
    let columns = cols
        .rows
        .iter()
        .map(|r| ColumnInfo {
            name: r[0].clone(),
            data_type: r[1].clone(),
            is_nullable: r[2] == "YES",
            is_primary_key: is_pk(r),
            masked: false,
            generated: r[4] == "YES",
            hidden: r.get(5).is_some_and(|h| h == "YES"),
        })
        .collect();
    TableDetail {
        schema,
        name: table.to_string(),
        columns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::QueryError;
    use std::time::Duration;

    const SLOW: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 50000000) SELECT count(*) FROM c";

    async fn mem() -> Database {
        Database::connect("sqlite::memory:").await.unwrap()
    }

    #[tokio::test]
    async fn schema_reads_respect_the_timeout() {
        // A file database: a timed-out run closes its connection. (The single
        // in-memory connection cannot be closed and may still be busy.)
        let path =
            std::env::temp_dir().join(format!("querywise-catalog-{}.db", std::process::id()));
        let db = Database::connect(&format!("sqlite:{}?mode=rwc", path.display()))
            .await
            .unwrap();
        db.set_limits(1000, Duration::from_millis(50));
        let err = db.run_catalog(SLOW, &[]).await.unwrap_err();
        assert!(QueryError::is_timeout(&err), "{err:#}");
        // The database is still usable afterwards.
        db.set_limits(1000, Duration::from_secs(30));
        assert!(list_tables(&db).await.is_ok());
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn schema_reads_are_read_only_even_with_safe_mode_off() {
        let db = mem().await;
        db.set_read_only(false);
        assert!(db
            .run_catalog("CREATE TABLE sneaky (id INTEGER)", &[])
            .await
            .is_err());
        assert!(list_tables(&db).await.unwrap().tables.is_empty());
    }

    #[tokio::test]
    async fn hostile_table_names_are_data_not_sql() {
        let db = mem().await;
        db.execute_query("CREATE TABLE keep (id INTEGER PRIMARY KEY)")
            .await
            .unwrap();
        let names = [
            "we\"ird",
            "it's",
            "semi;colon",
            "dash--dash",
            "x'; DROP TABLE keep; --",
        ];
        for n in names {
            let q = n.replace('"', "\"\"");
            db.execute_query(&format!("CREATE TABLE \"{q}\" (a INTEGER, b TEXT)"))
                .await
                .unwrap();
        }
        let list = list_tables(&db).await.unwrap();
        for n in names {
            assert!(list.tables.iter().any(|t| t.name == n), "{n} not listed");
            let d = describe_table(&db, None, n).await.unwrap();
            assert_eq!(d.name, n);
            assert_eq!(d.columns.len(), 2, "{n}");
        }
        // A name that is not a table never reaches SQL as text.
        let err = describe_table(&db, None, "keep'; DROP TABLE keep; --")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no such table"), "{err}");
        assert!(db.introspect().await.unwrap().tables.len() == names.len() + 1);
        assert_eq!(
            db.execute_query("SELECT count(*) FROM keep")
                .await
                .unwrap()
                .rows[0][0],
            "0"
        );
    }

    #[tokio::test]
    async fn views_and_composite_primary_keys_are_listed() {
        let db = mem().await;
        for sql in [
            "CREATE TABLE line (order_id INTEGER, n INTEGER, note TEXT NOT NULL, PRIMARY KEY (order_id, n))",
            "CREATE VIEW notes AS SELECT note FROM line",
        ] {
            db.execute_query(sql).await.unwrap();
        }
        let list = list_tables(&db).await.unwrap();
        let kinds: Vec<_> = list
            .tables
            .iter()
            .map(|t| (t.name.as_str(), t.kind))
            .collect();
        assert_eq!(
            kinds,
            [("line", TableKind::Table), ("notes", TableKind::View)]
        );
        let d = describe_table(&db, None, "line").await.unwrap();
        let pk: Vec<_> = d
            .columns
            .iter()
            .filter(|c| c.is_primary_key)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(pk, ["order_id", "n"]);
        assert!(!d.columns[2].is_nullable);
        let v = describe_table(&db, None, "notes").await.unwrap();
        assert_eq!(v.columns[0].name, "note");
    }

    #[test]
    fn old_mysql_servers_fall_back_without_generation_expression() {
        assert!(lacks_generation_expression(
            "error returned from database: 1054 (42S22): Unknown column 'generation_expression' in 'field list'"
        ));
        assert!(!lacks_generation_expression("Access denied for user"));
        assert!(!lacks_generation_expression(
            "Unknown column 'x' in 'field list'"
        ));
        for sql in [MYSQL_ALL_COLUMNS_OLD, MYSQL_COLUMNS_OLD] {
            assert!(!sql.contains("generation_expression"), "{sql}");
        }
        // Same number of columns as the current queries, so the readers work.
        let n = |s: &str| {
            s.split("FROM").next().unwrap().matches("CAST(").count()
                + s.split("FROM").next().unwrap().matches("CASE").count()
        };
        assert_eq!(n(MYSQL_ALL_COLUMNS), n(MYSQL_ALL_COLUMNS_OLD));
        assert_eq!(n(MYSQL_COLUMNS), n(MYSQL_COLUMNS_OLD));
    }

    #[tokio::test]
    async fn no_count_star_is_issued() {
        // Every catalog statement is a constant in this module; none counts
        // rows, and none is built from a name.
        for sql in [
            POSTGRES_LIST,
            MYSQL_LIST,
            SQLITE_LIST,
            POSTGRES_RESOLVE,
            POSTGRES_EXISTS,
            POSTGRES_COLUMNS,
            POSTGRES_ALL_COLUMNS,
            MYSQL_ALL_COLUMNS,
            SQLITE_ALL_COLUMNS,
            MYSQL_EXISTS,
            MYSQL_COLUMNS,
            MYSQL_ALL_COLUMNS_OLD,
            MYSQL_COLUMNS_OLD,
            SQLITE_EXISTS,
            SQLITE_COLUMNS,
        ] {
            assert!(!sql.to_lowercase().contains("count("), "{sql}");
        }
        // A big table is not read to list it: a CHECK-free table whose rows
        // would take long to count still lists with no estimate.
        let db = mem().await;
        db.execute_query("CREATE TABLE big (id INTEGER PRIMARY KEY)")
            .await
            .unwrap();
        db.execute_query(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 200000) \
             INSERT INTO big SELECT x FROM c",
        )
        .await
        .unwrap();
        let schema = db.introspect().await.unwrap();
        assert_eq!(schema.tables[0].row_count, None);
    }

    fn entry(schema: Option<&str>, name: &str) -> TableEntry {
        TableEntry {
            schema: schema.map(Into::into),
            name: name.into(),
            kind: TableKind::Table,
            estimated_rows: None,
        }
    }

    fn col(name: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: "int".into(),
            is_nullable: true,
            is_primary_key: false,
            masked: false,
            generated: false,
            hidden: false,
        }
    }

    fn list(entries: Vec<TableEntry>) -> TableList {
        TableList {
            tables: entries,
            truncated: false,
        }
    }

    fn complete(m: ColumnMap) -> Columns {
        Columns {
            map: m,
            ..Columns::default()
        }
    }

    fn cut(m: ColumnMap, partial: Option<(&str, &str)>) -> Columns {
        Columns {
            map: m,
            cut: true,
            partial: partial.map(|(s, n)| (s.to_string(), n.to_string())),
            ..Columns::default()
        }
    }

    fn key(s: &str, n: &str) -> Key {
        (s.to_string(), n.to_string())
    }

    #[test]
    fn listed_table_without_columns_on_a_complete_read_is_kept_quietly() {
        let mut m = ColumnMap::new();
        m.insert(key("public", "kept"), vec![col("id")]);
        let s = assemble(
            "postgresql".into(),
            list(vec![
                entry(Some("public"), "kept"),
                entry(Some("public"), "empty"),
            ]),
            complete(m),
            Fallback::new(),
        );
        assert_eq!(s.tables.len(), 2);
        assert!(s.tables[1].columns.is_empty());
        assert_eq!(s.warnings, 0);
        assert!(!s.truncated);
        assert_eq!(s.notice(), None);
    }

    #[test]
    fn failed_bulk_read_uses_per_table_reads_and_skips_failures() {
        let mut fb = Fallback::new();
        fb.insert(key("public", "a"), Ok(vec![col("id")]));
        fb.insert(key("public", "b"), Err("no such table: public.b".into()));
        let cols = Columns {
            failed: true,
            error: Some("boom".into()),
            ..Columns::default()
        };
        let l = list(vec![entry(Some("public"), "a"), entry(Some("public"), "b")]);
        assert_eq!(needing_fallback(&l, &cols).len(), 2);
        let s = assemble("postgresql".into(), l, cols, fb);
        assert_eq!(s.tables.len(), 1);
        assert_eq!(s.tables[0].columns.len(), 1);
        assert_eq!(s.warnings, 1);
        assert!(!s.truncated);
        assert_eq!(s.first_error.as_deref(), Some("boom"));
        assert_eq!(s.error_line().as_deref(), Some("boom"));
    }

    #[test]
    fn column_cut_marks_the_partial_table_and_reads_the_rest_one_by_one() {
        let mut m = ColumnMap::new();
        m.insert(key("d", "a"), vec![col("x")]);
        m.insert(key("d", "b"), vec![col("y")]); // only some of b's columns
        let cols = cut(m, Some(("d", "b")));
        let l = list(vec![
            entry(Some("d"), "a"),
            entry(Some("d"), "b"),
            entry(Some("d"), "c"),
        ]);
        // a is whole; b is partial; c has nothing.
        assert_eq!(
            needing_fallback(&l, &cols),
            vec![key("d", "b"), key("d", "c")]
        );
        let mut fb = Fallback::new();
        fb.insert(key("d", "b"), Ok(vec![col("y"), col("z")]));
        fb.insert(key("d", "c"), Ok(vec![col("w")]));
        let s = assemble("mysql".into(), l.clone(), cols, fb);
        assert_eq!(s.tables.len(), 3);
        assert_eq!(s.tables[1].columns.len(), 2);
        assert_eq!(s.warnings, 0);
        assert!(!s.truncated, "a cut column read is not a cut table list");
    }

    #[test]
    fn partial_table_that_gets_no_fallback_is_kept_and_counted() {
        let mut m = ColumnMap::new();
        m.insert(key("d", "a"), vec![col("x")]);
        let s = assemble(
            "mysql".into(),
            list(vec![entry(Some("d"), "a")]),
            cut(m, Some(("d", "a"))),
            Fallback::new(),
        );
        assert_eq!(s.tables.len(), 1);
        assert_eq!(s.warnings, 1);
        assert!(!s.truncated);
    }

    #[test]
    fn tables_the_fallback_did_not_reach_are_kept_without_columns_and_counted() {
        let l = list(vec![
            entry(Some("d"), "a"),
            entry(Some("d"), "b"),
            entry(Some("d"), "c"),
        ]);
        let cols = Columns {
            failed: true,
            ..Columns::default()
        };
        let mut fb = Fallback::new();
        fb.insert(key("d", "a"), Ok(vec![col("x")]));
        let s = assemble("mysql".into(), l, cols, fb);
        let names: Vec<_> = s.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
        assert_eq!(s.tables[0].columns.len(), 1);
        assert!(s.tables[1].columns.is_empty() && s.tables[2].columns.is_empty());
        assert_eq!(s.warnings, 2);
        assert!(!s.truncated);
    }

    fn lim(max_reads: usize, deadline_ms: u64) -> FallbackLimits {
        FallbackLimits {
            max_reads,
            deadline: Duration::from_millis(deadline_ms),
            abort_after: 3,
        }
    }

    fn keys(n: usize) -> Vec<Key> {
        (0..n).map(|i| key("d", &format!("t{i}"))).collect()
    }

    fn timeout_err() -> anyhow::Error {
        QueryError::Timeout {
            after: Duration::from_secs(30),
        }
        .into()
    }

    #[tokio::test]
    async fn fallback_stops_at_the_read_cap() {
        let calls = std::cell::Cell::new(0);
        let (fb, stop) = read_fallback(keys(5), lim(2, 10_000), |_| {
            calls.set(calls.get() + 1);
            async { Ok(vec![]) }
        })
        .await;
        assert_eq!(calls.get(), 2);
        assert_eq!(fb.len(), 2);
        assert!(stop.unwrap().contains("first 2 tables"));
    }

    #[tokio::test]
    async fn fallback_aborts_after_three_timeouts_in_a_row() {
        let calls = std::cell::Cell::new(0);
        let (fb, stop) = read_fallback(keys(10), lim(100, 10_000), |_| {
            calls.set(calls.get() + 1);
            async { Err(timeout_err()) }
        })
        .await;
        assert_eq!(calls.get(), 3);
        assert_eq!(fb.len(), 3);
        assert!(stop.unwrap().contains("in a row"));
    }

    #[tokio::test]
    async fn fallback_keeps_going_when_timeouts_are_not_consecutive() {
        let calls = std::cell::Cell::new(0);
        let (fb, stop) = read_fallback(keys(9), lim(100, 10_000), |_| {
            let n = calls.get();
            calls.set(n + 1);
            async move {
                if n % 3 == 2 {
                    Ok(vec![])
                } else {
                    Err(timeout_err())
                }
            }
        })
        .await;
        assert_eq!(fb.len(), 9);
        assert!(stop.is_none());
    }

    #[tokio::test]
    async fn fallback_ordinary_errors_do_not_abort() {
        let (fb, stop) = read_fallback(keys(10), lim(100, 10_000), |_| async {
            Err(anyhow!("no such table: d.x"))
        })
        .await;
        assert_eq!(fb.len(), 10);
        assert!(stop.is_none());
    }

    #[tokio::test]
    async fn fallback_stops_at_the_deadline() {
        let (fb, stop) = read_fallback(keys(50), lim(100, 60), |_| async {
            tokio::time::sleep(Duration::from_millis(25)).await;
            Ok(vec![])
        })
        .await;
        // The deadline must stop the run long before all 50 reads; how many
        // finish first depends on the runner, so only bound it from above.
        assert!(fb.len() < 50, "{}", fb.len());
        assert!(stop.unwrap().contains("too long"));
    }

    #[test]
    fn busy_and_timeout_count_as_stuck_but_plain_errors_do_not() {
        assert!(is_stuck(&timeout_err()));
        assert!(is_stuck(&QueryError::Busy.into()));
        assert!(is_stuck(&sqlx::Error::PoolTimedOut.into()));
        assert!(!is_stuck(&anyhow!("no such table")));
        // The server killing one read is not "the database is stuck".
        assert!(is_stuck(&QueryError::ServerStopped("stopped").into()));
    }

    #[tokio::test]
    async fn fallback_reads_are_bounded() {
        let db = mem().await;
        for i in 0..4 {
            db.execute_query(&format!("CREATE TABLE t{i} (a INTEGER)"))
                .await
                .unwrap();
        }
        // Make the bulk read fail, then allow only two fallback reads.
        db.execute_query("CREATE TABLE base (a INTEGER)")
            .await
            .unwrap();
        db.execute_query("CREATE VIEW zbroken AS SELECT a FROM base")
            .await
            .unwrap();
        db.execute_query("DROP TABLE base").await.unwrap();
        let s = load_schema_with(&db, lim(2, 10_000)).await.unwrap();
        // t0 and t1 were read; t2, t3 and zbroken were not reached.
        assert_eq!(s.tables.len(), 5);
        assert_eq!(s.tables[0].columns.len(), 1);
        assert!(s.tables[2].columns.is_empty());
        assert_eq!(s.warnings, 3);
        assert!(!s.truncated);
        assert!(s.error_line().unwrap().contains("columns are incomplete"));
    }

    #[tokio::test]
    async fn one_broken_view_does_not_empty_the_sqlite_schema() {
        let db = mem().await;
        for sql in [
            "CREATE TABLE good (id INTEGER PRIMARY KEY, n TEXT)",
            "CREATE TABLE gone (x INTEGER)",
            "CREATE VIEW broken AS SELECT x FROM gone",
            "DROP TABLE gone",
        ] {
            db.execute_query(sql).await.unwrap();
        }
        let s = db.introspect().await.unwrap();
        let names: Vec<_> = s.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["good"]);
        assert_eq!(s.tables[0].columns.len(), 2);
        assert_eq!(s.warnings, 1);
        assert!(!s.truncated);
        assert!(s.first_error.is_some());
    }

    #[test]
    fn all_columns_sql_matches_the_list() {
        assert!(POSTGRES_ALL_COLUMNS.contains("array_position(current_schemas(false)::text[]"));
        assert!(POSTGRES_ALL_COLUMNS.contains("t.table_type IN ('BASE TABLE', 'VIEW')"));
    }

    #[tokio::test]
    async fn catalog_reads_are_not_cut_by_the_query_row_cap() {
        let db = mem().await;
        for i in 0..5 {
            db.execute_query(&format!("CREATE TABLE t{i} (a INTEGER, b TEXT)"))
                .await
                .unwrap();
        }
        db.set_limits(2, Duration::from_secs(30));
        let s = db.introspect().await.unwrap();
        assert_eq!(s.tables.len(), 5);
        assert!(s.tables.iter().all(|t| t.columns.len() == 2));
        assert!(!s.truncated);
        assert_eq!(s.warnings, 0);
    }

    #[tokio::test]
    async fn introspect_reads_columns_in_one_statement() {
        let db = mem().await;
        db.execute_query("CREATE TABLE a (id INTEGER PRIMARY KEY, n TEXT NOT NULL)")
            .await
            .unwrap();
        db.execute_query("CREATE VIEW v AS SELECT id FROM a")
            .await
            .unwrap();
        let s = db.introspect().await.unwrap();
        assert_eq!(s.tables[0].columns.len(), 2);
        assert!(s.tables[0].columns[0].is_primary_key);
        assert!(!s.tables[0].columns[1].is_nullable);
        assert_eq!(s.tables[1].columns[0].name, "id");
    }

    #[test]
    fn estimates_ignore_unknowns() {
        assert_eq!(estimate("42"), Some(42));
        assert_eq!(estimate("-1"), None);
        assert_eq!(estimate("NULL"), None);
        assert_eq!(estimate(""), None);
    }
}
