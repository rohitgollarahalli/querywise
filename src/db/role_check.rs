//! Advice, not a gate: does the connected database role have more power than
//! a read-only session needs? Safe mode is the second line of defence; a role
//! that cannot write is the first. This module asks the server what the
//! session could do and says so once.
//!
//! PostgreSQL only for now. The check is one read-only SELECT over the
//! catalogs, run under the statement timeout. It never changes the session and
//! never fails startup: if it cannot run, the answer is `Unchecked`.

use super::Database;

/// Where to read about setting up a role that cannot write.
pub const READ_ONLY_ROLE_GUIDE: &str =
    "https://github.com/rohitgollarahalli/querywise/blob/main/docs/mcp-clients.md#use-a-read-only-role";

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
/// 0 superuser, 1 bypassrls, 2 member of pg_write_all_data (inherited),
/// 3-6 INSERT / UPDATE / DELETE / TRUNCATE on some visible table,
/// 7 CREATE on the database, 8 CREATE on some schema, 9 up to three example
/// tables.
///
/// Both `current_user` and `session_user` count for the role attributes, so a
/// session that did `SET ROLE` to a weaker role (or the reverse) is not
/// fooled. Table and schema privileges are those of `current_user`, which is
/// what the server enforces and includes privileges inherited through role
/// membership. A table counts only if its schema is usable too. System,
/// toast and temporary schemas are skipped.
const POSTGRES_ROLE_SQL: &str = "\
SELECT \
 CAST(COALESCE((SELECT bool_or(rolsuper) FROM pg_roles WHERE rolname IN (current_user, session_user)), false) \
   OR current_setting('is_superuser') = 'on' AS TEXT), \
 CAST(COALESCE((SELECT bool_or(rolbypassrls) FROM pg_roles WHERE rolname IN (current_user, session_user)), false) AS TEXT), \
 CAST(COALESCE((SELECT bool_or(pg_has_role(u.rolname, w.oid, 'USAGE')) \
   FROM pg_roles w, pg_roles u \
   WHERE w.rolname = 'pg_write_all_data' AND u.rolname IN (current_user, session_user)), false) AS TEXT), \
 CAST(t.i AS TEXT), CAST(t.u AS TEXT), CAST(t.d AS TEXT), CAST(t.tr AS TEXT), \
 CAST(has_database_privilege(current_database(), 'CREATE') AS TEXT), \
 CAST(COALESCE((SELECT bool_or(has_schema_privilege(n.oid, 'CREATE')) FROM pg_namespace n \
   WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') \
     AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp\\_%' \
     AND n.nspname NOT LIKE 'pg\\_toast\\_temp\\_%'), false) AS TEXT), \
 COALESCE(t.ex, '') \
FROM (SELECT \
  COALESCE(bool_or(has_table_privilege(c.oid, 'INSERT')), false) AS i, \
  COALESCE(bool_or(has_table_privilege(c.oid, 'UPDATE')), false) AS u, \
  COALESCE(bool_or(has_table_privilege(c.oid, 'DELETE')), false) AS d, \
  COALESCE(bool_or(has_table_privilege(c.oid, 'TRUNCATE')), false) AS tr, \
  array_to_string((array_agg(n.nspname || '.' || c.relname ORDER BY n.nspname, c.relname) \
    FILTER (WHERE has_table_privilege(c.oid, 'INSERT') OR has_table_privilege(c.oid, 'UPDATE') \
      OR has_table_privilege(c.oid, 'DELETE') OR has_table_privilege(c.oid, 'TRUNCATE')))[1:3], ', ') AS ex \
  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
  WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') \
    AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
    AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp\\_%' \
    AND n.nspname NOT LIKE 'pg\\_toast\\_temp\\_%' \
    AND has_schema_privilege(n.oid, 'USAGE')) t";

/// Turns the one result row into a verdict. `None` if the row is not the
/// shape the query returns (then the caller says `Unchecked`).
pub(crate) fn decide(row: &[String]) -> Option<RoleCheck> {
    if row.len() != 10 {
        return None;
    }
    let flag = |i: usize| -> Option<bool> {
        match row[i].as_str() {
            "true" | "t" | "1" => Some(true),
            "false" | "f" | "0" => Some(false),
            _ => None,
        }
    };
    let mut flags = [false; 9];
    for (i, f) in flags.iter_mut().enumerate() {
        *f = flag(i)?;
    }
    let [superuser, bypassrls, write_all, ins, upd, del, trunc, db_create, schema_create] = flags;

    let mut reasons = Vec::new();
    if superuser {
        reasons.push("superuser".to_string());
    }
    if bypassrls && !superuser {
        reasons.push("BYPASSRLS, so row-level security does not apply".to_string());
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
        let examples = clean(&row[9]);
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
/// drop control characters (escape sequences) and cap the length.
fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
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
        match self.run_catalog(POSTGRES_ROLE_SQL, &[]).await {
            Ok(result) if result.rows.len() == 1 => {
                decide(&result.rows[0]).unwrap_or(RoleCheck::Unchecked)
            }
            _ => RoleCheck::Unchecked,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(v: [&str; 10]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    const NONE: [&str; 10] = [
        "false", "false", "false", "false", "false", "false", "false", "false", "false", "",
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
            (1, "BYPASSRLS"),
            (2, "pg_write_all_data"),
            (3, "INSERT"),
            (4, "UPDATE"),
            (5, "DELETE"),
            (6, "TRUNCATE"),
            (7, "CREATE on the database"),
            (8, "CREATE on a schema"),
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
    fn superuser_does_not_also_report_bypassrls() {
        let mut r = NONE;
        r[0] = "true";
        r[1] = "true";
        let Some(RoleCheck::CanWrite(reasons)) = decide(&row(r)) else {
            panic!()
        };
        assert_eq!(reasons, vec!["superuser".to_string()]);
    }

    #[test]
    fn table_privileges_are_grouped_with_examples() {
        let mut r = NONE;
        r[3] = "true";
        r[6] = "true";
        r[9] = "public.a, public.b";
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
        assert_eq!(decide(&row(NONE)[..9]), None);
        let mut r = NONE;
        r[0] = "maybe";
        assert_eq!(decide(&row(r)), None);
    }

    #[test]
    fn hostile_table_names_cannot_inject_control_characters() {
        let mut r = NONE;
        r[3] = "true";
        r[9] = "public.\u{1b}[2Jevil\n";
        let msg = decide(&row(r)).unwrap().message().unwrap();
        assert!(!msg.contains('\u{1b}') && !msg.contains('\n'), "{msg:?}");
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
