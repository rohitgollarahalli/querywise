use anyhow::Result;
use chrono::Local;
use crossterm::{
    cursor::Show,
    event::{self, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::prelude::*;
use std::future::Future;
use std::io;
use std::path::Path;

use crate::ai::{AiAgent, AiProvider};
use crate::audit::AuditLog;
use crate::config::AppConfig;
use crate::db::bookmarks::BookmarkManager;
use crate::db::explain::{explain_sql, parse_explain_output, validate_plan_input};
use crate::db::{Database, HistoryEntry, QueryHistory, SchemaInfo};
use crate::gate::Gate;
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

pub struct App {
    pub db: Gate,
    pub schema: SchemaInfo,
    pub ai_agent: Option<AiAgent>,
    pub active_panel: Panel,
    pub query_input: QueryInput,
    pub generated_sql: String,
    pub result_columns: Vec<String>,
    pub result_rows: Vec<Vec<String>>,
    pub result_info: String,
    /// Cells of the last result shortened by `max_cell_bytes`.
    pub result_truncated_cells: usize,
    /// The last result was cut by `max_result_bytes`.
    pub result_bytes_truncated: bool,
    pub chat_messages: Vec<ChatMessage>,
    pub selected_table: usize,
    pub result_scroll: usize,
    pub schema_scroll: usize,
    pub status: String,
    pub should_quit: bool,
    pub query_history: QueryHistory,
    pub saved_input: String,
    pub bookmarks: BookmarkManager,
}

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
            .map(AiAgent::new);

        let query_history = QueryHistory::load();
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
        for warning in [config_warning, bookmark_warning, schema_error]
            .into_iter()
            .flatten()
            .chain(
                mask_warnings
                    .iter()
                    .map(|w| format!("Mask rule matches nothing: {w}")),
            )
        {
            chat_messages.push(ChatMessage {
                role: "error".to_string(),
                content: warning,
            });
        }

        Ok(Self {
            db,
            schema,
            ai_agent,
            active_panel: Panel::AiChat,
            query_input: QueryInput::default(),
            generated_sql: String::new(),
            result_columns: Vec::new(),
            result_rows: Vec::new(),
            result_info: String::new(),
            result_truncated_cells: 0,
            result_bytes_truncated: false,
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
            bookmarks,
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

    pub async fn execute_and_print(&self, query: &str) -> Result<()> {
        for w in self.db.mask_warnings() {
            eprintln!("warning: mask rule matches nothing: {w}");
        }
        let result = self.db.query(query, "cli").await?;
        println!("{}", result.columns.join("\t"));
        for row in &result.rows {
            println!("{}", row.join("\t"));
        }
        println!(
            "\n{} ({} ms)",
            result.rows_label(),
            result.execution_time_ms
        );
        if result.truncated {
            println!(
                "Results were cut at {} rows; raise max_rows in config.toml to see more.",
                result.row_count
            );
        }
        if let Some(hint) = result.size_cap_hint() {
            println!("{hint}");
        }
        Ok(())
    }

    pub async fn run(&mut self) -> Result<()> {
        // Only the interactive screen may show masked values, and only on
        // request (Ctrl+U). `-e` never calls this.
        self.db.allow_unmask();
        // Restore before the default hook prints, so the panic message is
        // readable.
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            hook(info);
        }));

        enable_raw_mode()?;
        run_then(self.event_loop(), restore_terminal).await
    }

    async fn event_loop(&mut self) -> Result<()> {
        execute!(io::stdout(), EnterAlternateScreen)?;
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        loop {
            terminal.draw(|f| ui::render(f, self))?;

            if event::poll(std::time::Duration::from_millis(100))? {
                if let Event::Key(key) = event::read()? {
                    if self.handle_key(key.code, key.modifiers).await? {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> Result<bool> {
        match (code, modifiers) {
            (KeyCode::Char('q'), KeyModifiers::CONTROL) => return Ok(true),
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => return Ok(true),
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
                (KeyCode::Enter, KeyModifiers::NONE) => {
                    self.query_history.reset_navigation();
                    self.saved_input.clear();
                    self.submit_query().await?;
                }
                (KeyCode::Up, _) => {
                    if !self.query_history.is_navigating() {
                        self.saved_input = self.query_input.text().to_string();
                    }
                    if let Some(h) = self.query_history.navigate_back(&self.saved_input) {
                        self.query_input.set_text(h);
                    }
                }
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
                (KeyCode::Left, _) => self.query_input.left(),
                (KeyCode::Right, _) => self.query_input.right(),
                (KeyCode::Char('l'), KeyModifiers::CONTROL) => {
                    self.chat_messages.clear();
                    self.query_history.reset_navigation();
                    self.saved_input.clear();
                    if let Some(agent) = &mut self.ai_agent {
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

    async fn submit_query(&mut self) -> Result<()> {
        let input = self.query_input.text().trim().to_string();
        if input.is_empty() {
            return Ok(());
        }

        self.query_input.clear();

        // Handle :explain command
        if let Some(target) = command_arg(&input, ":explain") {
            return self.handle_explain(target).await;
        }

        // Handle :plan, :bookmark, :bookmarks, :unbookmark and :run commands
        if let Some(rest) = command_arg(&input, ":plan") {
            return self.handle_plan(rest).await;
        }
        if let Some(rest) = command_arg(&input, ":bookmarks") {
            let _ = rest;
            self.show_bookmarks();
            return Ok(());
        }
        if let Some(rest) = command_arg(&input, ":bookmark") {
            self.handle_bookmark(rest);
            return Ok(());
        }
        if let Some(rest) = command_arg(&input, ":unbookmark") {
            self.handle_unbookmark(rest);
            return Ok(());
        }
        if let Some(rest) = command_arg(&input, ":run") {
            self.handle_run_bookmark(rest);
            return Ok(());
        }

        self.chat_messages.push(ChatMessage {
            role: "user".to_string(),
            content: input.clone(),
        });

        // The natural-language request, when the SQL comes from the AI.
        let request = if self.looks_like_sql(&input) {
            None
        } else {
            Some(input.clone())
        };
        let sql = if self.looks_like_sql(&input) {
            input.clone()
        } else if let Some(agent) = &mut self.ai_agent {
            self.status = "Generating SQL...".to_string();
            match agent.generate_sql(&input, &self.schema).await {
                Ok(sql) => {
                    self.chat_messages.push(ChatMessage {
                        role: "sql".to_string(),
                        content: sql.clone(),
                    });
                    sql
                }
                Err(e) => {
                    self.chat_messages.push(ChatMessage {
                        role: "error".to_string(),
                        content: format!("AI error: {}", e),
                    });
                    return Ok(());
                }
            }
        } else {
            self.chat_messages.push(ChatMessage {
                role: "error".to_string(),
                content: "No AI provider configured. Enter raw SQL or set ANTHROPIC_API_KEY."
                    .to_string(),
            });
            return Ok(());
        };

        // Safe mode enforcement: block destructive queries
        if let Some(reason) = self.blocked_by_safe_mode(&sql, request.as_deref()) {
            self.generated_sql = sql.clone();
            self.chat_messages.push(ChatMessage {
                role: "error".to_string(),
                content: format!("{} Safe mode is ON; toggle with Ctrl+S to allow.", reason),
            });
            self.status = "Query blocked (safe mode)".to_string();
            return Ok(());
        }

        self.generated_sql = sql.clone();
        self.status = "Executing...".to_string();

        match self
            .db
            .query_for_request(&sql, "tui", request.as_deref())
            .await
        {
            Ok(result) => {
                let info = format!("{} in {} ms", result.rows_label(), result.execution_time_ms);
                self.chat_messages.push(ChatMessage {
                    role: "result".to_string(),
                    content: info.clone(),
                });
                self.result_truncated_cells = result.truncated_cells;
                self.result_bytes_truncated = result.bytes_truncated;
                self.result_columns = result.columns;
                self.result_rows = result.rows;
                self.result_info = info;
                self.result_scroll = 0;
                self.status = format!("Query completed | {}", self.result_info);

                self.query_history
                    .push(HistoryEntry {
                        input: input.clone(),
                        sql: sql.clone(),
                        success: true,
                        row_count: result.row_count,
                        execution_time_ms: result.execution_time_ms,
                        timestamp: Local::now(),
                        db_type: self.schema.db_type.clone(),
                    })
                    .ok();
            }
            Err(e) => {
                let err = e.to_string();
                if !should_auto_fix(&e) {
                    self.chat_messages.push(ChatMessage {
                        role: "error".to_string(),
                        content: format!("Error: {}", err),
                    });
                    self.status = "Query failed".to_string();
                    return Ok(());
                }
                if let Some(agent) = &mut self.ai_agent {
                    self.status = "Query failed. Auto-fixing...".to_string();
                    self.chat_messages.push(ChatMessage {
                        role: "info".to_string(),
                        content: format!("Query failed: {}. Attempting fix...", err),
                    });

                    match agent.fix_query(&sql, &err, &self.schema).await {
                        Ok(fixed) => {
                            self.chat_messages.push(ChatMessage {
                                role: "sql".to_string(),
                                content: format!("Fixed: {}", fixed),
                            });
                            self.generated_sql = fixed.clone();

                            // Also enforce safe mode on the fixed query
                            if let Some(reason) =
                                self.blocked_by_safe_mode(&fixed, request.as_deref())
                            {
                                self.chat_messages.push(ChatMessage {
                                    role: "error".to_string(),
                                    content: format!(
                                        "{} (auto-fixed query). Toggle safe mode with Ctrl+S.",
                                        reason
                                    ),
                                });
                                self.status = "Fix blocked (safe mode)".to_string();
                                return Ok(());
                            }

                            match self
                                .db
                                .query_for_request(&fixed, "tui", request.as_deref())
                                .await
                            {
                                Ok(result) => {
                                    let info = format!(
                                        "{} in {} ms (auto-fixed)",
                                        result.rows_label(),
                                        result.execution_time_ms
                                    );
                                    self.chat_messages.push(ChatMessage {
                                        role: "result".to_string(),
                                        content: info.clone(),
                                    });
                                    self.result_truncated_cells = result.truncated_cells;
                                    self.result_bytes_truncated = result.bytes_truncated;
                                    self.result_columns = result.columns;
                                    self.result_rows = result.rows;
                                    self.result_info = info;
                                    self.result_scroll = 0;
                                    self.status = "Auto-fixed and executed".to_string();

                                    self.query_history
                                        .push(HistoryEntry {
                                            input: input.clone(),
                                            sql: fixed.clone(),
                                            success: true,
                                            row_count: result.row_count,
                                            execution_time_ms: result.execution_time_ms,
                                            timestamp: Local::now(),
                                            db_type: self.schema.db_type.clone(),
                                        })
                                        .ok();
                                }
                                Err(e2) => {
                                    self.chat_messages.push(ChatMessage {
                                        role: "error".to_string(),
                                        content: format!("Fix also failed: {}", e2),
                                    });
                                    self.status = "Query failed".to_string();
                                }
                            }
                        }
                        Err(e2) => {
                            self.chat_messages.push(ChatMessage {
                                role: "error".to_string(),
                                content: format!("Could not auto-fix: {}", e2),
                            });
                            self.status = "Query failed".to_string();
                        }
                    }
                } else {
                    self.chat_messages.push(ChatMessage {
                        role: "error".to_string(),
                        content: format!("Error: {}", err),
                    });
                    self.status = "Query failed".to_string();
                }
            }
        }
        Ok(())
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
    async fn handle_plan(&mut self, target: &str) -> Result<()> {
        let sql = if target.is_empty() {
            self.generated_sql.clone()
        } else {
            target.to_string()
        };
        if sql.is_empty() {
            self.error("Nothing to plan. Provide SQL or run a query first.".to_string());
            return Ok(());
        }
        // Applies to the saved query too, since `:plan` alone plans `generated_sql`.
        let sql = match validate_plan_input(&sql) {
            Ok(sql) => sql,
            Err(msg) => {
                self.error(msg);
                return Ok(());
            }
        };
        if let Some(reason) = self.blocked_by_safe_mode(&sql, None) {
            self.error(format!(
                "{} Safe mode is ON; toggle with Ctrl+S to allow.",
                reason
            ));
            return Ok(());
        }
        self.chat_messages.push(ChatMessage {
            role: "user".to_string(),
            content: format!(":plan {}", sql),
        });

        let explain = explain_sql(&sql, self.db.db_type(), false);
        match self.db.query(&explain, "tui").await {
            Ok(result) => {
                let plan =
                    parse_explain_output(result.rows, result.columns, &sql, self.db.db_type());
                self.info(plan.formatted_lines().join("\n"));
                self.status = "Plan ready".to_string();
            }
            Err(e) => {
                self.error(format!("Plan error: {}", e));
                self.status = "Plan failed".to_string();
            }
        }
        Ok(())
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

    async fn handle_explain(&mut self, target: &str) -> Result<()> {
        if target.is_empty() {
            // Explain the last generated SQL
            if self.generated_sql.is_empty() {
                self.chat_messages.push(ChatMessage {
                    role: "error".to_string(),
                    content: "Nothing to explain. Provide SQL or run a query first.".to_string(),
                });
                return Ok(());
            }
            self.chat_messages.push(ChatMessage {
                role: "user".to_string(),
                content: format!(":explain {}", self.generated_sql),
            });
            let sql_to_explain = self.generated_sql.clone();
            return self.do_explain(&sql_to_explain).await;
        }

        self.chat_messages.push(ChatMessage {
            role: "user".to_string(),
            content: format!(":explain {}", target),
        });

        // If target looks like SQL, explain it directly
        if self.looks_like_sql(target) {
            return self.do_explain(target).await;
        }

        // Otherwise, generate SQL first then explain it
        if let Some(agent) = &mut self.ai_agent {
            self.status = "Generating SQL...".to_string();
            match agent.generate_sql(target, &self.schema).await {
                Ok(sql) => {
                    self.chat_messages.push(ChatMessage {
                        role: "sql".to_string(),
                        content: sql.clone(),
                    });
                    self.generated_sql = sql.clone();
                    return self.do_explain(&sql).await;
                }
                Err(e) => {
                    self.chat_messages.push(ChatMessage {
                        role: "error".to_string(),
                        content: format!("AI error: {}", e),
                    });
                }
            }
        } else {
            self.chat_messages.push(ChatMessage {
                role: "error".to_string(),
                content: "No AI provider configured for explain.".to_string(),
            });
        }
        Ok(())
    }

    async fn do_explain(&mut self, sql: &str) -> Result<()> {
        if let Some(agent) = &self.ai_agent {
            self.status = "Explaining query...".to_string();
            match agent.explain_query(sql).await {
                Ok(explanation) => {
                    self.chat_messages.push(ChatMessage {
                        role: "info".to_string(),
                        content: explanation,
                    });
                    self.status = "Explanation ready".to_string();
                }
                Err(e) => {
                    self.chat_messages.push(ChatMessage {
                        role: "error".to_string(),
                        content: format!("Explain error: {}", e),
                    });
                    self.status = "Explain failed".to_string();
                }
            }
        } else {
            self.chat_messages.push(ChatMessage {
                role: "error".to_string(),
                content: "No AI provider configured for explain.".to_string(),
            });
        }
        Ok(())
    }

    /// While safe mode is on, returns why `sql` is refused (None if allowed
    /// or safe mode is off). `Database::execute_query` enforces the same
    /// policy; checking here first keeps a refused query from being sent to
    /// the AI auto-fix loop as if it were a database error.
    fn blocked_by_safe_mode(&self, sql: &str, request: Option<&str>) -> Option<String> {
        if !self.safe_mode() {
            return None;
        }
        match self.db.refusal(sql, "tui", request) {
            Ok(reason) => reason,
            // Still a refusal; say that the record could not be written.
            Err(e) => Some(format!("blocked; {}.", e)),
        }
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
            Local::now().format("%Y%m%d_%H%M%S")
        );
        let path = dir.join(&filename);

        if let Err(e) = write_csv(&path, &self.result_columns, &self.result_rows) {
            self.error(format!("Export to {} failed: {}", path.display(), e));
            return;
        }

        self.status = export_status(
            self.result_rows.len(),
            &filename,
            self.result_truncated_cells,
            self.result_bytes_truncated,
        );
        self.chat_messages.push(ChatMessage {
            role: "info".to_string(),
            content: format!("Exported to {}", path.display()),
        });
    }

    fn looks_like_sql(&self, input: &str) -> bool {
        DbKind::from_db_type(self.db.db_type()).is_some_and(|kind| looks_like_sql(input, kind))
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

fn write_csv(path: &Path, columns: &[String], rows: &[Vec<String>]) -> Result<()> {
    let mut wtr = csv::Writer::from_path(path)?;
    wtr.write_record(columns)?;
    for row in rows {
        wtr.write_record(row)?;
    }
    wtr.flush()?;
    Ok(())
}

/// Leaves raw mode and the alternate screen. Errors are ignored: this runs on
/// the way out, including from the panic hook.
fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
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
fn export_status(rows: usize, filename: &str, cut_cells: usize, bytes_cut: bool) -> String {
    let mut s = format!("Exported {rows} rows to ~/{filename}");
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
    if bytes_cut {
        s.push_str(" (result was cut at max_result_bytes; raise it to export more rows)");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_status_warns_about_cut_data() {
        assert_eq!(
            export_status(3, "a.csv", 0, false),
            "Exported 3 rows to ~/a.csv"
        );
        let s = export_status(3, "a.csv", 2, false);
        assert!(
            s.contains("2 cells were shortened by max_cell_bytes"),
            "{s}"
        );
        assert!(export_status(3, "a.csv", 1, false).contains("1 cell was shortened"));
        assert!(export_status(3, "a.csv", 0, true).contains("max_result_bytes"));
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
        app.db.set_audit(Some(AuditLog::new(log.clone())));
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
        app.db
            .set_audit(Some(AuditLog::new(blocker.join("audit.jsonl"))));
        app.query_input.set_text("DROP TABLE t");
        app.submit_query().await.unwrap();
        let last = app.chat_messages.last().unwrap();
        assert_eq!(last.role, "error");
        assert!(last.content.contains("audit log"), "{}", last.content);
        app.db.set_audit(None);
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
        app.db.set_audit(Some(AuditLog::new(bad.clone())));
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
        app.db.set_audit(None);
        assert!(table_exists(&app).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tui_blocks_queries_when_the_config_is_locked() {
        let mut app = test_app().await;
        app.db.lock("config.toml is broken".to_string());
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
        app.db.unlock();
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
        assert!(last.content.contains("only takes"), "{}", last.content);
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
        app.db.set_masks(cfg.resolved_masks().unwrap());
        app.db.allow_unmask();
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
                timestamp: Local::now(),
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
