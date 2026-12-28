//! What goes back to the agent: JSON text bounded in size, and errors turned
//! into `{"code","message"}` with the secrets taken out. Nothing here touches
//! the database.

use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{json, Value};

use crate::audit::AuditError;
use crate::db::{QueryError, QueryResult};
use crate::policy::PolicyError;

/// Longest database error text sent to the agent.
const MAX_ERROR_CHARS: usize = 2000;

/// Slack kept back for digits that can still change after the rows are
/// chosen (the row count).
const SLACK: usize = 32;

/// A failed tool call: a short code the agent can branch on and a message.
#[derive(Debug, PartialEq, Eq)]
pub struct ToolFail {
    pub code: &'static str,
    pub message: String,
}

impl ToolFail {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Sorts a gate error into a code. The message of a database error is
    /// the gate's own text (already scrubbed when a masked column was read):
    /// do not look inside it or add detail from the driver error.
    pub fn from_error(e: &anyhow::Error, secrets: &[String]) -> Self {
        if e.downcast_ref::<PolicyError>().is_some() {
            return Self::new("blocked", redact(&e.to_string(), secrets));
        }
        if let Some(q) = e.downcast_ref::<QueryError>() {
            if let QueryError::Timeout { after } = q {
                // Not the TUI's text: this server cannot write, so "a write
                // may still be applied" would only mislead an agent.
                let t = if after.subsec_nanos() == 0 {
                    format!("{} s", after.as_secs())
                } else {
                    format!("{} ms", after.as_millis())
                };
                return Self::new(
                    "timeout",
                    format!(
                        "query timed out after {t} and the call was given up on; this server is read-only, so nothing was changed. Try a narrower query (a WHERE clause or a LIMIT)"
                    ),
                );
            }
            let code = match q {
                QueryError::MaskedColumn(_) => "blocked",
                QueryError::Timeout { .. } => "timeout",
                QueryError::Busy => "busy",
                QueryError::ServerStopped(_) => "database_error",
            };
            return Self::new(code, redact(&q.to_string(), secrets));
        }
        if e.downcast_ref::<AuditError>().is_some() {
            // The path and the OS error go to stderr (by the caller), never
            // to the agent.
            return Self::new(
                "audit_unavailable",
                "the audit log cannot be written, so the call was refused or its result withheld",
            );
        }
        let text = redact(&e.to_string(), secrets);
        let text: String = text.chars().take(MAX_ERROR_CHARS).collect();
        Self::new("database_error", text)
    }

    pub fn into_result(self) -> CallToolResult {
        let body = json!({"code": self.code, "message": self.message}).to_string();
        CallToolResult::error(vec![ContentBlock::text(body)])
    }
}

pub fn ok_result(text: String) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// Replaces every secret with `***`. Longest first, so a secret that holds
/// another one is removed whole.
pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut sorted: Vec<&String> = secrets.iter().filter(|s| !s.is_empty()).collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let mut out = text.to_string();
    for s in sorted {
        out = out.replace(s.as_str(), "***");
    }
    hide_aws_token(&out)
}

/// Hides what follows `X-Amz-Signature=`, `X-Amz-Security-Token=` and
/// `X-Amz-Credential=` (an AWS IAM auth token for the database). The token is
/// never put in a URL QueryWise prints, so this is a last line of defence for
/// a driver message that quotes one.
fn hide_aws_token(text: &str) -> String {
    let mut out = text.to_string();
    for key in [
        "X-Amz-Signature=",
        "X-Amz-Security-Token=",
        "X-Amz-Credential=",
    ] {
        let mut from = 0;
        while let Some(i) = out[from..].find(key) {
            let start = from + i + key.len();
            let end = out[start..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || "%-_.~+/=".contains(c)))
                .map_or(out.len(), |n| start + n);
            out.replace_range(start..end, "***");
            from = start + 3;
        }
    }
    out
}

/// Everything in a connection URL that must not reach the agent or a log:
/// the URL, its user info, the password raw and percent-decoded, and a
/// `password=` query parameter.
pub fn secrets_of(url: &str) -> Vec<String> {
    let mut out = vec![url.to_string()];
    let Some((_, rest)) = url.split_once("://") else {
        return out;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if let Some((userinfo, _)) = authority.rsplit_once('@') {
        // A user name alone is not a secret, and hiding it would garble
        // every message that happens to contain it (user `u` or `postgres`).
        if let Some((_, pass)) = userinfo.split_once(':') {
            out.push(userinfo.to_string());
            out.push(pass.to_string());
            out.push(percent_decode(pass));
        }
    }
    if let Some((_, query)) = url.split_once('?') {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k.eq_ignore_ascii_case("password") || k.eq_ignore_ascii_case("passwd") {
                    out.push(v.to_string());
                    out.push(percent_decode(v));
                }
            }
        }
    }
    out.retain(|s| !s.is_empty());
    out.sort();
    out.dedup();
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `query` reply as JSON text of at most `max_bytes` (when the envelope
/// alone fits). Rows are added one by one and the first row that would pass
/// the budget stops the list, so `row_count` is the number of rows in the
/// reply and `bytes_truncated` says there were more. Needed because the byte
/// cap in `db/` counts cell text, and JSON escaping makes text longer.
pub fn encode_rows(result: &QueryResult, max_bytes: usize) -> String {
    let envelope = |rows: &str, count: usize, cut: bool| -> String {
        format!(
            "{{\"columns\":{},\"rows\":[{}],\"row_count\":{},\"truncated\":{},\"bytes_truncated\":{},\"truncated_cells\":{},\"masked_columns\":{},\"execution_time_ms\":{}}}",
            json!(result.columns),
            rows,
            count,
            result.truncated,
            result.bytes_truncated || cut,
            result.truncated_cells,
            json!(result.masked_columns),
            result.execution_time_ms
        )
    };
    let base = envelope("", 0, false).len();
    let budget = max_bytes.saturating_sub(base + SLACK);
    let mut rows = String::new();
    let mut count = 0usize;
    let mut cut = false;
    for row in &result.rows {
        let piece = json!(row).to_string();
        let extra = piece.len() + usize::from(count > 0);
        if rows.len() + extra > budget {
            cut = true;
            break;
        }
        if count > 0 {
            rows.push(',');
        }
        rows.push_str(&piece);
        count += 1;
    }
    let mut text = envelope(&rows, count, cut);
    if cut && count == 0 && !result.rows.is_empty() {
        // One row alone is over the budget: say how to fix the query.
        text.pop();
        text.push_str(
            ",\"hint\":\"a single row is larger than the reply limit; select fewer or shorter columns, for example substr(col, 1, 200)\"}",
        );
    }
    text
}

/// Builds a JSON array of at most `budget` bytes from `items`, returning the
/// text and whether items were left out.
pub fn bounded_array(items: impl Iterator<Item = Value>, budget: usize) -> (String, bool) {
    let mut out = String::from("[");
    let mut first = true;
    for item in items {
        let piece = item.to_string();
        // +1 for the comma, +1 for the closing bracket.
        if out.len() + piece.len() + usize::from(!first) + 1 > budget {
            out.push(']');
            return (out, true);
        }
        if !first {
            out.push(',');
        }
        out.push_str(&piece);
        first = false;
    }
    out.push(']');
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(rows: Vec<Vec<String>>) -> QueryResult {
        QueryResult {
            columns: vec!["a".into(), "b".into()],
            row_count: rows.len(),
            rows,
            execution_time_ms: 1,
            truncated: false,
            bytes_truncated: false,
            truncated_cells: 0,
            masked_columns: vec![],
        }
    }

    #[test]
    fn encode_rows_never_passes_the_budget_even_when_escaping_grows_the_text() {
        let nasty = [
            "\"".repeat(300),
            "\\".repeat(300),
            "\u{1}".repeat(300),
            "é世界".repeat(100),
        ];
        for cell in nasty {
            let rows: Vec<Vec<String>> =
                (0..50).map(|_| vec![cell.clone(), cell.clone()]).collect();
            for max in [600usize, 2048, 4096, 50_000] {
                let text = encode_rows(&result(rows.clone()), max);
                assert!(text.len() <= max, "{} > {max}", text.len());
                let v: Value = serde_json::from_str(&text).unwrap();
                let n = v["rows"].as_array().unwrap().len();
                assert_eq!(v["row_count"], n);
                if n < 50 {
                    assert_eq!(v["bytes_truncated"], true);
                }
            }
        }
    }

    #[test]
    fn encode_rows_keeps_everything_that_fits_and_does_not_flag_it() {
        let text = encode_rows(&result(vec![vec!["1".into(), "x".into()]]), 10_000);
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["rows"], json!([["1", "x"]]));
        assert_eq!(v["bytes_truncated"], false);
        assert_eq!(v["row_count"], 1);
    }

    #[test]
    fn encode_rows_keeps_flags_from_the_database_layer() {
        let mut r = result(vec![vec!["1".into(), "x".into()]]);
        r.truncated = true;
        r.bytes_truncated = true;
        r.truncated_cells = 2;
        r.masked_columns = vec!["a".into()];
        let v: Value = serde_json::from_str(&encode_rows(&r, 10_000)).unwrap();
        assert_eq!(v["truncated"], true);
        assert_eq!(v["bytes_truncated"], true);
        assert_eq!(v["truncated_cells"], 2);
        assert_eq!(v["masked_columns"], json!(["a"]));
    }

    #[test]
    fn bounded_array_stops_before_the_budget() {
        let items = (0..100).map(|i| json!({"n": i, "pad": "x".repeat(20)}));
        let (text, cut) = bounded_array(items, 300);
        assert!(cut);
        assert!(text.len() <= 300);
        assert!(serde_json::from_str::<Value>(&text).is_ok());
        let (text, cut) = bounded_array((0..3).map(|i| json!(i)), 300);
        assert_eq!((text.as_str(), cut), ("[0,1,2]", false));
    }

    #[test]
    fn each_error_kind_gets_its_code() {
        let code = |e: anyhow::Error| ToolFail::from_error(&e, &[]).code;
        assert_eq!(code(QueryError::Busy.into()), "busy");
        assert_eq!(
            code(
                QueryError::Timeout {
                    after: std::time::Duration::from_secs(1)
                }
                .into()
            ),
            "timeout"
        );
        assert_eq!(
            code(QueryError::MaskedColumn("no".into()).into()),
            "blocked"
        );
        assert_eq!(code(anyhow::anyhow!("boom")), "database_error");
        let policy = crate::policy::check_read_only("DELETE FROM t", crate::policy::DbKind::Sqlite)
            .unwrap_err();
        assert_eq!(code(policy.into()), "blocked");
    }

    #[test]
    fn a_scrubbed_database_error_passes_through_byte_for_byte() {
        let text = "database error (detail hidden: the query reads masked columns), SQLSTATE 22P02";
        let f = ToolFail::from_error(&anyhow::anyhow!(text), &[]);
        assert_eq!(f.message, text);
    }

    #[test]
    fn a_long_database_error_is_cut() {
        let f = ToolFail::from_error(&anyhow::anyhow!("x".repeat(10_000)), &[]);
        assert_eq!(f.message.chars().count(), MAX_ERROR_CHARS);
    }

    #[test]
    fn an_audit_error_has_no_path_in_the_reply() {
        let e = AuditError::Unavailable {
            path: "/home/secret-user/audit.jsonl".into(),
            source: std::io::Error::other("denied"),
        };
        let f = ToolFail::from_error(&e.into(), &[]);
        assert_eq!(f.code, "audit_unavailable");
        assert!(!f.message.contains("secret-user") && !f.message.contains("denied"));
    }

    #[test]
    fn a_user_without_a_password_is_not_a_secret() {
        let secrets = secrets_of("postgres://u@localhost/app");
        assert_eq!(secrets, vec!["postgres://u@localhost/app".to_string()]);
        let msg = "only SELECT runs: users is read-only";
        assert_eq!(redact(msg, &secrets), msg);
    }

    #[test]
    fn redact_hides_an_aws_iam_token() {
        let msg = "db.x:5432/?Action=connect&DBUser=u&X-Amz-Credential=AKID%2F2026%2Frds-db&X-Amz-Security-Token=ab%2Bcd&X-Amz-SignedHeaders=host&X-Amz-Signature=deadbeef01 failed";
        let out = redact(msg, &[]);
        for leak in ["AKID", "ab%2Bcd", "deadbeef01"] {
            assert!(!out.contains(leak), "{leak} leaked: {out}");
        }
        assert!(out.ends_with("failed"));
        assert!(out.contains("X-Amz-SignedHeaders=host"));
    }

    #[test]
    fn redact_removes_the_url_and_the_password_raw_and_decoded() {
        let url = "postgres://bob:p%40ss%2Fw0rd@db.example/app?sslmode=require";
        let secrets = secrets_of(url);
        for text in [
            format!("connect to {url} failed"),
            "password p@ss/w0rd rejected".to_string(),
            "password p%40ss%2Fw0rd rejected".to_string(),
        ] {
            let out = redact(&text, &secrets);
            assert!(
                !out.contains("p@ss") && !out.contains("p%40ss") && !out.contains("postgres://"),
                "{out}"
            );
        }
        let q = secrets_of("mysql://h/db?user=u&password=hunter2x");
        assert!(!redact("bad hunter2x", &q).contains("hunter2x"));
        assert!(secrets_of("sqlite:/tmp/x.db").iter().all(|s| !s.is_empty()));
    }
}
