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
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::audit::{AuditError, AuditLog, AuditRecord};
use crate::db::{Database, QueryError, QueryResult, SchemaInfo};
use crate::mask::{self, MaskConfig, MaskKey, MaskMode, Outcome, Plan};
use crate::policy::{check_read_only, DbKind, PolicyError};

/// What `Gate::schema_cached_as` keeps between calls.
#[derive(Default)]
struct SchemaCache {
    /// The last good read: when it started, and the schema.
    entry: Option<(Instant, Instant, Arc<SchemaInfo>)>,
    /// The last read that failed, and when it ended.
    failed: Option<(Instant, SharedFailure)>,
}

/// A failed read, kept so that calls that waited for it get the same answer
/// instead of each starting a read of their own.
#[derive(Clone)]
enum SharedFailure {
    Timeout(Duration),
    Other(String),
}

impl SharedFailure {
    fn of(e: &anyhow::Error) -> Self {
        match e.downcast_ref::<QueryError>() {
            Some(QueryError::Timeout { after }) => Self::Timeout(*after),
            _ => Self::Other(format!("{e:#}")),
        }
    }
    fn error(&self) -> anyhow::Error {
        match self {
            Self::Timeout(after) => QueryError::Timeout { after: *after }.into(),
            Self::Other(m) => anyhow::anyhow!("{m}"),
        }
    }
}

/// How `Gate::schema_with` may use the cache.
#[derive(Clone, Copy)]
enum Read {
    /// A read made less than this long ago will do.
    Cached(Duration),
    /// Ask the database now, and keep the answer for later cached reads.
    Fresh,
}

pub struct Gate {
    db: Database,
    pub(crate) audit: Option<AuditLog>,
    /// Set when the config file exists but could not be read or parsed:
    /// every query is refused with this message.
    locked: Option<String>,
    /// Columns to mask in every result that leaves the gate. No rules, no
    /// masking.
    masks: MaskConfig,
    /// The schema as last read: masking needs it to know what a name means.
    /// `None` until `schema()` has succeeded, and then everything is masked.
    catalog: Mutex<Option<Arc<SchemaInfo>>>,
    /// The schema as the database returned it (before masks are marked), for
    /// `schema_cached_as`. The async lock is held across the read, so
    /// concurrent calls on a cold cache read the schema once and share its
    /// result, a failure included.
    schema_cache: tokio::sync::Mutex<SchemaCache>,
    /// How many times the database was asked for the schema.
    schema_reads: AtomicUsize,
    /// Rules that matched nothing in the schema as last read.
    mask_warnings: Mutex<Vec<String>>,
    mask_key_path: Option<PathBuf>,
    mask_key: OnceLock<Option<MaskKey>>,
    /// The person at the keyboard may switch masks off (the TUI only).
    unmask_allowed: bool,
    masks_off: AtomicBool,
    /// Read-only mode cannot be switched off any more (see `pin_read_only`).
    pinned: bool,
    /// Where errors go that nobody is waiting for (see `defer_errors`).
    /// `None`: stderr.
    deferred: Option<Arc<Mutex<Vec<String>>>>,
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
            masks: MaskConfig::default(),
            catalog: Mutex::new(None),
            schema_cache: tokio::sync::Mutex::new(SchemaCache::default()),
            schema_reads: AtomicUsize::new(0),
            mask_warnings: Mutex::new(Vec::new()),
            mask_key_path: None,
            mask_key: OnceLock::new(),
            unmask_allowed: false,
            masks_off: AtomicBool::new(false),
            pinned: false,
            deferred: None,
        }
    }

    /// Keeps errors that have no caller to return to (the audit line of a
    /// cancelled call that cannot be written) for `take_warnings`, instead
    /// of printing them to stderr. For a program that owns the screen: the
    /// TUI. Whoever calls this must call `take_warnings` and show them.
    pub fn defer_errors(&mut self) {
        self.deferred = Some(Arc::default());
    }

    fn closing(&self, writer: crate::audit::AuditWriter, started: &AuditRecord) -> Closing {
        Closing::new(writer, started, self.deferred.clone())
    }

    /// Sets the masking rules. Call before the first query: an empty config
    /// (the default) turns masking off.
    pub fn set_masks(&mut self, masks: MaskConfig) {
        self.masks = masks;
    }

    /// Where the key for `mode = "hash"` lives (default
    /// `<data dir>/querywise/mask.key`).
    pub fn set_mask_key_path(&mut self, path: PathBuf) {
        self.mask_key_path = Some(path);
        self.mask_key = OnceLock::new();
    }

    pub fn masks_active(&self) -> bool {
        self.masks.is_active()
    }

    /// One line for each `[[mask]]` rule (or column pattern of one) that
    /// matched nothing in the schema as last read by `schema()`. Such a rule
    /// masks nothing in this database: usually a misspelt name. The caller
    /// must show these; the gate cannot tell a typo from a rule meant for
    /// another database, so it does not refuse.
    pub fn mask_warnings(&self) -> Vec<String> {
        self.mask_warnings
            .lock()
            .map(|w| w.clone())
            .unwrap_or_default()
    }

    /// Lets `set_masks_off` work. Only the interactive TUI calls this: `-e`
    /// and library users have no way to see masked values.
    pub fn allow_unmask(&mut self) {
        self.unmask_allowed = true;
    }

    pub fn masks_off(&self) -> bool {
        self.masks_off.load(Ordering::SeqCst)
    }

    /// Shows masked values to the person at the keyboard (or hides them
    /// again). Refused unless `allow_unmask` was called. Turning masks off is
    /// audited first: if the log cannot be written, masks stay on. Turning
    /// them back on always succeeds: the switch is made first, and if the
    /// note cannot be written the reason comes back as `Ok(Some(..))`.
    pub fn set_masks_off(&self, off: bool, who: &str) -> Result<Option<String>> {
        if !self.unmask_allowed {
            return Err(anyhow::anyhow!(
                "masks can only be switched off from the interactive screen"
            ));
        }
        if !self.masks.is_active() {
            return Ok(None);
        }
        if !off {
            self.masks_off.store(false, Ordering::SeqCst);
        }
        let mut warning = None;
        if let Some(log) = &self.audit {
            let text = if off {
                "(masks turned off)"
            } else {
                "(masks turned on)"
            };
            let written = log
                .open()
                .and_then(|mut w| w.write(&AuditRecord::new(who, None, text)));
            match written {
                Ok(_) => {}
                Err(e) if off => return Err(e.into()),
                Err(e) => warning = Some(format!("the audit log could not be written: {e}")),
            }
        }
        if off {
            self.masks_off.store(true, Ordering::SeqCst);
        }
        Ok(warning)
    }

    fn mask_key(&self) -> Option<&MaskKey> {
        self.mask_key
            .get_or_init(|| {
                if !self.masks.rules.iter().any(|r| r.mode == MaskMode::Hash) {
                    return None;
                }
                let path = self
                    .mask_key_path
                    .clone()
                    .or_else(|| dirs::data_dir().map(|d| d.join("querywise").join("mask.key")))?;
                MaskKey::load_or_create(&path).ok()
            })
            .as_ref()
    }

    fn mask_plan(&self, sql: &str) -> Option<Plan> {
        if !self.masks.is_active() {
            return None;
        }
        let Some(kind) = DbKind::from_db_type(&self.db.db_type) else {
            // A database we cannot parse for: nothing can be traced.
            return Some(mask::plan::plan("", DbKind::Postgres, None, &self.masks));
        };
        let catalog = self.catalog.lock().ok().and_then(|c| c.clone());
        Some(mask::plan::plan(sql, kind, catalog.as_deref(), &self.masks))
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

    /// Whether the connected role can write (PostgreSQL only; advice, not a
    /// gate). Never fails: see `Database::check_role_privileges`.
    pub async fn check_role_privileges(&self) -> crate::db::RoleCheck {
        self.db.check_role_privileges().await
    }

    pub fn db_type(&self) -> &str {
        &self.db.db_type
    }

    pub fn is_read_only(&self) -> bool {
        self.db.is_read_only()
    }

    /// Turns read-only mode on or off. A no-op when switching it off after
    /// `pin_read_only`.
    pub fn set_read_only(&self, on: bool) {
        if self.pinned && !on {
            return;
        }
        self.db.set_read_only(on);
    }

    /// Turns read-only mode on for good: later `set_read_only(false)` calls
    /// do nothing. For programs (the MCP server) that must never write.
    pub fn pin_read_only(&mut self) {
        self.pinned = true;
        self.db.set_read_only(true);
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
        self.schema_as("schema").await
    }

    /// `schema()` with `who` written in the audit record instead of "schema".
    pub async fn schema_as(&self, who: &str) -> Result<SchemaInfo> {
        self.schema_cached_as(who, Duration::ZERO).await
    }

    /// `schema_as`, but a schema read less than `max_age` ago is reused
    /// instead of asking the database again. `Duration::ZERO` never reuses
    /// and never stores. The audit record is written either way, so a call
    /// is audited the same with or without the cache. The cache holds the
    /// schema as the database returned it: masks are marked on every call,
    /// so they always come from the gate's current rules. A failed read is
    /// not cached.
    pub async fn schema_cached_as(&self, who: &str, max_age: Duration) -> Result<SchemaInfo> {
        self.schema_with(who, Read::Cached(max_age)).await
    }

    async fn schema_with(&self, who: &str, how: Read) -> Result<SchemaInfo> {
        self.check_unlocked()?;
        let mut writer = match &self.audit {
            Some(log) => Some(log.open()?),
            None => None,
        };
        let start = Instant::now();
        let mut closing = writer.take().map(|w| {
            let started = AuditRecord::new(who, None, "(schema read: tables and columns)");
            self.closing(w, &started)
        });
        let mut outcome = self.read_schema(how).await;
        if let Ok(schema) = outcome.as_mut() {
            self.mark_masked(schema);
            if let Ok(mut w) = self.mask_warnings.lock() {
                *w = self.masks.unmatched(schema);
            }
            if let Ok(mut c) = self.catalog.lock() {
                *c = Some(Arc::new(schema.clone()));
            }
        }
        if let Some(w) = closing.as_mut() {
            let mut rec = AuditRecord::new(who, None, "(schema read: tables and columns)");
            rec.duration_ms = start.elapsed().as_millis() as u64;
            match &outcome {
                Ok(s) => rec.row_count = Some(s.tables.len()),
                Err(e) => rec = rec.with_reason(error_decision(e), &e.to_string()),
            }
            w.finish(&rec)?;
        }
        outcome
    }

    async fn read_schema(&self, how: Read) -> Result<SchemaInfo> {
        let max_age = match how {
            Read::Cached(a) if a.is_zero() => {
                self.schema_reads.fetch_add(1, Ordering::SeqCst);
                return self.db.introspect().await;
            }
            Read::Cached(a) => a,
            Read::Fresh => Duration::ZERO,
        };
        let asked = Instant::now();
        let mut cache = self.schema_cache.lock().await;
        // Whoever held the lock may have read for us while we waited.
        if let Some((started, at, schema)) = cache.entry.as_ref() {
            let fresh = match how {
                Read::Cached(_) => at.elapsed() < max_age,
                // Only a read that began after the caller saw the mismatch.
                Read::Fresh => *started >= asked,
            };
            if fresh {
                return Ok(SchemaInfo::clone(schema));
            }
        }
        // The read we waited for failed: that is our answer too. A chain of
        // reads that each wait out their own timeout would not help anyone.
        if let (Read::Cached(_), Some((at, failure))) = (how, cache.failed.as_ref()) {
            if *at >= asked {
                return Err(failure.error());
            }
        }
        cache.entry = None;
        self.schema_reads.fetch_add(1, Ordering::SeqCst);
        let started = Instant::now();
        match self.db.introspect().await {
            Ok(schema) => {
                cache.failed = None;
                cache.entry = Some((started, Instant::now(), Arc::new(schema.clone())));
                Ok(schema)
            }
            Err(e) => {
                cache.failed = Some((Instant::now(), SharedFailure::of(&e)));
                Err(e)
            }
        }
    }

    /// How many times the database was asked for its schema. Cached reads
    /// do not count.
    pub fn schema_reads(&self) -> usize {
        self.schema_reads.load(Ordering::SeqCst)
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
        self.query_limited(sql, who, request, None).await
    }

    /// Like `query_for_request`, with an optional per-call row limit. The
    /// limit can only lower the configured row cap, never raise it; a cut by
    /// it is reported (and audited) as `truncated`, like a cut by the cap.
    pub async fn query_limited(
        &self,
        sql: &str,
        who: &str,
        request: Option<&str>,
        row_limit: Option<usize>,
    ) -> Result<QueryResult> {
        self.check_unlocked()?;
        let plan = self.mask_plan(sql);
        let enforce = plan.is_some() && !self.masks_off();
        let refusal = match (&plan, enforce) {
            (Some(p), true) => p.refusal().map(str::to_string),
            _ => None,
        };
        let Some(log) = &self.audit else {
            if let Some(m) = refusal {
                // Policy first: a statement it refuses is "blocked" for that
                // reason, not for a masked column.
                self.db.policy_check(sql)?;
                return Err(QueryError::MaskedColumn(m).into());
            }
            let outcome = self.db.execute_query_limited(sql, row_limit).await;
            return self
                .finish_masked(sql, who, outcome, plan, enforce)
                .await
                .map(|(r, _)| r);
        };
        let mut writer = log.open()?;
        let started = AuditRecord::new(who, request, sql).started();
        // A refusal by the policy never runs, so it gets one line, not two.
        if let Err(e) = self.db.policy_check(sql) {
            let rec = AuditRecord::result_of(&started).with_reason("blocked", &e.to_string());
            writer.write(&rec)?;
            return Err(e);
        }
        if let Some(m) = refusal {
            let rec = AuditRecord::result_of(&started).with_reason("blocked", &m);
            writer.write(&rec)?;
            return Err(QueryError::MaskedColumn(m).into());
        }
        writer.write_started(&started)?;
        let start = Instant::now();
        let mut closing = self.closing(writer, &started);
        let outcome = self.db.execute_query_limited(sql, row_limit).await;
        let outcome = self.finish_masked(sql, who, outcome, plan, enforce).await;
        let mut rec = AuditRecord::result_of(&started);
        rec.duration_ms = start.elapsed().as_millis() as u64;
        match &outcome {
            Ok((r, masked)) => {
                rec.row_count = Some(r.row_count);
                rec.truncated = r.truncated;
                rec.bytes_truncated = r.bytes_truncated;
                rec.truncated_cells = r.truncated_cells;
                rec.masked_columns = *masked;
            }
            Err(e) => rec = rec.with_reason(error_decision(e), &e.to_string()),
        }
        closing.finish(&rec)?;
        outcome.map(|(r, _)| r)
    }

    /// Masks a finished result, or hides the detail of a database error that
    /// could echo a masked value. Returns how many columns were masked.
    ///
    /// The plan comes from the gate's picture of the schema, which can be
    /// out of date (the table changed since the last read, perhaps inside the
    /// MCP schema cache window). When the columns that came back do not fit
    /// the plan, the schema is read afresh, the query planned again and the
    /// result masked by the new plan. If it still does not fit, the result
    /// is dropped: a mask is never applied from a picture that is known to
    /// be wrong.
    async fn finish_masked(
        &self,
        sql: &str,
        who: &str,
        outcome: Result<QueryResult>,
        plan: Option<Plan>,
        enforce: bool,
    ) -> Result<(QueryResult, usize)> {
        let mut plan = plan;
        if let (true, Some(p), Ok(r)) = (enforce, plan.as_ref(), outcome.as_ref()) {
            // An empty result has no values to leak, and sqlx names columns
            // from rows, so it has no names to check either.
            if !r.rows.is_empty() && !mask::fits(p, &self.masks, &r.columns) {
                let read = self.schema_with(who, Read::Fresh).await;
                let replanned = if read.is_ok() {
                    self.mask_plan(sql)
                } else {
                    None
                };
                match replanned {
                    Some(p) if mask::fits(&p, &self.masks, &r.columns) => {
                        if let Some(m) = p.refusal() {
                            return Err(QueryError::MaskedColumn(m.to_string()).into());
                        }
                        plan = Some(p);
                    }
                    _ => {
                        let why = match read {
                            Ok(_) => {
                                "the table no longer looks the way QueryWise last read it \
                                      (it changed while the query ran, or in between)"
                            }
                            Err(_) => "the schema changed and QueryWise could not read it again",
                        };
                        return Err(QueryError::MaskedColumn(format!(
                            "blocked: QueryWise cannot tell which columns of this result are \
                             masked, because {why}. The result was not returned. Try again."
                        ))
                        .into());
                    }
                }
            }
        }
        let Some(plan) = plan.as_ref() else {
            return outcome.map(|r| (r, 0));
        };
        match outcome {
            Ok(mut r) => {
                if !enforce {
                    return Ok((r, 0));
                }
                let n = match mask::apply(plan, &self.masks, self.mask_key(), &mut r) {
                    Outcome::Untouched => 0,
                    Outcome::Masked(n) => n,
                    Outcome::Mismatch => r.columns.len(),
                };
                Ok((r, n))
            }
            Err(e) => Err(scrub_error(e, plan, &self.db.db_type)),
        }
    }

    /// Sets `masked` on every column a rule covers.
    fn mark_masked(&self, schema: &mut SchemaInfo) {
        if !self.masks.is_active() {
            return;
        }
        // Tables whose rows are a masked column under another name (SQLite
        // virtual tables and their storage) are masked whole.
        let whole = mask::special::mask_whole(&self.masks, schema);
        for (t, whole) in schema.tables.iter_mut().zip(whole) {
            let mut masked: Vec<bool> = t
                .columns
                .iter()
                .map(|c| whole || self.masks.column_mode(t, c).is_some())
                .collect();
            // A hidden column of a virtual table is an input or output of
            // the whole table: masked when any column is.
            let any = masked.iter().any(|m| *m);
            for (c, m) in t.columns.iter().zip(masked.iter_mut()) {
                *m |= c.hidden && any && t.special != crate::db::TableSpecial::None;
            }
            for (c, m) in t.columns.iter_mut().zip(masked) {
                c.masked = m;
            }
        }
    }

    /// Waits (at most 10 s) until every timed-out or cancelled statement has
    /// been dealt with. See `Database::wait_drained`.
    pub async fn wait_drained(&self) {
        self.db.wait_drained().await;
    }

    /// What happened since the last call that no caller was told about, as
    /// messages to show: server-side cancels that could not be sent or were
    /// refused (see `Database::take_cancel_failures`), and after
    /// `defer_errors` the errors kept back from stderr. Ask after
    /// `wait_drained`.
    ///
    /// Each failed cancel also gets an audit line of its own (decision
    /// "error", with the SQL of the query it was for), so the log does not
    /// leave a "cancelled" line standing as if the server had been told. If
    /// that line cannot be written, that is one more message.
    pub fn take_warnings(&self, who: &str) -> Vec<String> {
        let mut out = Vec::new();
        for f in self.db.take_cancel_failures() {
            let sql = f.sql.as_deref().unwrap_or("(server-side cancel)");
            if let Err(e) = self.audit_event(who, sql, "error", &f.message) {
                out.push(format!("audit log error: {e}"));
            }
            out.push(f.message);
        }
        if let Some(mut kept) = self.deferred.as_ref().and_then(|d| d.lock().ok()) {
            out.append(&mut kept);
        }
        out
    }

    /// The database behind the gate, for test setup.
    #[cfg(test)]
    pub(crate) fn database(&self) -> &Database {
        &self.db
    }

    /// `wait_drained` for a plain thread (see `Database::wait_drained_blocking`).
    pub fn wait_drained_blocking(&self) {
        self.db.wait_drained_blocking();
    }

    /// Writes one line for a call that never ran, with the decision `decision`
    /// ("busy", "cancelled", "invalid"). `text` is the SQL, or the tool name
    /// and arguments when there is no SQL. Does nothing when auditing is off.
    pub fn audit_event(
        &self,
        who: &str,
        text: &str,
        decision: &str,
        reason: &str,
    ) -> Result<(), AuditError> {
        if let Some(log) = &self.audit {
            let mut w = log.open().map_err(|e| match e {
                AuditError::Unavailable { path, source } => {
                    AuditError::RefusalNotLogged { path, source }
                }
                other => other,
            })?;
            w.write_refusal(&AuditRecord::new(who, None, text).with_reason(decision, reason))?;
        }
        Ok(())
    }

    /// Writes one "blocked" line for a statement refused before it reached
    /// `query` (for example one too long to analyse). Does nothing when
    /// auditing is off. An error means the line could not be written.
    pub fn audit_refusal(&self, sql: &str, who: &str, reason: &str) -> Result<(), AuditError> {
        if let Some(log) = &self.audit {
            let mut w = log.open().map_err(|e| match e {
                AuditError::Unavailable { path, source } => {
                    AuditError::RefusalNotLogged { path, source }
                }
                other => other,
            })?;
            w.write_refusal(&AuditRecord::new(who, None, sql).with_reason("blocked", reason))?;
        }
        Ok(())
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

/// Owns the audit writer of a call that is running. If the call's future is
/// dropped before it finishes (the caller cancelled it), the drop writes the
/// closing line with decision "cancelled", so a running call never leaves
/// only a "started" line behind. If it is dropped by a panic instead, the
/// line says "error". A drop has nobody to return a failed write to: it goes
/// to `errors`, or to stderr without one.
struct Closing {
    writer: crate::audit::AuditWriter,
    errors: Option<Arc<Mutex<Vec<String>>>>,
    /// The record to write if the call is dropped.
    cancelled: Option<AuditRecord>,
    since: Instant,
}

impl Closing {
    fn new(
        writer: crate::audit::AuditWriter,
        started: &AuditRecord,
        errors: Option<Arc<Mutex<Vec<String>>>>,
    ) -> Self {
        let rec = AuditRecord::result_of(started).with_reason(
            "cancelled",
            "the caller cancelled the call; a cancel that cannot be sent to the server gets an error line of its own",
        );
        Self {
            writer,
            errors,
            cancelled: Some(rec),
            since: Instant::now(),
        }
    }

    /// Writes the closing line and disarms the cancel line.
    fn finish(&mut self, rec: &AuditRecord) -> Result<(), AuditError> {
        self.cancelled = None;
        self.writer.write(rec)
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        if let Some(mut rec) = self.cancelled.take() {
            if std::thread::panicking() {
                // Nobody cancelled anything: the call died.
                rec = rec.with_reason("error", "internal error: the call panicked");
            }
            rec.duration_ms = self.since.elapsed().as_millis() as u64;
            if let Err(e) = self.writer.write(&rec) {
                let message = format!("audit log error: {e}");
                match self.errors.as_ref().and_then(|d| d.lock().ok()) {
                    Some(mut kept) => kept.push(message),
                    None => eprintln!("{message}"),
                }
            }
        }
    }
}

/// "blocked" for a policy refusal, "timeout" when QueryWise stopped waiting
/// (the statement may still have run on the server), else "error".
fn error_decision(e: &anyhow::Error) -> &'static str {
    if e.downcast_ref::<PolicyError>().is_some()
        || matches!(
            e.downcast_ref::<QueryError>(),
            Some(QueryError::MaskedColumn(_))
        )
    {
        "blocked"
    } else if QueryError::is_timeout(e) {
        "timeout"
    } else {
        "error"
    }
}

/// A database error can echo a value (`invalid input syntax for type integer:
/// "bob@x.com"`). When the query read a masked or unknown column, the text is
/// replaced, keeping only the SQLSTATE if the driver gave one. Timeouts, busy
/// pools, refusals and audit failures carry no values and pass through.
fn scrub_error(e: anyhow::Error, plan: &Plan, db_type: &str) -> anyhow::Error {
    if !plan.touched()
        || e.downcast_ref::<QueryError>().is_some()
        || e.downcast_ref::<PolicyError>().is_some()
        || e.downcast_ref::<AuditError>().is_some()
    {
        return e;
    }
    // SQLite's codes are not SQLSTATEs, so only Postgres and MySQL give one.
    let code = e
        .downcast_ref::<sqlx::Error>()
        .filter(|_| db_type != "sqlite")
        .and_then(|s| s.as_database_error())
        .and_then(|d| d.code().map(|c| c.to_string()));
    match code {
        Some(c) if c.chars().all(|ch| ch.is_ascii_alphanumeric()) => anyhow::anyhow!(
            "database error (detail hidden: the query reads masked columns), SQLSTATE {c}"
        ),
        _ => anyhow::anyhow!("database error (detail hidden: the query reads masked columns)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The closing line a dropped call leaves: "cancelled" when the caller
    /// dropped it, "error" when a panic did.
    #[test]
    fn a_dropped_call_is_closed_as_cancelled_and_a_panicked_one_as_error() {
        let dir = std::env::temp_dir().join(format!("qw-closing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = AuditLog::new(dir.join("audit.jsonl"));
        let open = |sql: &str| {
            let mut writer = log.open().unwrap();
            let started = AuditRecord::new("test", None, sql).started();
            writer.write_started(&started).unwrap();
            Closing::new(writer, &started, None)
        };

        drop(open("SELECT 1"));
        let closing = std::panic::AssertUnwindSafe(open("SELECT 2"));
        let caught = std::panic::catch_unwind(move || {
            let _closing = closing;
            panic!("made to fail");
        });
        assert!(caught.is_err());

        let text = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap();
        let recs: Vec<AuditRecord> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let got: Vec<(&str, &str)> = recs
            .iter()
            .map(|r| (r.sql.as_str(), r.decision.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("SELECT 1", "started"),
                ("SELECT 1", "cancelled"),
                ("SELECT 2", "started"),
                ("SELECT 2", "error"),
            ]
        );
        assert!(recs[3].reason.as_deref().unwrap().contains("panicked"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With `defer_errors` (the TUI), a late error is handed out by
    /// `take_warnings`, once, and not printed over the screen.
    #[tokio::test]
    async fn deferred_errors_come_out_of_take_warnings_once() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let mut gate = Gate::new(db, None);
        assert!(gate.take_warnings("test").is_empty());
        gate.defer_errors();
        let kept = gate.deferred.clone().unwrap();
        kept.lock()
            .unwrap()
            .push("audit log error: disk full".to_string());
        assert_eq!(gate.take_warnings("test"), ["audit log error: disk full"]);
        assert!(gate.take_warnings("test").is_empty());
    }

    /// Failure lines go to the audit log with the query SQL (or the
    /// connection note), warnings come out once, and an unwritable log adds
    /// exactly one more message each.
    #[tokio::test]
    async fn take_warnings_audits_each_failure_once() {
        let dir = std::env::temp_dir().join(format!("qw-warnings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("audit.jsonl");
        let mut db = Database::connect("sqlite::memory:").await.unwrap();
        let c = crate::db::connection::tests::fake_canceller("postgresql").await;
        c.failed("SELECT 42", "boom");
        c.note_once("no id");
        db.test_set_canceller(c.clone());
        let mut gate = Gate::new(db, Some(AuditLog::new(path.clone())));
        gate.defer_errors();
        let w = gate.take_warnings("tui");
        assert_eq!(w.len(), 2, "{w:?}");
        let text = std::fs::read_to_string(&path).unwrap();
        let recs: Vec<AuditRecord> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let got: Vec<(&str, &str)> = recs
            .iter()
            .map(|r| (r.sql.as_str(), r.decision.as_str()))
            .collect();
        assert_eq!(
            got,
            [("SELECT 42", "error"), ("(server-side cancel)", "error")]
        );
        assert!(gate.take_warnings("tui").is_empty());
        // unwritable log: replace file by a directory
        c.failed("SELECT 43", "boom2");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let w = gate.take_warnings("tui");
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].starts_with("audit log error"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
