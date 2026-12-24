# Security policy

## Reporting a vulnerability

Please report security problems privately. Do not open a public issue.

Use GitHub private vulnerability reporting: go to the repository's **Security** tab and choose **Report a vulnerability**.

This is a one-maintainer project, so replies are best effort; we aim for a first reply within a week. Once a fix is released, we credit the reporter in the release notes (tell us if you would rather stay anonymous).

## What counts

- A way to get a write, file access or other side effect through read-only mode.
- `querywise mcp`: a way to make the MCP server write (a flag, config key, tool argument or SQL that gets past the read-only layer), to show a masked value or switch masks off, to run a call without its `started` audit line while auditing is on, a call refused or cancelled with no audit line while auditing is on (`busy`, `cancelled`, `invalid` for an unknown tool or bad arguments, `blocked`; protocol messages such as `initialize` and `tools/list` are not audited), a running call that leaves no closing line when the client cancels it or closes stdin (a closing `cancelled` line that cannot be written goes to stderr only, and a kill or SIGTERM mid-call leaves the `started` line alone: neither is claimed), to write a client-chosen name as the audit `who`, or to get the connection URL or password into a tool reply. What it does not claim: an agent reads whatever the database role can read and the masks do not cover; text the agent reads can steer it; with `mask_filters = "allow"` masked values can be probed; a cancelled or timed-out MySQL query may keep running on the server (SQLite queries are interrupted, and the four-call cap waits at most 10 s for an interrupted statement to stop, so it counts only statements SQLite can interrupt within that time; PostgreSQL has a server-side timeout, untested live); the policy check and mask analysis are synchronous work bounded by the 64 KiB SQL limit, not by the timeout.
- A query or schema read that runs without a `started` line (or a refusal without a line) while `audit = true`, a way to write through a symbolic link at the log path, or an audit line that contains result values.
- Scope of the audit guarantee: every query through a `Gate` with auditing on. Anyone embedding the library who builds `Gate::new(db, None)` gets no audit log; that is the embedder's choice, not a bug. The log path is checked for a symbolic link at the file itself only: a symlinked parent directory is followed and hard links are not detected (known limits). A config file that exists but cannot be read or parsed stops all queries instead of falling back to defaults, so a broken file cannot turn auditing off.
- A way to see a value of a masked column (`[[mask]]` in config.toml) in a result, an error message, the schema sent to the AI or the audit log, without the user pressing Ctrl+U in the TUI. This includes a query shape the masking analysis lets through as clear that can show a masked value.
- With the default `mask_filters = "refuse"` and safe mode on: a query that runs and whose row count, row order, clear output or success/failure depends on the value of a masked column in a way the README does not list as allowed. The rule is that a masked column may only be a plain select-list item or one side of an equality join between two masked columns; a query that uses one in any other way and is not refused is a bug.
- What masking does not cover (known limits, not vulnerabilities): everything that `mask_filters = "allow"` lets through; the equality join between two masked columns, which shows which rows share a value and can be made to fail only when a pair exists; a function QueryWise does not know that reads a masked column by itself and fails on some values; a user-defined function that has the name of a built-in and is found before it when called without a schema (PostgreSQL `search_path`, a SQLite application-defined function), which is taken for the built-in; NULL and the text `NULL` in a masked column, which are masked alike (under `hash` all of them share one hash, and that hash can be found with an outer join that matches nothing, so which rows are NULL is visible under `hash`; under `partial` they look like any short value); schema-level numbers that follow from a masked key, such as MySQL's `AUTO_INCREMENT` (the next id) in `information_schema.tables` and `SHOW CREATE TABLE`, and the text of views and CHECK constraints; `hash` on a column with few distinct values; timing; functions or relations the user marked trusted; a column the database fills from a masked column by other means than a generated column, a view (unknown, so masked), or a SQLite FTS/rtree table and its shadow tables (masked with the column): a trigger, a copy made by the application, a materialised summary. Such a column is a plain column unless a rule names it. A SQLite virtual table of a module other than fts3, fts4, fts5 and rtree is masked whole while any rule is configured, since QueryWise cannot tell what it reads; PostgreSQL system columns (`ctid`, `xmin`, ...), which are not in the schema QueryWise reads and hold no user data; safe mode off (`--allow-writes`, Ctrl+S), where a statement can copy a masked column into a table no rule covers and statements that are not queries are not checked; a `[[mask]]` rule that matches nothing in the connected database (QueryWise warns, it does not refuse); and a user who has direct access to the database. PostgreSQL and MySQL have not been run against live servers. A read-only role without access to the column is the real boundary.
- Later, once those features exist: a way around limits.

## What does not count

- Anything a read-only database role already prevents. If you run with `--allow-writes`, QueryWise lets writes through by design, and the database role is the guard.

## Known dependency advisories

The advisories CI check blocks on any new advisory. Three known ones are accepted for now. The reasons are in `deny.toml`, and all three are tracked in #47:

- `RUSTSEC-2023-0071`: a timing side channel in the `rsa` crate (version 0.9, no fixed 0.9.x). sqlx's MySQL login only uses it to encrypt the password with the server's public key, so the risk is low.
- `RUSTSEC-2026-0459`: a bug in the SQLite library bundled through sqlx can leak process memory when it opens a crafted database file together with its `-wal` file. This is a real path for a database client, so only open SQLite files you trust with querywise. sqlx 0.9.1 fixes it, but it needs Rust 1.94 and our minimum is 1.88.
- `RUSTSEC-2026-0543`: `chrono` is unmaintained, with no safe upgrade. It is a direct dependency, and a replacement is tracked in #47.

## Supported versions

Only the latest release gets security fixes.
