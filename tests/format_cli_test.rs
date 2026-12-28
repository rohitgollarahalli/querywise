//! Black box: `-e --format csv|json` on the real binary. stdout must hold
//! only data, so a script can pipe it.

#![cfg(not(windows))]

use std::path::PathBuf;
use std::process::{Command, Output};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "qw-cli-fmt-{}-{}-{}",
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

fn cfg_dir(dir: &Dir) -> PathBuf {
    if cfg!(target_os = "macos") {
        dir.p("home/Library/Application Support/querywise")
    } else {
        dir.p("cfg/querywise")
    }
}

fn qw(dir: &Dir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_querywise"))
        .arg("-f")
        .arg(dir.p("x.db"))
        .args(args)
        .env("XDG_CONFIG_HOME", dir.p("cfg"))
        .env("XDG_DATA_HOME", dir.p("data"))
        .env("HOME", dir.p("home"))
        .output()
        .unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn seeded(name: &str, config: &str) -> Dir {
    let d = Dir::new(name);
    std::fs::write(d.p("x.db"), b"").unwrap();
    std::fs::create_dir_all(cfg_dir(&d)).unwrap();
    std::fs::write(cfg_dir(&d).join("config.toml"), config).unwrap();
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, email TEXT, n INTEGER, r REAL, b BLOB)",
        "INSERT INTO t (name, email, n, r, b) VALUES \
         ('a,b', 'x@y.z', 9223372036854775807, 0.1, x'00ff')",
        "INSERT INTO t (name, email, n, r, b) VALUES \
         ('say \"hi\"', NULL, -1, 2.5, NULL)",
        "INSERT INTO t (name, email, n, r, b) VALUES ('l1' || char(10) || 'l2', '', 0, 0, x'41')",
        "INSERT INTO t (name, email, n, r, b) VALUES ('NULL', 'q@y.z', 1, 1, NULL)",
    ] {
        let o = qw(&d, &["--allow-writes", "-e", sql]);
        assert!(o.status.success(), "{}", err(&o));
    }
    d
}

const MASK_EMAIL: &str = "[[mask]]\ntable = \"t\"\ncolumns = [\"email\"]\n";

#[test]
fn tsv_stays_the_default_and_keeps_the_summary_on_stdout() {
    let d = seeded("tsv", "");
    let a = qw(&d, &["-e", "SELECT id, n FROM t WHERE id = 1"]);
    let b = qw(
        &d,
        &["--format", "tsv", "-e", "SELECT id, n FROM t WHERE id = 1"],
    );
    assert!(a.status.success() && b.status.success());
    assert_eq!(out(&a).lines().next(), Some("id\tn"));
    assert_eq!(out(&a).lines().nth(1), Some("1\t9223372036854775807"));
    assert!(out(&a).contains("1 row"));
    assert_eq!(out(&a).split(" (").next(), out(&b).split(" (").next());
}

#[test]
fn csv_is_rfc4180_with_null_empty_and_blob_told_apart() {
    let d = seeded("csv", "");
    let o = qw(
        &d,
        &[
            "--format",
            "csv",
            "-e",
            "SELECT name, email, b FROM t ORDER BY id",
        ],
    );
    assert!(o.status.success(), "{}", err(&o));
    let text = out(&o);
    let rows: Vec<Vec<String>> = csv::ReaderBuilder::new()
        .has_headers(false)
        .from_reader(text.as_bytes())
        .records()
        .map(|r| r.unwrap().iter().map(String::from).collect())
        .collect();
    assert_eq!(rows[0], ["name", "email", "b"]);
    assert_eq!(rows[1], ["a,b", "x@y.z", "<binary>"]);
    assert_eq!(rows[2][0], "say \"hi\"");
    assert_eq!(rows[3][0], "l1\nl2");
    assert_eq!(rows[4][0], "NULL");
    // NULL is an unquoted empty field, an empty string is "".
    assert!(text.contains("\"say \"\"hi\"\"\",,"), "{text}");
    assert!(text.contains("\"l1\nl2\",\"\","), "{text}");
    // Stdout is data only; the summary is on stderr.
    assert!(!text.contains(" ms)"), "{text}");
    assert!(err(&o).contains("4 rows"), "{}", err(&o));
}

#[test]
fn json_is_an_array_of_objects_with_exact_numbers() {
    let d = seeded("json", "");
    let o = qw(
        &d,
        &[
            "--format",
            "json",
            "-e",
            "SELECT name, email, n, r, b FROM t ORDER BY id",
        ],
    );
    assert!(o.status.success(), "{}", err(&o));
    let text = out(&o);
    assert!(text.contains("9223372036854775807"), "{text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 4);
    assert_eq!(v[0]["name"], "a,b");
    assert_eq!(v[0]["b"], "<binary>");
    assert!(v[1]["email"].is_null());
    assert!(v[1]["b"].is_null());
    assert_eq!(v[2]["email"], "");
    assert_eq!(v[3]["name"], "NULL");
    assert_eq!(v[2]["name"], "l1\nl2");
    assert!(!text.contains(" ms)"), "{text}");
    assert!(err(&o).contains("4 rows"), "{}", err(&o));
}

#[test]
fn max_rows_still_applies_and_its_hint_goes_to_stderr() {
    let d = seeded("cap", "max_rows = 2\n");
    for fmt in ["csv", "json"] {
        let o = qw(&d, &["--format", fmt, "-e", "SELECT id FROM t ORDER BY id"]);
        assert!(o.status.success(), "{}", err(&o));
        let t = out(&o);
        if fmt == "json" {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            assert_eq!(v.as_array().unwrap().len(), 2, "{t}");
        } else {
            assert_eq!(t.lines().count(), 3, "{t}");
        }
        assert!(err(&o).contains("max_rows"), "{}", err(&o));
        assert!(!t.contains("max_rows"), "{t}");
    }
}

#[test]
fn errors_go_to_stderr_with_a_failing_exit_and_empty_stdout() {
    let d = seeded("err", "");
    for fmt in ["csv", "json"] {
        let o = qw(&d, &["--format", fmt, "-e", "SELECT * FROM nope"]);
        assert!(!o.status.success());
        assert!(o.stdout.is_empty(), "{}", out(&o));
        assert!(err(&o).contains("nope"), "{}", err(&o));
        let o = qw(&d, &["--format", fmt, "-e", "DELETE FROM t"]);
        assert!(!o.status.success());
        assert!(o.stdout.is_empty(), "{}", out(&o));
    }
    // JSON cannot hold two columns with one name: refused, not merged.
    let o = qw(&d, &["--format", "json", "-e", "SELECT id, id FROM t"]);
    assert!(!o.status.success());
    assert!(o.stdout.is_empty());
    assert!(err(&o).contains("duplicate column"), "{}", err(&o));
}

#[test]
fn masked_columns_stay_masked_in_every_format() {
    let d = seeded("mask", MASK_EMAIL);
    for fmt in ["tsv", "csv", "json"] {
        let o = qw(&d, &["--format", fmt, "-e", "SELECT * FROM t"]);
        assert!(o.status.success(), "{fmt}: {}", err(&o));
        let t = format!("{}{}", out(&o), err(&o));
        assert!(!t.contains("x@y.z") && !t.contains("q@y.z"), "{fmt}: {t}");
        assert!(t.contains("***"), "{fmt}: {t}");
    }
    // A masked NULL is masked text, not null.
    let o = qw(
        &d,
        &["--format", "json", "-e", "SELECT email FROM t ORDER BY id"],
    );
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert!(v.as_array().unwrap().iter().all(|r| r["email"].is_string()));
}

#[test]
fn format_without_execute_is_a_usage_error() {
    let d = seeded("usage", "");
    let o = qw(&d, &["--format", "json"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("--execute"), "{}", err(&o));
    let o = qw(&d, &["--format", "xml", "-e", "SELECT 1"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("tsv"), "{}", err(&o));
}

#[test]
fn text_that_is_not_utf8_never_reaches_stdout_raw() {
    let d = seeded("utf8", "");
    for fmt in ["csv", "json"] {
        let o = qw(
            &d,
            &["--format", fmt, "-e", "SELECT CAST(x'ff41' AS TEXT) AS bad"],
        );
        assert!(o.status.success(), "{}", err(&o));
        // `out` panics on invalid UTF-8, so a raw byte would fail here.
        assert!(out(&o).contains("<binary>"), "{}", out(&o));
    }
}

#[test]
fn truncation_leaves_a_stable_stderr_line() {
    let d = seeded("trunc", "max_rows = 2\n");
    for fmt in ["csv", "json"] {
        let o = qw(&d, &["--format", fmt, "-e", "SELECT id FROM t ORDER BY id"]);
        assert!(o.status.success());
        assert!(
            err(&o)
                .lines()
                .any(|l| l.starts_with("querywise: truncated:")),
            "{}",
            err(&o)
        );
        assert!(!out(&o).contains("querywise:"));
    }
    let d = seeded("notrunc", "");
    let o = qw(&d, &["--format", "csv", "-e", "SELECT id FROM t"]);
    assert!(!err(&o).contains("querywise: truncated:"), "{}", err(&o));
}

#[test]
fn empty_csv_result_prints_nothing_on_stdout() {
    let d = seeded("empty", "");
    let o = qw(
        &d,
        &["--format", "csv", "-e", "SELECT id FROM t WHERE id < 0"],
    );
    assert!(o.status.success(), "{}", err(&o));
    assert!(o.stdout.is_empty(), "{:?}", out(&o));
    let o = qw(
        &d,
        &["--format", "json", "-e", "SELECT id FROM t WHERE id < 0"],
    );
    assert_eq!(out(&o), "[]\n");
}

#[cfg(target_os = "linux")]
#[test]
fn a_failing_stdout_makes_the_exit_code_non_zero() {
    let d = seeded("full", "");
    for fmt in ["csv", "json"] {
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let o = Command::new(env!("CARGO_BIN_EXE_querywise"))
            .arg("-f")
            .arg(d.p("x.db"))
            .args(["--format", fmt, "-e", "SELECT id FROM t"])
            .env("XDG_CONFIG_HOME", d.p("cfg"))
            .env("XDG_DATA_HOME", d.p("data"))
            .env("HOME", d.p("home"))
            .stdout(full)
            .output()
            .unwrap();
        assert!(!o.status.success(), "{fmt}: exit 0 on a full disk");
        assert!(err(&o).contains("stdout"), "{}", err(&o));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn tsv_to_a_full_disk_fails_cleanly_without_a_panic() {
    let d = seeded("tsvfull", "");
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_querywise"))
        .arg("-f")
        .arg(d.p("x.db"))
        .args(["--format", "tsv", "-e", "SELECT id FROM t"])
        .env("XDG_CONFIG_HOME", d.p("cfg"))
        .env("XDG_DATA_HOME", d.p("data"))
        .env("HOME", d.p("home"))
        .stdout(full)
        .output()
        .unwrap();
    assert!(!o.status.success(), "exit 0 on a full disk");
    assert_ne!(o.status.code(), Some(101), "{}", err(&o));
    assert!(!err(&o).contains("panicked"), "{}", err(&o));
    assert!(err(&o).contains("stdout"), "{}", err(&o));
}

#[cfg(unix)]
#[test]
fn tsv_into_a_pipe_closed_early_exits_zero_without_a_panic() {
    use std::io::Read;
    use std::process::Stdio;
    let d = seeded("tsvpipe", "max_rows = 100000\n");
    let mut child = Command::new(env!("CARGO_BIN_EXE_querywise"))
        .arg("-f")
        .arg(d.p("x.db"))
        .args([
            "--format",
            "tsv",
            "-e",
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 20000) \
             SELECT x, 'padding padding padding' FROM c",
        ])
        .env("XDG_CONFIG_HOME", d.p("cfg"))
        .env("XDG_DATA_HOME", d.p("data"))
        .env("HOME", d.p("home"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut one = [0u8; 1];
    stdout.read_exact(&mut one).unwrap();
    drop(stdout);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = child.wait().unwrap();
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(status.success(), "{status:?} {stderr}");
}
