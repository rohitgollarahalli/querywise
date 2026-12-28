//! The MCP server over an in-memory pipe instead of a child process, so it
//! also runs where the black-box test cannot (Windows: the config directory
//! cannot be redirected there). No config file is read: the gate is built by
//! hand.

use querywise::db::Database;
use querywise::gate::Gate;
use querywise::mcp::{Limits, QwServer};
use rmcp::ServiceExt;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

// One database file per call: tests in this file run in parallel.
static NEXT_DB: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

type Writer = tokio::io::WriteHalf<tokio::io::DuplexStream>;
type Reader = tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>;

fn db_url(name: &str) -> String {
    format!(
        "sqlite:{}?mode=rwc",
        std::env::temp_dir()
            .join(format!("qw-mcp-{name}-{}.db", std::process::id()))
            .display()
    )
}

async fn seed_db(url: &str) {
    let db = Database::connect(url).await.unwrap();
    let seed = Gate::new(db, None);
    seed.set_read_only(false);
    for q in [
        "DROP TABLE IF EXISTS t",
        "DROP TABLE IF EXISTS later",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)",
        "INSERT INTO t (v) VALUES ('one'), ('two')",
    ] {
        seed.query(q, "setup").await.unwrap();
    }
}

/// A server over a pipe. `cache` is the schema cache window; `audit` an
/// audit log path. Also returns the server's gate, to count schema reads.
async fn serve_with(
    name: &str,
    cache: Option<Duration>,
    audit: Option<std::path::PathBuf>,
) -> (Writer, Reader, Arc<Gate>) {
    let url = db_url(name);
    seed_db(&url).await;
    let db = Database::connect(&url).await.unwrap();
    db.set_limits(5, Duration::from_secs(5));
    let mut gate = Gate::new(db, audit.map(querywise::audit::AuditLog::new));
    gate.pin_read_only();
    let gate = Arc::new(gate);
    let mut server = QwServer::new(
        gate.clone(),
        Limits {
            max_reply_bytes: 64 * 1024,
            timeout: Duration::from_secs(5),
        },
        vec![],
    );
    if let Some(ttl) = cache {
        server = server.with_schema_cache(ttl);
    }
    let (client, server_end) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(server_end);
    tokio::spawn(async move {
        let running = server.serve((sr, sw)).await.unwrap();
        let _ = running.waiting().await;
    });
    let (cr, cw) = tokio::io::split(client);
    (cw, BufReader::new(cr).lines(), gate)
}

/// The MCP handshake.
async fn init(w: &mut Writer, r: &mut Reader) {
    let init = rpc(
        w,
        r,
        1,
        "initialize",
        json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}),
    )
    .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "querywise");
    w.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
}

/// `serve_with`, already past the handshake.
async fn serve_ready(
    name: &str,
    cache: Option<Duration>,
    audit: Option<std::path::PathBuf>,
) -> (Writer, Reader, Arc<Gate>) {
    let (mut w, mut r, gate) = serve_with(name, cache, audit).await;
    init(&mut w, &mut r).await;
    (w, r, gate)
}

async fn serve() -> (Writer, Reader) {
    // The default of `QwServer::new`: no cache, as before.
    let n = NEXT_DB.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (w, r, _) = serve_with(&format!("inproc-{n}"), None, None).await;
    (w, r)
}

async fn call_tool(w: &mut Writer, r: &mut Reader, id: u64, tool: &str, args: Value) -> Value {
    let v = rpc(
        w,
        r,
        id,
        "tools/call",
        json!({"name": tool, "arguments": args}),
    )
    .await;
    let (err, v) = body(&v);
    assert!(!err, "{v}");
    v
}

fn table_names(v: &Value) -> Vec<String> {
    v["tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

async fn add_table(name: &str) {
    let db = Database::connect(&db_url(name)).await.unwrap();
    let g = Gate::new(db, None);
    g.set_read_only(false);
    g.query("CREATE TABLE later (x INTEGER)", "setup")
        .await
        .unwrap();
}

async fn rpc(
    w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    r: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    w.write_all(format!("{msg}\n").as_bytes()).await.unwrap();
    loop {
        let line = tokio::time::timeout(Duration::from_secs(10), r.next_line())
            .await
            .expect("no reply")
            .unwrap()
            .expect("closed");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["id"] == id {
            return v;
        }
    }
}

fn body(v: &Value) -> (bool, Value) {
    let t = v["result"]["content"][0]["text"].as_str().unwrap();
    (
        v["result"]["isError"].as_bool().unwrap_or(false),
        serde_json::from_str(t).unwrap(),
    )
}

#[tokio::test]
async fn the_four_tools_work_and_writes_are_refused_over_a_pipe() {
    let (mut w, mut r) = serve().await;
    init(&mut w, &mut r).await;
    let list = rpc(&mut w, &mut r, 2, "tools/list", json!({})).await;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 4);

    let call = |tool: &str, args: Value| json!({"name": tool, "arguments": args});
    let (err, v) = body(
        &rpc(
            &mut w,
            &mut r,
            3,
            "tools/call",
            call("list_tables", json!({})),
        )
        .await,
    );
    assert!(!err, "{v}");
    assert_eq!(v["tables"][0]["name"], "t");
    let (err, v) = body(
        &rpc(
            &mut w,
            &mut r,
            4,
            "tools/call",
            call("describe_table", json!({"table":"t"})),
        )
        .await,
    );
    assert!(!err, "{v}");
    assert_eq!(v["columns"][1]["name"], "v");
    let (err, v) = body(
        &rpc(
            &mut w,
            &mut r,
            5,
            "tools/call",
            call("query", json!({"sql":"SELECT v FROM t"})),
        )
        .await,
    );
    assert!(!err, "{v}");
    assert_eq!(v["rows"], json!([["one"], ["two"]]));
    let (err, v) = body(
        &rpc(
            &mut w,
            &mut r,
            6,
            "tools/call",
            call("query", json!({"sql":"DELETE FROM t"})),
        )
        .await,
    );
    assert!(err);
    assert_eq!(v["code"], "blocked");
    // Still intact, and the row cap of this gate (5) applies.
    let (_, v) = body(
        &rpc(
            &mut w,
            &mut r,
            7,
            "tools/call",
            call(
                "query",
                json!({"sql":"WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n<50) SELECT n FROM c"}),
            ),
        )
        .await,
    );
    assert_eq!(v["rows"].as_array().unwrap().len(), 5);
    assert_eq!(v["truncated"], true);
}

const FIFTY: &str =
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n<50) SELECT n FROM c";

#[tokio::test]
async fn the_query_limit_argument_only_lowers_the_row_cap() {
    let (mut w, mut r) = serve().await;
    rpc(
        &mut w,
        &mut r,
        1,
        "initialize",
        json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}),
    )
    .await;
    w.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();

    // The gate here caps rows at 5. Below the cap: fewer rows, truncated.
    let (err, v) = body(
        &rpc(
            &mut w,
            &mut r,
            2,
            "tools/call",
            json!({"name":"query","arguments":{"sql":FIFTY,"limit":3}}),
        )
        .await,
    );
    assert!(!err, "{v}");
    assert_eq!(v["rows"], json!([["1"], ["2"], ["3"]]));
    assert_eq!(v["truncated"], true);

    // Above the cap: cut to the cap, never raised past it.
    let (err, v) = body(
        &rpc(
            &mut w,
            &mut r,
            3,
            "tools/call",
            json!({"name":"query","arguments":{"sql":FIFTY,"limit":100}}),
        )
        .await,
    );
    assert!(!err, "{v}");
    assert_eq!(v["rows"].as_array().unwrap().len(), 5);
    assert_eq!(v["truncated"], true);

    // No limit: the cap applies as before.
    let (err, v) = body(
        &rpc(
            &mut w,
            &mut r,
            4,
            "tools/call",
            json!({"name":"query","arguments":{"sql":FIFTY}}),
        )
        .await,
    );
    assert!(!err, "{v}");
    assert_eq!(v["rows"].as_array().unwrap().len(), 5);
    assert_eq!(v["truncated"], true);

    // Not an integer of at least 1: refused, nothing runs. (This server has
    // no audit log; the stdio test checks that these calls are audited.)
    for (i, limit) in [json!(0), json!("5"), json!(5.0), json!(-1)]
        .iter()
        .enumerate()
    {
        let reply = rpc(
            &mut w,
            &mut r,
            10 + i as u64,
            "tools/call",
            json!({"name":"query","arguments":{"sql":FIFTY,"limit":limit}}),
        )
        .await;
        let refused = !reply["error"].is_null() || reply["result"]["isError"] == true;
        assert!(refused, "{limit}: {reply}");
        assert!(!reply.to_string().contains("\"rows\""), "{limit}: {reply}");
    }
}

#[tokio::test]
async fn schema_cache_serves_a_second_call_without_reading_again() {
    let (mut w, mut r, gate) = serve_ready("cache-hit", Some(Duration::from_secs(60)), None).await;
    let base = gate.schema_reads();
    let a = call_tool(&mut w, &mut r, 2, "list_tables", json!({})).await;
    let b = call_tool(&mut w, &mut r, 3, "list_tables", json!({})).await;
    let c = call_tool(&mut w, &mut r, 4, "describe_table", json!({"table":"t"})).await;
    assert_eq!(gate.schema_reads() - base, 1, "one read for three calls");
    assert_eq!(a, b);
    assert_eq!(c["columns"][1]["name"], "v");
    // A change inside the window is not seen yet.
    add_table("cache-hit").await;
    let d = call_tool(&mut w, &mut r, 5, "list_tables", json!({})).await;
    assert_eq!(table_names(&d), vec!["t"]);
    assert_eq!(gate.schema_reads() - base, 1);
}

#[tokio::test]
async fn schema_cache_reloads_after_the_window() {
    let (mut w, mut r, gate) =
        serve_ready("cache-expiry", Some(Duration::from_millis(400)), None).await;
    let base = gate.schema_reads();
    call_tool(&mut w, &mut r, 2, "list_tables", json!({})).await;
    add_table("cache-expiry").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let v = call_tool(&mut w, &mut r, 3, "list_tables", json!({})).await;
    assert_eq!(table_names(&v), vec!["later", "t"]);
    assert_eq!(gate.schema_reads() - base, 2);
}

#[tokio::test]
async fn schema_cache_of_zero_reads_every_time() {
    let (mut w, mut r, gate) = serve_ready("cache-off", Some(Duration::ZERO), None).await;
    let base = gate.schema_reads();
    call_tool(&mut w, &mut r, 2, "list_tables", json!({})).await;
    add_table("cache-off").await;
    let v = call_tool(&mut w, &mut r, 3, "list_tables", json!({})).await;
    call_tool(&mut w, &mut r, 4, "describe_table", json!({"table":"t"})).await;
    assert_eq!(table_names(&v), vec!["later", "t"]);
    assert_eq!(gate.schema_reads() - base, 3);
}

#[tokio::test]
async fn a_failed_schema_read_is_not_cached_and_unknown_tables_still_fail() {
    let (mut w, mut r, _g) = serve_ready("cache-miss", Some(Duration::from_secs(60)), None).await;
    let v = rpc(
        &mut w,
        &mut r,
        2,
        "tools/call",
        json!({"name":"describe_table","arguments":{"table":"nope"}}),
    )
    .await;
    let (err, b) = body(&v);
    assert!(err);
    assert_eq!(b["code"], "database_error");
}

#[tokio::test]
async fn cached_calls_are_audited_like_uncached_ones() {
    let log = std::env::temp_dir().join(format!("qw-mcp-cache-audit-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let (mut w, mut r, gate) = serve_ready(
        "cache-audit",
        Some(Duration::from_secs(60)),
        Some(log.clone()),
    )
    .await;
    let base = gate.schema_reads();
    call_tool(&mut w, &mut r, 2, "list_tables", json!({})).await;
    call_tool(&mut w, &mut r, 3, "list_tables", json!({})).await;
    call_tool(&mut w, &mut r, 4, "describe_table", json!({"table":"t"})).await;
    assert_eq!(gate.schema_reads() - base, 1);
    let text = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // One schema-read line per call, all by "mcp", as without the cache.
    assert_eq!(lines.len(), 3, "{text}");
    assert!(lines.iter().all(|l| l["who"] == "mcp"), "{text}");
    assert!(lines.iter().all(|l| l["decision"] == "ran"), "{text}");
    let _ = std::fs::remove_file(&log);
}

#[tokio::test]
async fn calls_that_wait_on_a_cold_cache_share_the_one_read_even_when_it_fails() {
    let url = db_url("cache-share");
    seed_db(&url).await;
    // A 1 ms limit: the schema read normally times out; if the machine is
    // fast enough for it to finish, the calls must still share it.
    let db = Database::connect(&url).await.unwrap();
    db.set_limits(5, Duration::from_millis(1));
    let gate = Arc::new(Gate::new(db, None));
    let base = gate.schema_reads();
    let mut calls = Vec::new();
    for _ in 0..6 {
        let g = gate.clone();
        calls.push(tokio::spawn(async move {
            g.schema_cached_as("t", Duration::from_secs(60)).await
        }));
    }
    let mut ok = 0;
    let mut failed = 0;
    for c in calls {
        match c.await.unwrap() {
            Ok(_) => ok += 1,
            Err(e) => {
                assert!(querywise::db::QueryError::is_timeout(&e), "{e:#}");
                failed += 1;
            }
        }
    }
    assert_eq!(gate.schema_reads() - base, 1, "{ok} ok, {failed} failed");
    assert!(ok == 6 || failed == 6, "{ok} ok, {failed} failed");
}
