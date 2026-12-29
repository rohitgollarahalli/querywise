use anyhow::{Context, Result};
use crossterm::{
    cursor::Show,
    event::{
        self, Event, KeyCode, KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    queue,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::prelude::*;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

mod job;
use job::{Job, Running, Update};

use crate::ai::{AiAgent, AiProvider};
use crate::audit::AuditLog;
use crate::config::AppConfig;
use crate::db::bookmarks::BookmarkManager;
use crate::db::explain::validate_plan_input;
use crate::db::{Database, QueryHistory, SchemaInfo};
use crate::gate::Gate;
use crate::output::{render, OutputFormat};
use crate::policy::{self, DbKind};
use crate::query_input::QueryInput;
use crate::ui;
use sqlparser::ast::Statement;

#[derive(Debug, Clone, PartialEq)]
pub enum Panel {
    Schema,
    QueryInput,
    SqlPreview,
    Results,
    AiChat,
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

/// State of a Ctrl+R history search.
#[derive(Debug, Clone, Default)]
pub struct HistorySearch {
    /// What was typed into the search prompt.
    pub query: String,
    /// Which match is shown: 0 = newest.
    pub index: usize,
    /// The query box text before the search began, restored on Esc.
    pub saved: String,
}

/// The names offered by the completion popup.
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    pub items: Vec<String>,
    pub selected: usize,
}

pub struct App {
    /// Shared with the job that is running (see `job`).
    pub db: Arc<Gate>,
    pub schema: Arc<SchemaInfo>,
    pub ai_agent: Option<Arc<tokio::sync::Mutex<AiAgent>>>,
    pub active_panel: Panel,
    pub query_input: QueryInput,
    /// The open completion popup (Tab in the query box), if any.
    pub completion: Option<Completion>,
    pub generated_sql: String,
    pub result_columns: Vec<String>,
    pub result_rows: Vec<Vec<String>>,
    pub result_info: String,
    /// Cells of the last result shortened by `max_cell_bytes`.
    pub result_truncated_cells: usize,
    /// The last result was cut by `max_result_bytes`.
    pub result_bytes_truncated: bool,
    /// The last result was cut by `max_rows`.
    pub result_truncated: bool,
    /// Which result cells are SQL NULL (see `QueryResult::null_cells`); kept for `:export`.
    pub result_null_cells: Vec<Vec<bool>>,
    pub chat_messages: Vec<ChatMessage>,
    pub selected_table: usize,
    pub result_scroll: usize,
    pub schema_scroll: usize,
    pub status: String,
    pub should_quit: bool,
    pub query_history: QueryHistory,
    pub saved_input: String,
    /// Ctrl+R reverse search through history, while open.
    pub history_search: Option<HistorySearch>,
    pub bookmarks: BookmarkManager,
    /// The AI call or query in flight, if any. One at a time.
    running: Option<Running>,
    /// Shown in the status bar while a job runs, after a key was refused.
    busy_notice: Option<String>,
}

/// Status-bar spinner frames, one every 100 ms.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const BUSY: &str = "Still running: wait for it or press Esc to cancel";

impl App {
    pub async fn new(conn_url: String, ai_provider: String) -> Result<Self> {
        let db = Database::connect(&conn_url).await?;
        let loaded = AppConfig::load_checked();
        let (config, config_warning, refuse_queries) =
            (loaded.config, loaded.warning, loaded.refuse_queries);
        // Limits first: the schema read runs under the same timeout as queries.
        db.set_limits(
            config.resolved_max_rows(),
            config.resolved_statement_timeout(),
        );
        db.set_byte_limits(
            config.resolved_max_cell_bytes(),
            config.resolved_max_result_bytes(),
        );
        let ai_agent = AiProvider::from_config(&ai_provider, &config)
            .ok()
            .map(|p| Arc::new(tokio::sync::Mutex::new(AiAgent::new(p))));

        let (query_history, history_warning) = QueryHistory::load_with_warning();
        let history_count = query_history.len();

        let (bookmarks, bookmark_warning) = match BookmarkManager::load() {
            Ok(loaded) => loaded,
            Err(e) => (
                BookmarkManager::in_memory(),
                Some(format!(
                    "Bookmarks could not be loaded and will not be saved: {}",
                    e
                )),
            ),
        };
        // Every query goes through the gate (read-only policy, then audit).
        // Safe mode is on by default and lives on the database handle so the
        // TUI and the `-e` path share it.
        let audit = if config.resolved_audit() {
            let path = config.resolved_audit_path().ok_or_else(|| {
                anyhow::anyhow!("audit = true, but there is no data directory; set audit_log")
            })?;
            Some(AuditLog::new(path))
        } else {
            None
        };
        let mut db = Gate::new(db, audit);
        // The screen is ours: late errors come through `take_warnings`.
        db.defer_errors();
        match config.resolved_masks() {
            Ok(masks) => db.set_masks(masks),
            // `load_checked` already refuses a bad mask config; this covers a
            // config built some other way.
            Err(e) => db.lock(format!(
                "Cannot use the mask rules: {e}. QueryWise runs no queries until they are fixed."
            )),
        }
        if let Some(message) = refuse_queries {
            db.lock(message);
        }
        // The schema read goes through the gate too (one audit record). If
        // the gate refuses it (audit log unavailable, config locked), start
        // with an empty schema and say why; any other failure is fatal.
        let mut schema_error = None;
        let schema = match db.schema().await {
            Ok(schema) => schema,
            Err(e)
                if e.downcast_ref::<crate::audit::AuditError>().is_some()
                    || db.locked_message().is_some() =>
            {
                schema_error = Some(format!(
                    "Schema not loaded: {}. Queries are refused until it is fixed.",
                    e
                ));
                SchemaInfo {
                    tables: Vec::new(),
                    db_type: db.db_type().to_string(),
                    truncated: false,
                    warnings: 0,
                    first_error: None,
                }
            }
            Err(e) => return Err(e),
        };
        let table_count = schema.tables.len();
        // A rule that matches nothing masks nothing: say so where it cannot
        // be missed (`-e` prints the same lines to stderr).
        let mask_warnings = db.mask_warnings();
        let mut chat_messages = vec![ChatMessage {
            role: "info".to_string(),
            content: format!(
                "Connected! Found {} table{}. {} queries in history. Type a question or SQL.",
                table_count,
                if table_count == 1 { "" } else { "s" },
                history_count,
            ),
        }];
        for warning in [
            config_warning,
            bookmark_warning,
            history_warning,
            schema_error,
        ]
        .into_iter()
        .flatten()
        .chain(
            mask_warnings
                .iter()
                .map(|w| format!("Mask rule matches nothing: {w}")),
        ) {
            chat_messages.push(ChatMessage {
                role: "error".to_string(),
                content: warning,
            });
        }

        Ok(Self {
            db: Arc::new(db),
            schema: Arc::new(schema),
            ai_agent,
            active_panel: Panel::AiChat,
            query_input: QueryInput::default(),
            completion: None,
            generated_sql: String::new(),
            result_columns: Vec::new(),
            result_rows: Vec::new(),
            result_info: String::new(),
            result_truncated_cells: 0,
            result_bytes_truncated: false,
            result_truncated: false,
            result_null_cells: Vec::new(),
            chat_messages,
            selected_table: 0,
            result_scroll: 0,
            schema_scroll: 0,
            status: if mask_warnings.is_empty() {
                format!(
                    "Connected to {} | {} tables",
                    redact_url(&conn_url),
                    table_count
                )
            } else {
                format!(
                    "WARNING: {} mask rule{} match nothing (see chat) | {} tables",
                    mask_warnings.len(),
                    if mask_warnings.len() == 1 { "" } else { "s" },
                    table_count
                )
            },
            should_quit: false,
            query_history,
            saved_input: String::new(),
            history_search: None,
            bookmarks,
            running: None,
            busy_notice: None,
        })
    }

    /// True while read-only (safe) mode is on.
    pub fn safe_mode(&self) -> bool {
        self.db.is_read_only()
    }

    /// True when `[[mask]]` rules are in force.
    pub fn masks_active(&self) -> bool {
        self.db.masks_active()
    }

    /// True while the person at the keyboard has switched masks off (Ctrl+U).
    pub fn masks_off(&self) -> bool {
        self.db.masks_off()
    }

    pub fn set_safe_mode(&mut self, on: bool) {
        self.db.set_read_only(on);
    }

    /// While safe mode is on, asks the server whether the role can write
    /// (PostgreSQL only) and returns the line to show, if any. Advice only:
    /// it never fails and never stops a session.
    pub async fn role_notice(&self) -> Option<(bool, String)> {
        if !self.safe_mode() {
            return None;
        }
        let check = self.db.check_role_privileges().await;
        let can_write = matches!(check, crate::db::RoleCheck::CanWrite(_));
        check.message().map(|m| (can_write, m))
    }

    /// Shows a role notice in the TUI: a chat line, and the status bar until
    /// the next status change.
    pub fn show_role_notice(&mut self, can_write: bool, notice: String) {
        if can_write {
            // The status bar does not wrap, so the warning goes first, where
            // a narrow terminal cuts last. Behind a mask warning it is short.
            let warning = if self.status.starts_with("WARNING:") {
                "WARNING: role can write (see chat)"
            } else {
                "WARNING: this database role can write (see chat)"
            };
            self.status = format!("{warning} | {}", self.status);
        }
        self.chat_messages.push(ChatMessage {
            role: if can_write { "error" } else { "info" }.to_string(),
            content: if can_write {
                format!("Warning: {notice}")
            } else {
                notice
            },
        });
    }

    pub async fn execute_and_print(&self, query: &str) -> Result<()> {
        self.execute_and_print_as(query, OutputFormat::Tsv).await
    }

    /// Runs `query` and prints it for `-e`. With `tsv` everything goes to
    /// stdout; with `csv` and `json` stdout holds only the data, and the
    /// summary and the truncation hints go to stderr, as errors do.
    pub async fn execute_and_print_as(&self, query: &str, format: OutputFormat) -> Result<()> {
        for w in self.db.mask_warnings() {
            eprintln!("warning: mask rule matches nothing: {w}");
        }
        let result = self.db.query(query, "cli").await;
        // Before the process can exit: a query that timed out is still being
        // stopped (SQLite), or its cancel is still on its way to the server.
        self.db.wait_drained().await;
        for warning in self.db.take_warnings("cli") {
            eprintln!("warning: {warning}");
        }
        let result = result?;
        // Rendered before anything is written, so a refusal leaves stdout empty.
        let body = render(&result, format)?;
        let summary = format!("{} ({} ms)", result.rows_label(), result.execution_time_ms);
        let mut notes = Vec::new();
        if result.truncated {
            notes.push(format!(
                "Results were cut at {} rows; raise max_rows in config.toml to see more.",
                result.row_count
            ));
        }
        if let Some(hint) = result.size_cap_hint() {
            notes.push(hint);
        }
        if format.data_only() && !notes.is_empty() {
            // A stable prefix a script can grep for; stdout is partial.
            notes.insert(
                0,
                "querywise: truncated: stdout holds a partial result".to_string(),
            );
        }
        if format.data_only() {
            // A write that fails (full disk, I/O error) must not exit 0 with
            // half a document on stdout.
            write_data(&mut std::io::stdout().lock(), &body)
                .context("could not write the result to stdout")?;
            eprintln!("{summary}");
            for note in notes {
                eprintln!("{note}");
            }
        } else {
            // tsv keeps its summary and hints on stdout, after the rows. They
            // go through the same write path so a closed pipe or a failing
            // stdout behaves exactly as it does for csv and json.
            let mut text = format!("{body}\n{summary}\n");
            for note in notes {
                text.push_str(&note);
                text.push('\n');
            }
            write_data(&mut std::io::stdout().lock(), &text)
                .context("could not write the result to stdout")?;
        }
        Ok(())
    }

    pub async fn run(&mut self) -> Result<()> {
        // Only the interactive screen may show masked values, and only on
        // request (Ctrl+U). `-e` never calls this.
        // No job has been started yet, so the gate is not shared.
        if let Some(gate) = Arc::get_mut(&mut self.db) {
            gate.allow_unmask();
        }
        // Restore before the default hook prints, so the panic message is
        // readable.
        // Only for this thread, which draws the screen. A panic on another
        // thread (a job) must not switch the terminal back under a screen
        // that keeps running, nor print over it: the job reports its own
        // panic as an error in the chat (see `job::start`).
        let ui = std::thread::current().id();
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() == ui {
                restore_terminal();
                hook(info);
            }
        }));

        enable_raw_mode()?;
        let result = run_then(self.event_loop(), restore_terminal).await;
        // Quitting with a query in flight: stop it, and give the audit line
        // and the server-side cancel time to go out before the process ends.
        self.cancel_job().await;
        self.db.wait_drained().await;
        // The screen has been given back, so stderr is fine here.
        for warning in self.db.take_warnings("tui") {
            eprintln!("warning: {warning}");
        }
        result
    }

    /// True while an AI call or a query is in flight.
    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// The status-bar text: `status`, and while a job runs a spinner, the
    /// time so far and how to cancel.
    pub fn status_line(&self) -> String {
        let Some(running) = &self.running else {
            return self.status.clone();
        };
        let elapsed = running.since.elapsed();
        let frame = SPINNER[(elapsed.as_millis() / 100) as usize % SPINNER.len()];
        let what = self.busy_notice.as_deref().unwrap_or(&self.status);
        format!(
            "{frame} {what} ({:.1} s, Esc to cancel)",
            elapsed.as_secs_f64()
        )
    }

    fn start_job(&mut self, job: Job) {
        self.busy_notice = None;
        self.running = Some(job::start(
            self.db.clone(),
            self.ai_agent.clone(),
            self.schema.clone(),
            job,
        ));
    }

    fn apply(&mut self, update: Update) {
        match update {
            Update::Chat { role, content } => self.chat_messages.push(ChatMessage {
                role: role.to_string(),
                content,
            }),
            Update::Status(status) => self.status = status,
            Update::Sql(sql) => self.generated_sql = sql,
            Update::Rows { result, info } => {
                self.result_truncated_cells = result.truncated_cells;
                self.result_bytes_truncated = result.bytes_truncated;
                self.result_truncated = result.truncated;
                self.result_columns = result.columns;
                self.result_rows = result.rows;
                self.result_null_cells = result.null_cells;
                self.result_info = info;
                self.result_scroll = 0;
            }
            Update::History(entry) => {
                self.query_history.push(entry).ok();
            }
        }
    }

    /// Applies what the running job has reported so far, and goes back to
    /// idle once it has ended. Never waits for the job.
    async fn poll_job(&mut self) {
        // A cancel is sent after Esc has returned; say so if it failed.
        // Never stderr here: it would be written over the screen.
        for warning in self.db.take_warnings("tui") {
            self.error(format!("Warning: {warning}"));
        }
        let Some(running) = &mut self.running else {
            return;
        };
        // Asked before draining, so nothing sent just before the end is lost.
        let finished = running.task.is_finished();
        let mut updates = Vec::new();
        while let Ok(update) = running.updates.try_recv() {
            updates.push(update);
        }
        for update in updates {
            self.apply(update);
        }
        if finished {
            self.end_job().await;
        }
    }

    /// Stops the running job, if any: `Esc`. Returns once the job's futures
    /// are dropped, so the "cancelled" audit line is written and the
    /// statement has been interrupted (SQLite) or its cancel is on the way
    /// (PostgreSQL and MySQL, in safe mode only).
    async fn cancel_job(&mut self) {
        if let Some(running) = &mut self.running {
            running.stop();
            self.end_job().await;
        }
    }

    /// Collects the job (ended or stopped) and returns to idle.
    async fn end_job(&mut self) {
        let Some(mut running) = self.running.take() else {
            return;
        };
        let outcome = (&mut running.task).await;
        while let Ok(update) = running.updates.try_recv() {
            self.apply(update);
        }
        self.busy_notice = None;
        match outcome {
            Ok(true) => {}
            Ok(false) => {
                // Without safe mode there is no transaction to tie a
                // server-side cancel to (see `ReadOnlyGuard`). Only said
                // when such a query was what got cancelled.
                let note = if running.unstoppable.load(Ordering::SeqCst) {
                    " Safe mode is off, so the database was not asked to stop the query: \
                     it may still finish there."
                } else {
                    ""
                };
                self.info(format!(
                    "Cancelled after {:.1} s.{note}",
                    running.since.elapsed().as_secs_f64()
                ));
                self.status = "Cancelled".to_string();
            }
            // The job catches its own panics; this is the thread itself.
            Err(_) => {
                self.error("Internal error: the query task stopped unexpectedly.".to_string());
                self.status = "Internal error".to_string();
            }
        }
    }

    /// Leaves history browsing, keeping what is in the box.
    fn stop_navigating(&mut self) {
        if self.query_history.is_navigating() {
            self.query_history.reset_navigation();
            self.saved_input.clear();
        }
    }

    /// Says that `key` has to wait for the running job. True if one is
    /// running.
    fn refuse_while_running(&mut self) -> bool {
        if self.is_running() {
            self.busy_notice = Some(BUSY.to_string());
        }
        self.is_running()
    }

    async fn event_loop(&mut self) -> Result<()> {
        // Lets terminals that support it report Shift+Enter apart from Enter.
        // Ctrl+J and Alt+Enter work without it. Asked while raw mode is on.
        let enhance = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
        // Set before writing: if the write fails part-way, the push may
        // still have reached the terminal, and a pop of nothing is harmless.
        KEYBOARD_ENHANCED.store(enhance, Ordering::SeqCst);
        enter_terminal(&mut io::stdout(), enhance)?;
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        loop {
            self.poll_job().await;
            terminal.draw(|f| ui::render(f, self))?;

            if event::poll(Duration::from_millis(100))? {
                if let Event::Key(key) = event::read()? {
                    if self.handle_key(key.code, key.modifiers).await? {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Puts the current search match (if any) into the query box.
    fn show_search_match(&mut self) {
        if let Some(hs) = &self.history_search {
            // Nothing is selected until something is typed.
            let matches = if hs.query.is_empty() {
                Vec::new()
            } else {
                self.query_history.matching_inputs(&hs.query)
            };
            match matches.get(hs.index) {
                Some(m) => {
                    let m = m.to_string();
                    self.query_input.set_text(m);
                }
                None => {
                    let saved = hs.saved.clone();
                    self.query_input.set_text(saved);
                }
            }
        }
    }

    /// Keys while the Ctrl+R prompt is open.
    fn handle_search_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        let Some(hs) = self.history_search.as_mut() else {
            return;
        };
        match (code, modifiers) {
            (KeyCode::Esc, _) => {
                let saved = std::mem::take(&mut hs.saved);
                self.history_search = None;
                self.query_input.set_text(saved);
                return;
            }
            (KeyCode::Enter, _) => {
                // The match stays in the box; it is not run.
                self.history_search = None;
                return;
            }
            (KeyCode::Char('r'), KeyModifiers::CONTROL) => {
                let total = self.query_history.matching_inputs(&hs.query).len();
                if hs.index + 1 < total {
                    hs.index += 1;
                }
            }
            (KeyCode::Backspace, _) => {
                hs.query.pop();
                hs.index = 0;
            }
            (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                hs.query.push(c);
                hs.index = 0;
            }
            _ => return,
        }
        self.show_search_match();
    }

    async fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> Result<bool> {
        // The Ctrl+R prompt owns the keys while it is open.
        if self.history_search.is_none() && self.handle_completion_key(code, modifiers) {
            return Ok(false);
        }
        let done = self.handle_main_key(code, modifiers).await?;
        // Typing or deleting keeps the popup, filtered to the new word.
        if self.completion.is_some() {
            self.refilter_completion();
        }
        Ok(done)
    }

    fn in_query_box(&self) -> bool {
        matches!(self.active_panel, Panel::AiChat | Panel::QueryInput)
    }

    /// The word left of the cursor and its length in characters.
    fn word_at_cursor(&self) -> (String, usize) {
        let w = ui::components::autocomplete::word_before_cursor(self.query_input.before_cursor());
        (w.to_string(), w.chars().count())
    }

    /// Keys while the popup is open (and Tab in the query box). Returns true
    /// when the key is used up. Any key it does not know closes the popup and
    /// goes on to the normal handling, except typing and Backspace, which
    /// keep it open (it is filtered again afterwards).
    fn handle_completion_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> bool {
        let plain = matches!(modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT);
        // List keys take no modifier: Shift+Enter is the newline chord (#3),
        // so like Alt+Enter and Ctrl+J it closes the list and adds a line.
        let bare = modifiers == KeyModifiers::NONE;
        if let Some(c) = &mut self.completion {
            match code {
                // Esc closes only the popup: a running job is not cancelled.
                KeyCode::Esc => {
                    self.completion = None;
                    return true;
                }
                KeyCode::Up if bare => {
                    c.selected = c.selected.checked_sub(1).unwrap_or(c.items.len() - 1);
                    return true;
                }
                KeyCode::Down | KeyCode::Tab if bare => {
                    c.selected = (c.selected + 1) % c.items.len();
                    return true;
                }
                KeyCode::Enter if bare => {
                    let pick = c.items[c.selected].clone();
                    self.completion = None;
                    self.accept_completion(&pick);
                    return true;
                }
                KeyCode::Char(_) | KeyCode::Backspace if plain => return false,
                _ => self.completion = None,
            }
            return false;
        }
        if code == KeyCode::Tab && plain && self.in_query_box() {
            let (word, _) = self.word_at_cursor();
            // In the middle of a word there is no clear span to replace.
            let mid_word = self
                .query_input
                .text()
                .chars()
                .nth(self.query_input.cursor())
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            let quoted =
                ui::components::autocomplete::inside_open_quote(self.query_input.before_cursor());
            let items = if mid_word || quoted {
                Vec::new()
            } else {
                ui::components::autocomplete::completions(&word, &self.schema)
            };
            let frag = ui::components::autocomplete::fragment(&word);
            let full =
                ui::components::autocomplete::typed_in_full(&items, frag, &self.schema.db_type);
            match items.len() {
                0 => {}
                // Already typed in full: nothing to add, so Tab cycles panels.
                1 if items[0] == frag && full => {}
                // One match: complete without a popup (this also fixes its case,
                // and quotes a name typed bare that needs quotes).
                1 => {
                    self.accept_completion(&items[0]);
                    return true;
                }
                // Several, but one is already typed in full: no list either.
                _ if full => {}
                _ => {
                    self.completion = Some(Completion { items, selected: 0 });
                    return true;
                }
            }
        }
        false
    }

    /// Replaces the part of the word after its last `.` with `name`.
    fn accept_completion(&mut self, name: &str) {
        let (word, _) = self.word_at_cursor();
        let n = ui::components::autocomplete::fragment(&word)
            .chars()
            .count();
        let text = ui::components::autocomplete::quote_name(name, &self.schema.db_type);
        self.query_input.replace_before_cursor(n, &text);
        if self.query_history.is_navigating() {
            self.query_history.reset_navigation();
            self.saved_input.clear();
        }
    }

    /// Recomputes the open popup for the word now before the cursor; closes
    /// it when nothing matches, the word is gone, or the only match is the
    /// word as typed (nothing left to complete).
    fn refilter_completion(&mut self) {
        let (word, _) = self.word_at_cursor();
        let items = ui::components::autocomplete::completions(&word, &self.schema);
        let frag = ui::components::autocomplete::fragment(&word);
        // Typed in full (even when a longer name shares the prefix): close, so
        // Enter runs the query instead of inserting a name.
        let quoted =
            ui::components::autocomplete::inside_open_quote(self.query_input.before_cursor());
        self.completion = if items.is_empty()
            || quoted
            || ui::components::autocomplete::typed_in_full(&items, frag, &self.schema.db_type)
        {
            None
        } else {
            let old = self.completion.take();
            let selected = old
                .and_then(|o| o.items.get(o.selected).cloned())
                .and_then(|s| items.iter().position(|i| *i == s))
                .unwrap_or(0);
            Some(Completion { items, selected })
        };
    }

    async fn handle_main_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> Result<bool> {
        match (code, modifiers) {
            (KeyCode::Char('q'), KeyModifiers::CONTROL) => return Ok(true),
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => return Ok(true),
            _ if self.history_search.is_some() => {
                self.handle_search_key(code, modifiers);
                return Ok(false);
            }
            (KeyCode::Esc, _) if self.is_running() => {
                self.cancel_job().await;
                return Ok(false);
            }
            // Both change what the running query may do or show.
            (KeyCode::Char('s' | 'u'), KeyModifiers::CONTROL) if self.refuse_while_running() => {
                return Ok(false);
            }
            (KeyCode::Char('b'), KeyModifiers::CONTROL) => {
                self.show_bookmarks();
            }
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                let on = !self.safe_mode();
                self.set_safe_mode(on);
                let mode = if on { "ON" } else { "OFF" };
                self.status = format!("Safe mode {}", mode);
                self.chat_messages.push(ChatMessage {
                    role: "info".to_string(),
                    content: format!(
                        "Safe mode {}. {}",
                        mode,
                        if on {
                            "Only single read-only queries are allowed."
                        } else {
                            "All queries allowed. Be careful!"
                        }
                    ),
                });
                return Ok(false);
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                if !self.db.masks_active() {
                    self.info("No [[mask]] rules are configured.".to_string());
                    return Ok(false);
                }
                self.toggle_masks();
                return Ok(false);
            }
            (KeyCode::Tab, _) => {
                self.cycle_panel();
                return Ok(false);
            }
            (KeyCode::F(1), _) => {
                self.active_panel = Panel::Schema;
                return Ok(false);
            }
            (KeyCode::F(2), _) => {
                self.active_panel = Panel::AiChat;
                return Ok(false);
            }
            (KeyCode::F(3), _) => {
                self.active_panel = Panel::SqlPreview;
                return Ok(false);
            }
            (KeyCode::F(4), _) => {
                self.active_panel = Panel::Results;
                return Ok(false);
            }
            _ => {}
        }

        match &self.active_panel {
            Panel::AiChat | Panel::QueryInput => match (code, modifiers) {
                // Ctrl+J is what most terminals send for it; Alt+Enter works
                // everywhere; Shift+Enter only where the terminal reports it.
                (KeyCode::Char('j'), KeyModifiers::CONTROL)
                | (KeyCode::Enter, KeyModifiers::ALT | KeyModifiers::SHIFT) => {
                    self.stop_navigating();
                    self.query_input.insert_newline();
                }
                (KeyCode::Enter, KeyModifiers::NONE) => {
                    // One at a time. What was typed stays in the box.
                    if !self.refuse_while_running() {
                        self.query_history.reset_navigation();
                        self.saved_input.clear();
                        self.submit();
                    }
                }
                // Moving inside a multi-line box is always fine.
                (KeyCode::Up, _) if self.query_input.up() => {}
                (KeyCode::Down, _) if self.query_input.down() => {}
                // History would replace what is being typed for the next
                // query, which cannot be run yet anyway.
                (KeyCode::Up | KeyCode::Down, _) if self.refuse_while_running() => {}
                (KeyCode::Char('r'), KeyModifiers::CONTROL) => {
                    if !self.refuse_while_running() {
                        // While browsing with Up/Down the box holds a history
                        // entry; the real draft is `saved_input`.
                        let saved = if self.query_history.is_navigating() {
                            self.saved_input.clone()
                        } else {
                            self.query_input.text().to_string()
                        };
                        self.query_history.reset_navigation();
                        self.history_search = Some(HistorySearch {
                            saved,
                            ..Default::default()
                        });
                        self.saved_input.clear();
                        self.show_search_match();
                    }
                }
                (KeyCode::Up, _) => {
                    if !self.query_history.is_navigating() {
                        self.saved_input = self.query_input.text().to_string();
                    }
                    if let Some(h) = self.query_history.navigate_back(&self.saved_input) {
                        self.query_input.set_text(h);
                    }
                }
                // Past the newest entry the typed text comes back; with no
                // history walk going on there is nothing to do.
                (KeyCode::Down, _) if !self.query_history.is_navigating() => {}
                (KeyCode::Down, _) => match self.query_history.navigate_forward() {
                    Some(h) => self.query_input.set_text(h),
                    None => self.query_input.set_text(self.saved_input.clone()),
                },
                (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                    if self.query_history.is_navigating() {
                        self.query_history.reset_navigation();
                        self.saved_input.clear();
                    }
                    self.query_input.insert_char(c);
                }
                (KeyCode::Backspace, _) => {
                    if self.query_history.is_navigating() {
                        self.query_history.reset_navigation();
                        self.saved_input.clear();
                    }
                    self.query_input.backspace();
                }
                (KeyCode::Home, _) => self.query_input.home(),
                (KeyCode::End, _) => self.query_input.line_end(),
                (KeyCode::Left, _) => self.query_input.left(),
                (KeyCode::Right, _) => self.query_input.right(),
                (KeyCode::Char('l'), KeyModifiers::CONTROL) => {
                    // The running job may hold the AI context.
                    if self.refuse_while_running() {
                        return Ok(false);
                    }
                    self.chat_messages.clear();
                    self.query_history.reset_navigation();
                    self.saved_input.clear();
                    if let Some(Ok(mut agent)) = self.ai_agent.as_ref().map(|a| a.try_lock()) {
                        agent.clear_conversation();
                    }
                }
                _ => {}
            },
            Panel::Schema => match code {
                KeyCode::Up => {
                    self.selected_table = self.selected_table.saturating_sub(1);
                }
                KeyCode::Down if self.selected_table + 1 < self.schema.tables.len() => {
                    self.selected_table += 1;
                }
                _ => {}
            },
            Panel::Results => match (code, modifiers) {
                (KeyCode::Up, _) => {
                    self.result_scroll = self.result_scroll.saturating_sub(1);
                }
                (KeyCode::Down, _) => {
                    if self.result_scroll + 1 < self.result_rows.len() {
                        self.result_scroll += 1;
                    }
                }
                (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                    let dir = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
                    self.export_csv(&dir);
                }
                _ => {}
            },
            _ => {}
        }
        Ok(false)
    }

    /// Enter: runs a command at once, or starts the AI call or query as a
    /// background job (see `job`). The caller makes sure no job is running.
    fn submit(&mut self) {
        let input = self.query_input.text().trim().to_string();
        if input.is_empty() {
            return;
        }

        self.query_input.clear();

        // Handle :explain command
        if let Some(target) = command_arg(&input, ":explain") {
            return self.handle_explain(target);
        }

        if let Some(rest) = command_arg(&input, ":export!") {
            return self.handle_export(rest, true);
        }
        if let Some(rest) = command_arg(&input, ":export") {
            return self.handle_export(rest, false);
        }

        // Handle :plan, :bookmark, :bookmarks, :unbookmark and :run commands
        if let Some(rest) = command_arg(&input, ":plan") {
            return self.handle_plan(rest);
        }
        if command_arg(&input, ":bookmarks").is_some() {
            return self.show_bookmarks();
        }
        if let Some(rest) = command_arg(&input, ":bookmark") {
            return self.handle_bookmark(rest);
        }
        if let Some(rest) = command_arg(&input, ":unbookmark") {
            return self.handle_unbookmark(rest);
        }
        if let Some(rest) = command_arg(&input, ":run") {
            return self.handle_run_bookmark(rest);
        }

        self.chat_messages.push(ChatMessage {
            role: "user".to_string(),
            content: input.clone(),
        });
        self.status = "Working...".to_string();
        self.start_job(Job::Query { input });
    }

    /// `submit`, then waits for the job it started.
    #[cfg(test)]
    async fn submit_query(&mut self) -> Result<()> {
        self.submit();
        self.finish_job().await;
        Ok(())
    }

    /// Waits for the running job to end, applying its updates.
    #[cfg(test)]
    async fn finish_job(&mut self) {
        while self.is_running() {
            self.poll_job().await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// The gate, for test setup. Only while no job holds it.
    #[cfg(test)]
    fn gate_mut(&mut self) -> &mut Gate {
        Arc::get_mut(&mut self.db).expect("no job is running")
    }

    fn info(&mut self, content: String) {
        self.chat_messages.push(ChatMessage {
            role: "info".to_string(),
            content,
        });
    }

    fn error(&mut self, content: String) {
        self.chat_messages.push(ChatMessage {
            role: "error".to_string(),
            content,
        });
    }

    /// `:plan [sql]` shows the database's execution plan. Plain EXPLAIN only,
    /// never EXPLAIN ANALYZE, because ANALYZE would run the statement.
    fn handle_plan(&mut self, target: &str) {
        let sql = if target.is_empty() {
            self.generated_sql.clone()
        } else {
            target.to_string()
        };
        if sql.is_empty() {
            self.error("Nothing to plan. Provide SQL or run a query first.".to_string());
            return;
        }
        // Applies to the saved query too, since `:plan` alone plans `generated_sql`.
        let sql = match validate_plan_input(&sql) {
            Ok(sql) => sql,
            Err(msg) => {
                self.error(msg);
                return;
            }
        };
        if let Some(reason) = self.blocked_by_safe_mode(&sql, None) {
            self.error(format!(
                "{} Safe mode is ON; toggle with Ctrl+S to allow.",
                reason
            ));
            return;
        }
        self.chat_messages.push(ChatMessage {
            role: "user".to_string(),
            content: format!(":plan {}", sql),
        });

        self.start_job(Job::Plan { sql });
    }

    fn show_bookmarks(&mut self) {
        let mut lines = vec!["Bookmarks (:run <label or number> to load one)".to_string()];
        lines.extend(self.bookmarks.format_list());
        self.info(lines.join("\n"));
    }

    /// `:bookmark <label>` saves the last SQL (or the text being typed) under a label.
    fn handle_bookmark(&mut self, label: &str) {
        if label.is_empty() {
            self.error("Usage: :bookmark <label>  (saves the last query)".to_string());
            return;
        }
        if self.generated_sql.is_empty() {
            self.error("Nothing to bookmark yet. Run a query first.".to_string());
            return;
        }
        match self
            .bookmarks
            .add(label.to_string(), self.generated_sql.clone(), None)
        {
            Ok(()) => self.info(format!("Bookmarked as '{}'.", label)),
            Err(e) => self.error(format!("Bookmark error: {}", e)),
        }
    }

    fn handle_unbookmark(&mut self, label: &str) {
        match self.bookmarks.remove(label) {
            Ok(_) => self.info(format!("Removed bookmark '{}'.", label)),
            Err(e) => self.error(format!("Bookmark error: {}", e)),
        }
    }

    /// `:run <label|number>` loads a bookmarked query into the input box so it
    /// can be edited and then run with Enter (safe mode still applies).
    fn handle_run_bookmark(&mut self, key: &str) {
        let found = match key.parse::<usize>() {
            Ok(n) if n >= 1 => self.bookmarks.get_by_index(n - 1),
            _ => self.bookmarks.get_and_use(key),
        };
        match found {
            Some(query) => {
                self.query_input.set_text(query);
                self.status = "Bookmark loaded. Press Enter to run it.".to_string();
            }
            None => self.error(format!("No bookmark '{}'.", key)),
        }
    }

    /// `:explain [sql or question]` asks the AI to explain a query in plain
    /// English; alone, it explains the last one.
    fn handle_explain(&mut self, target: &str) {
        let (target, is_sql) = if target.is_empty() {
            if self.generated_sql.is_empty() {
                self.error("Nothing to explain. Provide SQL or run a query first.".to_string());
                return;
            }
            (self.generated_sql.clone(), true)
        } else {
            (target.to_string(), false)
        };
        self.chat_messages.push(ChatMessage {
            role: "user".to_string(),
            content: format!(":explain {}", target),
        });
        self.start_job(Job::Explain { target, is_sql });
    }

    /// While safe mode is on, returns why `sql` is refused (None if allowed
    /// or safe mode is off). `Database::execute_query` enforces the same
    /// policy; checking here first keeps a refused query from being sent to
    /// the AI auto-fix loop as if it were a database error.
    fn blocked_by_safe_mode(&self, sql: &str, request: Option<&str>) -> Option<String> {
        blocked_by_safe_mode(&self.db, sql, request)
    }

    /// Ctrl+U: shows real values to the person at the keyboard, or hides
    /// them again.
    fn toggle_masks(&mut self) {
        let off = !self.db.masks_off();
        match self.db.set_masks_off(off, "tui") {
            Ok(audit_warning) => {
                // What is on screen was fetched under the other setting:
                // real values must not stay once masks are back on (nor be
                // exported later), and masked rows under "MASK OFF" would
                // mislead. Run the query again to see it.
                self.result_columns.clear();
                self.result_rows.clear();
                self.result_info.clear();
                self.result_scroll = 0;
                self.result_truncated_cells = 0;
                self.result_bytes_truncated = false;
                self.result_truncated = false;
                self.result_null_cells.clear();
                self.status = format!("Masks {}", if off { "OFF" } else { "ON" });
                let note = if off {
                    "Masks OFF: you see real values. They are still hidden from the AI \
                     and from error text, and CSV export is off. The result was cleared: run \
                     the query again. Press Ctrl+U to turn masks back on."
                } else {
                    "Masks ON. The result was cleared: run the query again."
                };
                self.info(note.to_string());
                if let Some(w) = audit_warning {
                    self.status = "Masks ON (audit failed)".to_string();
                    self.error(format!("Masks are ON, but {w}"));
                }
            }
            Err(e) => self.error(format!("Masks unchanged: {e}")),
        }
    }

    fn export_csv(&mut self, dir: &Path) {
        if self.result_columns.is_empty() {
            self.status = "Nothing to export".to_string();
            return;
        }
        // Showing real values is for the screen only: they are never written
        // to a file.
        if self.db.masks_off() {
            self.status = "Export refused while masks are off".to_string();
            self.error(
                "Export refused: masks are off, so the result holds real values. Press Ctrl+U \
                 to turn masks on, run the query again, then export."
                    .to_string(),
            );
            return;
        }

        let filename = format!(
            "querywise_export_{}.csv",
            jiff::Timestamp::now()
                .to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%Y%m%d_%H%M%S")
        );
        let path = dir.join(&filename);

        if let Err(e) = write_csv(&path, &self.result_columns, &self.result_rows) {
            self.error(format!("Export to {} failed: {}", path.display(), e));
            return;
        }

        self.status = export_status(
            self.result_rows.len(),
            &format!("~/{filename}"),
            self.result_truncated_cells,
            self.result_bytes_truncated,
            self.result_truncated,
        );
        self.chat_messages.push(ChatMessage {
            role: "info".to_string(),
            content: format!("Exported to {}", path.display()),
        });
        // Cut-data warnings go to the chat as well, so they are not lost when
        // the status line changes.
        if self.result_truncated_cells > 0 || self.result_bytes_truncated || self.result_truncated {
            let status = self.status.clone();
            self.info(status);
        }
    }

    /// `:export <path>` / `:export! <path>`: writes the result on screen to a
    /// file. The format comes from the extension (.csv, .json, .tsv). Errors
    /// go to the status line and the chat, never a panic.
    fn handle_export(&mut self, arg: &str, overwrite: bool) {
        if let Err(msg) = self.export_to(arg, overwrite) {
            self.status = msg.clone();
            self.error(msg);
        } else {
            let status = self.status.clone();
            self.info(status);
        }
    }

    fn export_to(&mut self, arg: &str, overwrite: bool) -> std::result::Result<(), String> {
        let cmd = if overwrite { ":export!" } else { ":export" };
        if arg.is_empty() {
            return Err(format!("Usage: {cmd} <path>.csv|.json|.tsv"));
        }
        let format = export_format(arg).ok_or_else(|| {
            format!("Cannot export to {arg}: the extension must be .csv, .json or .tsv")
        })?;
        if self.result_columns.is_empty() {
            return Err("Nothing to export".to_string());
        }
        if self.db.masks_off() {
            return Err(
                "Export refused: masks are off, so the result holds real values. Press Ctrl+U \
                 to turn masks on, run the query again, then export."
                    .to_string(),
            );
        }
        let path = expand_tilde(arg);
        let result = crate::db::QueryResult {
            columns: self.result_columns.clone(),
            rows: self.result_rows.clone(),
            row_count: self.result_rows.len(),
            execution_time_ms: 0,
            truncated: self.result_truncated,
            bytes_truncated: self.result_bytes_truncated,
            truncated_cells: self.result_truncated_cells,
            masked_columns: Vec::new(),
            null_cells: self.result_null_cells.clone(),
        };
        // Render first, so a refused result (duplicate JSON keys) leaves no
        // empty file behind.
        let body =
            crate::output::render(&result, format).map_err(|e| format!("Export failed: {e}"))?;
        write_export_file(&path, &body, overwrite).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                format!(
                    "{} already exists; use :export! {arg} to overwrite it",
                    path.display()
                )
            } else {
                format!("Export to {} failed: {e}", path.display())
            }
        })?;
        self.status = export_status(
            self.result_rows.len(),
            &path.display().to_string(),
            self.result_truncated_cells,
            self.result_bytes_truncated,
            self.result_truncated,
        );
        Ok(())
    }

    fn cycle_panel(&mut self) {
        self.active_panel = match self.active_panel {
            Panel::Schema => Panel::AiChat,
            Panel::AiChat => Panel::SqlPreview,
            Panel::SqlPreview => Panel::Results,
            Panel::Results => Panel::Schema,
            Panel::QueryInput => Panel::AiChat,
        };
    }
}

/// See `App::blocked_by_safe_mode`; shared with the background job.
fn blocked_by_safe_mode(db: &Gate, sql: &str, request: Option<&str>) -> Option<String> {
    if !db.is_read_only() {
        return None;
    }
    match db.refusal(sql, "tui", request) {
        Ok(reason) => reason,
        // Still a refusal; say that the record could not be written.
        Err(e) => Some(format!("blocked; {}.", e)),
    }
}

const SQL_KEYWORDS: &[&str] = &[
    "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER", "DROP", "WITH", "EXPLAIN", "SHOW",
    "DESCRIBE", "PRAGMA",
];

/// True if `input` starts with a SQL keyword and parses as SQL for `kind`.
/// Questions such as "create a list of ..." fail the parse and go to the AI.
fn looks_like_sql(input: &str, kind: DbKind) -> bool {
    let first = input
        .trim_start()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or_default();
    if !SQL_KEYWORDS.iter().any(|k| first.eq_ignore_ascii_case(k)) {
        return false;
    }
    // sqlparser only accepts a literal in `PRAGMA name(arg)`; SQLite also
    // takes a bare name, as in `PRAGMA table_info(t)`.
    if first.eq_ignore_ascii_case("PRAGMA") {
        return true;
    }
    match policy::parse(input, kind) {
        // sqlparser's fallback for SHOW takes any words ("show me users ..."),
        // so only a single setting name counts as SQL there.
        Ok(statements) => !statements
            .iter()
            .any(|s| matches!(s, Statement::ShowVariable { variable } if variable.len() > 1)),
        Err(_) => false,
    }
}

/// Returns the text after `name` if `input` is exactly that command or the
/// command followed by whitespace and arguments.
fn command_arg<'a>(input: &'a str, name: &str) -> Option<&'a str> {
    let rest = input.strip_prefix(name)?;
    if rest.is_empty() {
        Some("")
    } else if rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

/// The export format for `path`, from its extension (any letter case).
fn export_format(path: &str) -> Option<crate::output::OutputFormat> {
    use crate::output::OutputFormat;
    match Path::new(path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "csv" => Some(OutputFormat::Csv),
        "json" => Some(OutputFormat::Json),
        "tsv" => Some(OutputFormat::Tsv),
        _ => None,
    }
}

/// Expands a leading `~` (alone or before `/`) to the home directory.
fn expand_tilde(path: &str) -> std::path::PathBuf {
    let home = dirs::home_dir();
    match (path, home) {
        ("~", Some(h)) => h,
        (p, Some(h)) if p.starts_with("~/") => h.join(&p[2..]),
        (p, _) => std::path::PathBuf::from(p),
    }
}

/// Writes `body` to `path`. Without `overwrite` it fails with `AlreadyExists`
/// if the file is there (checked atomically). With it, only a regular,
/// writable file (or no file) is replaced: a symlink, FIFO, device, directory
/// or a file with no write bit set (as after `chmod a-w`) is refused. This is a
/// guard against mistakes, not access control: the rename needs only write
/// access to the folder, like `mv`. An overwrite writes a new file next to the
/// target and renames it over the target, so a failed write leaves the old
/// file untouched, and a symlink swapped in after the check is replaced, not
/// followed. The file ends up with mode 0600 on unix either way: the result
/// may hold sensitive data.
fn write_export_file(path: &Path, body: &str, overwrite: bool) -> io::Result<()> {
    if !overwrite {
        let mut f = create_private_file(path)?;
        return write_and_sync(&mut f, body);
    }
    match std::fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing to overwrite {}: not a regular file",
                    path.display()
                ),
            ));
        }
        Ok(m) if m.permissions().readonly() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to overwrite {}: it has no write permission",
                    path.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    // A short fixed-length name, so a long target name still fits.
    let mut tries = 0;
    let (tmp, mut f) = loop {
        let mut suffix = [0u8; 8];
        getrandom::fill(&mut suffix).map_err(|e| io::Error::other(e.to_string()))?;
        let hex: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
        let tmp = path.with_file_name(format!(".qw-export-{hex}.tmp"));
        match create_private_file(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 3 => tries += 1,
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!(
                        "cannot create a temp file in the folder of {}: {e}",
                        path.display()
                    ),
                ))
            }
        }
    };
    // Only a file this call created is ever removed.
    let result = write_and_sync(&mut f, body).and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Creates `path` (failing if it exists) with mode 0600 on unix, whatever the
/// umask.
fn create_private_file(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let f = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = f.set_permissions(std::fs::Permissions::from_mode(0o600)) {
            // This call created the file, so it is ours to remove.
            drop(f);
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
    }
    Ok(f)
}

fn write_and_sync(f: &mut std::fs::File, body: &str) -> io::Result<()> {
    use std::io::Write;
    f.write_all(body.as_bytes())?;
    f.sync_all()
}

fn write_csv(path: &Path, columns: &[String], rows: &[Vec<String>]) -> Result<()> {
    let mut wtr = csv::Writer::from_path(path)?;
    wtr.write_record(columns)?;
    for row in rows {
        wtr.write_record(row)?;
    }
    wtr.flush()?;
    Ok(())
}

/// True while the keyboard enhancement flags are pushed, so they are popped
/// once, and only if they were pushed.
static KEYBOARD_ENHANCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Enters the alternate screen, then pushes the keyboard flag. The kitty
/// protocol keeps a separate flag stack per screen, so the push has to come
/// after the switch to land on the screen the TUI draws on.
fn enter_terminal<W: io::Write>(w: &mut W, enhance: bool) -> io::Result<()> {
    queue!(w, EnterAlternateScreen)?;
    if enhance {
        queue!(
            w,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    w.flush()
}

/// The reverse of [`enter_terminal`]: pops the flag while still on the
/// alternate screen, then leaves it.
fn leave_terminal<W: io::Write>(w: &mut W, pop: bool) -> io::Result<()> {
    if pop {
        queue!(w, PopKeyboardEnhancementFlags)?;
    }
    queue!(w, LeaveAlternateScreen, Show)?;
    w.flush()
}

/// Leaves raw mode and the alternate screen. Errors are ignored: this runs on
/// the way out, including from the panic hook.
fn restore_terminal() {
    let pop = KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst);
    let _ = disable_raw_mode();
    let _ = leave_terminal(&mut io::stdout(), pop);
}

/// Awaits `body`, runs `cleanup` whether it failed or not, then returns its
/// result.
async fn run_then<T>(body: impl Future<Output = Result<T>>, cleanup: impl FnOnce()) -> Result<T> {
    let result = body.await;
    cleanup();
    result
}

/// `url` with the password replaced by `***`. The userinfo ends at the last
/// `@` before the path, so a password with a raw `@` or `:` is still hidden.
fn redact_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let rest = &url[scheme_end + 3..];
    let authority = rest.find(['/', '?', '#']).map_or(rest, |i| &rest[..i]);
    let Some(at) = authority.rfind('@') else {
        return url.to_string();
    };
    let Some(colon) = authority[..at].find(':') else {
        return url.to_string();
    };
    let start = scheme_end + 3;
    format!("{}:***{}", &url[..start + colon], &url[start + at..])
}

/// The status line after a CSV export. It says so when the export holds
/// shortened cells or a result cut at the size cap, so nobody takes it for
/// the full data.
fn export_status(
    rows: usize,
    location: &str,
    cut_cells: usize,
    bytes_cut: bool,
    rows_cut: bool,
) -> String {
    let noun = if rows == 1 { "row" } else { "rows" };
    let mut s = format!("Exported {rows} {noun} to {location}");
    if cut_cells > 0 {
        s.push_str(&format!(
            " ({cut_cells} {} shortened by max_cell_bytes; raise it to export full values)",
            if cut_cells == 1 {
                "cell was"
            } else {
                "cells were"
            }
        ));
    }
    if rows_cut {
        s.push_str(&format!(
            " (only the first {rows} {noun}: max_rows stopped the query; raise it to export more)"
        ));
    }
    if bytes_cut {
        s.push_str(" (result was cut at max_result_bytes; raise it to export more rows)");
    }
    s
}

/// Writes `body` and flushes. A closed pipe (`| head`) is not an error worth
/// a message; any other failure (full disk, I/O error) is returned.
fn write_data(w: &mut impl io::Write, body: &str) -> io::Result<()> {
    match w.write_all(body.as_bytes()).and_then(|()| w.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    // crossterm has no Windows (WinAPI) form of the keyboard-flag commands;
    // the app never sends them there (support check is false on Windows).
    #[cfg(not(windows))]
    #[test]
    fn enter_pushes_the_keyboard_flag_after_the_alternate_screen() {
        let mut out = Vec::new();
        enter_terminal(&mut out, true).unwrap();
        let out = String::from_utf8(out).unwrap();
        let alt = out.find("\x1b[?1049h").expect("enters alternate screen");
        let push = out.find("\x1b[>1u").expect("pushes keyboard flags");
        assert!(alt < push, "push must follow the screen switch: {out:?}");
    }

    // crossterm has no Windows (WinAPI) form of the keyboard-flag commands;
    // the app never sends them there (support check is false on Windows).
    #[cfg(not(windows))]
    #[test]
    fn leave_pops_the_keyboard_flag_before_the_alternate_screen() {
        let mut out = Vec::new();
        leave_terminal(&mut out, true).unwrap();
        let out = String::from_utf8(out).unwrap();
        let pop = out.find("\x1b[<1u").expect("pops keyboard flags");
        let alt = out.find("\x1b[?1049l").expect("leaves alternate screen");
        assert!(pop < alt, "pop must precede the screen switch: {out:?}");
    }

    #[test]
    fn keyboard_flag_is_untouched_when_not_enhanced() {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        enter_terminal(&mut a, false).unwrap();
        leave_terminal(&mut b, false).unwrap();
        let both = String::from_utf8([a, b].concat()).unwrap();
        assert!(!both.contains("\x1b[>1u") && !both.contains("\x1b[<1u"));
    }

    struct FailWith(io::ErrorKind);
    impl io::Write for FailWith {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(self.0))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from(self.0))
        }
    }

    #[test]
    fn write_data_ignores_a_closed_pipe_but_not_other_errors() {
        assert!(super::write_data(&mut FailWith(io::ErrorKind::BrokenPipe), "x").is_ok());
        let e = super::write_data(&mut FailWith(io::ErrorKind::StorageFull), "x").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
        assert!(super::write_data(&mut Vec::new(), "x").is_ok());
    }

    use super::*;
    use crate::db::HistoryEntry;

    #[test]
    fn export_status_warns_about_cut_data() {
        assert_eq!(
            export_status(3, "~/a.csv", 0, false, false),
            "Exported 3 rows to ~/a.csv"
        );
        let s = export_status(3, "~/a.csv", 2, false, false);
        assert!(
            s.contains("2 cells were shortened by max_cell_bytes"),
            "{s}"
        );
        assert!(export_status(3, "~/a.csv", 1, false, false).contains("1 cell was shortened"));
        assert!(export_status(3, "~/a.csv", 0, true, false).contains("max_result_bytes"));
    }

    #[tokio::test]
    async fn run_then_cleans_up_and_returns_the_error() {
        let mut cleaned = false;
        let result: Result<()> = run_then(async { Err(anyhow::anyhow!("draw failed")) }, || {
            cleaned = true
        })
        .await;
        assert!(cleaned);
        assert_eq!(result.unwrap_err().to_string(), "draw failed");

        let mut cleaned = false;
        assert_eq!(
            run_then(async { Ok(7) }, || cleaned = true).await.unwrap(),
            7
        );
        assert!(cleaned);
    }

    #[test]
    fn looks_like_sql_accepts_sql() {
        for kind in [DbKind::Postgres, DbKind::MySql, DbKind::Sqlite] {
            for sql in [
                "SELECT 1",
                "select * from t",
                "WITH c AS (SELECT 1) SELECT * FROM c",
                "EXPLAIN SELECT 1",
            ] {
                assert!(looks_like_sql(sql, kind), "{sql} ({kind:?})");
            }
        }
        assert!(looks_like_sql("SHOW TABLES", DbKind::MySql));
        assert!(looks_like_sql("PRAGMA table_info(t)", DbKind::Sqlite));
    }

    #[test]
    fn looks_like_sql_rejects_questions() {
        for kind in [DbKind::Postgres, DbKind::MySql, DbKind::Sqlite] {
            for q in [
                "show me users who signed up this week",
                "with the most orders, which customers ...",
                "create a list of ...",
                "update me on ...",
                "select the top 5 ...",
                "describe the orders table",
                "show me users who signed up this week but never placed an order",
            ] {
                assert!(!looks_like_sql(q, kind), "{q} ({kind:?})");
            }
        }
    }

    #[test]
    fn redact_url_hides_the_password() {
        assert_eq!(
            redact_url("postgres://user:secret@host:5432/db?sslmode=require"),
            "postgres://user:***@host:5432/db?sslmode=require"
        );
        assert_eq!(
            redact_url("mysql://root:pw@localhost/app"),
            "mysql://root:***@localhost/app"
        );
        assert_eq!(
            redact_url("postgres://user:p%40ss@host/db"),
            "postgres://user:***@host/db"
        );
        assert_eq!(
            redact_url("postgres://user:p@ss:w@host/db"),
            "postgres://user:***@host/db"
        );
        for unchanged in [
            "postgres://host:5432/db",
            "postgres://user@host/db",
            "postgres://host/db?email=a@b",
            "sqlite:./x.db",
            "sqlite::memory:",
            "not a url",
        ] {
            assert_eq!(redact_url(unchanged), unchanged);
        }
    }

    #[test]
    fn command_arg_matches_whole_command_only() {
        assert_eq!(command_arg(":plan", ":plan"), Some(""));
        assert_eq!(command_arg(":plan SELECT 1", ":plan"), Some("SELECT 1"));
        assert_eq!(command_arg(":planet", ":plan"), None);
        assert_eq!(command_arg(":explain", ":explain"), Some(""));
        assert_eq!(
            command_arg(":explain SELECT 1", ":explain"),
            Some("SELECT 1")
        );
        assert_eq!(command_arg(":explainx", ":explain"), None);
        assert_eq!(command_arg(":bookmarks", ":bookmark"), None);
        assert_eq!(command_arg("select 1", ":plan"), None);
    }

    #[tokio::test]
    async fn role_warning_comes_first_and_keeps_the_existing_status() {
        let mut app = test_app().await;
        let before = app.status.clone();
        app.show_role_notice(true, "the database role can write".to_string());
        assert!(
            app.status
                .starts_with("WARNING: this database role can write (see chat) | "),
            "{}",
            app.status
        );
        assert!(app.status.contains(&before), "{}", app.status);

        app.status = "WARNING: 2 mask rules match nothing (see chat) | 5 tables".to_string();
        app.show_role_notice(true, "x".to_string());
        assert_eq!(
            app.status,
            "WARNING: role can write (see chat) | WARNING: 2 mask rules match nothing (see chat) | 5 tables"
        );

        // A notice that is not a write warning leaves the status alone.
        let kept = app.status.clone();
        app.show_role_notice(false, "could not check role privileges".to_string());
        assert_eq!(app.status, kept);
    }

    async fn test_app() -> App {
        let mut app = App::new("sqlite::memory:".to_string(), "none".to_string())
            .await
            .unwrap();
        app.bookmarks = BookmarkManager::in_memory();
        app.set_safe_mode(false); // the table is created with a write
        app.db
            .query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)", "test")
            .await
            .unwrap();
        app.set_safe_mode(true);
        app
    }

    #[tokio::test]
    async fn plan_command_prints_a_plan() {
        let mut app = test_app().await;
        app.query_input
            .set_text(":plan SELECT * FROM t WHERE id = 1");
        app.submit_query().await.unwrap();
        let last = app.chat_messages.last().unwrap();
        assert_eq!(last.role, "info");
        assert!(last.content.contains("EXPLAIN for:"), "{}", last.content);
        assert!(last.content.contains("SEARCH"), "{}", last.content);
    }

    async fn table_exists(app: &App) -> bool {
        app.db
            .query("SELECT name FROM sqlite_master WHERE name = 't'", "test")
            .await
            .unwrap()
            .row_count
            == 1
    }

    #[tokio::test]
    async fn plan_rejects_extra_statements() {
        let mut app = test_app().await;
        app.set_safe_mode(false); // prove the statement check, not safe mode, stops it
        app.query_input.set_text(":plan SELECT 1; DROP TABLE t");
        app.submit_query().await.unwrap();
        assert_eq!(app.chat_messages.last().unwrap().role, "error");
        assert!(table_exists(&app).await);
    }

    #[tokio::test]
    async fn plan_without_argument_rechecks_the_saved_query() {
        let mut app = test_app().await;
        app.set_safe_mode(false);
        app.generated_sql = "SELECT 1; DROP TABLE t".to_string();
        app.query_input.set_text(":plan");
        app.submit_query().await.unwrap();
        assert_eq!(app.chat_messages.last().unwrap().role, "error");
        assert!(table_exists(&app).await);
    }

    #[tokio::test]
    async fn plan_cannot_smuggle_statements_past_comments_or_quotes() {
        let mut app = test_app().await;
        app.set_safe_mode(false);
        for q in [
            ":plan SELECT 1 -- it's\n; DROP TABLE t",
            ":plan SELECT 1 /* ' */; DROP TABLE t",
            ":plan SELECT [a'b]; DROP TABLE t",
            ":plan -- x\nANALYZE SELECT 1",
            ":plan /**/EXPLAIN SELECT 1",
            ":plan PRAGMA foreign_keys = OFF",
            ":plan WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
        ] {
            app.query_input.set_text(q);
            app.submit_query().await.unwrap();
            assert_eq!(app.chat_messages.last().unwrap().role, "error", "{}", q);
            assert!(table_exists(&app).await, "{}", q);
        }
        // The saved-query path goes through the same check.
        app.generated_sql = "SELECT 1 -- it's\n; DROP TABLE t".to_string();
        app.query_input.set_text(":plan");
        app.submit_query().await.unwrap();
        assert_eq!(app.chat_messages.last().unwrap().role, "error");
        assert!(table_exists(&app).await);
    }

    #[tokio::test]
    async fn execute_flag_path_honours_safe_mode() {
        let app = test_app().await;
        assert!(app.safe_mode());
        let err = app
            .execute_and_print("SELECT 1; DROP TABLE t")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("one statement"), "{}", err);
        assert!(table_exists(&app).await);
        app.execute_and_print("SELECT 1").await.unwrap();
    }

    fn temp_log(name: &str) -> std::path::PathBuf {
        std::env::temp_dir()
            .join(format!("qw-app-audit-{}-{}", name, std::process::id()))
            .join("audit.jsonl")
    }

    #[tokio::test]
    async fn tui_queries_and_refusals_are_audited() {
        let mut app = test_app().await;
        let log = temp_log("tui");
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
        app.gate_mut().set_audit(Some(AuditLog::new(log.clone())));
        for q in ["SELECT 1", "DELETE FROM t", ":plan SELECT * FROM t"] {
            app.query_input.set_text(q);
            app.submit_query().await.unwrap();
        }
        let text = std::fs::read_to_string(&log).unwrap();
        let recs: Vec<crate::audit::AuditRecord> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // SELECT 1: started + ran. DELETE: one blocked line. :plan: started + ran.
        let decisions: Vec<&str> = recs.iter().map(|r| r.decision.as_str()).collect();
        assert_eq!(
            decisions,
            ["started", "ran", "blocked", "started", "ran"],
            "{text}"
        );
        assert!(recs.iter().all(|r| r.who == "tui"));
        assert_eq!(recs[0].id, recs[1].id);
        assert_ne!(recs[1].id, recs[3].id);
        assert_eq!(recs[2].sql, "DELETE FROM t");
        assert!(recs[4].sql.contains("EXPLAIN"), "{}", recs[4].sql);
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    #[tokio::test]
    async fn tui_does_not_run_a_query_when_the_audit_log_is_unwritable() {
        let mut app = test_app().await;
        let dir = temp_log("closed").parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("file");
        std::fs::write(&blocker, "x").unwrap();
        app.set_safe_mode(false);
        app.gate_mut()
            .set_audit(Some(AuditLog::new(blocker.join("audit.jsonl"))));
        app.query_input.set_text("DROP TABLE t");
        app.submit_query().await.unwrap();
        let last = app.chat_messages.last().unwrap();
        assert_eq!(last.role, "error");
        assert!(last.content.contains("audit log"), "{}", last.content);
        app.gate_mut().set_audit(None);
        assert!(table_exists(&app).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tui_says_a_refusal_could_not_be_logged() {
        let mut app = test_app().await;
        let dir = temp_log("refusal").parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("file");
        std::fs::write(&blocker, "x").unwrap();
        let bad = blocker.join("audit.jsonl");
        app.gate_mut().set_audit(Some(AuditLog::new(bad.clone())));
        app.query_input.set_text("DELETE FROM t");
        app.submit_query().await.unwrap();
        let last = app.chat_messages.last().unwrap();
        assert_eq!(last.role, "error");
        assert!(
            last.content.contains(&format!(
                "blocked; audit log unavailable: {}",
                bad.display()
            )),
            "{}",
            last.content
        );
        app.gate_mut().set_audit(None);
        assert!(table_exists(&app).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tui_blocks_queries_when_the_config_is_locked() {
        let mut app = test_app().await;
        app.gate_mut().lock("config.toml is broken".to_string());
        for q in ["SELECT 1", "DELETE FROM t"] {
            app.query_input.set_text(q);
            app.submit_query().await.unwrap();
            let last = app.chat_messages.last().unwrap();
            assert_eq!(last.role, "error");
            assert!(
                last.content.contains("config.toml is broken"),
                "{}",
                last.content
            );
        }
        app.set_safe_mode(false);
        app.query_input.set_text("DROP TABLE t");
        app.submit_query().await.unwrap();
        app.gate_mut().unlock();
        assert!(table_exists(&app).await);
    }

    #[tokio::test]
    async fn plan_rejects_injected_analyze() {
        let mut app = test_app().await;
        for q in [":plan ANALYZE SELECT 1", ":plan EXPLAIN ANALYZE SELECT 1"] {
            app.query_input.set_text(q);
            app.submit_query().await.unwrap();
            let last = app.chat_messages.last().unwrap();
            assert_eq!(last.role, "error", "{}", q);
        }
    }

    #[tokio::test]
    async fn plan_refuses_destructive_statements() {
        let mut app = test_app().await;
        app.query_input.set_text(":plan DROP TABLE t");
        app.submit_query().await.unwrap();
        let last = app.chat_messages.last().unwrap();
        assert_eq!(last.role, "error");
        // The allow-list refuses it before safe mode even matters.
        assert!(
            last.content.contains("can be explained"),
            "{}",
            last.content
        );
        assert!(table_exists(&app).await);
    }

    #[tokio::test]
    async fn plan_without_query_reports_an_error() {
        let mut app = test_app().await;
        app.query_input.set_text(":plan");
        app.submit_query().await.unwrap();
        assert_eq!(app.chat_messages.last().unwrap().role, "error");
    }

    #[tokio::test]
    async fn bookmark_save_list_and_load() {
        let mut app = test_app().await;
        app.generated_sql = "SELECT * FROM t".to_string();
        app.query_input.set_text(":bookmark all rows");
        app.submit_query().await.unwrap();
        assert_eq!(app.bookmarks.count(), 1);

        app.query_input.set_text(":bookmarks");
        app.submit_query().await.unwrap();
        assert!(app
            .chat_messages
            .last()
            .unwrap()
            .content
            .contains("all rows"));

        app.query_input.set_text(":run 1");
        app.submit_query().await.unwrap();
        assert_eq!(app.query_input.text(), "SELECT * FROM t");

        app.query_input.set_text(":unbookmark all rows");
        app.submit_query().await.unwrap();
        assert_eq!(app.bookmarks.count(), 0);
    }

    /// An app on a database with one masked column and one row.
    async fn masked_app() -> App {
        let mut app = test_app().await;
        app.set_safe_mode(false);
        app.db
            .query("INSERT INTO t (id, name) VALUES (1, 'secret-name')", "test")
            .await
            .unwrap();
        app.set_safe_mode(true);
        let cfg: AppConfig =
            toml::from_str("[[mask]]\ntable = \"t\"\ncolumns = [\"name\"]\n").unwrap();
        app.gate_mut().set_masks(cfg.resolved_masks().unwrap());
        app.gate_mut().allow_unmask();
        app.db.schema().await.unwrap();
        app
    }

    fn shown(app: &App) -> String {
        format!("{:?}{:?}", app.result_columns, app.result_rows)
    }

    #[tokio::test]
    async fn rows_fetched_while_masks_were_off_do_not_outlive_the_switch() {
        let mut app = masked_app().await;
        let ctrl_u = |app: &mut App| app.toggle_masks();
        app.query_input.set_text("SELECT id, name FROM t");
        app.submit_query().await.unwrap();
        assert!(shown(&app).contains("***") && !shown(&app).contains("secret-name"));
        // Masks off: the masked rows on screen go, the next query is clear.
        ctrl_u(&mut app);
        assert!(app.masks_off());
        assert!(app.result_rows.is_empty() && app.result_columns.is_empty());
        app.query_input.set_text("SELECT id, name FROM t");
        app.submit_query().await.unwrap();
        assert!(shown(&app).contains("secret-name"), "{}", shown(&app));
        // Export is refused while real values are on screen: nothing is
        // written.
        let before = app.chat_messages.len();
        let dir = std::env::temp_dir().join(format!("qw-29-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        app.export_csv(&dir);
        assert!(app.status.contains("refused"), "{}", app.status);
        let written = std::fs::read_dir(&dir).unwrap().count();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(written, 0, "a file was exported while masks were off");
        assert!(!app.chat_messages[before..]
            .iter()
            .any(|m| m.content.contains("Exported to")));
        // Masks back on: the clear rows are gone from the screen.
        ctrl_u(&mut app);
        assert!(!app.masks_off());
        assert!(!shown(&app).contains("secret-name"), "{}", shown(&app));
        assert!(app.result_rows.is_empty() && app.result_columns.is_empty());
        assert!(app.result_info.is_empty());
    }

    #[tokio::test]
    async fn export_to_unwritable_dir_reports_an_error() {
        let mut app = test_app().await;
        app.result_columns = vec!["id".to_string()];
        app.result_rows = vec![vec!["1".to_string()]];
        let missing = std::env::temp_dir().join(format!("qw-53-missing-{}", std::process::id()));
        app.export_csv(&missing);
        let last = app.chat_messages.last().unwrap();
        assert_eq!(last.role, "error");
        assert!(last.content.starts_with("Export to "), "{}", last.content);
    }

    fn export_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("qw-81-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    async fn export_app() -> App {
        let mut app = test_app().await;
        app.result_columns = vec!["id".to_string(), "full name".to_string()];
        app.result_rows = vec![
            vec!["1".to_string(), "Ann, \"A\"".to_string()],
            vec!["2".to_string(), "NULL".to_string()],
        ];
        app.result_null_cells = vec![vec![false, false], vec![false, true]];
        app
    }

    #[tokio::test]
    async fn export_command_picks_format_by_extension() {
        let dir = export_dir("fmt");
        let mut app = export_app().await;
        let csv = dir.join("a.CSV");
        app.query_input
            .set_text(format!(":export {}", csv.display()));
        app.submit();
        assert!(
            app.status.starts_with("Exported 2 rows to "),
            "{}",
            app.status
        );
        assert_eq!(
            std::fs::read_to_string(&csv).unwrap(),
            "id,full name\n1,\"Ann, \"\"A\"\"\"\n2,\n"
        );
        let json = dir.join("a.json");
        app.query_input
            .set_text(format!(":export {}", json.display()));
        app.submit();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
        assert_eq!(v[0]["full name"], "Ann, \"A\"");
        assert!(v[1]["full name"].is_null());
        let tsv = dir.join("a.tsv");
        app.query_input
            .set_text(format!(":export {}", tsv.display()));
        app.submit();
        assert!(std::fs::read_to_string(&tsv)
            .unwrap()
            .starts_with("id\tfull name\n1\t"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn export_command_errors_stay_in_the_status_line() {
        let dir = export_dir("err");
        let mut app = export_app().await;
        for (input, want) in [
            (":export".to_string(), "Usage"),
            (format!(":export {}/a.txt", dir.display()), "extension"),
            (format!(":export {}/noext", dir.display()), "extension"),
            (
                format!(":export {}/no/such/dir/a.csv", dir.display()),
                "failed",
            ),
        ] {
            app.query_input.set_text(&input);
            app.submit();
            assert!(app.status.contains(want), "{input}: {}", app.status);
            assert_eq!(app.chat_messages.last().unwrap().role, "error");
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let mut empty = test_app().await;
        empty
            .query_input
            .set_text(format!(":export {}/a.csv", dir.display()));
        empty.submit();
        assert_eq!(empty.status, "Nothing to export");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn export_refuses_to_overwrite_unless_bang() {
        let dir = export_dir("ow");
        let mut app = export_app().await;
        let f = dir.join("a.csv");
        std::fs::write(&f, "keep").unwrap();
        app.query_input.set_text(format!(":export {}", f.display()));
        app.submit();
        assert!(app.status.contains("already exists"), "{}", app.status);
        assert!(app.status.contains(":export!"));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "keep");
        app.query_input
            .set_text(format!(":export! {}", f.display()));
        app.submit();
        assert!(app.status.starts_with("Exported 2 rows"), "{}", app.status);
        assert!(std::fs::read_to_string(&f).unwrap().starts_with("id,"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn export_warns_when_max_rows_cut_the_result() {
        let dir = export_dir("cut");
        let mut app = export_app().await;
        app.apply(Update::Rows {
            result: crate::db::QueryResult {
                columns: vec!["id".to_string()],
                rows: vec![vec!["1".to_string()], vec!["2".to_string()]],
                row_count: 2,
                execution_time_ms: 0,
                truncated: true,
                bytes_truncated: false,
                truncated_cells: 0,
                masked_columns: Vec::new(),
                null_cells: vec![vec![false], vec![false]],
            },
            info: String::new(),
        });
        let f = dir.join("a.csv");
        app.query_input.set_text(format!(":export {}", f.display()));
        app.submit();
        assert!(app.status.contains("max_rows"), "{}", app.status);
        assert!(app.status.contains("first 2 rows"), "{}", app.status);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn export_status_says_1_row_in_the_singular() {
        let s = export_status(1, "~/a.csv", 0, false, true);
        assert!(s.starts_with("Exported 1 row to "), "{s}");
        assert!(s.contains("only the first 1 row:"), "{s}");
        assert!(export_status(2, "~/a.csv", 0, false, true).contains("first 2 rows"));
    }

    #[tokio::test]
    async fn ctrl_e_puts_the_cut_warning_in_the_chat_too() {
        let dir = export_dir("ctrl-e-cut");
        let mut app = export_app().await;
        app.result_truncated = true;
        app.export_csv(&dir);
        assert!(app.status.contains("max_rows"), "{}", app.status);
        assert!(
            app.chat_messages
                .iter()
                .any(|m| m.role == "info" && m.content.contains("max_rows")),
            "{:?}",
            app.chat_messages
                .iter()
                .map(|m| &m.content)
                .collect::<Vec<_>>()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_bang_refuses_a_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = export_dir("symlink");
        let mut app = export_app().await;
        let target = dir.join("target.txt");
        std::fs::write(&target, "keep").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.join("link.csv");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        app.query_input
            .set_text(format!(":export! {}", link.display()));
        app.submit();
        assert!(app.status.contains("not a regular file"), "{}", app.status);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        // A dangling link must not create the victim file.
        let ghost = dir.join("ghost.csv");
        let dangling = dir.join("dangling.csv");
        std::os::unix::fs::symlink(&ghost, &dangling).unwrap();
        app.query_input
            .set_text(format!(":export! {}", dangling.display()));
        app.submit();
        assert!(app.status.contains("not a regular file"), "{}", app.status);
        assert!(!ghost.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_bang_refuses_a_fifo_without_blocking() {
        let dir = export_dir("fifo");
        let mut app = export_app().await;
        let fifo = dir.join("pipe.csv");
        let ok = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("mkfifo not available; skipping");
            return;
        }
        app.query_input
            .set_text(format!(":export! {}", fifo.display()));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            app.submit();
            let _ = tx.send(app.status.clone());
        });
        let status = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("export blocked on a FIFO");
        assert!(status.contains("not a regular file"), "{status}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_bang_tightens_an_existing_0644_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = export_dir("ow-perm");
        let mut app = export_app().await;
        let f = dir.join("a.csv");
        std::fs::write(&f, "old").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        app.query_input
            .set_text(format!(":export! {}", f.display()));
        app.submit();
        let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn export_bang_replaces_a_longer_file_and_leaves_no_temp_file() {
        let dir = export_dir("ow-short");
        let mut app = export_app().await;
        let f = dir.join("a.csv");
        std::fs::write(&f, "x".repeat(10_000)).unwrap();
        app.query_input
            .set_text(format!(":export! {}", f.display()));
        app.submit();
        let body = std::fs::read_to_string(&f).unwrap();
        assert!(body.len() < 10_000 && !body.contains("xxxx"), "{body}");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("a.csv")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_bang_replaces_the_name_not_a_hard_linked_file() {
        let dir = export_dir("ow-hardlink");
        let mut app = export_app().await;
        let f = dir.join("a.csv");
        let other = dir.join("other.txt");
        std::fs::write(&other, "keep me").unwrap();
        std::fs::hard_link(&other, &f).unwrap();
        app.query_input
            .set_text(format!(":export! {}", f.display()));
        app.submit();
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep me");
        assert_ne!(std::fs::read_to_string(&f).unwrap(), "keep me");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_bang_refuses_a_read_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = export_dir("ow-ro");
        let mut app = export_app().await;
        let f = dir.join("a.csv");
        std::fs::write(&f, "keep").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o444)).unwrap();
        app.query_input
            .set_text(format!(":export! {}", f.display()));
        app.submit();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "keep");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn export_bang_works_for_a_long_file_name() {
        let dir = export_dir("ow-long");
        let f = dir.join(format!("{}.csv", "n".repeat(240)));
        std::fs::write(&f, "old").unwrap();
        write_export_file(&f, "new", true).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_creates_the_file_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = export_dir("perm");
        let mut app = export_app().await;
        let f = dir.join("a.json");
        app.query_input.set_text(format!(":export {}", f.display()));
        app.submit();
        let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn export_json_with_duplicate_columns_leaves_no_file() {
        let dir = export_dir("dup");
        let mut app = export_app().await;
        app.result_columns = vec!["a".to_string(), "a".to_string()];
        let f = dir.join("a.json");
        app.query_input.set_text(format!(":export {}", f.display()));
        app.submit();
        assert!(app.status.contains("duplicate column"), "{}", app.status);
        assert!(!f.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn expand_tilde_only_at_the_start() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(expand_tilde("~/x.csv"), home.join("x.csv"));
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(
            expand_tilde("a/~/x.csv"),
            std::path::PathBuf::from("a/~/x.csv")
        );
        assert_eq!(expand_tilde("~bob/x"), std::path::PathBuf::from("~bob/x"));
    }

    #[tokio::test]
    async fn export_command_keeps_masks_and_refuses_when_masks_off() {
        let dir = export_dir("mask");
        let mut app = masked_app().await;
        app.query_input.set_text("SELECT id, name FROM t");
        app.submit_query().await.unwrap();
        let f = dir.join("m.csv");
        app.query_input.set_text(format!(":export {}", f.display()));
        app.submit();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(
            text.contains("***") && !text.contains("secret-name"),
            "{text}"
        );
        app.toggle_masks();
        app.query_input.set_text("SELECT id, name FROM t");
        app.submit_query().await.unwrap();
        let g = dir.join("g.csv");
        app.query_input.set_text(format!(":export {}", g.display()));
        app.submit();
        assert!(app.status.contains("refused"), "{}", app.status);
        assert!(!g.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn history_then_backspace_on_non_ascii_text() {
        let mut app = test_app().await;
        let path = std::env::temp_dir().join(format!("qw-52-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        app.query_history = QueryHistory::load_from(path.clone());
        app.query_history
            .push(HistoryEntry {
                input: "SELECT 'é日'".to_string(),
                sql: "SELECT 'é日'".to_string(),
                success: true,
                row_count: 1,
                execution_time_ms: 0,
                timestamp: jiff::Timestamp::now(),
                db_type: "sqlite".to_string(),
            })
            .unwrap();
        let key = |code| (code, KeyModifiers::NONE);
        let keys = [
            key(KeyCode::Char('é')),
            key(KeyCode::Up),
            key(KeyCode::Backspace),
            key(KeyCode::Backspace),
            key(KeyCode::Char('x')),
        ];
        for (code, modifiers) in keys {
            app.handle_key(code, modifiers).await.unwrap();
        }
        assert_eq!(app.query_input.text(), "SELECT 'éx");

        app.query_input.set_text("é");
        for code in [KeyCode::Up, KeyCode::Down, KeyCode::Backspace] {
            app.handle_key(code, KeyModifiers::NONE).await.unwrap();
        }
        assert_eq!(app.query_input.text(), "");
        let _ = std::fs::remove_file(&path);
    }

    async fn app_with_history(tag: &str, inputs: &[&str]) -> (App, std::path::PathBuf) {
        let mut app = test_app().await;
        let path = std::env::temp_dir().join(format!("qw-79-{tag}-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        app.query_history = QueryHistory::load_from(path.clone());
        for i in inputs {
            app.query_history
                .push(HistoryEntry {
                    input: i.to_string(),
                    sql: i.to_string(),
                    success: true,
                    row_count: 0,
                    execution_time_ms: 0,
                    timestamp: jiff::Timestamp::now(),
                    db_type: "sqlite".to_string(),
                })
                .unwrap();
        }
        (app, path)
    }

    async fn ctrl_r(app: &mut App) {
        app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL)
            .await
            .unwrap();
    }

    async fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            press(app, KeyCode::Char(c)).await;
        }
    }

    #[tokio::test]
    async fn history_search_no_match_leaves_box_with_old_input() {
        let (mut app, path) = app_with_history("none", &["SELECT 1", "SELECT 2"]).await;
        app.query_input.set_text("draft");
        ctrl_r(&mut app).await;
        type_str(&mut app, "zzz").await;
        assert_eq!(app.query_input.text(), "draft");
        press(&mut app, KeyCode::Enter).await;
        assert!(app.history_search.is_none());
        assert_eq!(app.query_input.text(), "draft");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn history_search_matches_newest_first_and_ctrl_r_steps_older() {
        let (mut app, path) =
            app_with_history("order", &["SELECT a FROM t", "other", "select b from T"]).await;
        ctrl_r(&mut app).await;
        type_str(&mut app, "FROM t").await;
        assert_eq!(app.query_input.text(), "select b from T");
        ctrl_r(&mut app).await;
        assert_eq!(app.query_input.text(), "SELECT a FROM t");
        // No older match: stays put.
        ctrl_r(&mut app).await;
        assert_eq!(app.query_input.text(), "SELECT a FROM t");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn history_search_enter_keeps_match_without_running() {
        let (mut app, path) = app_with_history("enter", &["SELECT 1", "SELECT 22"]).await;
        let before = app.query_history.len();
        ctrl_r(&mut app).await;
        type_str(&mut app, "1").await;
        press(&mut app, KeyCode::Enter).await;
        assert!(app.history_search.is_none());
        assert_eq!(app.query_input.text(), "SELECT 1");
        assert!(!app.is_running());
        assert_eq!(app.query_history.len(), before);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn history_search_esc_restores_previous_input() {
        let (mut app, path) = app_with_history("esc", &["SELECT 1"]).await;
        app.query_input.set_text("my draft");
        ctrl_r(&mut app).await;
        type_str(&mut app, "select").await;
        assert_eq!(app.query_input.text(), "SELECT 1");
        press(&mut app, KeyCode::Esc).await;
        assert!(app.history_search.is_none());
        assert_eq!(app.query_input.text(), "my draft");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn history_search_enter_picks_newest_match_then_older_with_ctrl_r() {
        let (mut app, path) = app_with_history(
            "enter-many",
            &["SELECT 1 a", "x", "SELECT 2 b", "SELECT 3 c"],
        )
        .await;
        ctrl_r(&mut app).await;
        type_str(&mut app, "select").await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.query_input.text(), "SELECT 3 c");
        ctrl_r(&mut app).await;
        type_str(&mut app, "select").await;
        ctrl_r(&mut app).await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.query_input.text(), "SELECT 2 b");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn history_search_esc_after_up_restores_the_draft() {
        let (mut app, path) = app_with_history("up-esc", &["SELECT 1", "SELECT 2"]).await;
        app.query_input.set_text("draft");
        press(&mut app, KeyCode::Up).await;
        assert_eq!(app.query_input.text(), "SELECT 2");
        ctrl_r(&mut app).await;
        press(&mut app, KeyCode::Esc).await;
        assert_eq!(app.query_input.text(), "draft");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn history_search_empty_query_selects_nothing() {
        let (mut app, path) = app_with_history("empty-q", &["SELECT 1", "SELECT 2"]).await;
        app.query_input.set_text("draft");
        ctrl_r(&mut app).await;
        assert_eq!(app.query_input.text(), "draft");
        ctrl_r(&mut app).await;
        assert_eq!(app.query_input.text(), "draft");
        type_str(&mut app, "1").await;
        assert_eq!(app.query_input.text(), "SELECT 1");
        press(&mut app, KeyCode::Backspace).await;
        assert_eq!(app.query_input.text(), "draft");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn history_search_multiline_entry() {
        let (mut app, path) = app_with_history("multi", &["SELECT 1\nFROM t\nWHERE x"]).await;
        ctrl_r(&mut app).await;
        type_str(&mut app, "from t").await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.query_input.text(), "SELECT 1\nFROM t\nWHERE x");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn history_search_non_ascii_query() {
        let (mut app, path) =
            app_with_history("utf8", &["SELECT 'héllo'", "SELECT '日本語'", "SELECT 2"]).await;
        ctrl_r(&mut app).await;
        type_str(&mut app, "日本").await;
        assert_eq!(app.query_input.text(), "SELECT '日本語'");
        press(&mut app, KeyCode::Backspace).await;
        press(&mut app, KeyCode::Backspace).await;
        type_str(&mut app, "HÉ").await;
        assert_eq!(app.query_input.text(), "SELECT 'héllo'");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn history_search_with_empty_history() {
        let (mut app, path) = app_with_history("no-hist", &[]).await;
        app.query_input.set_text("draft");
        ctrl_r(&mut app).await;
        type_str(&mut app, "a").await;
        ctrl_r(&mut app).await;
        assert_eq!(app.query_input.text(), "draft");
        press(&mut app, KeyCode::Esc).await;
        assert!(app.history_search.is_none());
        assert_eq!(app.query_input.text(), "draft");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn history_search_stops_at_oldest_of_many() {
        let (mut app, path) = app_with_history("oldest", &["q1", "q2", "q3", "q4"]).await;
        ctrl_r(&mut app).await;
        type_str(&mut app, "q").await;
        for _ in 0..6 {
            ctrl_r(&mut app).await;
        }
        assert_eq!(app.query_input.text(), "q1");
        assert_eq!(app.history_search.as_ref().unwrap().index, 3);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ctrl_j_and_alt_enter_insert_a_newline() {
        let mut app = test_app().await;
        press(&mut app, KeyCode::Char('a')).await;
        app.handle_key(KeyCode::Char('j'), KeyModifiers::CONTROL)
            .await
            .unwrap();
        app.handle_key(KeyCode::Enter, KeyModifiers::ALT)
            .await
            .unwrap();
        app.handle_key(KeyCode::Enter, KeyModifiers::SHIFT)
            .await
            .unwrap();
        assert_eq!(app.query_input.text(), "a\n\n\n");
        assert!(!app.is_running());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_two_line_query_runs_as_one_statement() {
        let mut app = test_app().await;
        for c in "SELECT 1".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        app.handle_key(KeyCode::Char('j'), KeyModifiers::CONTROL)
            .await
            .unwrap();
        for c in "+ 1 AS n".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        press(&mut app, KeyCode::Enter).await;
        assert!(app.is_running());
        app.finish_job().await;
        assert_eq!(app.result_columns, ["n"]);
        assert_eq!(app.result_rows, [["2"]]);
        assert_eq!(app.generated_sql, "SELECT 1\n+ 1 AS n");
        assert_eq!(app.query_input.text(), "");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sql_is_detected_after_a_blank_first_line_or_a_newline_after_the_keyword() {
        for text in ["\n\nSELECT 3 AS n", "SELECT\n3 AS n"] {
            let mut app = test_app().await;
            enter(&mut app, text).await;
            app.finish_job().await;
            assert_eq!(app.result_rows, [["3"]], "{text:?}");
        }
    }

    #[tokio::test]
    async fn up_moves_inside_the_box_and_walks_history_on_the_first_line() {
        let mut app = test_app().await;
        let path = std::env::temp_dir().join(format!("qw-3-up-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        app.query_history = QueryHistory::load_from(path.clone());
        app.query_history
            .push(HistoryEntry {
                input: "SELECT 9".to_string(),
                sql: "SELECT 9".to_string(),
                success: true,
                row_count: 1,
                execution_time_ms: 0,
                timestamp: jiff::Timestamp::now(),
                db_type: "sqlite".to_string(),
            })
            .unwrap();
        app.query_input.set_text("SELECT 1\nFROM t");
        press(&mut app, KeyCode::Up).await;
        assert_eq!(app.query_input.text(), "SELECT 1\nFROM t");
        assert!(!app.query_history.is_navigating());
        press(&mut app, KeyCode::Up).await;
        assert_eq!(app.query_input.text(), "SELECT 9");
        press(&mut app, KeyCode::Down).await;
        assert_eq!(app.query_input.text(), "SELECT 1\nFROM t");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_multi_line_entry_survives_the_history_file() {
        let path = std::env::temp_dir().join(format!("qw-3-rt-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut h = QueryHistory::load_from(path.clone());
        h.push(HistoryEntry {
            input: "SELECT 1\n+ 1\n".to_string(),
            sql: "SELECT 1\n+ 1".to_string(),
            success: true,
            row_count: 1,
            execution_time_ms: 0,
            timestamp: jiff::Timestamp::now(),
            db_type: "sqlite".to_string(),
        })
        .unwrap();
        let mut again = QueryHistory::load_from(path.clone());
        assert_eq!(again.navigate_back("").unwrap(), "SELECT 1\n+ 1\n");
        let _ = std::fs::remove_file(&path);
    }

    fn history_entry(input: &str) -> HistoryEntry {
        HistoryEntry {
            input: input.to_string(),
            sql: input.to_string(),
            success: true,
            row_count: 1,
            execution_time_ms: 0,
            timestamp: jiff::Timestamp::now(),
            db_type: "sqlite".to_string(),
        }
    }

    #[tokio::test]
    async fn down_on_the_last_line_keeps_the_draft_when_not_browsing_history() {
        let mut app = test_app().await;
        app.query_input.set_text("SELECT 1\nFROM t");
        press(&mut app, KeyCode::Down).await;
        assert_eq!(app.query_input.text(), "SELECT 1\nFROM t");
        app.query_input.set_text("SELECT 2");
        press(&mut app, KeyCode::Down).await;
        assert_eq!(app.query_input.text(), "SELECT 2");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn moving_inside_the_box_works_while_a_job_runs() {
        let mut app = test_app().await;
        enter(&mut app, RUNAWAY).await;
        assert!(app.is_running());
        app.query_input.set_text("ab\ncd");
        press(&mut app, KeyCode::Up).await;
        assert_eq!(app.query_input.row_col(), (0, 2));
        press(&mut app, KeyCode::Down).await;
        assert_eq!(app.query_input.row_col(), (1, 2));
        assert!(!app.status_line().contains(BUSY), "{}", app.status_line());
        // On the first line the history walk is still refused.
        press(&mut app, KeyCode::Up).await;
        press(&mut app, KeyCode::Up).await;
        assert_eq!(app.query_input.text(), "ab\ncd");
        assert!(app.status_line().contains(BUSY), "{}", app.status_line());
        press(&mut app, KeyCode::Esc).await;
    }

    #[tokio::test]
    async fn home_and_end_move_within_the_line() {
        let mut app = test_app().await;
        app.query_input.set_text("abc\ndef");
        press(&mut app, KeyCode::Home).await;
        assert_eq!(app.query_input.row_col(), (1, 0));
        press(&mut app, KeyCode::End).await;
        assert_eq!(app.query_input.row_col(), (1, 3));
        press(&mut app, KeyCode::Up).await;
        press(&mut app, KeyCode::Home).await;
        assert_eq!(app.query_input.row_col(), (0, 0));
        press(&mut app, KeyCode::End).await;
        assert_eq!(app.query_input.row_col(), (0, 3));
    }

    #[tokio::test]
    async fn a_new_line_on_a_recalled_entry_ends_history_browsing() {
        let mut app = test_app().await;
        let path = std::env::temp_dir().join(format!("qw-3-nl-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        app.query_history = QueryHistory::load_from(path.clone());
        app.query_history.push(history_entry("SELECT 9")).unwrap();
        press(&mut app, KeyCode::Up).await;
        assert!(app.query_history.is_navigating());
        app.handle_key(KeyCode::Char('j'), KeyModifiers::CONTROL)
            .await
            .unwrap();
        assert!(!app.query_history.is_navigating());
        assert_eq!(app.query_input.text(), "SELECT 9\n");
        assert!(app.saved_input.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    const RUNAWAY: &str =
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c) SELECT count(*) FROM c";

    async fn press(app: &mut App, code: KeyCode) {
        app.handle_key(code, KeyModifiers::NONE).await.unwrap();
    }

    /// Types `text` into the chat box and presses Enter, without waiting.
    async fn enter(app: &mut App, text: &str) {
        app.query_input.set_text(text.to_string());
        press(app, KeyCode::Enter).await;
    }

    fn audit_lines(log: &std::path::Path) -> Vec<crate::audit::AuditRecord> {
        std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).expect("every audit line is whole JSON"))
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_query_runs_in_the_background_and_its_result_arrives() {
        let mut app = test_app().await;
        assert!(!app.is_running());
        enter(&mut app, "SELECT 41 + 1 AS answer").await;
        // Enter returns at once; the job is in flight and the bar says so.
        assert!(app.is_running());
        assert!(
            app.status_line().contains("Esc to cancel"),
            "{}",
            app.status_line()
        );
        assert!(app.result_rows.is_empty());
        app.finish_job().await;
        assert!(!app.is_running());
        assert_eq!(app.result_columns, ["answer"]);
        assert_eq!(app.result_rows, [["42"]]);
        assert_eq!(app.generated_sql, "SELECT 41 + 1 AS answer");
        assert!(app.status.starts_with("Query completed"), "{}", app.status);
        assert_eq!(app.status_line(), app.status);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_error_returns_to_idle_with_the_message() {
        let mut app = test_app().await;
        enter(&mut app, "SELECT * FROM no_such_table").await;
        assert!(app.is_running());
        app.finish_job().await;
        assert!(!app.is_running());
        let last = app.chat_messages.last().unwrap();
        assert_eq!(last.role, "error");
        assert!(last.content.contains("no_such_table"), "{}", last.content);
        assert_eq!(app.status, "Query failed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_submit_is_refused_while_one_runs() {
        let mut app = test_app().await;
        enter(&mut app, RUNAWAY).await;
        assert!(app.is_running());
        let chat = app.chat_messages.len();

        enter(&mut app, "SELECT 2").await;
        // Not started, not lost: the text stays in the box.
        assert_eq!(app.query_input.text(), "SELECT 2");
        assert_eq!(app.chat_messages.len(), chat);
        assert!(app.status_line().contains(BUSY), "{}", app.status_line());

        // Safe mode and masks cannot change under a running query either.
        app.handle_key(KeyCode::Char('s'), KeyModifiers::CONTROL)
            .await
            .unwrap();
        assert!(app.safe_mode());
        // Typing and moving around still work.
        press(&mut app, KeyCode::Char('2')).await;
        assert_eq!(app.query_input.text(), "SELECT 22");
        press(&mut app, KeyCode::F(4)).await;
        assert_eq!(app.active_panel, Panel::Results);

        press(&mut app, KeyCode::Esc).await;
        assert!(!app.is_running());
        assert!(app.result_rows.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn esc_cancels_a_running_sqlite_query_and_the_audit_log_says_so() {
        let dir = temp_log("cancel").parent().unwrap().to_path_buf();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("audit.jsonl");
        let url = format!("sqlite:{}?mode=rwc", dir.join("cancel.db").display());
        let mut app = App::new(url, "none".to_string()).await.unwrap();
        app.bookmarks = BookmarkManager::in_memory();
        app.gate_mut().set_audit(Some(AuditLog::new(log.clone())));

        enter(&mut app, RUNAWAY).await;
        // Wait for the started line, then let the statement get going.
        for _ in 0..500 {
            if std::fs::read_to_string(&log).is_ok_and(|t| t.ends_with('\n')) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        app.poll_job().await;
        assert!(app.is_running());
        assert_eq!(audit_lines(&log).len(), 1, "only the started line so far");

        let pressed = std::time::Instant::now();
        press(&mut app, KeyCode::Esc).await;
        assert!(pressed.elapsed() < Duration::from_secs(2));
        // Idle again, and it says what happened.
        assert!(!app.is_running());
        assert_eq!(app.status, "Cancelled");
        let last = app.chat_messages.last().unwrap();
        assert!(
            last.content.starts_with("Cancelled after"),
            "{}",
            last.content
        );
        assert!(app.result_rows.is_empty());
        // The cancelled line is on disk by the time Esc returns.
        let recs = audit_lines(&log);
        let decisions: Vec<&str> = recs.iter().map(|r| r.decision.as_str()).collect();
        assert_eq!(decisions, ["started", "cancelled"]);
        assert_eq!(recs[0].id, recs[1].id);
        assert_eq!(recs[1].sql, RUNAWAY);

        // The statement really stopped, and the next query runs.
        let waited = std::time::Instant::now();
        app.db.wait_drained().await;
        assert!(waited.elapsed() < Duration::from_secs(3));
        enter(&mut app, "SELECT 7").await;
        app.finish_job().await;
        assert_eq!(app.result_rows, [["7"]]);
        let decisions: Vec<String> = audit_lines(&log).into_iter().map(|r| r.decision).collect();
        assert_eq!(decisions, ["started", "cancelled", "started", "ran"]);
        // Esc with nothing running does nothing.
        press(&mut app, KeyCode::Esc).await;
        assert_eq!(app.result_rows, [["7"]]);
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn history_keys_leave_the_typed_text_alone_while_a_job_runs() {
        let mut app = test_app().await;
        enter(&mut app, "SELECT 1").await;
        app.finish_job().await;
        enter(&mut app, RUNAWAY).await;
        app.query_input.set_text("next one".to_string());
        press(&mut app, KeyCode::Up).await;
        press(&mut app, KeyCode::Down).await;
        assert_eq!(app.query_input.text(), "next one");
        assert!(app.status_line().contains(BUSY), "{}", app.status_line());
        press(&mut app, KeyCode::Esc).await;
        // Idle again: Up brings back the last query.
        press(&mut app, KeyCode::Up).await;
        assert_ne!(app.query_input.text(), "next one");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_panic_in_a_job_is_an_error_in_the_chat_and_the_app_goes_on() {
        let mut app = test_app().await;
        app.start_job(Job::Panic);
        app.finish_job().await;
        assert!(!app.is_running());
        let last = app.chat_messages.last().unwrap();
        assert_eq!(last.role, "error");
        assert_eq!(last.content, "Internal error: made to fail");
        assert_eq!(app.status, "Internal error");
        enter(&mut app, "SELECT 5").await;
        app.finish_job().await;
        assert_eq!(app.result_rows, [["5"]]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_flag_waits_until_a_timed_out_query_has_stopped() {
        let dir = temp_log("drain").parent().unwrap().to_path_buf();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite:{}?mode=rwc", dir.join("drain.db").display());
        let app = App::new(url, "none".to_string()).await.unwrap();
        let db = app.db.database();
        db.set_limits(10, Duration::from_millis(200));
        for _ in 0..5 {
            let err = app.execute_and_print(RUNAWAY).await.unwrap_err();
            assert!(crate::db::QueryError::is_timeout(&err), "{err}");
            // Nothing is left running when `-e` returns and the process ends.
            assert_eq!(db.draining(), 0);
        }
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_query_is_still_refused_in_the_background() {
        let mut app = test_app().await;
        enter(&mut app, "DELETE FROM t").await;
        app.finish_job().await;
        assert_eq!(app.status, "Query blocked (safe mode)");
        assert!(app.result_columns.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn esc_drops_a_slow_ai_request() {
        use tokio::io::AsyncReadExt;
        // An "AI" that accepts the request and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut app = test_app().await;
        app.ai_agent = Some(Arc::new(tokio::sync::Mutex::new(AiAgent::new(
            AiProvider::Ollama {
                url,
                model: "none".to_string(),
            },
        ))));

        enter(&mut app, "how many rows are in t?").await;
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("the AI request is sent")
            .unwrap();
        app.poll_job().await;
        assert!(app.is_running());
        assert!(
            app.status_line().contains("Generating SQL..."),
            "{}",
            app.status_line()
        );

        press(&mut app, KeyCode::Esc).await;
        assert!(!app.is_running());
        assert_eq!(app.status, "Cancelled");
        // The request is gone: the server sees the connection close.
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            let mut buf = [0u8; 4096];
            while socket.read(&mut buf).await.is_ok_and(|n| n > 0) {}
        })
        .await;
        assert!(closed.is_ok(), "the AI request is still open");
        // No SQL was generated, so nothing ran.
        assert!(app.generated_sql.is_empty());
        assert!(app.result_columns.is_empty());
    }

    #[tokio::test]
    async fn bare_explain_handles_empty_and_last_generated_query() {
        let mut app = test_app().await;
        app.query_input.set_text(":explain");
        app.submit_query().await.unwrap();
        let last = app.chat_messages.last().unwrap();
        assert_eq!(last.role, "error");
        assert!(
            last.content.contains("Nothing to explain"),
            "{}",
            last.content
        );

        app.generated_sql = "SELECT 1".to_string();
        app.query_input.set_text(":explain");
        app.submit_query().await.unwrap();
        assert!(app
            .chat_messages
            .iter()
            .any(|m| m.role == "user" && m.content == ":explain SELECT 1"));
    }

    #[tokio::test]
    async fn explain_with_sql_and_non_matching_prefix() {
        let mut app = test_app().await;
        app.query_input.set_text(":explain SELECT 1");
        app.submit_query().await.unwrap();
        assert!(app
            .chat_messages
            .iter()
            .any(|m| m.role == "user" && m.content == ":explain SELECT 1"));

        let mut app2 = test_app().await;
        app2.query_input.set_text(":explainx");
        app2.submit_query().await.unwrap();
        assert!(!app2
            .chat_messages
            .iter()
            .any(|m| m.content.contains("Nothing to explain")));
    }

    // --- tab completion (#1) ---

    async fn completion_app() -> App {
        let mut app = test_app().await;
        let mut schema = (*app.schema).clone();
        schema.tables.clear();
        for name in ["users", "uploads"] {
            schema.tables.push(crate::db::TableInfo {
                name: name.to_string(),
                schema: None,
                kind: crate::db::TableKind::Table,
                columns: ["id", "name"]
                    .iter()
                    .map(|c| crate::db::ColumnInfo {
                        name: c.to_string(),
                        data_type: "TEXT".to_string(),
                        is_nullable: true,
                        is_primary_key: false,
                        masked: false,
                        generated: false,
                        hidden: false,
                    })
                    .collect(),
                row_count: None,
                special: crate::db::TableSpecial::None,
            });
        }
        app.schema = Arc::new(schema);
        app.active_panel = Panel::AiChat;
        app
    }

    #[tokio::test]
    async fn list_closes_when_a_name_is_typed_in_full_despite_a_longer_match() {
        let mut app = completion_app().await;
        let mut schema = (*app.schema).clone();
        let mut t = schema.tables[0].clone();
        t.name = "user".to_string();
        schema.tables.push(t);
        app.schema = Arc::new(schema);
        app.handle_key(KeyCode::Char('u'), KeyModifiers::NONE)
            .await
            .unwrap();
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
            .await
            .unwrap();
        assert!(app.completion.is_some());
        for c in "ser".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE)
                .await
                .unwrap();
        }
        assert!(app.completion.is_none());
        assert_eq!(app.query_input.text(), "user");
    }

    async fn type_keys(app: &mut App, text: &str) {
        for c in text.chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE)
                .await
                .unwrap();
        }
    }

    async fn user_and_users_app() -> App {
        let mut app = completion_app().await;
        let mut schema = (*app.schema).clone();
        let mut t = schema.tables[0].clone();
        t.name = "user".to_string();
        schema.tables.push(t);
        app.schema = Arc::new(schema);
        app
    }

    #[tokio::test]
    async fn list_closes_on_a_full_name_typed_in_other_case() {
        let mut app = user_and_users_app().await;
        type_keys(&mut app, "US").await;
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
            .await
            .unwrap();
        assert!(app.completion.is_some());
        type_keys(&mut app, "ER").await;
        assert!(app.completion.is_none());
        assert_eq!(app.query_input.text(), "USER");
    }

    #[tokio::test]
    async fn first_tab_on_a_full_name_does_not_open_the_list() {
        let mut app = user_and_users_app().await;
        type_keys(&mut app, "user").await;
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
            .await
            .unwrap();
        assert!(app.completion.is_none());
        assert_eq!(app.query_input.text(), "user");
    }

    #[tokio::test]
    async fn tab_inside_an_open_quote_does_not_complete() {
        let mut app = completion_app().await;
        type_keys(&mut app, "select * from \"us").await;
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
            .await
            .unwrap();
        assert!(app.completion.is_none());
        assert_eq!(app.query_input.text(), "select * from \"us");
    }

    #[tokio::test]
    async fn tab_inside_a_spaced_quote_or_string_does_not_complete() {
        for text in ["select * from \"my us", "select 1 where name = 'us"] {
            let mut app = completion_app().await;
            type_keys(&mut app, text).await;
            app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
                .await
                .unwrap();
            assert!(app.completion.is_none(), "{text}");
            assert_eq!(app.query_input.text(), text);
        }
    }

    #[tokio::test]
    async fn exact_bare_postgres_mixed_case_name_gets_quoted() {
        let mut app = completion_app().await;
        let mut schema = (*app.schema).clone();
        schema.db_type = "postgresql".to_string();
        schema.tables[0].columns[1].name = "Notes".to_string();
        app.schema = Arc::new(schema);
        type_keys(&mut app, "users.Notes").await;
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
            .await
            .unwrap();
        assert_eq!(app.query_input.text(), "users.\"Notes\"");
    }

    #[tokio::test]
    async fn mixed_case_postgres_name_typed_lower_still_gets_quoted() {
        let mut app = completion_app().await;
        let mut schema = (*app.schema).clone();
        schema.db_type = "postgresql".to_string();
        schema.tables[0].columns[1].name = "Notes".to_string();
        app.schema = Arc::new(schema);
        type_keys(&mut app, "users.notes").await;
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
            .await
            .unwrap();
        assert_eq!(app.query_input.text(), "users.\"Notes\"");
    }

    #[tokio::test]
    async fn accepted_name_is_quoted_for_postgres() {
        let mut app = completion_app().await;
        let mut schema = (*app.schema).clone();
        schema.db_type = "postgresql".to_string();
        schema.tables[0].columns[1].name = "Notes".to_string();
        app.schema = Arc::new(schema);
        for c in "users.no".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE)
                .await
                .unwrap();
        }
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
            .await
            .unwrap();
        assert_eq!(app.query_input.text(), "users.\"Notes\"");
    }

    #[tokio::test]
    async fn shift_enter_with_the_list_open_inserts_a_newline() {
        let mut app = completion_app().await;
        app.handle_key(KeyCode::Char('u'), KeyModifiers::NONE)
            .await
            .unwrap();
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
            .await
            .unwrap();
        assert!(app.completion.is_some());
        app.handle_key(KeyCode::Enter, KeyModifiers::SHIFT)
            .await
            .unwrap();
        assert!(app.completion.is_none());
        assert_eq!(app.query_input.text(), "u\n");
    }

    #[tokio::test]
    async fn tab_during_history_search_does_not_complete() {
        let (mut app, path) = app_with_history("tab", &["select * from us"]).await;
        let mut schema = (*completion_app().await.schema).clone();
        std::mem::swap(Arc::make_mut(&mut app.schema), &mut schema);
        app.active_panel = Panel::AiChat;
        ctrl_r(&mut app).await;
        type_str(&mut app, "us").await;
        assert_eq!(app.query_input.text(), "select * from us");
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
            .await
            .unwrap();
        assert!(app.completion.is_none());
        assert!(app.history_search.is_some());
        assert_eq!(app.query_input.text(), "select * from us");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn tab_on_a_partial_word_opens_the_popup() {
        let mut app = completion_app().await;
        app.query_input.set_text("SELECT * FROM u");
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.active_panel, Panel::AiChat);
        let c = app.completion.clone().unwrap();
        assert_eq!(c.items, ["uploads", "users"]);
        assert_eq!(c.selected, 0);
    }

    #[tokio::test]
    async fn down_then_enter_inserts_without_submitting() {
        let mut app = completion_app().await;
        app.query_input.set_text("SELECT * FROM u");
        let messages = app.chat_messages.len();
        press(&mut app, KeyCode::Tab).await;
        press(&mut app, KeyCode::Down).await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.query_input.text(), "SELECT * FROM users");
        assert!(app.completion.is_none());
        assert!(!app.is_running());
        assert_eq!(app.chat_messages.len(), messages);
    }

    #[tokio::test]
    async fn one_match_completes_at_once() {
        let mut app = completion_app().await;
        app.query_input.set_text("SELECT * FROM us");
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.query_input.text(), "SELECT * FROM users");
        assert!(app.completion.is_none());
    }

    #[tokio::test]
    async fn columns_after_a_dot_replace_only_the_fragment() {
        let mut app = completion_app().await;
        app.query_input.set_text("SELECT users.na");
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.query_input.text(), "SELECT users.name");
    }

    #[tokio::test]
    async fn text_after_the_cursor_is_kept() {
        let mut app = completion_app().await;
        app.query_input.set_text("SELECT us FROM t");
        for _ in 0..7 {
            press(&mut app, KeyCode::Left).await;
        }
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.query_input.text(), "SELECT users FROM t");
    }

    #[tokio::test]
    async fn esc_closes_the_popup_and_keeps_the_text() {
        let mut app = completion_app().await;
        app.query_input.set_text("u");
        press(&mut app, KeyCode::Tab).await;
        assert!(app.completion.is_some());
        press(&mut app, KeyCode::Esc).await;
        assert!(app.completion.is_none());
        assert_eq!(app.query_input.text(), "u");
    }

    #[tokio::test]
    async fn typing_refilters_and_closes_when_nothing_matches() {
        let mut app = completion_app().await;
        app.query_input.set_text("u");
        press(&mut app, KeyCode::Tab).await;
        press(&mut app, KeyCode::Char('p')).await;
        assert_eq!(app.completion.clone().unwrap().items, ["uploads"]);
        press(&mut app, KeyCode::Char('z')).await;
        assert!(app.completion.is_none());
        assert_eq!(app.query_input.text(), "upz");
    }

    #[tokio::test]
    async fn typing_the_last_match_in_full_closes_the_popup() {
        let mut app = completion_app().await;
        app.query_input.set_text("u");
        press(&mut app, KeyCode::Tab).await;
        for c in "sers".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        // Nothing left to complete: Enter and Tab must work as usual again.
        assert!(app.completion.is_none());
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.active_panel, Panel::SqlPreview);
        assert_eq!(app.query_input.text(), "users");
    }

    #[tokio::test]
    async fn space_closes_the_popup() {
        let mut app = completion_app().await;
        app.query_input.set_text("u");
        press(&mut app, KeyCode::Tab).await;
        press(&mut app, KeyCode::Char(' ')).await;
        assert!(app.completion.is_none());
    }

    #[tokio::test]
    async fn tab_cycles_panels_on_empty_box_after_space_and_elsewhere() {
        let mut app = completion_app().await;
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.active_panel, Panel::SqlPreview);
        app.active_panel = Panel::AiChat;
        app.query_input.set_text("SELECT ");
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.active_panel, Panel::SqlPreview);
        assert!(app.completion.is_none());
        app.active_panel = Panel::Schema;
        app.query_input.set_text("u");
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.active_panel, Panel::AiChat);
        assert!(app.completion.is_none());
    }

    #[tokio::test]
    async fn the_popup_is_drawn_and_never_panics_on_small_screens() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = completion_app().await;
        app.query_input.set_text("SELECT * FROM u");
        press(&mut app, KeyCode::Tab).await;
        assert!(app.completion.is_some());
        for (w, h) in [(100, 30), (30, 8), (12, 4), (1, 1)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| ui::render(f, &app)).unwrap();
            if w == 100 {
                let text: String = term
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert!(text.contains("uploads") && text.contains("users"));
            }
        }
    }

    fn right_side_text(term: &ratatui::Terminal<ratatui::backend::TestBackend>) -> String {
        let buf = term.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 30..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[tokio::test]
    async fn a_popup_below_the_input_is_not_overdrawn_by_other_panels() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = completion_app().await;
        let mut schema = (*app.schema).clone();
        let proto = schema.tables[0].clone();
        schema.tables.clear();
        for i in 0..12 {
            let mut t = proto.clone();
            t.name = format!("zq_t{i:02}");
            schema.tables.push(t);
        }
        app.schema = Arc::new(schema);
        app.query_input.set_text("zq_");
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.completion.as_ref().unwrap().items.len(), 12);
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| ui::render(f, &app)).unwrap();
        let text = right_side_text(&term);
        for i in 0..8 {
            assert!(text.contains(&format!("zq_t{i:02}")), "{text}");
        }
    }

    #[tokio::test]
    async fn a_word_that_is_already_complete_lets_tab_cycle_panels() {
        let mut app = completion_app().await;
        app.query_input.set_text("SELECT * FROM users");
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.active_panel, Panel::SqlPreview);
        assert_eq!(app.query_input.text(), "SELECT * FROM users");
        assert!(app.completion.is_none());
    }

    #[tokio::test]
    async fn a_different_case_single_match_is_completed() {
        let mut app = completion_app().await;
        app.query_input.set_text("USERS");
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.active_panel, Panel::AiChat);
        assert_eq!(app.query_input.text(), "users");
    }

    #[tokio::test]
    async fn tab_in_the_middle_of_a_word_does_not_complete() {
        let mut app = completion_app().await;
        app.query_input.set_text("SELECT users");
        for _ in 0..4 {
            press(&mut app, KeyCode::Left).await;
        }
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.query_input.text(), "SELECT users");
        assert_eq!(app.active_panel, Panel::SqlPreview);
        assert!(app.completion.is_none());
    }

    #[tokio::test]
    async fn esc_with_the_popup_open_does_not_cancel_a_running_job() {
        let mut app = completion_app().await;
        enter(&mut app, RUNAWAY).await;
        assert!(app.is_running());
        app.query_input.set_text("u");
        press(&mut app, KeyCode::Tab).await;
        assert!(app.completion.is_some());
        press(&mut app, KeyCode::Esc).await;
        assert!(app.completion.is_none());
        assert!(app.is_running());
        press(&mut app, KeyCode::Esc).await;
        assert!(!app.is_running());
    }
}

/// Whether a failed query is worth sending to the AI for a fix. Not when the
/// failure says nothing about the SQL: a timeout or a busy pool (the database
/// may still be running the query, so a "fix" would pile another, possibly
/// write, query on top of it), or an audit log that cannot be written.
fn should_auto_fix(err: &anyhow::Error) -> bool {
    err.downcast_ref::<crate::db::QueryError>().is_none()
        && err.downcast_ref::<crate::audit::AuditError>().is_none()
}

#[cfg(test)]
mod auto_fix_tests {
    use super::should_auto_fix;
    use crate::db::QueryError;
    use std::time::Duration;

    #[test]
    fn timeouts_are_not_sent_to_auto_fix() {
        let timeout: anyhow::Error = QueryError::Timeout {
            after: Duration::from_secs(30),
        }
        .into();
        assert!(!should_auto_fix(&timeout));
        assert!(should_auto_fix(&anyhow::anyhow!("syntax error")));
        assert!(!should_auto_fix(&QueryError::Busy.into()));
        // A refusal for using a masked column never ran, and the AI must not
        // be asked to rewrite it around the rule.
        assert!(!should_auto_fix(
            &QueryError::MaskedColumn("blocked: masked".into()).into()
        ));
    }
}
