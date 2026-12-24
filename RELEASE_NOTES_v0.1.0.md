# QueryWise v0.1.0

The first public release of **QueryWise**, an AI-powered terminal database
client written in Rust. Ask your database a question in plain English, get SQL
back, and see results. When a query fails, it rewrites and retries.

It also runs as a read-only MCP server (`querywise mcp`) for AI agents.

## Highlights

- Natural-language to SQL (Anthropic, OpenAI, or local Ollama, which works fully offline)
- Self-healing queries with automatic retry
- `:explain` and `:plan` commands
- PostgreSQL, MySQL, SQLite via sqlx
- ratatui TUI with syntax highlighting, history, bookmarks, CSV export

## Safety

- **Safe mode is on by default.** It allows one read statement at a time. The
  SQL is checked with a SQL parser, and the database is asked to refuse writes
  too (a read-only transaction on PostgreSQL and MySQL, `PRAGMA query_only` on
  SQLite). `--allow-writes` or `Ctrl+S` turns it off.
- Safe mode is a second layer. Use a read-only database role as the real
  permission boundary.
- Every query is capped at 1000 rows and 30 seconds by default. The timeout
  makes QueryWise stop waiting; the database may still finish the query.
- **Column masking.** `[[mask]]` rules in config.toml hide sensitive columns
  (`redact`, `hash` or `partial`) in the TUI, `-e` and CSV export. By default,
  a masked column cannot be used to filter or sort, because that would give
  the value away.
- **Audit log.** With `audit = true`, queries and refusals are written as JSON
  lines. A `started` line is written before the query runs; if it cannot be
  written, the query does not run. Refusals get one line. Result rows are not
  written, but the SQL is, and a database error message (cut at 300
  characters) can quote a value unless the query read masked columns. Treat
  the file as sensitive. Read it with `querywise audit tail`.
- **Schema guard.** The schema read runs read-only, under the timeout and row
  cap, with no per-table `COUNT(*)`.

## MCP server

`querywise mcp` serves one database to AI agents over MCP on stdio. It has three
tools: `list_tables`, `describe_table` and `query`. It is always read-only;
nothing turns writes on. Every call goes through the same checks as the TUI:
read-only policy, masking, caps, timeout and audit log. The audit log is on by
default for the server.

Add it to Claude Code:

```bash
claude mcp add --transport stdio mydb -- querywise mcp --file ./data.db
```

Add it to Claude Desktop (or any client that reads a JSON config) with an
absolute path to the database. If the client cannot find `querywise` (Claude
Desktop may not see `~/.cargo/bin` on its PATH), use the full path to the
binary as `command`:

```json
{
  "mcpServers": {
    "mydb": {
      "command": "querywise",
      "args": ["mcp", "--file", "/path/to/data.db"]
    }
  }
}
```

For PostgreSQL or MySQL, use `--url`, or set `QUERYWISE_URL` so the password
stays out of the process list. This is part 1 of #31. There is no `explain`
tool and no HTTP transport yet.

## Upgrade note

A config.toml with a key QueryWise does not know is now refused, with a
message that names the key. Older builds ignored such keys. A config file that
cannot be read or parsed is also an error now.

## Known limits

- Masking is tested against SQLite only. On PostgreSQL and MySQL it follows
  the same rules but has not been run against live servers. The MCP server's
  PostgreSQL timeout and cancel handling has not been run against a live
  server either.
- The schema read lists tables and views only. Materialized views, foreign
  tables, attached SQLite databases and temp tables are not listed. Row counts
  are planner estimates. A very short `statement_timeout_secs` can stop the
  schema from loading.
- Timed-out queries are not sent to the AI auto-fix.
- `hash` and `partial` masking apply only to a plain copy of one masked
  column; computed values are redacted.

## Install

Download the file for your platform from the assets below:

- `querywise_v0.1.0_x86_64-unknown-linux-gnu.tar.gz` (Linux x86_64)
- `querywise_v0.1.0_aarch64-apple-darwin.tar.gz` (macOS, Apple silicon)
- `querywise_v0.1.0_x86_64-apple-darwin.tar.gz` (macOS, Intel)
- `querywise_v0.1.0_x86_64-pc-windows-msvc.zip` (Windows x86_64)

There is no Linux arm64 build, and the files have no checksums or signatures
yet. Or install from source (needs Rust 1.88 or newer):

```bash
cargo install --locked --git https://github.com/rohitgollarahalli/querywise --tag v0.1.0
```

See the [README](https://github.com/rohitgollarahalli/querywise#readme) for usage.
