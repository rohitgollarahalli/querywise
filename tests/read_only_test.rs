//! Read-only mode against a real SQLite file: the SQL policy and the
//! database-level `PRAGMA query_only` layer must both hold.

use querywise::gate::Gate;
/// The raw database methods are crate-private; tests run SQL through `Gate`
/// (read-only mode off unless a test turns it on), like the app does.
trait Raw {
    async fn execute_query(&self, sql: &str) -> anyhow::Result<querywise::db::QueryResult>;
}

impl Raw for Gate {
    async fn execute_query(&self, sql: &str) -> anyhow::Result<querywise::db::QueryResult> {
        self.query(sql, "test").await
    }
}

struct Db;

impl Db {
    async fn connect(url: &str) -> anyhow::Result<Gate> {
        let gate = Gate::new(querywise::db::Database::connect(url).await?, None);
        gate.set_read_only(false);
        Ok(gate)
    }
}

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

async fn seeded(tmp: &TempDb) -> Gate {
    let db = Db::connect(&tmp.url()).await.unwrap();
    db.execute_query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
        .await
        .unwrap();
    db.execute_query("INSERT INTO t (name) VALUES ('a'), ('b')")
        .await
        .unwrap();
    db
}

async fn count(db: &Gate) -> String {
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
async fn sqlite_quote_and_comment_rules_cannot_hide_a_second_statement() {
    // #59: cases where SQLite reads quotes or comments differently from
    // Postgres. The parser cases in `src/policy.rs` say how SQLite reads each.
    let tmp = TempDb::new("dialect");
    let db = seeded(&tmp).await;
    db.set_read_only(true);

    let mut blocked = vec![
        // Differential: each comment ends at its own `*/`, then DROP runs.
        "SELECT 1 /* x */ /* y */; DROP TABLE t".to_string(),
        // Differential: comments do not nest, so DROP runs.
        "SELECT 1 /* a /* b */ ; DROP TABLE t; */".to_string(),
        "SELECT 1 /* /* */ ; DROP TABLE t; /* */".to_string(),
    ];
    // Differential: a second statement follows the `;` whatever SQLite makes
    // of the character.
    for sep in ['\u{A0}', '\u{2028}', '\u{FEFF}', '\u{0}'] {
        blocked.push(format!("SELECT 1;{sep}DROP TABLE t"));
    }
    for sql in &blocked {
        let err = db.execute_query(sql).await.unwrap_err();
        assert!(
            err.downcast_ref::<querywise::policy::PolicyError>()
                .is_some(),
            "{sql:?}: {err:#}"
        );
        assert_eq!(count(&db).await, "2", "after {sql:?}");
    }

    // Differential: `-- ` starts a comment to the end of the line.
    let r = db
        .execute_query("SELECT 1 -- x; DROP TABLE t")
        .await
        .unwrap();
    assert_eq!(r.rows, [["1"]]);
    // Differential: a doubled backtick is an escaped backtick, so SQLite looks
    // for one column with the whole text as its name.
    let err = db
        .execute_query("SELECT `x``; DROP TABLE t; --`")
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("no such column: x`; DROP TABLE t; --"),
        "{err:#}"
    );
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
        let err = db.execute_query(sql).await.unwrap_err();
        assert!(
            err.downcast_ref::<querywise::policy::PolicyError>()
                .is_some(),
            "{sql}: {err:#}"
        );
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
async fn comment_and_case_tricks_cannot_hide_a_write_in_read_only_mode() {
    // Issue #26 starting list: "comment and case tricks". A leading comment
    // or mixed-case keywords must not smuggle a write past the SQL policy
    // layer. (The database layer has its own test in `src/db/connection.rs`.)
    let tmp = TempDb::new("tricks");
    let db = seeded(&tmp).await;
    db.set_read_only(true);

    for sql in [
        "/* harmless */ DeLeTe FrOm t",
        "-- harmless\nUpDaTe t SeT name = 'x'",
        "/* multi\nline */ INSERT INTO t (name) VALUES ('x')",
        "WITH d AS (/* c */ UPDATE t SET name = 'x' RETURNING *) SELECT * FROM d",
        "RePlAcE INTO t (id, name) VALUES (1, 'x')",
    ] {
        let err = db.execute_query(sql).await.unwrap_err();
        assert!(
            err.downcast_ref::<querywise::policy::PolicyError>()
                .is_some(),
            "{sql}: {err:#}"
        );
    }
    assert_eq!(count(&db).await, "2");
}

#[tokio::test]
async fn transaction_control_is_refused_in_read_only_mode() {
    // Issue #58. Sources are in `blocks_transaction_control` in src/policy.rs.
    let tmp = TempDb::new("txn");
    let db = seeded(&tmp).await;
    db.set_read_only(true);

    for sql in [
        "COMMIT",
        "END",
        "ROLLBACK",
        "BEGIN IMMEDIATE",
        "SAVEPOINT s",
        "RELEASE s",
    ] {
        let err = db.execute_query(sql).await.unwrap_err();
        assert!(
            err.downcast_ref::<querywise::policy::PolicyError>()
                .is_some(),
            "{sql}: {err:#}"
        );
    }
    assert_eq!(count(&db).await, "2");
}
