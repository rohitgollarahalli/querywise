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
    // The aliased form too.
    let r = g.query("SELECT email AS e FROM users", "t").await.unwrap();
    assert!(r.rows.iter().all(|row| row[0] == "***"), "{r:?}");
    // Computed forms are refused by default (an expression can fail for some
    // values only); where filters are allowed they come back redacted.
    let computed = "SELECT email AS e, lower(email) AS l, upper(ssn) AS s FROM users";
    let e = g.query(computed, "t").await.unwrap_err();
    assert!(e.to_string().contains("masked"), "{e}");
    let d2 = Dir::new("star-allow");
    let g = gate(&d2, &format!("mask_filters = \"allow\"\n{RULES}"), false).await;
    g.schema().await.unwrap();
    let r = g.query(computed, "t").await.unwrap();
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

/// Turning masks off needs the audit note; turning them back on must work
/// even when the log cannot be written.
#[tokio::test]
async fn masks_back_on_even_if_the_audit_log_is_unwritable() {
    let d = Dir::new("unmask-audit");
    let mut g = gate(&d, RULES, true).await;
    g.schema().await.unwrap();
    g.allow_unmask();
    g.set_masks_off(true, "tui").unwrap();
    assert!(g.masks_off());
    // Break the log: make its path a directory.
    let p = d.p("audit.jsonl");
    std::fs::remove_file(&p).unwrap();
    std::fs::create_dir(&p).unwrap();
    assert!(g.set_masks_off(false, "tui").is_ok());
    assert!(!g.masks_off(), "masks must be back on");
    let r = g.query("SELECT email FROM users", "t").await;
    if let Ok(r) = r {
        assert_eq!(r.rows[0][0], "***");
    }
    // Off again is refused, and stays on.
    assert!(g.set_masks_off(true, "tui").is_err());
    assert!(!g.masks_off());
}

#[tokio::test]
async fn a_stale_schema_is_read_again_and_the_result_masked_by_the_new_one() {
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
    // The new column is seen, and the rules still apply to the old ones.
    assert_eq!(r.columns.len(), 5, "{r:?}");
    assert_eq!(r.rows[0][1], "Bob");
    assert_eq!(r.rows[0][2], "***");
    assert!(r.rows[0][3].starts_with("h:"), "{r:?}");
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

// ---------------------------------------------------------------------------
// Reproductions from the adversarial review of #93. The database is the one
// the review used: three users, and an `orders` table that no rule covers.

const EMAILS: [&str; 3] = ["bob@x.com", "alice@y.org", "carol@z.net"];
const BREAKER_RULES: &str = "[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\n";

async fn breaker_gate(dir: &Dir, allow: bool) -> Gate {
    let url = format!("sqlite:{}?mode=rwc", dir.p("x.db").display());
    let db = Database::connect(&url).await.unwrap();
    let g = Gate::new(db, None);
    g.set_read_only(false);
    for sql in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, email TEXT)",
        "INSERT INTO users VALUES (1, 'Bob', 'bob@x.com'), (2, 'Alice', 'alice@y.org'), (3, 'Carol', 'carol@z.net')",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, item TEXT)",
        "INSERT INTO orders VALUES (1, 'widget'), (2, 'bob@x.com')",
    ] {
        g.query(sql, "setup").await.unwrap();
    }
    drop(g);
    let db = Database::connect(&url).await.unwrap();
    let mut g = Gate::new(db, None);
    let rules = if allow {
        format!("mask_filters = \"allow\"\n{BREAKER_RULES}")
    } else {
        BREAKER_RULES.to_string()
    };
    let cfg: AppConfig = toml::from_str(&rules).unwrap();
    g.set_masks(cfg.resolved_masks().unwrap());
    g.set_mask_key_path(dir.p("mask.key"));
    g.schema().await.unwrap();
    g
}

/// The query must be refused for its use of a masked column, before it runs.
async fn assert_refused(g: &Gate, sql: &str) {
    match g.query(sql, "t").await {
        Ok(r) => panic!("should be refused: {sql}\n{r:?}"),
        Err(e) => assert!(
            matches!(
                e.downcast_ref::<QueryError>(),
                Some(QueryError::MaskedColumn(_))
            ),
            "{sql}: refused for another reason: {e}"
        ),
    }
}

/// With `mask_filters = "allow"` nothing is refused, so the masks alone must
/// hold: the query runs and no email shows.
async fn assert_runs_masked(g: &Gate, sql: &str) {
    let r = g
        .query(sql, "t")
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let text = flat(&r);
    for e in EMAILS {
        // `orders.item` holds bob@x.com in clear by design; these queries do
        // not read it.
        assert!(!text.contains(e), "{sql}: {text}");
    }
}

#[tokio::test]
async fn c1_opaque_inner_relation_does_not_hide_an_outer_masked_column() {
    let d = Dir::new("c1");
    let g = breaker_gate(&d, true).await;
    for sql in [
        "SELECT (SELECT e FROM sqlite_master LIMIT 1) AS x FROM (SELECT email AS e FROM users)",
        "SELECT (SELECT e FROM json_each('[1]')) AS x FROM (SELECT email AS e FROM users)",
        "SELECT (SELECT e FROM pragma_table_info('users') LIMIT 1) AS x FROM (SELECT email AS e FROM users)",
        "SELECT (SELECT e FROM sqlite_master m, json_each('[1]') j LIMIT 1) AS x FROM (SELECT email AS e FROM users)",
        "SELECT (SELECT (SELECT e FROM json_each('[1]')) FROM sqlite_master LIMIT 1) AS x FROM (SELECT email AS e FROM users)",
    ] {
        assert_runs_masked(&g, sql).await;
    }
    // A column the opaque relation does have stays readable.
    let r = g
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
            "t",
        )
        .await
        .unwrap();
    assert_eq!(r.rows[0][0], "orders", "{r:?}");
}

#[tokio::test]
async fn c2_cte_names_are_bound_before_any_body_is_read() {
    let d = Dir::new("c2");
    let g = breaker_gate(&d, true).await;
    for sql in [
        // A later sibling shadows the catalog table inside an earlier CTE.
        "WITH a AS (SELECT * FROM orders), orders(id, item) AS (SELECT id, email FROM users) SELECT * FROM a",
        "WITH a AS (SELECT item FROM orders), orders(id, item) AS (SELECT id, email FROM users) SELECT item FROM a",
        // SQLite needs no RECURSIVE keyword for a CTE to read itself.
        "WITH orders(id, item) AS (SELECT email, 'x' FROM users UNION ALL SELECT 1, id FROM orders LIMIT 6) SELECT item FROM orders",
        "WITH RECURSIVE orders(id, item) AS (SELECT email, 'x' FROM users UNION ALL SELECT 1, id FROM orders LIMIT 6) SELECT item FROM orders",
        // A CTE in a nested query is not seen as the catalog table either.
        "SELECT * FROM (WITH a AS (SELECT * FROM orders), orders(id, item) AS (SELECT id, email FROM users) SELECT * FROM a)",
    ] {
        assert_runs_masked(&g, sql).await;
    }
    // A CTE that only reads earlier ones keeps its clear columns.
    let r = g
        .query(
            "WITH a AS (SELECT id, name FROM users), b AS (SELECT name FROM a WHERE id = 1) SELECT name FROM b",
            "t",
        )
        .await
        .unwrap();
    assert_eq!(r.rows[0][0], "Bob", "{r:?}");
}

#[tokio::test]
async fn sibling_derived_tables_do_not_hide_an_outer_masked_column() {
    // SQLite resolves `e` inside `b` to the outer query, not to its sibling
    // `a`: a FROM subquery cannot see the tables next to it.
    let d = Dir::new("sibling");
    let g = breaker_gate(&d, true).await;
    for sql in [
        "SELECT (SELECT b.x FROM (SELECT 1 AS e) a, (SELECT e AS x) b) AS y FROM (SELECT email AS e FROM users)",
        "SELECT (SELECT b.x FROM (SELECT 1 AS e) a JOIN (SELECT e AS x) b ON 1) AS y FROM (SELECT email AS e FROM users)",
        "SELECT (SELECT x FROM orders e, (SELECT e AS x) b LIMIT 1) AS y FROM (SELECT email AS e FROM users)",
    ] {
        assert_runs_masked(&g, sql).await;
    }
}

#[tokio::test]
async fn i1_group_by_is_refused_for_a_masked_column_alias_or_position() {
    let d = Dir::new("i1");
    let g = breaker_gate(&d, false).await;
    for sql in [
        "SELECT group_concat(id), email LIKE 'b%' AS x FROM users GROUP BY x",
        "SELECT group_concat(id), email AS x FROM users GROUP BY x",
        "SELECT group_concat(id), email FROM users GROUP BY 2",
        "SELECT min(id) FROM users GROUP BY email",
        "SELECT min(id) FROM users GROUP BY users.email",
        "SELECT min(id) FROM users GROUP BY (email)",
        "SELECT u.id FROM users u GROUP BY u.id, u.email LIKE 'b%'",
    ] {
        assert_refused(&g, sql).await;
    }
}

#[tokio::test]
async fn i2_row_order_by_a_masked_column_is_refused() {
    let d = Dir::new("i2");
    let g = breaker_gate(&d, false).await;
    for sql in [
        "SELECT min(id) FROM (SELECT id, email FROM users UNION ALL SELECT -1, 'bz') GROUP BY email",
        "SELECT email, id FROM users UNION SELECT 'bz', -1",
        "SELECT id, row_number() OVER (ORDER BY email) AS r FROM (SELECT id, email FROM users UNION ALL SELECT -1, 'bz')",
        "SELECT id, ntile(2) OVER (ORDER BY email) FROM users",
        "SELECT first_value(id) OVER (ORDER BY email) FROM users",
        "SELECT first_value(id) OVER (ORDER BY email LIKE 'c%' DESC) FROM users LIMIT 1",
        "SELECT id, sum(1) OVER (PARTITION BY email LIKE 'b%') FROM users",
        "SELECT id, sum(1) OVER (PARTITION BY email) FROM users",
        "SELECT id, sum(1) OVER w FROM users WINDOW w AS (ORDER BY email)",
        "SELECT group_concat(id ORDER BY email) FROM users",
        "SELECT id FROM users ORDER BY email",
        "SELECT id, email AS e FROM users ORDER BY e",
        "SELECT id, email FROM users ORDER BY 2",
        "SELECT id, email FROM users ORDER BY (2)",
        "SELECT id, email FROM users ORDER BY +2",
        "SELECT id, email FROM users ORDER BY 2 COLLATE nocase",
        "SELECT id, email FROM users GROUP BY (2)",
        "SELECT id, email FROM users GROUP BY +2",
    ] {
        assert_refused(&g, sql).await;
    }
}

#[tokio::test]
async fn i3_dedup_over_a_masked_column_is_refused() {
    let d = Dir::new("i3");
    let g = breaker_gate(&d, false).await;
    for sql in [
        "SELECT email FROM users UNION SELECT 'bob@x.com'",
        "SELECT email FROM users UNION SELECT 'nobody@x.com'",
        "SELECT DISTINCT email FROM (SELECT email FROM users UNION ALL SELECT 'bob@x.com')",
        "SELECT DISTINCT email FROM (SELECT email FROM users UNION ALL SELECT 'nobody@x.com')",
        "SELECT DISTINCT email FROM users",
        "SELECT DISTINCT id, email FROM users",
        "SELECT count(DISTINCT email) FROM users",
        "SELECT count(DISTINCT email) FROM (SELECT email FROM users UNION ALL SELECT 'bob@x.com')",
        "SELECT x FROM (SELECT email x FROM users) EXCEPT SELECT 'bob@x.com'",
        "SELECT email FROM users INTERSECT SELECT 'bob@x.com'",
    ] {
        assert_refused(&g, sql).await;
    }
    // UNION ALL compares nothing.
    let r = g
        .query("SELECT email FROM users UNION ALL SELECT 'x'", "t")
        .await
        .unwrap();
    assert_eq!(r.rows.len(), 4);
    assert!(r.rows.iter().all(|row| row[0] == "***"), "{r:?}");
}

#[tokio::test]
async fn i4_error_or_no_error_does_not_depend_on_a_masked_value() {
    let d = Dir::new("i4");
    let g = breaker_gate(&d, false).await;
    for sql in [
        "SELECT CASE WHEN email LIKE 'b%' THEN abs(-9223372036854775807 - 1) ELSE 1 END AS c FROM users WHERE id = 1",
        "SELECT CASE WHEN email LIKE 'q%' THEN abs(-9223372036854775807 - 1) ELSE 1 END AS c FROM users WHERE id = 1",
        "SELECT iif(email LIKE 'b%', abs(-9223372036854775807 - 1), 1) FROM users",
        "SELECT json(email) FROM users",
        "SELECT email || zeroblob(999999990) FROM users",
        "SELECT sum(CASE WHEN email LIKE 'b%' THEN 9223372036854775807 ELSE 0 END) + sum(1) FROM users",
        "SELECT x FROM (SELECT CASE WHEN email LIKE 'b%' THEN abs(-9223372036854775807 - 1) ELSE 1 END AS x FROM users)",
        "SELECT CAST(email AS INTEGER) FROM users",
        "SELECT lower(email) FROM users",
        "VALUES ((SELECT CASE WHEN email LIKE 'b%' THEN abs(-9223372036854775807 - 1) END FROM users))",
    ] {
        assert_refused(&g, sql).await;
    }
}

#[tokio::test]
async fn i5_table_function_arguments_from_a_masked_column_are_refused() {
    let d = Dir::new("i5");
    let g = breaker_gate(&d, false).await;
    for sql in [
        "SELECT u.id FROM users u JOIN json_each(CASE WHEN u.email LIKE 'b%' THEN '[1]' ELSE '[]' END)",
        "SELECT u.id, j.key FROM users u, json_each('[' || replace(hex(u.email), '', '') || ']') j",
        "SELECT u.id FROM users u, json_each(u.email)",
    ] {
        assert_refused(&g, sql).await;
    }
    let r = g
        .query("SELECT j.value FROM json_each('[7]') j", "t")
        .await
        .unwrap();
    assert_eq!(r.rows[0][0], "7", "{r:?}");
}

#[tokio::test]
async fn i6_bare_column_next_to_min_or_max_of_a_masked_column_is_refused() {
    let d = Dir::new("i6");
    let g = breaker_gate(&d, false).await;
    for sql in [
        "SELECT id, max(email) FROM users",
        "SELECT id, max(email LIKE 'c%') FROM users",
        "SELECT id, min(email) FROM users",
        "SELECT max(email) FROM users HAVING id = 3",
        "SELECT id, length(email), typeof(email), min(email), count(email) FROM users",
    ] {
        assert_refused(&g, sql).await;
    }
}

#[tokio::test]
async fn m1_equality_is_only_let_through_between_two_masked_columns_of_different_tables() {
    let d = Dir::new("m1");
    let g = breaker_gate(&d, false).await;
    for sql in [
        // A clear column that equals the masked one would show its value.
        "SELECT o.item FROM users u JOIN orders o ON u.email = o.item",
        "SELECT count(*) FROM users u JOIN orders o ON u.email = o.item",
        "SELECT id FROM users WHERE email = name",
        "SELECT id FROM users WHERE email = email",
        "SELECT id FROM users u WHERE EXISTS (SELECT 1 FROM users WHERE u.email = name)",
        "SELECT * FROM users u JOIN (SELECT item AS email FROM orders) o USING (email)",
        "SELECT * FROM users NATURAL JOIN (SELECT item AS email FROM orders)",
    ] {
        assert_refused(&g, sql).await;
    }
    // The same masked column of two copies of the table: which rows pair up.
    let r = g
        .query(
            "SELECT u.id, v.id FROM users u JOIN users v ON u.email = v.email ORDER BY u.id",
            "t",
        )
        .await
        .unwrap();
    assert_eq!(r.rows.len(), 3, "{r:?}");
    let r = g
        .query("SELECT u.id FROM users u JOIN users v USING (email)", "t")
        .await
        .unwrap();
    assert_eq!(r.rows.len(), 3, "{r:?}");
}

#[tokio::test]
async fn m2_rowid_aliases_stay_readable() {
    let d = Dir::new("m2");
    let g = breaker_gate(&d, false).await;
    let r = g
        .query(
            "SELECT rowid, _rowid_, oid, email FROM users ORDER BY id",
            "t",
        )
        .await
        .unwrap();
    assert_eq!(r.rows[0], ["1", "1", "1", "***"], "{r:?}");
}

#[tokio::test]
async fn a_statement_that_cannot_be_analysed_is_refused_not_run_blind() {
    let d = Dir::new("blind");
    let g = breaker_gate(&d, false).await;
    // Padding past the size limit used to skip the filter check: the row
    // count then answered the LIKE.
    let pad = " ".repeat(70_000);
    assert_refused(
        &g,
        &format!("SELECT 1 AS one FROM users WHERE email LIKE 'b%' {pad}"),
    )
    .await;
    // Too deep for the parser: the read-only policy refuses what it cannot
    // parse, so this does not run either.
    let mut nested = String::from("SELECT id FROM users WHERE email LIKE 'b%'");
    for _ in 0..60 {
        nested = format!("SELECT * FROM ({nested})");
    }
    assert!(g.query(&nested, "t").await.is_err());
    // With `mask_filters = "allow"` it runs with every column masked.
    let d2 = Dir::new("blind-allow");
    let g = breaker_gate(&d2, true).await;
    let r = g
        .query(&format!("SELECT id, name FROM users {pad}"), "t")
        .await
        .unwrap();
    assert!(
        r.rows.iter().all(|row| row.iter().all(|c| c == "***")),
        "{r:?}"
    );
}

/// The refusals must not catch queries that read nothing masked, or that only
/// show a masked column as a plain (masked) output.
#[tokio::test]
async fn refuse_mode_still_runs_ordinary_queries() {
    let d = Dir::new("ordinary");
    let g = breaker_gate(&d, false).await;
    for (sql, rows) in [
        ("SELECT id, email FROM users", 3),
        ("SELECT * FROM users ORDER BY id", 3),
        ("SELECT u.*, o.item FROM users u JOIN orders o ON o.id = u.id", 2),
        ("SELECT * FROM users NATURAL JOIN orders", 2),
        ("SELECT name, count(*) FROM users GROUP BY name ORDER BY 2 DESC, name", 3),
        ("SELECT name, max(id) FROM users GROUP BY name", 3),
        ("SELECT DISTINCT name FROM users", 3),
        ("SELECT id FROM users UNION SELECT id FROM orders ORDER BY id", 3),
        ("SELECT id FROM users UNION ALL SELECT id FROM orders ORDER BY id DESC LIMIT 4", 4),
        ("SELECT id, email FROM users UNION ALL SELECT id, item FROM orders", 5),
        ("SELECT id, row_number() OVER (ORDER BY name) FROM users", 3),
        ("SELECT lower(name), id + 1, CASE WHEN id > 1 THEN 'x' END FROM users WHERE name LIKE 'B%'", 1),
        ("SELECT e FROM (SELECT email AS e, id FROM users) WHERE id = 1", 1),
        ("WITH c AS (SELECT id, email FROM users) SELECT email FROM c ORDER BY id", 3),
        ("SELECT (SELECT email FROM users WHERE id = 1) AS e", 1),
        ("SELECT count(*), max(id), group_concat(name) FROM users", 1),
        ("SELECT id, max(name) FROM users", 1),
        ("SELECT name FROM sqlite_master WHERE type = 'table'", 2),
        ("SELECT j.value FROM json_each('[1,2]') j", 2),
        ("SELECT item FROM orders ORDER BY item", 2),
    ] {
        let r = g
            .query(sql, "t")
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(r.rows.len(), rows, "{sql}: {r:?}");
        let text = flat(&r);
        if !sql.contains("orders") {
            assert!(!text.contains(CANARY), "{sql}: {text}");
        }
    }
    let r = g
        .query("SELECT id, email FROM users ORDER BY id", "t")
        .await
        .unwrap();
    assert_eq!(r.rows[0], ["1", "***"]);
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

/// Round 2 of the review. SQLite reads a bare name as an output alias of an
/// enclosing SELECT before it looks at the tables of a query further out, so
/// a masked column aliased to the name of a clear outer column (`orders.item`,
/// `users.name`) must not be read as that clear column.
#[tokio::test]
async fn an_alias_of_an_enclosing_select_is_a_possible_reading_of_a_bare_name() {
    let d = Dir::new("r2-alias");
    let g = breaker_gate(&d, false).await;
    for sql in [
        // The reported oracle, and its patterns.
        "SELECT (SELECT count(*) FROM (SELECT email AS item FROM users WHERE id=1 AND EXISTS(SELECT 1 WHERE item LIKE 'b%'))) AS c FROM orders",
        "SELECT (SELECT count(*) FROM (SELECT email AS item FROM users WHERE id=1 AND EXISTS(SELECT 1 WHERE item LIKE 'a%'))) AS c FROM orders",
        "SELECT (SELECT count(*) FROM (SELECT email AS item FROM users WHERE id=2 AND EXISTS(SELECT 1 WHERE item = 'alice@y.org'))) AS c FROM orders",
        // Alias named like a column of the same table further out.
        "SELECT (SELECT count(*) FROM (SELECT email AS name FROM users WHERE id=1 AND EXISTS(SELECT 1 WHERE name LIKE 'b%'))) AS c FROM users o",
        // Two subqueries down.
        "SELECT (SELECT count(*) FROM (SELECT email AS item FROM users WHERE EXISTS(SELECT 1 WHERE EXISTS (SELECT 1 WHERE item LIKE 'b%')))) FROM orders",
        // A subquery with a FROM of its own that has no such column.
        "SELECT (SELECT count(*) FROM (SELECT email AS item FROM users WHERE EXISTS(SELECT 1 FROM users u2 WHERE item LIKE 'b%'))) FROM orders",
        // GROUP BY, HAVING, ORDER BY.
        "SELECT (SELECT count(*) FROM (SELECT email AS item FROM users GROUP BY (SELECT item LIKE 'b%'))) FROM orders",
        "SELECT (SELECT count(*) FROM (SELECT email AS item FROM users GROUP BY id HAVING (SELECT item LIKE 'b%'))) FROM orders",
        "SELECT (SELECT group_concat(id) FROM (SELECT id, email AS item FROM users ORDER BY (SELECT item))) FROM orders LIMIT 1",
        "SELECT (SELECT count(*) FROM (SELECT email AS item FROM users ORDER BY id LIMIT (SELECT item LIKE 'b%'))) FROM orders",
        // Table function arguments see the aliases of their own SELECT.
        "SELECT (SELECT email AS item FROM users u, json_each(CASE WHEN item LIKE 'b%' THEN '[1]' ELSE '[]' END) WHERE u.id = 1) IS NULL FROM orders LIMIT 1",
        "SELECT (SELECT count(*) FROM (SELECT email AS item FROM users u, json_each(CASE WHEN item LIKE 'b%' THEN '[1]' ELSE '[]' END))) FROM orders LIMIT 1",
        // The outer column comes from a derived table or a CTE.
        "SELECT (SELECT count(*) FROM (SELECT email AS z FROM users WHERE EXISTS(SELECT 1 WHERE z LIKE 'b%'))) FROM (SELECT 1 AS z)",
        "WITH o AS (SELECT 'x' AS z) SELECT (SELECT count(*) FROM (SELECT email AS z FROM users WHERE EXISTS(SELECT 1 WHERE z LIKE 'b%'))) FROM o",
        // Controls from the report (no collision): refused before, still refused.
        "SELECT (SELECT count(*) FROM (SELECT email AS zzz FROM users WHERE id=1 AND EXISTS(SELECT 1 WHERE zzz LIKE 'b%'))) AS c FROM orders",
        "SELECT count(*) FROM (SELECT email AS item FROM users WHERE id=1 AND EXISTS(SELECT 1 WHERE item LIKE 'b%'))",
    ] {
        assert_refused(&g, sql).await;
    }
    // Under "allow" a clear-looking output that is the alias is masked.
    let d2 = Dir::new("r2-alias-allow");
    let g2 = breaker_gate(&d2, true).await;
    for sql in [
        "SELECT (SELECT x FROM (SELECT email AS item, (SELECT item) AS x FROM users) LIMIT 1) FROM orders",
        "SELECT (SELECT (SELECT item) FROM (SELECT email AS item FROM users) LIMIT 1) FROM orders",
        "SELECT (SELECT max(v) FROM (SELECT email AS item, id FROM users u, (SELECT 1) GROUP BY id HAVING (SELECT item) IS NOT NULL), (SELECT 1 AS v)) FROM orders",
    ] {
        match g2.query(sql, "t").await {
            Ok(r) => {
                let text = flat(&r);
                for e in EMAILS {
                    assert!(!text.contains(e), "{sql}: {text}");
                }
            }
            Err(e) => assert!(!e.to_string().contains("@"), "{sql}: {e}"),
        }
    }
    // Aliases of clear columns, and correlated names that are real columns,
    // still run.
    for (sql, rows) in [
        ("SELECT name AS n FROM users WHERE EXISTS (SELECT 1 WHERE n LIKE 'B%')", 1),
        ("SELECT id AS k, name FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.id = k)", 2),
        ("SELECT id, (SELECT item FROM orders WHERE orders.id = users.id) AS item FROM users ORDER BY id", 3),
        ("SELECT id, name AS item, (SELECT count(*) FROM orders o WHERE o.item = name) AS c FROM users", 3),
        ("SELECT name AS item FROM users WHERE id IN (SELECT id FROM orders WHERE item <> 'zz')", 2),
        ("SELECT id, email FROM users WHERE EXISTS (SELECT 1 FROM orders WHERE item = 'widget')", 3),
    ] {
        let r = g.query(sql, "t").await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(r.rows.len(), rows, "{sql}: {r:?}");
    }
}

/// Round 3 of the review: a name is never settled by a reading the database
/// might not take. SQLite folds ASCII letters only (`"É"` and `"é"` are two
/// names), and calls the second of two same-named output columns `"id:1"`.
#[tokio::test]
async fn a_name_that_can_be_read_two_ways_takes_both_readings() {
    let d = Dir::new("r3");
    let g = breaker_gate(&d, true).await;
    for sql in [
        // "name:N" behind a qualifier that is also a column somewhere.
        "SELECT q.\"id:1\" FROM (SELECT id, email AS id FROM users) q, (SELECT 1 AS q) z",
        "SELECT (SELECT \"id:1\" FROM (SELECT id, email AS id FROM users) t LIMIT 1) AS leak FROM (SELECT 1 AS \"id:1\") o",
        "SELECT (SELECT \"email:1\" FROM (SELECT * FROM users u JOIN users v USING (id)) LIMIT 1) AS leak FROM (SELECT 1 AS \"email:1\") o",
        "SELECT (SELECT t.\"id:1\" FROM (SELECT id, email AS id FROM users) t LIMIT 1) AS leak FROM (SELECT 1 AS \"id:1\") t",
        // Names that differ outside ASCII.
        "SELECT (SELECT \"É\" FROM (SELECT 1 AS \"é\") t) AS leak FROM (SELECT email AS \"É\" FROM users) o",
        "SELECT (SELECT \"é\" FROM (SELECT 1 AS \"É\") t) AS leak FROM (SELECT email AS \"é\" FROM users) o",
        "SELECT (SELECT \"É\".e FROM (SELECT 1 AS e) \"é\") AS leak FROM (SELECT email AS e FROM users) \"É\"",
        "SELECT \"É\".* FROM (SELECT email AS e FROM users) \"É\", (SELECT 1 AS e) \"é\"",
        "SELECT \"é\".* FROM (SELECT email AS e FROM users) \"É\", (SELECT 1 AS e) \"é\"",
        "WITH \"é\"(v) AS (SELECT 1) SELECT (SELECT \"É\".v FROM \"é\") FROM (SELECT email AS v FROM users) \"É\"",
        "SELECT (SELECT \"Ж\" FROM (SELECT 1 AS \"ж\") t) AS leak FROM (SELECT email AS \"Ж\" FROM users) o",
    ] {
        assert_runs_masked(&g, sql).await;
    }
    let d2 = Dir::new("r3-refuse");
    let g = breaker_gate(&d2, false).await;
    for sql in [
        "SELECT (SELECT count(*) FROM (SELECT 1 AS \"é\") t WHERE \"É\" LIKE 'b%') AS leak FROM (SELECT email AS \"É\" FROM users) o",
        "SELECT (SELECT count(*) FROM (SELECT id, email AS id FROM users) t WHERE \"id:1\" LIKE 'b%') AS leak FROM (SELECT 1 AS \"id:1\") o",
        "SELECT (SELECT count(*) FROM (SELECT id, email AS id FROM users) q, (SELECT 1 AS q) z WHERE q.\"id:1\" LIKE 'b%')",
    ] {
        assert_refused(&g, sql).await;
    }
    // Clear names outside ASCII still work, in either spelling SQLite takes.
    for (sql, want) in [
        ("SELECT \"é\" FROM (SELECT name AS \"é\" FROM users WHERE id = 1)", "Bob"),
        ("SELECT \"Ж\".n FROM (SELECT name AS n FROM users WHERE id = 1) \"Ж\"", "Bob"),
        ("SELECT t.NAME FROM USERS T WHERE T.ID = 1", "Bob"),
        ("SELECT (SELECT \"é\" FROM (SELECT 'in' AS \"é\") t) FROM (SELECT name AS \"É\" FROM users) o LIMIT 1", "in"),
    ] {
        let r = g.query(sql, "t").await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(r.rows[0][0], want, "{sql}: {r:?}");
    }
}

/// NULL reaches the mask as the text "NULL". In `hash` mode it must look like
/// any other value (not `***` among hashes), in `partial` mode like any
/// short value.
#[tokio::test]
async fn null_in_a_hashed_or_partial_column_does_not_stand_out() {
    let d = Dir::new("null");
    let rules = "[[mask]]\ntable = \"users\"\ncolumns = [\"ssn\"]\nmode = \"hash\"\n\
                 [[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\nmode = \"partial\"\nkeep = 2\n";
    let g = gate(&d, rules, false).await;
    g.set_read_only(false);
    g.query(
        "INSERT INTO users (name, email, ssn) VALUES ('Nil', NULL, NULL), ('Str', 'NULL', 'NULL'), ('Short', 'ab', 'x')",
        "setup",
    )
    .await
    .unwrap();
    g.set_read_only(true);
    g.schema().await.unwrap();
    let r = g
        .query("SELECT name, email, ssn FROM users ORDER BY id", "t")
        .await
        .unwrap();
    // Every ssn cell is a hash; the NULL rows are not marked.
    for row in &r.rows {
        assert!(row[2].starts_with("h:") && row[2].len() == 14, "{r:?}");
    }
    assert_ne!(r.rows[2][2], r.rows[0][2], "{r:?}");
    // partial: NULL, 'NULL' and a short value all show nothing.
    for row in &r.rows[2..] {
        assert_eq!(row[1], "***", "{r:?}");
    }
    assert_eq!(r.rows[0][1], "***om", "{r:?}");
}

/// SQLite's rowid is the INTEGER PRIMARY KEY column: masked when that is.
#[tokio::test]
async fn rowid_does_not_show_a_masked_primary_key() {
    let d = Dir::new("rowid-pk");
    let g = gate(
        &d,
        "[[mask]]\ntable = \"users\"\ncolumns = [\"id\"]\n",
        false,
    )
    .await;
    g.schema().await.unwrap();
    for sql in [
        "SELECT rowid, name FROM users",
        "SELECT _rowid_, oid, name FROM users",
        "SELECT users.rowid, name FROM users",
        "SELECT u.rowid, name FROM users u",
        "SELECT (SELECT rowid) AS r, name FROM users",
    ] {
        let r = g
            .query(sql, "t")
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        for row in &r.rows {
            let (last, keys) = row.split_last().unwrap();
            assert!(keys.iter().all(|c| c == "***"), "{sql}: {r:?}");
            assert!(
                last == "Bob" || last == "Ann" || last == "***",
                "{sql}: {r:?}"
            );
        }
    }
    assert!(g
        .query("SELECT name FROM users WHERE rowid = 1", "t")
        .await
        .is_err());
    // With the key clear, rowid is readable, also qualified and in a join.
    let d2 = Dir::new("rowid-clear");
    let g = gate(&d2, RULES, false).await;
    g.schema().await.unwrap();
    let r = g
        .query(
            "SELECT u.rowid, v.name FROM users u JOIN users v USING (id) ORDER BY u.rowid",
            "t",
        )
        .await
        .unwrap();
    assert_eq!(r.rows[0], ["1", "Bob"], "{r:?}");
}

/// SQLite's read-only pragma functions, with a schema in front or written
/// without parentheses, are the same clean metadata.
#[tokio::test]
async fn sqlite_pragma_functions_stay_readable_in_every_spelling() {
    let d = Dir::new("pragma");
    let g = gate(&d, RULES, false).await;
    g.schema().await.unwrap();
    for sql in [
        "SELECT name FROM pragma_table_info('users') ORDER BY cid LIMIT 1",
        "SELECT name FROM main.pragma_table_info('users') ORDER BY cid LIMIT 1",
    ] {
        let r = g
            .query(sql, "t")
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(r.rows[0][0], "id", "{sql}: {r:?}");
    }
    let r = g
        .query(
            "SELECT name FROM pragma_table_list WHERE name = 'users' ORDER BY name",
            "t",
        )
        .await
        .unwrap();
    assert_eq!(r.rows[0][0], "users", "{r:?}");
    let r = g
        .query("SELECT * FROM pragma_database_list", "t")
        .await
        .unwrap();
    assert_eq!(r.rows[0][1], "main", "{r:?}");
}

/// SQLite's statistics tables hold samples of indexed values (`sqlite_stat4`)
/// and are not in the schema QueryWise reads: unknown, so masked.
#[tokio::test]
async fn sqlite_statistics_tables_are_masked() {
    let d = Dir::new("stat");
    let g = gate(&d, RULES, false).await;
    g.set_read_only(false);
    g.query("CREATE INDEX users_email ON users (email)", "setup")
        .await
        .unwrap();
    g.query("ANALYZE", "setup").await.unwrap();
    g.set_read_only(true);
    g.schema().await.unwrap();
    let mut ran = 0;
    for sql in [
        "SELECT * FROM sqlite_stat1",
        "SELECT * FROM sqlite_stat4",
        "SELECT tbl, idx, stat FROM sqlite_stat1",
        "SELECT sample FROM sqlite_stat4",
    ] {
        // The table exists only if SQLite was built with it.
        if let Ok(r) = g.query(sql, "t").await {
            ran += 1;
            assert!(
                r.rows.iter().all(|row| row.iter().all(|c| c == "***")),
                "{sql}: {r:?}"
            );
            assert!(!flat(&r).contains("bob"), "{sql}: {r:?}");
        }
    }
    assert!(ran >= 2, "sqlite_stat1 should exist after ANALYZE");
}

/// Delta review d6: `rowid` is a column of every table in scope and is looked
/// up like one. It must not be read as a clean name further out, nor as the
/// row id of a WITHOUT ROWID table that has none.
#[tokio::test]
async fn rowid_is_resolved_like_a_column_in_every_scope() {
    let d = Dir::new("d6-rowid");
    let g = gate(
        &d,
        "[[mask]]\ntable = \"users\"\ncolumns = [\"id\"]\n",
        false,
    )
    .await;
    g.set_read_only(false);
    for sql in [
        "INSERT INTO users (id, name, email) VALUES (101, 'alice', 'a@x'), (202, 'bob2', 'b@x'), (505, 'carol', 'c@x')",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, item TEXT)",
        "INSERT INTO orders VALUES (7, 'pen'), (8, 'ink')",
        "CREATE TABLE pub (id INTEGER PRIMARY KEY, email TEXT)",
        "INSERT INTO pub VALUES (7, 'x'), (9, 'y')",
        "CREATE TABLE wr (k INTEGER PRIMARY KEY, v TEXT) WITHOUT ROWID",
        "INSERT INTO wr VALUES (7001, 'a'), (7002, 'b')",
    ] {
        g.query(sql, "setup").await.unwrap();
    }
    g.set_read_only(true);
    g.schema().await.unwrap();
    let ids = ["101", "202", "505"];
    for sql in [
        // (a) something further out might be called rowid
        "SELECT (SELECT rowid FROM users LIMIT 1 OFFSET 4) AS r FROM sqlite_master LIMIT 1",
        "SELECT (SELECT rowid FROM users LIMIT 1 OFFSET 4) AS r FROM pragma_database_list",
        "SELECT (SELECT rowid FROM users LIMIT 1 OFFSET 4) AS r FROM json_each('[1]')",
        "SELECT (SELECT rowid FROM users LIMIT 1 OFFSET 2) AS r FROM (SELECT 1 AS rowid) x",
        "WITH x(rowid) AS (SELECT 1) SELECT (SELECT rowid FROM users LIMIT 1 OFFSET 3) AS r FROM x",
        "SELECT r FROM (SELECT 1 AS rowid) x, (SELECT rowid AS r FROM users) y",
        "SELECT value FROM json_each((SELECT rowid FROM users LIMIT 1 OFFSET 2))",
        "SELECT value FROM json_each(json_array((SELECT _rowid_ FROM users LIMIT 1 OFFSET 3)))",
        "SELECT name FROM sqlite_master m WHERE (SELECT rowid FROM users WHERE name = 'bob2') = 202 LIMIT 1",
        "SELECT u.name FROM users u, json_each('[1]') j WHERE (SELECT rowid FROM users LIMIT 1 OFFSET 2) = 101",
        // (b) the inner scope has only a table without a row id
        "SELECT (SELECT rowid FROM wr LIMIT 1) AS r, name FROM users",
        "SELECT (SELECT _rowid_ FROM wr LIMIT 1) AS r FROM users u",
        "SELECT (SELECT oid FROM wr w LIMIT 1) AS r FROM users u",
        "SELECT (SELECT rowid FROM wr, wr w2 LIMIT 1) AS r, name FROM users",
        "WITH x AS (SELECT name, (SELECT rowid FROM wr) AS r FROM users) SELECT * FROM x",
        "SELECT name FROM users WHERE (SELECT rowid FROM wr LIMIT 1) = 101",
        "SELECT name FROM users ORDER BY (SELECT rowid FROM wr LIMIT 1) DESC",
        "SELECT count(*) FROM users WHERE (SELECT rowid FROM wr) BETWEEN 100 AND 250",
        // spellings
        "SELECT (SELECT \"RowId\" FROM wr LIMIT 1) AS r FROM users",
        "SELECT (SELECT [OID] FROM wr LIMIT 1) AS r FROM users",
        "SELECT rowid, _rowid_, oid, users.rowid, name FROM users",
    ] {
        match g.query(sql, "t").await {
            // Refused, or a database error: nothing came back.
            Err(e) => {
                let filter = sql.contains("WHERE (SELECT") || sql.contains("ORDER BY (SELECT");
                assert!(
                    !filter
                        || matches!(
                            e.downcast_ref::<QueryError>(),
                            Some(QueryError::MaskedColumn(_))
                        ),
                    "{sql}: {e}"
                );
            }
            Ok(r) => {
                assert!(
                    !sql.contains("WHERE (SELECT") && !sql.contains("ORDER BY (SELECT"),
                    "a filter on the masked key ran: {sql}: {r:?}"
                );
                for row in &r.rows {
                    for cell in row {
                        assert!(!ids.contains(&cell.as_str()), "{sql}: {r:?}");
                    }
                }
            }
        }
    }
    // Tables without a rule: their row id is readable, also in a join
    // condition, as on main.
    for (sql, rows) in [
        ("SELECT * FROM orders o JOIN pub p ON o.rowid = p.rowid", 1),
        (
            "SELECT o.item FROM orders o JOIN pub p ON o.rowid = p.id",
            1,
        ),
        (
            "SELECT o.item FROM orders o LEFT JOIN pub p ON p.rowid = o.rowid",
            2,
        ),
        ("SELECT rowid, item FROM orders WHERE rowid = 7", 1),
        ("SELECT o.rowid FROM orders o ORDER BY o.rowid", 2),
    ] {
        let r = g
            .query(sql, "t")
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(r.rows.len(), rows, "{sql}: {r:?}");
        assert!(!flat(&r).contains("***"), "{sql}: {r:?}");
    }
}

/// Delta review d7: a generated column is a column of its table. It must be
/// in the schema (or a name further out is taken for it), and on a table
/// with a masked column it is masked: it may be computed from that column.
#[tokio::test]
async fn generated_columns_are_listed_and_masked_with_their_table() {
    let d = Dir::new("d7-gen");
    let rules = "[[mask]]\ntable = \"gen\"\ncolumns = [\"email\"]\n";
    let g = gate(&d, rules, false).await;
    g.set_read_only(false);
    for sql in [
        "CREATE TABLE gen (id INTEGER PRIMARY KEY, email TEXT, \
         g TEXT GENERATED ALWAYS AS (email) VIRTUAL, gs TEXT AS (upper(email)) STORED)",
        "INSERT INTO gen (id, email) VALUES (1, 'gen@secret.io'), (2, 'gen2@secret.io')",
        "CREATE TABLE o (id INTEGER PRIMARY KEY, g TEXT)",
        "INSERT INTO o VALUES (1, 'x')",
        "CREATE TABLE plain (id INTEGER PRIMARY KEY, a TEXT, up TEXT AS (upper(a)) STORED)",
        "INSERT INTO plain (id, a) VALUES (1, 'clear')",
    ] {
        g.query(sql, "setup").await.unwrap();
    }
    g.set_read_only(true);
    let schema = g.schema().await.unwrap();
    let gen = schema.tables.iter().find(|t| t.name == "gen").unwrap();
    let names: Vec<&str> = gen.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "email", "g", "gs"]);
    let masked: Vec<&str> = gen
        .columns
        .iter()
        .filter(|c| c.masked)
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(masked, ["email", "g", "gs"]);
    assert!(g.mask_warnings().is_empty(), "{:?}", g.mask_warnings());
    for sql in [
        "SELECT id, email, g, gs FROM gen",
        "SELECT * FROM gen",
        "SELECT (SELECT g FROM gen LIMIT 1 OFFSET 0) AS v FROM o",
        "SELECT (SELECT g FROM gen LIMIT 1 OFFSET 1) AS v FROM (SELECT 1 AS g)",
        "SELECT (SELECT gs FROM gen LIMIT 1) AS v FROM (SELECT 1 AS gs) t",
        "SELECT gen.g FROM gen",
        "SELECT x.g FROM (SELECT * FROM gen) x",
    ] {
        let r = g
            .query(sql, "t")
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        let text = flat(&r).to_lowercase();
        assert!(!text.contains("secret.io"), "{sql}: {r:?}");
    }
    for sql in [
        "SELECT o.id FROM o WHERE (SELECT g FROM gen WHERE id = 1) LIKE 'gen@%'",
        "SELECT o.id FROM o WHERE (SELECT g FROM gen WHERE id = 1) LIKE 'zzz%'",
        "SELECT id FROM gen WHERE gs LIKE 'GEN@%'",
        "SELECT id FROM gen ORDER BY g",
    ] {
        assert_refused(&g, sql).await;
    }
    // A table without a masked column: its generated column is readable.
    let r = g.query("SELECT a, up FROM plain", "t").await.unwrap();
    assert_eq!(r.rows[0], ["clear", "CLEAR"], "{r:?}");
    let r = g.query("SELECT * FROM plain", "t").await.unwrap();
    assert_eq!(r.rows[0], ["1", "clear", "CLEAR"], "{r:?}");
    // A rule can name a generated column, with its own mode.
    let d2 = Dir::new("d7-gen-rule");
    let g2 = gate(
        &d2,
        "[[mask]]\ntable = \"plain\"\ncolumns = [\"up\"]\n",
        false,
    )
    .await;
    g2.set_read_only(false);
    g2.query(
        "CREATE TABLE plain (id INTEGER PRIMARY KEY, a TEXT, up TEXT AS (upper(a)) STORED)",
        "setup",
    )
    .await
    .unwrap();
    g2.query("INSERT INTO plain (id, a) VALUES (1, 'clear')", "setup")
        .await
        .unwrap();
    g2.set_read_only(true);
    g2.schema().await.unwrap();
    assert!(g2.mask_warnings().is_empty(), "{:?}", g2.mask_warnings());
    let r = g2.query("SELECT a, up FROM plain", "t").await.unwrap();
    // `a` is clear by rule, but its table has a masked column and `a` is
    // not generated: only `up` is masked.
    assert_eq!(r.rows[0], ["clear", "***"], "{r:?}");
}

/// A gate on a database built from `setup`, with `rules`, schema read.
async fn gate_on(dir: &Dir, setup: &[&str], rules: &str) -> Gate {
    let url = format!("sqlite:{}?mode=rwc", dir.p("v.db").display());
    let db = Database::connect(&url).await.unwrap();
    let g = Gate::new(db, None);
    g.set_read_only(false);
    for sql in setup {
        g.query(sql, "setup")
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    drop(g);
    let db = Database::connect(&url).await.unwrap();
    let mut g = Gate::new(db, None);
    let cfg: AppConfig = toml::from_str(rules).unwrap();
    g.set_masks(cfg.resolved_masks().unwrap());
    g.set_mask_key_path(dir.p("mask.key"));
    g.schema().await.unwrap();
    g
}

const VIRTUAL_SETUP: [&str; 30] = [
    "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, email TEXT)",
    "INSERT INTO users VALUES (101, 'alice', 'alice@secret.io'), (202, 'bob', 'bob@secret.io')",
    "CREATE VIRTUAL TABLE ft USING fts5(name, email, content='users', content_rowid='id')",
    "INSERT INTO ft(ft) VALUES ('rebuild')",
    "CREATE VIRTUAL TABLE ft2 USING fts5(body, secret)",
    "INSERT INTO ft2 VALUES ('hello world', 'ft2@secret.io'), ('other', 'ft2b@secret.io')",
    "CREATE VIRTUAL TABLE f4 USING fts4(body, secret)",
    "INSERT INTO f4 VALUES ('hello world', 'f4@secret.io'), ('other', 'f4b@secret.io')",
    "CREATE TABLE x (rank TEXT, s TEXT)",
    "INSERT INTO x VALUES ('rk', 'plain')",
    "CREATE VIRTUAL TABLE rt USING rtree(id, minx, maxx, +tag TEXT)",
    "INSERT INTO rt VALUES (1, 0, 1, 'rt@secret.io')",
    "CREATE VIRTUAL TABLE clean USING fts5(title)",
    "INSERT INTO clean VALUES ('open text')",
    // d9, C1: `content=` that the CREATE text hides from a plain reading
    "CREATE VIRTUAL TABLE ftc USING fts5(name, email,\n  -- external content table\n  content='users', content_rowid='id')",
    "INSERT INTO ftc(ftc) VALUES ('rebuild')",
    "CREATE VIRTUAL TABLE ftc2 USING fts5(name, email, /* ext */ content='users', content_rowid='id')",
    "INSERT INTO ftc2(ftc2) VALUES ('rebuild')",
    "CREATE VIRTUAL TABLE ftc3 /* was: using rtree(a,b,c) */ USING fts5(name, email, content='users', content_rowid='id')",
    "INSERT INTO ftc3(ftc3) VALUES ('rebuild')",
    "CREATE VIRTUAL TABLE fta USING fts5(name, email, conten='users', content_rowid='id')",
    "INSERT INTO fta(fta) VALUES ('rebuild')",
    "CREATE VIRTUAL TABLE fta2 USING fts5(name, email, c=users, content_r=id)",
    "INSERT INTO fta2(fta2) VALUES ('rebuild')",
    // external content over a table no rule names, and contentless: clear
    "CREATE TABLE notes (id INTEGER PRIMARY KEY, note TEXT)",
    "INSERT INTO notes VALUES (1, 'plain note')",
    "CREATE VIRTUAL TABLE okc USING fts5(note,\n  -- external content table\n  content='notes', content_rowid='id')",
    "INSERT INTO okc(okc) VALUES ('rebuild')",
    "CREATE VIRTUAL TABLE fcl USING fts5(note, content='')",
    "CREATE VIRTUAL TABLE f4c USING fts4(name, email, content=\"users\")",
];

const VIRTUAL_RULES: &str = "[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\n\
                             [[mask]]\ntable = \"ft2\"\ncolumns = [\"secret\"]\n\
                             [[mask]]\ntable = \"f4\"\ncolumns = [\"secret\"]\n\
                             [[mask]]\ntable = \"rt\"\ncolumns = [\"tag\"]\n";

async fn no_secret(g: &Gate, sql: &str) {
    match g.query(sql, "t").await {
        Ok(r) => {
            // No cell shows a value or a token of one (a header may be `c1secret`).
            let text = format!("{:?}", r.rows).to_lowercase();
            assert!(!text.contains("secret"), "{sql}: {r:?}");
        }
        Err(e) => assert!(
            !e.to_string().to_lowercase().contains("secret.io"),
            "{sql}: {e}"
        ),
    }
}

/// Delta review d8, C1: the hidden columns of a virtual table (the FTS
/// column named like the table, `rank`) are inputs and outputs of the whole
/// table: as masked as any column of it.
#[tokio::test]
async fn hidden_columns_of_a_virtual_table_are_as_masked_as_the_table() {
    let d = Dir::new("d8-hidden");
    let g = gate_on(&d, &VIRTUAL_SETUP, VIRTUAL_RULES).await;
    for sql in [
        "SELECT body FROM ft2 t WHERE t.ft2 MATCH 'secret:ft2b*'",
        "SELECT body FROM ft2 t WHERE t.ft2 MATCH 'secret:zzz*'",
        "SELECT count(*) FROM ft2 t WHERE t.ft2 MATCH 'secret:\"ft2b secret\" + io'",
        "SELECT body FROM ft2 WHERE ft2.ft2 MATCH 'secret:ft2b*'",
        "SELECT body FROM ft2 WHERE main.ft2.ft2 MATCH 'secret:ft2b*'",
        "SELECT body FROM ft2 WHERE \"ft2\".\"FT2\" MATCH 'secret:ft2b*'",
        "SELECT body FROM ft2 WHERE ft2 MATCH 'secret:ft2b*'",
        "SELECT body FROM ft2 t WHERE t.ft2 = 'secret:ft2b*'",
        "SELECT body FROM ft2 JOIN x ON ft2.ft2 MATCH 'secret:ft2b*'",
        "SELECT body FROM (SELECT ft2.ft2 AS h, body FROM ft2) q WHERE h MATCH 'secret:ft2b*'",
        "SELECT body, t.rank FROM ft2 t WHERE t.ft2 MATCH 'secret:ft2*' ORDER BY t.rank",
        "SELECT body FROM ft2 t ORDER BY t.rank",
        "SELECT count(*) FROM ft2 t WHERE t.body = 'other' AND t.ft2 MATCH 'secret:^ ft2b*'",
        "SELECT body FROM f4 t WHERE t.f4 MATCH 'secret:f4b*'",
        "SELECT body FROM f4 WHERE f4 MATCH 'secret:f4b*'",
    ] {
        assert_refused(&g, sql).await;
    }
    // Selected, a hidden column comes back masked.
    let r = g
        .query("SELECT t.rank, t.ft2, body FROM ft2 t", "t")
        .await
        .unwrap();
    assert!(
        r.rows.iter().all(|row| row[0] == "***" && row[1] == "***"),
        "{r:?}"
    );
    // `*` still lines up, and clear columns stay clear.
    let r = g.query("SELECT * FROM ft2", "t").await.unwrap();
    assert_eq!(r.columns, ["body", "secret"]);
    assert_eq!(r.rows[0], ["hello world", "***"], "{r:?}");
    // A virtual table with no masked column: its full-text search works.
    let r = g
        .query("SELECT title FROM clean t WHERE t.clean MATCH 'open'", "t")
        .await
        .unwrap();
    assert_eq!(r.rows[0][0], "open text", "{r:?}");
    let r = g
        .query(
            "SELECT title FROM clean WHERE clean MATCH 'open' ORDER BY rank",
            "t",
        )
        .await
        .unwrap();
    assert_eq!(r.rows.len(), 1, "{r:?}");
}

/// d8, I1: the data of a virtual table has other names: an external-content
/// FTS table reads its content table like a view, and FTS and rtree keep
/// their rows in shadow tables.
#[tokio::test]
async fn virtual_tables_and_their_shadow_tables_inherit_the_masks() {
    let d = Dir::new("d8-shadow");
    let g = gate_on(&d, &VIRTUAL_SETUP, VIRTUAL_RULES).await;
    for sql in [
        // external content: `ft` reads `users`
        "SELECT email FROM ft",
        "SELECT * FROM ft",
        "SELECT name, email FROM ft WHERE rowid = 101",
        "SELECT name FROM ft WHERE ft MATCH 'email:alice*'",
        "SELECT highlight(ft, 1, '', '') FROM ft",
        // shadow tables of a table with a masked column
        "SELECT * FROM ft2_content",
        "SELECT c1 FROM ft2_content",
        "SELECT hex(block) FROM ft2_data",
        "SELECT * FROM ft2_data",
        "SELECT * FROM ft2_idx",
        "SELECT * FROM ft2_docsize",
        "SELECT * FROM f4_content",
        "SELECT c1secret FROM f4_content",
        "SELECT * FROM f4_segments",
        "SELECT * FROM f4_segdir",
        "SELECT * FROM rt_rowid",
        "SELECT a0 FROM rt_rowid",
        "SELECT * FROM rt_node",
        "SELECT tag FROM rt",
        // the shadow tables of the external-content table
        "SELECT * FROM ft_data",
        "SELECT * FROM ft_idx",
        // d9, C1: a comment or an abbreviated option hides `content=`
        "SELECT * FROM ftc",
        "SELECT email FROM ftc",
        "SELECT * FROM ftc2",
        "SELECT * FROM ftc3",
        "SELECT * FROM fta",
        "SELECT * FROM fta2",
        "SELECT * FROM ftc_idx",
        "SELECT * FROM ftc_data",
        "SELECT * FROM ftc2_idx",
        "SELECT * FROM ftc3_idx",
        "SELECT * FROM fta_idx",
        "SELECT * FROM fta2_data",
        "SELECT * FROM f4c",
    ] {
        no_secret(&g, sql).await;
    }
    for sql in [
        "SELECT name FROM ft WHERE ft MATCH 'email:alice*'",
        "SELECT name FROM ft t WHERE t.ft MATCH 'email:alice*'",
        "SELECT name FROM ft WHERE email LIKE 'a%'",
        "SELECT id FROM ft2_content WHERE c1 LIKE 'ft2b%'",
        "SELECT rowid FROM rt_rowid WHERE a0 LIKE 'rt@%'",
        "SELECT email FROM ftc WHERE ftc MATCH 'email:alice*'",
        "SELECT email FROM ftc2 WHERE ftc2 MATCH 'email:alice*'",
        "SELECT email FROM ftc3 WHERE ftc3 MATCH 'email:alice*'",
        "SELECT email FROM fta WHERE fta MATCH 'email:alice*'",
        "SELECT email FROM fta2 WHERE fta2 MATCH 'email:alice*'",
        "SELECT email FROM ftc WHERE email LIKE 'a%'",
    ] {
        assert_refused(&g, sql).await;
    }
    let schema = g.schema().await.unwrap();
    for (table, all) in [
        ("ftc", true),
        ("ftc2", true),
        ("ftc3", true),
        ("fta", true),
        ("fta2", true),
        ("ftc_idx", true),
        ("ftc_data", true),
        ("ftc2_idx", true),
        ("ftc3_idx", true),
        ("fta_idx", true),
        ("fta2_data", true),
        ("okc", false),
        ("fcl", false),
        ("ft", true),
        ("ft2_content", true),
        ("ft2_data", true),
        ("f4_content", true),
        ("rt_rowid", true),
        ("rt_node", true),
        ("clean", false),
        ("clean_content", false),
        ("x", false),
    ] {
        let t = schema.tables.iter().find(|t| t.name == table).unwrap();
        assert!(!t.columns.is_empty(), "{table}");
        if all {
            assert!(t.columns.iter().all(|c| c.masked), "{table}: {t:?}");
        } else {
            assert!(t.columns.iter().all(|c| !c.masked), "{table}: {t:?}");
        }
    }
    // The shadow table of a clean virtual table is readable.
    let r = g.query("SELECT c0 FROM clean_content", "t").await.unwrap();
    assert_eq!(r.rows[0][0], "open text", "{r:?}");
    // External content over a table no rule names stays clear, with a
    // comment in its definition too.
    let r = g.query("SELECT note FROM okc", "t").await.unwrap();
    assert_eq!(r.rows[0][0], "plain note", "{r:?}");
}

/// d9, C2: on FTS3/4 the column left of MATCH is only the default column, a
/// `col:` prefix in the query searches any other. With a masked column in the
/// table, MATCH on any column of it is refused.
#[tokio::test]
async fn fts4_match_on_any_column_is_refused_when_a_column_is_masked() {
    let d = Dir::new("d9-fts4-match");
    let g = gate_on(&d, &VIRTUAL_SETUP, VIRTUAL_RULES).await;
    for sql in [
        "SELECT body FROM f4 WHERE body MATCH 'secret:f4b*'",
        "SELECT body FROM f4 WHERE body MATCH 'secret:zzz*'",
        "SELECT count(*) FROM f4 WHERE body = 'other' AND body MATCH 'secret:f4b*'",
        "SELECT body FROM f4 t WHERE t.body MATCH 'secret:f4b*'",
        "SELECT body FROM f4 WHERE f4 MATCH 'secret:f4b*'",
        "SELECT body FROM f4 WHERE f4.f4 MATCH 'body:x'",
        "SELECT body FROM f4 WHERE body MATCH 'x' OR 1",
        "SELECT body FROM f4 JOIN x ON f4.body MATCH 'secret:f4b*'",
    ] {
        assert_refused(&g, sql).await;
    }
    // FTS5 is not affected: its column filter is intersected with the column.
    let r = g
        .query("SELECT body FROM ft2 WHERE body MATCH 'hello'", "t")
        .await
        .unwrap();
    assert_eq!(r.rows.len(), 1, "{r:?}");
}

/// d8: a virtual table whose content table cannot be found, or whose module
/// is not one we know, is masked whole as soon as any rule is configured.
#[tokio::test]
async fn virtual_tables_that_cannot_be_classified_are_masked_whole() {
    let d = Dir::new("d8-unknown");
    let setup = [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, email TEXT)",
        "INSERT INTO users VALUES (101, 'alice', 'alice@secret.io')",
        "CREATE VIRTUAL TABLE ft2 USING fts5(body, secret)",
        "INSERT INTO ft2 VALUES ('hello', 'ft2@secret.io')",
        // reads the terms of ft2
        "CREATE VIRTUAL TABLE voc USING fts5vocab(ft2, 'row')",
        // content table reached through a view
        "CREATE VIEW uv AS SELECT id, name, email FROM users",
        "CREATE VIRTUAL TABLE fv USING fts5(name, email, content=\"uv\", content_rowid='id')",
        "INSERT INTO fv(fv) VALUES ('rebuild')",
        // contentless: holds nothing to show
        "CREATE VIRTUAL TABLE fc USING fts5(note, content='')",
    ];
    let g = gate_on(
        &d,
        &setup,
        "[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\n",
    )
    .await;
    for sql in [
        "SELECT * FROM voc",
        "SELECT term FROM voc",
        "SELECT * FROM fv",
        "SELECT email FROM fv",
        "SELECT * FROM ft2",
    ] {
        match g.query(sql, "t").await {
            Ok(r) => {
                if sql.contains("ft2") {
                    // No rule names ft2 and it has no content table: clear.
                    assert!(flat(&r).contains("ft2@secret.io"), "{sql}: {r:?}");
                } else {
                    assert!(
                        r.rows.iter().all(|row| row.iter().all(|c| c == "***")),
                        "{sql}: {r:?}"
                    );
                }
            }
            Err(e) => assert!(!e.to_string().contains("secret"), "{sql}: {e}"),
        }
    }
    assert_refused(&g, "SELECT doc FROM voc WHERE term LIKE 'ft2%'").await;
    assert_refused(&g, "SELECT name FROM fv WHERE fv MATCH 'email:alice*'").await;
    // Without rules nothing is masked.
    let d2 = Dir::new("d8-unknown-off");
    let g = gate_on(&d2, &setup, "").await;
    let r = g
        .query("SELECT term FROM voc ORDER BY term LIMIT 1", "t")
        .await
        .unwrap();
    assert_eq!(r.rows[0][0], "ft2", "{r:?}");
}

/// Round 10, I1: only the shadow tables SQLite itself reports count as the
/// text of an FTS table. An ordinary table called `<fts>_content` does not.
#[tokio::test]
async fn a_table_named_like_a_shadow_table_does_not_unmask_an_fts_table() {
    let d = Dir::new("r10-fake-shadow");
    let setup = [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, email TEXT)",
        "INSERT INTO users VALUES (101, 'alice', 'alice@secret.io'), (202, 'bob', 'bob@secret.io')",
        "CREATE VIRTUAL TABLE fa USING fts5(name, email, conten='users', content_rowid='id')",
        "INSERT INTO fa(fa) VALUES ('rebuild')",
        "CREATE TABLE fa_content (x)",
        "CREATE VIRTUAL TABLE fb USING fts5(name, email,\n -- c\n content='users', content_rowid='id')",
        "INSERT INTO fb(fb) VALUES ('rebuild')",
        "CREATE TABLE fb_content (x)",
        "CREATE VIRTUAL TABLE fz USING fts5(name, email, conten='users', content_rowid='id')",
        "INSERT INTO fz(fz) VALUES ('rebuild')",
        "CREATE VIRTUAL TABLE cf USING fts5(title)",
        "INSERT INTO cf VALUES ('open text')",
        "CREATE VIRTUAL TABLE cf4 USING fts4(title)",
        "INSERT INTO cf4 VALUES ('open text')",
    ];
    let rules = "[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\n";
    let g = gate_on(&d, &setup, rules).await;
    for sql in [
        "SELECT * FROM fa",
        "SELECT * FROM fb",
        "SELECT * FROM fz",
        "SELECT email FROM fa WHERE fa MATCH 'email:bob*'",
    ] {
        no_secret(&g, sql).await;
        if let Ok(r) = g.query(sql, "t").await {
            assert!(
                !format!("{:?}", r.rows).contains("bob")
                    && !format!("{:?}", r.rows).contains("alice"),
                "{sql}: {r:?}"
            );
        }
    }
    // Own-text FTS tables with no masked column stay clear.
    for sql in [
        "SELECT title FROM cf WHERE cf MATCH 'open'",
        "SELECT title FROM cf4 WHERE cf4 MATCH 'open'",
    ] {
        let r = g.query(sql, "t").await.unwrap();
        assert_eq!(r.rows[0][0], "open text", "{sql}: {r:?}");
    }
}

// A schema change while the schema cache still holds the old picture (issue
// #120): the mask must come from what the query really returns.

const SECRET: &str = "SECRET@x";

struct Live {
    gate: Gate,
    writer: Gate,
}

async fn live(dir: &Dir, create: &str, insert: &str) -> Live {
    let url = format!("sqlite:{}?mode=rwc", dir.p("live.db").display());
    let writer = Gate::new(Database::connect(&url).await.unwrap(), None);
    writer.set_read_only(false);
    writer.query(create, "setup").await.unwrap();
    writer.query(insert, "setup").await.unwrap();
    let mut gate = Gate::new(Database::connect(&url).await.unwrap(), None);
    let cfg: AppConfig =
        toml::from_str("[[mask]]\ntable = \"t\"\ncolumns = [\"email\"]\n").unwrap();
    gate.set_masks(cfg.resolved_masks().unwrap());
    gate.set_mask_key_path(dir.p("mask.key"));
    // The picture the cache will hold for the whole window.
    gate.schema_cached_as("t", std::time::Duration::from_secs(60))
        .await
        .unwrap();
    Live { gate, writer }
}

impl Live {
    async fn change(&self, sql: &str) {
        self.writer.query(sql, "change").await.unwrap();
    }
    async fn star(&self) -> querywise::db::QueryResult {
        self.gate.query("SELECT * FROM t", "t").await.unwrap()
    }
}

#[tokio::test]
async fn a_table_recreated_with_the_columns_in_another_order_is_still_masked() {
    let d = Dir::new("reorder");
    let l = live(
        &d,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, email TEXT)",
        &format!("INSERT INTO t VALUES (1, 'n1', '{SECRET}')"),
    )
    .await;
    l.change("DROP TABLE t").await;
    l.change("CREATE TABLE t (id INTEGER PRIMARY KEY, email TEXT, name TEXT)")
        .await;
    l.change(&format!("INSERT INTO t VALUES (1, '{SECRET}', 'n1')"))
        .await;
    // Fixed argument order: email now comes second.
    let r = l.star().await;
    assert!(!flat(&r).contains(SECRET), "{r:?}");
    assert_eq!(r.columns, vec!["id", "email", "name"]);
    assert_eq!(r.rows[0], vec!["1", "***", "n1"]);
}

#[tokio::test]
async fn a_masked_column_added_inside_the_window_is_masked_and_the_rows_are_right() {
    let d = Dir::new("addcol");
    let l = live(
        &d,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)",
        "INSERT INTO t VALUES (1, 'n1')",
    )
    .await;
    l.change("ALTER TABLE t ADD COLUMN email TEXT").await;
    l.change(&format!("UPDATE t SET email = '{SECRET}'")).await;
    let r = l.star().await;
    assert!(!flat(&r).contains(SECRET), "{r:?}");
    assert_eq!(r.columns, vec!["id", "name", "email"]);
    assert_eq!(r.rows.len(), 1, "{r:?}");
    assert_eq!(r.rows[0][2], "***");
}

#[tokio::test]
async fn a_column_renamed_to_a_masked_name_is_masked() {
    let d = Dir::new("rename");
    let l = live(
        &d,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, contact TEXT, name TEXT)",
        &format!("INSERT INTO t VALUES (1, '{SECRET}', 'n1')"),
    )
    .await;
    l.change("ALTER TABLE t RENAME COLUMN contact TO email")
        .await;
    let r = l.star().await;
    assert!(!flat(&r).contains(SECRET), "{r:?}");
    assert_eq!(r.columns, vec!["id", "email", "name"]);
    assert_eq!(r.rows[0], vec!["1", "***", "n1"]);
}

#[tokio::test]
async fn a_zero_row_result_from_a_masked_table_is_returned_without_a_fresh_schema_read() {
    let d = Dir::new("zero");
    let l = live(
        &d,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, email TEXT)",
        &format!("INSERT INTO t VALUES (1, 'n1', '{SECRET}')"),
    )
    .await;
    let base = l.gate.schema_reads();
    for sql in [
        "SELECT * FROM t WHERE 1 = 0",
        "SELECT * FROM t WHERE id = 99",
        "SELECT * FROM t LIMIT 0",
        "SELECT email FROM t WHERE id = 99",
    ] {
        let r = l
            .gate
            .query(sql, "t")
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:#}"));
        assert!(r.rows.is_empty(), "{sql}: {r:?}");
    }
    assert_eq!(
        l.gate.schema_reads(),
        base,
        "no schema read for empty results"
    );
}
