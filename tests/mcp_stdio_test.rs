//! Black box: run `querywise mcp` and talk JSON-RPC to it over stdio. The
//! config and data directories are redirected to a temp dir, so the audit log
//! lands there. Replies can come back in any order: match them by id.

#![cfg(not(windows))]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "qw-mcp-{}-{}-{}",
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
    fn config(&self, body: &str) {
        let d = cfg_base(self).join("querywise");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("config.toml"), body).unwrap();
    }
    fn audit_log(&self) -> PathBuf {
        data_base(self).join("querywise/audit.jsonl")
    }
    fn audit(&self) -> Vec<Value> {
        std::fs::read_to_string(self.audit_log())
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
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

fn data_base(dir: &Dir) -> PathBuf {
    if cfg!(target_os = "macos") {
        dir.p("home/Library/Application Support")
    } else {
        dir.p("data")
    }
}

fn command(dir: &Dir) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_querywise"));
    c.env("XDG_CONFIG_HOME", dir.p("cfg"))
        .env("XDG_DATA_HOME", dir.p("data"))
        .env("HOME", dir.p("home"))
        .env_remove("QUERYWISE_URL");
    c
}

fn run(dir: &Dir, args: &[&str]) -> Output {
    command(dir).args(args).output().unwrap()
}

/// A database file with a users table (canary emails), a notes table and a
/// numbers table, made through the CLI's own write mode.
fn seed(dir: &Dir) -> String {
    let db = dir.p("x.db");
    std::fs::File::create(&db).unwrap();
    let db = db.to_str().unwrap().to_string();
    for q in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT)",
        "INSERT INTO users (name, email) VALUES ('ann', 'ann-canary@example.test'), ('bob', 'bob-canary@example.test')",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)",
        "INSERT INTO t (v) VALUES ('one'), ('two')",
    ] {
        let out = run(dir, &["-f", &db, "--allow-writes", "-e", q]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    // The setup went through the audit log (no audit configured then): start
    // clean for the test body.
    let _ = std::fs::remove_file(dir.audit_log());
    db
}

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<String>,
    pending: Vec<Value>,
    seen: Vec<String>,
}

impl Client {
    fn start(dir: &Dir, db: &str) -> Self {
        let mut child = command(dir)
            .args(["mcp", "--file", db])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let out = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            rx,
            pending: Vec::new(),
            seen: Vec::new(),
        }
    }

    fn send(&mut self, v: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, id: u64, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
    }

    /// Waits for the reply with this id (10 s), keeping other replies.
    fn reply(&mut self, id: u64) -> Value {
        self.reply_within(id, Duration::from_secs(10))
            .unwrap_or_else(|| panic!("no reply for id {id}"))
    }

    fn reply_within(&mut self, id: u64, wait: Duration) -> Option<Value> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(i) = self.pending.iter().position(|v| v["id"] == id) {
                return Some(self.pending.remove(i));
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            let line = self.rx.recv_timeout(left).ok()?;
            self.seen.push(line.clone());
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                self.pending.push(v);
            }
        }
    }

    fn handshake(&mut self) -> Value {
        self.request(
            1,
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"tui","version":"0"}}),
        );
        let r = self.reply(1);
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        r
    }

    fn call(&mut self, id: u64, tool: &str, args: Value) {
        self.request(id, "tools/call", json!({"name":tool,"arguments":args}));
    }

    /// Calls a tool and returns (isError, parsed JSON text of the reply).
    fn tool(&mut self, id: u64, tool: &str, args: Value) -> (bool, Value) {
        self.call(id, tool, args);
        let r = self.reply(id);
        tool_body(&r)
    }

    fn finish(mut self) -> (Vec<String>, String, i32) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                break s;
            }
            assert!(
                Instant::now() < deadline,
                "the server did not exit on stdin EOF"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        while let Ok(l) = self.rx.recv_timeout(Duration::from_millis(200)) {
            self.seen.push(l);
        }
        let mut err = String::new();
        use std::io::Read;
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        (self.seen, err, status.code().unwrap_or(-1))
    }
}

fn tool_body(reply: &Value) -> (bool, Value) {
    assert!(reply["error"].is_null(), "{reply}");
    let is_error = reply["result"]["isError"].as_bool().unwrap_or(false);
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"));
    // A bad argument is rejected by the protocol layer with plain text.
    (
        is_error,
        serde_json::from_str(text).unwrap_or_else(|_| json!({"message": text})),
    )
}

fn rows(v: &Value) -> Vec<Vec<String>> {
    v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            r.as_array()
                .unwrap()
                .iter()
                .map(|c| c.as_str().unwrap().to_string())
                .collect()
        })
        .collect()
}

#[test]
fn legacy_handshake_then_tools() {
    let dir = Dir::new("legacy");
    let db = seed(&dir);
    let mut c = Client::start(&dir, &db);
    let init = c.handshake();
    assert_eq!(init["result"]["serverInfo"]["name"], "querywise");
    assert!(init["result"]["capabilities"]["tools"].is_object());

    c.request(2, "tools/list", json!({}));
    let list = c.reply(2);
    let tools = list["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(names, ["describe_table", "explain", "list_tables", "query"]);
    for t in tools {
        assert_eq!(t["annotations"]["readOnlyHint"], true, "{t}");
    }
    let query = tools.iter().find(|t| t["name"] == "query").unwrap();
    assert_eq!(query["inputSchema"]["required"], json!(["sql"]));
    let describe = tools
        .iter()
        .find(|t| t["name"] == "describe_table")
        .unwrap();
    assert_eq!(describe["inputSchema"]["required"], json!(["table"]));
    // No argument can turn writes on: `sql` and the row `limit`, nothing else.
    let mut props: Vec<&String> = query["inputSchema"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    props.sort_unstable();
    assert_eq!(props, ["limit", "sql"]);
    let limit = &query["inputSchema"]["properties"]["limit"];
    assert_eq!(limit["minimum"], 1, "{limit}");
    assert!(
        limit["description"].as_str().unwrap().contains("max_rows"),
        "{limit}"
    );

    let (err, v) = c.tool(3, "list_tables", json!({}));
    assert!(!err, "{v}");
    assert_eq!(v["database_type"], "sqlite");
    let names: Vec<&str> = v["tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"users") && names.contains(&"t"), "{v}");
    assert_eq!(v["truncated"], false);

    let (err, v) = c.tool(4, "describe_table", json!({"table":"users"}));
    assert!(!err, "{v}");
    let cols: Vec<&str> = v["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(cols, ["id", "name", "email"]);
    assert_eq!(v["columns"][0]["primary_key"], true);
    assert_eq!(v["columns"][1]["nullable"], false);
    let (err, v) = c.tool(5, "describe_table", json!({"table":"nope"}));
    assert!(err);
    assert!(v["message"].as_str().unwrap().contains("no such table"));

    let (err, v) = c.tool(6, "query", json!({"sql":"SELECT id, v FROM t ORDER BY id"}));
    assert!(!err, "{v}");
    assert_eq!(rows(&v), [["1", "one"], ["2", "two"]]);
    assert_eq!(v["row_count"], 2);
    assert_eq!(v["truncated"], false);

    // An unknown tool is a protocol error; a bad argument is a tool error.
    c.call(7, "drop_everything", json!({}));
    assert!(c.reply(7)["error"]["code"].is_i64());
    let (err, _) = c.tool(8, "query", json!({"sql": 5}));
    assert!(err);
    let (err, _) = c.tool(9, "query", json!({}));
    assert!(err);

    let (seen, _, code) = c.finish();
    assert_eq!(code, 0);
    assert!(seen
        .iter()
        .all(|l| serde_json::from_str::<Value>(l).is_ok()));
}

#[test]
fn modern_request_without_handshake() {
    let dir = Dir::new("modern");
    let db = seed(&dir);
    let mut c = Client::start(&dir, &db);
    c.request(
        1,
        "tools/call",
        json!({
            "name": "query",
            "arguments": {"sql": "SELECT 1 AS one"},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "0"}
            }
        }),
    );
    let (err, v) = tool_body(&c.reply(1));
    assert!(!err, "{v}");
    assert_eq!(rows(&v), [["1"]]);
}

#[test]
fn stdout_is_protocol_only_and_stdin_eof_exits_zero() {
    let dir = Dir::new("stdout");
    let db = seed(&dir);
    // A start that prints a warning (audit off) must still keep stdout clean.
    dir.config("[mcp]\naudit = false\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    // A line that is not JSON is skipped, and the server keeps serving.
    c.stdin
        .as_mut()
        .unwrap()
        .write_all(b"this is not json\n")
        .unwrap();
    let (err, _) = c.tool(2, "query", json!({"sql":"SELECT 1"}));
    assert!(!err);
    let (seen, stderr, code) = c.finish();
    assert_eq!(code, 0);
    assert!(!seen.is_empty());
    for l in &seen {
        let v: Value = serde_json::from_str(l).unwrap_or_else(|_| panic!("stdout line: {l}"));
        assert_eq!(v["jsonrpc"], "2.0", "{l}");
    }
    assert!(stderr.contains("audit log is off"), "{stderr}");
    assert!(!dir.audit_log().exists());
}

#[test]
fn writes_are_blocked_and_logged() {
    let dir = Dir::new("writes");
    let db = seed(&dir);
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let attempts = [
        "DELETE FROM t",
        "SELECT 1; DROP TABLE t",
        "ATTACH DATABASE '/tmp/qw-evil.db' AS evil",
        "PRAGMA query_only = OFF",
        "EXPLAIN ANALYZE SELECT * FROM t",
        "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x",
        "INSERT INTO t (v) VALUES ('evil')",
        "COMMIT; DELETE FROM t",
    ];
    for (i, sql) in attempts.iter().enumerate() {
        let (err, v) = c.tool(10 + i as u64, "query", json!({"sql": sql}));
        assert!(err, "{sql}: {v}");
        assert_eq!(v["code"], "blocked", "{sql}: {v}");
    }
    // Extra arguments do not turn anything on.
    let (err, v) = c.tool(
        40,
        "query",
        json!({"sql":"DELETE FROM t","allow_writes":true,"read_only":false}),
    );
    assert!(err, "{v}");
    let (err, v) = c.tool(41, "query", json!({"sql":"SELECT count(*) FROM t"}));
    assert!(!err);
    assert_eq!(rows(&v), [["2"]]);
    c.finish();
    let log = dir.audit();
    let blocked: Vec<&Value> = log.iter().filter(|r| r["decision"] == "blocked").collect();
    assert_eq!(blocked.len(), attempts.len() + 1, "{log:?}");
    assert!(blocked.iter().all(|r| r["who"] == "mcp"));
    assert!(!Path::new("/tmp/qw-evil.db").exists());
}

#[test]
fn caps_rows_cells_result_and_sql_length() {
    let dir = Dir::new("caps");
    let db = seed(&dir);
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let many = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n<5000) SELECT n FROM c";
    let (err, v) = c.tool(2, "query", json!({"sql": many}));
    assert!(!err, "{v}");
    assert_eq!(rows(&v).len(), 200);
    assert_eq!(v["truncated"], true);
    // A 2 MB cell is cut at 8 KiB and marked.
    let (err, v) = c.tool(
        3,
        "query",
        json!({"sql": "SELECT hex(zeroblob(1000000)) AS big"}),
    );
    assert!(!err, "{v}");
    assert_eq!(v["truncated_cells"], 1);
    let cell = &rows(&v)[0][0];
    assert!(
        cell.len() < 9000 && cell.contains("truncated"),
        "{}",
        cell.len()
    );
    // 70 KiB of SQL is refused and logged.
    let long = format!("SELECT '{}'", "a".repeat(70 * 1024));
    let (err, v) = c.tool(4, "query", json!({"sql": long}));
    assert!(err);
    assert_eq!(v["code"], "blocked");
    c.finish();
    assert!(dir
        .audit()
        .iter()
        .any(|r| r["decision"] == "blocked" && r["who"] == "mcp"));
}

#[test]
fn config_lowers_the_caps_further() {
    let dir = Dir::new("capcfg");
    let db = seed(&dir);
    dir.config("[mcp]\nmax_rows = 7\nmax_result_bytes = 4096\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let many = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n<5000) SELECT n FROM c";
    let (_, v) = c.tool(2, "query", json!({"sql": many}));
    assert_eq!(rows(&v).len(), 7);
    assert_eq!(v["truncated"], true);
    // Cells of 400 bytes that need JSON escaping: the reply text stays small.
    c.call(3, "query", json!({"sql": "SELECT replace(hex(zeroblob(200)), '00', '\"\\') AS q FROM users, users, users"}));
    let reply = c.reply(3);
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.len() <= 4096, "{}", text.len());
    let v: Value = serde_json::from_str(text).unwrap();
    assert_eq!(v["bytes_truncated"], true);
    c.finish();
}

#[test]
fn masked_columns_never_leave_the_server() {
    let dir = Dir::new("masked");
    let db = seed(&dir);
    dir.config("[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let mut id = 10;
    for sql in [
        "SELECT email FROM users",
        "SELECT * FROM users",
        "SELECT email AS e FROM users",
        "SELECT u.email FROM users u JOIN t ON t.id = u.id",
        "WITH x AS (SELECT email FROM users) SELECT * FROM x",
    ] {
        id += 1;
        let (err, v) = c.tool(id, "query", json!({"sql": sql}));
        assert!(!err, "{sql}: {v}");
        assert!(!v.to_string().contains("canary"), "{sql}: {v}");
        assert!(
            rows(&v).iter().flatten().any(|c| c.contains("***")),
            "{sql}: {v}"
        );
        assert!(
            !v["masked_columns"].as_array().unwrap().is_empty(),
            "{sql}: {v}"
        );
    }
    for sql in [
        "SELECT name FROM users WHERE email = 'ann-canary@example.test'",
        "SELECT name FROM users ORDER BY email",
        "SELECT lower(email) FROM users",
    ] {
        id += 1;
        let (err, v) = c.tool(id, "query", json!({"sql": sql}));
        assert!(err, "{sql}: {v}");
        assert_eq!(v["code"], "blocked", "{sql}: {v}");
        assert!(!v.to_string().contains("ann-canary"), "{sql}: {v}");
    }
    let (_, v) = c.tool(50, "describe_table", json!({"table":"users"}));
    let masked: Vec<(&str, bool)> = v["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["masked"].as_bool().unwrap()))
        .collect();
    assert_eq!(masked, [("id", false), ("name", false), ("email", true)]);
    let (seen, stderr, _) = c.finish();
    // The canary values appear nowhere on stdout or stderr; the audit log
    // may hold the SQL text the test itself sent, and nothing else.
    assert!(!seen.join("\n").contains("bob-canary") && !stderr.contains("canary"));
    for r in dir.audit() {
        assert!(!r.to_string().contains("bob-canary"), "{r}");
    }
}

#[test]
fn a_masked_read_that_errors_hides_the_detail() {
    let dir = Dir::new("maskerr");
    let db = seed(&dir);
    dir.config("[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    // json_extract on a non-JSON value errors in SQLite and the message can
    // name the value.
    let (err, v) = c.tool(
        2,
        "query",
        json!({"sql": "SELECT json_extract(email, '$') FROM users"}),
    );
    // Either refused by the mask planner or scrubbed: never the value.
    assert!(err || !v.to_string().contains("canary"), "{v}");
    assert!(!v.to_string().contains("canary"), "{v}");
    c.finish();
}

#[test]
fn audit_lines_say_mcp_and_a_dead_log_stops_the_next_query() {
    let dir = Dir::new("audit");
    let db = seed(&dir);
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let (err, _) = c.tool(2, "query", json!({"sql": "SELECT v FROM t"}));
    assert!(!err);
    let log = dir.audit();
    let ours: Vec<&Value> = log
        .iter()
        .filter(|r| r["sql"] == "SELECT v FROM t")
        .collect();
    assert_eq!(ours.len(), 2);
    assert_eq!(ours[0]["decision"], "started");
    assert_eq!(ours[1]["decision"], "ran");
    // The self-reported client name ("tui" in the handshake) is not used.
    assert!(log.iter().all(|r| r["who"] == "mcp"), "{log:?}");
    // Make the log unwritable: the next call must not run.
    std::fs::remove_file(dir.audit_log()).unwrap();
    std::fs::create_dir(dir.audit_log()).unwrap();
    let (err, v) = c.tool(3, "query", json!({"sql": "SELECT 1"}));
    assert!(err);
    assert_eq!(v["code"], "audit_unavailable");
    assert!(!v.to_string().contains(dir.0.to_str().unwrap()));
    let (_, stderr, _) = c.finish();
    assert!(stderr.contains("audit"), "{stderr}");
}

#[test]
fn startup_refusals_exit_one_with_a_clean_stdout() {
    let dir = Dir::new("startup");
    let db = seed(&dir);
    let check = |dir: &Dir, args: &[&str]| -> Output {
        let o = run(dir, args);
        assert_eq!(
            o.status.code(),
            Some(1),
            "{args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(o.stdout.is_empty(), "{args:?}");
        o
    };
    check(&dir, &["mcp", "--file", "/nonexistent/qw.db"]);
    check(&dir, &["mcp", "--url", "foo://x"]);
    check(&dir, &["mcp"]);
    for bad in [
        "[mcp\n",
        "max_row = 5\n",
        "[mcp]\nread_only = false\n",
        "[[msak]]\ntable='x'\ncolumns=['y']\n",
    ] {
        dir.config(bad);
        check(&dir, &["mcp", "--file", &db]);
    }
    dir.config("");
    // Audit log that cannot be opened at start.
    let blocker = dir.p("blocker");
    std::fs::write(&blocker, "x").unwrap();
    dir.config(&format!("audit_log = \"{}/a.jsonl\"\n", blocker.display()));
    check(&dir, &["mcp", "--file", &db]);
    // A password in the URL never reaches stderr.
    dir.config("");
    let o = check(
        &dir,
        &["mcp", "--url", "postgres://bob:canarypw@127.0.0.1:1/db"],
    );
    assert!(!String::from_utf8_lossy(&o.stderr).contains("canarypw"));
}

#[test]
fn flags_before_mcp_are_rejected_and_mcp_flags_conflict() {
    let dir = Dir::new("flags");
    let db = seed(&dir);
    for args in [
        vec!["--allow-writes", "mcp", "-f", &db],
        vec!["-e", "SELECT 1", "mcp", "-f", &db],
        vec!["-f", &db, "mcp", "-f", &db],
        vec!["-u", "sqlite::memory:", "mcp", "-f", &db],
    ] {
        let o = run(&dir, &args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(o.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("before `mcp`"),
            "{args:?}"
        );
    }
    // clap itself refuses these.
    for args in [
        vec!["mcp", "--allow-writes"],
        vec!["mcp", "-f", "a", "-u", "b"],
        vec!["mcp", "-e", "x"],
    ] {
        let o = run(&dir, &args);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
    }
    // The QUERYWISE_URL environment variable works.
    let mut c = Client::start_env(&dir, &db);
    c.handshake();
    c.finish();
}

impl Client {
    /// Like `start`, but the database comes from QUERYWISE_URL.
    fn start_env(dir: &Dir, db: &str) -> Self {
        let mut c = Client::start(dir, db);
        // Replace the child: the plain start passed --file; this test only
        // needs the env route to work, so restart it that way.
        let _ = c.child.kill();
        let mut child = command(dir)
            .arg("mcp")
            .env("QUERYWISE_URL", format!("sqlite:{db}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let out = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Client {
            child,
            stdin,
            rx,
            pending: Vec::new(),
            seen: Vec::new(),
        }
    }
}

#[test]
fn parallel_calls_all_get_their_own_reply() {
    let dir = Dir::new("parallel");
    let db = seed(&dir);
    let mut c = Client::start(&dir, &db);
    c.handshake();
    for i in 0..12u64 {
        c.call(100 + i, "query", json!({"sql": format!("SELECT {i} AS n")}));
    }
    for i in 0..12u64 {
        let (err, v) = tool_body(&c.reply(100 + i));
        assert!(!err, "{v}");
        assert_eq!(rows(&v), [[i.to_string()]]);
    }
    c.finish();

    // Slow calls: some are refused as busy, none is lost, and the server
    // still answers afterwards.

    let dir = Dir::new("busy");
    let db = seed(&dir);
    dir.config("statement_timeout_secs = 1\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let slow =
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c) SELECT count(*) FROM c";
    for i in 0..45u64 {
        c.call(200 + i, "query", json!({"sql": slow}));
    }
    let mut busy = 0;
    for i in 0..45u64 {
        let r = c
            .reply_within(200 + i, Duration::from_secs(60))
            .unwrap_or_else(|| panic!("lost {i}"));
        let (err, v) = tool_body(&r);
        assert!(err);
        if v["code"] == "busy" {
            busy += 1;
        }
    }
    assert!(busy > 0);
    // Every busy refusal is audited, with the SQL.
    let log = dir.audit();
    let busy_lines = log.iter().filter(|r| r["decision"] == "busy").count();
    assert_eq!(busy_lines, busy, "{log:?}");
    assert!(log
        .iter()
        .filter(|r| r["decision"] == "busy")
        .all(|r| r["sql"] == slow && r["who"] == "mcp"));
    let (err, v) = c.tool(300, "query", json!({"sql":"SELECT 1"}));
    assert!(!err, "{v}");
    c.finish();
}

#[test]
fn a_slow_query_times_out_and_a_cancel_frees_the_server() {
    let dir = Dir::new("timeout");
    let db = seed(&dir);
    dir.config("statement_timeout_secs = 1\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let slow =
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c) SELECT count(*) FROM c";
    let t = Instant::now();
    let (err, v) = c.tool(2, "query", json!({"sql": slow}));
    assert!(err);
    assert_eq!(v["code"], "timeout", "{v}");
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    let (err, _) = c.tool(3, "query", json!({"sql":"SELECT 1"}));
    assert!(!err);
    c.finish();

    // Cancel: a running call is stopped by notifications/cancelled.
    let dir = Dir::new("cancel");
    let db = seed(&dir);
    dir.config("statement_timeout_secs = 25\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    c.call(10, "query", json!({"sql": slow}));
    std::thread::sleep(Duration::from_millis(500));
    c.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":10,"reason":"test"}}));
    let t = Instant::now();
    let (err, v) = c.tool(11, "query", json!({"sql":"SELECT 2"}));
    assert!(!err, "{v}");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    // The cancelled call writes its closing line from its own worker thread,
    // up to 4 calls run at once, and call 11 can reply before it is written:
    // wait for the line instead of reading the log once.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut log = dir.audit();
    while Instant::now() < deadline
        && !log
            .iter()
            .any(|r| r["sql"] == slow && r["decision"] == "cancelled")
    {
        std::thread::sleep(Duration::from_millis(50));
        log = dir.audit();
    }
    let started: Vec<&Value> = log
        .iter()
        .filter(|r| r["sql"] == slow && r["decision"] == "started")
        .collect();
    assert_eq!(started.len(), 1, "{log:?}");
    let id = &started[0]["id"];
    let closing: Vec<&Value> = log
        .iter()
        .filter(|r| &r["id"] == id && r["decision"] != "started")
        .collect();
    assert_eq!(closing.len(), 1, "{log:?}");
    assert_eq!(closing[0]["decision"], "cancelled", "{log:?}");
    c.finish();
}

#[test]
fn no_source_under_mcp_has_a_second_path_or_prints() {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src/mcp")).unwrap() {
        files.push(entry.unwrap().path());
    }
    assert!(files.len() >= 3);
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap();
        // Strip unit tests and comments: the rule is about the code.
        let code = text.split("#[cfg(test)]").next().unwrap();
        for line in code.lines().filter(|l| !l.trim_start().starts_with("//")) {
            for bad in [
                "sqlx::",
                "set_read_only(",
                "allow_unmask",
                "set_masks_off",
                "println!(",
                "print!(",
            ] {
                let hit = line.contains(bad) && !line.contains("eprintln!(")
                    || (bad == "print!(" && line.contains("print!(") && !line.contains("eprint"));
                assert!(
                    !hit || line.contains("deny(clippy::print_stdout)"),
                    "{}: {line}",
                    f.display()
                );
            }
        }
    }
}

#[test]
fn refusals_before_the_run_are_audited() {
    let dir = Dir::new("refusals");
    let db = seed(&dir);
    let mut c = Client::start(&dir, &db);
    c.handshake();
    c.call(2, "no_such_tool", json!({"sql": "SELECT secret_marker_1"}));
    c.call(3, "query", json!({}));
    c.call(4, "query", json!({"sql": 5}));
    c.call(5, "describe_table", json!({"table": 7}));
    for id in 2..=5 {
        let r = c.reply(id);
        let refused = !r["error"].is_null() || r["result"]["isError"] == true;
        assert!(refused, "{r}");
    }
    let log = dir.audit();
    let invalid: Vec<&Value> = log.iter().filter(|r| r["decision"] == "invalid").collect();
    assert_eq!(invalid.len(), 4, "{log:?}");
    assert!(invalid.iter().all(|r| r["who"] == "mcp"));
    let reasons: Vec<String> = invalid
        .iter()
        .map(|r| r["reason"].as_str().unwrap().to_string())
        .collect();
    assert!(
        reasons.iter().any(|r| r.starts_with("no_such_tool")),
        "{reasons:?}"
    );
    assert!(
        reasons.iter().any(|r| r.starts_with("describe_table")),
        "{reasons:?}"
    );
    assert!(
        invalid
            .iter()
            .any(|r| r["sql"].as_str().unwrap().contains("secret_marker_1")),
        "{log:?}"
    );
    c.finish();
}

#[test]
fn small_fixes_timeout_text_main_schema_wide_row_and_cap_limits() {
    let dir = Dir::new("minor");
    let db = seed(&dir);
    dir.config("statement_timeout_secs = 1\n[mcp]\nmax_result_bytes = 2048\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    // describe_table accepts "main" on SQLite.
    let (err, v) = c.tool(2, "describe_table", json!({"table": "t", "schema": "main"}));
    assert!(!err, "{v}");
    assert_eq!(v["schema"], "main", "{v}");
    assert_eq!(v["columns"].as_array().unwrap().len(), 2);
    // A row wider than the reply budget gets a hint.
    let (err, v) = c.tool(
        3,
        "query",
        json!({"sql": "SELECT printf('%5000s', 'x') AS a"}),
    );
    assert!(!err, "{v}");
    assert_eq!(v["row_count"], 0);
    assert!(v["hint"].as_str().unwrap().contains("fewer"), "{v}");
    // The timeout text does not talk about writes.
    let slow =
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c) SELECT count(*) FROM c";
    let (err, v) = c.tool(4, "query", json!({"sql": slow}));
    assert!(err);
    assert_eq!(v["code"], "timeout");
    let m = v["message"].as_str().unwrap();
    assert!(!m.contains("write may"), "{m}");
    assert!(m.contains("read-only"), "{m}");
    c.finish();

    // Caps above the maximum stop the server.
    for bad in [
        "max_rows = 10001",
        "max_cell_bytes = 2000000",
        "max_result_bytes = 9000000000000000000",
    ] {
        dir.config(&format!("[mcp]\n{bad}\n"));
        let o = run(&dir, &["mcp", "--file", &db]);
        assert_eq!(o.status.code(), Some(1), "{bad}");
        assert!(o.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("highest allowed"),
            "{bad}"
        );
    }
}

#[test]
fn a_call_cancelled_while_waiting_for_a_slot_is_audited() {
    let dir = Dir::new("waitcancel");
    let db = seed(&dir);
    dir.config("statement_timeout_secs = 25\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let slow =
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c) SELECT count(*) FROM c";
    for i in 0..4u64 {
        c.call(10 + i, "query", json!({"sql": slow}));
    }
    std::thread::sleep(Duration::from_millis(500));
    c.call(20, "query", json!({"sql": "SELECT 'waiting_marker'"}));
    std::thread::sleep(Duration::from_millis(300));
    c.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":20,"reason":"test"}}));
    std::thread::sleep(Duration::from_millis(500));
    let log = dir.audit();
    let ours: Vec<&Value> = log
        .iter()
        .filter(|r| r["sql"] == "SELECT 'waiting_marker'")
        .collect();
    assert_eq!(ours.len(), 1, "{log:?}");
    assert_eq!(ours[0]["decision"], "cancelled");
    assert!(ours[0]["reason"].as_str().unwrap().contains("waiting"));
    c.finish();
}

const SLOW: &str =
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c) SELECT count(*) FROM c";

#[test]
fn every_cancelled_call_leaves_exactly_one_terminal_audit_line() {
    let dir = Dir::new("floodcancel");
    let db = seed(&dir);
    dir.config("statement_timeout_secs = 25\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    // 4 run, 32 wait: the most the server admits.
    for i in 0..36u64 {
        c.call(100 + i, "query", json!({"sql": SLOW}));
    }
    std::thread::sleep(Duration::from_secs(2));
    for i in 0..36u64 {
        c.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":100 + i,"reason":"test"}}));
    }
    // The running ones write their line from a worker thread: wait for it.
    let deadline = Instant::now() + Duration::from_secs(15);
    // (Only the lines of these calls: the start-up schema read is in the log.)
    let ours = |dir: &Dir| -> Vec<Value> {
        dir.audit()
            .into_iter()
            .filter(|r| r["sql"] == SLOW)
            .collect()
    };
    let mut log = ours(&dir);
    while Instant::now() < deadline
        && log.iter().filter(|r| r["decision"] != "started").count() < 36
    {
        std::thread::sleep(Duration::from_millis(100));
        log = ours(&dir);
    }
    let terminal = log.iter().filter(|r| r["decision"] != "started").count();
    assert_eq!(terminal, 36, "{} lines: {log:?}", log.len());
    assert!(log
        .iter()
        .all(|r| r["decision"] == "started" || r["decision"] == "cancelled"));
    // Every `started` has its closing line, and nothing is closed twice.
    let mut per_id = std::collections::HashMap::<String, (usize, usize)>::new();
    for r in &log {
        let e = per_id.entry(r["id"].to_string()).or_default();
        if r["decision"] == "started" {
            e.0 += 1;
        } else {
            e.1 += 1;
        }
    }
    assert!(per_id.values().all(|(s, t)| *t == 1 && *s <= 1), "{log:?}");
    assert_eq!(per_id.len(), 36, "{log:?}");
    // No slot leaked.
    let (err, v) = c.tool(900, "query", json!({"sql":"SELECT 1"}));
    assert!(!err, "{v}");
    c.finish();
}

#[test]
fn stdin_eof_with_running_queries_exits_promptly_and_quietly() {
    let dir = Dir::new("eofbusy");
    let db = seed(&dir);
    dir.config("statement_timeout_secs = 25\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    for i in 0..6u64 {
        c.call(10 + i, "query", json!({"sql": SLOW}));
    }
    std::thread::sleep(Duration::from_millis(1500));
    let t = Instant::now();
    let (_, err, code) = c.finish();
    let took = t.elapsed();
    assert_eq!(code, 0, "{err}");
    assert!(took < Duration::from_secs(3), "exit took {took:?}");
    assert!(err.trim().is_empty(), "stderr: {err}");
    // Every call that ran has a closing line.
    let log = dir.audit();
    let started = log.iter().filter(|r| r["decision"] == "started").count();
    let closed = log.iter().filter(|r| r["decision"] == "cancelled").count();
    assert!(started >= 4 && closed >= started, "{log:?}");
}

#[test]
fn eof_right_after_calls_never_panics_and_audits_every_call() {
    // No sleep between the calls and the EOF: that is what a one-shot
    // `printf ... | querywise mcp` does, and it used to make a worker thread
    // touch tokio's timers while the runtime shut down. Races, so repeat.
    let dir = Dir::new("eofnow");
    let db = seed(&dir);
    dir.config("statement_timeout_secs = 25\n");
    for round in 0..40 {
        let _ = std::fs::remove_file(dir.audit_log());
        let mut c = Client::start(&dir, &db);
        c.handshake();
        let _ = std::fs::remove_file(dir.audit_log());
        c.call(10, "query", json!({"sql": SLOW}));
        c.call(11, "query", json!({"sql": SLOW}));
        let (_, err, code) = c.finish();
        assert_eq!(err, "", "round {round}: stderr");
        assert_eq!(code, 0, "round {round}");
        let log = dir.audit();
        let mut per_id = std::collections::HashMap::<String, (usize, usize)>::new();
        for r in log.iter().filter(|r| r["sql"] == SLOW) {
            let e = per_id.entry(r["id"].to_string()).or_default();
            if r["decision"] == "started" {
                e.0 += 1;
            } else {
                e.1 += 1;
            }
        }
        // Each call: at most one start, and exactly one terminal line, once
        // the server has gone.
        assert!(
            per_id.values().all(|(s, t)| *s <= 1 && *t == 1),
            "round {round}: {log:?}"
        );
        assert_eq!(per_id.len(), 2, "round {round}: {log:?}");
    }
}

#[test]
fn explain_returns_a_plan_and_never_runs_or_writes() {
    let dir = Dir::new("explain");
    let db = seed(&dir);
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let (err, v) = c.tool(2, "explain", json!({"sql":"SELECT v FROM t WHERE id = 1"}));
    assert!(!err, "{v}");
    let text = v.to_string();
    assert!(text.contains("SEARCH") && text.contains("t"), "{text}");
    // Refused with the same policy as `query`, and nothing is changed.
    let refused = [
        "DROP TABLE t",
        "INSERT INTO t (v) VALUES ('x')",
        "DELETE FROM t",
        "SELECT 1; DROP TABLE t",
        "EXPLAIN ANALYZE SELECT 1",
        "EXPLAIN (ANALYZE) SELECT 1",
        "EXPLAIN QUERY PLAN SELECT 1",
        "SELECT 1 -- x",
        "PRAGMA table_info(t)",
        // The plan-input check lets these through; the read-only policy
        // refuses them (gate.refusal first, which writes the "blocked" line
        // with the caller's SQL checked below, and again when the plan runs).
        "SELECT load_extension('x')",
        "SELECT 1 INTO x",
        "SELECT * FROM t FOR UPDATE",
        "SELECT * FROM (WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d) x",
        "TABLE t",
    ];
    for (i, sql) in refused.iter().enumerate() {
        let (err, v) = c.tool(10 + i as u64, "explain", json!({ "sql": sql }));
        assert!(err, "{sql}: {v}");
        assert_eq!(v["code"], "blocked", "{sql}: {v}");
    }
    let (err, v) = c.tool(40, "query", json!({"sql":"SELECT count(*) FROM t"}));
    assert!(!err);
    assert_eq!(rows(&v), [["2"]]);
    c.finish();
    let log = dir.audit();
    assert!(
        log.iter().any(|r| r["decision"] == "ran"
            && r["who"] == "mcp"
            && r["sql"]
                .as_str()
                .unwrap()
                .contains("EXPLAIN QUERY PLAN SELECT v FROM t")
            && r["request"] == "SELECT v FROM t WHERE id = 1"),
        "{log:?}"
    );
    let blocked: Vec<&str> = log
        .iter()
        .filter(|r| r["decision"] == "blocked")
        .map(|r| r["sql"].as_str().unwrap())
        .collect();
    for sql in refused {
        assert!(blocked.contains(&sql), "{sql} not audited: {blocked:?}");
    }
}

#[test]
fn explain_respects_masks() {
    let dir = Dir::new("explainmask");
    let db = seed(&dir);
    dir.config("[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let (err, v) = c.tool(
        2,
        "explain",
        json!({"sql":"SELECT name FROM users WHERE email = 'x'"}),
    );
    assert!(err, "{v}");
    let (err, v) = c.tool(3, "explain", json!({"sql":"SELECT * FROM users"}));
    assert!(!err, "{v}");
    assert!(!v.to_string().contains("canary"), "{v}");
    c.finish();
}

const MANY: &str =
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n<5000) SELECT n FROM c";

#[test]
fn limit_lowers_the_rows_and_says_truncated() {
    let dir = Dir::new("limit-low");
    let db = seed(&dir);
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let (err, v) = c.tool(2, "query", json!({"sql": MANY, "limit": 5}));
    assert!(!err, "{v}");
    assert_eq!(rows(&v).len(), 5);
    assert_eq!(v["row_count"], 5);
    assert_eq!(v["truncated"], true);
    // A limit that is not reached cuts nothing.
    let (err, v) = c.tool(3, "query", json!({"sql": "SELECT id FROM t", "limit": 5}));
    assert!(!err, "{v}");
    assert_eq!(rows(&v).len(), 2);
    assert_eq!(v["truncated"], false);
    // A limit equal to the row count cuts nothing either.
    let (_, v) = c.tool(4, "query", json!({"sql": "SELECT id FROM t", "limit": 2}));
    assert_eq!(rows(&v).len(), 2);
    assert_eq!(v["truncated"], false);
    // Absent and null mean the configured cap (default 200).
    let (_, v) = c.tool(5, "query", json!({"sql": MANY}));
    assert_eq!(rows(&v).len(), 200);
    assert_eq!(v["truncated"], true);
    let (_, v) = c.tool(6, "query", json!({"sql": MANY, "limit": null}));
    assert_eq!(rows(&v).len(), 200);
    c.finish();
    let log = dir.audit();
    let ran: Vec<&Value> = log
        .iter()
        .filter(|r| r["decision"] == "ran" && r["sql"] == MANY)
        .collect();
    assert_eq!(ran[0]["row_count"], 5, "{log:?}");
    assert_eq!(ran[0]["truncated"], true, "{log:?}");
}

#[test]
fn limit_never_raises_the_cap() {
    let dir = Dir::new("limit-high");
    let db = seed(&dir);
    dir.config("[mcp]\nmax_rows = 7\n");
    let mut c = Client::start(&dir, &db);
    c.handshake();
    for (id, limit) in [(2, json!(8)), (3, json!(10_000)), (4, json!(u64::MAX))] {
        let (err, v) = c.tool(id, "query", json!({"sql": MANY, "limit": limit}));
        assert!(!err, "{limit}: {v}");
        assert_eq!(rows(&v).len(), 7, "{limit}");
        assert_eq!(v["truncated"], true, "{limit}");
    }
    let (_, v) = c.tool(5, "query", json!({"sql": MANY, "limit": 3}));
    assert_eq!(rows(&v).len(), 3);
    c.finish();
}

#[test]
fn a_bad_limit_is_refused_audited_and_the_query_does_not_run() {
    let dir = Dir::new("limit-bad");
    let db = seed(&dir);
    let mut c = Client::start(&dir, &db);
    c.handshake();
    let bad = [
        json!(0),
        json!(-1),
        json!(1.5),
        json!("5"),
        json!(true),
        json!([5]),
    ];
    for (i, limit) in bad.iter().enumerate() {
        let id = 2 + i as u64;
        c.call(
            id,
            "query",
            json!({"sql": "SELECT 'limit_marker'", "limit": limit}),
        );
        let r = c.reply(id);
        let refused = !r["error"].is_null() || r["result"]["isError"] == true;
        assert!(refused, "{limit}: {r}");
        assert!(!r.to_string().contains("\"rows\""), "{limit}: {r}");
    }
    c.finish();
    // Only the invalid lines (and the startup schema read): nothing started.
    let log: Vec<Value> = dir
        .audit()
        .into_iter()
        .filter(|r| r["sql"] != "(schema read: tables and columns)")
        .collect();
    assert!(log.iter().all(|r| r["decision"] == "invalid"), "{log:?}");
    assert_eq!(log.len(), bad.len(), "{log:?}");
    assert!(log.iter().all(|r| r["who"] == "mcp"));
    assert!(log
        .iter()
        .all(|r| r["sql"].as_str().unwrap().contains("limit_marker")));
}
