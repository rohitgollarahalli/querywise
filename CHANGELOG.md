# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Multi-line query box (#3): `Ctrl+J`, `Alt+Enter` or, where the terminal reports it, `Shift+Enter` insert a new line; `Enter` still runs the whole text as one statement. The box grows to 6 lines and then scrolls. `Up`/`Down` move between lines and walk the history only from the first/last line; `Home`/`End` work per line. Multi-line queries are saved in the history with their line breaks; leading and trailing whitespace is trimmed, as before.
- Tab completion in the chat box (#1): `Tab` after part of a table or column name completes it, case-insensitively, from the loaded schema. `us` gives table names, `users.` or `users.na` gives the columns of `users`, and `schema.` gives the tables of that schema. One match is filled in at once; several open a list above the input line, or below it when there is no room. In the list, `Up`/`Down` or `Tab` choose, `Enter` inserts instead of running the query, and `Esc` closes the list without cancelling a running query. Typing narrows the list, and it closes once the name is typed in full. With nothing to complete (empty box, cursor after a space or inside a word, no match, a name already typed in full) `Tab` still cycles panels. Names the database would misread bare (mixed case on Postgres, spaces, a leading digit) are inserted quoted; reserved words are not, and Tab does not complete inside an open quote or string (`"my us`, `'us`).
- `-e --format csv|json` (#117): one-shot queries can be piped. `csv` is RFC 4180 (NULL is an empty field, an empty string is `""`); `json` is an array of objects keyed by column name, SQL NULL is `null`, and values are strings so big integers and decimals stay exact. With either format stdout holds only the data: the summary, the row-limit hint and warnings go to stderr, and an error leaves stdout empty with a non-zero exit code. Masked columns, `max_rows` and the size caps behave as with the default `tsv`. `--format` without `-e` is a usage error; JSON refuses duplicate column names. In a one-column CSV result, NULL and the empty string both print as `""` (use `--format json` to tell them apart); a result with no rows prints nothing in CSV and `[]` in JSON. When a cap cuts the result, stdout may be partial and stderr gets a line starting with `querywise: truncated:` (the exit code stays 0). A failed write to stdout (a full disk) exits non-zero in every format, tsv included; a closed pipe does not.
- `querywise mcp`: the `query` tool takes an optional `limit` argument (#119), so an agent can ask for fewer rows than `[mcp] max_rows`. It can only lower the cap: a bigger value is cut to `max_rows`. The reply and the audit line say `truncated` when the limit cut rows. `0`, a negative number, any number written with a decimal point or exponent (even `5.0`), or a string is refused as `invalid` and audited. The README no longer lists a per-call row limit under "Not in this version".
- Tests and a guide for TLS to PostgreSQL and MySQL (#138): which URL parameters work through sqlx (`sslmode=verify-full` with `sslrootcert`, `ssl-mode=VERIFY_IDENTITY` with `ssl-ca`), that a wrong CA is refused, that `require` / `REQUIRED` do not verify, and that `sslrootcert=system` is not supported. See [docs/tls.md](docs/tls.md). CI now runs a TLS PostgreSQL and MySQL for it.
- `querywise mcp` caches the schema for `list_tables` and `describe_table` (#120). New `[mcp] schema_cache_secs` (default 60, `0` = no cache): calls inside the window reuse one schema read; a change to the database shows up in `list_tables` and `describe_table` after the window. When the columns a query returns do not fit what was last read (a column added, renamed to another name or reordered, a table recreated), the schema is read again at once, bypassing the cache, and the query is planned again; if it still does not fit, the query is refused as `blocked`. A result with no rows is returned as it is. Masks follow column names, so renaming a masked column to another name is outside what a name-based mask can catch. Calls that wait on a cold cache share one read and its failure. On SQLite, a result is dropped (`database_error`, try again) if the schema changed while the query ran, so column names and rows always come from one layout; SQLite connections also keep no statement cache and re-read the schema before each query, so a table changed by another process no longer gives stale column names. A driver panic or error that happens while the schema changed under the query is reported as a schema change too, and a read that meets one is run once more before it is refused. Any schema change in the database counts, including DDL on other tables, so under constant DDL a result can be dropped (fail closed). Other driver errors, such as an integer overflow, keep their own message. Only SQLite's "schema has changed" (code 17) from the query's own fetch on a clean read is retried; the same error from a setup step before it becomes a schema change without a retry. A result with no rows comes back with `columns: []`. The startup warnings about a mask pattern that matches no column are checked at startup only. Every call is audited as before.
- QueryWise warns when the PostgreSQL role it connected with can write tables or create objects (#122): superuser, `pg_write_all_data`, `INSERT`/`UPDATE` (also on a single column), `DELETE`/`TRUNCATE` on a table (also inherited through role membership), or `CREATE` on the database or a schema. One warning in the TUI (chat and status bar) or on stderr (`-e`, `querywise mcp`), pointing to the read-only role guide. It is advice only: it never stops a session, never prints the connection URL, and a failed check just says "could not check role privileges". The check is limited to 5 seconds, or your query timeout if that is shorter. It does not check `pg_write_server_files` or `pg_execute_server_program`, sequence `setval`, `SECURITY DEFINER` functions, or a `NOINHERIT` role that can `SET ROLE` to a stronger one. It does not check `CREATEROLE` or `CREATEDB`, `TEMP` tables (PUBLIC has `TEMP` by default), large objects, `nextval` on sequences, or `pg_checkpoint` and `pg_signal_backend`. On PostgreSQL below 15 every role may `CREATE` in the `public` schema by default, so the check warns there until you revoke it. MySQL and SQLite are not checked yet.

### Changed

- Timestamps now use `jiff` instead of the unmaintained `chrono` (#47). Existing `history.json`, `bookmarks.json`, `connections.json` and query-cache files load unchanged. New timestamps are written in UTC (`...Z`) where history used to write your local offset; the same instant, and older releases still read it.
- `querywise mcp` has an `explain` tool (#31): the execution plan of one read-only query, without running it (`EXPLAIN QUERY PLAN` on SQLite, `EXPLAIN` on PostgreSQL and MySQL, never `ANALYZE`). It passes the same read-only policy as `query` first, then only accepts a plain SELECT, WITH or VALUES query; the EXPLAIN statement itself then goes through the same gate (masks, caps, timeout, audit).
- The TUI no longer freezes while an AI request or a query runs (#80). Both run in the background: the status bar shows a spinner with the time so far, and `Esc` cancels. A second `Enter` (and the history keys, `Ctrl+S`, `Ctrl+U`, `Ctrl+L`) is refused with a status message until the running one ends; what you typed stays in the box. Quitting with a query in flight cancels it first.
- A cancelled or timed-out safe-mode query is now stopped on the server too, in the TUI, `-e` and `querywise mcp`: PostgreSQL gets `pg_cancel_backend` and MySQL gets `KILL QUERY` on a separate connection (SQLite was already interrupted in-process). `-e` waits for that before it exits. Best effort: if the cancel cannot be sent or is refused the query may still finish, and QueryWise says so (chat or stderr, plus an `error` audit line with the query's SQL). If the server gives no session id to cancel by (some proxies and compatible servers), queries still run, without a server-side cancel, and QueryWise says so once. With safe mode off no server-side cancel is sent on PostgreSQL and MySQL. Not supported behind a statement-mode pooler or a proxy over several servers (see the README). This adds one short round trip per safe-mode query on PostgreSQL and MySQL, to read the session id.
- A MySQL or MariaDB query stopped by the server itself (a `KILL QUERY` from someone else, `max_execution_time`, MariaDB's `max_statement_time`) is now reported as stopped by the server, not as a QueryWise timeout, also when it happens while the session id is read. Schema reads still give up early when the server keeps stopping them. Only PostgreSQL's own `statement_timeout` (SQLSTATE 57014) counts as a timeout.
- A query cancelled in the TUI is audited like one cancelled over MCP: its `started` line gets a closing `cancelled` line with the same `id`.

## [0.1.0] - 2026-12-24

First public release. QueryWise is an AI-powered terminal database client: ask a
question in plain English, get SQL back, see results. Failed queries are
rewritten and retried automatically. It also runs as a read-only MCP server
for AI agents (`querywise mcp`).

### Added

- Natural-language to SQL via Anthropic Claude, OpenAI, or local Ollama models. Fully offline with Ollama.
- Self-healing queries: detect errors, rewrite SQL, retry.
- `:explain` (plain-English breakdown) and `:plan` (execution plan) commands.
- PostgreSQL, MySQL, and SQLite support via sqlx, with schema introspection.
- Four-panel ratatui TUI with SQL syntax highlighting.
- Persistent query history, query bookmarks (`:bookmark`, `:bookmarks`, `:run`).
- CSV export.
- Safe mode, on by default: one statement at a time, and it must be a read. The SQL is checked with a SQL parser (`sqlparser`), and the database is asked to refuse writes as well (a read-only transaction on PostgreSQL and MySQL, `PRAGMA query_only` on SQLite). `--allow-writes` or `Ctrl+S` turns it off. The function list is best-effort, so use a read-only database role as the real permission boundary.
- Limits on every query: 1000 rows (`max_rows`), 30 seconds (`statement_timeout_secs`), 64 KiB per cell (`max_cell_bytes`) and 16 MiB per result (`max_result_bytes`). The TUI and `-e` say when a limit cut a result. The timeout makes QueryWise stop waiting; the database may still finish the query.
- Column masking (#93): `[[mask]]` rules in config.toml hide the values of sensitive columns in the TUI, `-e` and CSV export. Modes are `redact` (default), `hash` and `partial`. Anything QueryWise cannot trace to a column is redacted. By default a masked column cannot be used in `WHERE`, `ORDER BY`, `GROUP BY` and similar clauses, because the result would give the value away; `mask_filters = "allow"` turns those refusals off and results stay masked. The schema sent to the AI marks masked columns. `Ctrl+U` in the TUI shows real values to the person at the keyboard (audited).
- Audit log (#90): with `audit = true`, every query and refusal from the TUI and `-e` is appended as JSON lines (time, who, request, SQL, decision, row count, duration). A `started` line is written before the query runs; if it cannot be written, the query does not run. Result rows are never written, but the SQL text is, and a database error message (cut at 300 characters) can quote a value unless the query read masked columns. So the file is sensitive. It is created with mode 0600 on Unix. `querywise audit tail [-n N] [--follow] [--path P]` prints the last entries.
- Schema guard (#89): the schema read (tables and columns) runs read-only, under the statement timeout and the row cap, in two reads instead of one per table, and without a per-table `COUNT(*)`. The TUI shows the planner's estimate of rows, or none (SQLite, views).
- `querywise mcp` (#100, part 1 of #31): a read-only MCP server on stdio, with three tools: `list_tables`, `describe_table` and `query`. Start it with `--file <sqlite file>`, `--url <url>` or the `QUERYWISE_URL` environment variable. There is no way to turn writes on. Calls go through the same checks as the TUI: read-only policy, masking, caps, timeout and audit log. The audit log is on by default for the server, and `who` is always `mcp`. Caps are lower than in the TUI and are set in an `[mcp]` table in config.toml (200 rows, 8 KiB per cell, 128 KiB per result by default). Not in this release: an `explain` tool and an HTTP transport. See the README for the Claude Code and Claude Desktop setup.

### Changed

- A config.toml that exists but cannot be read or parsed is now an error instead of a warning, so a broken file cannot silently turn `audit = true` off. A missing file still means defaults.
- A config.toml with a key QueryWise does not know is now refused, with a message naming the key. Older builds ignored such keys.

### Fixed

- A history or bookmarks file that cannot be parsed is now moved to `history.json.corrupt-<timestamp>` (or `bookmarks.json.corrupt-<timestamp>`) with a warning, instead of being loaded as empty and overwritten by the next save (#149). Only the bytes that failed to parse are set aside: a file another QueryWise instance fixed or replaced in the meantime is left alone. A history file that cannot be read for another reason is left untouched and history is not saved that session. Load warnings for both files no longer quote file contents.
- SQLite: `SELECT *` no longer fails on DATE, TIME, DATETIME, TIMESTAMP or BOOLEAN columns (#20).
- Bare `:explain` is handled as a command (#77).
- Questions like "show me ..." go to the AI, not straight to the database (#92).
- SQLite safe mode: the database layer refuses `ATTACH`, `DETACH`, `VACUUM INTO` and any `PRAGMA` that changes a setting, even without the SQL check (#84).
- The terminal is restored after errors, panics and failed exports (#97).
- The password is hidden in the status bar connection URL (#95).
- The query input cursor stays on character boundaries (#96).
- `history.json` is written atomically with private permissions (#71).
- AI provider errors are reported, empty answers are rejected, and error bodies are capped (#68, #70).

### Known limits

- Masking is tested against SQLite only. On PostgreSQL and MySQL it follows the same rules but has not been run against live servers. The MCP server's PostgreSQL timeout and cancel handling has not been run against a live server either.
- The schema read lists tables and views only. Materialized views, foreign tables, attached SQLite databases and temp tables are not listed. Row counts are planner estimates. A very short `statement_timeout_secs` can stop the schema from loading.
- Timed-out queries are not sent to the AI auto-fix.
- `hash` and `partial` masking apply only to a plain copy of one masked column; computed values are redacted.

[0.1.0]: https://github.com/rohitgollarahalli/querywise/releases/tag/v0.1.0
