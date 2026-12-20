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

use querywise::db::Database;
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
}
