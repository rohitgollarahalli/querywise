# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Row cap (default 1000, `max_rows` in config.toml): rows are streamed and reading stops at the cap; the TUI result line and `-e` output say when results were cut.
- Statement timeout (default 30 s, `statement_timeout_secs`): queries that run too long are cancelled with "query timed out after N s". Safe mode also sets `statement_timeout` on PostgreSQL.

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
