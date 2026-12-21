//! The single choke point for running SQL. `Gate` owns the `Database`, and
//! nothing outside the crate can reach it: the raw query methods are
//! crate-private. The TUI, the `-e` path and the startup schema read all go
//! through `Gate`, which applies the read-only policy and writes the audit
//! records, for refusals and errors too.
//!
//! The audit guarantee is "every query through a `Gate` with audit on".
//! `Gate::new(db, None)` has no `AuditLog`, so a program that embeds this
//! library and builds a gate that way gets no audit records. The `querywise`
//! binary builds its gate from config.toml and cannot do that.

use anyhow::Result;
use std::time::Instant;

use crate::audit::{AuditError, AuditLog, AuditRecord};
use crate::db::{Database, QueryError, QueryResult, SchemaInfo};
use crate::policy::{check_read_only, DbKind, PolicyError};

pub struct Gate {
    db: Database,
    pub(crate) audit: Option<AuditLog>,
    /// Set when the config file exists but could not be read or parsed:
    /// every query is refused with this message.
    locked: Option<String>,
}

impl Gate {
    /// Starts in read-only (safe) mode. With `audit` = `None` nothing is
    /// logged: only pass `None` when auditing is meant to be off.
    pub fn new(db: Database, audit: Option<AuditLog>) -> Self {
        db.set_read_only(true);
        Self {
            db,
            audit,
            locked: None,
        }
    }

    /// Refuse every query and schema read with `message`, until the process
    /// ends. Used when config.toml exists but cannot be read or parsed.
    pub fn lock(&mut self, message: String) {
        self.locked = Some(message);
    }

    #[cfg(test)]
    pub(crate) fn unlock(&mut self) {
        self.locked = None;
    }

    pub fn locked_message(&self) -> Option<&str> {
        self.locked.as_deref()
    }

    pub fn db_type(&self) -> &str {
        &self.db.db_type
    }

    pub fn is_read_only(&self) -> bool {
        self.db.is_read_only()
    }

    pub fn set_read_only(&self, on: bool) {
        self.db.set_read_only(on);
    }

    #[cfg(test)]
    pub(crate) fn set_audit(&mut self, audit: Option<AuditLog>) {
        self.audit = audit;
    }

    fn check_unlocked(&self) -> Result<()> {
        match &self.locked {
            Some(m) => Err(anyhow::anyhow!("{}", m)),
            None => Ok(()),
        }
    }

    /// Reads the schema (tables and columns). Like a query, it needs a
    /// writable audit log first, and it leaves one record: who "schema",
    /// decision ran or error, `row_count` = tables found. The catalog
    /// statements themselves are not logged one by one.
    pub async fn schema(&self) -> Result<SchemaInfo> {
        self.check_unlocked()?;
        let mut writer = match &self.audit {
            Some(log) => Some(log.open()?),
            None => None,
        };
        let start = Instant::now();
        let outcome = self.db.introspect().await;
        if let Some(w) = writer.as_mut() {
            let mut rec = AuditRecord::new("schema", None, "(schema read: tables and columns)");
            rec.duration_ms = start.elapsed().as_millis() as u64;
            match &outcome {
                Ok(s) => rec.row_count = Some(s.tables.len()),
                Err(e) => rec = rec.with_reason(error_decision(e), &e.to_string()),
            }
            w.write(&rec)?;
        }
        outcome
    }

    pub async fn query(&self, sql: &str, who: &str) -> Result<QueryResult> {
        self.query_for_request(sql, who, None).await
    }

    /// Like `query`, with the natural-language request the SQL came from.
    ///
    /// When auditing is on, a "started" line is written before the query
    /// runs, and if that fails the query is not run. The result line (same
    /// `id`) is written after and holds no values; if that write fails the
    /// result is withheld and the "started" line is what remains as evidence.
    pub async fn query_for_request(
        &self,
        sql: &str,
        who: &str,
        request: Option<&str>,
    ) -> Result<QueryResult> {
        self.check_unlocked()?;
        let Some(log) = &self.audit else {
            return self.db.execute_query(sql).await;
        };
        let mut writer = log.open()?;
        let started = AuditRecord::new(who, request, sql).started();
        // A refusal by the policy never runs, so it gets one line, not two.
        if let Err(e) = self.db.policy_check(sql) {
            let rec = AuditRecord::result_of(&started).with_reason("blocked", &e.to_string());
            writer.write(&rec)?;
            return Err(e);
        }
        writer.write_started(&started)?;
        let start = Instant::now();
        let outcome = self.db.execute_query(sql).await;
        let mut rec = AuditRecord::result_of(&started);
        rec.duration_ms = start.elapsed().as_millis() as u64;
        match &outcome {
            Ok(r) => {
                rec.row_count = Some(r.row_count);
                rec.truncated = r.truncated;
                rec.bytes_truncated = r.bytes_truncated;
                rec.truncated_cells = r.truncated_cells;
            }
            Err(e) => rec = rec.with_reason(error_decision(e), &e.to_string()),
        }
        writer.write(&rec)?;
        outcome
    }

    /// While read-only mode is on, why `sql` would be refused (None if it is
    /// allowed). A refusal is audited here, since the caller will not run it.
    /// If the record cannot be written that is an error, not a silent skip.
    pub fn refusal(
        &self,
        sql: &str,
        who: &str,
        request: Option<&str>,
    ) -> Result<Option<String>, AuditError> {
        if let Some(m) = &self.locked {
            return Ok(Some(m.clone()));
        }
        if !self.is_read_only() {
            return Ok(None);
        }
        let Some(kind) = DbKind::from_db_type(&self.db.db_type) else {
            return Ok(None);
        };
        let Err(e) = check_read_only(sql, kind) else {
            return Ok(None);
        };
        let reason = e.to_string();
        if let Some(log) = &self.audit {
            let mut w = log.open().map_err(|e| match e {
                AuditError::Unavailable { path, source } => {
                    AuditError::RefusalNotLogged { path, source }
                }
                other => other,
            })?;
            w.write_refusal(&AuditRecord::new(who, request, sql).with_reason("blocked", &reason))?;
        }
        Ok(Some(reason))
    }
}

/// "blocked" for a policy refusal, "timeout" when QueryWise stopped waiting
/// (the statement may still have run on the server), else "error".
fn error_decision(e: &anyhow::Error) -> &'static str {
    if e.downcast_ref::<PolicyError>().is_some() {
        "blocked"
    } else if QueryError::is_timeout(e) {
        "timeout"
    } else {
        "error"
    }
}
