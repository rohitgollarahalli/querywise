//! Read-only mode against real PostgreSQL and MySQL servers.
//!
//! These tests need a running server, so they skip (with a note) unless
//! `QW_TEST_POSTGRES_URL` / `QW_TEST_MYSQL_URL` is set. CI sets both in the
//! `db-integration` job. The database-layer check needs the `test-db-layer`
//! cargo feature, so run them with:
//!
//!     cargo test --test db_read_only_test --features test-db-layer

#![cfg(feature = "test-db-layer")]

use querywise::db::Database;

/// Creates a uniquely named table with two rows and drops it when done.
async fn with_table<F, Fut>(env_var: &str, tag: &str, body: F)
where
    F: FnOnce(Database, String, bool) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let url = match std::env::var(env_var) {
        Ok(u) if !u.is_empty() => u,
        _ => {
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
        assert!(db.execute_query(&sql).await.is_err(), "allowed: {sql}");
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
    assert!(db.execute_query(&cte).await.is_err(), "allowed: {cte}");
    assert_eq!(count(&db, &table).await, "2");

    // Layer 2: with the policy skipped, the database itself refuses the write.
    let res = db
        .execute_read_only_unchecked(&format!("DELETE FROM {table}"))
        .await;
    assert!(res.is_err(), "database accepted a write in read-only mode");
    assert_eq!(count(&db, &table).await, "2");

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
