//! Black box: the real binary with `[[mask]]` rules. `-e` is what scripts and
//! agents shell out to, so it must never print a masked value.

#![cfg(not(windows))]

use std::path::PathBuf;
use std::process::{Command, Output};

const CANARY: &str = "bob@x.com";

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "qw-cli-mask-{}-{}-{}",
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

fn cfg_base(dir: &Dir) -> PathBuf {
    if cfg!(target_os = "macos") {
        dir.p("home/Library/Application Support")
    } else {
        dir.p("cfg")
    }
}

fn qw(dir: &Dir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_querywise"))
        .args(["-f"])
        .arg(dir.p("x.db"))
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

fn seeded(name: &str, rules: &str) -> Dir {
    let d = Dir::new(name);
    // Create the file first: `-f` opens an existing database.
    std::fs::write(d.p("x.db"), b"").unwrap();
    for sql in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, email TEXT)",
        &format!("INSERT INTO users (name, email) VALUES ('Bob', '{CANARY}')"),
    ] {
        let o = qw(&d, &["--allow-writes", "-e", sql]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }
    config(&d, rules);
    d
}

const RULES: &str = "[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\n";

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn e_flag_output_is_masked() {
    let d = seeded("e", RULES);
    for sql in [
        "SELECT * FROM users",
        "SELECT email FROM users",
        "SELECT email AS e, id FROM users ORDER BY id",
        "SELECT u.* FROM users u",
    ] {
        let o = qw(&d, &["-e", sql]);
        assert!(o.status.success(), "{sql}: {}", text(&o));
        let t = text(&o);
        assert!(!t.contains(CANARY), "{sql}: {t}");
        assert!(t.contains("***"), "{sql}: {t}");
    }
    let o = qw(&d, &["-e", "SELECT name FROM users"]);
    assert!(text(&o).contains("Bob"));
}

#[test]
fn e_flag_refuses_filters_on_masked_columns() {
    let d = seeded("filter", RULES);
    for sql in [
        "SELECT id FROM users WHERE email LIKE 'b%'",
        "SELECT lower(email) AS e FROM users",
        "SELECT email, count(*) FROM users GROUP BY email",
        "SELECT DISTINCT email FROM users",
    ] {
        let o = qw(&d, &["-e", sql]);
        assert!(!o.status.success(), "{sql}");
        assert!(text(&o).contains("masked"), "{sql}: {}", text(&o));
        assert!(!text(&o).contains(CANARY));
    }
}

#[test]
fn a_mask_typo_stops_the_query_instead_of_turning_masking_off() {
    let d = seeded(
        "typo",
        "[[masks]]\ntable = \"users\"\ncolumns = [\"email\"]\n",
    );
    let o = qw(&d, &["-e", "SELECT * FROM users"]);
    assert!(!o.status.success());
    let t = text(&o);
    assert!(!t.contains(CANARY), "{t}");
    assert!(t.contains("masks"), "{t}");
    // Also a bad mode.
    config(
        &d,
        "[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\nmode = \"hsah\"\n",
    );
    let o = qw(&d, &["-e", "SELECT * FROM users"]);
    assert!(!o.status.success());
    assert!(!text(&o).contains(CANARY));
}

#[test]
fn a_misspelt_key_without_mask_in_it_stops_the_query() {
    let d = seeded(
        "msak",
        "[[msak]]\ntable = \"users\"\ncolumns = [\"email\"]\n",
    );
    let o = qw(&d, &["-e", "SELECT id, email FROM users"]);
    assert!(!o.status.success());
    let t = text(&o);
    assert!(!t.contains(CANARY), "{t}");
    assert!(t.contains("unknown key `msak`"), "{t}");
}

#[test]
fn a_rule_that_matches_nothing_warns_on_stderr() {
    // The table name is misspelt: nothing is masked, and stderr says so.
    let d = seeded(
        "nomatch",
        "[[mask]]\ntable = \"user\"\ncolumns = [\"email\"]\n",
    );
    let o = qw(&d, &["-e", "SELECT id FROM users"]);
    assert!(o.status.success(), "{}", text(&o));
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(
        err.contains("warning: mask rule matches nothing") && err.contains("table = \"user\""),
        "{err}"
    );
    assert!(!String::from_utf8_lossy(&o.stdout).contains("warning"));
    // A misspelt column.
    config(
        &d,
        "[[mask]]\ntable = \"users\"\ncolumns = [\"e-mail\", \"name\"]\n",
    );
    let o = qw(&d, &["-e", "SELECT id FROM users"]);
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(
        err.contains("\"e-mail\"") && err.contains("matches no"),
        "{err}"
    );
    assert!(!err.contains("\"name\""), "{err}");
    // A rule that matches says nothing.
    config(&d, RULES);
    let o = qw(&d, &["-e", "SELECT id FROM users"]);
    assert!(o.status.success());
    assert!(o.stderr.is_empty(), "{}", text(&o));
}
