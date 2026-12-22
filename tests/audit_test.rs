//! Audit log: every query and refusal leaves one JSON line, never a value, and
//! an unwritable log stops the query (fail closed).

use querywise::audit::{self, AuditLog, AuditRecord};
use querywise::db::Database;
use querywise::gate::Gate;
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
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
    let fresh = !dir.path("x.db").exists();
    if !fresh {
        let db = Database::connect(&url).await.unwrap();
        return Gate::new(db, log.map(|p| AuditLog::new(p.to_path_buf())));
    }
    let db = Database::connect(&url).await.unwrap();
    let gate = Gate::new(db, None);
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
    drop(gate);
    // A fresh gate on the same file, with the audit log under test.
    let db = Database::connect(&url).await.unwrap();
    Gate::new(db, log.map(|p| AuditLog::new(p.to_path_buf())))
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
    // "started" first, then the result, sharing one id.
    assert_eq!(all.len(), 2, "{all:?}");
    let started: AuditRecord = serde_json::from_str(&all[0]).unwrap();
    assert_eq!(started.decision, "started");
    let raw = &all[1];
    assert!(
        !raw.contains("hunter2") && !raw.contains("swordfish"),
        "{raw}"
    );
    let rec: AuditRecord = serde_json::from_str(raw).unwrap();
    assert_eq!(rec.id, started.id);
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
    let gate = seeded(&dir, Some(&bad)).await;
    gate.set_read_only(false);

    let err = gate
        .query("INSERT INTO t (secret) VALUES ('never')", "cli")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("audit log"), "{err}");
    assert!(err.to_string().contains("not run"), "{err}");
    assert!(err.downcast_ref::<audit::AuditError>().is_some());

    let plain = seeded(&dir, None).await;
    let n = plain.query("SELECT COUNT(*) FROM t", "cli").await.unwrap();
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
    assert_eq!(all.len(), 160);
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
    let mut f = audit::Follower::new(&path, offset);
    assert_eq!(f.poll().unwrap(), ["{\"n\":200}"]);
    assert!(f.poll().unwrap().is_empty());
    let (all, _) = audit::tail(&path, 1000).unwrap();
    assert_eq!(all.len(), 201);
}

#[test]
fn format_line_is_one_short_readable_line() {
    let rec = AuditRecord {
        ts: "2026-12-20T10:00:00.000Z".into(),
        id: "x".into(),
        sql_truncated: false,
        request_truncated: false,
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
        masked_columns: 0,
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

#[cfg(not(windows))]
fn qw(dir: &Scratch, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_querywise"))
        .args(args)
        .env("XDG_CONFIG_HOME", dir.path("cfg"))
        .env("XDG_DATA_HOME", dir.path("data"))
        .env("HOME", dir.path("home"))
        .output()
        .unwrap()
}

#[cfg(not(windows))]
/// Where querywise looks for config and data with the env set by `qw`: the
/// XDG folders on Linux and other Unixes, `$HOME/Library/Application Support`
/// on macOS (the `dirs` crate ignores XDG there). Windows uses Known Folders,
/// which no env var redirects, so the CLI tests do not run on Windows.
fn cfg_base(dir: &Scratch) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        dir.path("home/Library/Application Support")
    } else {
        dir.path("cfg")
    }
}

#[cfg(not(windows))]
fn data_base(dir: &Scratch) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        dir.path("home/Library/Application Support")
    } else {
        dir.path("data")
    }
}

#[cfg(not(windows))]
fn write_config(dir: &Scratch, body: &str) {
    let cfg = cfg_base(dir).join("querywise");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("config.toml"), body).unwrap();
}

#[cfg(not(windows))]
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

    let log = data_base(&dir).join("querywise/audit.jsonl");
    let l = lines(&log);
    // Per run: one "schema" line at startup, then the query (started + ran,
    // or one blocked line).
    let d: Vec<String> = l
        .iter()
        .map(|x| serde_json::from_str::<AuditRecord>(x).unwrap())
        .map(|r| format!("{}:{}", r.who, r.decision))
        .collect();
    assert_eq!(
        d,
        [
            "schema:ran",
            "cli:started",
            "cli:ran",
            "schema:ran",
            "cli:blocked"
        ]
    );

    let t = qw(&dir, &["audit", "tail", "-n", "1"]);
    assert!(t.status.success(), "{}", String::from_utf8_lossy(&t.stderr));
    let out = String::from_utf8_lossy(&t.stdout);
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(
        out.contains("cli  blocked") && out.contains("DELETE FROM t"),
        "{out}"
    );

    let via_path = qw(&dir, &["audit", "tail", "--path", log.to_str().unwrap()]);
    assert_eq!(String::from_utf8_lossy(&via_path.stdout).lines().count(), 5);
}

#[cfg(not(windows))]
#[tokio::test]
async fn cli_audit_is_off_by_default() {
    let dir = Scratch::new("off");
    let _ = seeded(&dir, None).await;
    let out = qw(
        &dir,
        &["-f", dir.path("x.db").to_str().unwrap(), "-e", "SELECT 1"],
    );
    assert!(out.status.success());
    assert!(!data_base(&dir).join("querywise/audit.jsonl").exists());
}

#[cfg(not(windows))]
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

#[cfg(not(windows))]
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

// ---- hardening: opening the file, started records, schema, timeouts ----

fn all_records(path: &Path) -> Vec<AuditRecord> {
    lines(path)
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn a_started_line_is_written_before_the_result_with_the_same_id() {
    let dir = Scratch::new("started");
    let log = dir.path("audit.jsonl");
    let gate = seeded(&dir, Some(&log)).await;
    gate.query("SELECT id FROM t", "cli").await.unwrap();
    gate.query("SELECT nope FROM t", "cli").await.unwrap_err();
    let r = all_records(&log);
    let d: Vec<&str> = r.iter().map(|x| x.decision.as_str()).collect();
    assert_eq!(d, ["started", "ran", "started", "error"]);
    assert_eq!(r[0].id, r[1].id);
    assert_eq!(r[2].id, r[3].id);
    assert_ne!(r[0].id, r[2].id);
    assert_eq!(r[0].sql, r[1].sql);
    assert_eq!(r[0].row_count, None);
}

#[tokio::test]
async fn a_device_as_the_log_is_refused_at_open() {
    // Not a write-failure test: /dev/full is not a regular file, so the open
    // is refused before any write. Real write failures are tested below and
    // in cli_audit_test.rs.
    if !Path::new("/dev/full").exists() {
        return;
    }
    let dir = Scratch::new("full");
    let gate = seeded(&dir, Some(Path::new("/dev/full"))).await;
    gate.set_read_only(false);
    let err = gate
        .query("INSERT INTO t (secret) VALUES ('never')", "cli")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("is not a regular file"), "{err}");
    let plain = seeded(&dir, None).await;
    let n = plain.query("SELECT COUNT(*) FROM t", "cli").await.unwrap();
    assert_eq!(n.rows[0][0], "2");
}

/// A log already bigger than the file-size limit (`ulimit -f 64`: 32 or 64 KiB
/// depending on the shell), so any append fails with EFBIG once SIGXFSZ is
/// ignored. A regular file, so it passes the open checks.
#[cfg(unix)]
fn oversize_log(path: &Path) {
    std::fs::write(path, format!("{}\n", "x".repeat(99)).repeat(10_000)).unwrap();
}

/// Re-runs this test binary on one test, under a file-size limit if asked.
#[cfg(unix)]
fn run_child(test: &str, dir: &Scratch, log: &Path, limited: bool) -> std::process::Output {
    let script = if limited {
        r#"trap "" XFSZ; ulimit -f 64; exec "$0" --exact "$1" --nocapture --test-threads=1"#
    } else {
        r#"exec "$0" --exact "$1" --nocapture --test-threads=1"#
    };
    Command::new("sh")
        .arg("-c")
        .arg(script)
        .arg(std::env::current_exe().unwrap())
        .arg(test)
        .env("QW_CHILD_DIR", &dir.0)
        .env("QW_CHILD_LOG", log)
        .output()
        .unwrap()
}

#[cfg(unix)]
async fn child_gate() -> Option<(Gate, PathBuf)> {
    let dir = std::env::var("QW_CHILD_DIR").ok()?;
    let log = std::env::var("QW_CHILD_LOG").ok()?;
    let url = format!("sqlite:{}/x.db?mode=rw", dir);
    let db = Database::connect(&url).await.unwrap();
    Some((
        Gate::new(db, Some(AuditLog::new(PathBuf::from(&log)))),
        log.into(),
    ))
}

#[cfg(unix)]
#[tokio::test]
async fn a_refusal_the_disk_cannot_hold_is_an_error() {
    const NAME: &str = "a_refusal_the_disk_cannot_hold_is_an_error";
    if let Some((gate, _)) = child_gate().await {
        let err = gate.refusal("DELETE FROM t", "tui", None).unwrap_err();
        assert!(
            matches!(err, audit::AuditError::RefusalNotLogged { .. }),
            "{err}"
        );
        println!("CHILD-OK {err}");
        return;
    }
    let dir = Scratch::new("refusal-full");
    let _ = seeded(&dir, None).await;
    let log = dir.path("audit.jsonl");
    oversize_log(&log);
    let out = run_child(NAME, &dir, &log, true);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("CHILD-OK"),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Control: without the limit the same refusal is recorded, so the child
    // would fail its assertion. That shows the limit is what caused the error.
    let out = run_child(NAME, &dir, &log, false);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("CHILD-OK"));
}

#[tokio::test]
async fn a_timeout_is_logged_as_timeout_with_the_may_still_run_note() {
    let dir = Scratch::new("timeout");
    let log = dir.path("audit.jsonl");
    let url = format!("sqlite:{}?mode=rwc", dir.path("x.db").display());
    let db = Database::connect(&url).await.unwrap();
    db.set_limits(1000, std::time::Duration::from_millis(50));
    let gate = Gate::new(db, Some(AuditLog::new(log.clone())));
    let err = gate
        .query(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 2000000000) SELECT count(*) FROM c",
            "cli",
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
    let rec = last(&log);
    assert_eq!(rec.decision, "timeout");
    assert!(
        rec.reason.unwrap().contains("may still finish it"),
        "reason must say the statement may still have run"
    );
}

#[tokio::test]
async fn a_schema_read_leaves_one_record_not_one_per_catalog_statement() {
    let dir = Scratch::new("schema");
    let log = dir.path("audit.jsonl");
    let gate = seeded(&dir, Some(&log)).await;
    let schema = gate.schema().await.unwrap();
    assert_eq!(schema.tables.len(), 1);
    let r = all_records(&log);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0].who, "schema");
    assert_eq!(r[0].decision, "ran");
    assert_eq!(r[0].row_count, Some(1));
}

#[tokio::test]
async fn a_schema_read_fails_closed_when_the_log_is_unwritable() {
    let dir = Scratch::new("schemaclosed");
    std::fs::write(dir.path("file"), "x").unwrap();
    let gate = seeded(&dir, Some(&dir.path("file").join("a.jsonl"))).await;
    let err = gate.schema().await.unwrap_err();
    assert!(err.downcast_ref::<audit::AuditError>().is_some(), "{err}");
}

#[tokio::test]
async fn sql_and_request_are_capped_at_64_kib_with_a_flag() {
    let dir = Scratch::new("cap");
    let log = dir.path("audit.jsonl");
    let gate = seeded(&dir, Some(&log)).await;
    let big = "é".repeat(60_000); // 120,000 bytes, multi-byte on purpose
    let sql = format!("SELECT '{big}'");
    gate.query_for_request(&sql, "cli", Some(&big))
        .await
        .unwrap();
    let rec = last(&log);
    assert!(rec.sql.len() <= 64 * 1024 && rec.sql.len() > 60 * 1024);
    assert!(rec.request.unwrap().len() <= 64 * 1024);
    assert!(rec.sql_truncated);
    assert!(rec.request_truncated);
    gate.query("SELECT 1", "cli").await.unwrap();
    assert!(!last(&log).sql_truncated);
}

#[tokio::test]
async fn a_refusal_with_an_unwritable_log_is_an_error_not_silence() {
    let dir = Scratch::new("refusal");
    std::fs::write(dir.path("file"), "x").unwrap();
    let bad = dir.path("file").join("audit.jsonl");
    let gate = seeded(&dir, Some(&bad)).await;
    let err = gate.refusal("DELETE FROM t", "tui", None).unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("audit log unavailable") && text.contains("audit.jsonl"),
        "{text}"
    );
    // A statement the policy allows needs no record, so no error.
    assert_eq!(gate.refusal("SELECT 1", "tui", None).unwrap(), None);
    // With a good log it is refused and recorded.
    let log = dir.path("ok.jsonl");
    let gate = seeded(&dir, Some(&log)).await;
    assert!(gate
        .refusal("DELETE FROM t", "tui", None)
        .unwrap()
        .is_some());
    assert_eq!(last(&log).decision, "blocked");
}

#[tokio::test]
async fn a_locked_gate_runs_nothing() {
    let dir = Scratch::new("locked");
    let mut gate = seeded(&dir, None).await;
    gate.lock("config broken".to_string());
    assert!(gate.query("SELECT 1", "cli").await.is_err());
    assert!(gate.schema().await.is_err());
    assert_eq!(
        gate.refusal("SELECT 1", "tui", None).unwrap().as_deref(),
        Some("config broken")
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_log_is_refused_and_the_target_is_untouched() {
    let dir = Scratch::new("symlink");
    let target = dir.path("victim.txt");
    std::fs::write(&target, "keep\n").unwrap();
    let link = dir.path("audit.jsonl");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let err = AuditLog::new(link).open().err().expect("must refuse");
    assert!(err.to_string().contains("symbolic link"), "{err}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep\n");
    // A dangling link must not be created through, either.
    let dangling = dir.path("dangling.jsonl");
    std::os::unix::fs::symlink(dir.path("new-target"), &dangling).unwrap();
    assert!(AuditLog::new(dangling).open().is_err());
    assert!(!dir.path("new-target").exists());
}

#[cfg(unix)]
#[test]
fn a_log_with_a_loose_mode_is_tightened_to_0600() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Scratch::new("loose");
    let path = dir.path("audit.jsonl");
    std::fs::write(&path, "").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    AuditLog::new(path.clone()).open().unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o600);
}

#[cfg(unix)]
#[test]
fn a_loose_log_we_cannot_chmod_is_refused() {
    // /dev/null is world-writable, not ours to chmod, and not a regular file.
    assert!(AuditLog::new(PathBuf::from("/dev/null")).open().is_err());
}

#[test]
fn follow_survives_rotation_and_deletion_and_never_prints_half_a_line() {
    use std::io::Write;
    let dir = Scratch::new("follow");
    let path = dir.path("audit.jsonl");
    std::fs::write(&path, "{\"n\":1}\n").unwrap();
    let (got, off) = audit::tail(&path, 10).unwrap();
    assert_eq!(got.len(), 1);
    let mut f = audit::Follower::new(&path, off);
    assert!(f.poll().unwrap().is_empty());

    // A half line is held back until its newline arrives.
    let append = |text: &str| {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap()
    };
    append("{\"n\":2");
    assert!(f.poll().unwrap().is_empty());
    append("}\n{\"n\":3}\n");
    assert_eq!(f.poll().unwrap(), ["{\"n\":2}", "{\"n\":3}"]);

    // Rotation: the old file is moved away, a new one takes the path. What
    // was written to the old one last is still delivered, then the new file
    // is read from its start.
    // Rename rotation needs a file identity (device and inode), which only
    // Unix has on stable Rust; on Windows this case is a documented limit.
    #[cfg(unix)]
    {
        append("{\"n\":4}\n");
        std::fs::rename(&path, dir.path("audit.jsonl.1")).unwrap();
        std::fs::write(&path, "{\"n\":5,\"pad\":\"xxxxxxxxxx\"}\n").unwrap();
        assert_eq!(
            f.poll().unwrap(),
            ["{\"n\":4}", "{\"n\":5,\"pad\":\"xxxxxxxxxx\"}"]
        );
    }

    // Truncation in place (copytruncate style): read again from the start.
    std::fs::write(&path, "{\"n\":6}\n").unwrap();
    assert_eq!(f.poll().unwrap(), ["{\"n\":6}"]);

    // Deletion: no error, no exit; when the file comes back it is read.
    std::fs::remove_file(&path).unwrap();
    assert!(f.poll().unwrap().is_empty());
    assert!(f.poll().unwrap().is_empty());
    std::fs::write(&path, "{\"n\":7}\n").unwrap();
    assert_eq!(f.poll().unwrap(), ["{\"n\":7}"]);
}

#[test]
fn follow_errors_name_the_path() {
    let dir = Scratch::new("followerr");
    // A directory where the file should be: metadata works, opening for
    // reading and reading it fails.
    let path = dir.path("audit.jsonl");
    std::fs::create_dir(&path).unwrap();
    let mut f = audit::Follower::new(&path, 0);
    let err = f.poll().unwrap_err();
    assert!(err.to_string().contains("audit.jsonl"), "{err}");
}

#[tokio::test]
async fn a_torn_last_line_does_not_swallow_the_next_record() {
    let dir = Scratch::new("torn");
    let log = dir.path("audit.jsonl");
    let good = serde_json::to_string(&AuditRecord::new("cli", None, "SELECT 0")).unwrap();
    std::fs::write(&log, format!("{good}\n{{\"ts\":\"2026-12-2")).unwrap();
    let gate = seeded(&dir, Some(&log)).await;
    gate.query("SELECT 1", "cli").await.unwrap();
    let text = std::fs::read_to_string(&log).unwrap();
    let parsed: Vec<AuditRecord> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    // SELECT 0, the schema record, the started line and the result line.
    let sqls: Vec<&str> = parsed.iter().map(|r| r.sql.as_str()).collect();
    assert_eq!(
        sqls.iter().filter(|s| **s == "SELECT 1").count(),
        2,
        "{text}"
    );
    assert!(sqls.contains(&"SELECT 0"), "{text}");
    let torn = text
        .lines()
        .filter(|l| serde_json::from_str::<AuditRecord>(l).is_err())
        .count();
    assert_eq!(torn, 1, "the partial line stays alone: {text}");
    assert!(text.ends_with('\n'));
}

#[test]
fn the_cap_cuts_inside_a_two_byte_char_back_to_a_whole_one() {
    // "a" then 2-byte chars: char starts are odd, so byte 65536 is the middle
    // of a char and a naive cut at the cap would split it.
    let text = format!("a{}", "é".repeat(40_000));
    assert!(!text.is_char_boundary(audit::MAX_LOGGED_TEXT_BYTES));
    let rec = AuditRecord::new("cli", Some(&text), &text);
    for cut in [&rec.sql, rec.request.as_ref().unwrap()] {
        assert_eq!(cut.len(), 65_535, "one byte short of the cap, not past it");
        assert!(cut.ends_with('é'));
        assert!(std::str::from_utf8(cut.as_bytes()).is_ok());
    }
    assert!(rec.sql_truncated && rec.request_truncated);
}

#[test]
fn the_truncation_flags_say_which_field_was_cut() {
    let big = "x".repeat(70_000);
    let only_sql = AuditRecord::new("cli", Some("short"), &big);
    assert!(only_sql.sql_truncated && !only_sql.request_truncated);
    let only_request = AuditRecord::new("cli", Some(&big), "SELECT 1");
    assert!(!only_request.sql_truncated && only_request.request_truncated);
}

#[test]
fn format_line_strips_bidi_and_other_format_characters() {
    let evil = "SELECT '\u{202E}gnirts\u{202C}', '\u{2066}a\u{2069}', 'x\u{200B}y\u{200F}\u{061C}\u{FEFF}z\u{2028}w'";
    let mut rec = AuditRecord::new("cli\u{202E}", None, evil);
    rec.decision = "ran\u{2067}".into();
    let out = audit::format_line(&serde_json::to_string(&rec).unwrap());
    for c in out.chars() {
        let n = c as u32;
        assert!(
            !(0x202A..=0x202E).contains(&n)
                && !(0x2066..=0x2069).contains(&n)
                && ![0x200B, 0x200E, 0x200F, 0x061C, 0xFEFF, 0x2028].contains(&n),
            "{n:#x} survived in {out:?}"
        );
    }
    assert!(out.contains("gnirts") && out.contains("x y"), "{out}");
}

#[tokio::test]
async fn schema_as_writes_the_given_who_and_schema_keeps_its_own() {
    let dir = Scratch::new("schemaas");
    let log = dir.path("audit.jsonl");
    let gate = seeded(&dir, Some(&log)).await;
    gate.schema_as("mcp").await.unwrap();
    gate.schema().await.unwrap();
    let r = all_records(&log);
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!(r[0].who, "mcp");
    assert_eq!(r[1].who, "schema");
}

#[tokio::test]
async fn a_pinned_gate_stays_read_only_and_still_audits_the_refusal() {
    let dir = Scratch::new("pinned");
    let log = dir.path("audit.jsonl");
    let mut gate = seeded(&dir, Some(&log)).await;
    gate.pin_read_only();
    gate.set_read_only(false);
    assert!(gate.is_read_only());
    assert!(gate.query("DELETE FROM t", "mcp").await.is_err());
    let r = all_records(&log);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0].decision, "blocked");
    assert_eq!(r[0].who, "mcp");
    // Without the pin the same call does turn read-only off.
    let dir2 = Scratch::new("unpinned");
    let g2 = seeded(&dir2, None).await;
    g2.set_read_only(false);
    assert!(!g2.is_read_only());
}

#[tokio::test]
async fn audit_refusal_writes_one_blocked_line_and_errors_on_an_unwritable_log() {
    let dir = Scratch::new("auditrefusal");
    let log = dir.path("audit.jsonl");
    let gate = seeded(&dir, Some(&log)).await;
    gate.audit_refusal("SELECT 1", "mcp", "statement too long")
        .unwrap();
    let r = all_records(&log);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].decision, "blocked");
    assert_eq!(r[0].who, "mcp");
    assert_eq!(r[0].reason.as_deref(), Some("statement too long"));

    let dir2 = Scratch::new("auditrefusal2");
    std::fs::write(dir2.path("file"), "x").unwrap();
    let bad = seeded(&dir2, Some(&dir2.path("file").join("a.jsonl"))).await;
    assert!(bad.audit_refusal("SELECT 1", "mcp", "x").is_err());
    // Audit off: nothing to write, no error.
    let dir3 = Scratch::new("auditrefusal3");
    let off = seeded(&dir3, None).await;
    off.audit_refusal("SELECT 1", "mcp", "x").unwrap();
}
