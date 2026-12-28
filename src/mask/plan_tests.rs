//! Tests for the provenance analyser. Each runs the public `plan` + `apply`
//! on a fabricated result and reads off which columns were replaced:
//! `-` unchanged, `R` redacted, `H` hashed, `P` partial.

use super::*;
use crate::db::{ColumnInfo, QueryResult, SchemaInfo, TableInfo, TableKind};
use crate::policy::DbKind;

fn col(name: &str) -> ColumnInfo {
    ColumnInfo {
        name: name.into(),
        data_type: "text".into(),
        is_nullable: true,
        is_primary_key: false,
        masked: false,
        generated: false,
        hidden: false,
    }
}

fn table(schema: Option<&str>, name: &str, kind: TableKind, cols: &[&str]) -> TableInfo {
    TableInfo {
        name: name.into(),
        schema: schema.map(Into::into),
        kind,
        columns: cols.iter().map(|c| col(c)).collect(),
        row_count: None,
        special: crate::db::TableSpecial::None,
    }
}

fn catalog(db_type: &str) -> SchemaInfo {
    let s = if db_type == "sqlite" {
        None
    } else {
        Some("public")
    };
    SchemaInfo {
        tables: vec![
            table(
                s,
                "users",
                TableKind::Table,
                &["id", "name", "email", "phone", "ssn", "card"],
            ),
            table(s, "leads", TableKind::Table, &["id", "email"]),
            table(s, "orgs", TableKind::Table, &["id", "title"]),
            table(s, "orders", TableKind::Table, &["id", "user_id", "total"]),
            table(s, "some_view", TableKind::View, &["id", "email_copy"]),
        ],
        db_type: db_type.into(),
        truncated: false,
        warnings: 0,
        first_error: None,
    }
}

fn config(extra: &str) -> MaskConfig {
    #[derive(serde::Deserialize)]
    struct T {
        #[serde(default)]
        mask: Vec<rules::RawMaskRule>,
        mask_filters: Option<MaskFilters>,
        #[serde(default)]
        mask_trusted_relations: Vec<String>,
        #[serde(default)]
        mask_trusted_functions: Vec<String>,
    }
    let text = format!(
        "{extra}\n\
         [[mask]]\ntable='users'\ncolumns=['email']\n\
         [[mask]]\ntable='leads'\ncolumns=['email']\n\
         [[mask]]\ntable='users'\ncolumns=['ssn']\nmode='hash'\n\
         [[mask]]\ntable='users'\ncolumns=['card']\nmode='partial'\nkeep=4\n"
    );
    let t: T = toml::from_str(&text).unwrap();
    rules::resolve(
        &t.mask,
        t.mask_filters,
        &t.mask_trusted_relations,
        &t.mask_trusted_functions,
    )
    .unwrap()
}

fn kind_of(db: &str) -> DbKind {
    DbKind::from_db_type(db).unwrap()
}

fn result(headers: &[&str]) -> QueryResult {
    QueryResult {
        columns: headers.iter().map(|h| h.to_string()).collect(),
        rows: vec![(0..headers.len())
            .map(|i| format!("secret{i}@x.com-value"))
            .collect()],
        row_count: 1,
        execution_time_ms: 0,
        truncated: false,
        bytes_truncated: false,
        truncated_cells: 0,
        masked_columns: vec![],
        null_cells: vec![],
    }
}

fn key() -> MaskKey {
    MaskKey::from_bytes([7; 32])
}

fn go(db: &str, cfg: &MaskConfig, sql: &str, headers: &[&str]) -> (String, Plan, Outcome) {
    let cat = catalog(db);
    let p = plan(sql, kind_of(db), Some(&cat), cfg);
    let mut r = result(headers);
    let o = apply(&p, cfg, Some(&key()), &mut r);
    let mut s = String::new();
    for cell in &r.rows[0] {
        s.push(if cell.starts_with("secret") {
            '-'
        } else if cell == "***" {
            'R'
        } else if cell.starts_with("h:") {
            'H'
        } else if cell.starts_with("***") {
            'P'
        } else {
            '?'
        });
        // Whatever was replaced must not carry the original.
        assert!(
            !cell.contains("@x.com") || cell.starts_with("secret"),
            "{sql}: {cell}"
        );
    }
    (s, p, o)
}

fn run(sql: &str, headers: &[&str]) -> String {
    go("postgresql", &config(""), sql, headers).0
}

fn run_db(db: &str, sql: &str, headers: &[&str]) -> String {
    go(db, &config(""), sql, headers).0
}

fn refused(sql: &str) -> bool {
    let cfg = config("");
    let cat = catalog("postgresql");
    plan(sql, DbKind::Postgres, Some(&cat), &cfg)
        .refusal()
        .is_some()
}

const USERS: [&str; 6] = ["id", "name", "email", "phone", "ssn", "card"];

#[test]
fn plan_alias_star_and_joins() {
    assert_eq!(run("SELECT email AS e FROM users", &["e"]), "R");
    assert_eq!(run("SELECT email FROM users", &["email"]), "R");
    assert_eq!(run("SELECT id, name FROM users", &["id", "name"]), "--");
    assert_eq!(run("SELECT * FROM users", &USERS), "--R-HP");
    assert_eq!(
        run(
            "SELECT u.*, o.title FROM users u JOIN orgs o ON o.id = u.id",
            &["id", "name", "email", "phone", "ssn", "card", "title"]
        ),
        "--R-HP-"
    );
    assert_eq!(
        run("SELECT e.* FROM (SELECT * FROM users) e", &USERS),
        "--R-HP"
    );
    assert_eq!(run("SELECT users.* FROM users", &USERS), "--R-HP");
    assert_eq!(run("SELECT id, email FROM users", &["id", "email"]), "-R");
}

#[test]
fn plan_hash_and_partial_only_for_plain_copies() {
    assert_eq!(run("SELECT ssn FROM users", &["ssn"]), "H");
    assert_eq!(run("SELECT ssn AS s FROM users", &["s"]), "H");
    assert_eq!(run("SELECT card FROM users", &["card"]), "P");
    assert_eq!(run("SELECT (card) FROM users", &["card"]), "P");
    assert_eq!(
        run("SELECT x FROM (SELECT ssn AS x FROM users) s", &["x"]),
        "H"
    );
    // Anything computed is redacted outright: a hash of one letter gives the
    // letter away.
    assert_eq!(run("SELECT lower(ssn) FROM users", &["lower"]), "R");
    assert_eq!(
        run("SELECT substr(card, 1, 1) FROM users", &["substr"]),
        "R"
    );
    assert_eq!(run("SELECT ssn::text FROM users", &["ssn"]), "R");
    assert_eq!(run("SELECT ssn || 'x' FROM users", &["?column?"]), "R");
    assert_eq!(run("SELECT max(ssn) FROM users", &["max"]), "R");
}

#[test]
fn plan_aggregates_and_count() {
    assert_eq!(run("SELECT count(*) FROM users", &["count"]), "-");
    assert_eq!(
        run(
            "SELECT count(email), count(DISTINCT email), max(id) FROM users",
            &["count", "count", "max"]
        ),
        "---"
    );
    assert_eq!(
        run(
            "SELECT round(100.0 * count(email) / count(*)) FROM users",
            &["round"]
        ),
        "-"
    );
    assert_eq!(
        run(
            "SELECT min(email), string_agg(email, ','), lower(email), email::text FROM users",
            &["min", "string_agg", "lower", "email"]
        ),
        "RRRR"
    );
    assert_eq!(
        run(
            "SELECT array_agg(email), json_agg(email), first_value(email) OVER () FROM users",
            &["a", "b", "c"]
        ),
        "RRR"
    );
}

#[test]
fn plan_expressions_over_masked_columns() {
    assert_eq!(
        run(
            "SELECT CASE WHEN email LIKE 'a%' THEN 1 ELSE 0 END, id FROM users",
            &["case", "id"]
        ),
        "R-"
    );
    assert_eq!(run("SELECT email || '!' FROM users", &["?column?"]), "R");
    assert_eq!(
        run("SELECT coalesce(email, 'none') FROM users", &["coalesce"]),
        "R"
    );
    assert_eq!(
        run(
            "SELECT row_number() OVER (ORDER BY email) FROM users",
            &["rn"]
        ),
        "R"
    );
    assert_eq!(
        run(
            "SELECT (SELECT l.email FROM leads l WHERE l.id = u.id) FROM users u",
            &["email"]
        ),
        "R"
    );
    assert_eq!(
        run("VALUES ((SELECT email FROM users LIMIT 1))", &["column1"]),
        "R"
    );
}

#[test]
fn plan_whole_row_references() {
    assert_eq!(run("SELECT u FROM users u", &["u"]), "R");
    assert_eq!(
        run(
            "SELECT row_to_json(u.*), to_jsonb(u) FROM users u",
            &["row_to_json", "to_jsonb"]
        ),
        "RR"
    );
    assert_eq!(run("SELECT json_agg(users) FROM users", &["json_agg"]), "R");
    assert_eq!(run("SELECT (u).email FROM users u", &["email"]), "R");
    assert_eq!(run("SELECT to_jsonb(orgs) FROM orgs", &["to_jsonb"]), "-");
}

#[test]
fn plan_derived_tables_ctes_and_lateral() {
    assert_eq!(
        run("SELECT x FROM (SELECT email AS x FROM users) s", &["x"]),
        "R"
    );
    assert_eq!(
        run(
            "WITH c(a, b) AS (SELECT id, email FROM users) SELECT b, a FROM c",
            &["b", "a"]
        ),
        "R-"
    );
    assert_eq!(
        run(
            "WITH c AS (SELECT email AS x FROM users) SELECT * FROM c",
            &["x"]
        ),
        "R"
    );
    assert_eq!(
        run(
            "SELECT x.* FROM users u, LATERAL (SELECT u.email AS e) x",
            &["e"]
        ),
        "R"
    );
    // A CTE named like a table hides the table.
    assert_eq!(
        run(
            "WITH users AS (SELECT 1 AS email) SELECT email FROM users",
            &["email"]
        ),
        "-"
    );
}

#[test]
fn plan_recursive_cte() {
    assert_eq!(
        run(
            "WITH RECURSIVE r(n, v) AS (SELECT 1, 'a' UNION ALL \
             SELECT n + 1, (SELECT email FROM users LIMIT 1) FROM r WHERE n < 3) \
             SELECT n, v FROM r",
            &["n", "v"]
        ),
        "-R"
    );
}

#[test]
fn plan_set_operations() {
    assert_eq!(
        run(
            "SELECT name FROM users UNION ALL SELECT email FROM leads",
            &["name"]
        ),
        "R"
    );
    assert_eq!(
        run(
            "SELECT id FROM users UNION ALL SELECT id FROM leads",
            &["id"]
        ),
        "-"
    );
    // Different widths: nothing can be said, so everything goes.
    assert_eq!(
        run(
            "SELECT id, name FROM users UNION ALL SELECT email FROM leads",
            &["id", "name"]
        ),
        "RR"
    );
}

#[test]
fn plan_using_and_natural_match_by_header() {
    let h = ["id", "name", "email", "phone", "ssn", "card", "email"];
    assert_eq!(
        run("SELECT * FROM users JOIN leads USING (id)", &h),
        "--R-HPR"
    );
    assert_eq!(run("SELECT * FROM users NATURAL JOIN leads", &h), "--R-HPR");
}

#[test]
fn unknown_relations_functions_and_names_are_redacted() {
    // 2. a relation outside the catalog, and a view
    assert_eq!(run("SELECT id FROM mystery", &["id"]), "R");
    assert_eq!(run("SELECT id FROM other.users", &["id"]), "R");
    assert_eq!(run("SELECT * FROM some_view", &["id", "email_copy"]), "RR");
    assert_eq!(
        run(
            "SELECT most_common_vals FROM pg_stats",
            &["most_common_vals"]
        ),
        "R"
    );
    // 3. a name that resolves to nothing
    assert_eq!(run("SELECT nope FROM users", &["nope"]), "R");
    // 4. a function that is not on the list
    assert_eq!(run("SELECT get_email(id) FROM users", &["get_email"]), "R");
    // ...unless the user trusts it
    let cfg = config("mask_trusted_functions = ['get_email']");
    assert_eq!(
        go(
            "postgresql",
            &cfg,
            "SELECT get_email(id) FROM users",
            &["get_email"]
        )
        .0,
        "-"
    );
    // 5. projections the walker does not model
    assert_eq!(run("SELECT * EXCLUDE (email) FROM users", &["id"]), "R");
    // count(*) needs no provenance
    assert_eq!(run("SELECT count(*) FROM mystery", &["count"]), "-");
    assert_eq!(run("SELECT 1, now()", &["?column?", "now"]), "--");
}

#[test]
fn unknown_relations_that_are_known_clean() {
    assert_eq!(
        run(
            "SELECT table_name FROM information_schema.tables",
            &["table_name"]
        ),
        "-"
    );
    assert_eq!(run("SELECT g FROM generate_series(1, 3) g", &["g"]), "-");
    assert_eq!(
        run_db("sqlite", "SELECT name FROM sqlite_master", &["name"]),
        "-"
    );
    let cfg = config("mask_trusted_relations = ['reporting.daily']");
    assert_eq!(
        go(
            "postgresql",
            &cfg,
            "SELECT total FROM reporting.daily",
            &["total"]
        )
        .0,
        "-"
    );
    // A trusted relation still has its columns masked by name.
    assert_eq!(
        go(
            "postgresql",
            &cfg,
            "SELECT email FROM reporting.daily",
            &["email"]
        )
        .0,
        "R"
    );
}

#[test]
fn unknown_statements_mask_everything() {
    for (sql, h) in [
        ("SELECT 1; SELECT email FROM users", vec!["a"]),
        ("TABLE users", USERS.to_vec()),
        ("SELECT email INTO x FROM users", vec!["email"]),
        (
            "INSERT INTO users (id) VALUES (1) RETURNING *",
            USERS.to_vec(),
        ),
        ("SELEC email FROM", vec!["email"]),
        ("", vec!["a"]),
        ("   ", vec!["a"]),
    ] {
        let (s, p, _) = go("postgresql", &config(""), sql, &h);
        assert!(s.chars().all(|c| c == 'R'), "{sql}: {s}");
        assert!(p.masks_everything(), "{sql}");
    }
    let (s, _, _) = go(
        "mysql",
        &config(""),
        "SELECT id /*! , email */ FROM users",
        &["id", "email"],
    );
    assert_eq!(s, "RR");
}

#[test]
fn plan_disagreeing_with_the_result_masks_everything() {
    // The table gained a column after the schema was read.
    let h = ["id", "name", "email", "phone", "ssn", "card", "extra"];
    let (s, _, o) = go("postgresql", &config(""), "SELECT * FROM users", &h);
    assert_eq!(s, "RRRRRRR");
    assert_eq!(o, Outcome::Mismatch);
    // A plain column whose header is not what the plan expects.
    let (s, _, o) = go(
        "postgresql",
        &config(""),
        "SELECT id, name FROM users",
        &["name", "id"],
    );
    assert_eq!(s, "RR");
    assert_eq!(o, Outcome::Mismatch);
    // Header case does not matter.
    assert_eq!(run("SELECT EMAIL, id FROM users", &["email", "ID"]), "R-");
}

#[test]
fn plan_dialect_quirks() {
    assert_eq!(run("SELECT \"Email\" FROM users", &["Email"]), "R");
    assert_eq!(
        run_db(
            "mysql",
            "SELECT `EMAIL`, \"email\" FROM Users",
            &["EMAIL", "email"]
        ),
        "RR"
    );
    assert_eq!(
        run_db(
            "sqlite",
            "SELECT rowid, [email], \"email\" FROM users",
            &["rowid", "email", "email"]
        ),
        "-RR"
    );
    assert_eq!(
        run_db("sqlite", "SELECT \"nope\" FROM users", &["nope"]),
        "R"
    );
    assert_eq!(
        run("SELECT public.users.email FROM public.users", &["email"]),
        "R"
    );
}

#[test]
fn plan_names_in_more_than_one_schema_take_the_union() {
    let mut cat = catalog("postgresql");
    cat.tables.push(table(
        Some("archive"),
        "orgs",
        TableKind::Table,
        &["id", "email"],
    ));
    let cfg = config("");
    // `orgs.email` is not masked (the rules name users and leads) ...
    let p = plan(
        "SELECT email FROM archive.orgs",
        DbKind::Postgres,
        Some(&cat),
        &cfg,
    );
    let mut r = result(&["email"]);
    apply(&p, &cfg, Some(&key()), &mut r);
    assert!(r.rows[0][0].starts_with("secret"));
    // ... and a new rule for any schema's `orgs` covers both copies.
    let cfg2 = config("[[mask]]\ntable='orgs'\ncolumns=['email']\n");
    let p = plan(
        "SELECT email FROM orgs",
        DbKind::Postgres,
        Some(&cat),
        &cfg2,
    );
    let mut r = result(&["email"]);
    apply(&p, &cfg2, Some(&key()), &mut r);
    assert_eq!(r.rows[0][0], "***");
}

#[test]
fn plan_shadowing_aliases_do_not_hide_the_column() {
    assert_eq!(
        run(
            "SELECT 'x' AS email, email AS id FROM users",
            &["email", "id"]
        ),
        "-R"
    );
}

#[test]
fn plan_explain_and_show_are_clear() {
    assert!(refused("EXPLAIN SELECT id FROM users WHERE email = 'x'"));
    // A plan of a query that reads nothing masked is clear.
    assert_eq!(
        run("EXPLAIN SELECT id, name FROM users", &["QUERY PLAN"]),
        "-"
    );
    assert!(!refused("EXPLAIN SELECT id, name FROM users"));
    // PostgreSQL (ANALYZE, VERBOSE) and MySQL (FORMAT=JSON, constant tables)
    // can print values in a plan: one that reads a masked or unknown column
    // is refused, and masked whole where filters are allowed.
    for sql in [
        "EXPLAIN SELECT email FROM users",
        "EXPLAIN ANALYZE SELECT * FROM users",
        "EXPLAIN SELECT id FROM mystery",
    ] {
        assert!(refused(sql), "{sql}");
        let cfg = config("mask_filters = 'allow'");
        let (s, p, _) = go("postgresql", &cfg, sql, &["QUERY PLAN"]);
        assert_eq!(s, "R", "{sql}");
        assert!(p.refusal().is_none());
    }
    let (s, p, _) = go(
        "mysql",
        &config(""),
        "EXPLAIN SELECT email FROM users",
        &["a"],
    );
    assert_eq!(s, "R");
    assert!(p.refusal().is_some());
    // SQLite prints its program, which holds the query's own text only.
    let (s, p, _) = go(
        "sqlite",
        &config(""),
        "EXPLAIN SELECT email FROM users",
        &["a"],
    );
    assert_eq!(s, "-");
    assert!(p.refusal().is_none());
}

#[test]
fn plan_off_without_rules() {
    let cfg = MaskConfig::default();
    let cat = catalog("postgresql");
    let p = plan(
        "SELECT email FROM users",
        DbKind::Postgres,
        Some(&cat),
        &cfg,
    );
    let mut r = result(&["email"]);
    assert_eq!(apply(&p, &cfg, None, &mut r), Outcome::Untouched);
    assert!(r.rows[0][0].starts_with("secret"));
    assert!(!p.touched() && p.refusal().is_none());
}

#[test]
fn plan_without_a_catalog_masks_everything_it_reads() {
    let cfg = config("");
    let p = plan("SELECT id FROM users", DbKind::Postgres, None, &cfg);
    let mut r = result(&["id"]);
    apply(&p, &cfg, None, &mut r);
    assert_eq!(r.rows[0][0], "***");
}

#[test]
fn filter_every_flagged_form_is_refused() {
    for sql in [
        "SELECT id FROM users WHERE email LIKE 'a%'",
        "SELECT id FROM users WHERE email = 'bob@x.com'",
        "SELECT id FROM users WHERE email IS NULL",
        "SELECT id FROM users WHERE lower(email) = 'x'",
        "SELECT id, name, email FROM users ORDER BY email",
        "SELECT id, name, email FROM users ORDER BY 3",
        "SELECT email AS n FROM users ORDER BY n",
        "SELECT id FROM users GROUP BY id HAVING max(email) > 'm'",
        "SELECT 'bob@x.com' INTERSECT SELECT email FROM users",
        "SELECT email FROM users EXCEPT SELECT 'bob@x.com'",
        "SELECT id FROM users LIMIT (SELECT length(email) FROM users LIMIT 1)",
        "SELECT count(*) FILTER (WHERE email LIKE 'a%') FROM users",
        "SELECT count(CASE WHEN email LIKE 'a%' THEN 1 END) FROM users",
        "SELECT count(*) OVER (ORDER BY email) FROM users",
        "SELECT u.id FROM users u JOIN (SELECT 'bob@x.com' AS e) v ON u.email = v.e",
        "SELECT u.id FROM users u JOIN leads l ON lower(l.email) = lower(u.email)",
        "SELECT u.id FROM users u JOIN leads l ON l.email LIKE u.email",
        "SELECT id FROM users WHERE id IN (SELECT id FROM leads WHERE email = 'x')",
        "SELECT id FROM users WHERE get_email(id) = 'x'",
        "SELECT DISTINCT ON (email) id FROM users",
        "SELECT id FROM users GROUP BY lower(email), id",
        "SELECT id FROM users WHERE ssn = 'x'",
        "SELECT id FROM mystery WHERE name = 'x'",
        "SELECT id FROM users WHERE EXISTS (SELECT 1 FROM leads WHERE leads.email = 'x')",
    ] {
        assert!(refused(sql), "should be refused: {sql}");
    }
}

/// SQLite reads `(2)`, `+2` and `2 COLLATE nocase` as position 2, so each
/// must be held to the same rule as a bare `2`, in every dialect.
#[test]
fn wrapped_positions_are_refused() {
    for (db, kind) in [
        ("sqlite", DbKind::Sqlite),
        ("postgresql", DbKind::Postgres),
        ("mysql", DbKind::MySql),
    ] {
        let cfg = config("");
        let cat = catalog(db);
        for sql in [
            "SELECT id, email FROM users ORDER BY 2",
            "SELECT id, email FROM users ORDER BY (2)",
            "SELECT id, email FROM users ORDER BY ((2)) DESC",
            "SELECT id, email FROM users ORDER BY +2",
            "SELECT id, email FROM users ORDER BY -2",
            "SELECT id, email FROM users ORDER BY 2 COLLATE nocase",
            "SELECT id, email FROM users ORDER BY (2) COLLATE nocase",
            "SELECT id, email FROM users GROUP BY 2",
            "SELECT id, email FROM users GROUP BY (2)",
            "SELECT id, email FROM users GROUP BY +2",
            "SELECT id, email FROM users ORDER BY 0x2",
            "SELECT id, email FROM users ORDER BY 0x02",
            "SELECT id, email FROM users ORDER BY (0x2) DESC",
            "SELECT id, email FROM users GROUP BY 0x2",
        ] {
            assert!(
                plan(sql, kind, Some(&cat), &cfg).refusal().is_some(),
                "{db}: should be refused: {sql}"
            );
        }
        // Position 1 is a clear column.
        for sql in [
            "SELECT id, email FROM users ORDER BY (1)",
            "SELECT id, email FROM users ORDER BY +1",
            "SELECT id, email FROM users ORDER BY 0x1",
            "SELECT id, email FROM users ORDER BY 2.0",
        ] {
            assert!(
                plan(sql, kind, Some(&cat), &cfg).refusal().is_none(),
                "{db}: should pass: {sql}"
            );
        }
    }
}

#[test]
fn filter_allowed_forms_pass() {
    for sql in [
        "SELECT u.id FROM users u JOIN leads l ON l.email = u.email",
        "SELECT u.id FROM users u, leads l WHERE u.email = l.email AND u.id > 1",
        "SELECT u.id FROM users u JOIN users v ON u.email = v.email",
        "SELECT u.id FROM users u JOIN leads l USING (email)",
        "SELECT ssn, l.id FROM users u JOIN leads l ON ssn = l.email",
        "SELECT u.id FROM users u NATURAL JOIN leads l",
        "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM leads l WHERE l.email = u.email)",
        "SELECT name, count(*) FROM users GROUP BY name",
        "SELECT name, count(*) AS n FROM users GROUP BY 1 ORDER BY n DESC",
        "SELECT DISTINCT name FROM users",
        "SELECT id FROM users WHERE id > 5 ORDER BY name",
        "SELECT name AS n FROM users ORDER BY n",
        "SELECT count(*) FROM users WHERE name = 'x'",
        "SELECT count(u.*) FROM users u",
        "SELECT id FROM users UNION SELECT id FROM leads ORDER BY id",
        "SELECT id, email FROM users UNION ALL SELECT id, email FROM leads",
        "SELECT (email), (SELECT l.email FROM leads l WHERE l.id = u.id) FROM users u",
        "SELECT lower(name), id + 1, name::text, row_number() OVER (ORDER BY id) FROM users",
        "SELECT get_email(id) FROM users",
        "SELECT x.e FROM users u, LATERAL (SELECT u.email AS e) x",
        "WITH c AS (SELECT id, email FROM users) SELECT email FROM c ORDER BY id",
        "SELECT g FROM generate_series(1, 3) g",
        "SELECT table_name FROM information_schema.tables ORDER BY table_name",
        "SELECT id FROM users ORDER BY id LIMIT 10 OFFSET 5",
        "SELECT email FROM users",
        "SELECT * FROM users",
        "SELECT o.id FROM orders o JOIN users u ON u.id = o.user_id WHERE o.total > 5",
    ] {
        assert!(!refused(sql), "should pass: {sql}");
    }
}

#[test]
fn filter_allow_turns_the_refusal_off_but_not_the_masks() {
    let cfg = config("mask_filters = 'allow'");
    let (s, p, _) = go(
        "postgresql",
        &cfg,
        "SELECT id, email FROM users WHERE email LIKE 'a%'",
        &["id", "email"],
    );
    assert_eq!(s, "-R");
    assert!(p.refusal().is_none());
}

#[test]
fn deep_input_does_not_panic_or_overflow() {
    // 1200 terms: a left-deep tree 1200 levels down.
    let plus = vec!["id"; 1200].join(" + ");
    let sql = format!("SELECT {plus} FROM users");
    assert_eq!(run(&sql, &["?column?"]), "-");
    let cat = vec!["email"; 1200].join(" || ");
    let sql = format!("SELECT {cat} FROM users");
    assert_eq!(run(&sql, &["?column?"]), "R");
    let wh = vec!["id > 0"; 1200].join(" AND ");
    let _ = refused(&format!("SELECT id FROM users WHERE {wh}"));
    // 300 nested subqueries and parentheses: whatever the parser does with
    // them, the answer is a plan, never a crash, and nothing leaks.
    let mut sql = String::from("email");
    for _ in 0..300 {
        sql = format!("(SELECT {sql} FROM users)");
    }
    let sql = format!("SELECT {sql}");
    assert_eq!(run(&sql, &["email"]), "R");
    let sql = format!(
        "SELECT {}email{} FROM users",
        "(".repeat(300),
        ")".repeat(300)
    );
    assert_eq!(run(&sql, &["email"]), "R");
    let sql = format!("SELECT * FROM {}users{}", "(".repeat(300), ")".repeat(300));
    assert_eq!(run(&sql, &USERS).len(), 6);
    assert!(run(&sql, &USERS).contains('R'));
    // A huge statement is not analysed: everything is masked.
    let sql = format!(
        "SELECT id FROM users WHERE name = '{}'",
        "x".repeat(200_000)
    );
    assert_eq!(run(&sql, &["id"]), "R");
}

#[test]
fn touched_is_set_when_a_query_reads_masked_or_unknown_columns() {
    let cfg = config("");
    let cat = catalog("postgresql");
    let t = |sql: &str| plan(sql, DbKind::Postgres, Some(&cat), &cfg).touched();
    assert!(t("SELECT email FROM users"));
    assert!(t("SELECT * FROM users"));
    assert!(t("SELECT id FROM users WHERE email = 'x'"));
    assert!(t("SELECT id FROM mystery"));
    assert!(t("not sql"));
    assert!(!t("SELECT id, name FROM users"));
    assert!(!t("SELECT count(*) FROM users"));
}

#[test]
fn plan_more_bypass_attempts() {
    for (sql, h, want) in [
        ("SELECT users.email FROM users", vec!["email"], "R"),
        ("SELECT x.email FROM (SELECT * FROM users) x", vec!["email"], "R"),
        ("SELECT json_agg(t) FROM (SELECT * FROM users) t", vec!["json_agg"], "R"),
        ("SELECT to_jsonb(users.*) FROM users", vec!["to_jsonb"], "R"),
        ("SELECT row(u.*) FROM users u", vec!["row"], "R"),
        (
            "SELECT e FROM users u1 CROSS JOIN LATERAL (SELECT u1.email) x(e)",
            vec!["e"],
            "R",
        ),
        ("SELECT c FROM users AS u(a, b, c, d, e, f)", vec!["c"], "R"),
        ("SELECT a FROM users AS u(a, b, c, d, e, f)", vec!["a"], "-"),
        (
            "SELECT * FROM unnest(ARRAY[(SELECT email FROM users LIMIT 1)]) AS g",
            vec!["g"],
            "R",
        ),
        (
            "SELECT json_object('e', email) FROM users",
            vec!["json_object"],
            "R",
        ),
        (
            "SELECT email FROM (SELECT email FROM users) a JOIN (SELECT 1) b ON true",
            vec!["email"],
            "R",
        ),
        (
            "SELECT * FROM (SELECT email, id FROM users) s(x, y)",
            vec!["x", "y"],
            "R-",
        ),
        (
            "SELECT t.* FROM (SELECT * FROM users UNION ALL SELECT id, title, title, title, title, title FROM orgs) t",
            vec!["id", "name", "email", "phone", "ssn", "card"],
            "--R-RR",
        ),
    ] {
        assert_eq!(run(sql, &h), want, "{sql}");
    }
    assert_eq!(
        run_db(
            "mysql",
            "SELECT MATCH(email) AGAINST ('x') FROM users",
            &["m"]
        ),
        "R"
    );
    for sql in [
        "SELECT id FROM users ORDER BY email",
        "SELECT id AS email FROM users ORDER BY email",
        "SELECT sum(1) OVER w FROM users WINDOW w AS (ORDER BY email)",
        "SELECT id FROM users WHERE id = (SELECT id FROM leads WHERE email = 'x' LIMIT 1)",
        "SELECT id FROM users WHERE email::text > 'a'",
        "SELECT id FROM users u WHERE u IS NOT NULL",
        "SELECT id FROM users WHERE (u.email) = 'x'",
    ] {
        assert!(refused(sql), "should be refused: {sql}");
    }
}

#[test]
fn deep_input_at_the_size_limit() {
    // As many terms as fit under the size cap: a tree about 20,000 levels
    // deep, analysed on the test thread's own small stack plus ours.
    let n = (plan::MAX_SQL_BYTES - 40) / 3;
    let sql = format!("SELECT {}id FROM users", "id+".repeat(n));
    assert!(sql.len() < plan::MAX_SQL_BYTES);
    assert_eq!(run(&sql, &["?column?"]), "-");
    let sql = format!("SELECT {}email FROM users", "email||".repeat(n / 2));
    assert_eq!(run(&sql, &["?column?"]), "R");
}

/// The one rule: a masked or unknown column may be a plain select-list item
/// or one side of a join between two masked columns. Every other use is
/// refused.
#[test]
fn filter_every_other_use_of_a_masked_column_is_refused() {
    for sql in [
        // GROUP BY, also by alias and position
        "SELECT email, count(*) FROM users GROUP BY email",
        "SELECT min(id) FROM users GROUP BY users.email",
        "SELECT string_agg(id::text, ','), email LIKE 'b%' AS x FROM users GROUP BY x",
        "SELECT min(id), email AS x FROM users GROUP BY x",
        "SELECT min(id), email FROM users GROUP BY 2",
        "SELECT email, count(*) FROM users GROUP BY ALL",
        "SELECT min(id) FROM users GROUP BY ROLLUP (email)",
        // ORDER BY and windows
        "SELECT id, row_number() OVER (ORDER BY email) FROM users",
        "SELECT id, sum(1) OVER (PARTITION BY email) FROM users",
        "SELECT id, ntile(2) OVER (ORDER BY email) FROM users",
        "SELECT string_agg(name, ',' ORDER BY email) FROM users",
        "SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY email) FROM users",
        "SELECT sum(1) FILTER (WHERE email LIKE 'a%') FROM users",
        // DISTINCT and set operations
        "SELECT DISTINCT email FROM users",
        "SELECT DISTINCT id, email FROM users",
        "SELECT DISTINCT * FROM users",
        "SELECT count(DISTINCT email) FROM users",
        "SELECT count(email) FROM users",
        "SELECT email FROM users UNION SELECT 'bob@x.com'",
        "SELECT email FROM users UNION DISTINCT SELECT email FROM leads",
        "SELECT email FROM users INTERSECT ALL SELECT email FROM leads",
        // table functions
        "SELECT g FROM users u, generate_series(1, length(u.email)) g",
        "SELECT x FROM users u, unnest(string_to_array(u.email, '@')) x",
        "SELECT * FROM users PIVOT (count(id) FOR name IN ('a', 'b')) p",
        // anything computed
        "SELECT lower(email) FROM users",
        "SELECT email || '' FROM users",
        "SELECT email::int FROM users",
        "SELECT CASE WHEN email LIKE 'a%' THEN 1 / 0 ELSE 1 END FROM users",
        "SELECT max(email) FROM users",
        "SELECT id, max(email) FROM users",
        "SELECT coalesce(email, 'none') FROM users",
        "SELECT email IS NULL FROM users",
        "SELECT (u).email FROM users u",
        "SELECT x FROM (SELECT lower(email) AS x FROM users) s",
        "WITH c AS (SELECT email || '' AS x FROM users) SELECT 1",
        "VALUES ((SELECT lower(email) FROM users LIMIT 1))",
        "SELECT nope + 1 FROM users",
        "SELECT lower(id) FROM some_view",
        "SELECT EXISTS (SELECT email FROM users)",
        // equality with a clear column, or inside one table
        "SELECT o.title FROM users u JOIN orgs o ON u.email = o.title",
        "SELECT id FROM users WHERE email = name",
        "SELECT id FROM users WHERE email = ssn",
        "SELECT id FROM users u WHERE u.email = u.email",
        "SELECT u.id FROM users u JOIN (SELECT title AS email FROM orgs) o USING (email)",
        "SELECT u.id FROM users u NATURAL JOIN (SELECT title AS email FROM orgs) o",
        "SELECT u.id FROM users u NATURAL JOIN some_view",
        "SELECT u.id FROM users u JOIN leads l ON u.email = l.email OR u.id = 1",
        "SELECT u.id FROM users u JOIN leads l ON NOT (u.email = l.email)",
    ] {
        assert!(refused(sql), "should be refused: {sql}");
    }
    // None of it is refused under `mask_filters = "allow"`, and the outputs
    // are still masked.
    let cfg = config("mask_filters = 'allow'");
    for (sql, h, want) in [
        (
            "SELECT lower(email), max(email) FROM users",
            vec!["a", "b"],
            "RR",
        ),
        ("SELECT DISTINCT email FROM users", vec!["email"], "R"),
        (
            "SELECT email, count(*) FROM users GROUP BY email",
            vec!["email", "count"],
            "R-",
        ),
    ] {
        let (s, p, _) = go("postgresql", &cfg, sql, &h);
        assert_eq!(s, want, "{sql}");
        assert!(p.refusal().is_none(), "{sql}");
    }
}

/// A name must never come out clearer than the least clear thing the
/// database could read it as.
#[test]
fn plan_names_take_every_reading_the_database_could() {
    for (db, sql, h, want) in [
        // An inner relation whose columns we cannot list does not answer
        // for a name an outer query has.
        (
            "sqlite",
            "SELECT (SELECT e FROM sqlite_master LIMIT 1) AS x FROM (SELECT email AS e FROM users)",
            vec!["x"],
            "R",
        ),
        (
            "postgresql",
            "SELECT (SELECT e FROM generate_series(1, 1) LIMIT 1) AS x FROM (SELECT email AS e FROM users) s",
            vec!["x"],
            "R",
        ),
        // ... and a column of a different mode is not shown under the mode a
        // rule gives its name.
        (
            "postgresql",
            "SELECT (SELECT card FROM generate_series(1, 1) LIMIT 1) AS x FROM (SELECT email AS card FROM users) s",
            vec!["x"],
            "R",
        ),
        // A FROM subquery does not see its siblings.
        (
            "sqlite",
            "SELECT (SELECT b.x FROM (SELECT 1 AS e) a, (SELECT e AS x) b) AS y FROM (SELECT email AS e FROM users)",
            vec!["y"],
            "R",
        ),
        (
            "postgresql",
            "SELECT (SELECT b.x FROM orgs u, (SELECT u AS x) b LIMIT 1) AS y FROM users u",
            vec!["y"],
            "R",
        ),
        (
            "postgresql",
            "SELECT (SELECT b.x FROM orgs u, (SELECT u.id AS x) b LIMIT 1) AS y FROM (SELECT email AS id FROM users) u",
            vec!["y"],
            "R",
        ),
        // With LATERAL it does.
        (
            "postgresql",
            "SELECT b.x FROM orgs o, LATERAL (SELECT o.title AS x) b",
            vec!["x"],
            "-",
        ),
        // A later name of a WITH list is not the catalog table.
        (
            "sqlite",
            "WITH a AS (SELECT * FROM orgs), orgs(id, title) AS (SELECT id, email FROM users) SELECT * FROM a",
            vec!["id", "title"],
            "RR",
        ),
        (
            "postgresql",
            "WITH RECURSIVE a AS (SELECT * FROM orgs), orgs(id, title) AS (SELECT id, email FROM users) SELECT * FROM a",
            vec!["id", "title"],
            "RR",
        ),
        // SQLite: a CTE reads itself without RECURSIVE.
        (
            "sqlite",
            "WITH orgs(id, title) AS (SELECT email, 'x' FROM users UNION ALL SELECT 1, id FROM orgs LIMIT 6) SELECT title FROM orgs",
            vec!["title"],
            "R",
        ),
        // PostgreSQL without RECURSIVE: the body reads the table of that name.
        (
            "postgresql",
            "WITH users AS (SELECT id, email FROM users) SELECT id, email FROM users",
            vec!["id", "email"],
            "-R",
        ),
        (
            "postgresql",
            "WITH orgs AS (SELECT id, title FROM orgs) SELECT title FROM orgs",
            vec!["title"],
            "-",
        ),
        // An earlier CTE is read as it is.
        (
            "sqlite",
            "WITH a AS (SELECT id, email FROM users), b AS (SELECT * FROM a) SELECT * FROM b",
            vec!["id", "email"],
            "-R",
        ),
    ] {
        assert_eq!(run_db(db, sql, &h), want, "{sql}");
    }
}

#[test]
fn filter_names_take_every_reading_the_database_could() {
    let cfg = config("");
    let cat = catalog("sqlite");
    let refused = |sql: &str| {
        plan(sql, DbKind::Sqlite, Some(&cat), &cfg)
            .refusal()
            .is_some()
    };
    for sql in [
        // SQLite lets an ON clause name a table written to its right.
        "SELECT (SELECT count(*) FROM orgs o JOIN orgs o2 ON email LIKE 'b%' JOIN users u) AS c FROM (SELECT 1 AS email)",
        // ... reads output aliases in WHERE ...
        "SELECT (SELECT count(*) FROM (SELECT id, email AS x FROM users WHERE x LIKE 'b%')) AS c FROM (SELECT 1 AS x)",
        // ... and lets a table function read a table to its right.
        "SELECT (SELECT count(*) FROM json_each(email) j, users u) AS c FROM (SELECT '[]' AS email)",
    ] {
        assert!(refused(sql), "should be refused: {sql}");
    }
    // An alias that is clear does not hide an outer masked column of that
    // name (PostgreSQL does not read aliases in WHERE).
    assert!(self::refused(
        "SELECT (SELECT 1 AS e FROM orgs WHERE e LIKE 'b%' LIMIT 1) FROM (SELECT email AS e FROM users) s"
    ));
    for sql in [
        "SELECT o.id FROM orgs o JOIN orders r ON r.id = o.id JOIN users u ON u.id = r.user_id",
        "SELECT id FROM users UNION ALL SELECT id FROM leads ORDER BY id",
        "SELECT name AS n FROM users WHERE n LIKE 'b%'",
    ] {
        assert!(!refused(sql), "should pass: {sql}");
    }
}

#[test]
fn a_query_that_cannot_be_analysed_is_refused_unless_filters_are_allowed() {
    let cat = catalog("postgresql");
    let long = format!(
        "SELECT id FROM users WHERE email = 'x' {}",
        " ".repeat(70_000)
    );
    for sql in [
        long.as_str(),
        "SELECT TOP 1 id FROM users WHERE email = 'x'",
        "EXPLAIN SELECT TOP 1 id FROM users WHERE email = 'x'",
    ] {
        let p = plan(sql, DbKind::Postgres, Some(&cat), &config(""));
        assert!(p.refusal().is_some_and(|m| m.contains("could not analyse")));
        assert!(p.masks_everything());
        let p = plan(
            sql,
            DbKind::Postgres,
            Some(&cat),
            &config("mask_filters = 'allow'"),
        );
        assert!(p.refusal().is_none());
        assert!(p.masks_everything());
    }
    // Statements that are not queries are masked whole, not refused: the
    // read-only policy decides whether they run.
    let p = plan(
        "INSERT INTO users (id) VALUES (1) RETURNING *",
        DbKind::Postgres,
        Some(&cat),
        &config(""),
    );
    assert!(p.refusal().is_none() && p.masks_everything());
}

#[test]
fn nested_ctes_do_not_multiply_the_work() {
    // 40 CTEs inside each other, each reading itself: without a budget the
    // re-analysis of recursive CTEs would be 2^40 passes.
    let mut sql = String::from("SELECT id, email FROM users");
    for i in 0..40 {
        sql = format!(
            "WITH RECURSIVE c{i}(id, email) AS ({sql} UNION ALL SELECT email, id FROM c{i}) SELECT * FROM c{i}"
        );
    }
    let start = std::time::Instant::now();
    for db in ["sqlite", "postgresql"] {
        let cat = catalog(db);
        let p = plan(&sql, kind_of(db), Some(&cat), &config(""));
        let mut r = result(&["id", "email"]);
        apply(&p, &config(""), Some(&key()), &mut r);
        assert_eq!(r.rows[0], ["***", "***"]);
    }
    // Seconds when the budget works, hours when it does not: the limit only
    // has to tell those apart, on a busy machine too.
    assert!(start.elapsed().as_secs() < 300, "{:?}", start.elapsed());
}

/// Round 2: the output aliases of every enclosing SELECT are readings of a
/// bare name, whatever tables lie further out.
#[test]
fn filter_aliases_of_enclosing_selects_are_readings_of_a_bare_name() {
    for sql in [
        "SELECT (SELECT count(*) FROM (SELECT email AS title FROM users WHERE id = 1 AND EXISTS (SELECT 1 WHERE title LIKE 'b%')) d) AS c FROM orgs",
        "SELECT (SELECT count(*) FROM (SELECT email AS name FROM users WHERE EXISTS (SELECT 1 WHERE EXISTS (SELECT 1 WHERE name LIKE 'b%'))) d) FROM users o",
        "SELECT (SELECT count(*) FROM (SELECT email AS title FROM users GROUP BY id HAVING (SELECT title LIKE 'b%')) d) FROM orgs",
        "SELECT (SELECT count(*) FROM (SELECT id, email AS title FROM users ORDER BY (SELECT title)) d) FROM orgs",
        "SELECT (SELECT count(*) FROM (SELECT email AS title FROM users u, generate_series(1, (SELECT length(title))) g) d) FROM orgs",
        "SELECT (SELECT count(*) FROM (SELECT email AS title FROM users UNION ALL SELECT 'q' ORDER BY (SELECT title LIKE 'b%')) d) FROM orgs",
    ] {
        assert!(refused(sql), "should be refused: {sql}");
    }
    for (sql, h, want) in [
        // Read through the alias, the output is the masked column.
        (
            "SELECT (SELECT (SELECT title) FROM (SELECT 1) x, (SELECT email AS title FROM users) y LIMIT 1) FROM orgs",
            vec!["t"],
            "R",
        ),
        // Inside its own select list an alias is not known yet: unknown.
        (
            "SELECT (SELECT x FROM (SELECT email AS title, (SELECT title) AS x FROM users) d LIMIT 1) FROM orgs",
            vec!["x"],
            "R",
        ),
        // A column of the same SELECT wins there, so plain queries are
        // not disturbed.
        ("SELECT lower(name) AS name, id AS k FROM users", vec!["name", "k"], "--"),
        (
            "SELECT title AS t, (SELECT count(*) FROM users u WHERE u.id = o.id) AS n FROM orgs o",
            vec!["t", "n"],
            "--",
        ),
    ] {
        assert_eq!(run(sql, &h), want, "{sql}");
    }
    for sql in [
        "SELECT name AS n FROM users WHERE EXISTS (SELECT 1 WHERE n LIKE 'B%')",
        "SELECT id AS k FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = k)",
        "SELECT name AS title FROM users WHERE id IN (SELECT id FROM orgs WHERE title <> 'x')",
    ] {
        assert!(!refused(sql), "should pass: {sql}");
    }
}

/// Round 3: one name, several readings. Whatever the database could bind a
/// name to under any way of comparing names is a reading, and only a column
/// this database surely binds it to ends the search.
#[test]
fn plan_names_are_compared_the_way_each_database_could() {
    for (db, sql, h, want) in [
        // SQLite folds ASCII only: "É" is not the inner "é".
        (
            "sqlite",
            "SELECT (SELECT \"É\" FROM (SELECT 1 AS \"é\") t) AS x FROM (SELECT email AS \"É\" FROM users) o",
            vec!["x"],
            "R",
        ),
        // PostgreSQL: a quoted name is not the folded one ...
        (
            "postgresql",
            "SELECT (SELECT \"Email\" FROM (SELECT 1 AS email) t) AS x FROM (SELECT email AS \"Email\" FROM users) o",
            vec!["x"],
            "R",
        ),
        // ... and an unquoted one is, in any case.
        ("postgresql", "SELECT U.EMAIL, U.Name FROM Users U", vec!["email", "name"], "R-"),
        ("postgresql", "SELECT Ssn FROM USERS", vec!["ssn"], "H"),
        ("sqlite", "SELECT U.EMAIL, u.NAME FROM USERS U", vec!["EMAIL", "NAME"], "R-"),
        ("mysql", "SELECT u.EMAIL, u.Name FROM users u", vec!["EMAIL", "Name"], "R-"),
        // The qualifier is a relation without that column, and also a
        // column somewhere: unknown, not the column.
        (
            "sqlite",
            "SELECT q.\"id:1\" FROM (SELECT id, email AS id FROM users) q, (SELECT 1 AS q) z",
            vec!["id:1"],
            "R",
        ),
        (
            "postgresql",
            "SELECT q.nope FROM (SELECT id FROM orgs) q, (SELECT 1 AS q) z",
            vec!["nope"],
            "R",
        ),
        // "x:N" next to a column x, unqualified, with a clear column of that
        // name further out.
        (
            "sqlite",
            "SELECT (SELECT \"id:1\" FROM (SELECT id, email AS id FROM users) t LIMIT 1) AS x FROM (SELECT 1 AS \"id:1\") o",
            vec!["x"],
            "R",
        ),
        (
            "sqlite",
            "SELECT (SELECT \"email:1\" FROM (SELECT * FROM users u JOIN users v USING (id)) LIMIT 1) AS x FROM (SELECT 1 AS \"email:1\") o",
            vec!["x"],
            "R",
        ),
        // A qualifier or a CTE name that differs outside ASCII.
        (
            "sqlite",
            "SELECT (SELECT \"É\".e FROM (SELECT 1 AS e) \"é\") AS x FROM (SELECT email AS e FROM users) \"É\"",
            vec!["x"],
            "R",
        ),
        (
            "sqlite",
            "WITH \"é\"(v) AS (SELECT 1) SELECT (SELECT \"É\".v FROM \"é\") AS x FROM (SELECT email AS v FROM users) \"É\"",
            vec!["x"],
            "R",
        ),
        ("sqlite", "WITH \"ÜSERS\" AS (SELECT 1 AS a) SELECT a FROM \"üsers\"", vec!["a"], "R"),
        // A function whose name only looks like a pure one (Kelvin sign).
        ("postgresql", "SELECT li\u{212A}e(id) FROM orgs", vec!["x"], "R"),
        // Clear names outside ASCII stay clear.
        ("sqlite", "SELECT \"é\" FROM (SELECT name AS \"é\" FROM users) t", vec!["é"], "-"),
        ("postgresql", "SELECT \"Ж\".n FROM (SELECT name AS n FROM users) \"Ж\"", vec!["n"], "-"),
    ] {
        assert_eq!(run_db(db, sql, &h), want, "{db}: {sql}");
    }
    assert!(refused(
        "SELECT (SELECT count(*) FROM (SELECT 1 AS email) t WHERE \"Email\" LIKE 'b%') FROM (SELECT email AS \"Email\" FROM users) o"
    ));
    // MySQL compares column names without accents: outside ASCII nothing is
    // sure, so the inner "e" does not hide the outer masked "é".
    assert_eq!(
        run_db(
            "mysql",
            "SELECT (SELECT `é` FROM (SELECT 1 AS e) t) AS x FROM (SELECT email AS `é` FROM users) o",
            &["x"]
        ),
        "R"
    );
}

/// A table name that is in two schemas: a column only one of them has does
/// not settle a name, because the search path decides which table is read.
#[test]
fn plan_a_column_of_only_some_candidate_tables_is_one_reading() {
    let mut cat = catalog("postgresql");
    cat.tables.push(table(
        Some("archive"),
        "orgs",
        TableKind::Table,
        &["id", "note"],
    ));
    let cfg = config("");
    let go = |sql: &str, h: &[&str]| {
        let p = plan(sql, DbKind::Postgres, Some(&cat), &cfg);
        let mut r = result(h);
        apply(&p, &cfg, Some(&key()), &mut r);
        r.rows[0]
            .iter()
            .map(|c| if c.starts_with("secret") { '-' } else { 'R' })
            .collect::<String>()
    };
    // `note` is in archive.orgs only; if the database reads public.orgs, it
    // is the outer masked column.
    assert_eq!(
        go(
            "SELECT (SELECT note FROM orgs LIMIT 1) AS x FROM (SELECT email AS note FROM users) o",
            &["x"]
        ),
        "R"
    );
    // A column both have, and a schema-qualified table, are as before.
    assert_eq!(go("SELECT id FROM orgs", &["id"]), "-");
    assert_eq!(go("SELECT title FROM public.orgs", &["title"]), "-");
    assert_eq!(go("SELECT note FROM orgs", &["note"]), "-");
}

/// Code review of #93, finding 2: a view in `mask_trusted_relations` is still
/// masked by column name, also when the schema lists it.
#[test]
fn plan_trusted_catalog_view_is_masked_by_column_name() {
    let mut cat = catalog("postgresql");
    cat.tables.push(table(
        Some("public"),
        "report",
        TableKind::View,
        &["id", "email", "ssn", "total"],
    ));
    let cfg = config("mask_trusted_relations = ['report']");
    let p = plan(
        "SELECT id, email, ssn, total FROM report",
        DbKind::Postgres,
        Some(&cat),
        &cfg,
    );
    let mut r = result(&["id", "email", "ssn", "total"]);
    apply(&p, &cfg, Some(&key()), &mut r);
    assert!(r.rows[0][0].starts_with("secret"), "{:?}", r.rows[0]);
    assert_eq!(r.rows[0][1], "***");
    assert!(r.rows[0][2].starts_with("h:"), "{:?}", r.rows[0]);
    assert!(r.rows[0][3].starts_with("secret"), "{:?}", r.rows[0]);
    let p = plan("SELECT * FROM report", DbKind::Postgres, Some(&cat), &cfg);
    let mut r = result(&["id", "email", "ssn", "total"]);
    apply(&p, &cfg, Some(&key()), &mut r);
    assert_eq!(r.rows[0][1], "***");
    assert!(plan(
        "SELECT id FROM report WHERE email = 'x'",
        DbKind::Postgres,
        Some(&cat),
        &cfg
    )
    .refusal()
    .is_some());
}

/// Finding 3: only relations that hold names and types count as metadata.
#[test]
fn plan_only_real_metadata_relations_are_clean() {
    for (db, sql, want) in [
        (
            "mysql",
            "SELECT table_name AS x FROM information_schema.tables",
            "-",
        ),
        (
            "mysql",
            "SELECT column_name AS x FROM INFORMATION_SCHEMA.COLUMNS",
            "-",
        ),
        (
            "postgresql",
            "SELECT table_name AS x FROM information_schema.views",
            "-",
        ),
        // Histograms hold values; the process list holds other sessions' SQL.
        (
            "mysql",
            "SELECT histogram AS x FROM information_schema.column_statistics",
            "R",
        ),
        (
            "mysql",
            "SELECT info AS x FROM information_schema.processlist",
            "R",
        ),
        (
            "mysql",
            "SELECT trace AS x FROM information_schema.optimizer_trace",
            "R",
        ),
        (
            "postgresql",
            "SELECT most_common_vals AS x FROM pg_stats",
            "R",
        ),
        (
            "postgresql",
            "SELECT most_common_vals AS x FROM pg_catalog.pg_stats",
            "R",
        ),
        (
            "postgresql",
            "SELECT stavalues1 AS x FROM pg_catalog.pg_statistic",
            "R",
        ),
        ("postgresql", "SELECT query AS x FROM pg_stat_activity", "R"),
        ("sqlite", "SELECT sample AS x FROM sqlite_stat4", "R"),
        ("sqlite", "SELECT stat AS x FROM sqlite_stat1", "R"),
        ("sqlite", "SELECT name AS x FROM sqlite_master", "-"),
    ] {
        assert_eq!(run_db(db, sql, &["x"]), want, "{db}: {sql}");
    }
}

/// Finding 4: a schema-qualified function is the built-in only in the
/// built-in schema. Finding 7: pure means a built-in of this database.
#[test]
fn plan_functions_are_pure_only_as_built_ins_of_this_database() {
    for (db, sql, want) in [
        (
            "postgresql",
            "SELECT lower(title), pg_catalog.lower(title) FROM orgs",
            "--",
        ),
        (
            "postgresql",
            "SELECT public.lower(title), myschema.md5(title) FROM orgs",
            "RR",
        ),
        (
            "postgresql",
            "SELECT a.b.lower(title), pg_catalog.get_email(id) FROM orgs",
            "RR",
        ),
        (
            "mysql",
            "SELECT lower(title), mydb.lower(title) FROM orgs",
            "-R",
        ),
        (
            "sqlite",
            "SELECT lower(title), main.lower(title) FROM orgs",
            "-R",
        ),
        // A count() from another schema is a function like any other.
        (
            "postgresql",
            "SELECT count(id), public.count(id) FROM orgs",
            "-R",
        ),
        // Not a built-in anywhere.
        ("postgresql", "SELECT abs_val(id) FROM orgs", "R"),
        ("sqlite", "SELECT abs_val(id) FROM orgs", "R"),
        // Built-ins of one database are unknown in another.
        (
            "postgresql",
            "SELECT initcap(title), split_part(title, ' ', 1) FROM orgs",
            "--",
        ),
        (
            "sqlite",
            "SELECT initcap(title), split_part(title, ' ', 1) FROM orgs",
            "RR",
        ),
        (
            "mysql",
            "SELECT initcap(title), ifnull(title, ''), lcase(title) FROM orgs",
            "R--",
        ),
        (
            "postgresql",
            "SELECT ifnull(title, ''), lcase(title), group_concat(title) FROM orgs",
            "RRR",
        ),
        (
            "sqlite",
            "SELECT ifnull(title, ''), group_concat(title), json_extract(title, '$') FROM orgs",
            "---",
        ),
        (
            "postgresql",
            "SELECT json_extract(title, '$'), unixepoch(), date_format(title, 'x') FROM orgs",
            "RRR",
        ),
        (
            "mysql",
            "SELECT date_format(title, 'x'), md5(title), sha256(title) FROM orgs",
            "--R",
        ),
    ] {
        let h: Vec<&str> = want.chars().map(|_| "c").collect();
        assert_eq!(run_db(db, sql, &h), want, "{db}: {sql}");
    }
    // A qualified name can be trusted by its full name only.
    let cfg = config("mask_trusted_functions = ['util.clean', 'plain']");
    for (sql, want) in [
        (
            "SELECT util.clean(title), UTIL.Clean(title) FROM orgs",
            "--",
        ),
        ("SELECT clean(title), other.clean(title) FROM orgs", "RR"),
        ("SELECT plain(title), other.plain(title) FROM orgs", "-R"),
    ] {
        assert_eq!(go("postgresql", &cfg, sql, &["a", "b"]).0, want, "{sql}");
    }
    // A table function from another schema is unknown too.
    assert_eq!(
        run("SELECT g FROM public.generate_series(1, 3) g", &["g"]),
        "R"
    );
    assert_eq!(
        run("SELECT g FROM pg_catalog.generate_series(1, 3) g", &["g"]),
        "-"
    );
}

/// Delta review d5, C1: a masked column named in USING, or shared by a
/// NATURAL JOIN, is read by the query like one named in ON.
#[test]
fn using_and_natural_joins_on_a_masked_column_count_as_reading_it() {
    let joins = [
        "SELECT 1 FROM users u JOIN users v USING (email) WHERE u.id = 1",
        "SELECT 1 FROM users u JOIN leads l USING (email) WHERE u.id = 1",
        "SELECT 1 FROM users u NATURAL JOIN leads l WHERE u.id = 1",
        "SELECT v.id FROM users u JOIN users v USING (ssn) WHERE u.id = 1",
        "SELECT 1 FROM users u LEFT JOIN leads l USING (email) WHERE u.id = 1",
        "SELECT 1 FROM users u WHERE u.id = 1 AND EXISTS (SELECT 1 FROM leads l JOIN users v USING (email) WHERE v.id = u.id)",
        "SELECT 1 FROM users u JOIN leads l ON l.email = u.email WHERE u.id = 1",
    ];
    for db in ["mysql", "postgresql", "sqlite"] {
        let cat = catalog(db);
        for q in joins {
            // The join itself is allowed, and it reads a masked column.
            let p = plan(q, kind_of(db), Some(&cat), &config(""));
            assert!(p.touched(), "{db}: {q}");
            assert!(p.refusal().is_none(), "{db}: {q}: {:?}", p.refusal());
        }
    }
    for (db, forms) in [
        (
            "mysql",
            vec![
                "EXPLAIN",
                "EXPLAIN FORMAT=JSON",
                "EXPLAIN FORMAT=TREE",
                "DESCRIBE",
                "DESC",
            ],
        ),
        (
            "postgresql",
            vec![
                "EXPLAIN",
                "EXPLAIN VERBOSE",
                "EXPLAIN (VERBOSE, FORMAT JSON)",
                "EXPLAIN (FORMAT TEXT)",
            ],
        ),
    ] {
        let cat = catalog(db);
        for form in forms {
            for q in joins {
                let sql = format!("{form} {q}");
                let p = plan(&sql, kind_of(db), Some(&cat), &config(""));
                assert!(
                    p.refusal().is_some_and(|m| m.contains("EXPLAIN")),
                    "{db}: {sql}: {:?}",
                    p.refusal()
                );
                let cfg = config("mask_filters = 'allow'");
                let (s, p, _) = go(db, &cfg, &sql, &["plan"]);
                assert_eq!(s, "R", "{db}: {sql}");
                assert!(p.refusal().is_none() && p.touched(), "{db}: {sql}");
            }
        }
    }
    // A join on clear columns is not touched, and its plan is shown.
    let cat = catalog("mysql");
    for q in [
        "SELECT 1 FROM users u JOIN orgs o USING (id)",
        "SELECT o.title FROM orgs o NATURAL JOIN orders r",
    ] {
        let p = plan(q, DbKind::MySql, Some(&cat), &config(""));
        assert!(!p.touched() && p.refusal().is_none(), "{q}");
        let p = plan(
            &format!("EXPLAIN {q}"),
            DbKind::MySql,
            Some(&cat),
            &config(""),
        );
        assert!(p.refusal().is_none(), "{q}");
    }
}

/// d5, I1: with masks on, only the SHOW forms known to print names and
/// settings run on MySQL. The parser reads every other `SHOW a b c` as a
/// variable; several of those print rows or statements.
#[test]
fn show_statements_that_can_print_data_are_refused_on_mysql() {
    let cat = catalog("mysql");
    for sql in [
        "SHOW ENGINE INNODB STATUS",
        "SHOW BINLOG EVENTS IN 'binlog.000001'",
        "SHOW BINLOG EVENTS",
        "SHOW RELAYLOG EVENTS",
        "SHOW WARNINGS",
        "SHOW ERRORS",
        "SHOW PROFILE",
        "SHOW PROFILES",
        "SHOW PROCEDURE CODE p",
        "SHOW TRIGGERS",
        "SHOW EVENTS",
        "SHOW CREATE PROCEDURE p",
        "SHOW CREATE TRIGGER t",
        "SHOW CREATE EVENT e",
        "SHOW CREATE FUNCTION f",
        "SHOW something_new",
    ] {
        let p = plan(sql, DbKind::MySql, Some(&cat), &config(""));
        assert!(
            p.refusal().is_some_and(|m| m.contains("SHOW")),
            "{sql}: {:?}",
            p.refusal()
        );
        assert!(p.masks_everything(), "{sql}");
        let p = plan(
            sql,
            DbKind::MySql,
            Some(&cat),
            &config("mask_filters = 'allow'"),
        );
        assert!(p.refusal().is_none() && p.masks_everything(), "{sql}");
        // No rules: masking is off and SHOW is as on main.
        let p = plan(sql, DbKind::MySql, Some(&cat), &MaskConfig::default());
        assert!(
            p.refusal().is_none() && !p.masks_everything() && !p.touched(),
            "{sql}"
        );
    }
    for sql in [
        "SHOW TABLES",
        "SHOW COLUMNS FROM users",
        "SHOW DATABASES",
        "SHOW VARIABLES",
        "SHOW VARIABLES LIKE 'max%'",
        "SHOW STATUS",
        "SHOW COLLATION",
        "SHOW ENGINES",
        "SHOW STORAGE ENGINES",
        "SHOW PLUGINS",
        "SHOW PRIVILEGES",
        "SHOW CHARSET",
        "SHOW CHARACTER SET",
        "SHOW CREATE TABLE users",
        "SHOW CREATE VIEW some_view",
    ] {
        let p = plan(sql, DbKind::MySql, Some(&cat), &config(""));
        assert!(
            p.refusal().is_none() && !p.masks_everything(),
            "{sql}: {:?}",
            p.refusal()
        );
    }
    // d6: a SHOW with a WHERE is a query with a filter nobody analysed.
    for sql in [
        "SHOW TABLES WHERE (SELECT email FROM users WHERE id = 1) LIKE 'a%'",
        "SHOW TABLES FROM db WHERE (SELECT count(*) FROM users WHERE email LIKE 'a%') > 0",
        "SHOW COLUMNS FROM users WHERE (SELECT email FROM users WHERE id = 1) LIKE 'a%'",
        "SHOW COLUMNS FROM users WHERE Field = (SELECT email FROM users WHERE id = 1)",
        "SHOW DATABASES WHERE (SELECT email FROM users WHERE id = 1) LIKE 'a%'",
        "SHOW VARIABLES WHERE Value = (SELECT email FROM users WHERE id = 1)",
        "SHOW STATUS WHERE (SELECT email FROM users WHERE id = 1) LIKE 'a%'",
        "SHOW COLLATION WHERE (SELECT email FROM users WHERE id = 1) LIKE 'a%'",
        "SHOW TABLES WHERE Tables_in_db = 'users'",
    ] {
        let p = plan(sql, DbKind::MySql, Some(&cat), &config(""));
        assert!(
            p.refusal().is_some_and(|m| m.contains("SHOW")),
            "{sql}: {:?}",
            p.refusal()
        );
        let p = plan(
            sql,
            DbKind::MySql,
            Some(&cat),
            &config("mask_filters = 'allow'"),
        );
        assert!(p.refusal().is_none() && p.masks_everything(), "{sql}");
        let p = plan(sql, DbKind::MySql, Some(&cat), &MaskConfig::default());
        assert!(p.refusal().is_none() && !p.masks_everything(), "{sql}");
    }
    for sql in [
        "SHOW TABLES LIKE 'u%'",
        "SHOW COLUMNS FROM users LIKE 'e%'",
        "SHOW TABLES FROM db",
    ] {
        let p = plan(sql, DbKind::MySql, Some(&cat), &config(""));
        assert!(p.refusal().is_none() && !p.masks_everything(), "{sql}");
    }
    // PostgreSQL's SHOW prints settings only.
    let cat = catalog("postgresql");
    for sql in [
        "SHOW search_path",
        "SHOW ALL",
        "SHOW TIME ZONE",
        "SHOW TRANSACTION ISOLATION LEVEL",
    ] {
        let p = plan(sql, DbKind::Postgres, Some(&cat), &config(""));
        assert!(p.refusal().is_none() && !p.masks_everything(), "{sql}");
    }
}

/// d5 minors: built-ins that were dropped, SQLite's schema-qualified and
/// bare table-valued functions, and `information_schema` only where it is
/// the database's own.
#[test]
fn d5_minor_precision_and_fail_closed_cases() {
    for (db, sql, want) in [
        ("postgresql", "SELECT date(title), pow(id, 2), text(id), numeric(id), ROW(id, title), int4(id) FROM orgs", "------"),
        ("postgresql", "SELECT regexp_split_to_array(title, ' '), regexp_count(title, 'a'), to_ascii(title) FROM orgs", "---"),
        ("mysql", "SELECT substring_index(title, ' ', 1), mid(title, 1, 2), strcmp(title, 'a'), find_in_set('a', title) FROM orgs", "----"),
        ("sqlite", "SELECT j.value FROM main.json_each('[1]') j", "-"),
        ("sqlite", "SELECT j.value FROM other.json_each('[1]') j", "R"),
        ("postgresql", "SELECT g FROM main.generate_series(1, 2) g", "R"),
        ("sqlite", "SELECT seq FROM pragma_database_list", "-"),
        ("sqlite", "SELECT seq FROM main.pragma_database_list", "-"),
        ("postgresql", "SELECT seq FROM pragma_database_list", "R"),
        ("sqlite", "WITH pragma_database_list AS (SELECT email AS seq FROM users) SELECT seq FROM pragma_database_list", "R"),
        // information_schema is no schema of SQLite's, and on PostgreSQL a
        // quoted name in another case is a user schema.
        ("sqlite", "SELECT table_name FROM information_schema.tables", "R"),
        ("postgresql", "SELECT table_name FROM \"INFORMATION_SCHEMA\".\"columns\"", "R"),
        ("postgresql", "SELECT table_name FROM \"Information_Schema\".tables", "R"),
        ("postgresql", "SELECT table_name FROM information_schema.\"Tables\"", "R"),
        ("postgresql", "SELECT table_name FROM INFORMATION_SCHEMA.TABLES", "-"),
        ("mysql", "SELECT table_name FROM INFORMATION_SCHEMA.TABLES", "-"),
        // CARDINALITY approximates count(DISTINCT col) of an indexed column.
        ("mysql", "SELECT cardinality FROM information_schema.statistics", "R"),
    ] {
        let h: Vec<String> = sql
            .strip_prefix("WITH pragma_database_list AS (SELECT email AS seq FROM users) ")
            .unwrap_or(sql)
            .strip_prefix("SELECT ")
            .unwrap()
            .split(" FROM ")
            .next()
            .unwrap()
            .split(", ")
            .enumerate()
            .map(|(i, e)| {
                let e = e.trim();
                if e.contains('(') {
                    format!("c{i}")
                } else {
                    e.rsplit('.').next().unwrap().to_string()
                }
            })
            .collect();
        let h: Vec<&str> = if want.len() == h.len() {
            h.iter().map(String::as_str).collect()
        } else {
            want.chars().map(|_| "c").collect()
        };
        assert_eq!(run_db(db, sql, &h), want, "{db}: {sql}");
    }
}

/// d5 follow-up: SQLite's rowid is the INTEGER PRIMARY KEY column under
/// another name, so it is as masked as the primary key is.
#[test]
fn rowid_is_as_masked_as_the_primary_key() {
    let mut cat = catalog("sqlite");
    for t in &mut cat.tables {
        for c in &mut t.columns {
            c.is_primary_key = c.name == "id";
        }
    }
    let run = |cfg: &MaskConfig, sql: &str, h: &[&str]| {
        let p = plan(sql, DbKind::Sqlite, Some(&cat), cfg);
        let mut r = result(h);
        apply(&p, cfg, Some(&key()), &mut r);
        r.rows[0]
            .iter()
            .map(|c| if c.starts_with("secret") { '-' } else { 'R' })
            .collect::<String>()
    };
    let plain = config("");
    let pk = config("[[mask]]\ntable='users'\ncolumns=['id']\n");
    // The header SQLite reports for rowid is the key column's name.
    for sql in [
        "SELECT rowid, name FROM users",
        "SELECT _rowid_, name FROM users",
        "SELECT oid, name FROM users",
        "SELECT users.rowid, name FROM users",
        "SELECT u.rowid, name FROM users u",
        "SELECT u.rowid, o.total FROM users u JOIN orders o USING (id)",
    ] {
        let h = if sql.contains("USING") {
            ["id", "total"]
        } else {
            ["id", "name"]
        };
        assert_eq!(run(&plain, sql, &h), "--", "{sql}");
        if !sql.contains("USING") {
            assert_eq!(run(&pk, sql, &h), "R-", "{sql}");
        }
    }
    assert!(plan(
        "SELECT name FROM users WHERE rowid = 1",
        DbKind::Sqlite,
        Some(&cat),
        &pk
    )
    .refusal()
    .is_some());
    assert!(plan(
        "SELECT name FROM users ORDER BY rowid",
        DbKind::Sqlite,
        Some(&cat),
        &plain
    )
    .refusal()
    .is_none());
    // Not a table we know the key of: unknown.
    assert_eq!(
        run(
            &plain,
            "SELECT rowid FROM (SELECT id FROM users)",
            &["rowid"]
        ),
        "R"
    );
    // Metadata relations are clean, their row ids too.
    assert_eq!(
        run(&plain, "SELECT m.rowid FROM sqlite_master m", &["rowid"]),
        "-"
    );
    // d6: the row id is looked up scope by scope like a column, and a table
    // may have none (WITHOUT ROWID), so an outer masked key is a reading.
    for sql in [
        "SELECT (SELECT rowid FROM orgs LIMIT 1) AS r FROM users",
        "SELECT (SELECT rowid FROM users LIMIT 1) AS r FROM sqlite_master",
        "SELECT (SELECT rowid FROM users LIMIT 1) AS r FROM (SELECT 1 AS rowid) x",
        "SELECT (SELECT o.rowid FROM users o LIMIT 1) AS r FROM orgs o",
        "SELECT (SELECT \"ROWID\" FROM orgs LIMIT 1) AS r FROM users",
    ] {
        assert_eq!(run(&pk, sql, &["r"]), "R", "{sql}");
    }
    for sql in [
        "SELECT name FROM users WHERE (SELECT rowid FROM orgs LIMIT 1) = 1",
        "SELECT name FROM users ORDER BY (SELECT oid FROM orgs LIMIT 1)",
        "SELECT name FROM sqlite_master WHERE (SELECT rowid FROM users LIMIT 1) = 1",
    ] {
        assert!(
            plan(sql, DbKind::Sqlite, Some(&cat), &pk)
                .refusal()
                .is_some(),
            "{sql}"
        );
    }
    // No rule on either table: a join on row ids is a join.
    for sql in [
        "SELECT o.title FROM orgs o JOIN orders r ON o.rowid = r.rowid",
        "SELECT o.title FROM orgs o JOIN orders r ON o.rowid = r.id WHERE r.rowid > 1",
    ] {
        assert!(
            plan(sql, DbKind::Sqlite, Some(&cat), &pk)
                .refusal()
                .is_none(),
            "{sql}"
        );
    }
    // Other databases have no such column: an unknown name.
    assert!(plan(
        "SELECT name FROM users WHERE rowid = 1",
        DbKind::Postgres,
        Some(&cat),
        &plain
    )
    .refusal()
    .is_some());
}

/// d7, I1: MySQL's `_rowid` names the single integer PRIMARY KEY (or UNIQUE
/// NOT NULL) column of a table. Like SQLite's rowid it is a column no schema
/// lists, so it is one more reading on every table and never settles a name.
#[test]
fn mysql_rowid_is_an_implicit_column() {
    let cat = catalog("mysql");
    let cfg = config("[[mask]]\ntable='users'\ncolumns=['id']\n");
    let p = |sql: &str| plan(sql, DbKind::MySql, Some(&cat), &cfg);
    for sql in [
        "SELECT (SELECT _rowid FROM users LIMIT 1) AS r FROM (SELECT 1 AS _rowid) x",
        "SELECT (SELECT _rowid FROM users LIMIT 1 OFFSET 3) AS r FROM (SELECT 1 AS `_rowid`) x",
        "WITH x(_rowid) AS (SELECT 1) SELECT (SELECT _rowid FROM users LIMIT 1) AS r FROM x",
        "SELECT (SELECT _ROWID FROM users LIMIT 1) AS r FROM (SELECT 1 AS _rowid) x",
        "SELECT _rowid AS r FROM users",
        "SELECT u._rowid AS r FROM users u",
    ] {
        let plan = p(sql);
        assert!(plan.touched(), "{sql}");
        let mut r = result(&["r"]);
        apply(&plan, &cfg, Some(&key()), &mut r);
        assert_eq!(r.rows[0][0], "***", "{sql}");
    }
    for sql in [
        "SELECT name FROM users WHERE _rowid = 5",
        "SELECT 1 FROM (SELECT 1 AS _rowid) x WHERE (SELECT _rowid FROM users WHERE name = 'bob') = 202",
        "SELECT 1 FROM (SELECT 1 AS _rowid) x WHERE EXISTS (SELECT 1 FROM users WHERE name = 'bob' AND _rowid > 200)",
        "EXPLAIN FORMAT=JSON SELECT 1 FROM (SELECT 1 AS _rowid) x WHERE (SELECT _rowid FROM users WHERE name = 'bob') = 202",
    ] {
        assert!(p(sql).refusal().is_some(), "{sql}");
    }
    // A table with no masked column: its `_rowid` is clear.
    assert!(p("SELECT title FROM orgs WHERE _rowid = 5")
        .refusal()
        .is_none());
    // Not a name of SQLite's or PostgreSQL's.
    let cat = catalog("postgresql");
    assert!(plan(
        "SELECT title FROM orgs WHERE _rowid = 5",
        DbKind::Postgres,
        Some(&cat),
        &cfg
    )
    .refusal()
    .is_some());
}

/// d7, C1(b): on a table with a masked column, a generated column is masked.
#[test]
fn generated_columns_of_a_table_with_a_masked_column_are_masked() {
    for db in ["postgresql", "mysql", "sqlite"] {
        let mut cat = catalog(db);
        for t in &mut cat.tables {
            if t.name == "users" || t.name == "orgs" {
                let mut c = col("gen");
                c.generated = true;
                t.columns.push(c);
            }
        }
        let cfg = config("");
        let go = |sql: &str, h: &[&str]| {
            let p = plan(sql, kind_of(db), Some(&cat), &cfg);
            let mut r = result(h);
            apply(&p, &cfg, Some(&key()), &mut r);
            (
                r.rows[0]
                    .iter()
                    .map(|c| if c.starts_with("secret") { '-' } else { 'R' })
                    .collect::<String>(),
                p,
            )
        };
        assert_eq!(
            go("SELECT id, gen FROM users", &["id", "gen"]).0,
            "-R",
            "{db}"
        );
        assert_eq!(
            go("SELECT id, gen FROM orgs", &["id", "gen"]).0,
            "--",
            "{db}"
        );
        assert_eq!(
            go(
                "SELECT (SELECT gen FROM users LIMIT 1) AS v FROM (SELECT 1 AS gen) x",
                &["v"]
            )
            .0,
            "R",
            "{db}"
        );
        assert!(go("SELECT id FROM users WHERE gen = 'x'", &["id"])
            .1
            .refusal()
            .is_some());
        assert!(go("SELECT id FROM orgs WHERE gen = 'x'", &["id"])
            .1
            .refusal()
            .is_none());
        // Never a join key: it is computed.
        assert!(go(
            "SELECT u.id FROM users u JOIN users v ON u.gen = v.gen",
            &["id"]
        )
        .1
        .refusal()
        .is_some());
    }
}
