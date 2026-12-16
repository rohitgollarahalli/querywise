//! Read-only policy for SQL text.
//!
//! This is the first of two layers. It parses the SQL with `sqlparser` and
//! only lets a single read statement through. The second layer is the
//! database itself (a read-only transaction, or `PRAGMA query_only`), applied
//! in `Database::execute_query`. A read-only database role is still the real
//! permission boundary.

use sqlparser::ast::{
    Expr, ObjectName, ObjectNamePart, Query, SetExpr, Statement, TableFactor, Visit, Visitor,
};
use sqlparser::dialect::{MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;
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
const DENIED_FUNCTION_PREFIXES: &[&str] = &["pg_advisory_", "pg_replication_slot", "dblink_"];

/// Checks that `sql` is a single read-only statement.
pub fn check_read_only(sql: &str, dialect: DbKind) -> Result<(), PolicyError> {
    // sqlparser drops comments, so MySQL's `/*! ... */` (which the server
    // executes) must be caught on the raw text. Fail closed, even inside
    // string literals.
    if dialect == DbKind::MySql && (sql.contains("/*!") || sql.contains("/*M!")) {
        return Err(PolicyError::ExecutableComment);
    }

    let statements = match dialect {
        DbKind::Postgres => Parser::parse_sql(&PostgreSqlDialect {}, sql),
        DbKind::MySql => Parser::parse_sql(&MySqlDialect {}, sql),
        DbKind::Sqlite => Parser::parse_sql(&SQLiteDialect {}, sql),
    }
    .map_err(|e| PolicyError::Parse(e.to_string()))?;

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
    let Some(last) = name.0.last() else {
        return Ok(());
    };
    let n = match last {
        ObjectNamePart::Identifier(id) => id.value.to_ascii_lowercase(),
        ObjectNamePart::Function(f) => f.name.value.to_ascii_lowercase(),
    };
    if DENIED_FUNCTIONS.contains(&n.as_str())
        || DENIED_FUNCTION_PREFIXES.iter().any(|p| n.starts_with(p))
    {
        return Err(PolicyError::ForbiddenFunction(n));
    }
    Ok(())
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
        if let Expr::Function(f) = e {
            if let Err(err) = check_function_name(&f.name) {
                return ControlFlow::Break(err);
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, t: &TableFactor) -> ControlFlow<PolicyError> {
        if let TableFactor::Table {
            name,
            args: Some(_),
            ..
        } = t
        {
            if let Err(err) = check_function_name(name) {
                return ControlFlow::Break(err);
            }
        }
        ControlFlow::Continue(())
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
