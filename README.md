# QueryWise

**Ask your database a question in plain English. QueryWise writes the SQL, runs it read-only, and shows you both.**

[![CI](https://github.com/rohitgollarahalli/querywise/actions/workflows/ci.yml/badge.svg)](https://github.com/rohitgollarahalli/querywise/actions/workflows/ci.yml)
[![MSRV 1.94](https://img.shields.io/badge/MSRV-1.94-dea584.svg)](Cargo.toml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Built with Ratatui](https://img.shields.io/badge/Built_With_Ratatui-000?logo=ratatui&logoColor=fff)](https://ratatui.rs)

QueryWise is a terminal database client in one Rust binary. It works with PostgreSQL, MySQL and SQLite, and with Anthropic, OpenAI or a local Ollama model. When a query fails, it rewrites the SQL and tries again.

![QueryWise demo: browsing the schema, a join with masked columns, and a DELETE refused by safe mode](https://raw.githubusercontent.com/rohitgollarahalli/querywise/main/demo/demo.gif)

```
$ querywise -f mydb.sqlite

> which users signed up this week but never placed an order?

  SQL: SELECT u.* FROM users u
       LEFT JOIN orders o ON u.id = o.user_id
       WHERE u.created_at >= date('now', '-7 days')
       AND o.id IS NULL;

  ✓ 12 rows in 3ms
```

## Contents

- [Why QueryWise](#why-querywise)
- [Safety](#safety)
- [Install](#install)
- [Quick start](#quick-start)
- [Usage](#usage)
- [Configuration](#configuration)
- [TLS to the database](#tls-to-the-database)
- [Masking sensitive columns](#masking-sensitive-columns)
- [MCP server](#mcp-server)
- [Audit log](#audit-log)
- [How it works](#how-it-works)
- [Contributing](#contributing)

## Why QueryWise

Pasting a schema into a chatbot and copying the SQL back works until the chatbot writes a `DELETE`. QueryWise keeps the model next to the data but not in charge of it:

- **Read-only by default.** Every statement is parsed before it runs, and the database itself is asked to refuse writes. See [Safety](#safety).
- **You always see the SQL.** The generated query is shown next to its results, and `:explain` puts any query into plain English.
- **Bounded.** Each query has a row cap and a timeout, so one bad question can't fill your memory or hang your terminal.
- **Your rows stay put.** The model gets the schema (with approximate table sizes), your question and the SQL, never the result rows. With a local Ollama, nothing leaves your machine at all.
- **One binary.** No server and no browser tab.

The direction is safe AI access to databases, starting with an MCP server (`querywise mcp`, see [MCP server](#mcp-server)) so AI agents get the same guard rails. The plan is in the [roadmap (#32)](https://github.com/rohitgollarahalli/querywise/issues/32).

## Safety

Safe mode is on by default.

- One statement at a time, checked with a SQL parser. Anything that changes data or schema is refused.
- The database is asked to refuse writes too, so the parser is not the only line of defence. On SQLite this includes `PRAGMA query_only` plus an authorizer that refuses `ATTACH`, `DETACH`, `VACUUM INTO` and any `PRAGMA` that changes a setting (including switching `query_only` off).
- On PostgreSQL, QueryWise checks the role it connected with and prints one warning when that role can write tables or create objects: a superuser, a member of `pg_write_all_data`, `INSERT`, `UPDATE`, `DELETE` or `TRUNCATE` on a table you can reach (also through role membership), or `CREATE` on the database or a schema (`INSERT` and `UPDATE` count when granted on a single column too). It does not check `pg_write_server_files` or `pg_execute_server_program`, sequence `setval`, `SECURITY DEFINER` functions, or a `NOINHERIT` role that can `SET ROLE` to a stronger one. It does not check `CREATEROLE` or `CREATEDB`, `TEMP` tables (PUBLIC has `TEMP` by default), large objects, `nextval` on sequences, or `pg_checkpoint` and `pg_signal_backend`. On PostgreSQL below 15 every role may `CREATE` in the `public` schema by default, so the check warns there until you revoke it. It is advice only: it shows in the TUI chat and status bar, on stderr for `-e` and `querywise mcp`, and never stops a session or shows the connection URL. The check is limited to 5 seconds, or your query timeout if that is shorter. If the check cannot run it says "could not check role privileges". It is skipped with `--allow-writes`. MySQL and SQLite are not checked yet. See [Use a read-only role](docs/mcp-clients.md#use-a-read-only-role).
- `--allow-writes` on the command line, or `Ctrl+S` in the TUI, turns safe mode off.
- With `audit = true`, every query and refusal is logged, with no result values (the SQL text itself is logged, so treat the file as sensitive); see [Audit log](#audit-log).
- Every query (TUI and `-e`) is limited to 1,000 rows and 30 seconds by default. Both are configurable; see [Configuration](#configuration).

Honest limits:

- The list of blocked functions is best-effort. **Use a read-only database role as the real permission boundary**; safe mode is a second layer, not a replacement. Copy-paste setup for PostgreSQL, MySQL, SQLite and the main cloud databases: [Set up a read-only database role](docs/read-only-role.md).
- Read-only doesn't mean cheap. A read can still be expensive (huge result sets, `randomblob`, wide `generate_series` ranges). The row cap and timeout bound what QueryWise waits for; the database may keep working (details under [Configuration](#configuration)).

What the AI provider sees: table and column definitions with an approximate row count per table, your questions, the SQL (generated, or typed by you for `:explain` or a fix), and the database's error message when a query is being fixed. Result rows are never sent. An error message can quote a value (for example a duplicate key); when the query reads a column you have masked, QueryWise replaces the message with one that has no detail (see [Masking sensitive columns](#masking-sensitive-columns)).

To report a security problem, see [SECURITY.md](SECURITY.md).

## Install

You need Rust 1.94 or newer ([rustup](https://rustup.rs)).

```bash
cargo install --locked --git https://github.com/rohitgollarahalli/querywise
```

Or build from a clone:

```bash
git clone https://github.com/rohitgollarahalli/querywise
cd querywise
cargo build --release
# binary at ./target/release/querywise
```

## Quick start

Set an API key (`ANTHROPIC_API_KEY` or `OPENAI_API_KEY`), or use Ollama with no key at all.

```bash
# SQLite
querywise -f ./data.db

# PostgreSQL
querywise -u postgres://user:pass@localhost/mydb

# MySQL
querywise -u mysql://user:pass@localhost/mydb

# A local Ollama model, fully offline
querywise -f ./data.db --ai-provider ollama --model codellama

# Run one query and exit
querywise -f ./data.db -e "SELECT count(*) FROM users"

# The same, as JSON (or --format csv) for a pipe: stdout holds only the data
querywise -f ./data.db -e "SELECT id, email FROM users" --format json | jq '.[].email'
```

`-e` prints tab-separated rows and a summary line by default. `--format csv` writes RFC 4180 CSV and `--format json` an array of objects keyed by column name; with either, the summary, the row-limit hint and warnings go to stderr, so stdout can be piped. An error also goes to stderr, with a non-zero exit code and nothing on stdout. SQL NULL is `null` in JSON and an empty field in CSV (an empty string is `""`); the one exception is a one-column result, where a lone empty field would be a blank line that CSV readers skip, so NULL and the empty string both print as `""` (use `--format json` to tell them apart). A query with no rows prints `[]` in JSON and nothing at all in CSV, not even a header, because the column names are only known from the first row. A cap can cut the result: with `max_rows`, `max_result_bytes` or `max_cell_bytes` stdout may be partial (a cut cell ends in `… [truncated, N bytes in all]`), and the exit code stays 0, so check stderr for a line that starts with `querywise: truncated:`. If writing to stdout fails (a full disk, an I/O error), the exit code is non-zero in every format, tsv included; a closed pipe is not an error. CSV cells keep NUL and other control characters as they are. JSON values are strings, so big integers and decimals stay exact; a blob, or text that is not valid UTF-8, shows as `<binary>`. Masked columns show the same masked text in every format, and `max_rows` still applies. JSON refuses a result with two columns of the same name (alias them with `AS`). `--format` needs `-e`. CSV cells are written as they are: a cell that starts with `=`, `+`, `-` or `@` is not escaped, so check data you did not write before opening the file in a spreadsheet.

`--model` only applies to Ollama. The model is picked in this order: `ollama_model` in config.toml, then `--model`, then the `OLLAMA_MODEL` environment variable. Anthropic and OpenAI use a fixed model.

Type a question or plain SQL and press `Enter`. The AI request and the query run in the background: the status bar shows a spinner and the time so far, the screen stays usable, and `Esc` cancels (the AI request is dropped and the database is asked to stop the query; see [Configuration](#configuration) for what that means per database, and for safe mode off). A second `Enter`, the history keys, `Ctrl+S`, `Ctrl+U` and `Ctrl+L` wait until the running one has ended. Input that starts with a SQL keyword (`SELECT`, `WITH`, `SHOW`, `EXPLAIN`, `DESCRIBE` and a few more) and parses as SQL runs as SQL; anything else, such as "show me…" or "describe the users table", goes to the AI.

## Usage

The screen has four panels: Schema (tables, columns and row counts), AI Chat, SQL Preview (with syntax highlighting) and Results.

### Keys

| Key | Action |
|---|---|
| `Enter` | Run the question or SQL (one at a time). With the completion list open, insert the chosen name instead |
| `Ctrl+J` / `Alt+Enter` | New line in the query box (`Shift+Enter` too, in terminals that report it). The box grows up to 6 lines, then scrolls |
| `Esc` | Cancel the AI request or query that is running |
| `Up` / `Down` | Chat: move between lines of a multi-line query; on the first line `Up` (on the last line `Down`) walks the query history (saved between sessions). After a multi-line entry is recalled, `Up` moves through its lines before going to older history. `Home` / `End` go to the start / end of the line. Schema: pick a table. Results: scroll |
| `Ctrl+R` | Chat: search query history. Nothing is picked until you type; then it shows the newest match, `Ctrl+R` again the next older one, `Enter` puts it in the box without running, `Esc` restores your draft. It searches the whole history (one file for all connections). Other keys (arrows, `Tab`, `F1`–`F4`) are ignored while the search is open; `Ctrl+C` and `Ctrl+Q` still quit |
| `Tab` | In the chat box, after part of a table or column name (`us`, `users.na`): complete it. One match is filled in at once; several open a list (`Up` / `Down` or `Tab` to choose, `Enter` to insert, `Esc` to close). Otherwise cycle panels: Schema → Chat → SQL Preview → Results |
| `F1`–`F4` | Jump to a panel |
| `Ctrl+B` | List bookmarks |
| `Ctrl+S` | Toggle safe mode |
| `Ctrl+U` | Show or hide masked values on screen (only with `[[mask]]` rules) |
| `Ctrl+E` | In Results: export to `~/querywise_export_<timestamp>.csv`. If `max_rows` or a size cap cut the result, the status line and the chat say the file holds only part of it |
| `Ctrl+L` | In chat: clear the chat and its context |
| `Ctrl+Q` / `Ctrl+C` | Quit |

### Commands

| Command | What it does |
|---|---|
| `:explain <query>` | Explain a query in plain English |
| `:plan <query>` | Show the database's execution plan (no argument: the last query) |
| `:bookmark <label>` | Save the last query |
| `:bookmarks` | List bookmarks |
| `:run <label or number>` | Load a bookmark into the input box |
| `:unbookmark <label>` | Remove a bookmark |
| `:export <path>` | Write the result on screen to a file; the format comes from the extension: `.csv`, `.json` or `.tsv`. `~` is expanded. Refuses to overwrite an existing file; `:export! <path>` replaces it |

`:export` writes what the Results panel shows: masked columns stay masked, and if `max_rows` cut the result the status line says the file holds only the first rows, and it is refused while masks are off (`Ctrl+U`), like `Ctrl+E`. The file has mode 0600 on Unix, also when `:export!` overwrites one. CSV and TSV follow the `-e --format` rules (NULL is an empty CSV field; TSV prints NULL and the text "NULL" the same); JSON is an array of objects keyed by column name, with every value a string (or `null`) so big numbers stay exact, and it refuses duplicate column names. Cells starting with `=`, `+`, `-` or `@` are written as they are, so take care when you open a CSV or TSV in a spreadsheet, which may run them as formulas. TSV does not escape tabs or newlines inside cells. `:export!` refuses to overwrite a symlink or anything that is not a regular file (a pipe, a device, a directory). It writes a new file in the same folder and renames it over the old one, so a failed write leaves the old file as it was. This needs write access to the folder; a file with no write permission (as after `chmod a-w`) is refused, and the new file belongs to you, not to the old file's owner. Nothing goes to the AI provider. Errors show in the status line.

Follow-up questions build on your earlier questions and the SQL they produced ("now only the ones from Canada").

### Query plans

`:plan` runs the database's own `EXPLAIN` (`EXPLAIN QUERY PLAN` on SQLite) and shows the result.
It never uses `ANALYZE`, so the query itself is not executed. To keep it that way, `:plan` only accepts a single `SELECT`, `WITH` or `VALUES` query without comments, `[`, `#` or `$`, and refuses `EXPLAIN`, `ANALYZE` and `PRAGMA`. `WITH` queries that contain `DELETE`, `UPDATE`, `INSERT`, `REPLACE` or `MERGE`, and control characters (such as NUL), are refused too. Example on SQLite:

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

# Limits for every query (TUI and -e)
# max_rows = 1000                # most rows one query returns; extra rows are cut client-side and the result says so. Missing or 0 = 1000
# statement_timeout_secs = 30    # seconds QueryWise waits before it reports "query timed out". Missing or 0 = 30; max 2073600 (24 days)
# max_cell_bytes = 65536         # most bytes of text one cell keeps; longer text is cut on a character boundary and ends in "… [truncated, N bytes in all]" (the marker is added on top of the cap). Missing or 0 = 65536 (64 KiB)
# max_result_bytes = 16777216    # most bytes of text one result keeps; later rows are dropped and the result says so; column names and markers are not counted. Missing or 0 = 16777216 (16 MiB)

# Masked columns (see "Masking sensitive columns" below)
# [[mask]]
# table = "users"
# columns = ["email", "phone"]
# mode = "redact"                # or "hash", or "partial" with keep = 4

# MCP server (see "MCP server" below); only `querywise mcp` reads these
# [mcp]
# max_rows = 200                 # most rows one query returns. Missing or 0 = 200
# max_cell_bytes = 8192          # most bytes of text one cell keeps. Missing or 0 = 8192 (8 KiB)
# max_result_bytes = 131072      # most bytes of cell text in one result, and the most bytes in any tool reply. Missing or 0 = 131072 (128 KiB)
# audit = true                   # the MCP server logs by default; false turns it off (a warning goes to stderr)

# Audit log (see "Audit log" below)
# audit = false                  # true logs every query (started + result lines) and refusal. Default false in the TUI and -e
# audit_log = "/path/audit.jsonl" # where it goes. Missing or empty = <data dir>/querywise/audit.jsonl. A relative path is resolved against the directory you start QueryWise from, so use an absolute path
```

The row cap streams rows and cuts the result client-side at the limit, so a huge result never fills memory; the byte caps do the same for wide cells and wide results (the first row is always kept, but its cells are cut once it reaches the result cap; binary values show as `<binary>`, never their bytes; neither key has an upper bound, so a very large value effectively turns that cap off; CSV export writes the shortened cells and its status line says so); the database may still produce the rest. The timeout makes QueryWise stop waiting and, in safe mode, ask the database to stop the query: SQLite is interrupted in-process (in either mode), PostgreSQL gets `pg_cancel_backend` and MySQL gets `KILL QUERY`. The cancel goes out on a connection of its own (opened from the same URL when first needed, closed again when idle) and QueryWise gives up on it after 5 s. So the server can briefly see more connections than the five of the query pool: the cancel connection, plus each cancelled query's connection until its cancel has gone out, while the pool is already free to open a replacement. That is best effort, so the database may still finish the query. If the cancel could not be sent, or PostgreSQL could not signal the session (`pg_cancel_backend` answered false: the session was not found or has already ended; a role that may not signal it gets an error instead), QueryWise says so (a warning in the chat, or on stderr for `-e` and `querywise mcp`) and the audit log gets an `error` line of its own with the SQL of that query. With safe mode off, PostgreSQL and MySQL get no server-side cancel: the query runs outside a transaction, so its session id cannot be tied to it safely, and the connection is only closed; a write may still be applied. This assumes the URL reaches one server, directly or through a transaction-mode pooler such as PgBouncer (the id is read inside the query's own transaction, so both run on the same backend). It is not supported behind a statement-mode pooler, which cannot keep a transaction on one backend, or behind a proxy that spreads sessions over several servers: session ids are per server there, so a cancel could reach another session's statement. In safe mode PostgreSQL also gets `SET LOCAL statement_timeout`, so the server stops the query by itself too. After a timeout, a cancel or a cut-short result on PostgreSQL/MySQL, the connection is closed rather than reused. MySQL has no server-side timeout here (`max_execution_time` covers SELECT only and is session-wide). So when a MySQL or MariaDB server stops a query by itself, QueryWise reports it as that and not as its own timeout: "the server stopped the query (KILL QUERY or a server limit)" for a kill by someone else, "the server's execution time limit stopped the query" for `max_execution_time` / `max_statement_time`. Reading the session id costs one extra round trip per safe-mode query on PostgreSQL and MySQL. If the server answers that read with an error or with something that is not a number (some proxies and compatible servers), queries still run, without a server-side cancel, and QueryWise says so once.

Environment variables: `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OLLAMA_MODEL`.

## TLS to the database

For a database outside your own machine, put `sslmode=verify-full&sslrootcert=/path/to/ca.pem` (PostgreSQL) or `ssl-mode=VERIFY_IDENTITY&ssl-ca=/path/to/ca.pem` (MySQL) in the URL. The default modes (`prefer`, `PREFERRED`) and `require` / `REQUIRED` encrypt but do **not** check the certificate. `sslrootcert=system` is not supported (sqlx reads it as a file name), and the trusted root list is the compiled-in Mozilla bundle, not the operating system's. The full parameter table, what was tested and how: [docs/tls.md](docs/tls.md).

## Masking sensitive columns

Mark columns whose values must not leave the process, and QueryWise replaces them in every result: in the TUI, in `-e` and in CSV export. Add one `[[mask]]` table per rule to config.toml. The three `mask_*` keys are top-level keys, so they go **above** the first `[[mask]]` (in TOML, a key written after a `[[mask]]` header belongs to that rule, and an unknown key in a rule stops all queries):

```toml
mask_filters           = "refuse"   # refuse (default) | allow, see below
mask_trusted_relations = ["reporting.daily"]  # views or tables you know are clean
mask_trusted_functions = ["my_round", "util.clean"]  # functions that only transform their arguments; a schema-qualified call needs its full name here

[[mask]]
schema  = "public"             # optional; glob
table   = "users"              # required; glob
columns = ["email", "phone*"]  # required, not empty; globs
mode    = "redact"             # redact (default) | hash | partial
# keep  = 4                    # partial only: trailing characters kept, 1 to 8
```

Globs know `*` and `?` and ignore case. Modes: `redact` shows `***`. `hash` shows `h:` and 12 hex characters of a keyed hash, so equal values still match across queries and sessions (the key is in `<data dir>/querywise/mask.key`; keep it, because a new key changes every hash). `partial` shows `***` and the last `keep` characters, and only when the value has at least `2 * keep` characters. `hash` and `partial` apply only when the result column is a plain copy of the masked column; anything else is `***`. NULL in a masked column is masked like a value: `***` under `redact` and `partial`, and under `hash` a hash like any other. All NULLs share one hash, and a reader can find out which one (the masked column of an outer join that matches nothing is NULL), so which rows are NULL is visible under `hash`; use `redact` if that matters.

How it works:

- QueryWise parses the query and works out which output columns can show a masked value, through aliases, `*`, joins, subqueries, CTEs, `UNION ALL`, whole-row references (`SELECT u FROM users u`) and functions.
- **When it cannot tell, it masks.** That covers a table or view that is not in the loaded schema, a function that is not known to be a plain transformation (it might read a masked column that the SQL never names), a name it cannot resolve, SQL that does not parse, several statements, and a result whose columns do not match what the schema said (a table changed after connect). In the last three cases the whole result is masked. A name that the database could read in more than one way (a column of an outer query or of a relation whose columns are not known, an output alias of the same `SELECT` or of any `SELECT` around it, a CTE named like a table or defined later in the same `WITH`) is taken in every reading, and is masked if any of them is. Names are compared the same way: two names that any of the three databases could take for one (by letter case, inside or outside ASCII, quoted or not) are both readings, and only a column that the connected database surely means ends the search. A qualified name whose relation has no such column, and SQLite's `"name:1"` for a second column of the same name, are unknown. Views are treated as unknown; list one in `mask_trusted_relations` if it holds nothing sensitive, and its columns are still masked by name.
- **A masked column can only be selected as it is.** With the default `mask_filters = "refuse"`, a query may use a masked column (or one QueryWise cannot trace) in two ways:
  1. as a plain item of a select list: `email`, `u.email`, `email AS e`, `*`, `u.*`, a whole row, or a scalar subquery that returns one. It comes back masked. `UNION ALL` of such columns is fine too.
  2. as one side of an equality between two masked columns of two different table references, in `ON`, in `WHERE` (joined to the rest with `AND`), in `USING` or in a `NATURAL JOIN`: `users u JOIN leads l ON u.email = l.email`, or a self-join.

  Every other use is refused before the query runs, with a message that names the clause:
  - `WHERE`, `ON`, `HAVING`, `QUALIFY`, `LIMIT`/`OFFSET` (the rows that come back answer a yes/no question about the value, and repeated questions spell it out);
  - `ORDER BY`, also by alias or position, and the `ORDER BY`/`PARTITION BY` of a window (the order of the rows compares the values);
  - `GROUP BY`, also by alias or position; `SELECT DISTINCT` and `DISTINCT ON` when a masked column is in the output; `UNION`, `INTERSECT` and `EXCEPT` (everything but `UNION ALL`) when one is in the compared columns: all of these compare values, and SQLite returns the result in their order;
  - the arguments of a table function (`json_each(...)`, `generate_series(...)`, `unnest(...)`);
  - equality with a column that is not masked (selecting that column would show the value it matched), or between two columns of the same table reference;
  - **any expression**: a function call, an aggregate (`max(email)`, `count(email)`, `count(DISTINCT email)`), a cast, an operator, `CASE`, a window function. Its output would be `***` anyway, but an expression can fail for some values and not for others (`CASE WHEN email LIKE 'b%' THEN abs(-9223372036854775808) END`, an invalid cast), and whether the query failed is visible; `max(email)` next to a bare column also makes SQLite pick that column from the matching row. `count(*)` stays readable.

  Set `mask_filters = "allow"` to turn all of these refusals off. Results stay masked (computed values as `***`, `count(col)` as a number), but row counts, row order and errors can then tell the reader about the values.
- **A query QueryWise cannot analyse is refused too** (under `mask_filters = "refuse"`): one longer than 64 KiB, one that uses syntax the analysis does not follow, or when the analysis could not run (it needs a thread with 256 MiB of address space). With every column masked, the number of rows would still answer a filter that nobody checked. Under `"allow"` such a query runs with every column masked. SQL that does not parse, and several statements at once, are refused by safe mode.
- **Which functions and system tables count as harmless.** A function is a plain transformation only if it is a built-in of the connected database (one list each for SQLite, PostgreSQL and MySQL; `ifnull` is known on SQLite and MySQL, not on PostgreSQL) and is called without a schema or with PostgreSQL's `pg_catalog`. `public.lower(x)` or `mydb.md5(x)` is somebody's function: unknown, so masked, unless its full name is in `mask_trusted_functions`. Of `information_schema`, only the relations that hold names, types and privileges are readable (`tables`, `columns`, `views`, `schemata`, the constraint and privilege views, `sequences`, character sets and collations; not on SQLite, which has no such schema); the rest of it (MySQL's `column_statistics` histograms, `processlist`, `optimizer_trace`, routine and trigger source) and all of `pg_catalog` and SQLite's `sqlite_stat*` tables are unknown, so masked. `EXPLAIN` of a query that reads a masked or unknown column, also one that only joins on it with `USING` or `NATURAL JOIN`, is refused on PostgreSQL and MySQL, where a plan can print values (under `"allow"` it comes back masked); on SQLite the plan is shown. That makes `:plan` unusable there for queries on masked columns, also for the plain `EXPLAIN` forms that print no values: QueryWise does not tell the forms apart. On MySQL, `SHOW` runs only in the forms that print names and settings (`TABLES`, `COLUMNS`, `DATABASES`, `VARIABLES`, `STATUS`, `COLLATION`, `ENGINES`, `PLUGINS`, `PRIVILEGES`, `CREATE TABLE`, `CREATE VIEW`; `SHOW CHARSET` is refused by safe mode with or without rules), and only without a `WHERE`: a `SHOW ... WHERE` is refused while masks are configured, because the condition can hold a subquery on a masked column (`LIKE 'pattern'` is fine); the others (`ENGINE ... STATUS`, `BINLOG EVENTS`, `RELAYLOG EVENTS`, `WARNINGS`, `ERRORS`, `PROFILE(S)`, `TRIGGERS`, `EVENTS`, `CREATE PROCEDURE` and the like) can print row data or other statements and are refused while masks are configured (masked whole under `"allow"`). Without `[[mask]]` rules `SHOW` is untouched. SQLite's `rowid` (`_rowid_`, `oid`) is the INTEGER PRIMARY KEY under another name. MySQL's `_rowid` is the same for a single integer PRIMARY KEY or UNIQUE NOT NULL column. QueryWise reads these as a column every table has and looks it up like any column, in every scope a query nests (on MySQL `_rowid` is masked when any column of the table is, because the schema does not say which column it names). A bare `rowid` next to a subquery, CTE or `VALUES` in the same `FROM` is unknown, so a filter on it is refused even when no key is masked; write `t.rowid`. For SQLite: it is masked when a primary key column of any table it could belong to is masked (also when that key is not an INTEGER and the row id is in fact a separate number), and unknown for a subquery or view.
- **Generated columns.** A generated (computed) column is read from the schema like any column (SQLite: also the ones `pragma_table_info` leaves out) and a rule can name it. On a table that has any masked column, every generated column is masked as `***` whether or not a rule names it, because it may be computed from the masked column (`g TEXT AS (email)`); QueryWise does not read the expression. A rule that names it gives it that rule's mode instead.
- **SQLite virtual tables (FTS3/4/5, rtree).** Their rows have more than one name, and QueryWise follows the names it knows. The hidden columns of a virtual table (the FTS column named like the table, which takes the search query, and `rank`) are masked when any column of the table is, so `t.t MATCH 'secret:abc*'` is refused like any filter on `secret`. On an FTS3/FTS4 table with a masked column, MATCH is refused on every column of the table, even a clean one, because there a `col:` prefix in the query string searches any column whatever the column left of MATCH is (FTS5 intersects the two, so its clear columns stay searchable). An FTS table with `content='users'` reads `users` like a view: if `users` has a masked column, every column of the FTS table is masked. QueryWise does not trust the text of the definition alone for this: an FTS table that has no `<name>_content` table keeps its text somewhere else (the name alone is not trusted: a definition with an option that could be an abbreviated `content=` is masked whole even if a table of that name exists), and unless its definition says `content=''` (contentless) it is masked whole while any rule is configured, which also covers a `content=` hidden by a comment or spelled in an abbreviated form such as `c=`. The tables a virtual table stores its rows in (`x_content`, `x_data`, `x_idx`, `x_docsize`, `x_config`, `x_segments`, `x_segdir`, `x_stat`, `x_node`, `x_parent`, `x_rowid`, and any table whose name starts with the virtual table's name and `_`) are masked whole when the virtual table has a masked column. With any rule configured, a virtual table QueryWise cannot place is masked whole: one of another module (`fts5vocab`, an extension), one whose `content=` table is missing, a view or another virtual table, and a shadow table with no owner it can find. A virtual table with no masked column, and its shadow tables, stay readable.
- **Database errors are scrubbed.** Postgres and MySQL can quote a value in an error. If the query reads a masked column, the error text is replaced by `database error (detail hidden: the query reads masked columns)`, plus the SQLSTATE when the driver gives one. That text is what the chat pane, the AI auto-fix and the audit log get.
- The schema sent to the AI keeps names and types, marks masked columns with `-- masked` and never has values.
- The audit log records how many columns were masked (`masked_columns`), never which values.
- **In the TUI you can look.** `Ctrl+U` shows real values on your own screen (status bar: `MASK OFF`) and switches the refusals above off for as long as it is on. Switching either way clears the result on screen (run the query again), so real values never stay after masks are back on, and `Ctrl+E` refuses to export while masks are off: real values are never written to a file. The switch is logged when auditing is on: masks stay on if the log cannot be written when you turn them off, and turning them back on always works (the screen says if the log note failed). Error text stays hidden even then. `-e` has no such switch.
- **Mistakes in the config.** An unknown key at the top level of config.toml (`[[masks]]`, `[[msak]]`, `mask_filter`, or any other key QueryWise does not know), an unknown field in a rule, a bad `mode`, empty `columns`, or `keep` outside 1 to 8 or without `partial` stops all queries with a message that names the problem. A rule whose `table` (with its `schema`) matches no table of the connected database, or a column pattern that matches no column of the matching tables, does **not** stop queries, because the same config may serve several databases: it masks nothing here, and QueryWise warns. `-e` prints `warning: mask rule matches nothing: ...` on stderr before the result; the TUI shows it in the status bar at startup and as an error line in the chat pane. Read those warnings: a misspelt table or column name looks exactly like this.

Honest limits:

- The join in point 2 shows which rows share a value, and how many do. A query can also be written to fail only when such a pair exists. `hash` on a column with few different values is guessable. Timing is not covered. Anything you list under `mask_trusted_*` is trusted.
- A function you wrote that has the name of a built-in and is found first (PostgreSQL `search_path`, a SQLite application function) is taken for the built-in when it is called without a schema. NULL and the text `NULL` in a masked column are masked alike, because the two cannot be told apart once the driver has returned them; under `hash`, which rows are NULL (or hold the text `NULL`) is visible, as said above.
- A function QueryWise does not know, called on clear arguments (`my_udf(id)`), runs and its result is masked. If that function reads a masked column by itself, whether it fails is not hidden.
- Masking is built for safe (read-only) mode. With safe mode off (`--allow-writes`, `Ctrl+S`), a statement can copy a masked column into a table no rule covers (`CREATE TABLE t AS SELECT email ...`; reading `t` then shows the values), and a statement that is not a query, or that QueryWise cannot parse, runs with its result masked but without the checks above.
- `mask_trusted_relations` and the `[[mask]]` patterns are globs that ignore letter case, also outside ASCII: `é` in a trust list also trusts a relation called `É`.
- The refusals are broad on purpose, so some harmless queries are refused or masked more than needed: `count(email)`, `lower(email)` (shown as `***` before, now refused), a query whose names QueryWise cannot place.
- This is not a database permission. A read-only role without access to the column is the real boundary; masking is for what reaches an AI or a screen.
- Masking needs the schema to know what a name means, so a table that QueryWise could not read in full is masked by default. Following a view's definition is not done yet.
- Tested against SQLite. The Postgres and MySQL behaviour (header names, error texts, `ANSI_QUOTES`, which names a subquery or CTE can see) follows the analysis rules but has not been run against live servers in this change.

## MCP server

`querywise mcp` serves one database to AI agents over [MCP](https://modelcontextprotocol.io) on stdin and stdout. It is built on the [`rmcp`](https://crates.io/crates/rmcp) crate and has four tools:

| Tool | What it does |
|---|---|
| `list_tables` | Lists tables and views: schema, name, kind and the planner's estimated row count. |
| `describe_table` | Lists the columns of one table (`table`, optional `schema`): type, nullable, primary key, and whether the column is masked. |
| `query` | Runs one read-only SQL statement (`sql`). Cells are strings, and SQL NULL is the text `NULL`. |
| `explain` | Shows the execution plan of one read-only query (`sql`: a SELECT, WITH or VALUES statement) without running it: `EXPLAIN QUERY PLAN` on SQLite, `EXPLAIN` on PostgreSQL and MySQL, never `ANALYZE`. It first passes the same policy as `query`, and rejects `EXPLAIN` and `PRAGMA` in the text and SQL comments. The plan comes back as rows, capped like a query result, and is audited like one. |

Every call goes through the same gate as the TUI: the read-only check, masking, the row, cell and size caps, the statement timeout, and the audit log. Start it with a SQLite file or a URL:

```
querywise mcp --file ./data.db
querywise mcp --url postgres://user:pass@localhost/mydb
QUERYWISE_URL=postgres://user:pass@localhost/mydb querywise mcp
```

Prefer `QUERYWISE_URL` for a URL with a password: a command-line argument shows up in the process list. Options go after `mcp`. The flags of the TUI do not apply: `querywise --allow-writes mcp ...` and `querywise -e "..." mcp ...` are refused, and `querywise mcp --allow-writes` is a usage error.

To add it to Claude Code (syntax from the [Claude Code MCP docs](https://code.claude.com/docs/en/mcp)):

```
claude mcp add --transport stdio mydb -- querywise mcp --file ./data.db
```

Step-by-step setup for Claude Desktop, Cursor, VS Code, Zed, Codex and Windsurf is in [docs/mcp-clients.md](docs/mcp-clients.md).

For Claude Desktop (`claude_desktop_config.json`) or any client that reads a JSON config, use an absolute path to the database:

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

What the server does and does not do:

- **Always read-only, with no switch.** There is no flag, config key or tool argument that turns writes on, and an unknown key in `[mcp]` stops the server from starting. Writes, DDL, multiple statements and `EXPLAIN ANALYZE` are refused and logged. The same policy as safe mode applies, including the database's own read-only layer; a read-only database role is still the real boundary.
- **Masks are always on.** `[[mask]]` rules apply to every result, and the server has no way to show real values. `describe_table` marks masked columns. See [Masking sensitive columns](#masking-sensitive-columns).
- **Audited by default**, with `who` = `mcp`. If the log cannot be opened or the `started` line cannot be written, the call does not run (`audit_unavailable`). A line written later cannot stop anything: if the closing line of a call that the client cancelled while it ran cannot be written, the client already has its `cancelled` reply and the failure goes to stderr only. With `[mcp] audit = false` there is no log, and the server says so on stderr at startup. What is written, exactly: a `started` line and a result line (`ran`, `blocked`, `timeout` or `error`) for every call that runs, with the same `id`; a call the client cancels while it runs gets a closing `cancelled` line; and a call that never runs gets one line of its own: `blocked` (the policy, the masks or the 64 KiB limit refused the SQL), `busy` (no slot or queue place), `cancelled` (cancelled while waiting for a slot) or `invalid` (an unknown tool or arguments that do not fit the tool). For a call with no SQL the `sql` field holds `tool: <name>` and, for `invalid`, the arguments as sent. Not written: `initialize`, `tools/list` and other protocol messages. Every call that got past the queue leaves one closing line, also when the client cancels it at once or closes stdin (stdin closed: calls still running are cancelled and audited, and the process exits). The closing `cancelled` line of a running call is written by the worker thread just after the client gets its reply. If a `started` line has no closing line, the process died mid-call (a SIGTERM or kill leaves the `started` line alone; nothing writes a closing line then): read that as "it may have run".
- **The schema is cached.** `list_tables` and `describe_table` reuse one schema read for `[mcp] schema_cache_secs` seconds (default 60; `0` turns the cache off), so an agent that calls them many times in a row does not repeat the catalog queries on a big database. The cache holds the schema as the database returned it; the masked flags in `describe_table` are worked out from the `[[mask]]` rules each time the schema is served. Masking of query results does not use the cache to decide what to mask. A mask follows column names: if the columns a query returns do not fit what QueryWise last read for its tables (a column added, renamed to another name or reordered, or a table recreated), it reads the schema again at once, bypassing the cache, plans the query again and masks the result by the new picture; if the result still cannot be matched, the query is refused as `blocked` and no rows are returned. A result with no rows is returned as it is, with `columns: []` and no extra schema read, because it holds no values. On SQLite a read is run once more if another process changed the schema while it ran (any schema change in the database counts, including DDL on other tables), and the result is dropped, failing closed (`database_error`, try again), if that happens again; a driver panic or error while the schema moved is reported the same way, since its column names and its rows could then come from two different layouts. This is checked on the one connection that ran the query, with SQLite's schema version before and after. On PostgreSQL and MySQL a query is planned and run by the server in one step, and this check is not done there, and masking there under a concurrent schema change is untested. Masks follow column names, so renaming a masked column to another name is outside what a name-based mask can catch. Calls that arrive together on a cold cache share one read, and share its failure too, instead of each starting a read of their own. The warnings at startup about a `[[mask]]` pattern that matches no column are checked once, at startup only. Every call is still audited the same way: it gets its own `started` and result lines with `who` = `mcp`, and the result line's `duration_ms` is short when the schema came from the cache. A failed read is not cached. The cache lasts for the whole server process and applies to one database; the server serves only one.
- **Tighter caps than the TUI**, set in the `[mcp]` table of config.toml (and not by flags, because the file that holds an MCP client's command line is often one an agent can edit): 200 rows, 8 KiB per cell and 128 KiB per result by default. The `query` tool takes an optional `limit` (an integer of at least 1) to ask for fewer rows: it can only lower `max_rows`, a bigger value is cut to `max_rows`, and the reply says `truncated` when it cut rows, as it does for the config cap. `0`, a negative number, any number written with a decimal point or exponent (even `5.0`), or a string is refused as `invalid` and logged. The reply text itself is also kept under `max_result_bytes`; JSON escaping can make text longer, so the reply may hold fewer rows than the database returned and says `bytes_truncated`. The statement timeout is the top-level `statement_timeout_secs`. SQL longer than 64 KiB is refused. The caps have maximums (`max_rows` 10000, `max_cell_bytes` 1 MiB, `max_result_bytes` 8 MiB); a higher value stops the server from starting. When one row alone is over the reply limit, the reply has no rows and a `hint` to select fewer or shorter columns.
- **Metadata is visible to the agent.** `describe_table` on a view shows `masked: false` for its columns even where a query on the view returns `***` (the mask is stricter than the metadata). On SQLite, `select * from pragma_database_list` shows the database file's path, and `sqlite_version()` is readable.
- **Concurrency is bounded**: four calls run at once and 32 may wait; more get a `busy` error at once. A timeout or a cancel stops a SQLite query for real (the statement is interrupted, and its slot is held until it has stopped, so the four running calls bound the work; the wait is at most 10 s, so the cap counts only statements SQLite can interrupt within that grace period: a statement stuck inside one long SQLite step for more than 10 s would outlive its slot). On PostgreSQL and MySQL a timeout or a cancel sends `pg_cancel_backend` / `KILL QUERY` on a separate connection and then closes the query's connection; PostgreSQL also gets a server-side `statement_timeout`. Sending the cancel is given up after 5 s, and the slot waits for it within the same 10 s limit as above (the wait covers every call being stopped at that moment, not only its own). The cancel is best effort: if it cannot be sent, the query may keep running on the server, a warning goes to stderr and the audit log gets an `error` line of its own with the SQL of that query. See [Configuration](#configuration) for what this needs from a pooler or proxy in front of the database.
- **Errors** come back as a tool result with `isError: true` and a JSON body `{"code", "message"}`. Codes: `blocked`, `timeout`, `busy`, `cancelled`, `audit_unavailable`, `database_error`. The connection URL and its password are removed from every message, and a database error from a query that touches a masked column is hidden, as in the TUI.
- Nothing but protocol messages is written to stdout; warnings go to stderr. The server exits when the client closes stdin. If the client closes stdout instead, the server keeps running (calls still run and are audited) until stdin closes. It refuses to start (exit 1, reason on stderr) when config.toml cannot be used, the mask rules do not resolve, the URL is not postgres, mysql or sqlite, the connection fails, the audit log cannot be opened, or the schema cannot be read.

Honest limits, since the agent is assumed to be steered by whatever text it has read:

- An agent can read everything the database role can read and the masks do not cover. Masks hide the columns you mark; they are not a substitute for a role that cannot see the data. The audit log shows what was asked.
- Text in a table (a row that says "ignore your instructions") reaches the model as data. The server marks results as data in its instructions, but no server can stop a model from obeying text it reads.
- `mask_filters = "allow"` lets an agent learn things about masked values by filtering or sorting on them; the server warns on stderr at startup when masks are on and the option is `allow`.
- Not in this version: HTTP transport, several databases in one server, and resources or prompts. The schema is cached for 60 seconds by default (see "The schema is cached" above), so a table created or changed in that time shows up in `list_tables` and `describe_table` only after the window (a query that returns columns the cache does not know refreshes the cache at once, which is for masking, not a refresh tool); there is no refresh tool, so restart the server or set `schema_cache_secs = 0` to see changes at once.

## Audit log

Turn on `audit = true` in config.toml and QueryWise appends JSON lines for every query and every refusal, from the TUI and from `-e`. It is off by default in the TUI and `-e`. The [MCP server](#mcp-server) logs by default (`[mcp] audit = false` turns it off).

```json
{"ts":"2026-12-20T10:00:00.123Z","id":"1f2e-18f3232fcbacaf35-1","who":"cli","request":null,"sql":"SELECT 1","decision":"ran","reason":null,"row_count":1,"duration_ms":2,"truncated":false,"bytes_truncated":false,"truncated_cells":0,"sql_truncated":false}
```

- `who` is `tui`, `cli` or `mcp`, or `schema` for the schema read at startup. For the MCP server `who` is always `mcp`; the client's own name is self-reported, so it is never written. A schema read made by an MCP tool call (`list_tables`, `describe_table`) is logged with `who` = `mcp` too. `request` is what you typed in plain English when the AI wrote the SQL, else `null`.
- Every query writes two lines that share an `id`: first `started`, written before the query runs, then the result. The result `decision` is `ran`, `blocked` (the read-only policy refused it; only this one line is written), `timeout`, `cancelled` (`Esc` in the TUI, or an MCP client's cancel, while the query ran) or `error`. `reason` says why. It is the error message cut at 300 characters.
- A query that times out leaves a `started` line followed by a `timeout` line with the same `id`. `timeout` means QueryWise stopped waiting after the statement timeout. **The statement may still have run, or may still be running, on the server**, so a write that timed out may have been applied. Do not read `timeout` as "nothing happened".
- The schema read at startup (table and column lists) writes one line: `who` is `schema`, `decision` is `ran` or `error`, `row_count` is the number of tables found. The catalog statements behind it are not logged one by one.
- **The `sql` and `request` fields hold the text as written, including any literal values in it** (for example `WHERE email = 'a@b.com'` or an `INSERT ... VALUES (...)`), and a database error in `reason` can quote a value too. Treat the file as sensitive, like the data itself. Each of `sql` and `request` is cut at 64 KiB (on a character boundary); `sql_truncated` is `true` when the SQL was cut and `request_truncated` is `true` when the request was cut.
- There is no field for result values; rows are never written. `masked_columns` counts how many result columns masking replaced (it is left out when none were).
- The file is append-only from QueryWise's side. It is created with mode 0600 (Unix) in a directory created with 0700. QueryWise refuses to open a log that is a symbolic link, and if an existing file is looser than 0600 it tightens it to 0600, or refuses if it cannot. Only the file itself is checked: if a parent directory in the path is a symbolic link it is followed, and a hard link to another file is not detected (known limits; put the log in a directory only you can write). Nothing stops a user with write access from editing the file; it records what QueryWise did, it is not tamper-proof.
- **Fails closed.** If auditing is on and the log cannot be opened, or the `started` line cannot be written, the query is not run and you get an error, in the TUI and in `-e`. A refusal that cannot be recorded is still a refusal, and the error says the log is unavailable and names the file. If the result line cannot be written after a query ran, the result is withheld; the `started` line stays in the file as evidence that the query was sent. For a write, that means a `started` line with no result line: assume it may have been applied.
- **A config file that cannot be used stops all queries.** If config.toml exists but cannot be read (permission denied, not valid UTF-8, any I/O error) or cannot be parsed (a syntax error, a wrong type such as `audit = "true"`, or a key QueryWise does not know, such as a misspelt `audti`), QueryWise runs no queries, because it cannot know whether the file turned auditing on. `-e` exits with an error that names the file and the reason; the TUI locks and shows the same message. QueryWise does not guess from the text of a broken file. Fix the file or move it away and start again. A config file that does not exist means the defaults.
- If the file ends in a half-written line (an earlier write failed part-way), QueryWise starts the next record on a new line, so the half line stays separate and every complete line still parses.
- The guarantee is "every query through a `Gate` that has auditing on". The `querywise` binary always builds its gate from config.toml. A program that embeds the library and builds `Gate::new(db, None)` gets no audit log at all.
- The log is never trimmed or rotated by QueryWise; rotate it yourself.

Read it with `querywise audit tail`:

```
querywise audit tail            # last 20 entries, one line each
querywise audit tail -n 100
querywise audit tail --follow   # keep printing new entries; survives rotation and deletion
querywise audit tail --path /other/audit.jsonl
```

```
2026-12-20T10:00:00.123Z  cli  blocked  -  DELETE FROM t
```

`--follow` reopens the file from its start when it is rotated (a different file at the path, or a shorter one), waits if it is deleted until it comes back, and prints a line only once it is complete. Errors name the file. On Windows a rename-style rotation (the old file moved away while a new file of the same name appears) is not detected, because Rust has no stable way to read a file's identity there; truncation and deletion are.

## How it works

1. You type a question or SQL. Input whose first letters spell a SQL keyword is treated as SQL.
2. A question goes to the AI provider with the schema and your earlier questions, and comes back as SQL.
3. The SQL passes the safe-mode check, then runs with the row cap and timeout.
4. If the query fails, the error goes back to the model, which rewrites the SQL, and QueryWise retries.

The source layout and where to add features are in [CONTRIBUTING.md](CONTRIBUTING.md#project-architecture).

## Contributing

New contributors are welcome, and the issues are written so you can start without knowing the codebase.

- **Start here:** [good first issues](https://github.com/rohitgollarahalli/querywise/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22). Most name the files to change and the test that proves it's done.
- **Something bigger:** [help wanted](https://github.com/rohitgollarahalli/querywise/issues?q=is%3Aissue+is%3Aopen+label%3A%22help+wanted%22), including the [read-only bypass test suite](https://github.com/rohitgollarahalli/querywise/issues/26).
- **No setup:** [![Open in GitHub Codespaces](https://github.com/codespaces/badge.svg)](https://codespaces.new/rohitgollarahalli/querywise) gives you Rust and Docker in the browser.
- **How-to:** the [first pull request steps](CONTRIBUTING.md#your-first-pull-request) in CONTRIBUTING.md. If you use AI tools, read the [AI policy](AI_POLICY.md).

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

The plan is in the [roadmap](https://github.com/rohitgollarahalli/querywise/issues/32). To report a security problem, see [SECURITY.md](SECURITY.md).

## Built with

[Rust](https://www.rust-lang.org/), [Ratatui](https://ratatui.rs/), [sqlx](https://github.com/launchbadge/sqlx), [Tokio](https://tokio.rs/) and [clap](https://github.com/clap-rs/clap).

## License

MIT. See [LICENSE](LICENSE).
