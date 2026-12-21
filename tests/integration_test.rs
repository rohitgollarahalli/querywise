//! Integration tests for querywise using in-memory SQLite.
//!
//! These tests exercise the core database layer without requiring
//! external database servers, making them fast and CI-friendly.

use querywise::gate::Gate;
/// The raw database methods are crate-private; tests run SQL through `Gate`
/// (read-only mode off unless a test turns it on), like the app does.
trait Raw {
    async fn execute_query(&self, sql: &str) -> anyhow::Result<querywise::db::QueryResult>;
    async fn introspect(&self) -> anyhow::Result<querywise::db::SchemaInfo>;
}

impl Raw for Gate {
    async fn execute_query(&self, sql: &str) -> anyhow::Result<querywise::db::QueryResult> {
        self.query(sql, "test").await
    }
    async fn introspect(&self) -> anyhow::Result<querywise::db::SchemaInfo> {
        self.schema().await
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

/// Helper: connect to a fresh in-memory SQLite database and create a
/// sample schema for testing.
async fn setup_test_db() -> Gate {
    let db = Db::connect("sqlite::memory:")
        .await
        .expect("failed to connect to in-memory SQLite");

    db.execute_query(
        "CREATE TABLE users (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        email TEXT NOT NULL UNIQUE,
        age INTEGER,
        created_at DATETIME DEFAULT CURRENT_TIMESTAMP
    )",
    )
    .await
    .expect("failed to create users table");

    db.execute_query(
        "CREATE TABLE posts (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER NOT NULL,
        title TEXT NOT NULL,
        body TEXT,
        published BOOLEAN DEFAULT 0,
        FOREIGN KEY (user_id) REFERENCES users(id)
    )",
    )
    .await
    .expect("failed to create posts table");

    db.execute_query(
        "INSERT INTO users (name, email, age) VALUES
        ('Alice', 'alice@example.com', 30),
        ('Bob', 'bob@example.com', 25),
        ('Charlie', 'charlie@example.com', 35)
    ",
    )
    .await
    .expect("failed to seed users");

    db.execute_query(
        "INSERT INTO posts (user_id, title, body, published) VALUES
        (1, 'Hello World', 'First post content', 1),
        (1, 'Rust Tips', 'Advanced Rust patterns', 1),
        (2, 'Draft Post', 'Work in progress', 0)
    ",
    )
    .await
    .expect("failed to seed posts");

    db
}

#[tokio::test]
async fn test_connect_in_memory_sqlite() {
    let db = Db::connect("sqlite::memory:").await;
    assert!(db.is_ok(), "should connect to in-memory SQLite");
}

#[tokio::test]
async fn test_schema_introspection() {
    let db = setup_test_db().await;
    let schema = db.introspect().await.expect("failed to get schema");

    assert!(
        schema.tables.len() >= 2,
        "should find at least users and posts tables"
    );

    let users_table = schema.tables.iter().find(|t| t.name == "users");
    assert!(users_table.is_some(), "should find users table");

    let users = users_table.unwrap();
    assert!(
        users.columns.len() >= 4,
        "users should have at least 4 columns"
    );

    let name_col = users.columns.iter().find(|c| c.name == "name");
    assert!(name_col.is_some(), "should find name column");
}

#[tokio::test]
async fn test_select_query() {
    let db = setup_test_db().await;
    let result = db
        .execute_query("SELECT * FROM users ORDER BY name")
        .await
        .expect("query failed");

    assert_eq!(result.columns.len(), 5, "should return 5 columns");
    assert_eq!(result.rows.len(), 3, "should return 3 rows");
    assert_eq!(result.rows[0][1], "Alice", "first row should be Alice");
    // created_at is a DATETIME column filled by its default.
    assert_eq!(result.rows[0][4].len(), 19, "{:?}", result.rows[0][4]);
}

#[tokio::test]
async fn test_query_with_where_clause() {
    let db = setup_test_db().await;
    let result = db
        .execute_query("SELECT name FROM users WHERE age > 28 ORDER BY name")
        .await
        .expect("query failed");

    assert_eq!(result.rows.len(), 2, "should return Alice and Charlie");
    assert_eq!(result.rows[0][0], "Alice");
    assert_eq!(result.rows[1][0], "Charlie");
}

#[tokio::test]
async fn test_join_query() {
    let db = setup_test_db().await;
    let result = db.execute_query(
        "SELECT u.name, p.title FROM users u JOIN posts p ON u.id = p.user_id WHERE p.published = 1 ORDER BY p.title"
    ).await.expect("join query failed");

    assert_eq!(result.rows.len(), 2, "should return 2 published posts");
}

#[tokio::test]
async fn test_aggregate_query() {
    let db = setup_test_db().await;
    let result = db
        .execute_query("SELECT COUNT(*) as total FROM users")
        .await
        .expect("aggregate query failed");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0][0], "3", "should count 3 users");
}

#[tokio::test]
async fn test_insert_and_verify() {
    let db = setup_test_db().await;

    db.execute_query(
        "INSERT INTO users (name, email, age) VALUES ('Dave', 'dave@example.com', 28)",
    )
    .await
    .expect("insert failed");

    let result = db
        .execute_query("SELECT COUNT(*) FROM users")
        .await
        .expect("count query failed");
    assert_eq!(result.rows[0][0], "4", "should now have 4 users");
}

#[tokio::test]
async fn test_update_query() {
    let db = setup_test_db().await;

    db.execute_query("UPDATE users SET age = 31 WHERE name = 'Alice'")
        .await
        .expect("update failed");

    let result = db
        .execute_query("SELECT age FROM users WHERE name = 'Alice'")
        .await
        .expect("select failed");
    assert_eq!(result.rows[0][0], "31");
}

#[tokio::test]
async fn test_invalid_sql_returns_error() {
    let db = setup_test_db().await;
    let result = db.execute_query("SELECT * FROM nonexistent_table").await;
    assert!(result.is_err(), "should error on nonexistent table");
}

#[tokio::test]
async fn test_empty_result_set() {
    let db = setup_test_db().await;
    let result = db
        .execute_query("SELECT * FROM users WHERE age > 1000")
        .await
        .expect("query should succeed");
    assert_eq!(result.rows.len(), 0, "should return empty result set");
}

#[tokio::test]
async fn test_execution_time_does_not_exceed_wall_clock_upper_bound_only() {
    let db = setup_test_db().await;
    // Only an upper bound: a too-small reported time cannot be detected here.
    // A recursive CTE gives the query some real work to time.
    let start = std::time::Instant::now();
    let result = db
        .execute_query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200000) \
             SELECT COUNT(*) FROM n",
        )
        .await
        .expect("query failed");
    let wall_ms = start.elapsed().as_millis() as u64;
    assert!(
        result.execution_time_ms <= wall_ms,
        "reported {} ms but the call took {} ms",
        result.execution_time_ms,
        wall_ms
    );
}

const TYPED_TABLE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, d DATE, tm TIME, \
     dt DATETIME, ts TIMESTAMP, flag BOOLEAN, price DECIMAL(10,2))";
const TYPED_ROW: &str = "INSERT INTO t VALUES (1, '2026-01-01', '12:30:00', \
     '2026-01-01 00:00:00', '2026-01-02 03:04:05', 1, 1.5)";

fn expected_typed_row() -> Vec<String> {
    [
        "1",
        "2026-01-01",
        "12:30:00",
        "2026-01-01 00:00:00",
        "2026-01-02 03:04:05",
        "1",
        "1.5",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[tokio::test]
async fn test_select_star_date_time_bool_columns() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    db.execute_query(TYPED_TABLE).await.unwrap();
    db.execute_query(TYPED_ROW).await.unwrap();
    for read_only in [false, true, false] {
        db.set_read_only(read_only);
        let r = db
            .execute_query("SELECT * FROM t")
            .await
            .unwrap_or_else(|e| panic!("read_only={read_only}: {e}"));
        assert_eq!(r.columns, ["id", "d", "tm", "dt", "ts", "flag", "price"]);
        assert_eq!(r.rows, vec![expected_typed_row()], "read_only={read_only}");
    }
}

#[tokio::test]
async fn test_select_star_typed_columns_on_file_database() {
    let path = std::env::temp_dir().join(format!("qw-typed-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let db = Db::connect(&format!("sqlite:{}?mode=rwc", path.display()))
        .await
        .unwrap();
    db.execute_query(TYPED_TABLE).await.unwrap();
    db.execute_query(TYPED_ROW).await.unwrap();
    for read_only in [true, false] {
        db.set_read_only(read_only);
        let r = db.execute_query("SELECT * FROM t").await.unwrap();
        assert_eq!(r.rows, vec![expected_typed_row()]);
    }
    drop(db);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn test_null_in_datetime_column_shows_null() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    db.execute_query("CREATE TABLE t (id INTEGER, dt DATETIME, flag BOOLEAN)")
        .await
        .unwrap();
    db.execute_query("INSERT INTO t VALUES (1, NULL, NULL)")
        .await
        .unwrap();
    let r = db.execute_query("SELECT * FROM t").await.unwrap();
    assert_eq!(r.rows, vec![vec!["1", "NULL", "NULL"]]);
}

#[tokio::test]
async fn test_select_star_empty_table_with_typed_columns() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    db.execute_query(TYPED_TABLE).await.unwrap();
    for read_only in [false, true] {
        db.set_read_only(read_only);
        let r = db.execute_query("SELECT * FROM t").await.unwrap();
        assert!(r.rows.is_empty());
    }
}

#[tokio::test]
async fn test_in_memory_create_select_star_and_introspect() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    db.execute_query("CREATE TABLE ev (id INTEGER PRIMARY KEY, at DATETIME, ok BOOLEAN)")
        .await
        .unwrap();
    db.execute_query("INSERT INTO ev VALUES (1, '2026-03-04 05:06:07', 0)")
        .await
        .unwrap();
    let r = db.execute_query("SELECT * FROM ev").await.unwrap();
    assert_eq!(r.rows, vec![vec!["1", "2026-03-04 05:06:07", "0"]]);
    let schema = db.introspect().await.unwrap();
    let t = schema.tables.iter().find(|t| t.name == "ev").unwrap();
    // The schema read never counts rows; SQLite has no planner estimate.
    assert_eq!(t.row_count, None);
    let types: Vec<_> = t.columns.iter().map(|c| c.data_type.as_str()).collect();
    assert_eq!(types, ["INTEGER", "DATETIME", "BOOLEAN"]);
}

#[tokio::test]
async fn test_sqlite_storage_classes_render_as_stored() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let r = db
        .execute_query("SELECT NULL, 7, 2.5, 'x', X'00ff'")
        .await
        .unwrap();
    assert_eq!(r.rows, vec![vec!["NULL", "7", "2.5", "x", "<binary>"]]);
}

#[tokio::test]
async fn test_value_shown_by_what_is_stored_not_declared_type() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    db.execute_query("CREATE TABLE t (d DATE, flag BOOLEAN, dt DATETIME)")
        .await
        .unwrap();
    db.execute_query("INSERT INTO t VALUES (20260101, 'yes', 1.5)")
        .await
        .unwrap();
    let r = db.execute_query("SELECT * FROM t").await.unwrap();
    assert_eq!(r.rows, vec![vec!["20260101", "yes", "1.5"]]);
}

#[tokio::test]
async fn test_introspect_handles_hostile_names_and_lists_views() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    for sql in [
        r#"CREATE TABLE "we""ird" (a INTEGER, b TEXT)"#,
        r#"CREATE TABLE "x'; DROP TABLE keep; --" (a INTEGER)"#,
        "CREATE TABLE keep (a INTEGER, b INTEGER, PRIMARY KEY (a, b))",
        "CREATE VIEW keep_v AS SELECT a FROM keep",
    ] {
        db.execute_query(sql).await.unwrap();
    }
    let schema = db.introspect().await.unwrap();
    let names: Vec<_> = schema.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        ["keep", "keep_v", "we\"ird", "x'; DROP TABLE keep; --"]
    );
    let keep = &schema.tables[0];
    assert!(keep.columns.iter().all(|c| c.is_primary_key));
    assert!(db.execute_query("SELECT * FROM keep").await.is_ok());
}
