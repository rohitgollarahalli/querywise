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

async fn serve() -> (
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
    tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
) {
    let url = format!(
        "sqlite:{}?mode=rwc",
        std::env::temp_dir()
            .join(format!("qw-mcp-inproc-{}.db", std::process::id()))
            .display()
    );
    let db = Database::connect(&url).await.unwrap();
    let seed = Gate::new(db, None);
    seed.set_read_only(false);
    for q in [
        "DROP TABLE IF EXISTS t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)",
        "INSERT INTO t (v) VALUES ('one'), ('two')",
    ] {
        seed.query(q, "setup").await.unwrap();
    }
    drop(seed);
    let db = Database::connect(&url).await.unwrap();
    db.set_limits(5, Duration::from_secs(5));
    let mut gate = Gate::new(db, None);
    gate.pin_read_only();
    let server = QwServer::new(
        Arc::new(gate),
        Limits {
            max_reply_bytes: 64 * 1024,
            timeout: Duration::from_secs(5),
        },
        vec![],
    );
    let (client, server_end) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(server_end);
    tokio::spawn(async move {
        let running = server.serve((sr, sw)).await.unwrap();
        let _ = running.waiting().await;
    });
    let (cr, cw) = tokio::io::split(client);
    (cw, BufReader::new(cr).lines())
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
async fn the_three_tools_work_and_writes_are_refused_over_a_pipe() {
    let (mut w, mut r) = serve().await;
    let init = rpc(
        &mut w,
        &mut r,
        1,
        "initialize",
        json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}),
    )
    .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "querywise");
    w.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();

    let list = rpc(&mut w, &mut r, 2, "tools/list", json!({})).await;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 3);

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
