//! Audit log: every query and refusal leaves one JSON line, never a value, and
//! an unwritable log stops the query (fail closed).

use querywise::audit::{self, AuditLog, AuditRecord};
use querywise::db::Database;
use querywise::gate::Gate;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "qw-audit-{}-{}-{}",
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
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn seeded(dir: &Scratch, log: Option<&Path>) -> Gate {
    let url = format!("sqlite:{}?mode=rwc", dir.path("x.db").display());
    let db = Database::connect(&url).await.unwrap();
    let mut gate = Gate::new(db, None);
    gate.set_read_only(false);
    gate.query(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, secret TEXT)",
        "setup",
    )
    .await
    .unwrap();
    gate.query(
        "INSERT INTO t (secret) VALUES ('hunter2'), ('swordfish')",
        "setup",
    )
    .await
    .unwrap();
    gate.set_read_only(true);
    gate.set_audit(log.map(|p| AuditLog::new(p.to_path_buf())));
    gate
}

fn lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

fn last(path: &Path) -> AuditRecord {
    serde_json::from_str(lines(path).last().unwrap()).unwrap()
}

#[tokio::test]
async fn a_query_that_ran_is_logged_without_values() {
    let dir = Scratch::new("ran");
    let log = dir.path("audit.jsonl");
    let gate = seeded(&dir, Some(&log)).await;

    let r = gate
        .query_for_request("SELECT secret FROM t", "tui", Some("show me the secrets"))
        .await
        .unwrap();
    assert_eq!(r.row_count, 2);

    let all = lines(&log);
    assert_eq!(all.len(), 1);
    let raw = &all[0];
    assert!(
        !raw.contains("hunter2") && !raw.contains("swordfish"),
        "{raw}"
    );
    let rec: AuditRecord = serde_json::from_str(raw).unwrap();
    assert_eq!(rec.who, "tui");
    assert_eq!(rec.request.as_deref(), Some("show me the secrets"));
    assert_eq!(rec.sql, "SELECT secret FROM t");
    assert_eq!(rec.decision, "ran");
    assert_eq!(rec.reason, None);
    assert_eq!(rec.row_count, Some(2));
    assert!(!rec.truncated);
    // RFC 3339, UTC.
    assert!(rec.ts.ends_with('Z') && rec.ts.contains('T'), "{}", rec.ts);
    // No field that could hold rows.
    let v: serde_json::Value = serde_json::from_str(raw).unwrap();
    for key in ["rows", "columns", "result", "values"] {
        assert!(v.get(key).is_none(), "{key}");
    }
}

#[tokio::test]
async fn a_blocked_write_is_logged_with_its_reason_and_does_not_run() {
    let dir = Scratch::new("blocked");
    let log = dir.path("audit.jsonl");
    let gate = seeded(&dir, Some(&log)).await;

    let err = gate.query("DELETE FROM t", "cli").await.unwrap_err();
    assert!(err.to_string().contains("blocked"), "{err}");

    let rec = last(&log);
    assert_eq!(rec.decision, "blocked");
    assert_eq!(rec.who, "cli");
    assert_eq!(rec.sql, "DELETE FROM t");
    assert!(rec.reason.unwrap().contains("not a read-only statement"));
    assert_eq!(rec.row_count, None);
    assert_eq!(rec.request, None);
    let n = gate.query("SELECT COUNT(*) FROM t", "cli").await.unwrap();
    assert_eq!(n.rows[0][0], "2");
}

#[tokio::test]
async fn a_database_error_is_logged_as_error() {
    let dir = Scratch::new("err");
    let log = dir.path("audit.jsonl");
    let gate = seeded(&dir, Some(&log)).await;
    gate.query("SELECT nope FROM t", "cli").await.unwrap_err();
    let rec = last(&log);
    assert_eq!(rec.decision, "error");
    assert!(rec.reason.is_some());
}

#[tokio::test]
async fn unwritable_log_fails_closed() {
    let dir = Scratch::new("closed");
    // The "directory" for the log is a regular file.
    std::fs::write(dir.path("file"), "x").unwrap();
    let bad = dir.path("file").join("audit.jsonl");
    let mut gate = seeded(&dir, Some(&bad)).await;
    gate.set_read_only(false);

    let err = gate
        .query("INSERT INTO t (secret) VALUES ('never')", "cli")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("audit log"), "{err}");
    assert!(err.to_string().contains("not run"), "{err}");
    assert!(err.downcast_ref::<audit::AuditError>().is_some());

    gate.set_audit(None);
    let n = gate.query("SELECT COUNT(*) FROM t", "cli").await.unwrap();
    assert_eq!(n.rows[0][0], "2", "the INSERT must not have run");
}

#[cfg(unix)]
#[tokio::test]
async fn log_is_created_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Scratch::new("mode");
    let log = dir.path("sub/audit.jsonl");
    let gate = seeded(&dir, Some(&log)).await;
    gate.query("SELECT 1", "cli").await.unwrap();
    let mode = std::fs::metadata(&log).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dmode = std::fs::metadata(log.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dmode, 0o700);
}

#[tokio::test]
async fn concurrent_appends_stay_whole_lines() {
    let dir = Scratch::new("conc");
    let log = dir.path("audit.jsonl");
    let gate = seeded(&dir, Some(&log)).await;
    let run = |who: &'static str| {
        let gate = &gate;
        async move {
            for _ in 0..40 {
                gate.query("SELECT id FROM t", who).await.unwrap();
            }
        }
    };
    // Two interleaved writers on the same log.
    tokio::join!(run("a"), run("b"));
    let all = lines(&log);
    assert_eq!(all.len(), 80);
    for l in &all {
        serde_json::from_str::<AuditRecord>(l).unwrap();
    }
}

#[test]
fn tail_returns_the_last_n_lines_and_skips_a_half_written_one() {
    use std::io::Write;
    let dir = Scratch::new("tail");
    let path = dir.path("audit.jsonl");
    let mut text = String::new();
    for i in 0..200 {
        text.push_str(&format!("{{\"n\":{i}}}\n"));
    }
    text.push_str("{\"n\":20"); // half-written
    std::fs::write(&path, text).unwrap();
    let (got, offset) = audit::tail(&path, 3).unwrap();
    assert_eq!(got, ["{\"n\":197}", "{\"n\":198}", "{\"n\":199}"]);
    // follow resumes after the last whole line and sees the finished one
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"0}\n")
        .unwrap();
    let mut off = offset;
    assert_eq!(audit::read_new(&path, &mut off).unwrap(), ["{\"n\":200}"]);
    assert!(audit::read_new(&path, &mut off).unwrap().is_empty());
    let (all, _) = audit::tail(&path, 1000).unwrap();
    assert_eq!(all.len(), 201);
}

#[test]
fn format_line_is_one_short_readable_line() {
    let rec = AuditRecord {
        ts: "2026-12-20T10:00:00.000Z".into(),
        who: "tui".into(),
        request: None,
        sql: format!("SELECT\n  a,\x1b[31m b FROM {}", "t".repeat(300)),
        decision: "ran".into(),
        reason: None,
        row_count: Some(1),
        duration_ms: 3,
        truncated: false,
        bytes_truncated: false,
        truncated_cells: 0,
    };
    let out = audit::format_line(&serde_json::to_string(&rec).unwrap());
    assert!(!out.contains('\n') && !out.contains('\x1b'), "{out:?}");
    assert!(
        out.starts_with("2026-12-20T10:00:00.000Z  tui  ran  1 row  SELECT a,"),
        "{out}"
    );
    assert!(out.chars().count() < 140, "{out}");
    assert!(audit::format_line("not json").contains("unreadable"));
}

// ---- the real binary ----

fn qw(dir: &Scratch, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_querywise"))
        .args(args)
        .env("XDG_CONFIG_HOME", dir.path("cfg"))
        .env("XDG_DATA_HOME", dir.path("data"))
        .env("HOME", dir.path("home"))
        .output()
        .unwrap()
}

fn write_config(dir: &Scratch, body: &str) {
    let cfg = dir.path("cfg/querywise");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("config.toml"), body).unwrap();
}

#[tokio::test]
async fn cli_logs_to_the_default_path_when_audit_is_on_and_tail_reads_it() {
    let dir = Scratch::new("cli");
    let _ = seeded(&dir, None).await;
    write_config(&dir, "audit = true\n");
    let db = dir.path("x.db");
    let db = db.to_str().unwrap();

    let ok = qw(&dir, &["-f", db, "-e", "SELECT id FROM t"]);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let bad = qw(&dir, &["-f", db, "-e", "DELETE FROM t"]);
    assert!(!bad.status.success());

    let log = dir.path("data/querywise/audit.jsonl");
    let l = lines(&log);
    assert_eq!(l.len(), 2, "{l:?}");
    let a: AuditRecord = serde_json::from_str(&l[0]).unwrap();
    let b: AuditRecord = serde_json::from_str(&l[1]).unwrap();
    assert_eq!((a.who.as_str(), a.decision.as_str()), ("cli", "ran"));
    assert_eq!(b.decision, "blocked");

    let t = qw(&dir, &["audit", "tail", "-n", "1"]);
    assert!(t.status.success(), "{}", String::from_utf8_lossy(&t.stderr));
    let out = String::from_utf8_lossy(&t.stdout);
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(
        out.contains("cli  blocked") && out.contains("DELETE FROM t"),
        "{out}"
    );

    let via_path = qw(&dir, &["audit", "tail", "--path", log.to_str().unwrap()]);
    assert_eq!(String::from_utf8_lossy(&via_path.stdout).lines().count(), 2);
}

#[tokio::test]
async fn cli_audit_is_off_by_default() {
    let dir = Scratch::new("off");
    let _ = seeded(&dir, None).await;
    let out = qw(
        &dir,
        &["-f", dir.path("x.db").to_str().unwrap(), "-e", "SELECT 1"],
    );
    assert!(out.status.success());
    assert!(!dir.path("data/querywise/audit.jsonl").exists());
}

#[tokio::test]
async fn cli_fails_closed_when_the_log_cannot_be_written() {
    let dir = Scratch::new("cliclosed");
    let _ = seeded(&dir, None).await;
    std::fs::write(dir.path("file"), "x").unwrap();
    write_config(
        &dir,
        &format!(
            "audit = true\naudit_log = \"{}\"\n",
            dir.path("file/a.jsonl").display()
        ),
    );
    let db = dir.path("x.db");
    let db = db.to_str().unwrap();
    let out = qw(&dir, &["-f", db, "--allow-writes", "-e", "DELETE FROM t"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("audit log") && err.contains("not run"),
        "{err}"
    );
    // audit is still on and still broken, so even a read is refused...
    let check = qw(&dir, &["-f", db, "-e", "SELECT COUNT(*) FROM t"]);
    assert!(!check.status.success());
    // ...and with audit off the rows are all still there.
    write_config(&dir, "");
    let check = qw(&dir, &["-f", db, "-e", "SELECT COUNT(*) FROM t"]);
    assert!(String::from_utf8_lossy(&check.stdout).contains('2'));
}

#[test]
fn cli_parses_with_and_without_the_subcommand() {
    let dir = Scratch::new("parse");
    let h = qw(&dir, &["audit", "tail", "--help"]);
    assert!(h.status.success());
    let text = String::from_utf8_lossy(&h.stdout);
    assert!(text.contains("--follow") && text.contains("--path") && text.contains("-n"));
    // Without a subcommand the old flags still need a connection.
    let none = qw(&dir, &[]);
    assert!(String::from_utf8_lossy(&none.stderr).contains("Provide a connection URL"));
    let v = qw(&dir, &["--help"]);
    assert!(String::from_utf8_lossy(&v.stdout).contains("--allow-writes"));
}
