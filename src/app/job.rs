//! The work behind one Enter: AI calls and queries. It runs as a tokio task
//! so the screen keeps drawing and reading keys, and it reports back with
//! `Update`s that the event loop applies to the `App`. Cancelling is
//! stopping the task: the futures it was awaiting are dropped, which stops
//! the HTTP request, stops the statement (see `ReadOnlyGuard`) and writes
//! the "cancelled" audit line (see `gate::Closing`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use chrono::Local;
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;

use super::{looks_like_sql, should_auto_fix};
use crate::ai::AiAgent;
use crate::db::explain::{explain_sql, parse_explain_output};
use crate::db::{HistoryEntry, QueryResult, SchemaInfo};
use crate::gate::Gate;
use crate::policy::DbKind;

/// What a job asks the `App` to change.
pub(super) enum Update {
    Chat {
        role: &'static str,
        content: String,
    },
    Status(String),
    /// The SQL now shown in the preview panel.
    Sql(String),
    Rows {
        result: QueryResult,
        info: String,
    },
    History(HistoryEntry),
}

pub(super) enum Job {
    /// A question or SQL typed in the chat box.
    Query { input: String },
    /// `:explain`: `target` is SQL when `is_sql`, otherwise decided here.
    Explain { target: String, is_sql: bool },
    /// `:plan` with SQL that already passed `validate_plan_input`.
    Plan { sql: String },
    /// A job that panics.
    #[cfg(test)]
    Panic,
}

/// What a job may use. Everything is shared, never borrowed from the `App`.
pub(super) struct Ctx {
    pub db: Arc<Gate>,
    pub agent: Option<Arc<Mutex<AiAgent>>>,
    pub schema: Arc<SchemaInfo>,
    tx: UnboundedSender<Update>,
    unstoppable: Arc<AtomicBool>,
}

/// A job that has been started and not yet collected.
pub(super) struct Running {
    /// Ends with `true` if the job ran to its end, `false` if it was stopped.
    pub task: JoinHandle<bool>,
    /// Dropping this sender is the stop signal, so a job never outlives the
    /// `App` that started it.
    stop: Option<oneshot::Sender<()>>,
    pub updates: UnboundedReceiver<Update>,
    pub since: Instant,
    /// True while the job waits for a query the server will not be asked to
    /// stop: PostgreSQL or MySQL with safe mode off.
    pub unstoppable: Arc<AtomicBool>,
}

impl Running {
    /// Tells the job to stop. `task` ends once its futures are dropped.
    pub fn stop(&mut self) {
        self.stop = None;
    }
}

/// Starts `job` on a blocking thread that drives it with `Handle::block_on`.
/// Not `tokio::spawn`: rustc cannot prove the sqlx futures `Send`
/// (rust-lang/rust#100013, the higher-ranked `Executor` bounds in
/// `db/connection.rs`), and `block_on` does not need `Send`. The MCP server
/// runs its calls the same way.
pub(super) fn start(
    db: Arc<Gate>,
    agent: Option<Arc<Mutex<AiAgent>>>,
    schema: Arc<SchemaInfo>,
    job: Job,
) -> Running {
    let (tx, updates) = unbounded_channel();
    let (stop, mut stopped) = oneshot::channel::<()>();
    let unstoppable = Arc::new(AtomicBool::new(false));
    let ctx = Ctx {
        db,
        agent,
        schema,
        tx,
        unstoppable: unstoppable.clone(),
    };
    let rt = tokio::runtime::Handle::current();
    let task = tokio::task::spawn_blocking(move || {
        rt.block_on(async move {
            let work = async {
                match job {
                    Job::Query { input } => ctx.query(input).await,
                    Job::Explain { target, is_sql } => ctx.explain(target, is_sql).await,
                    Job::Plan { sql } => ctx.plan(sql).await,
                    #[cfg(test)]
                    Job::Panic => panic!("made to fail"),
                }
            };
            // A panic in the job ends the job, not the screen: it becomes
            // an error in the chat. (Unwinding drops the job's futures, so
            // a running statement is stopped and its audit line is closed
            // as an error, as for any dropped call.)
            let work = async {
                if let Err(panic) = AssertUnwindSafe(work).catch_unwind().await {
                    let what = panic
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "no message".to_string());
                    ctx.chat("error", format!("Internal error: {what}"));
                    ctx.status("Internal error");
                }
            };
            // Biased: a job stopped before it began does not start at all.
            // Leaving this block drops `work`, and with it whatever the job
            // was waiting for.
            tokio::select! {
                biased;
                _ = &mut stopped => false,
                _ = work => true,
            }
        })
    });
    Running {
        task,
        stop: Some(stop),
        updates,
        since: Instant::now(),
        unstoppable,
    }
}

impl Ctx {
    fn send(&self, update: Update) {
        // The receiver only goes away with the `App`; nothing to report to.
        let _ = self.tx.send(update);
    }

    fn chat(&self, role: &'static str, content: String) {
        self.send(Update::Chat { role, content });
    }

    fn status(&self, status: &str) {
        self.send(Update::Status(status.to_string()));
    }

    /// Runs `sql` through the gate. While it waits, `unstoppable` says
    /// whether a cancel would leave the query running on the server; the
    /// flag stays up when the wait is dropped by a cancel.
    async fn run_sql(&self, sql: &str, request: Option<&str>) -> anyhow::Result<QueryResult> {
        let server_side = self.db.db_type() != "sqlite";
        self.unstoppable
            .store(server_side && !self.db.is_read_only(), Ordering::SeqCst);
        let outcome = self.db.query_for_request(sql, "tui", request).await;
        self.unstoppable.store(false, Ordering::SeqCst);
        outcome
    }

    fn looks_like_sql(&self, input: &str) -> bool {
        DbKind::from_db_type(self.db.db_type()).is_some_and(|kind| looks_like_sql(input, kind))
    }

    /// See `App::blocked_by_safe_mode`.
    fn blocked_by_safe_mode(&self, sql: &str, request: Option<&str>) -> Option<String> {
        super::blocked_by_safe_mode(&self.db, sql, request)
    }

    fn rows(&self, input: &str, sql: &str, result: QueryResult, note: &str, status: Option<&str>) {
        let info = format!(
            "{} in {} ms{}",
            result.rows_label(),
            result.execution_time_ms,
            note
        );
        self.chat("result", info.clone());
        let entry = HistoryEntry {
            input: input.to_string(),
            sql: sql.to_string(),
            success: true,
            row_count: result.row_count,
            execution_time_ms: result.execution_time_ms,
            timestamp: Local::now(),
            db_type: self.schema.db_type.clone(),
        };
        match status {
            Some(s) => self.status(s),
            None => self.status(&format!("Query completed | {info}")),
        }
        self.send(Update::Rows { result, info });
        self.send(Update::History(entry));
    }

    async fn query(&self, input: String) {
        // The natural-language request, when the SQL comes from the AI.
        let request = if self.looks_like_sql(&input) {
            None
        } else {
            Some(input.clone())
        };
        let sql = if request.is_none() {
            input.clone()
        } else if let Some(agent) = &self.agent {
            self.status("Generating SQL...");
            let generated = agent.lock().await.generate_sql(&input, &self.schema).await;
            match generated {
                Ok(sql) => {
                    self.chat("sql", sql.clone());
                    sql
                }
                Err(e) => {
                    self.chat("error", format!("AI error: {}", e));
                    self.status("AI request failed");
                    return;
                }
            }
        } else {
            self.chat(
                "error",
                "No AI provider configured. Enter raw SQL or set ANTHROPIC_API_KEY.".to_string(),
            );
            return;
        };

        // Safe mode enforcement: block destructive queries
        self.send(Update::Sql(sql.clone()));
        if let Some(reason) = self.blocked_by_safe_mode(&sql, request.as_deref()) {
            self.chat(
                "error",
                format!("{} Safe mode is ON; toggle with Ctrl+S to allow.", reason),
            );
            self.status("Query blocked (safe mode)");
            return;
        }

        self.status("Executing...");
        let e = match self.run_sql(&sql, request.as_deref()).await {
            Ok(result) => return self.rows(&input, &sql, result, "", None),
            Err(e) => e,
        };
        let err = e.to_string();
        let agent = match &self.agent {
            Some(agent) if should_auto_fix(&e) => agent,
            _ => {
                self.chat("error", format!("Error: {}", err));
                self.status("Query failed");
                return;
            }
        };
        self.status("Query failed. Auto-fixing...");
        self.chat("info", format!("Query failed: {}. Attempting fix...", err));
        let fixed = agent.lock().await.fix_query(&sql, &err, &self.schema).await;
        let fixed = match fixed {
            Ok(fixed) => fixed,
            Err(e2) => {
                self.chat("error", format!("Could not auto-fix: {}", e2));
                self.status("Query failed");
                return;
            }
        };
        self.chat("sql", format!("Fixed: {}", fixed));
        self.send(Update::Sql(fixed.clone()));

        // Also enforce safe mode on the fixed query
        if let Some(reason) = self.blocked_by_safe_mode(&fixed, request.as_deref()) {
            self.chat(
                "error",
                format!(
                    "{} (auto-fixed query). Toggle safe mode with Ctrl+S.",
                    reason
                ),
            );
            self.status("Fix blocked (safe mode)");
            return;
        }

        self.status("Executing the fixed query...");
        match self.run_sql(&fixed, request.as_deref()).await {
            Ok(result) => self.rows(
                &input,
                &fixed,
                result,
                " (auto-fixed)",
                Some("Auto-fixed and executed"),
            ),
            Err(e2) => {
                self.chat("error", format!("Fix also failed: {}", e2));
                self.status("Query failed");
            }
        }
    }

    async fn explain(&self, target: String, is_sql: bool) {
        let Some(agent) = &self.agent else {
            self.chat(
                "error",
                "No AI provider configured for explain.".to_string(),
            );
            return;
        };
        let sql = if is_sql || self.looks_like_sql(&target) {
            target
        } else {
            // A question: generate SQL first, then explain it.
            self.status("Generating SQL...");
            let generated = agent.lock().await.generate_sql(&target, &self.schema).await;
            match generated {
                Ok(sql) => {
                    self.chat("sql", sql.clone());
                    self.send(Update::Sql(sql.clone()));
                    sql
                }
                Err(e) => {
                    self.chat("error", format!("AI error: {}", e));
                    self.status("AI request failed");
                    return;
                }
            }
        };
        self.status("Explaining query...");
        let explained = agent.lock().await.explain_query(&sql).await;
        match explained {
            Ok(explanation) => {
                self.chat("info", explanation);
                self.status("Explanation ready");
            }
            Err(e) => {
                self.chat("error", format!("Explain error: {}", e));
                self.status("Explain failed");
            }
        }
    }

    async fn plan(&self, sql: String) {
        self.status("Planning...");
        let explain = explain_sql(&sql, self.db.db_type(), false);
        match self.run_sql(&explain, None).await {
            Ok(result) => {
                let plan =
                    parse_explain_output(result.rows, result.columns, &sql, self.db.db_type());
                self.chat("info", plan.formatted_lines().join("\n"));
                self.status("Plan ready");
            }
            Err(e) => {
                self.chat("error", format!("Plan error: {}", e));
                self.status("Plan failed");
            }
        }
    }
}
