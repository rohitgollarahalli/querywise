//! Advice, not a gate: does the connected database role have more power than
//! a read-only session needs? Safe mode is the second line of defence; a role
//! that cannot write is the first. This module asks the server what the
//! session could do and says so once.
//!
//! PostgreSQL only for now. The check is one read-only SELECT over the
//! catalogs (plus a second one for example table names, only when a table
//! privilege is found), run under the shorter of 5 seconds and the query timeout. It never changes the session and
//! never fails startup: if it cannot run, the answer is `Unchecked`.

use super::Database;

/// Where to read about setting up a role that cannot write.
pub const READ_ONLY_ROLE_GUIDE: &str =
    "https://github.com/rohitgollarahalli/querywise/blob/main/docs/mcp-clients.md#use-a-read-only-role";

/// How long startup waits for the role check.
const ROLE_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// What the check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleCheck {
    /// The role cannot write (as far as the check can tell).
    ReadOnly,
    /// The role can write; one sentence per reason.
    CanWrite(Vec<String>),
    /// The check could not run (error, timeout, unexpected answer).
    Unchecked,
    /// Nothing to check for this database type yet (MySQL, SQLite).
    NotApplicable,
}

impl RoleCheck {
    /// The one line to show a person, or `None` when there is nothing to say.
    /// Never contains the connection URL or password.
    pub fn message(&self) -> Option<String> {
        match self {
            RoleCheck::CanWrite(reasons) => Some(format!(
                "the database role can write ({}). Safe mode still refuses writes, but a read-only role is the real boundary: {}",
                reasons.join("; "),
                READ_ONLY_ROLE_GUIDE
            )),
            RoleCheck::Unchecked => Some("could not check role privileges".to_string()),
            RoleCheck::ReadOnly | RoleCheck::NotApplicable => None,
        }
    }
}

/// The tables the role can see, shared by both queries. System, toast and
/// temporary schemas are skipped and the schema must be usable.
macro_rules! vis_cte {
    () => {
        "WITH vis AS (SELECT c.oid AS oid, n.nspname AS sch, c.relname AS rel \
  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
  WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') \
    AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
    AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp\\_%' \
    AND n.nspname NOT LIKE 'pg\\_toast\\_temp\\_%' \
    AND has_schema_privilege(n.oid, 'USAGE')) "
    };
}

/// The main catalog query: one row, every column text. Columns, in order:
/// 0 superuser, 1 member of pg_write_all_data (inherited),
/// 2-5 INSERT / UPDATE / DELETE / TRUNCATE on some visible table,
/// 6 CREATE on the database, 7 CREATE on some schema.
///
/// BYPASSRLS is not asked: it only widens what a SELECT can read, it writes
/// nothing.
///
/// Both `current_user` and `session_user` count for the role attributes, so a
/// session that did `SET ROLE` to a weaker role (or the reverse) is not
/// fooled. Table and schema privileges are those of `current_user`, which is
/// what the server enforces and includes privileges inherited through role
/// membership. INSERT and UPDATE use `has_any_column_privilege`, true for a
/// table-level grant or a grant on any single column.
///
/// Each of the four table flags is an `EXISTS` over the visible tables, so it
/// stops at the first table that has the privilege. A role that cannot write
/// still has to check every table, once per flag (four passes, each a cheap
/// privilege lookup); a role that can write stops early. `EXISTS` is false,
/// never NULL, on an empty catalog. The example table names are a second
/// query (`POSTGRES_EXAMPLES_SQL`), run only when a table flag is true.
const POSTGRES_ROLE_SQL: &str = concat!(
    vis_cte!(),
    "\
SELECT \
 CAST(COALESCE((SELECT bool_or(rolsuper) FROM pg_roles WHERE rolname IN (current_user, session_user)), false) \
   OR current_setting('is_superuser') = 'on' AS TEXT), \
 CAST(COALESCE((SELECT bool_or(pg_has_role(u.rolname, w.oid, 'USAGE')) \
   FROM pg_roles w, pg_roles u \
   WHERE w.rolname = 'pg_write_all_data' AND u.rolname IN (current_user, session_user)), false) AS TEXT), \
 CAST(EXISTS (SELECT 1 FROM vis WHERE has_any_column_privilege(oid, 'INSERT')) AS TEXT), \
 CAST(EXISTS (SELECT 1 FROM vis WHERE has_any_column_privilege(oid, 'UPDATE')) AS TEXT), \
 CAST(EXISTS (SELECT 1 FROM vis WHERE has_table_privilege(oid, 'DELETE')) AS TEXT), \
 CAST(EXISTS (SELECT 1 FROM vis WHERE has_table_privilege(oid, 'TRUNCATE')) AS TEXT), \
 CAST(has_database_privilege(current_database(), 'CREATE') AS TEXT), \
 CAST(EXISTS (SELECT 1 FROM pg_namespace n \
   WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') \
     AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp\\_%' \
     AND n.nspname NOT LIKE 'pg\\_toast\\_temp\\_%' \
     AND has_schema_privilege(n.oid, 'CREATE')) AS TEXT)"
);

/// Up to three tables the role can write, one text value. Run only after
/// `POSTGRES_ROLE_SQL` found a table privilege, so a read-only role never pays
/// for it. It stops at the third hit. The tables are arbitrary: there is no
/// ORDER BY because sorting would force a full pass over every table.
const POSTGRES_EXAMPLES_SQL: &str = concat!(
    vis_cte!(),
    "\
SELECT COALESCE(string_agg(x, ', '), '') FROM (SELECT sch || '.' || rel AS x FROM vis \
   WHERE has_any_column_privilege(oid, 'INSERT') OR has_any_column_privilege(oid, 'UPDATE') \
     OR has_table_privilege(oid, 'DELETE') OR has_table_privilege(oid, 'TRUNCATE') \
   LIMIT 3) e"
);

/// Turns the one result row into a verdict. `None` if the row is not the
/// shape the query returns (then the caller says `Unchecked`).
pub(crate) fn decide(row: &[String]) -> Option<RoleCheck> {
    if row.len() != 9 {
        return None;
    }
    let flag = |i: usize| -> Option<bool> {
        match row[i].as_str() {
            "true" | "t" | "1" => Some(true),
            "false" | "f" | "0" => Some(false),
            _ => None,
        }
    };
    let mut flags = [false; 8];
    for (i, f) in flags.iter_mut().enumerate() {
        *f = flag(i)?;
    }
    let [superuser, write_all, ins, upd, del, trunc, db_create, schema_create] = flags;

    let mut reasons = Vec::new();
    if superuser {
        reasons.push("superuser".to_string());
    }
    if write_all {
        reasons.push("member of pg_write_all_data".to_string());
    }
    let tables: Vec<&str> = [
        (ins, "INSERT"),
        (upd, "UPDATE"),
        (del, "DELETE"),
        (trunc, "TRUNCATE"),
    ]
    .iter()
    .filter(|(on, _)| *on)
    .map(|(_, name)| *name)
    .collect();
    if !tables.is_empty() {
        let examples = clean(&row[8]);
        let mut s = format!("{} on tables", tables.join("/"));
        if !examples.is_empty() {
            s.push_str(&format!(" such as {examples}"));
        }
        reasons.push(s);
    }
    if db_create {
        reasons.push("CREATE on the database".to_string());
    }
    if schema_create {
        reasons.push("CREATE on a schema".to_string());
    }
    Some(if reasons.is_empty() {
        RoleCheck::ReadOnly
    } else {
        RoleCheck::CanWrite(reasons)
    })
}

/// Table names are data from the server and the message goes to a terminal:
/// drop control characters (escape sequences), bidi controls, zero-width and
/// other format characters, and cap the length.
fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !is_invisible_format(*c))
        .take(200)
        .collect::<String>()
}

/// Unicode general category Cf (format), Zl and Zp: invisible characters that
/// can reorder or hide text in a terminal. Written as a range table (Unicode
/// 16) to avoid a new dependency; `c.is_control()` covers Cc.
fn is_invisible_format(c: char) -> bool {
    const RANGES: &[(u32, u32)] = &[
        (0x00AD, 0x00AD),
        (0x0600, 0x0605),
        (0x061C, 0x061C),
        (0x06DD, 0x06DD),
        (0x070F, 0x070F),
        (0x0890, 0x0891),
        (0x08E2, 0x08E2),
        (0x180E, 0x180E),
        (0x200B, 0x200F),
        (0x2028, 0x202E), // Zl, Zp and the bidi embeddings
        (0x2060, 0x206F),
        (0xFEFF, 0xFEFF),
        (0xFFF9, 0xFFFB),
        (0x110BD, 0x110BD),
        (0x110CD, 0x110CD),
        (0x13430, 0x1343F),
        (0x1BCA0, 0x1BCA3),
        (0x1D173, 0x1D17A),
        (0xE0001, 0xE0001),
        (0xE0020, 0xE007F),
    ];
    let c = c as u32;
    RANGES.iter().any(|&(lo, hi)| (lo..=hi).contains(&c))
}

/// The role check's real limit: its own 5 seconds, or the configured query
/// timeout when that is shorter (the server-side statement timeout follows
/// the query timeout).
fn effective_timeout(query_timeout: std::time::Duration) -> std::time::Duration {
    ROLE_CHECK_TIMEOUT.min(query_timeout)
}

impl Database {
    /// Asks the server whether the connected role can write. PostgreSQL only;
    /// other databases answer `NotApplicable`. Never returns an error: a
    /// failed check is `Unchecked`. The query is a catalog read run through
    /// the read-only schema path, so it cannot change anything and is bound by
    /// the statement timeout, whatever the safe-mode switch says. It is not
    /// written to the audit log (it runs no user-supplied SQL).
    pub async fn check_role_privileges(&self) -> RoleCheck {
        if self.db_type != "postgresql" {
            return RoleCheck::NotApplicable;
        }
        // Its own short limit, apart from the user's statement timeout, so a
        // slow catalog never holds startup: the real limit is the shorter of
        // the two. When it fires the run is dropped and the connection guard
        // stops the statement and closes the connection.
        let limit = effective_timeout(self.timeout());
        let run = async {
            let result = self.run_catalog(POSTGRES_ROLE_SQL, &[]).await.ok()?;
            if result.rows.len() != 1 || result.rows[0].len() != 8 {
                return None;
            }
            let mut row = result.rows[0].clone();
            // Names of writable tables: only worth a second look when there
            // is one. A failed lookup just leaves the examples out.
            let table_writer = row[2..6]
                .iter()
                .any(|v| matches!(v.as_str(), "true" | "t" | "1"));
            let examples = if table_writer {
                match self.run_catalog(POSTGRES_EXAMPLES_SQL, &[]).await {
                    Ok(r) if r.rows.len() == 1 && r.rows[0].len() == 1 => r.rows[0][0].clone(),
                    _ => String::new(),
                }
            } else {
                String::new()
            };
            row.push(examples);
            decide(&row)
        };
        match tokio::time::timeout(limit, run).await {
            Ok(Some(check)) => check,
            _ => RoleCheck::Unchecked,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(v: [&str; 9]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    const NONE: [&str; 9] = [
        "false", "false", "false", "false", "false", "false", "false", "false", "",
    ];

    #[test]
    fn nothing_granted_is_read_only() {
        assert_eq!(decide(&row(NONE)), Some(RoleCheck::ReadOnly));
        assert_eq!(RoleCheck::ReadOnly.message(), None);
    }

    #[test]
    fn each_power_is_named() {
        for (idx, word) in [
            (0, "superuser"),
            (1, "pg_write_all_data"),
            (2, "INSERT"),
            (3, "UPDATE"),
            (4, "DELETE"),
            (5, "TRUNCATE"),
            (6, "CREATE on the database"),
            (7, "CREATE on a schema"),
        ] {
            let mut r = NONE;
            r[idx] = "true";
            match decide(&row(r)) {
                Some(RoleCheck::CanWrite(reasons)) => {
                    assert!(reasons.join(";").contains(word), "{idx}: {reasons:?}")
                }
                other => panic!("{idx}: {other:?}"),
            }
        }
    }

    #[test]
    fn table_privileges_are_grouped_with_examples() {
        let mut r = NONE;
        r[2] = "true";
        r[5] = "true";
        r[8] = "public.a, public.b";
        let Some(RoleCheck::CanWrite(reasons)) = decide(&row(r)) else {
            panic!()
        };
        assert_eq!(
            reasons,
            vec!["INSERT/TRUNCATE on tables such as public.a, public.b".to_string()]
        );
    }

    #[test]
    fn an_unexpected_row_is_not_a_verdict() {
        assert_eq!(decide(&[]), None);
        assert_eq!(decide(&row(NONE)[..8]), None);
        let mut r = NONE;
        r[0] = "maybe";
        assert_eq!(decide(&row(r)), None);
    }

    #[test]
    fn hostile_table_names_cannot_inject_control_characters() {
        let mut r = NONE;
        r[2] = "true";
        r[8] = "public.\u{1b}[2Jevil\n";
        let msg = decide(&row(r)).unwrap().message().unwrap();
        assert!(!msg.contains('\u{1b}') && !msg.contains('\n'), "{msg:?}");
    }

    #[test]
    fn clean_strips_bidi_and_zero_width_characters() {
        let dirty = "pub\u{202E}lic\u{200B}.a\u{2066}b\u{2069}\u{200F}\u{FEFF}c\u{202A}";
        assert_eq!(clean(dirty), "public.abc");
    }

    #[test]
    fn clean_strips_every_format_and_line_separator_character() {
        for c in [
            '\u{061C}',
            '\u{00AD}',
            '\u{2028}',
            '\u{2029}',
            '\u{2060}',
            '\u{2064}',
            '\u{180E}',
            '\u{FFF9}',
            '\u{FFFB}',
            '\u{E0001}',
            '\u{E0041}',
            '\u{E007F}',
        ] {
            assert_eq!(clean(&format!("a{c}b")), "ab", "U+{:04X}", c as u32);
        }
        assert_eq!(clean("caf\u{e9}.\u{4e2d}"), "caf\u{e9}.\u{4e2d}");
    }

    #[test]
    fn the_real_limit_is_the_shorter_of_five_seconds_and_the_query_timeout() {
        use std::time::Duration;
        assert_eq!(
            effective_timeout(Duration::from_secs(30)),
            ROLE_CHECK_TIMEOUT
        );
        assert_eq!(
            effective_timeout(Duration::from_millis(800)),
            Duration::from_millis(800)
        );
    }

    #[test]
    fn messages_name_the_guide_and_carry_no_url() {
        let m = RoleCheck::CanWrite(vec!["superuser".into()])
            .message()
            .unwrap();
        assert!(m.contains("superuser") && m.contains(READ_ONLY_ROLE_GUIDE));
        assert!(!m.contains("postgres://"));
        assert_eq!(
            RoleCheck::Unchecked.message().as_deref(),
            Some("could not check role privileges")
        );
        assert_eq!(RoleCheck::NotApplicable.message(), None);
    }

    /// No server here: at least check the statement is one read-only SELECT
    /// the PostgreSQL grammar accepts. The CI database job runs it for real.
    #[test]
    fn the_postgres_query_is_one_select() {
        use sqlparser::ast::Statement;
        use sqlparser::dialect::PostgreSqlDialect;
        use sqlparser::parser::Parser;
        let stmts = Parser::parse_sql(&PostgreSqlDialect {}, POSTGRES_ROLE_SQL).unwrap();
        assert_eq!(stmts.len(), 1);
        assert!(matches!(stmts[0], Statement::Query(_)));
        crate::policy::check_read_only(POSTGRES_ROLE_SQL, crate::policy::DbKind::Postgres).unwrap();
    }

    #[test]
    fn the_examples_query_is_one_read_only_select() {
        use sqlparser::ast::Statement;
        use sqlparser::dialect::PostgreSqlDialect;
        use sqlparser::parser::Parser;
        let stmts = Parser::parse_sql(&PostgreSqlDialect {}, POSTGRES_EXAMPLES_SQL).unwrap();
        assert_eq!(stmts.len(), 1);
        assert!(matches!(stmts[0], Statement::Query(_)));
        crate::policy::check_read_only(POSTGRES_EXAMPLES_SQL, crate::policy::DbKind::Postgres)
            .unwrap();
    }

    #[tokio::test]
    async fn sqlite_is_not_applicable() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        assert_eq!(db.check_role_privileges().await, RoleCheck::NotApplicable);
    }
}
