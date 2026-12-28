# Contributing to QueryWise

Thank you for considering contributing to QueryWise. Whether you are fixing a typo, adding a test, or building a major feature, every contribution matters and is appreciated.

This guide will get you from zero to your first merged PR.

## Table of Contents

- [Your first pull request](#your-first-pull-request)
- [Finding something to work on](#finding-something-to-work-on)
- [Development setup](#development-setup)
- [Project architecture](#project-architecture)
- [Making changes](#making-changes)
- [Code standards](#code-standards)
- [Commit conventions](#commit-conventions)
- [Pull request process](#pull-request-process)
- [AI-assisted contributions](#ai-assisted-contributions)
- [Getting help](#getting-help)

## Your first pull request

The short path. Everything below this section is detail you can read when you need it.

1. **Pick an issue.** Start with a [`good first issue`](https://github.com/rohitgollarahalli/querywise/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22). Most of them name the files to change and the test that shows it's done. Skip anything labeled `maintainer-led`: the design for those isn't settled yet.
2. **Say you're on it.** Comment on the issue. The maintainer will assign it to you so two people don't do the same work. Please take one issue at a time (see [Etiquette](#etiquette)). If you get stuck or run out of time, say so in the issue. That's fine.
3. **Get a working setup.** Either:
   - click **Code → Codespaces → Create codespace** on GitHub. You get Rust, clippy, rustfmt and Docker in the browser, with nothing to install; or
   - install Rust 1.94 or later with [rustup](https://rustup.rs/), then `git clone` your fork and `cargo build`.

   SQLite needs no setup. If your change touches PostgreSQL or MySQL, `docker compose up -d --wait` starts both (see [Run the test suite](#run-the-test-suite)).
4. **Run the checks** before you push:
   ```bash
   cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
   ```
5. **Open the pull request** with `Fixes #<issue number>` in the description. If this is your first pull request to the project, CI may wait for the maintainer to approve the run. That's a GitHub safety rule, not a problem with your change.

## Finding something to work on

The best place to start is the [Issues](https://github.com/rohitgollarahalli/querywise/issues) page.

**New to the project?** Look for issues labeled [`good first issue`](https://github.com/rohitgollarahalli/querywise/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22). These are scoped, well-specified, and include pointers to the exact files you will need to change.

**Looking for something more challenging?** Issues labeled [`help wanted`](https://github.com/rohitgollarahalli/querywise/issues?q=is%3Aissue+is%3Aopen+label%3A%22help+wanted%22) are larger features where design input is welcome.

**Have your own idea?** Open an issue first. Describe the problem you want to solve and how you plan to approach it. This avoids duplicated effort and gives the maintainer a chance to provide direction before you write code.

**No issue needed for:**
- Fixing typos or broken links
- Improving documentation
- Adding or improving tests

### Etiquette

- **One issue at a time.** Have one assigned issue at a time. Ask for the next once your PR for it is merged, or drop it with a comment so it can be reassigned. If two issues are linked, ask in the issue and we can assign both.
- **Move on from starters.** `good first issue` is a good way to learn the codebase. After one or two, try a `help wanted` issue and leave the starters for newcomers.
- **Search first.** Someone may have already reported it or be working on it.
- **Talk before big changes.** New features, dependencies and design changes start as an issue.
- **React instead of "+1".** A 👍 says the same thing without pinging everyone.
- **Be patient.** A polite nudge after a week is fine. Please don't ping daily or send DMs.
- **Stay with your PR.** If a PR goes quiet for two weeks, we may close it so someone else can take the issue. Ask and we'll reopen it when you're back.
- **Using AI tools?** Read [AI_POLICY.md](AI_POLICY.md) first.

## Development setup

### Prerequisites

- **Rust 1.94 or later** (the minimum supported version, checked in CI). Install via [rustup](https://rustup.rs/): `rustup update stable`
- **A database for testing.** SQLite works out of the box with no setup. PostgreSQL and MySQL are optional.
- **An AI provider (optional).** Set `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, or run [Ollama](https://ollama.ai) locally. QueryWise works without an AI provider; you just cannot use natural language queries.

### Clone and build

```bash
git clone https://github.com/rohitgollarahalli/querywise
cd querywise
cargo build
```

### Run locally

```bash
# Quick test with SQLite
cargo run -- -f ./test.db

# With a PostgreSQL database
cargo run -- -u postgres://user:pass@localhost/mydb

# With Ollama (local LLM, no API key needed)
cargo run -- -f ./test.db --ai-provider ollama --model codellama
```

### Run the test suite

```bash
cargo fmt --check                          # formatting
cargo clippy --all-targets -- -D warnings  # lint, zero warnings
cargo test                                 # all tests
```

All three must pass before you open a PR. CI runs them automatically, plus a minimum-Rust-version build, `cargo deny`, and read-only tests against real PostgreSQL and MySQL.

Hosted macOS runners sometimes wait in GitHub's queue until the job is cancelled, so CI also runs in full on `main` every Monday at 06:17 UTC. That run can go red without a code change when a new RustSec advisory lands.

The PostgreSQL and MySQL tests skip unless you point them at a server you do not mind creating a table in. The quickest way is the `compose.yaml` in the repo root, which starts the same throwaway servers CI uses (needs Docker):

```bash
docker compose up -d --wait
QW_TEST_POSTGRES_URL=postgres://postgres:postgres@127.0.0.1:5432/querywise \
QW_TEST_MYSQL_URL=mysql://root:mysql@127.0.0.1:3306/querywise \
  cargo test --test db_read_only_test --features test-db-layer -- --nocapture
docker compose down -v
```

Or use your own servers:

```bash
QW_TEST_POSTGRES_URL=postgres://user:pass@localhost/test \
QW_TEST_MYSQL_URL=mysql://user:pass@localhost/test \
  cargo test --test db_read_only_test --features test-db-layer -- --nocapture
```

The TLS tests need their own servers: see the top of `tests/tls/run-servers.sh` and [docs/tls.md](docs/tls.md).

`test-db-layer` is for these tests only. It exposes a method that skips the SQL policy, so never turn it on in a build you ship or use (that includes `--all-features`).

## Project architecture

```
src/
├── main.rs              # CLI entrypoint (clap): -u, -f, -e, --allow-writes, --ai-provider, --model; `audit tail`, `mcp`
├── lib.rs               # Library crate; main.rs is a thin wrapper, tests use it too
├── app.rs               # Event loop, input handling, query orchestration
├── policy.rs            # Safe mode, layer 1: parse SQL, allow one read statement
├── config/
│   ├── mod.rs           # TOML config (~/.config/querywise/config.toml), row cap, timeout
│   └── connections.rs   # Saved connection strings (not used by the app yet)
├── mcp/
│   ├── mod.rs           # `querywise mcp`: startup checks, builds the Gate, serves over stdio
│   ├── server.rs        # The three tools (rmcp); every call goes through the Gate
│   └── reply.rs         # Size-bounded JSON replies, error codes, secret redaction
├── ai/
│   ├── agent.rs         # generate_sql(), fix_query(), explain_query()
│   └── provider.rs      # HTTP clients for Anthropic, OpenAI, Ollama, with timeouts
├── db/
│   ├── connection.rs    # Connect, execute (safe mode layer 2: read-only transaction), introspect
│   ├── schema.rs        # SchemaInfo, TableInfo, ColumnInfo
│   ├── history.rs       # Persistent query history (JSON, dedup, 1000 cap)
│   ├── bookmarks.rs     # Query bookmarks with persistence
│   ├── explain.rs       # EXPLAIN SQL per dialect, used by :plan
│   ├── query_cache.rs   # TTL cache with atomic save (not used by the app yet)
│   └── query_plan.rs    # Alternative EXPLAIN parser (not used by the app yet)
└── ui/
    ├── renderer.rs      # Four-panel ratatui layout (schema, chat, SQL, results)
    ├── theme.rs         # Theme definitions (not wired into the renderer yet)
    └── components/
        └── sql_highlight.rs  # SQL tokenizer and syntax highlighting
```

### Key data flow

```
User input (natural language or SQL)
│
├─ querywise -e "SQL" ──→ Safe mode check ──→ Execute
├─ :explain ────────────→ AI agent ─────────→ Plain-English explanation
├─ :plan ───────────────→ EXPLAIN ──────────→ Execution plan
├─ SQL detected ────────→ Safe mode check ──→ Execute
└─ Natural language ────→ AI agent ─────────→ Generate SQL → Safe mode check → Execute
                                                                                  │
                                                                     Success: show results, save to history
                                                                     Failure: fix_query(), retry
```

1. User types input in the chat panel.
2. `app.rs looks_like_sql()` treats input as SQL if its first word is a SQL keyword and `sqlparser` parses it for the current database; everything else is natural language.
3. Natural language goes to `ai/agent.rs generate_sql()` with the schema and earlier questions.
4. In safe mode the SQL passes `policy.rs check_read_only()`, then runs inside a read-only transaction (`PRAGMA query_only` on SQLite) via `db/connection.rs execute_query()`, with the row cap and timeout.
5. If execution fails and an AI provider is configured, `fix_query()` repairs the SQL and retries.
6. Results render in the results panel via `ui/renderer.rs`.

### Where to add new features

| You want to... | Start here |
|----------------|-----------|
| Add a new keybinding | `app.rs handle_key()` |
| Add a new `:` command | `app.rs submit_query()` (see `:explain` for example) |
| Change how the UI looks | `ui/renderer.rs` |
| Add a new UI component | `ui/components/` (create new module, register in `mod.rs`) |
| Support a new database | `db/connection.rs` (add `introspect_*` method) |
| Change AI behavior | `ai/agent.rs` (prompt engineering) or `ai/provider.rs` (new provider) |
| Add persistent state | Follow the pattern in `db/history.rs` (JSON file in data dir) |

## Making changes

1. **Fork the repository** and clone your fork
2. **Create a branch** from `main`:
   ```bash
   git checkout -b feat/your-feature-name
   ```
3. **Make your changes.** Write code, add tests, update docs.
4. **Test everything:**
   ```bash
   cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
   ```
5. **Commit with a conventional message** (see below)
6. **Push and open a PR** against `main`

## Code standards

### Rust style

- Run `cargo fmt` before every commit. No exceptions.
- All `cargo clippy` warnings must be resolved. CI enforces `-D warnings`.
- No `.unwrap()` in production code paths. Use `?`, `.unwrap_or_default()`, or handle the error explicitly. `.unwrap()` in tests is fine.
- No `unsafe` blocks unless absolutely necessary and well-documented.
- No blocking operations in the render path. The TUI event loop must stay responsive.

### Testing

- Every new data structure or utility function should have unit tests.
- Use `#[cfg(test)] mod tests { ... }` at the bottom of the file.
- Integration tests go in the `tests/` directory at the project root.
- Aim for test names that describe behavior: `test_sanitize_identifier_rejects_double_quotes` not `test_sanitize_1`.

For a bug fix, write the failing test first, see it fail for the right reason, then fix the code. The test is the proof that the bug is gone and stays gone.

### Documentation

- Public functions and structs should have `///` doc comments.
- Non-obvious logic should have inline `//` comments explaining why, not what.
- If you add a new feature, update the README keybindings table or feature list.

### Security

- Never interpolate user input directly into SQL strings. Use parameterized queries or `sanitize_identifier()`.
- AI provider API keys must never be logged or printed.
- HTTP clients must have timeouts set (see `http_client()` in `provider.rs`).

## Commit conventions

We use [Conventional Commits](https://www.conventionalcommits.org/):

```
feat: add tab completion for table names
fix: prevent panic when schema has zero tables
docs: add Ollama setup guide to README
test: add integration tests for safe mode
refactor: extract command handlers from app.rs
fix(security): sanitize table names in PRAGMA queries
feat(ui): add SQL syntax highlighting
```

**Types:** `feat`, `fix`, `docs`, `test`, `refactor`, `ci`, `chore`

**Scopes (optional):** `security`, `ui`, `db`, `ai`, `cache`, `config`

Keep the subject line under 72 characters. Use the body for details if needed.

## Pull request process

1. **Link the issue.** If your PR addresses an open issue, include `Fixes #N` in the PR description.
2. **Keep PRs focused.** One topic per PR. If you find an unrelated bug while working, open a separate issue.
3. **Describe what changed and why.** The PR description should explain your approach so reviewers can follow along.
4. **All CI checks must pass.** The PR will not be reviewed until tests, clippy, and formatting all pass.
5. **Be responsive to feedback.** The maintainer may request changes. This is normal and constructive.

### What makes a PR easy to review

- Small, focused diffs (under 300 lines is ideal)
- Tests included for new behavior
- Clear commit messages
- Updated documentation if the change affects user-facing behavior

### What will get a PR rejected

- Unrelated changes bundled together
- No tests for new functionality
- Failing CI
- Changes that break existing functionality without discussion

## AI-assisted contributions

AI tools are fine to use, with a person in charge of every PR and comment. Read [AI_POLICY.md](AI_POLICY.md) before you start.

## Getting help

- **Open an issue** with your question. There are no stupid questions.
- **Start a discussion** in the [Issues](https://github.com/rohitgollarahalli/querywise/issues) tab if you want feedback on an approach before coding.
- **Read the code.** The codebase is under 2,000 lines of Rust. You can read the entire thing in an afternoon.

## Conduct and security

Be kind: see the [Code of Conduct](CODE_OF_CONDUCT.md). To report a vulnerability, follow [SECURITY.md](SECURITY.md) and do not open a public issue.

## License

By contributing to QueryWise, you agree that your contributions will be licensed under the [MIT License](LICENSE).

Thank you for helping make QueryWise better.
