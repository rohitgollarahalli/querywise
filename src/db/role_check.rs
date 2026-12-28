//! Advice, not a gate: does the connected database role have more power than
//! a read-only session needs? Safe mode is the second line of defence; a role
//! that cannot write is the first. This module asks the server what the
//! session could do and says so once.
//!
//! PostgreSQL only for now. The check is one read-only SELECT over the
//! catalogs, run under its own 5 second limit. It never changes the session and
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

/// One catalog query, one row, every column text. Columns, in order:
/// 0 superuser, 1 member of pg_write_all_data (inherited),
/// 2-5 INSERT / UPDATE / DELETE / TRUNCATE on some visible table,
/// 6 CREATE on the database, 7 CREATE on some schema, 8 up to three example
/// tables.
///
/// BYPASSRLS is not asked: it only widens what a SELECT can read, it writes
/// nothing.
///
/// Both `current_user` and `session_user` count for the role attributes, so a
/// session that did `SET ROLE` to a weaker role (or the reverse) is not
/// fooled. Table and schema privileges are those of `current_user`, which is
/// what the server enforces and includes privileges inherited through role
/// membership. INSERT and UPDATE use `has_any_column_privilege`, true for a
/// table-level grant or a grant on any single column. A table counts only if
/// its schema is usable too. System, toast and temporary schemas are skipped.
/// Each privilege is one EXISTS, so the planner stops at the first hit.
const POSTGRES_ROLE_SQL: &str = "\
WITH vis AS (SELECT c.oid AS oid, n.nspname AS sch, c.relname AS rel \
  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
  WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') \
    AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
    AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp\\_%' \
    AND n.nspname NOT LIKE 'pg\\_toast\\_temp\\_%' \
    AND has_schema_privilege(n.oid, 'USAGE')) \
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
     AND has_schema_privilege(n.oid, 'CREATE')) AS TEXT), \
 COALESCE((SELECT string_agg(x, ', ') FROM (SELECT sch || '.' || rel AS x FROM vis \
   WHERE has_any_column_privilege(oid, 'INSERT') OR has_any_column_privilege(oid, 'UPDATE') \
     OR has_table_privilege(oid, 'DELETE') OR has_table_privilege(oid, 'TRUNCATE') \
   LIMIT 3) e), '')";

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
        .filter(|c| {
            !c.is_control()
                && !matches!(*c,
                    '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}')
        })
        .take(200)
        .collect::<String>()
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
        // slow catalog never holds startup. When it fires the run is dropped
        // and the connection guard stops the statement and closes the
        // connection.
        match tokio::time::timeout(ROLE_CHECK_TIMEOUT, self.run_catalog(POSTGRES_ROLE_SQL, &[]))
            .await
        {
            Ok(Ok(result)) if result.rows.len() == 1 => {
                decide(&result.rows[0]).unwrap_or(RoleCheck::Unchecked)
            }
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

    #[tokio::test]
    async fn sqlite_is_not_applicable() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        assert_eq!(db.check_role_privileges().await, RoleCheck::NotApplicable);
    }
}
