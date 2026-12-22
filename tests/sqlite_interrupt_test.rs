//! A SQLite query that timed out or was dropped must stop running, not keep
//! stepping on its worker thread. This file holds one test on purpose: it
//! measures the CPU time of the whole test process, so no other test may
//! run next to it.
#![cfg(target_os = "linux")]

use querywise::db::{Database, QueryError};
use std::time::{Duration, Instant};

const RUNAWAY: &str =
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c) SELECT count(*) FROM c";

/// utime + stime of this process, in clock ticks (USER_HZ is 100 on Linux).
fn cpu_ticks() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let after = &stat[stat.rfind(')').unwrap() + 2..];
    let f: Vec<&str> = after.split_whitespace().collect();
    f[11].parse::<u64>().unwrap() + f[12].parse::<u64>().unwrap()
}

async fn busy_for_one_second() -> u64 {
    let a = cpu_ticks();
    tokio::time::sleep(Duration::from_secs(1)).await;
    cpu_ticks() - a
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timed_out_or_dropped_query_stops_burning_cpu() {
    let path = std::env::temp_dir().join(format!("qw-interrupt-{}.db", std::process::id()));
    let url = format!("sqlite:{}?mode=rwc", path.display());
    let db = Database::connect(&url).await.unwrap();
    db.set_limits(10, Duration::from_millis(300));

    // Baseline: an idle process uses next to no CPU.
    assert!(busy_for_one_second().await < 20);

    // 1. A timeout.
    let err = db.execute_query(RUNAWAY).await.unwrap_err();
    assert!(QueryError::is_timeout(&err), "{err}");
    db.wait_drained().await;
    let ticks = busy_for_one_second().await;
    assert!(
        ticks < 20,
        "a timed-out query still burns CPU: {ticks} ticks in 1 s"
    );

    // 2. Four calls dropped from outside (a client cancel).
    for _ in 0..4 {
        let t = tokio::time::timeout(Duration::from_millis(200), db.execute_query(RUNAWAY));
        assert!(t.await.is_err());
    }
    let start = Instant::now();
    db.wait_drained().await;
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
    let ticks = busy_for_one_second().await;
    assert!(
        ticks < 20,
        "dropped queries still burn CPU: {ticks} ticks in 1 s"
    );

    // The database still works.
    let r = db.execute_query("SELECT 1").await.unwrap();
    assert_eq!(r.rows, vec![vec!["1".to_string()]]);
    drop(db);
    let _ = std::fs::remove_file(path);
}
