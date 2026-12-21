//! Black box: run the real binary with `audit = true` and read the JSONL it
//! leaves. Uses only the binary and std, so it also compiles against a build
//! that has no audit log (where it must fail: no file is written).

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
    let d = dir.p("cfg/querywise");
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

    let log = dir.p("data/querywise/audit.jsonl");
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

#[test]
fn a_broken_config_that_asks_for_audit_refuses_to_run_queries() {
    let dir = Dir::new("brokencfg");
    let db = dir.p("x.db");
    std::fs::File::create(&db).unwrap();
    let db = db.to_str().unwrap();
    config(&dir, "audit = true\nmax_rows = [oops\n");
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
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("audit = true") && err.contains("refused"),
        "{err}"
    );
    // Without the audit line the old behaviour stays: warn, use defaults, run.
    config(&dir, "max_rows = [oops\n");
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
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("warning"));
}
