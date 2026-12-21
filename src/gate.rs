//! The single choke point for running SQL. `Gate` owns the `Database`; the TUI
//! and the `-e` path both call `Gate::query`, which applies the read-only
//! policy (through `Database::execute_query`) and then writes the audit record,
//! for refusals and errors too.

use anyhow::Result;
use std::time::Instant;

use crate::audit::{AuditLog, AuditRecord};
use crate::db::{Database, QueryResult};
use crate::policy::{check_read_only, DbKind, PolicyError};

pub struct Gate {
    db: Database,
    audit: Option<AuditLog>,
}

impl Gate {
    /// Starts in read-only (safe) mode.
    pub fn new(db: Database, audit: Option<AuditLog>) -> Self {
        db.set_read_only(true);
        Self { db, audit }
    }

    /// The database handle, for schema reads and the database type. Do not run
    /// queries on it; use `query` so they are audited.
    pub fn database(&self) -> &Database {
        &self.db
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

    pub fn set_audit(&mut self, audit: Option<AuditLog>) {
        self.audit = audit;
    }

    pub async fn query(&self, sql: &str, who: &str) -> Result<QueryResult> {
        self.query_for_request(sql, who, None).await
    }

    /// Like `query`, with the natural-language request the SQL came from.
    ///
    /// When auditing is on, the log is opened before the query runs, so an
    /// unwritable log stops the query. The record is written after the result
    /// and holds no values. If that write fails the result is withheld.
    pub async fn query_for_request(
        &self,
        sql: &str,
        who: &str,
        request: Option<&str>,
    ) -> Result<QueryResult> {
        let mut writer = match &self.audit {
            Some(log) => Some(log.open()?),
            None => None,
        };
        let start = Instant::now();
        let outcome = self.db.execute_query(sql).await;
        let mut record = AuditRecord::new(who, request, sql);
        record.duration_ms = start.elapsed().as_millis() as u64;
        match &outcome {
            Ok(r) => {
                record.row_count = Some(r.row_count);
                record.truncated = r.truncated;
                record.bytes_truncated = r.bytes_truncated;
                record.truncated_cells = r.truncated_cells;
            }
            Err(e) => {
                let decision = if e.downcast_ref::<PolicyError>().is_some() {
                    "blocked"
                } else {
                    "error"
                };
                record = record.with_reason(decision, &e.to_string());
            }
        }
        if let Some(w) = writer.as_mut() {
            w.write(&record)?;
        }
        outcome
    }

    /// While read-only mode is on, why `sql` would be refused (None if it is
    /// allowed). A refusal is audited here, since the caller will not run it.
    pub fn refusal(&self, sql: &str, who: &str, request: Option<&str>) -> Option<String> {
        if !self.is_read_only() {
            return None;
        }
        let kind = DbKind::from_db_type(&self.db.db_type)?;
        let reason = check_read_only(sql, kind).err()?.to_string();
        if let Some(log) = &self.audit {
            // Nothing ran, so a failed write has nothing to fail closed on.
            if let Ok(mut w) = log.open() {
                let _ =
                    w.write(&AuditRecord::new(who, request, sql).with_reason("blocked", &reason));
            }
        }
        Some(reason)
    }
}
