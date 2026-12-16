# QueryWise

**Talk to your database in plain English. Get SQL back and see the results.**

[![CI](https://github.com/rohitgollarahalli/querywise/workflows/CI/badge.svg)](https://github.com/rohitgollarahalli/querywise/actions)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Built with Rust](https://img.shields.io/badge/built_with-Rust-dea584.svg)](https://www.rust-lang.org/)
[![Built with Ratatui](https://img.shields.io/badge/Built_With_Ratatui-000?logo=ratatui&logoColor=fff)](https://ratatui.rs)

---

QueryWise is an AI-powered terminal database client built in Rust. Type a question in plain English, get SQL back, see results. When a query fails, it rewrites the SQL and retries automatically.

An example session:

```
$ querywise -f mydb.sqlite

> show me users who signed up this week but never placed an order

  SQL: SELECT u.* FROM users u
       LEFT JOIN orders o ON u.id = o.user_id
       WHERE u.created_at >= date('now', '-7 days')
       AND o.id IS NULL;

  ✓ 12 rows in 3ms
```

## Why QueryWise

QueryWise turns plain-English questions into SQL, runs them, and retries with a fix when a query fails. The direction is safe AI access to databases, and the plan is tracked in [issue #32](https://github.com/rohitgollarahalli/querywise/issues/32).

## Features

### AI-Native

- **Natural language to SQL** via Anthropic Claude, OpenAI, or local Ollama models
- **Self-healing queries**: auto-detects errors, rewrites SQL, retries
- **`:explain` command**: plain-English breakdown of any SQL query
- **`:plan` command**: show the database's execution plan for a query (plain EXPLAIN, never ANALYZE)
- **Conversational context**: follow-up questions reference previous results

### Database Support

- PostgreSQL, MySQL, and SQLite via sqlx
- Schema browser with table/column introspection and row counts
- Connection pooling via sqlx
- **Known issue:** on SQLite, `SELECT *` on tables with DATETIME columns currently fails ([#20](https://github.com/rohitgollarahalli/querywise/issues/20))

### Terminal UI

- Four-panel layout: Schema, AI Chat, SQL Preview, Results
- SQL syntax highlighting (70+ keywords, 30+ functions, 20+ data types)
- Persistent query history with up/down navigation
- **Query bookmarks**: save the last query with `:bookmark <label>`, list with Ctrl+B or `:bookmarks`, load with `:run <label or number>`
- CSV export with Ctrl+E
- Safe mode (on by default) allows one read-only statement at a time, checked with a SQL parser, and asks the database to refuse writes. `--allow-writes` or Ctrl+S turns it off. The list of blocked functions is best-effort, so use a read-only database role as the real permission boundary. Read-only does not limit query cost (huge result sets, `randomblob`, wide `generate_series` ranges); row and time limits are tracked in [#28](https://github.com/rohitgollarahalli/querywise/issues/28).

### Configurable

- Ollama model selection via `ollama_model` in config.toml, the `OLLAMA_MODEL` environment variable, or `--model` (config.toml wins if several are set; Anthropic and OpenAI use a fixed model)
- Works fully offline with Ollama (for example codellama or mistral)
- Keyboard-driven: every action has a shortcut

## Installation

```bash
# From source
git clone https://github.com/rohitgollarahalli/querywise
cd querywise
cargo build --release

# Binary at ./target/release/querywise
```

## Quick Start

```bash
# Connect to SQLite
querywise -f ./data.db

# Connect to PostgreSQL
querywise -u postgres://user:pass@localhost/mydb

# Connect to MySQL
querywise -u mysql://user:pass@localhost/mydb

# Use a local Ollama model (fully offline)
querywise -f ./data.db --ai-provider ollama --model codellama

# Run a single query and exit
querywise -f ./data.db -e "SELECT count(*) FROM users"
```

## Keybindings

| Key | Action |
|---|---|
| `Enter` | Run query or natural language question |
| `Up` / `Down` | Navigate query history |
| `Tab` | Cycle panels: Schema → Chat → SQL Preview → Results |
| `F1` `F2` `F3` `F4` | Jump directly to a panel |
| `Ctrl+B` | List saved bookmarks |
| `Ctrl+S` | Toggle safe mode |
| `Ctrl+E` | Export results to CSV |
| `Ctrl+L` | Clear chat and conversation context |
| `Ctrl+Q` | Quit |
| `:explain <query>` | Get AI explanation of SQL |
| `:explain` | Explain the last generated query |
| `:plan <query>` | Show the query execution plan |
| `:plan` | Show the plan for the last query |
| `:bookmark <label>` | Save the last query as a bookmark |
| `:bookmarks` | List bookmarks |
| `:run <label or number>` | Load a bookmark into the input box |
| `:unbookmark <label>` | Remove a bookmark |

## Query Plan

`:plan` runs the database's own `EXPLAIN` (`EXPLAIN QUERY PLAN` on SQLite) and shows the result.
It never uses `ANALYZE`, so the query itself is not executed. To keep it that way, `:plan` only accepts a single `SELECT`, `WITH`, `VALUES` or `TABLE` query without comments, `[`, `#` or `$`, and refuses `EXPLAIN`, `ANALYZE` and `PRAGMA`. `WITH` queries that contain `DELETE`, `UPDATE`, `INSERT`, `REPLACE` or `MERGE`, and control characters (such as NUL), are refused too. Example on SQLite:

```
> :plan SELECT u.name, COUNT(o.id) FROM users u LEFT JOIN orders o ON u.id = o.user_id GROUP BY u.id

EXPLAIN for: SELECT u.name, COUNT(o.id) FROM users u LEFT JOIN orders o ON u.id = o.user_id GROUP BY u.id
────────────────────────────────────────────────────────────
├─ SCAN u
├─ BLOOM FILTER ON o (user_id=?)
├─ SEARCH o USING AUTOMATIC COVERING INDEX (user_id=?) LEFT-JOIN
────────────────────────────────────────────────────────────
```

## Configuration

QueryWise reads from `~/.config/querywise/config.toml`:

```toml
# AI provider settings
anthropic_api_key = "sk-ant-..."
# openai_api_key = "sk-..."

# Local LLM via Ollama (no API key needed)
# ollama_url = "http://localhost:11434"
# ollama_model = "codellama"

# default_ai_provider = "anthropic"  # or "openai" or "ollama"; used when --ai-provider is not given
```

Environment variables: `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OLLAMA_MODEL`.

## Architecture

```
User Input (natural language or SQL)
│
├─ querywise -e "SQL" ─→ Safe mode check ──→ Execute
│
├─ :explain ─────→ AI Agent ───→ Plain-English explanation
├─ :plan ────────→ EXPLAIN ────→ Execution plan
│
├─ SQL detected ──→ Safe mode check ──→ Execute
│
└─ Natural language ─→ AI Agent ──────────→ Generate SQL
                                              │
                                    Safe mode check
                                              │
                                         Execute query
                                              │
                                  ┌─────────┴─────────┐
                                  │                   │
                               Success             Failure
                                  │                   │
                            Show results       Auto-fix query
                            Save to history    Retry execution
```

```
src/
├── main.rs              # CLI: -u, -f, -e, --ai-provider, --model
├── app.rs               # Event loop, input handling, query orchestration
├── config/mod.rs        # TOML config
├── ai/
│   ├── agent.rs         # generate_sql(), fix_query(), explain_query()
│   └── provider.rs      # Anthropic / OpenAI / Ollama with timeouts
├── db/
│   ├── connection.rs    # Connect, execute, introspect (Postgres/MySQL/SQLite)
│   ├── schema.rs        # SchemaInfo, TableInfo, ColumnInfo
│   ├── history.rs       # Persistent query history (JSON, dedup, 1000 cap)
│   ├── query_cache.rs   # TTL cache with atomic save (not used by the app yet)
│   ├── explain.rs       # EXPLAIN SQL per dialect, used by :plan
│   ├── query_plan.rs    # Alternative EXPLAIN parser (not used by the app yet)
│   └── bookmarks.rs     # Query bookmarks with persistence
└── ui/
    ├── renderer.rs      # 4-panel ratatui layout
    ├── theme.rs         # Theme definitions (not wired into the renderer yet)
    └── components/
        └── sql_highlight.rs  # SQL tokenizer and syntax highlighting
```

## Contributing

Contributions welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for setup instructions. To report a security problem, see [SECURITY.md](SECURITY.md).

```bash
cargo test        # run tests
cargo clippy      # lint
cargo fmt --check # format check
```

Areas where help is needed: tab completion, multi-line editor, vim keybindings, demo GIF. The full plan is in the [roadmap issue](https://github.com/rohitgollarahalli/querywise/issues/32).

## Built With

- [Rust](https://www.rust-lang.org/) - performance and safety
- [Ratatui](https://ratatui.rs/) - terminal UI
- [sqlx](https://github.com/launchbadge/sqlx) - async database access
- [Tokio](https://tokio.rs/) - async runtime
- [clap](https://github.com/clap-rs/clap) - CLI argument parsing

## License

MIT. See [LICENSE](LICENSE) for details.
