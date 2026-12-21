//! Black box: run the real binary with `audit = true` and read the JSONL it
//! leaves. Uses only the binary and std, so it also compiles against a build
//! that has no audit log (where it must fail: no file is written).

#![cfg(not(windows))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "qw-cli-audit-{}-{}-{}",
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

/// Where querywise looks for config and data with the env set by `qw`: the
/// XDG folders on Linux and other Unixes, `$HOME/Library/Application Support`
/// on macOS (the `dirs` crate ignores XDG there). Windows uses Known Folders,
/// which no env var redirects, so the CLI tests do not run on Windows.
fn cfg_base(dir: &Dir) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        dir.p("home/Library/Application Support")
    } else {
        dir.p("cfg")
    }
}

fn data_base(dir: &Dir) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        dir.p("home/Library/Application Support")
    } else {
        dir.p("data")
    }
}

fn qw(dir: &Dir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_querywise"))
        .args(args)
        .env("XDG_CONFIG_HOME", dir.p("cfg"))
        .env("XDG_DATA_HOME", dir.p("data"))
        .env("HOME", dir.p("home"))
        .output()
        .unwrap()
}

fn config(dir: &Dir, body: &str) {
    let d = cfg_base(dir).join("querywise");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("config.toml"), body).unwrap();
}

fn log_lines(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .expect("the audit log was not written")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn the_binary_writes_started_and_result_lines_for_each_statement() {
    let dir = Dir::new("lines");
    config(&dir, "audit = true\n");
    let db = dir.p("x.db");
    std::fs::File::create(&db).unwrap(); // an empty file is a valid SQLite database
    let db = db.to_str().unwrap();

    for q in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, secret TEXT)",
        "INSERT INTO t (secret) VALUES ('hunter2')",
    ] {
        let out = qw(&dir, &["-f", db, "--allow-writes", "-e", q]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let out = qw(&dir, &["-f", db, "-e", "SELECT secret FROM t"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("hunter2"));
    let out = qw(&dir, &["-f", db, "-e", "DELETE FROM t"]);
    assert!(!out.status.success());

    let log = data_base(&dir).join("querywise/audit.jsonl");
    let recs = log_lines(&log);
    let query_lines: Vec<(&str, &str)> = recs
        .iter()
        .filter(|r| r["who"] == "cli")
        .map(|r| (r["decision"].as_str().unwrap(), r["sql"].as_str().unwrap()))
        .collect();
    assert_eq!(
        query_lines,
        [
            (
                "started",
                "CREATE TABLE t (id INTEGER PRIMARY KEY, secret TEXT)"
            ),
            (
                "ran",
                "CREATE TABLE t (id INTEGER PRIMARY KEY, secret TEXT)"
            ),
            ("started", "INSERT INTO t (secret) VALUES ('hunter2')"),
            ("ran", "INSERT INTO t (secret) VALUES ('hunter2')"),
            ("started", "SELECT secret FROM t"),
            ("ran", "SELECT secret FROM t"),
            ("blocked", "DELETE FROM t"),
        ]
    );
    // One schema record per start, and a started/result pair shares an id.
    assert_eq!(recs.iter().filter(|r| r["who"] == "schema").count(), 4);
    let cli: Vec<_> = recs.iter().filter(|r| r["who"] == "cli").collect();
    assert_eq!(cli[0]["id"], cli[1]["id"]);
    assert_ne!(cli[1]["id"], cli[2]["id"]);
    // Result values never reach the file (the SQL text may; that is documented).
    let ran = cli[5];
    assert_eq!(ran["row_count"], 1);
    let raw = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        raw.matches("hunter2").count(),
        2,
        "only inside INSERT's SQL"
    );
}

fn config_bytes(dir: &Dir, body: &[u8]) -> PathBuf {
    let d = cfg_base(dir).join("querywise");
    std::fs::create_dir_all(&d).unwrap();
    let path = d.join("config.toml");
    std::fs::write(&path, body).unwrap();
    path
}

/// Runs a write against an empty db with the given config bytes and checks
/// that querywise refused: non-zero exit, a message naming the path, the
/// reason and the fix, and the table was never created.
fn assert_refused(name: &str, body: &[u8], reason: &str) {
    let dir = Dir::new(name);
    let db = dir.p("x.db");
    std::fs::File::create(&db).unwrap();
    let path = config_bytes(&dir, body);
    let out = qw(
        &dir,
        &[
            "-f",
            db.to_str().unwrap(),
            "--allow-writes",
            "-e",
            "CREATE TABLE t (a INTEGER)",
        ],
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{name}: ran anyway: {err}");
    assert!(err.contains(path.to_str().unwrap()), "{name}: {err}");
    assert!(err.contains(reason), "{name}: wanted {reason:?} in {err}");
    assert!(err.contains("move it away"), "{name}: {err}");
    assert_eq!(
        std::fs::metadata(&db).unwrap().len(),
        0,
        "{name}: db changed"
    );
}

#[test]
fn a_config_with_a_syntax_error_refuses_to_run_queries() {
    assert_refused("syntax", b"max_rows = [oops\n", "line 1");
}

#[test]
fn a_config_that_is_not_utf8_refuses_to_run_queries() {
    assert_refused("utf8", b"audit = true\n# \xff\xfe\n", "UTF-8");
}

#[test]
fn a_config_with_a_quoted_audit_value_refuses_to_run_queries() {
    assert_refused("quoted", b"audit = \"true\"\n", "line 1");
}

#[test]
fn a_quoted_audit_key_next_to_a_broken_line_refuses_to_run_queries() {
    // No text scan can be trusted to spot `"audit" = true` here.
    assert_refused(
        "quotedkey",
        b"\"audit\" = true\nmax_rows = [oops\n",
        "line 2",
    );
}

#[cfg(unix)]
#[test]
fn an_unreadable_config_refuses_to_run_queries() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new("noread");
    let db = dir.p("x.db");
    std::fs::File::create(&db).unwrap();
    let path = config_bytes(&dir, b"max_rows = 5\n");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&path).is_ok() {
        return; // running as root: permissions do not apply
    }
    let out = qw(
        &dir,
        &[
            "-f",
            db.to_str().unwrap(),
            "--allow-writes",
            "-e",
            "CREATE TABLE t (a INTEGER)",
        ],
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "ran anyway: {err}");
    assert!(err.contains(path.to_str().unwrap()), "{err}");
    assert!(err.contains("ermission denied"), "{err}");
    assert!(err.contains("move it away"), "{err}");
    assert_eq!(std::fs::metadata(&db).unwrap().len(), 0);
}

#[cfg(unix)]
#[test]
fn a_config_behind_an_unreadable_directory_refuses_to_run_queries() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new("blockeddir");
    let db = dir.p("x.db");
    std::fs::File::create(&db).unwrap();
    config_bytes(&dir, b"audit = true\n");
    let cfg = cfg_base(&dir);
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&cfg).is_ok() {
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o700)).unwrap();
        return; // running as root: permissions do not apply
    }
    let out = qw(
        &dir,
        &[
            "-f",
            db.to_str().unwrap(),
            "--allow-writes",
            "-e",
            "CREATE TABLE t (a INTEGER)",
        ],
    );
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o700)).unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "ran anyway: {err}");
    assert!(err.contains("ermission denied"), "{err}");
    assert!(err.contains("move it away"), "{err}");
    assert_eq!(std::fs::metadata(&db).unwrap().len(), 0);
}

#[test]
fn a_missing_config_means_defaults() {
    let dir = Dir::new("noconfig");
    let db = dir.p("x.db");
    std::fs::File::create(&db).unwrap();
    let out = qw(
        &dir,
        &[
            "-f",
            db.to_str().unwrap(),
            "--allow-writes",
            "-e",
            "CREATE TABLE t (a INTEGER)",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).is_empty());
}

/// Runs the binary with a file-size limit and SIGXFSZ ignored, so a write
/// that does not fit fails with EFBIG instead of killing the process.
#[cfg(unix)]
fn qw_limited(dir: &Dir, args: &[&str]) -> Output {
    Command::new("sh")
        .arg("-c")
        .arg(r#"trap "" XFSZ; ulimit -f 64; exec "$BIN" "$@""#)
        .arg("sh")
        .args(args)
        .env("BIN", env!("CARGO_BIN_EXE_querywise"))
        .env("XDG_CONFIG_HOME", dir.p("cfg"))
        .env("XDG_DATA_HOME", dir.p("data"))
        .env("HOME", dir.p("home"))
        .output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn a_started_line_the_disk_cannot_hold_stops_the_write() {
    let dir = Dir::new("diskfull");
    let db = dir.p("x.db");
    std::fs::File::create(&db).unwrap();
    let db = db.to_str().unwrap();
    let out = qw(
        &dir,
        &[
            "-f",
            db,
            "--allow-writes",
            "-e",
            "CREATE TABLE t (a INTEGER)",
        ],
    );
    assert!(out.status.success());
    // A regular log already past the limit: it opens fine, every append fails.
    let log = dir.p("big.jsonl");
    std::fs::write(&log, format!("{}\n", "x".repeat(99)).repeat(10_000)).unwrap();
    config(
        &dir,
        &format!("audit = true\naudit_log = \"{}\"\n", log.display()),
    );
    let insert = "INSERT INTO t VALUES (1)";
    let out = qw_limited(&dir, &["-f", db, "--allow-writes", "-e", insert]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("the query was not run"), "{err}");
    // Control: without the limit the same command inserts, so the first
    // run did not fail for some other reason, and had changed nothing.
    config(&dir, "");
    let count = |dir: &Dir| {
        let o = qw(dir, &["-f", db, "-e", "SELECT COUNT(*) FROM t"]);
        String::from_utf8_lossy(&o.stdout).to_string()
    };
    assert!(count(&dir).contains("\n0\n"), "{}", count(&dir));
    config(
        &dir,
        &format!("audit = true\naudit_log = \"{}\"\n", log.display()),
    );
    let out = qw(&dir, &["-f", db, "--allow-writes", "-e", insert]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    config(&dir, "");
    assert!(count(&dir).contains("\n1\n"), "{}", count(&dir));
}
