//! Read-only mode against a real SQLite file: the SQL policy and the
//! database-level `PRAGMA query_only` layer must both hold.

use querywise::db::Database;
use std::path::PathBuf;

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "querywise-ro-{}-{}-{}.db",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        Self(path)
    }
    fn url(&self) -> String {
        format!("sqlite:{}?mode=rwc", self.0.display())
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn seeded(tmp: &TempDb) -> Database {
    let db = Database::connect(&tmp.url()).await.unwrap();
    db.execute_query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
        .await
        .unwrap();
    db.execute_query("INSERT INTO t (name) VALUES ('a'), ('b')")
        .await
        .unwrap();
    db
}

async fn count(db: &Database) -> String {
    db.execute_query("SELECT COUNT(*) FROM t")
        .await
        .unwrap()
        .rows[0][0]
        .clone()
}

#[tokio::test]
async fn second_statement_cannot_drop_a_table_in_read_only_mode() {
    let tmp = TempDb::new("second");
    let db = seeded(&tmp).await;
    db.set_read_only(true);

    let err = db
        .execute_query("SELECT 1; DROP TABLE t")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("one statement"), "{}", err);

    assert_eq!(count(&db).await, "2");
}

#[tokio::test]
async fn writes_are_refused_but_reads_work_in_read_only_mode() {
    let tmp = TempDb::new("writes");
    let db = seeded(&tmp).await;
    db.set_read_only(true);

    for sql in [
        "DELETE FROM t",
        "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
        "INSERT INTO t (name) VALUES ('x')",
        "PRAGMA writable_schema = ON",
        "ATTACH DATABASE ':memory:' AS x",
        "VACUUM INTO '/tmp/should-not-exist.db'",
    ] {
        assert!(db.execute_query(sql).await.is_err(), "{}", sql);
    }
    assert_eq!(count(&db).await, "2");
    assert_eq!(
        db.execute_query("SELECT name FROM t ORDER BY id")
            .await
            .unwrap()
            .row_count,
        2
    );
}

#[tokio::test]
async fn turning_read_only_off_allows_writes_again() {
    let tmp = TempDb::new("toggle");
    let db = seeded(&tmp).await;
    db.set_read_only(true);
    assert!(db.execute_query("DELETE FROM t").await.is_err());
    db.set_read_only(false);
    db.execute_query("DELETE FROM t").await.unwrap();
    assert_eq!(count(&db).await, "0");
}

#[tokio::test]
async fn database_layer_blocks_writes_even_if_the_policy_is_skipped() {
    let tmp = TempDb::new("layer2");
    let db = seeded(&tmp).await;
    // Bypasses the SQL policy on purpose: only PRAGMA query_only stands here.
    let err = db
        .execute_read_only_unchecked("DELETE FROM t")
        .await
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("readonly")
            || err.to_string().to_lowercase().contains("read-only")
            || err.to_string().to_lowercase().contains("read only"),
        "{}",
        err
    );
    assert_eq!(count(&db).await, "2");
    // The pragma must not stick to the pooled connection afterwards.
    db.execute_query("INSERT INTO t (name) VALUES ('c')")
        .await
        .unwrap();
    assert_eq!(count(&db).await, "3");
}
