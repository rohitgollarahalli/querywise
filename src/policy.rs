//! Read-only policy for SQL text.
//!
//! This is the first of two layers. It parses the SQL with `sqlparser` and
//! only lets a single read statement through. The second layer is the
//! database itself (a read-only transaction, or `PRAGMA query_only`), applied
//! in `Database::execute_query` (reached only through `Gate`).
//!
//! The function lists below are best-effort. Databases have too many
//! functions with side effects to name them all, so a read-only database
//! role is still the real permission boundary.

use sqlparser::ast::{
    BinaryOperator, Expr, ObjectName, ObjectNamePart, Query, SetExpr, Statement, TableFactor,
    Visit, Visitor,
};
use sqlparser::dialect::{MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::{Parser, ParserError};
use std::ops::ControlFlow;
use thiserror::Error;

/// Which SQL dialect to parse with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbKind {
    Postgres,
    MySql,
    Sqlite,
}

impl DbKind {
    /// Maps the `db_type` string used by `Database` ("postgresql", "mysql",
    /// "sqlite"). Returns `None` for anything else.
    pub fn from_db_type(db_type: &str) -> Option<Self> {
        match db_type {
            "postgresql" => Some(Self::Postgres),
            "mysql" => Some(Self::MySql),
            "sqlite" => Some(Self::Sqlite),
            _ => None,
        }
    }
}

/// Why a statement was refused. The text is shown to the user as is.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("blocked: the query is empty")]
    Empty,
    #[error(
        "blocked: could not parse the SQL ({0}). Unparseable SQL is refused in read-only mode"
    )]
    Parse(String),
    #[error("blocked: read-only mode allows exactly one statement, but this has {0}")]
    MultipleStatements(usize),
    #[error("blocked: {0} is not a read-only statement (only SELECT, VALUES, WITH ... SELECT, EXPLAIN of a query and SHOW are allowed)")]
    NotReadOnly(String),
    #[error(
        "blocked: EXPLAIN ANALYZE would run the statement, so it is not allowed in read-only mode"
    )]
    ExplainAnalyze,
    #[error(
        "blocked: EXPLAIN of a {0} statement is not allowed, only EXPLAIN of a SELECT-style query"
    )]
    ExplainNonQuery(String),
    #[error("blocked: {0} changes data inside a query (data-modifying CTE or subquery)")]
    NestedWrite(String),
    #[error("blocked: SELECT ... INTO creates a table or writes a file or variable")]
    SelectInto,
    #[error(
        "blocked: FOR UPDATE / FOR SHARE takes row locks, which read-only mode does not allow"
    )]
    LockingClause,
    #[error("blocked: the function {0}() has side effects (it can change state, run commands or touch files)")]
    ForbiddenFunction(String),
    #[error("blocked: the function {0}() is not on the list of table functions allowed in FROM in read-only mode")]
    ForbiddenTableFunction(String),
    #[error("blocked: assigning a variable with := changes session state, so it is refused in read-only mode")]
    VariableAssignment,
    #[error("blocked: MySQL executable comments (/*! ... */) run their contents as SQL, so they are refused in read-only mode")]
    ExecutableComment,
    #[error("blocked: unknown database type")]
    UnknownDatabase,
}

/// Functions that read files, run commands, sleep, take locks or change
/// state. Compared case-insensitively against the last part of the name, so
/// `pg_catalog.PG_SLEEP` is caught too.
const DENIED_FUNCTIONS: &[&str] = &[
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_sleep",
    "pg_sleep_for",
    "pg_sleep_until",
    "pg_read_file",
    "pg_read_binary_file",
    "pg_ls_dir",
    "pg_stat_file",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_switch_wal",
    "pg_create_restore_point",
    "pg_notify",
    "pg_logical_emit_message",
    "pg_promote",
    "pg_export_snapshot",
    "pg_import_system_collations",
    "pg_log_backend_memory_contexts",
    "pg_start_backup",
    "pg_stop_backup",
    "lowrite",
    "loread",
    "txid_current",
    "pg_current_xact_id",
    "query_to_xml",
    "query_to_xml_and_xmlschema",
    "query_to_xmlschema",
    "cursor_to_xml",
    "ts_stat",
    "sys_exec",
    "sys_eval",
    "release_all_locks",
    "is_free_lock",
    "is_used_lock",
    "master_pos_wait",
    "source_pos_wait",
    "wait_for_executed_gtid_set",
    "wait_until_sql_thread_after_gtids",
    "fts3_tokenizer",
    "lo_import",
    "lo_export",
    "lo_create",
    "lo_creat",
    "lo_unlink",
    "lo_put",
    "dblink",
    "dblink_exec",
    "dblink_connect",
    "dblink_send_query",
    "set_config",
    "nextval",
    "setval",
    "sleep",
    "benchmark",
    "load_file",
    "get_lock",
    "release_lock",
    "load_extension",
    "writefile",
    "readfile",
    "edit",
];

/// Prefixes of function families that are all denied.
const DENIED_FUNCTION_PREFIXES: &[&str] = &[
    "pg_replication_origin_",
    "pg_stat_statements_reset",
    "pg_restore_",
    "pg_clear_",
    "sys_get",
    "sys_set",
    "pg_replication_slot",
    "pg_logical_slot_",
    "pg_ls_",
    "pg_wal_",
    "pg_stat_reset",
    "pg_backup_",
    "pg_file_",
    "lo_",
    "dblink_",
];

/// Table-valued functions allowed in FROM. Anything else in that position is
/// refused, because a function there is still run by the server.
const ALLOWED_TABLE_FUNCTIONS: &[&str] = &[
    "generate_series",
    "unnest",
    "json_each",
    "json_each_text",
    "jsonb_each",
    "jsonb_each_text",
    "json_array_elements",
    "json_array_elements_text",
    "jsonb_array_elements",
    "jsonb_array_elements_text",
    "json_to_record",
    "json_to_recordset",
    "jsonb_to_record",
    "jsonb_to_recordset",
    "json_populate_record",
    "json_populate_recordset",
    "jsonb_populate_record",
    "jsonb_populate_recordset",
    "regexp_matches",
    "regexp_split_to_table",
    "string_to_table",
    "pg_get_keywords",
    "generate_subscripts",
    "json_object_keys",
    "jsonb_object_keys",
    "jsonb_path_query",
    "pg_show_all_settings",
    "json_tree",
    // SQLite pragma table-valued functions that only read.
    "pragma_table_info",
    "pragma_table_xinfo",
    "pragma_index_list",
    "pragma_index_info",
    "pragma_index_xinfo",
    "pragma_foreign_key_list",
    "pragma_database_list",
    "pragma_collation_list",
    "pragma_function_list",
    "pragma_module_list",
    "pragma_pragma_list",
    "pragma_table_list",
    "pragma_compile_options",
];

/// Parses `sql` with the `sqlparser` dialect for `kind`.
pub fn parse(sql: &str, kind: DbKind) -> Result<Vec<Statement>, ParserError> {
    match kind {
        DbKind::Postgres => Parser::parse_sql(&PostgreSqlDialect {}, sql),
        DbKind::MySql => Parser::parse_sql(&MySqlDialect {}, sql),
        DbKind::Sqlite => Parser::parse_sql(&SQLiteDialect {}, sql),
    }
}

/// Whether `name` is a table-valued function allowed in FROM (compared
/// case-insensitively).
pub(crate) fn is_allowed_table_function(name: &str) -> bool {
    ALLOWED_TABLE_FUNCTIONS.contains(&name.to_ascii_lowercase().as_str())
}

/// Checks that `sql` is a single read-only statement.
pub fn check_read_only(sql: &str, dialect: DbKind) -> Result<(), PolicyError> {
    // sqlparser drops comments, so MySQL's `/*! ... */` (which the server
    // executes) must be caught on the raw text. Fail closed, even inside
    // string literals.
    if dialect == DbKind::MySql && (sql.contains("/*!") || sql.contains("/*M!")) {
        return Err(PolicyError::ExecutableComment);
    }

    let statements = parse(sql, dialect).map_err(|e| PolicyError::Parse(e.to_string()))?;

    match statements.len() {
        0 => return Err(PolicyError::Empty),
        1 => {}
        n => return Err(PolicyError::MultipleStatements(n)),
    }
    let stmt = &statements[0];
    check_top_level(stmt)?;

    // Walk the whole tree so nothing hides in CTEs, subqueries or EXPLAIN.
    match stmt.visit(&mut Walker { seen_top: false }) {
        ControlFlow::Break(e) => Err(e),
        ControlFlow::Continue(()) => Ok(()),
    }
}

fn check_top_level(stmt: &Statement) -> Result<(), PolicyError> {
    match stmt {
        Statement::Query(_) => Ok(()),
        Statement::Explain {
            analyze,
            options,
            statement,
            ..
        } => {
            let option_analyze = options.as_ref().is_some_and(|opts| {
                opts.iter().any(|o| {
                    let n = o.name.value.to_ascii_lowercase();
                    n == "analyze" || n == "analyse"
                })
            });
            if *analyze || option_analyze {
                return Err(PolicyError::ExplainAnalyze);
            }
            match statement.as_ref() {
                Statement::Query(_) => Ok(()),
                other => Err(PolicyError::ExplainNonQuery(statement_name(other))),
            }
        }
        Statement::ExplainTable { .. }
        | Statement::ShowTables { .. }
        | Statement::ShowColumns { .. }
        | Statement::ShowVariable { .. }
        | Statement::ShowVariables { .. }
        | Statement::ShowStatus { .. }
        | Statement::ShowCreate { .. }
        | Statement::ShowDatabases { .. }
        | Statement::ShowSchemas { .. }
        | Statement::ShowCollation { .. }
        | Statement::ShowFunctions { .. } => Ok(()),
        other => Err(PolicyError::NotReadOnly(statement_name(other))),
    }
}

/// First keyword of the statement, upper-cased, for error messages.
fn statement_name(stmt: &Statement) -> String {
    stmt.to_string()
        .split_whitespace()
        .next()
        .unwrap_or("this statement")
        .to_ascii_uppercase()
}

fn check_function_name(name: &ObjectName) -> Result<(), PolicyError> {
    let Some(n) = last_name(name) else {
        return Ok(());
    };
    if DENIED_FUNCTIONS.contains(&n.as_str())
        || DENIED_FUNCTION_PREFIXES.iter().any(|p| n.starts_with(p))
        || n.contains("replication_slot")
        // Covers pg_advisory_*, pg_try_advisory_* and any variant.
        || n.contains("advisory")
    {
        return Err(PolicyError::ForbiddenFunction(n));
    }
    Ok(())
}

/// A plain table name that looks like a SQLite pragma function. Refused unless
/// it is on the read-only list, whatever the arguments.
fn check_bare_pragma_name(name: &ObjectName) -> Result<(), PolicyError> {
    let n = last_name(name).unwrap_or_default();
    if n.starts_with("pragma_") && !ALLOWED_TABLE_FUNCTIONS.contains(&n.as_str()) {
        return Err(PolicyError::ForbiddenTableFunction(n));
    }
    Ok(())
}

fn last_name(name: &ObjectName) -> Option<String> {
    name.0.last().map(|p| match p {
        ObjectNamePart::Identifier(id) => id.value.to_ascii_lowercase(),
        ObjectNamePart::Function(f) => f.name.value.to_ascii_lowercase(),
    })
}

/// A function used as a table in FROM: denylist first, then the allowlist.
fn check_table_function_name(name: &ObjectName) -> Result<(), PolicyError> {
    check_function_name(name)?;
    let n = last_name(name).unwrap_or_default();
    if ALLOWED_TABLE_FUNCTIONS.contains(&n.as_str()) {
        Ok(())
    } else {
        Err(PolicyError::ForbiddenTableFunction(n))
    }
}

fn select_into_in(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(s) => s.into.is_some(),
        SetExpr::SetOperation { left, right, .. } => select_into_in(left) || select_into_in(right),
        _ => false,
    }
}

struct Walker {
    seen_top: bool,
}

impl Visitor for Walker {
    type Break = PolicyError;

    fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<PolicyError> {
        if !q.locks.is_empty() {
            return ControlFlow::Break(PolicyError::LockingClause);
        }
        if select_into_in(&q.body) {
            return ControlFlow::Break(PolicyError::SelectInto);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_statement(&mut self, s: &Statement) -> ControlFlow<PolicyError> {
        // The first node is the top-level statement, vetted already. Any
        // other statement node is nested (a data-modifying CTE, for example)
        // and only a plain query may appear there.
        if !self.seen_top {
            self.seen_top = true;
            return ControlFlow::Continue(());
        }
        match s {
            Statement::Query(_) => ControlFlow::Continue(()),
            other => ControlFlow::Break(PolicyError::NestedWrite(statement_name(other))),
        }
    }

    fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<PolicyError> {
        match e {
            Expr::Function(f) => {
                if let Err(err) = check_function_name(&f.name) {
                    return ControlFlow::Break(err);
                }
            }
            Expr::BinaryOp {
                op: BinaryOperator::Assignment,
                ..
            } => return ControlFlow::Break(PolicyError::VariableAssignment),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, t: &TableFactor) -> ControlFlow<PolicyError> {
        let res = match t {
            TableFactor::Table {
                name,
                args: Some(_),
                ..
            } => check_table_function_name(name),
            TableFactor::Function { name, .. } => check_table_function_name(name),
            TableFactor::TableFunction { expr, .. } => match expr {
                Expr::Function(f) => check_table_function_name(&f.name),
                // Not a plain function call: refuse rather than guess.
                _ => Err(PolicyError::ForbiddenTableFunction("(expression)".into())),
            },
            // A bare `pragma_xxx` (no parentheses) still runs the pragma in
            // SQLite, so it must pass the same allowlist as the call form.
            TableFactor::Table {
                name, args: None, ..
            } => check_bare_pragma_name(name),
            _ => Ok(()),
        };
        match res {
            Ok(()) => ControlFlow::Continue(()),
            Err(e) => ControlFlow::Break(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DbKind::*;

    fn blocked(sql: &str, d: DbKind) {
        let r = check_read_only(sql, d);
        assert!(r.is_err(), "should be blocked ({:?}): {}", d, sql);
    }
    fn allowed(sql: &str, d: DbKind) {
        let r = check_read_only(sql, d);
        assert!(r.is_ok(), "should be allowed ({:?}): {} -> {:?}", d, sql, r);
    }

    #[test]
    fn allows_plain_reads() {
        for d in [Postgres, MySql, Sqlite] {
            allowed("SELECT 1", d);
            allowed("select * from t where name = 'DROP TABLE t'", d);
            allowed("SELECT 'a; DROP TABLE t' AS x;", d);
            allowed("SELECT a.id, b.name FROM a JOIN b ON a.id = b.id", d);
            allowed("WITH c AS (SELECT 1 AS x) SELECT * FROM c", d);
            allowed("SELECT 1 UNION ALL SELECT 2", d);
            allowed("VALUES (1), (2)", d);
            allowed("-- note\nSELECT 1 /* c */", d);
            allowed("SELECT count(*) FROM t GROUP BY id HAVING count(*) > 1", d);
            allowed("SELECT 1;", d);
        }
        allowed("EXPLAIN SELECT 1", Postgres);
        allowed("EXPLAIN (FORMAT TEXT) SELECT 1", Postgres);
        allowed("EXPLAIN SELECT 1", MySql);
        allowed("EXPLAIN QUERY PLAN SELECT * FROM t WHERE id = 1", Sqlite);
        allowed("SHOW TABLES", MySql);
        allowed("SHOW server_version", Postgres);
    }

    #[test]
    fn blocks_second_statement() {
        for d in [Postgres, MySql, Sqlite] {
            blocked("SELECT 1; DROP TABLE t", d);
            blocked("SELECT 1; SELECT 2", d);
            blocked("COMMIT; DROP TABLE t", d);
            blocked("SELECT 1 -- x\n; DROP TABLE t", d);
            blocked("SELECT 1 /* ; */; DROP TABLE t", d);
        }
    }

    #[test]
    fn blocks_writes_and_admin_statements() {
        for d in [Postgres, MySql, Sqlite] {
            blocked("DROP TABLE t", d);
            blocked("INSERT INTO t VALUES (1)", d);
            blocked("UPDATE t SET a = 1", d);
            blocked("DELETE FROM t", d);
            blocked("CREATE TABLE x (a int)", d);
            blocked("ALTER TABLE t ADD COLUMN b int", d);
            blocked("TRUNCATE t", d);
            blocked("GRANT ALL ON t TO u", d);
            blocked("-- hi\nDROP TABLE t", d);
            blocked("/* hi */ dRoP tAbLe t", d);
            blocked("VACUUM", d);
            blocked("SET x = 1", d);
            blocked("BEGIN", d);
            blocked("COMMIT", d);
            blocked("", d);
            blocked("   ;  ", d);
        }
        blocked("COPY t TO '/tmp/x'", Postgres);
        blocked("COPY t TO PROGRAM 'id'", Postgres);
        blocked("COPY (SELECT 1) TO PROGRAM 'id'", Postgres);
        blocked("CALL p()", Postgres);
        blocked("CALL p()", MySql);
        blocked("DO $$ BEGIN DROP TABLE t; END $$", Postgres);
        blocked("SET ROLE admin", Postgres);
        blocked("VACUUM INTO '/tmp/x.db'", Sqlite);
        blocked("ATTACH DATABASE '/tmp/x.db' AS x", Sqlite);
        blocked("PRAGMA writable_schema = ON", Sqlite);
        blocked("PRAGMA query_only = OFF", Sqlite);
        blocked("LOAD DATA INFILE '/tmp/x' INTO TABLE t", MySql);
    }

    #[test]
    fn blocks_transaction_control() {
        // A COMMIT in the input ended the read-only transaction of the
        // reference Postgres MCP server:
        // https://securitylabs.datadoghq.com/articles/mcp-vulnerability-case-study-SQL-injection-in-the-postgresql-mcp-server/
        // COMMIT, BEGIN and COMMIT; DROP TABLE t are covered above.

        // https://www.postgresql.org/docs/current/sql-end.html
        blocked("END", Postgres);
        // https://www.postgresql.org/docs/current/sql-rollback.html
        blocked("ROLLBACK", Postgres);
        // https://www.postgresql.org/docs/current/sql-set-transaction.html
        blocked("SET TRANSACTION READ WRITE", Postgres);
        blocked(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
            Postgres,
        );
        blocked("SET LOCAL transaction_read_only = off", Postgres);
        // https://www.postgresql.org/docs/current/functions-admin.html#FUNCTIONS-ADMIN-SET
        blocked(
            "SELECT set_config('transaction_read_only', 'off', false)",
            Postgres,
        );
        blocked(
            "SELECT pg_catalog.set_config('transaction_read_only', 'off', false)",
            Postgres,
        );
        // https://www.postgresql.org/docs/current/sql-savepoint.html
        blocked("SAVEPOINT s", Postgres);
        // https://www.postgresql.org/docs/current/sql-release-savepoint.html
        blocked("RELEASE s", Postgres);

        // https://dev.mysql.com/doc/refman/8.4/en/commit.html
        blocked("START TRANSACTION READ WRITE", MySql);
        blocked("ROLLBACK", MySql);
        // https://dev.mysql.com/doc/refman/8.4/en/set-transaction.html
        blocked("SET SESSION TRANSACTION READ WRITE", MySql);
        blocked("SET TRANSACTION READ WRITE", MySql);

        // https://www.sqlite.org/lang_transaction.html
        blocked("END", Sqlite);
        blocked("ROLLBACK", Sqlite);
        blocked("BEGIN IMMEDIATE", Sqlite);
        // https://www.sqlite.org/lang_savepoint.html
        blocked("SAVEPOINT s", Sqlite);
        blocked("RELEASE s", Sqlite);
    }

    #[test]
    fn blocks_data_modifying_ctes() {
        for d in [Postgres, Sqlite] {
            blocked("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d", d);
            blocked(
                "WITH d AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM d",
                d,
            );
            blocked(
                "WITH d AS (UPDATE t SET a = 1 RETURNING *) SELECT * FROM d",
                d,
            );
        }
        blocked(
            "SELECT * FROM (WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d) s",
            Postgres,
        );
    }

    #[test]
    fn blocks_explain_that_runs_or_writes() {
        blocked("EXPLAIN ANALYZE DELETE FROM t", Postgres);
        blocked("EXPLAIN ANALYZE SELECT 1", Postgres);
        blocked("EXPLAIN (ANALYZE) SELECT 1", Postgres);
        blocked("EXPLAIN (ANALYZE, FORMAT TEXT) DELETE FROM t", Postgres);
        blocked("explain ( analyse true ) select 1", Postgres);
        blocked("EXPLAIN ANALYZE SELECT 1", MySql);
        blocked("EXPLAIN DELETE FROM t", Postgres);
        blocked("EXPLAIN QUERY PLAN DELETE FROM t", Sqlite);
        blocked("EXPLAIN DROP TABLE t", MySql);
    }

    #[test]
    fn blocks_select_into_and_locking_clauses() {
        blocked("SELECT * INTO new_t FROM t", Postgres);
        blocked("SELECT * INTO TEMP new_t FROM t", Postgres);
        blocked("SELECT 1 UNION SELECT * INTO x FROM t", Postgres);
        blocked("SELECT * FROM t FOR UPDATE", Postgres);
        blocked("SELECT * FROM t FOR SHARE", Postgres);
        blocked("SELECT * FROM t FOR NO KEY UPDATE", Postgres);
        blocked("SELECT * FROM t FOR UPDATE", MySql);
        blocked("SELECT * FROM t LOCK IN SHARE MODE", MySql);
        blocked("SELECT * FROM (SELECT * FROM t FOR UPDATE) s", Postgres);
        blocked("SELECT * INTO OUTFILE '/tmp/x' FROM t", MySql);
        blocked("SELECT * FROM t INTO OUTFILE '/tmp/x'", MySql);
        blocked("SELECT * FROM t INTO DUMPFILE '/tmp/x'", MySql);
        blocked("SELECT 1 INTO @v", MySql);
    }

    #[test]
    fn blocks_side_effect_functions_in_any_case() {
        let calls = [
            "pg_terminate_backend(1)",
            "pg_cancel_backend(1)",
            "pg_sleep(10)",
            "pg_read_file('/etc/passwd')",
            "pg_read_binary_file('/etc/passwd')",
            "pg_ls_dir('/')",
            "lo_import('/etc/passwd')",
            "lo_export(1, '/tmp/x')",
            "dblink('host=x', 'select 1')",
            "dblink_exec('host=x', 'drop table t')",
            "set_config('a', 'b', false)",
            "pg_reload_conf()",
            "nextval('s')",
            "setval('s', 1)",
        ];
        for c in calls {
            for variant in [c.to_string(), c.to_uppercase(), mixed(c)] {
                blocked(&format!("SELECT {}", variant), Postgres);
                blocked(&format!("SELECT 1 WHERE {} IS NOT NULL", variant), Postgres);
                blocked(&format!("SELECT * FROM {}", variant), Postgres);
                blocked(&format!("SELECT * FROM t ORDER BY {}", variant), Postgres);
                blocked(
                    &format!("SELECT * FROM (SELECT {} AS x) s", variant),
                    Postgres,
                );
                blocked(&format!("SELECT pg_catalog.{}", variant), Postgres);
            }
        }
        for c in [
            "sleep(5)",
            "benchmark(1000000, md5('a'))",
            "load_file('/etc/passwd')",
            "get_lock('a', 10)",
        ] {
            blocked(&format!("SELECT {}", c), MySql);
            blocked(&format!("SELECT {}", mixed(c)), MySql);
        }
        for c in [
            "load_extension('/tmp/x.so')",
            "writefile('/tmp/x', 'a')",
            "readfile('/etc/passwd')",
        ] {
            blocked(&format!("SELECT {}", c), Sqlite);
            blocked(&format!("SELECT {}", mixed(c)), Sqlite);
        }
    }

    #[test]
    fn blocks_table_functions_in_from_including_lateral() {
        for sql in [
            "SELECT * FROM t, LATERAL pg_read_file('/etc/passwd')",
            "SELECT * FROM t CROSS JOIN LATERAL dblink_exec('dbname=x','delete from t')",
            "SELECT * FROM t JOIN LATERAL dblink('a','b') AS d(x int) ON true",
            "SELECT * FROM t, LATERAL nextval('s')",
            "SELECT * FROM t, LATERAL PG_Read_File('/etc/passwd')",
            "SELECT * FROM t, LATERAL pg_catalog.pg_ls_dir('/')",
            "SELECT * FROM t, LATERAL my_custom_fn(1)",
            "SELECT * FROM my_custom_fn(1)",
            "SELECT * FROM pg_catalog.my_custom_fn(1) AS x",
            "SELECT * FROM pg_read_file('/etc/passwd')",
            "SELECT * FROM t, LATERAL f(1) WITH ORDINALITY x",
            "SELECT * FROM ROWS FROM (pg_read_file('x'), generate_series(1,2)) AS r",
            "SELECT * FROM t, LATERAL ROWS FROM (pg_read_file('x')) r",
        ] {
            blocked(sql, Postgres);
        }
        blocked("SELECT * FROM pragma_writable_thing('x')", Sqlite);
        // Bare name (no args) must not skip the allowlist.
        for d in [Sqlite, Postgres, MySql] {
            blocked("SELECT * FROM pragma_optimize", d);
            blocked("SELECT * FROM pragma_integrity_check", d);
            blocked("SELECT * FROM main.PRAGMA_optimize", d);
            blocked("SELECT * FROM pragma_optimize(-1)", d);
        }
        blocked("SELECT * FROM t, LATERAL pg_read_file('x')", MySql);
        blocked("SELECT * FROM generate_series(1, pg_sleep(1))", Postgres);
    }

    #[test]
    fn allows_safe_table_functions() {
        allowed("SELECT * FROM generate_series(1,3)", Postgres);
        allowed("SELECT * FROM generate_series(1,3) AS g(i)", Postgres);
        allowed("SELECT * FROM pg_catalog.generate_series(1,3)", Postgres);
        allowed(
            "SELECT * FROM t, LATERAL generate_series(1, t.id)",
            Postgres,
        );
        allowed(
            "SELECT * FROM t, LATERAL jsonb_array_elements(t.j)",
            Postgres,
        );
        allowed("SELECT * FROM unnest(ARRAY[1,2])", Postgres);
        allowed("SELECT * FROM pragma_table_info('t')", Sqlite);
        allowed("SELECT * FROM PRAGMA_INDEX_LIST('t')", Sqlite);
        allowed(
            "SELECT name FROM pragma_table_xinfo('t') WHERE pk = 1",
            Sqlite,
        );
        allowed("SELECT * FROM json_each('[1,2]')", Sqlite);
        allowed("SELECT * FROM pragma_table_info", Sqlite);
        allowed("SELECT * FROM generate_subscripts(ARRAY[1,2], 1)", Postgres);
        allowed("SELECT * FROM json_object_keys('{\"a\":1}')", Postgres);
        allowed("SELECT * FROM jsonb_object_keys('{\"a\":1}')", Postgres);
        allowed("SELECT * FROM jsonb_path_query('{}', '$')", Postgres);
        allowed("SELECT * FROM pg_show_all_settings()", Postgres);
    }

    #[test]
    fn blocks_round_two_function_gaps() {
        for sql in [
            "SELECT pg_try_advisory_lock(1)",
            "SELECT pg_try_advisory_xact_lock_shared(1)",
            "SELECT pg_replication_origin_create('x')",
            "SELECT pg_stat_statements_reset()",
            "SELECT pg_restore_relation_stats('a', 1)",
            "SELECT pg_restore_attribute_stats('a', 1)",
            "SELECT pg_clear_relation_stats('a', 'b')",
            "SELECT pg_clear_attribute_stats('a', 'b', 'c', false)",
        ] {
            blocked(sql, Postgres);
        }
        blocked("SELECT sys_get('x')", MySql);
        blocked("SELECT sys_set('x', 'y')", MySql);
    }

    #[test]
    fn blocks_wider_function_families() {
        let pg = [
            "pg_ls_logdir()",
            "pg_ls_waldir()",
            "pg_promote()",
            "pg_wal_replay_pause()",
            "pg_wal_replay_resume()",
            "pg_switch_wal()",
            "pg_create_restore_point('x')",
            "pg_drop_replication_slot('s')",
            "pg_create_logical_replication_slot('s','x')",
            "pg_create_physical_replication_slot('s')",
            "pg_copy_logical_replication_slot('a','b')",
            "pg_logical_slot_get_changes('s',null,null)",
            "pg_replication_slot_advance('s', '0/0')",
            "pg_logical_emit_message(true,'a','b')",
            "pg_stat_reset()",
            "pg_stat_reset_shared('bgwriter')",
            "pg_backup_start('x')",
            "pg_backup_stop()",
            "pg_start_backup('x')",
            "pg_stop_backup()",
            "pg_import_system_collations('public')",
            "pg_export_snapshot()",
            "pg_file_write('/tmp/x','a',false)",
            "pg_file_unlink('/tmp/x')",
            "lo_from_bytea(0, 'x')",
            "lo_open(1, 131072)",
            "lowrite(1, 'x')",
            "loread(1, 1)",
            "lo_truncate(1, 0)",
            "lo_get(1)",
            "txid_current()",
            "pg_current_xact_id()",
            "pg_reload_conf()",
            "pg_rotate_logfile()",
            "pg_cancel_backend(1)",
            "pg_terminate_backend(1)",
            "pg_stat_file('x')",
            "query_to_xml('delete from t', true, true, '')",
            "query_to_xml_and_xmlschema('select 1', true, true, '')",
            "query_to_xmlschema('select 1', true, true, '')",
            "cursor_to_xml('c', 1, true, true, '')",
            "ts_stat('select 1')",
            "pg_log_backend_memory_contexts(1)",
        ];
        for c in pg {
            for v in [c.to_string(), c.to_uppercase(), mixed(c)] {
                blocked(&format!("SELECT {}", v), Postgres);
                blocked(&format!("SELECT pg_catalog.{}", v), Postgres);
            }
        }
        for c in [
            "sys_exec('id')",
            "sys_eval('id')",
            "release_all_locks()",
            "is_free_lock('a')",
            "is_used_lock('a')",
            "master_pos_wait('f', 1)",
            "source_pos_wait('f', 1)",
            "wait_for_executed_gtid_set('a')",
            "wait_until_sql_thread_after_gtids('a')",
        ] {
            blocked(&format!("SELECT {}", c), MySql);
            blocked(&format!("SELECT {}", mixed(c)), MySql);
            blocked(&format!("SELECT db.{}", c), MySql);
        }
        blocked("SELECT fts3_tokenizer('x')", Sqlite);
        blocked("SELECT FTS3_Tokenizer('x', x'00')", Sqlite);
        // read-only helpers stay allowed
        allowed("SELECT table_to_xml('t', true, false, '')", Postgres);
        allowed("SELECT database_to_xml(true, false, '')", Postgres);
        allowed("SELECT now(), current_database(), version()", Postgres);
    }

    #[test]
    fn blocks_mysql_user_variable_assignment() {
        blocked("SELECT @a := 5", MySql);
        blocked("SELECT * FROM t WHERE (@a := id) > 0", MySql);
        blocked("SELECT * FROM (SELECT @a := 1) s", MySql);
        blocked("SELECT id FROM t ORDER BY (@n := @n + 1)", MySql);
        allowed("SELECT @a", MySql);
    }

    #[test]
    fn mysql_double_dash_without_space_is_minus_not_a_comment() {
        // MySQL needs whitespace after `--` for a comment. If the parser
        // read `--;` or `--1` as a comment it could hide a second statement.
        allowed("SELECT 1 --1", MySql);
        blocked("SELECT 1 --1; DROP TABLE t", MySql);
        blocked("SELECT 1 --; DROP TABLE t", MySql);
        allowed("SELECT 1 -- note", MySql);
    }

    // Quote, escape and comment rules differ by database (#59). Each case
    // says how the server reads the text.
    #[test]
    fn blocks_second_statement_hidden_by_dialect_quote_and_comment_rules() {
        for d in [Postgres, MySql, Sqlite] {
            // Differential: each comment ends at its own `*/`, then DROP runs.
            blocked("SELECT 1 /* x */ /* y */; DROP TABLE t", d);
            // Differential: whatever the server makes of the character, a
            // second statement follows the `;`. The parser cannot read it.
            for sep in ['\u{A0}', '\u{2028}', '\u{FEFF}', '\u{0}'] {
                blocked(&format!("SELECT 1;{sep}DROP TABLE t"), d);
            }
        }
        // Differential: with standard_conforming_strings on (the default),
        // `\` is not an escape, so the string is `\` and DROP runs.
        blocked(r"SELECT '\'; DROP TABLE t; --'", Postgres);
        // Differential: `#` is the XOR operator, not a comment.
        blocked("SELECT 1 #x; DROP TABLE t", Postgres);
        for d in [MySql, Sqlite] {
            // Differential: comments do not nest, so the comment ends at the
            // first `*/` and DROP runs.
            blocked("SELECT 1 /* a /* b */ ; DROP TABLE t; */", d);
            blocked("SELECT 1 /* /* */ ; DROP TABLE t; /* */", d);
        }
    }

    #[test]
    fn allows_one_statement_that_only_looks_like_two_in_another_dialect() {
        // Differential: in an E'' string `\'` is an escaped quote, so it is
        // one string.
        allowed(r"SELECT E'a\'; DROP TABLE t; --'", Postgres);
        // Differential: a dollar-quoted string.
        allowed("SELECT $$; DROP TABLE t; $$", Postgres);
        // Differential: comments nest, so the comment ends at the last `*/`.
        allowed("SELECT 1 /* a /* b */ ; DROP TABLE t; */", Postgres);
        // Differential: `#` starts a comment to the end of the line.
        allowed("SELECT 1 # ; DROP TABLE t", MySql);
        // Differential: `\'` is an escaped quote, so it is one string.
        allowed(r"SELECT '\'; DROP TABLE t; --'", MySql);
        for d in [MySql, Sqlite] {
            // Differential: `-- ` starts a comment to the end of the line.
            allowed("SELECT 1 -- x; DROP TABLE t", d);
        }
        // Differential: a doubled backtick is an escaped backtick, so it is
        // one identifier.
        allowed("SELECT `x``; DROP TABLE t; --`", Sqlite);
    }

    fn mixed(s: &str) -> String {
        s.chars()
            .enumerate()
            .map(|(i, c)| {
                if i % 2 == 0 {
                    c.to_ascii_uppercase()
                } else {
                    c
                }
            })
            .collect()
    }

    #[test]
    fn blocks_mysql_executable_comments() {
        blocked("SELECT 1 /*!50000 ; DROP TABLE t */", MySql);
        blocked("/*!50000 DROP TABLE t */", MySql);
        blocked("SELECT 1 /*M!100000 DROP TABLE t */", MySql);
        blocked("SELECT 1 /*!", MySql);
    }

    #[test]
    fn executable_comment_text_inside_a_string_is_still_blocked_for_mysql_only() {
        // Fail closed on MySQL: a literal containing the marker is refused.
        blocked("SELECT '/*! x */'", MySql);
        allowed("SELECT '/*! x */'", Postgres);
    }

    #[test]
    fn blocks_unparseable_input() {
        for d in [Postgres, MySql, Sqlite] {
            blocked("SELEC 1", d);
            blocked("SELECT FROM WHERE", d);
            blocked("SELECT 'unterminated", d);
            blocked("\u{0}", d);
            blocked("ＤＲＯＰ TABLE t", d); // full-width lookalike letters
        }
    }

    #[test]
    fn errors_explain_why_in_plain_words() {
        let e = check_read_only("SELECT 1; DROP TABLE t", Sqlite).unwrap_err();
        assert!(e.to_string().contains("one statement"), "{}", e);
        let e = check_read_only("DROP TABLE t", Sqlite).unwrap_err();
        assert!(e.to_string().to_lowercase().contains("drop"), "{}", e);
        let e = check_read_only("SELECT pg_sleep(1)", Postgres).unwrap_err();
        assert!(e.to_string().contains("pg_sleep"), "{}", e);
        let e = check_read_only("SELEC 1", Postgres).unwrap_err();
        assert!(e.to_string().contains("parse"), "{}", e);
        let e = check_read_only("SELECT * FROM t FOR UPDATE", Postgres).unwrap_err();
        assert!(e.to_string().contains("lock"), "{}", e);
    }
}
