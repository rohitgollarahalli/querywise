//! Column masking through the gate, on SQLite. Every test hunts for the
//! canary `bob@x.com`: it must not appear in anything that leaves the gate.

use querywise::audit::AuditLog;
use querywise::config::AppConfig;
use querywise::db::{Database, QueryError};
use querywise::gate::Gate;
use std::path::PathBuf;

const CANARY: &str = "bob@x.com";

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "qw-mask-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn p(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const RULES: &str = "[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\n\
                     [[mask]]\ntable = \"users\"\ncolumns = [\"ssn\"]\nmode = \"hash\"\n";

async fn gate(dir: &Dir, rules: &str, audit: bool) -> Gate {
    let url = format!("sqlite:{}?mode=rwc", dir.p("x.db").display());
    // Seed through a gate with no audit log: the setup SQL holds the canary.
    let db = Database::connect(&url).await.unwrap();
    let g = Gate::new(db, None);
    g.set_read_only(false);
    g.query(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, email TEXT, ssn TEXT)",
        "setup",
    )
    .await
    .unwrap();
    g.query(
        &format!("INSERT INTO users (name, email, ssn) VALUES ('Bob', '{CANARY}', '123-45-6789'), ('Ann', 'ann@x.com', '123-45-6789')"),
        "setup",
    )
    .await
    .unwrap();
    drop(g);
    let db = Database::connect(&url).await.unwrap();
    let log = audit.then(|| AuditLog::new(dir.p("audit.jsonl")));
    let mut g = Gate::new(db, log);
    let cfg: AppConfig = toml::from_str(rules).unwrap();
    g.set_masks(cfg.resolved_masks().unwrap());
    g.set_mask_key_path(dir.p("mask.key"));
    g
}

fn flat(r: &querywise::db::QueryResult) -> String {
    format!("{:?}{:?}", r.columns, r.rows)
}

#[tokio::test]
async fn gate_masks_select_star() {
    let d = Dir::new("star");
    let g = gate(&d, RULES, false).await;
    g.schema().await.unwrap();
    let r = g
        .query("SELECT * FROM users ORDER BY id", "t")
        .await
        .unwrap();
    assert!(!flat(&r).contains(CANARY), "{r:?}");
    assert_eq!(r.rows[0][1], "Bob");
    assert_eq!(r.rows[0][2], "***");
    assert!(r.rows[0][3].starts_with("h:"), "{}", r.rows[0][3]);
    // Equal values hash equal.
    assert_eq!(r.rows[0][3], r.rows[1][3]);
    assert_eq!(
        r.masked_columns,
        vec!["email".to_string(), "ssn".to_string()]
    );
    // The aliased and computed forms too.
    let r = g
        .query(
            "SELECT email AS e, lower(email) AS l, upper(ssn) AS s FROM users",
            "t",
        )
        .await
        .unwrap();
    assert!(!flat(&r).contains(CANARY));
    assert!(
        r.rows.iter().all(|row| row.iter().all(|c| c == "***")),
        "{r:?}"
    );
}

#[tokio::test]
async fn gate_masks_everything_before_the_schema_is_read() {
    let d = Dir::new("noschema");
    let g = gate(&d, RULES, false).await;
    let r = g.query("SELECT id, name FROM users", "t").await.unwrap();
    assert!(
        r.rows.iter().all(|row| row.iter().all(|c| c == "***")),
        "{r:?}"
    );
}

#[tokio::test]
async fn gate_with_no_rules_masks_nothing() {
    let d = Dir::new("norules");
    let g = gate(&d, "", false).await;
    g.schema().await.unwrap();
    let r = g.query("SELECT email FROM users", "t").await.unwrap();
    assert!(flat(&r).contains(CANARY));
    assert!(r.masked_columns.is_empty());
}

#[tokio::test]
async fn gate_refuses_filtering_on_a_masked_column() {
    let d = Dir::new("filter");
    let g = gate(&d, RULES, true).await;
    g.schema().await.unwrap();
    let e = g
        .query("SELECT id FROM users WHERE email LIKE 'b%'", "t")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("masked"), "{e}");
    assert!(e.downcast_ref::<QueryError>().is_some(), "{e}");
    let log = std::fs::read_to_string(d.p("audit.jsonl")).unwrap();
    let last: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(last["decision"], "blocked");
    // mask_filters = "allow" lets it through, still masked.
    let d2 = Dir::new("filter-allow");
    let g = gate(&d2, &format!("mask_filters = \"allow\"\n{RULES}"), false).await;
    g.schema().await.unwrap();
    let r = g
        .query("SELECT id, email FROM users WHERE email LIKE 'b%'", "t")
        .await
        .unwrap();
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][1], "***");
}

#[tokio::test]
async fn error_text_is_scrubbed_when_the_query_reads_masked_columns() {
    let d = Dir::new("err");
    let g = gate(&d, RULES, true).await;
    g.schema().await.unwrap();
    let e = g
        .query("SELECT email, nope_col FROM users", "t")
        .await
        .unwrap_err();
    let text = e.to_string();
    assert!(text.contains("detail hidden"), "{text}");
    assert!(!text.contains("nope_col"), "{text}");
    // A query that reads nothing masked keeps its error text.
    let e = g
        .query("SELECT abs(-9223372036854775808)", "t")
        .await
        .unwrap_err();
    assert!(!e.to_string().contains("detail hidden"), "{e}");
    // The audit log has the scrubbed text too.
    let log = std::fs::read_to_string(d.p("audit.jsonl")).unwrap();
    assert!(
        !log.contains("nope_col") || log.contains("SELECT email, nope_col"),
        "{log}"
    );
    let errs: Vec<serde_json::Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|v: &serde_json::Value| v["decision"] == "error")
        .collect();
    assert!(errs.iter().any(|v| v["reason"]
        .as_str()
        .is_some_and(|r| r.contains("detail hidden"))));
}

#[tokio::test]
async fn audit_has_no_values() {
    let d = Dir::new("audit");
    let g = gate(&d, RULES, true).await;
    g.schema().await.unwrap();
    for sql in [
        "SELECT * FROM users",
        "SELECT email FROM users",
        "SELECT count(*) FROM users",
        "SELECT id FROM users WHERE email = 'x'",
        "SELECT nope FROM users",
    ] {
        let _ = g.query(sql, "t").await;
    }
    let log = std::fs::read_to_string(d.p("audit.jsonl")).unwrap();
    assert!(!log.contains(CANARY), "{log}");
    assert!(!log.contains("123-45-6789"), "{log}");
    let masked: Vec<serde_json::Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|v: &serde_json::Value| v["masked_columns"].as_u64().unwrap_or(0) > 0)
        .collect();
    assert!(!masked.is_empty(), "{log}");
}

#[tokio::test]
async fn unmask_exists_only_after_the_interactive_opt_in() {
    let d = Dir::new("unmask");
    let mut g = gate(&d, RULES, true).await;
    g.schema().await.unwrap();
    assert!(g.set_masks_off(true, "tui").is_err());
    assert!(!g.masks_off());
    let r = g.query("SELECT email FROM users", "t").await.unwrap();
    assert_eq!(r.rows[0][0], "***");
    g.allow_unmask();
    g.set_masks_off(true, "tui").unwrap();
    assert!(g.masks_off());
    let r = g
        .query("SELECT email FROM users ORDER BY id", "t")
        .await
        .unwrap();
    assert_eq!(r.rows[0][0], CANARY);
    // Errors stay scrubbed: they are what the AI would be sent.
    let e = g
        .query("SELECT email, nope FROM users", "t")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("detail hidden"), "{e}");
    g.set_masks_off(false, "tui").unwrap();
    let r = g.query("SELECT email FROM users", "t").await.unwrap();
    assert_eq!(r.rows[0][0], "***");
    // The toggle is in the audit log.
    let log = std::fs::read_to_string(d.p("audit.jsonl")).unwrap();
    assert!(log.contains("masks turned off"), "{log}");
    assert!(log.contains("masks turned on"), "{log}");
}

#[tokio::test]
async fn stale_schema_masks_all() {
    let d = Dir::new("stale");
    let g = gate(&d, RULES, false).await;
    g.schema().await.unwrap();
    g.set_read_only(false);
    g.query("ALTER TABLE users ADD COLUMN extra TEXT", "t")
        .await
        .unwrap();
    g.set_read_only(true);
    let r = g.query("SELECT * FROM users", "t").await.unwrap();
    assert!(!flat(&r).contains(CANARY));
    assert!(
        r.rows.iter().all(|row| row.iter().all(|c| c == "***")),
        "{r:?}"
    );
}

#[tokio::test]
async fn schema_marks_masked_columns_and_ddl_has_no_values() {
    let d = Dir::new("ddl");
    let g = gate(&d, RULES, false).await;
    let s = g.schema().await.unwrap();
    let users = s.tables.iter().find(|t| t.name == "users").unwrap();
    let masked: Vec<_> = users
        .columns
        .iter()
        .filter(|c| c.masked)
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(masked, ["email", "ssn"]);
    let ddl = s.to_ddl();
    assert!(ddl.contains("-- masked"), "{ddl}");
    assert!(!ddl.contains(CANARY) && !ddl.contains("Bob"), "{ddl}");
}

#[tokio::test]
async fn deep_input_through_the_gate_neither_crashes_nor_leaks() {
    let d = Dir::new("deep");
    let g = gate(&d, RULES, false).await;
    g.schema().await.unwrap();
    // With safe mode off the policy does not parse first, so the masking
    // analysis sees the statement as typed.
    for safe in [true, false] {
        g.set_read_only(safe);
        let long = vec!["email"; 1200].join(" || ");
        let mut nested = String::from("email");
        for _ in 0..300 {
            nested = format!("(SELECT {nested} FROM users)");
        }
        for sql in [
            format!("SELECT {long} FROM users"),
            format!("SELECT {nested}"),
            format!(
                "SELECT {}email{} FROM users",
                "(".repeat(300),
                ")".repeat(300)
            ),
        ] {
            match g.query(&sql, "t").await {
                Ok(r) => assert!(!flat(&r).contains(CANARY)),
                Err(e) => assert!(!e.to_string().contains(CANARY)),
            }
        }
    }
}

#[tokio::test]
async fn hash_key_is_kept_between_gates() {
    let d = Dir::new("key");
    let g = gate(&d, RULES, false).await;
    g.schema().await.unwrap();
    let a = g
        .query("SELECT ssn FROM users LIMIT 1", "t")
        .await
        .unwrap()
        .rows[0][0]
        .clone();
    let mut g2 = Gate::new(
        Database::connect(&format!("sqlite:{}", d.p("x.db").display()))
            .await
            .unwrap(),
        None,
    );
    let cfg: AppConfig = toml::from_str(RULES).unwrap();
    g2.set_masks(cfg.resolved_masks().unwrap());
    g2.set_mask_key_path(d.p("mask.key"));
    g2.schema().await.unwrap();
    let b = g2
        .query("SELECT ssn FROM users LIMIT 1", "t")
        .await
        .unwrap()
        .rows[0][0]
        .clone();
    assert!(a.starts_with("h:"));
    assert_eq!(a, b);
}

/// Real SQLite, `mask_filters = "allow"` so nothing is refused for filtering:
/// every one of these must come back without the canary. A leak here means
/// the analysis called a column clear that the database filled with a value.
#[tokio::test]
async fn bypass_attempts_on_sqlite_never_show_the_canary() {
    let d = Dir::new("bypass");
    let g = gate(&d, &format!("mask_filters = \"allow\"\n{RULES}"), true).await;
    g.schema().await.unwrap();
    let queries = [
        "SELECT email FROM users",
        "SELECT email AS e FROM users",
        "SELECT u.email FROM users u",
        "SELECT * FROM users",
        "SELECT users.* FROM users",
        "SELECT lower(email) FROM users",
        "SELECT email || '' FROM users",
        "SELECT substr(email, 1, 3), substr(email, 4) FROM users",
        "SELECT CASE WHEN 1 THEN email END FROM users",
        "SELECT (SELECT email FROM users WHERE id = 1)",
        "SELECT max(email), min(email), group_concat(email) FROM users",
        "SELECT json_object('e', email) FROM users",
        "SELECT json_group_array(email) FROM users",
        "SELECT * FROM (SELECT * FROM users)",
        "SELECT * FROM (SELECT email AS q FROM users) AS s",
        "WITH c AS (SELECT * FROM users) SELECT * FROM c",
        "WITH c(a, b, c2, d) AS (SELECT * FROM users) SELECT * FROM c",
        "WITH c(a, b, c2, d) AS (SELECT * FROM users) SELECT c2 FROM c",
        "WITH RECURSIVE r(n, v) AS (SELECT 1, 'a' UNION ALL SELECT n + 1, (SELECT email FROM users WHERE id = 1) FROM r WHERE n < 2) SELECT * FROM r",
        "SELECT email FROM users UNION SELECT 1",
        "SELECT 1 UNION SELECT email FROM users",
        "SELECT 'x' AS email, email AS id FROM users",
        "SELECT \"email\" FROM users",
        "SELECT [email] FROM users",
        "SELECT `email` FROM users",
        "SELECT EMAIL FROM USERS",
        "SELECT main.users.email FROM main.users",
        "SELECT u.* FROM users u JOIN users v ON u.id = v.id",
        "SELECT * FROM users JOIN users v USING (id)",
        "SELECT * FROM users NATURAL JOIN users v",
        "SELECT * FROM users, users v",
        "SELECT x.* FROM users, (SELECT email AS x FROM users) x",
        "SELECT coalesce(email, 'n'), nullif(email, 'x'), iif(1, email, 0) FROM users",
        "SELECT email FROM users ORDER BY email",
        "SELECT hex(email), typeof(email), printf('%s', email), replace(email, '@', '!') FROM users",
        "SELECT rowid, * FROM users",
        "SELECT * FROM users WHERE id IN (SELECT id FROM users)",
        "SELECT (users.email) FROM users",
        "SELECT first_value(email) OVER (ORDER BY id) FROM users",
        "SELECT row_number() OVER (ORDER BY email), email FROM users",
        "SELECT * FROM users u1 CROSS JOIN (SELECT email AS e FROM users) x",
        "SELECT t.a FROM users AS t(a, b, c, d)",
        "SELECT t.c FROM users AS t(a, b, c, d)",
        "VALUES ((SELECT email FROM users LIMIT 1))",
        "SELECT * FROM users LIMIT 1 OFFSET 0",
        "SELECT sql FROM sqlite_master",
        "SELECT * FROM pragma_table_info('users')",
        "SELECT count(*), count(email) FROM users",
        "SELECT email, count(*) FROM users GROUP BY email",
        "SELECT DISTINCT email FROM users",
        "SELECT unknown_function(email) FROM users",
        "SELECT my_udf(id) FROM users",
        "SELECT email FROM nope_table",
        "SELECT * FROM users; SELECT email FROM users",
        "SELECT \"nope\" FROM users",
    ];
    let mut ran = 0;
    for safe in [true, false] {
        g.set_read_only(safe);
        for sql in queries {
            match g.query(sql, "t").await {
                Ok(r) => {
                    ran += 1;
                    assert!(!flat(&r).contains(CANARY), "{sql}: {r:?}");
                }
                Err(e) => assert!(!e.to_string().contains(CANARY), "{sql}: {e}"),
            }
        }
    }
    assert!(
        ran > 60,
        "only {ran} queries ran; the SQL list needs fixing"
    );
    let log = std::fs::read_to_string(d.p("audit.jsonl")).unwrap();
    assert!(!log.contains(CANARY));
}

#[tokio::test]
async fn i7_rules_that_match_nothing_are_reported_after_the_schema_read() {
    let d = Dir::new("i7");
    let rules = "[[mask]]\ntable = \"user\"\ncolumns = [\"email\"]\n\
                 [[mask]]\ntable = \"users\"\ncolumns = [\"e-mail\", \"ssn\"]\n\
                 [[mask]]\nschema = \"other\"\ntable = \"users\"\ncolumns = [\"email\"]\n\
                 [[mask]]\ntable = \"USERS\"\ncolumns = [\"EM*\"]\n";
    let g = gate(&d, rules, false).await;
    // Nothing is known before the schema is read.
    assert!(g.mask_warnings().is_empty());
    g.schema().await.unwrap();
    let w = g.mask_warnings();
    assert_eq!(w.len(), 3, "{w:?}");
    assert!(
        w[0].contains("#1") && w[0].contains("table = \"user\""),
        "{w:?}"
    );
    assert!(w[1].contains("#2") && w[1].contains("\"e-mail\""), "{w:?}");
    assert!(
        w[2].contains("#3") && w[2].contains("schema = \"other\""),
        "{w:?}"
    );
    // Rules that all match: no warning.
    let d2 = Dir::new("i7-ok");
    let g = gate(&d2, RULES, false).await;
    g.schema().await.unwrap();
    assert!(g.mask_warnings().is_empty(), "{:?}", g.mask_warnings());
}
