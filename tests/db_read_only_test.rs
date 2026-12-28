//! Read-only mode against real PostgreSQL and MySQL servers.
//!
//! These tests need a running server, so they skip (with a note) unless
//! `QW_TEST_POSTGRES_URL` / `QW_TEST_MYSQL_URL` is set. CI sets both in the
//! `db-integration` job, plus `QW_REQUIRE_DB=1` so a missing URL fails the
//! job instead of skipping it. The database-layer check needs the `test-db-layer`
//! cargo feature, so run them with:
//!
//!     cargo test --test db_read_only_test --features test-db-layer

#![cfg(feature = "test-db-layer")]

use querywise::db::{Database, RoleCheck};
use querywise::policy::PolicyError;

/// True if the error came from the SQL policy (layer 1), not the database.
fn is_policy_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<PolicyError>().is_some()
}

/// True if the database refused the statement because the transaction or
/// session is read-only. Postgres: SQLSTATE 25006 "read-only transaction".
/// MySQL: error 1792 "...in a READ ONLY transaction".
fn is_read_only_refusal(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_lowercase();
    msg.contains("read-only transaction") || msg.contains("read only transaction")
}

/// Creates a uniquely named table with two rows and drops it when done.
async fn with_table<F, Fut>(env_var: &str, tag: &str, body: F)
where
    F: FnOnce(Database, String, bool) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let url = match std::env::var(env_var) {
        Ok(u) if !u.is_empty() => u,
        _ => {
            if std::env::var("QW_REQUIRE_DB").as_deref() == Ok("1") {
                panic!("{env_var} is not set but QW_REQUIRE_DB=1");
            }
            println!("skipping: {env_var} is not set");
            return;
        }
    };
    let db = Database::connect(&url).await.unwrap();
    let is_postgres = db.db_type == "postgresql";
    let table = format!("qw_ro_{}_{}", tag, std::process::id());

    db.execute_query(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    db.execute_query(&format!(
        "CREATE TABLE {table} (id INT PRIMARY KEY, name VARCHAR(50))"
    ))
    .await
    .unwrap();
    db.execute_query(&format!("INSERT INTO {table} VALUES (1, 'a'), (2, 'b')"))
        .await
        .unwrap();

    // The table is dropped at the start of the next run too, so a failed
    // assertion here leaves nothing behind that matters.
    let cleanup = Database::connect(&url).await.unwrap();
    body(db, table.clone(), is_postgres).await;
    cleanup
        .execute_query(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
}

async fn count(db: &Database, table: &str) -> String {
    db.execute_query(&format!("SELECT COUNT(*) FROM {table}"))
        .await
        .unwrap()
        .rows[0][0]
        .clone()
}

async fn check_read_only(db: Database, table: String, is_postgres: bool) {
    db.set_read_only(true);

    // Reads work.
    assert_eq!(count(&db, &table).await, "2");

    // Layer 1: the SQL policy refuses writes.
    for sql in [
        format!("DELETE FROM {table}"),
        format!("INSERT INTO {table} VALUES (3, 'c')"),
        format!("UPDATE {table} SET name = 'z'"),
        format!("DROP TABLE {table}"),
    ] {
        let err = db.execute_query(&sql).await.unwrap_err();
        assert!(is_policy_error(&err), "{sql}: not a policy error: {err:#}");
    }

    // A second statement cannot ride along with a read.
    let err = db
        .execute_query(&format!("SELECT 1; DROP TABLE {table}"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("one statement"), "{err}");

    // A data-modifying CTE is a write. MySQL has no such CTE, so test the
    // closest shape it accepts.
    let cte = if is_postgres {
        format!("WITH d AS (DELETE FROM {table} RETURNING *) SELECT * FROM d")
    } else {
        format!("WITH d AS (SELECT 1) DELETE FROM {table}")
    };
    let err = db.execute_query(&cte).await.unwrap_err();
    assert!(is_policy_error(&err), "{cte}: not a policy error: {err:#}");
    assert_eq!(count(&db, &table).await, "2");

    // Transaction control must not end the read-only transaction (#58).
    // Sources are in `blocks_transaction_control` in src/policy.rs.
    let txn: &[&str] = if is_postgres {
        &[
            "END",
            "ROLLBACK",
            "SET TRANSACTION READ WRITE",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
            "SET LOCAL transaction_read_only = off",
            "SELECT set_config('transaction_read_only', 'off', false)",
            "SELECT pg_catalog.set_config('transaction_read_only', 'off', false)",
            "SAVEPOINT s",
            "RELEASE s",
        ]
    } else {
        &[
            "START TRANSACTION READ WRITE",
            "SET SESSION TRANSACTION READ WRITE",
            "SET TRANSACTION READ WRITE",
            "COMMIT",
            "ROLLBACK",
        ]
    };
    for sql in txn {
        let err = db.execute_query(sql).await.unwrap_err();
        assert!(is_policy_error(&err), "{sql}: not a policy error: {err:#}");
    }
    assert_eq!(count(&db, &table).await, "2");

    // Layer 2: with the policy skipped, the database itself refuses the
    // write. DDL is included on purpose: on MySQL, DDL forces an implicit
    // commit, which could end a read-only transaction before the statement runs.
    for sql in [
        format!("DELETE FROM {table}"),
        format!("INSERT INTO {table} VALUES (3, 'c')"),
        format!("UPDATE {table} SET name = 'z'"),
        format!("TRUNCATE TABLE {table}"),
        format!("DROP TABLE {table}"),
    ] {
        let err = db.execute_read_only_unchecked(&sql).await.unwrap_err();
        assert!(
            is_read_only_refusal(&err),
            "{sql}: not refused as read-only: {err:#}"
        );
        assert_eq!(count(&db, &table).await, "2", "after {sql}");
    }

    // With read-only off, writes go through.
    db.set_read_only(false);
    db.execute_query(&format!("INSERT INTO {table} VALUES (3, 'c')"))
        .await
        .unwrap();
    assert_eq!(count(&db, &table).await, "3");
}

#[tokio::test]
async fn postgres_read_only_holds_at_policy_and_database_layer() {
    with_table("QW_TEST_POSTGRES_URL", "pg", check_read_only).await;
}

#[tokio::test]
async fn mysql_read_only_holds_at_policy_and_database_layer() {
    with_table("QW_TEST_MYSQL_URL", "my", check_read_only).await;
}

/// Issue #58: with the policy skipped, a COMMIT or `transaction_read_only = off`
/// must not leave a pooled connection writable for the next run. Observed on
/// Postgres 16 and MySQL 8.4: every later write is still refused as read-only.
async fn check_txn_control_layer(db: Database, table: String, _is_postgres: bool) {
    for sql in ["COMMIT", "SET LOCAL transaction_read_only = off"] {
        let _ = db.execute_read_only_unchecked(sql).await;
        // The pool keeps up to 5 connections and does not say which one the
        // next run gets, so one DELETE per connection reaches the one that ran
        // `sql`.
        for _ in 0..5 {
            let err = db
                .execute_read_only_unchecked(&format!("DELETE FROM {table}"))
                .await
                .unwrap_err();
            assert!(
                is_read_only_refusal(&err),
                "DELETE after {sql}: not refused as read-only: {err:#}"
            );
        }
        assert_eq!(count(&db, &table).await, "2", "after {sql}");
    }
}

#[tokio::test]
async fn postgres_txn_control_does_not_unlock_the_database_layer() {
    with_table("QW_TEST_POSTGRES_URL", "pgtx", check_txn_control_layer).await;
}

#[tokio::test]
async fn mysql_txn_control_does_not_unlock_the_database_layer() {
    with_table("QW_TEST_MYSQL_URL", "mytx", check_txn_control_layer).await;
}

// ---- SQLite: the database layer must hold without the SQL policy ----------
//
// These use `execute_read_only_unchecked`, which skips the SQL policy, against
// a temp FILE database (an in-memory database has no file to leak into).

mod sqlite_layer {
    use super::*;
    use std::path::PathBuf;

    fn tmp_path(tag: &str, ext: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "qw-layer-{tag}-{}-{nanos}.{ext}",
            std::process::id()
        ))
    }

    async fn file_db(tag: &str) -> (Database, PathBuf) {
        let path = tmp_path(tag, "db");
        let db = Database::connect(&format!("sqlite:{}?mode=rwc", path.display()))
            .await
            .unwrap();
        db.execute_query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
            .await
            .unwrap();
        db.execute_query("INSERT INTO t (name) VALUES ('a'), ('b')")
            .await
            .unwrap();
        (db, path)
    }

    async fn count(db: &Database) -> String {
        db.execute_query("SELECT COUNT(*) FROM t")
            .await
            .unwrap()
            .rows[0][0]
            .clone()
    }

    #[tokio::test]
    async fn vacuum_into_creates_no_file() {
        let (db, path) = file_db("vacuum").await;
        let out = tmp_path("vacuum-out", "db");
        let _ = db
            .execute_read_only_unchecked(&format!("VACUUM INTO '{}'", out.display()))
            .await;
        let leaked = out.exists();
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&path);
        assert!(!leaked, "VACUUM INTO wrote a file in read-only mode");
    }

    #[tokio::test]
    async fn pragma_query_only_off_cannot_unlock_writes() {
        let (db, path) = file_db("pragma").await;
        let _ = db
            .execute_read_only_unchecked("PRAGMA query_only=OFF; DELETE FROM t")
            .await;
        let rows = count(&db).await;
        let _ = std::fs::remove_file(&path);
        assert_eq!(rows, "2", "rows were deleted in read-only mode");
    }

    #[tokio::test]
    async fn attach_creates_no_file_or_table() {
        let (db, path) = file_db("attach").await;
        let other = tmp_path("attach-out", "db");
        let _ = db
            .execute_read_only_unchecked(&format!(
                "ATTACH '{}' AS x; CREATE TABLE x.z(a)",
                other.display()
            ))
            .await;
        let leaked = other.exists();
        let _ = std::fs::remove_file(&other);
        let _ = std::fs::remove_file(&path);
        assert!(!leaked, "ATTACH created a database file in read-only mode");
    }

    #[tokio::test]
    async fn normal_reads_and_unsafe_writes_still_work() {
        let (db, path) = file_db("normal").await;
        let r = db
            .execute_read_only_unchecked("SELECT name FROM t ORDER BY id")
            .await;
        assert_eq!(r.unwrap().rows.len(), 2);
        // After a read-only run the same database accepts writes in unsafe mode.
        db.execute_query("INSERT INTO t (name) VALUES ('c')")
            .await
            .unwrap();
        assert_eq!(count(&db).await, "3");
        // And a later read-only run still blocks them.
        assert!(db
            .execute_read_only_unchecked("DELETE FROM t")
            .await
            .is_err());
        assert_eq!(count(&db).await, "3");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn in_memory_database_is_guarded_and_still_writable_in_unsafe_mode() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
            .await
            .unwrap();
        db.execute_query("INSERT INTO t (name) VALUES ('a'), ('b')")
            .await
            .unwrap();
        let _ = db
            .execute_read_only_unchecked("PRAGMA query_only=OFF; DELETE FROM t")
            .await;
        let out = tmp_path("mem-attach", "db");
        let attach = db
            .execute_read_only_unchecked(&format!("ATTACH '{}' AS x", out.display()))
            .await;
        let leaked = out.exists();
        let _ = std::fs::remove_file(&out);
        assert!(attach.is_err() && !leaked, "ATTACH ran in read-only mode");
        assert_eq!(count(&db).await, "2");
        // The authorizer must not stay on the single connection.
        db.execute_query("PRAGMA query_only = OFF").await.unwrap();
        db.execute_query("INSERT INTO t (name) VALUES ('c')")
            .await
            .unwrap();
        assert_eq!(count(&db).await, "3");
    }

    fn file_hash(path: &std::path::Path) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::fs::read(path).unwrap().hash(&mut h);
        h.finish()
    }

    /// File database in rollback-journal mode, so a `-wal` file can only
    /// appear if something switched the journal mode.
    async fn delete_mode_db(tag: &str) -> (Database, PathBuf) {
        let path = tmp_path(tag, "db");
        let db = Database::connect(&format!("sqlite:{}?mode=rwc", path.display()))
            .await
            .unwrap();
        db.execute_query("PRAGMA journal_mode=DELETE")
            .await
            .unwrap();
        db.execute_query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
            .await
            .unwrap();
        db.execute_query("INSERT INTO t (name) VALUES ('a'), ('b')")
            .await
            .unwrap();
        (db, path)
    }

    fn cleanup(path: &std::path::Path) {
        for ext in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    #[tokio::test]
    async fn pragma_journal_mode_wal_is_refused_and_writes_nothing() {
        let (db, path) = delete_mode_db("jm").await;
        let before = file_hash(&path);
        let r = db
            .execute_read_only_unchecked("PRAGMA journal_mode=WAL")
            .await;
        let wal = format!("{}-wal", path.display());
        let after = file_hash(&path);
        let wal_exists = std::path::Path::new(&wal).exists();
        let mode = db.execute_query("PRAGMA journal_mode").await.unwrap().rows[0][0].clone();
        cleanup(&path);
        assert!(r.is_err(), "journal_mode=WAL ran in safe mode");
        assert_eq!(before, after, "database file changed");
        assert!(!wal_exists, "-wal file was created");
        assert_eq!(mode.to_lowercase(), "delete");
    }

    #[tokio::test]
    async fn pragma_foreign_keys_off_is_refused_and_fk_still_enforced() {
        let (db, path) = file_db("fk").await;
        db.execute_query("PRAGMA foreign_keys = ON").await.unwrap();
        db.execute_query("CREATE TABLE c (id INTEGER PRIMARY KEY, t_id INTEGER REFERENCES t(id))")
            .await
            .unwrap();
        let r = db
            .execute_read_only_unchecked("PRAGMA foreign_keys = OFF")
            .await;
        assert!(r.is_err(), "foreign_keys=OFF ran in safe mode");
        let bad = db.execute_query("INSERT INTO c (t_id) VALUES (999)").await;
        cleanup(&path);
        assert!(bad.is_err(), "FK violation was accepted after safe mode");
    }

    #[tokio::test]
    async fn pragma_locking_mode_and_ignore_check_constraints_are_refused() {
        let (db, path) = file_db("lock").await;
        for sql in [
            "PRAGMA locking_mode=EXCLUSIVE",
            "PRAGMA ignore_check_constraints=1",
            "PRAGMA journal_mode=OFF",
            "PRAGMA wal_checkpoint",
            "PRAGMA optimize",
        ] {
            assert!(
                db.execute_read_only_unchecked(sql).await.is_err(),
                "{sql} ran in safe mode"
            );
        }
        let mem = Database::connect("sqlite::memory:").await.unwrap();
        assert!(mem
            .execute_read_only_unchecked("PRAGMA ignore_check_constraints=1")
            .await
            .is_err());
        cleanup(&path);
    }

    #[tokio::test]
    async fn pragma_and_schema_reads_still_work_in_safe_mode() {
        let (db, path) = file_db("reads").await;
        for sql in [
            "PRAGMA table_info(t)",
            "SELECT * FROM pragma_table_info('t')",
            "PRAGMA journal_mode",
            "PRAGMA foreign_keys",
            "PRAGMA index_list(t)",
            "PRAGMA foreign_key_list(t)",
        ] {
            let r = db.execute_read_only_unchecked(sql).await;
            assert!(r.is_ok(), "{sql} failed in safe mode: {:?}", r.err());
        }
        // Schema introspection through the app's normal path.
        // Run a safe-mode statement first so the connection has been through it.
        let schema = db.introspect().await.unwrap();
        let t = schema.tables.iter().find(|t| t.name == "t").unwrap();
        assert!(t.columns.iter().any(|c| c.name == "name"));
        cleanup(&path);
    }
}

// ---- Quote, escape and comment rules that differ by database (#59) --------
//
// The parser cases in `src/policy.rs` say how each server reads each case.

#[tokio::test]
async fn postgres_quote_and_comment_rules_cannot_hide_a_second_statement() {
    with_table("QW_TEST_POSTGRES_URL", "dialect", check_dialect_cases).await;
}

#[tokio::test]
async fn mysql_quote_and_comment_rules_cannot_hide_a_second_statement() {
    with_table("QW_TEST_MYSQL_URL", "dialect", check_dialect_cases).await;
}

async fn check_dialect_cases(db: Database, table: String, is_postgres: bool) {
    db.set_read_only(true);
    let drop = format!("DROP TABLE {table}");

    let mut blocked = vec![
        // Differential: each comment ends at its own `*/`, then DROP runs.
        format!("SELECT 1 /* x */ /* y */; {drop}"),
    ];
    // Differential: a second statement follows the `;` whatever the server
    // makes of the character.
    for sep in ['\u{A0}', '\u{2028}', '\u{FEFF}', '\u{0}'] {
        blocked.push(format!("SELECT 1;{sep}{drop}"));
    }
    let allowed = if is_postgres {
        // Differential: `\` is not an escape in a standard string, and `#`
        // is the XOR operator, so DROP runs.
        blocked.push(format!(r"SELECT '\'; {drop}; --'"));
        blocked.push(format!("SELECT 1 #x; {drop}"));
        vec![
            // Differential: an E'' string, where `\'` is an escaped quote.
            format!(r"SELECT E'a\'; {drop}; --'"),
            // Differential: a dollar-quoted string.
            format!("SELECT $$; {drop}; $$"),
            // Differential: comments nest.
            format!("SELECT 1 /* a /* b */ ; {drop}; */"),
        ]
    } else {
        // Differential: comments do not nest, so DROP runs.
        blocked.push(format!("SELECT 1 /* a /* b */ ; {drop}; */"));
        blocked.push(format!("SELECT 1 /* /* */ ; {drop}; /* */"));
        vec![
            // Differential: `#` and `-- ` start a comment to the end of the line.
            format!("SELECT 1 # ; {drop}"),
            format!("SELECT 1 -- x; {drop}"),
            // Differential: `\'` is an escaped quote, so it is one string.
            format!(r"SELECT '\'; {drop}; --'"),
        ]
    };

    for sql in &blocked {
        let err = db.execute_query(sql).await.unwrap_err();
        assert!(
            is_policy_error(&err),
            "{sql:?}: not a policy error: {err:#}"
        );
        assert_eq!(count(&db, &table).await, "2", "after {sql:?}");
    }
    for sql in &allowed {
        let r = db.execute_query(sql).await;
        assert!(r.is_ok(), "{sql:?}: {:#}", r.unwrap_err());
        assert_eq!(count(&db, &table).await, "2", "after {sql:?}");
    }
}

/// Schema reads on a real server: the table is listed with its columns and
/// primary key, the row figure is an estimate (never a `COUNT(*)`), and an
/// unknown or hostile name is refused as a name, not run as SQL.
#[tokio::test]
async fn catalog_lists_and_describes_on_postgres() {
    with_table("QW_TEST_POSTGRES_URL", "cat", catalog_checks).await;
}

#[tokio::test]
async fn catalog_lists_and_describes_on_mysql() {
    with_table("QW_TEST_MYSQL_URL", "cat", catalog_checks).await;
}

async fn catalog_checks(db: Database, table: String, _is_postgres: bool) {
    use querywise::db::catalog::{describe_table, list_tables};
    let list = list_tables(&db).await.unwrap();
    assert!(
        list.tables.iter().any(|t| t.name == table),
        "{table} not listed"
    );
    let d = describe_table(&db, None, &table).await.unwrap();
    let names: Vec<_> = d.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "name"]);
    assert!(d.columns[0].is_primary_key && !d.columns[1].is_primary_key);
    let err = describe_table(&db, None, "x'; DROP TABLE t; --")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no such table"), "{err}");
    // Other tests create and drop tables in parallel: assert on our own table
    // only, and that a table vanishing mid-load never fails the whole load.
    let schema = db.introspect().await.unwrap();
    let mine = schema.tables.iter().find(|t| t.name == table).unwrap();
    let cols: Vec<_> = mine.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(cols, ["id", "name"]);
}

/// Masking takes a table to have exactly the columns the catalog lists, and
/// treats generated columns specially, so the flags must be right on a real
/// server: a generated column is listed and marked, on MySQL an INVISIBLE
/// column is listed and marked hidden.
async fn generated_column_checks(db: Database, table: String, is_postgres: bool) {
    use querywise::db::catalog::describe_table;
    let gen = format!("{table}_g");
    db.execute_query(&format!("DROP TABLE IF EXISTS {gen}"))
        .await
        .unwrap();
    let create = if is_postgres {
        format!(
            "CREATE TABLE {gen} (id INT PRIMARY KEY, name VARCHAR(50), \
             g TEXT GENERATED ALWAYS AS (upper(name)) STORED)"
        )
    } else {
        format!(
            "CREATE TABLE {gen} (id INT PRIMARY KEY, name VARCHAR(50), \
             g VARCHAR(50) GENERATED ALWAYS AS (upper(name)) VIRTUAL, h INT INVISIBLE)"
        )
    };
    db.execute_query(&create).await.unwrap();
    db.execute_query(&format!(
        "INSERT INTO {gen} (id, name) VALUES (1, 'a'), (2, 'b')"
    ))
    .await
    .unwrap();

    let d = describe_table(&db, None, &gen).await.unwrap();
    let schema = db.introspect().await.unwrap();
    let listed = schema.tables.iter().find(|t| t.name == gen).unwrap();
    for cols in [&d.columns, &listed.columns] {
        let flags: Vec<(&str, bool, bool)> = cols
            .iter()
            .map(|c| (c.name.as_str(), c.generated, c.hidden))
            .collect();
        if is_postgres {
            assert_eq!(
                flags,
                [
                    ("id", false, false),
                    ("name", false, false),
                    ("g", true, false)
                ]
            );
        } else {
            assert_eq!(
                flags,
                [
                    ("id", false, false),
                    ("name", false, false),
                    ("g", true, false),
                    ("h", false, true)
                ]
            );
        }
    }
    // `*` returns the generated column and not the invisible one.
    let r = db
        .execute_query(&format!("SELECT * FROM {gen} ORDER BY id"))
        .await
        .unwrap();
    assert_eq!(r.columns, ["id", "name", "g"]);
    assert_eq!(r.rows[0], ["1", "a", "A"]);

    if !is_postgres {
        // `_rowid` names the integer primary key.
        let r = db
            .execute_query(&format!("SELECT _rowid FROM {gen} ORDER BY id"))
            .await
            .unwrap();
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[0][0], "1");
        // Which `_rowid` a subquery reads when an outer query has a column
        // of that name. The masking analysis takes both readings, so either
        // answer is covered; this prints which one the server gives.
        let r = db
            .execute_query(&format!(
                "SELECT (SELECT _rowid FROM {gen} ORDER BY id LIMIT 1) AS r \
                 FROM (SELECT 999 AS _rowid) x"
            ))
            .await
            .unwrap();
        println!(
            "mysql: inner _rowid under an outer column _rowid reads {:?}",
            r.rows[0][0]
        );
        assert!(r.rows[0][0] == "1" || r.rows[0][0] == "999", "{r:?}");
    }
    db.execute_query(&format!("DROP TABLE IF EXISTS {gen}"))
        .await
        .unwrap();
}

#[tokio::test]
async fn catalog_flags_generated_columns_on_postgres() {
    with_table("QW_TEST_POSTGRES_URL", "gen", generated_column_checks).await;
}

#[tokio::test]
async fn catalog_flags_generated_and_invisible_columns_on_mysql() {
    with_table("QW_TEST_MYSQL_URL", "gen", generated_column_checks).await;
}

/// How many other sessions are still running a statement that contains
/// `marker`. The marker is put together in SQL, so this statement's own text
/// does not contain it.
async fn still_running(db: &Database, marker: &str, is_postgres: bool) -> String {
    let (head, tail) = marker.split_at(marker.len() / 2);
    let sql = if is_postgres {
        format!(
            "SELECT CAST(count(*) AS TEXT) FROM pg_stat_activity \
             WHERE state = 'active' AND pid <> pg_backend_pid() \
             AND query LIKE '%' || '{head}' || '{tail}' || '%'"
        )
    } else {
        format!(
            "SELECT CAST(count(*) AS CHAR) FROM information_schema.processlist \
             WHERE id <> CONNECTION_ID() AND info LIKE CONCAT('%', '{head}', '{tail}', '%')"
        )
    };
    db.execute_query(&sql).await.unwrap().rows[0][0].clone()
}

/// `still_running`, asked again for up to 5 s until it says "0".
async fn count_after_wait(db: &Database, marker: &str, is_postgres: bool) -> String {
    for _ in 0..50 {
        if still_running(db, marker, is_postgres).await == "0" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    still_running(db, marker, is_postgres).await
}

/// A dropped call (Esc in the TUI, a cancel from an MCP client) and a
/// timed-out call must stop the statement on the server, not only stop
/// waiting for it. Read-only runs, as in safe mode and the MCP server: the
/// session id for the cancel is read inside their transaction. The policy
/// is skipped because it refuses the sleep functions.
async fn check_server_side_cancel(db: Database, table: String, is_postgres: bool) {
    use std::time::Duration;
    // `table` is unique to this test and this process: it marks our sleeps.
    let slow = |tag: &str| {
        if is_postgres {
            format!("SELECT pg_sleep(60) /* {table}_{tag} */")
        } else {
            format!("SELECT SLEEP(60) /* {table}_{tag} */")
        }
    };

    // 1. Dropped by the caller.
    let marker = format!("{table}_drop");
    let sql = slow("drop");
    {
        let call = db.execute_read_only_unchecked(&sql);
        tokio::pin!(call);
        // Long enough for the statement to be running on the server.
        assert!(tokio::time::timeout(Duration::from_secs(2), &mut call)
            .await
            .is_err());
        assert_eq!(still_running(&db, &marker, is_postgres).await, "1");
    }
    db.wait_drained().await;
    assert_eq!(
        count_after_wait(&db, &marker, is_postgres).await,
        "0",
        "a dropped query is still running on the server"
    );

    // 2. Timed out. (Postgres also stops it by itself here, through the
    // statement_timeout of a read-only run; MySQL has only the cancel.)
    let marker = format!("{table}_timeout");
    db.set_limits(10, Duration::from_secs(2));
    let err = db
        .execute_read_only_unchecked(&slow("timeout"))
        .await
        .unwrap_err();
    assert!(querywise::db::QueryError::is_timeout(&err), "{err}");
    db.wait_drained().await;
    assert_eq!(db.take_cancel_failures(), Vec::new());
    db.set_limits(10, Duration::from_secs(30));
    assert_eq!(
        count_after_wait(&db, &marker, is_postgres).await,
        "0",
        "a timed-out query is still running on the server"
    );

    // The database still works, and so does the next query.
    assert_eq!(count(&db, &table).await, "2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_cancel_stops_the_query_on_the_server() {
    with_table("QW_TEST_POSTGRES_URL", "cancel", check_server_side_cancel).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mysql_cancel_stops_the_query_on_the_server() {
    with_table("QW_TEST_MYSQL_URL", "cancel", check_server_side_cancel).await;
}

// ---- Role privilege warning (#122) ----

/// `url` with the user and password replaced (PostgreSQL URL of the form
/// `postgres://user:pass@host:port/db`). The test roles use a fixed password.
fn url_as(url: &str, user: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap();
    let (_, host) = rest.rsplit_once('@').unwrap();
    format!("{scheme}://{user}:qwpass@{host}")
}

async fn postgres_url() -> Option<String> {
    match std::env::var("QW_TEST_POSTGRES_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            if std::env::var("QW_REQUIRE_DB").as_deref() == Ok("1") {
                panic!("QW_TEST_POSTGRES_URL is not set but QW_REQUIRE_DB=1");
            }
            println!("skipping: QW_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

/// Serializes tests that create or drop roles or grant on shared catalog rows.
///
/// Postgres fails with "tuple concurrently updated" (XX000) when two sessions
/// change the same catalog row at once, for example the `pg_database` ACL that
/// every `GRANT CONNECT ON DATABASE` rewrites. A session-level advisory lock on
/// a dedicated connection makes such tests run one at a time. It lives on the
/// server (scoped to the database in the URL), so it also holds across test
/// binaries that use the same database, and the server frees it when the
/// connection closes, even if the test panics. A two-minute `lock_timeout`
/// turns a stuck holder into a clear failure instead of a hung job.
struct RoleLock {
    _conn: sqlx::PgConnection,
}

impl RoleLock {
    /// Arbitrary constant shared by every role test ("qwrole").
    const KEY: i64 = 0x7177_726f_6c65;

    async fn acquire(url: &str) -> RoleLock {
        use sqlx::Connection;
        let mut conn = sqlx::PgConnection::connect(url).await.unwrap();
        sqlx::query("SET lock_timeout = '120s'")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(Self::KEY)
            .execute(&mut conn)
            .await
            .unwrap();
        RoleLock { _conn: conn }
    }
}

fn reasons(check: &RoleCheck) -> String {
    match check {
        RoleCheck::CanWrite(r) => r.join("; "),
        other => panic!("expected a warning, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_warns_for_superuser_and_stays_quiet_for_a_read_only_role() {
    let Some(url) = postgres_url().await else {
        return;
    };
    let _role_lock = RoleLock::acquire(&url).await;
    let admin = Database::connect(&url).await.unwrap();
    // The default test user is a superuser.
    assert!(reasons(&admin.check_role_privileges().await).contains("superuser"));

    let pid = std::process::id();
    let ro = format!("qw_ro_role_{pid}");
    let group = format!("qw_writer_grp_{pid}");
    let member = format!("qw_member_{pid}");
    let table = format!("qw_role_tbl_{pid}");
    let mut cleanup = Vec::new();
    for role in [&ro, &group, &member] {
        cleanup.push(format!("DROP OWNED BY {role}"));
        cleanup.push(format!("DROP ROLE IF EXISTS {role}"));
    }
    // Start clean: roles may be left over from a crashed run.
    for role in [&ro, &group, &member] {
        let exists = admin
            .execute_query(&format!("SELECT 1 FROM pg_roles WHERE rolname = '{role}'"))
            .await
            .unwrap();
        if !exists.rows.is_empty() {
            admin
                .execute_query(&format!("DROP OWNED BY {role}"))
                .await
                .unwrap();
            admin
                .execute_query(&format!("DROP ROLE {role}"))
                .await
                .unwrap();
        }
    }
    admin
        .execute_query(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    admin
        .execute_query(&format!("CREATE TABLE {table} (id INT)"))
        .await
        .unwrap();
    let db_name = admin
        .execute_query("SELECT current_database()::text")
        .await
        .unwrap()
        .rows[0][0]
        .clone();
    for sql in [
        format!("CREATE ROLE {ro} LOGIN PASSWORD 'qwpass'"),
        format!("GRANT CONNECT ON DATABASE \"{db_name}\" TO {ro}"),
        format!("GRANT USAGE ON SCHEMA public TO {ro}"),
        format!("GRANT SELECT ON {table} TO {ro}"),
        // A group that can write, and a login role that only inherits it.
        format!("CREATE ROLE {group} NOLOGIN"),
        format!("GRANT USAGE ON SCHEMA public TO {group}"),
        format!("GRANT INSERT ON {table} TO {group}"),
        format!("CREATE ROLE {member} LOGIN PASSWORD 'qwpass' IN ROLE {group}"),
        format!("GRANT CONNECT ON DATABASE \"{db_name}\" TO {member}"),
    ] {
        admin.execute_query(&sql).await.unwrap();
    }

    let ro_db = Database::connect(&url_as(&url, &ro)).await.unwrap();
    let ro_check = ro_db.check_role_privileges().await;
    let member_db = Database::connect(&url_as(&url, &member)).await.unwrap();
    let member_check = member_db.check_role_privileges().await;

    // PostgreSQL 15+ no longer lets everyone CREATE in public; the test
    // image is 16. A role with SELECT only must be quiet there.
    let ro_ok = ro_check == RoleCheck::ReadOnly;
    let member_msg = reasons(&member_check);

    drop(ro_db);
    drop(member_db);
    for sql in &cleanup {
        admin.execute_query(sql).await.unwrap();
    }
    admin
        .execute_query(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();

    assert!(ro_ok, "read-only role got a warning: {ro_check:?}");
    // The write comes only through role membership: still found.
    assert!(member_msg.contains("INSERT"), "{member_msg}");
    assert!(member_msg.contains(&table), "{member_msg}");
    assert!(!member_msg.contains("qwpass"), "{member_msg}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn role_check_is_not_applicable_on_mysql() {
    let url = match std::env::var("QW_TEST_MYSQL_URL") {
        Ok(u) if !u.is_empty() => u,
        _ => {
            if std::env::var("QW_REQUIRE_DB").as_deref() == Ok("1") {
                panic!("QW_TEST_MYSQL_URL is not set but QW_REQUIRE_DB=1");
            }
            println!("skipping: QW_TEST_MYSQL_URL is not set");
            return;
        }
    };
    let db = Database::connect(&url).await.unwrap();
    assert_eq!(db.check_role_privileges().await, RoleCheck::NotApplicable);
}

/// A column-level grant and BYPASSRLS: the first can write, the second only
/// reads wider and must stay quiet.
///
/// Needs PostgreSQL 15 or newer: the BYPASSRLS role must have no CREATE on
/// `public`, which PostgreSQL 14 and older grant to PUBLIC. CI uses
/// `postgres:16` from compose.yaml.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_warns_for_a_column_grant_and_ignores_bypassrls() {
    let Some(url) = postgres_url().await else {
        return;
    };
    let _role_lock = RoleLock::acquire(&url).await;
    let admin = Database::connect(&url).await.unwrap();
    let pid = std::process::id();
    let col = format!("qw_col_role_{pid}");
    let byp = format!("qw_byp_role_{pid}");
    let table = format!("qw_col_tbl_{pid}");
    for role in [&col, &byp] {
        let exists = admin
            .execute_query(&format!("SELECT 1 FROM pg_roles WHERE rolname = '{role}'"))
            .await
            .unwrap();
        if !exists.rows.is_empty() {
            admin
                .execute_query(&format!("DROP OWNED BY {role}"))
                .await
                .unwrap();
            admin
                .execute_query(&format!("DROP ROLE {role}"))
                .await
                .unwrap();
        }
    }
    admin
        .execute_query(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    admin
        .execute_query(&format!("CREATE TABLE {table} (id INT, note TEXT)"))
        .await
        .unwrap();
    let db_name = admin
        .execute_query("SELECT current_database()::text")
        .await
        .unwrap()
        .rows[0][0]
        .clone();
    for sql in [
        format!("CREATE ROLE {col} LOGIN PASSWORD 'qwpass'"),
        format!("GRANT CONNECT ON DATABASE \"{db_name}\" TO {col}"),
        format!("GRANT USAGE ON SCHEMA public TO {col}"),
        format!("GRANT SELECT ON {table} TO {col}"),
        format!("GRANT UPDATE (note) ON {table} TO {col}"),
        format!("CREATE ROLE {byp} LOGIN BYPASSRLS PASSWORD 'qwpass'"),
        format!("GRANT CONNECT ON DATABASE \"{db_name}\" TO {byp}"),
        format!("GRANT USAGE ON SCHEMA public TO {byp}"),
        format!("GRANT SELECT ON {table} TO {byp}"),
    ] {
        admin.execute_query(&sql).await.unwrap();
    }

    let col_db = Database::connect(&url_as(&url, &col)).await.unwrap();
    let col_check = col_db.check_role_privileges().await;
    let byp_db = Database::connect(&url_as(&url, &byp)).await.unwrap();
    let byp_check = byp_db.check_role_privileges().await;

    drop(col_db);
    drop(byp_db);
    for role in [&col, &byp] {
        admin
            .execute_query(&format!("DROP OWNED BY {role}"))
            .await
            .unwrap();
        admin
            .execute_query(&format!("DROP ROLE IF EXISTS {role}"))
            .await
            .unwrap();
    }
    admin
        .execute_query(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();

    let msg = reasons(&col_check);
    assert!(msg.contains("UPDATE") && msg.contains(&table), "{msg}");
    assert_eq!(
        byp_check,
        RoleCheck::ReadOnly,
        "BYPASSRLS with SELECT only must stay quiet"
    );
}
