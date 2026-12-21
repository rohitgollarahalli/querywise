# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Column masking (#29): `[[mask]]` rules in config.toml (`schema`, `table`, `columns` as case-insensitive globs with `*` and `?`, `mode` = `redact` (default), `hash` or `partial` with `keep` = 1 to 8) hide the values of sensitive columns in every result that leaves the gate: the TUI, `-e` and CSV export. QueryWise traces each output column back through aliases, `*`, joins, subqueries, CTEs (also recursive ones), set operations, whole-row references and functions; anything it cannot trace (a relation outside the loaded schema, a view, a function not known to be pure, a name it cannot resolve, a statement it does not model) is redacted, and a statement it cannot analyse, longer than 64 KiB, or whose result does not match the plan masks every column. `hash` is a keyed hash (key in `<data dir>/querywise/mask.key`, mode 0600) and, like `partial`, only applies to a plain copy of one masked column: computed values are always redacted. A query that uses a masked column to filter or sort (`WHERE`, `ORDER BY`, `HAVING`, `LIMIT`, `count(CASE ...)`, ...) is refused, because the rows that come back would answer questions about the values; `mask_filters = "allow"` turns that off. `mask_trusted_relations` and `mask_trusted_functions` mark views, tables and functions you know are clean. A database error from a query that reads masked columns is replaced by `database error (detail hidden ...)` (with the SQLSTATE when there is one), so `fix_query`, the chat pane and the audit log never see an echoed value. The schema sent to the AI marks masked columns (`-- masked`); the audit log records how many columns were masked (`masked_columns`). In the TUI, `Ctrl+U` shows real values to the person at the keyboard (status bar `MASK OFF`, audited; errors stay hidden); `-e` has no such switch. Any mistake in a mask key (a typo such as `[[masks]]`, an unknown field, a bad mode, empty `columns`, `keep` out of range) stops all queries instead of turning masking off. `sqlparser` is now pinned to `=0.64.0`, because the analysis matches its syntax tree by hand. New dependencies `hmac`, `sha2` and `getrandom` (already in the tree through sqlx). `AuditRecord` and `QueryResult` gain a field, and `QueryError` a variant.
- Audit log (#30): with `audit = true` in config.toml (optional `audit_log = "<path>"`, default `<data dir>/querywise/audit.jsonl`), every query and refusal from the TUI and `-e` is appended as JSON lines: time (UTC), a per-query `id`, who, the plain-English request when the AI wrote the SQL, the SQL, decision (`started`, `ran`, `blocked`, `timeout`, `error`) with a reason, row count, duration and truncation flags. A `started` line is written before every query runs (if it cannot be written the query is not run), then the result line with the same `id`. `timeout` means QueryWise stopped waiting and the statement may still have run on the server. The startup schema read leaves one line (`who` = `schema`, `row_count` = tables found). The SQL text and request are logged as written, so the file can hold literal values and is sensitive; each is cut at 64 KiB with `sql_truncated: true` or `request_truncated: true`. Result values are never written. The file is created with mode 0600, a symbolic link at the path is refused, and a looser existing file is tightened to 0600 (or refused). It fails closed: if the log cannot be opened, a refusal cannot be recorded, or the config file cannot be read or parsed, queries are refused. `querywise audit tail [-n N] [--follow] [--path P]` prints the last entries; `--follow` survives rotation and deletion and never prints half a line (on Windows only truncation and deletion; a rename-style rotation is not detected). All SQL now goes through one `Gate`: the raw `Database::execute_query` and schema read are crate-private (public only behind the test-only `test-db-layer` feature), and the planned MCP server (#31) will reuse the gate, where auditing will default to on; MCP mode does not exist yet.
- Row cap (default 1000, `max_rows` in config.toml): rows are streamed and cut client-side at the cap; the TUI result line and `-e` output say when results were cut.
- Statement timeout (default 30 s, `statement_timeout_secs`): QueryWise stops waiting after this long and reports "query timed out after N s". The database may still finish the query, so a write may still be applied. Timed-out queries are not sent to the AI auto-fix. In safe mode on PostgreSQL the server also stops the query (`statement_timeout`). Values above 24 days are capped.

- Byte caps: one cell keeps at most 64 KiB of text (`max_cell_bytes`) and one result at most 16 MiB (`max_result_bytes`). Longer cells are cut on a character boundary and end in `… [truncated, N bytes in all]`; a result stops at the cap. `QueryResult` has `truncated_cells` and `bytes_truncated`, and the TUI result line and `-e` output say when a cap applied. The marker is added on top of the cell cap, column names are not counted, and neither key has an upper bound (a very large value effectively turns the cap off). The first row is bounded too: once it reaches the result cap, its remaining cells shrink to the marker. CSV export writes the shortened cells, and its status line says how many. Closes the gap where 1000 rows of 10 MB text were held in memory (#87).

### Changed

- A config.toml that exists but cannot be read (permission, invalid UTF-8, I/O error) or parsed is now an error instead of a warning: `-e` exits non-zero naming the file and the reason, and the TUI locks and shows the message. Before, QueryWise printed a warning and used defaults, which could silently turn `audit = true` off. A missing file still means defaults.

### Fixed

- Schema reads (table and column lists) now run through the same read-only transaction, statement timeout and row cap as queries, so loading the schema can no longer hang on a big database. Names are bound parameters, never SQL text, so a table name with `\"`, `'`, `;` or `--` is handled as a name. The per-table `COUNT(*)` is gone: the TUI shows the planner's estimate (PostgreSQL, MySQL) or no count (SQLite, views). PostgreSQL reads the schemas on the `search_path` instead of only `public`, views are listed, and composite primary keys are marked on all their columns. MySQL no longer quotes names with `\"` (#86).
- Schema loading takes two reads (the table list, then every column at once) instead of several per table. It cannot be cut by `max_rows` (its own cap is 100,000 rows; if hit, the schema panel and the DDL sent to the AI say the list is incomplete). A table dropped while the schema loads is skipped, and a failed column read leaves the table with no columns instead of stopping startup; the panel counts such tables. Tables in other `search_path` schemas, or with the same name in two schemas, show as `schema.name`. Views are marked read only in the DDL (#86). The DDL sent to the AI always quotes table, schema and column names with the database's own quote (backticks on MySQL), so names like `user` or `Orders` are valid SQL; the schema panel shows them unquoted. If the all-at-once column read fails, tables are read one by one, at most 200 of them, within twice the statement timeout, and the load stops after 3 timeouts or connection errors in a row; tables not reached stay in the list without columns and the panel says columns are incomplete, with the first error on its own line.
- Known limits of the schema read: it now obeys the configured query timeout, so a very slow server with a short `statement_timeout_secs` can fail to load the schema. Materialized views, foreign tables, attached SQLite databases and temp tables are not listed. Row counts are planner estimates, not exact.
- SQLite safe mode: the database layer now holds without the SQL policy. While a safe-mode statement runs, SQLite refuses `ATTACH`, `DETACH` and `VACUUM INTO` (which writes a file even on a read-only database) and any `PRAGMA` that changes a setting, including switching `query_only` off. Plain pragma reads and schema introspection still work (#84).
- SQLite: `SELECT *` no longer fails on tables with DATE, TIME, DATETIME, TIMESTAMP or BOOLEAN columns. Values are shown as SQLite stored them (#20).

## [0.1.0] - 2026-06-21

First public release. QueryWise is an AI-powered terminal database client: ask a
question in plain English, get SQL back, see results. Failed queries are
rewritten and retried automatically.

### Added

- Natural-language to SQL via Anthropic Claude, OpenAI, or local Ollama models.
- Self-healing queries: detect errors, rewrite SQL, retry.
- `:explain` (plain-English breakdown) and `:plan` (execution plan) commands.
- PostgreSQL, MySQL, and SQLite support via sqlx, with schema introspection.
- Four-panel ratatui TUI with SQL syntax highlighting.
- Persistent query history, query bookmarks (`:bookmark`, `:bookmarks`, `:run`).
- CSV export and a safe mode that blocks destructive queries.
- Fully offline operation with Ollama.

[0.1.0]: https://github.com/rohitgollarahalli/querywise/releases/tag/v0.1.0
