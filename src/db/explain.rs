//! Query execution plan analysis for Postgres, MySQL, and SQLite.
//!
//! Generates the appropriate EXPLAIN syntax per database engine,
//! parses the output into a structured format, and formats it
//! for display in the TUI.

/// The full execution plan result for a query.
#[derive(Debug, Clone)]
pub struct ExplainResult {
    pub query: String,
    pub db_type: String,
    pub plan_text: Vec<String>,
    pub total_cost: Option<f64>,
    pub planning_time: Option<f64>,
    pub execution_time: Option<f64>,
}

impl ExplainResult {
    /// Format the plan for TUI display with separator lines and timing summary.
    pub fn formatted_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(format!("EXPLAIN for: {}", self.query));
        lines.push("\u{2500}".repeat(60));

        for line in &self.plan_text {
            lines.push(line.clone());
        }

        lines.push("\u{2500}".repeat(60));

        if let Some(cost) = self.total_cost {
            lines.push(format!("Estimated cost: {:.2}", cost));
        }
        if let Some(pt) = self.planning_time {
            lines.push(format!("Planning time:  {:.3} ms", pt));
        }
        if let Some(et) = self.execution_time {
            lines.push(format!("Execution time: {:.3} ms", et));
        }

        lines
    }
}

/// Check user input for `:plan` and return the single statement to explain.
///
/// The text is pasted after `EXPLAIN`, so it has to be exactly one read-only
/// statement. Databases disagree on comment, bracket and escape syntax
/// (`--` needs a space in MySQL, `#` is a comment only in MySQL, `[..]` is an
/// identifier only in SQLite, `\` escapes only in MySQL, `$tag$` only in
/// Postgres), so any text that one of them could read differently from the
/// others is rejected instead of guessed at:
/// - comments (`--`, `/* */`, `#`), `[`, `$` and a backslash inside quotes
/// - unterminated quotes
/// - control characters other than tab, CR and LF, even inside quotes (a NUL
///   byte makes SQLite never return)
/// - a `;` outside quotes, other than trailing ones
///
/// What is left is checked against an allow-list: the first keyword (after
/// whitespace and `(`) must be SELECT, WITH, VALUES or TABLE. That also rules
/// out EXPLAIN and ANALYZE (ANALYZE would execute the query) and PRAGMA.
/// A WITH body must not contain DELETE, UPDATE, INSERT, REPLACE or MERGE, which would
/// be data-modifying CTEs on Postgres.
pub fn validate_plan_input(sql: &str) -> Result<String, String> {
    let trimmed = sql
        .trim()
        .trim_end_matches(|c: char| c == ';' || c.is_whitespace());
    if trimmed.is_empty() {
        return Err("Nothing to plan.".to_string());
    }
    let code = plan_code_outside_quotes(trimmed)?;

    let first_word: String = code
        .trim_start_matches(|c: char| c.is_whitespace() || c == '(')
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_uppercase();
    if !matches!(first_word.as_str(), "SELECT" | "WITH" | "VALUES" | "TABLE") {
        return Err(
            ":plan only takes a SELECT, WITH, VALUES or TABLE query (no EXPLAIN, ANALYZE or PRAGMA)."
                .to_string(),
        );
    }

    if first_word == "WITH" {
        let writes = code
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|w| {
                matches!(
                    w.to_uppercase().as_str(),
                    "DELETE" | "UPDATE" | "INSERT" | "REPLACE" | "MERGE"
                )
            });
        if writes {
            return Err(":plan does not accept WITH queries that modify data.".to_string());
        }
    }
    Ok(trimmed.to_string())
}

/// Returns the input with the contents of quoted text blanked out, or an
/// error for anything described in `validate_plan_input`.
fn plan_code_outside_quotes(sql: &str) -> Result<String, String> {
    let unsupported = |what: &str| {
        Err(format!(
            ":plan does not accept {} (it reads differently across databases).",
            what
        ))
    };
    if sql
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
    {
        return Err(":plan does not accept control characters.".to_string());
    }
    let mut code = String::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' | '`' => {
                code.push(' ');
                loop {
                    match chars.next() {
                        None => return Err("Unterminated quote in :plan input.".to_string()),
                        Some('\\') => return unsupported("a backslash inside quotes"),
                        // A doubled quote is an escaped quote, not the end.
                        Some(q) if q == c => {
                            if chars.peek() == Some(&c) {
                                chars.next();
                            } else {
                                break;
                            }
                        }
                        Some(_) => {}
                    }
                }
            }
            ';' => {
                return Err(
                    ":plan accepts a single statement. Remove the extra ';' and what follows."
                        .to_string(),
                )
            }
            '#' => return unsupported("'#'"),
            '[' => return unsupported("'['"),
            '$' => return unsupported("'$'"),
            '-' if chars.peek() == Some(&'-') => return unsupported("comments"),
            '/' if chars.peek() == Some(&'*') => return unsupported("comments"),
            _ => code.push(c),
        }
    }
    Ok(code)
}

/// Generate the appropriate EXPLAIN SQL for the given database type.
///
/// Handles dialect differences:
/// - PostgreSQL: `EXPLAIN (FORMAT TEXT)` or `EXPLAIN (ANALYZE, FORMAT TEXT)`
/// - MySQL: `EXPLAIN` or `EXPLAIN ANALYZE`
/// - SQLite: `EXPLAIN QUERY PLAN` (no ANALYZE equivalent)
pub fn explain_sql(query: &str, db_type: &str, analyze: bool) -> String {
    let trimmed = query.trim().trim_end_matches(';');

    match db_type {
        "postgresql" => {
            if analyze {
                format!("EXPLAIN (ANALYZE, FORMAT TEXT) {}", trimmed)
            } else {
                format!("EXPLAIN (FORMAT TEXT) {}", trimmed)
            }
        }
        "mysql" => {
            if analyze {
                format!("EXPLAIN ANALYZE {}", trimmed)
            } else {
                format!("EXPLAIN {}", trimmed)
            }
        }
        "sqlite" => {
            // SQLite uses EXPLAIN QUERY PLAN; no ANALYZE equivalent
            format!("EXPLAIN QUERY PLAN {}", trimmed)
        }
        _ => format!("EXPLAIN {}", trimmed),
    }
}

/// Parse raw EXPLAIN output rows into a structured ExplainResult.
///
/// Each database returns EXPLAIN data in a different format:
/// - PostgreSQL: single-column text output with indented tree nodes
/// - MySQL: tabular output (id, select_type, table, type, ...)
/// - SQLite: (id, parent, notused, detail) from EXPLAIN QUERY PLAN
pub fn parse_explain_output(
    rows: Vec<Vec<String>>,
    columns: Vec<String>,
    query: &str,
    db_type: &str,
) -> ExplainResult {
    let mut plan_text = Vec::new();
    let mut total_cost: Option<f64> = None;
    let mut planning_time: Option<f64> = None;
    let mut execution_time: Option<f64> = None;

    match db_type {
        "postgresql" => {
            for row in &rows {
                if let Some(line) = row.first() {
                    plan_text.push(line.clone());

                    // Extract cost from plan nodes:
                    // "Seq Scan on users  (cost=0.00..35.50 rows=10 width=540)"
                    if total_cost.is_none() {
                        if let Some(cost_str) = extract_between(line, "cost=", "..") {
                            total_cost = cost_str.parse().ok();
                        }
                    }

                    // Parse ANALYZE timing lines
                    let lower = line.trim().to_lowercase();
                    if lower.starts_with("planning time:") {
                        planning_time = extract_ms_value(line);
                    }
                    if lower.starts_with("execution time:") {
                        execution_time = extract_ms_value(line);
                    }
                }
            }
        }
        "mysql" => {
            // MySQL EXPLAIN returns tabular data; format as aligned columns
            if !columns.is_empty() {
                plan_text.push(columns.join(" | "));
                plan_text.push("\u{2500}".repeat(plan_text[0].len()));
            }
            for row in &rows {
                plan_text.push(row.join(" | "));
            }
        }
        "sqlite" => {
            // EXPLAIN QUERY PLAN returns: id, parent, notused, detail
            for row in &rows {
                let indent = if row.len() > 1 {
                    let parent: i64 = row[1].parse().unwrap_or(0);
                    "  ".repeat(if parent > 0 { 1 } else { 0 })
                } else {
                    String::new()
                };
                let detail = row.last().unwrap_or(&String::new()).clone();
                plan_text.push(format!("{}\u{251c}\u{2500} {}", indent, detail));
            }
        }
        _ => {
            for row in &rows {
                plan_text.push(row.join(" | "));
            }
        }
    }

    ExplainResult {
        query: query.to_string(),
        db_type: db_type.to_string(),
        plan_text,
        total_cost,
        planning_time,
        execution_time,
    }
}

/// Extract a substring between two delimiters.
fn extract_between(s: &str, start: &str, end: &str) -> Option<String> {
    let start_idx = s.find(start)? + start.len();
    let end_idx = s[start_idx..].find(end)? + start_idx;
    Some(s[start_idx..end_idx].to_string())
}

/// Extract a millisecond value from a line like "Planning Time: 0.123 ms".
fn extract_ms_value(line: &str) -> Option<f64> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    for (i, part) in parts.iter().enumerate() {
        if *part == "ms" && i > 0 {
            return parts[i - 1].parse().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_input_accepts_one_statement() {
        assert_eq!(validate_plan_input("SELECT 1;").unwrap(), "SELECT 1");
        assert_eq!(validate_plan_input("  SELECT 1 ;; ").unwrap(), "SELECT 1");
        assert!(validate_plan_input("SELECT * FROM t WHERE a = ';x'").is_ok());
        assert!(validate_plan_input("SELECT \"a;b\" FROM t").is_ok());
    }

    #[test]
    fn plan_input_rejects_extra_statements() {
        assert!(validate_plan_input("SELECT 1; DROP TABLE t").is_err());
        assert!(validate_plan_input("SELECT 1;DROP TABLE t;").is_err());
        assert!(validate_plan_input("SELECT 'a'; DROP TABLE t").is_err());
    }

    #[test]
    fn plan_input_rejects_hidden_separators() {
        for q in [
            "SELECT 1 -- it's\n; DROP TABLE t",
            "SELECT 1 /* ' */; DROP TABLE t",
            "SELECT [a'b]; DROP TABLE t",
            "SELECT 1--;DROP TABLE t",
            "SELECT 1 # '\n; DROP TABLE t -- '",
            "SELECT $a$ ; $a$; DROP TABLE t",
            "SELECT 'a\\'; DROP TABLE t -- '",
            "SELECT 1 /*! ; DROP TABLE t */",
            "SELECT 'unterminated; DROP TABLE t",
        ] {
            assert!(validate_plan_input(q).is_err(), "should reject: {}", q);
        }
    }

    #[test]
    fn plan_input_checks_first_keyword_through_noise() {
        for q in [
            "/**/EXPLAIN SELECT 1",
            "-- x\nANALYZE SELECT 1",
            "(ANALYZE SELECT 1)",
            " ( explain select 1)",
            "PRAGMA foreign_keys = OFF",
            "DROP TABLE t",
            "DELETE FROM t",
        ] {
            assert!(validate_plan_input(q).is_err(), "should reject: {}", q);
        }
    }

    #[test]
    fn plan_input_allows_read_statements_only() {
        for q in [
            "SELECT 1",
            "(SELECT 1)",
            "with c as (select 1) select * from c",
            "VALUES (1)",
            "TABLE t",
        ] {
            assert!(validate_plan_input(q).is_ok(), "should accept: {}", q);
        }
    }

    #[test]
    fn plan_input_rejects_control_characters() {
        for q in [
            "SELECT 1\0",
            "SELECT '\0'",
            "SELECT 1\u{7}",
            "SELECT \"a\u{1b}\"",
        ] {
            assert!(validate_plan_input(q).is_err(), "should reject: {:?}", q);
        }
        assert!(validate_plan_input("SELECT\t1\r\n").is_ok());
    }

    #[test]
    fn plan_input_rejects_replace_cte() {
        assert!(validate_plan_input("WITH r AS (REPLACE INTO t VALUES (1)) SELECT 1").is_err());
    }

    #[test]
    fn plan_input_rejects_data_modifying_ctes() {
        assert!(
            validate_plan_input("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d").is_err()
        );
        assert!(
            validate_plan_input("with u as (update t set a=1 returning *) select * from u")
                .is_err()
        );
        assert!(
            validate_plan_input("WITH i AS (INSERT INTO t VALUES (1) RETURNING *) SELECT 1")
                .is_err()
        );
        // Words inside literals and longer identifiers are fine.
        assert!(validate_plan_input(
            "WITH c AS (SELECT 'delete' AS a, update_at FROM t) SELECT * FROM c"
        )
        .is_ok());
    }

    #[test]
    fn plan_input_rejects_explain_and_analyze() {
        assert!(validate_plan_input("ANALYZE SELECT 1").is_err());
        assert!(validate_plan_input("explain analyze select 1").is_err());
        assert!(validate_plan_input("EXPLAIN SELECT 1").is_err());
        assert!(validate_plan_input("").is_err());
    }

    #[test]
    fn test_explain_sql_postgres() {
        let sql = explain_sql("SELECT * FROM users", "postgresql", false);
        assert_eq!(sql, "EXPLAIN (FORMAT TEXT) SELECT * FROM users");
    }

    #[test]
    fn test_explain_sql_postgres_analyze() {
        let sql = explain_sql("SELECT * FROM users", "postgresql", true);
        assert_eq!(sql, "EXPLAIN (ANALYZE, FORMAT TEXT) SELECT * FROM users");
    }

    #[test]
    fn test_explain_sql_mysql() {
        let sql = explain_sql("SELECT * FROM users", "mysql", false);
        assert_eq!(sql, "EXPLAIN SELECT * FROM users");
    }

    #[test]
    fn test_explain_sql_mysql_analyze() {
        let sql = explain_sql("SELECT * FROM users", "mysql", true);
        assert_eq!(sql, "EXPLAIN ANALYZE SELECT * FROM users");
    }

    #[test]
    fn test_explain_sql_sqlite() {
        let sql = explain_sql("SELECT * FROM users", "sqlite", false);
        assert_eq!(sql, "EXPLAIN QUERY PLAN SELECT * FROM users");
    }

    #[test]
    fn test_explain_sql_sqlite_analyze_same_as_regular() {
        // SQLite has no ANALYZE variant; both should produce EXPLAIN QUERY PLAN
        let sql = explain_sql("SELECT * FROM users", "sqlite", true);
        assert_eq!(sql, "EXPLAIN QUERY PLAN SELECT * FROM users");
    }

    #[test]
    fn test_explain_sql_strips_trailing_semicolon() {
        let sql = explain_sql("SELECT * FROM users;", "postgresql", false);
        assert_eq!(sql, "EXPLAIN (FORMAT TEXT) SELECT * FROM users");
    }

    #[test]
    fn test_explain_sql_unknown_db_fallback() {
        let sql = explain_sql("SELECT 1", "unknown", false);
        assert_eq!(sql, "EXPLAIN SELECT 1");
    }

    #[test]
    fn test_parse_postgres_explain() {
        let rows = vec![
            vec!["Seq Scan on users  (cost=0.00..35.50 rows=2550 width=36)".to_string()],
            vec!["  Filter: (active = true)".to_string()],
            vec!["Planning Time: 0.083 ms".to_string()],
            vec!["Execution Time: 0.312 ms".to_string()],
        ];
        let columns = vec!["QUERY PLAN".to_string()];
        let result = parse_explain_output(
            rows,
            columns,
            "SELECT * FROM users WHERE active = true",
            "postgresql",
        );

        assert_eq!(result.db_type, "postgresql");
        assert_eq!(result.plan_text.len(), 4);
        assert_eq!(result.total_cost, Some(0.0));
        assert_eq!(result.planning_time, Some(0.083));
        assert_eq!(result.execution_time, Some(0.312));
    }

    #[test]
    fn test_parse_sqlite_explain() {
        let rows = vec![
            vec![
                "2".to_string(),
                "0".to_string(),
                "0".to_string(),
                "SCAN users".to_string(),
            ],
            vec![
                "3".to_string(),
                "2".to_string(),
                "0".to_string(),
                "SEARCH orders USING INDEX idx_user_id (user_id=?)".to_string(),
            ],
        ];
        let columns = vec![
            "id".to_string(),
            "parent".to_string(),
            "notused".to_string(),
            "detail".to_string(),
        ];
        let result = parse_explain_output(
            rows,
            columns,
            "SELECT * FROM users JOIN orders ON users.id = orders.user_id",
            "sqlite",
        );

        assert_eq!(result.plan_text.len(), 2);
        assert!(result.plan_text[0].contains("SCAN users"));
        assert!(result.plan_text[1].contains("SEARCH orders"));
    }

    #[test]
    fn test_parse_mysql_explain() {
        let columns = vec![
            "id".to_string(),
            "select_type".to_string(),
            "table".to_string(),
            "type".to_string(),
        ];
        let rows = vec![vec![
            "1".to_string(),
            "SIMPLE".to_string(),
            "users".to_string(),
            "ALL".to_string(),
        ]];
        let result = parse_explain_output(rows, columns, "SELECT * FROM users", "mysql");

        // MySQL: header + separator + data rows
        assert_eq!(result.plan_text.len(), 3);
        assert!(result.plan_text[0].contains("id"));
        assert!(result.plan_text[2].contains("SIMPLE"));
    }

    #[test]
    fn test_formatted_lines_structure() {
        let result = ExplainResult {
            query: "SELECT 1".to_string(),
            db_type: "postgresql".to_string(),
            plan_text: vec!["Result  (cost=0.00..0.01 rows=1 width=4)".to_string()],
            total_cost: Some(0.0),
            planning_time: Some(0.05),
            execution_time: Some(0.1),
        };
        let lines = result.formatted_lines();
        assert!(lines[0].contains("EXPLAIN for:"));
        assert!(lines.iter().any(|l| l.contains("Planning time")));
        assert!(lines.iter().any(|l| l.contains("Execution time")));
        assert!(lines.iter().any(|l| l.contains("Estimated cost")));
    }

    #[test]
    fn test_extract_between() {
        assert_eq!(
            extract_between("cost=0.00..35.50", "cost=", ".."),
            Some("0.00".to_string())
        );
        assert_eq!(extract_between("no match here", "cost=", ".."), None);
    }

    #[test]
    fn test_extract_ms_value() {
        assert_eq!(extract_ms_value("Planning Time: 0.083 ms"), Some(0.083));
        assert_eq!(extract_ms_value("Execution Time: 1.234 ms"), Some(1.234));
        assert_eq!(extract_ms_value("no time here"), None);
    }

    #[test]
    fn test_parse_empty_output() {
        let result = parse_explain_output(vec![], vec![], "SELECT 1", "postgresql");
        assert!(result.plan_text.is_empty());
        assert_eq!(result.total_cost, None);
    }
}
