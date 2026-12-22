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

/// Highest values `[mcp]` accepts. A config above them is refused at start,
/// so a typo cannot turn the caps off.
pub const MAX_MCP_MAX_ROWS: usize = 10_000;
pub const MAX_MCP_MAX_CELL_BYTES: usize = 1024 * 1024;
pub const MAX_MCP_MAX_RESULT_BYTES: usize = 8 * 1024 * 1024;

/// The tools, in the order `tools/list` returns them.
pub const TOOL_NAMES: [&str; 3] = ["describe_table", "list_tables", "query"];

/// Starts the server and runs until the client closes stdin. Every error
/// string has the connection URL and password taken out before it is
/// returned.
pub async fn run(conn_url: String) -> Result<()> {
    let secrets = secrets_of(&conn_url);
    match start(&conn_url, secrets.clone())
        .await?
        .waiting()
        .await
        .map(|_| ())
    {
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
    server
        .serve(rmcp::transport::stdio())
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
    if masks_on && allow_filters {
        eprintln!(
            "warning: mask_filters = \"allow\": an agent can learn about masked values by filtering or sorting on them"
        );
    }
    let limits = Limits {
        max_reply_bytes: config.resolved_mcp_max_result_bytes(),
        timeout,
    };
    Ok(QwServer::new(Arc::new(gate), limits, secrets))
}
