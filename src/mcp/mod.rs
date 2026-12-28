//! `querywise mcp`: serve one database to AI agents over MCP on stdio.
//!
//! Everything here holds an `Arc<Gate>` and nothing else, so each tool gets
//! the same read-only checks, masking, caps and audit as the TUI. The server
//! is always read-only; no flag, config key or tool argument changes that.
//! Stdout carries protocol messages only: this module may never print to it.
#![deny(clippy::print_stdout)]

mod reply;
mod server;

pub use reply::{redact, secrets_of, ToolFail};
pub use server::{Limits, QwServer};

use anyhow::Result;
use rmcp::ServiceExt;
use std::sync::Arc;

use crate::audit::AuditLog;
use crate::config::AppConfig;
use crate::db::Database;
use crate::gate::Gate;
use crate::mask::MaskFilters;

/// Most rows one `query` returns.
pub const DEFAULT_MCP_MAX_ROWS: usize = 200;
/// Most bytes of text one cell keeps.
pub const DEFAULT_MCP_MAX_CELL_BYTES: usize = 8 * 1024;
/// Most bytes of cell text one result keeps, and of any tool reply.
pub const DEFAULT_MCP_MAX_RESULT_BYTES: usize = 128 * 1024;

/// Seconds a schema read is reused by default.
pub const DEFAULT_MCP_SCHEMA_CACHE_SECS: u64 = 60;

/// Highest values `[mcp]` accepts. A config above them is refused at start,
/// so a typo cannot turn the caps off.
pub const MAX_MCP_MAX_ROWS: usize = 10_000;
pub const MAX_MCP_MAX_CELL_BYTES: usize = 1024 * 1024;
pub const MAX_MCP_MAX_RESULT_BYTES: usize = 8 * 1024 * 1024;

/// The tools, in the order `tools/list` returns them.
pub const TOOL_NAMES: [&str; 4] = ["describe_table", "explain", "list_tables", "query"];

/// Wraps stdin and tells the server when the client has closed it. rmcp
/// itself lets in-flight calls run for 5 s after EOF (to deliver their
/// replies), but nobody is left to read them, so the server cancels them at
/// once instead: each one is stopped and audited as "cancelled".
struct WatchEof<R> {
    inner: R,
    closed: tokio::sync::watch::Sender<bool>,
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for WatchEof<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        let ended = match &r {
            std::task::Poll::Ready(Ok(())) => buf.filled().len() == before && buf.remaining() > 0,
            std::task::Poll::Ready(Err(_)) => true,
            std::task::Poll::Pending => false,
        };
        if ended {
            self.closed.send_replace(true);
        }
        r
    }
}

/// Starts the server and runs until the client closes stdin. Every error
/// string has the connection URL and password taken out before it is
/// returned.
pub async fn run(conn_url: String) -> Result<()> {
    let secrets = secrets_of(&conn_url);
    let ended = start(&conn_url, secrets.clone())
        .await?
        .waiting()
        .await
        .map(|_| ());
    // Let in-flight database work finish before the runtime goes away.
    server::drain_blocking(std::time::Duration::from_secs(10)).await;
    match ended {
        Ok(()) => Ok(()),
        Err(e) => Err(anyhow::anyhow!("{}", redact(&format!("{e:#}"), &secrets))),
    }
}

async fn start(
    conn_url: &str,
    secrets: Vec<String>,
) -> Result<rmcp::service::RunningService<rmcp::RoleServer, QwServer>> {
    let hide = |e: anyhow::Error| anyhow::anyhow!("{}", redact(&format!("{e:#}"), &secrets));
    let server = build(conn_url, secrets.clone()).await.map_err(hide)?;
    let (closed_tx, closed_rx) = tokio::sync::watch::channel(false);
    let (stdin, stdout) = rmcp::transport::stdio();
    let stdin = WatchEof {
        inner: stdin,
        closed: closed_tx,
    };
    server
        .with_input_closed(closed_rx)
        .serve((stdin, stdout))
        .await
        .map_err(|e| anyhow::anyhow!("{}", redact(&format!("{e:#}"), &secrets)))
}

/// Everything `run` does before it starts serving. Any failure is fatal: a
/// half-working server (no schema means everything masked, no audit log means
/// nothing recorded) is worse than none.
async fn build(conn_url: &str, secrets: Vec<String>) -> Result<QwServer> {
    let loaded = AppConfig::load_checked();
    if let Some(w) = loaded.warning {
        eprintln!("warning: {w}");
    }
    if let Some(m) = loaded.refuse_queries {
        return Err(anyhow::anyhow!("{m}"));
    }
    let config = loaded.config;
    config
        .mcp
        .check_limits()
        .map_err(|m| anyhow::anyhow!("{m}"))?;
    let masks = config.resolved_masks().map_err(|e| {
        anyhow::anyhow!(
            "Cannot use the mask rules: {e}. QueryWise runs no queries until they are fixed."
        )
    })?;
    if !["postgres", "mysql", "sqlite"]
        .iter()
        .any(|p| conn_url.starts_with(p))
    {
        return Err(anyhow::anyhow!(
            "the MCP server supports postgres://, mysql:// and sqlite: URLs"
        ));
    }
    let db = Database::connect(conn_url).await?;
    let timeout = config.resolved_statement_timeout();
    db.set_limits(config.resolved_mcp_max_rows(), timeout);
    db.set_byte_limits(
        config.resolved_mcp_max_cell_bytes(),
        config.resolved_mcp_max_result_bytes(),
    );
    let audit = if config.resolved_mcp_audit() {
        let path = config.resolved_audit_path().ok_or_else(|| {
            anyhow::anyhow!("there is no data directory for the audit log; set audit_log")
        })?;
        Some(AuditLog::new(path))
    } else {
        eprintln!("warning: MCP audit log is off ([mcp] audit = false)");
        None
    };
    let mut gate = Gate::new(db, audit);
    let masks_on = masks.is_active();
    let allow_filters = masks.filters == MaskFilters::Allow;
    gate.set_masks(masks);
    gate.pin_read_only();
    gate.schema_as("mcp")
        .await
        .map_err(|e| anyhow::anyhow!("cannot read the schema: {e}"))?;
    for w in gate.mask_warnings() {
        eprintln!("warning: {w}");
    }
    // Advice only: a role that can write is worth knowing about, never a
    // reason to refuse to start.
    if let Some(notice) = gate.check_role_privileges().await.message() {
        eprintln!("warning: {notice}");
    }
    if masks_on && allow_filters {
        eprintln!(
            "warning: mask_filters = \"allow\": an agent can learn about masked values by filtering or sorting on them"
        );
    }
    let limits = Limits {
        max_reply_bytes: config.resolved_mcp_max_result_bytes(),
        timeout,
    };
    Ok(
        QwServer::new(Arc::new(gate), limits, secrets).with_schema_cache(
            std::time::Duration::from_secs(config.resolved_mcp_schema_cache_secs()),
        ),
    )
}
