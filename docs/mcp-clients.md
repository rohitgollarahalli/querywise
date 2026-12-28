# Connecting QueryWise to your AI client

`querywise mcp` is a normal MCP server that talks over stdin and stdout, so any client that can start a local command can use it. This page shows the config for Claude Desktop, Cursor, VS Code, Zed, Codex and Windsurf. For what the server does and what it refuses, see the [MCP server section of the README](../README.md#mcp-server).

Each example starts `querywise mcp` and hands it a database. Read [Use a read-only role](#use-a-read-only-role) before you point it at anything you care about.

## Before you start

1. Install QueryWise (see [Install](../README.md#install)) and check that `querywise --version` works in a terminal.
2. Run the server by hand once, to see that it starts: `querywise mcp --file /absolute/path/to/data.db`. It waits for a client and prints nothing to stdout (it may print config or mask warnings to stderr). Press Ctrl+C to stop it.
3. Use absolute paths. A client does not start the server from your project folder, so `./data.db` may not resolve.

If your database needs a password, put the URL in the `QUERYWISE_URL` environment variable instead of the arguments. That keeps the password out of the process list, but not out of the client's config file: an `env` value there is still plain text. The real protection is a read-only role with its own password (see [Use a read-only role](#use-a-read-only-role)), and not committing config files that hold a password. The examples below use `--file` to stay short, and each client section says how to pass `QUERYWISE_URL`.

## Claude Desktop

Open Settings, then Developer, then Edit Config. The file is:

- macOS: `~/Library/Application Support/Claude/claude_desktop_config.json`
- Windows: `%APPDATA%\Claude\claude_desktop_config.json`
- Linux: `~/.config/Claude/claude_desktop_config.json`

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

With a URL in the environment:

```json
{
  "mcpServers": {
    "mydb": {
      "command": "querywise",
      "args": ["mcp"],
      "env": { "QUERYWISE_URL": "postgres://reader:secret@localhost/mydb" }
    }
  }
}
```

Quit Claude Desktop completely and start it again after you save.

Docs: https://modelcontextprotocol.io/quickstart/user

## Cursor

Cursor reads `~/.cursor/mcp.json` for every project, or `.cursor/mcp.json` inside one project. Per Cursor's docs, the project file wins if a server name is in both. The format is the same as Claude Desktop, with `"type": "stdio"` added:

```json
{
  "mcpServers": {
    "mydb": {
      "type": "stdio",
      "command": "querywise",
      "args": ["mcp", "--file", "/path/to/data.db"]
    }
  }
}
```

For a URL, add `"env": { "QUERYWISE_URL": "postgres://..." }` to the server and drop `--file`. Do not commit a `.cursor/mcp.json` that holds a password.

Docs: https://cursor.com/docs/mcp

## VS Code

For new setups, VS Code's docs say to use the Copilot files: `~/.copilot/mcp-config.json` (or `$COPILOT_HOME/mcp-config.json` if you set that variable) for every project, or `.mcp.json` in the workspace root for one project. Both use the `mcpServers` key:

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

For a URL, add `"env": { "QUERYWISE_URL": "postgres://..." }` as in the Claude Desktop example. If you add a server with MCP: Add Server and want it written to the workspace-root `.mcp.json`, turn on the experimental `chat.mcp.workspaceRootConfig.enabled` setting first. A `.mcp.json` you write by hand is picked up without it.

`.vscode/mcp.json` and the user-profile `mcp.json` (top-level key `servers`) are the older, editor-managed formats, and VS Code's docs mark them deprecated. Only those two support `inputs` (prompt for the password at start) and `envFile` (read variables from a file); the Copilot files support neither.

Docs: https://code.visualstudio.com/docs/agents/reference/mcp-configuration

## Zed

Zed calls MCP servers "context servers". Open the settings file with the `zed: open settings file` action and add:

```json
{
  "context_servers": {
    "mydb": {
      "command": "querywise",
      "args": ["mcp", "--file", "/path/to/data.db"],
      "env": {}
    }
  }
}
```

To check it, open Settings, then AI, then MCP Servers. A green dot next to the name means the server is running. For a URL, put `QUERYWISE_URL` in `env` and drop `--file`.

Docs: https://zed.dev/docs/ai/mcp

## Codex

Codex uses TOML, not JSON. It reads `~/.codex/config.toml`, and a trusted project can have its own `.codex/config.toml`. The ChatGPT desktop app, the CLI and the IDE extension share this file.

```toml
[mcp_servers.mydb]
command = "querywise"
args = ["mcp", "--file", "/path/to/data.db"]
```

For a URL, drop the file flags and add an `env` table:

```toml
[mcp_servers.mydb]
command = "querywise"
args = ["mcp"]

[mcp_servers.mydb.env]
QUERYWISE_URL = "postgres://reader:secret@localhost/mydb"
```

You can also add the server from the command line:

```bash
codex mcp add mydb -- querywise mcp --file /path/to/data.db
codex mcp add mydb --env QUERYWISE_URL=postgres://... -- querywise mcp
codex mcp list
```

Docs: https://learn.chatgpt.com/docs/extend/mcp?surface=cli

## Windsurf

Windsurf's MCP docs now live at docs.devin.ai. The config files are:

- `~/.config/devin/mcp_config.json` for your user
- `.devin/mcp_config.json` in a project (meant to be checked in, so keep passwords out of it)
- `.devin/mcp_config.local.json` for a local override that is gitignored

To open the file from the app, go to Customize, then MCPs, find the server under "This computer" and open its config file. The format is `mcpServers`, with `env` for environment variables:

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

For a URL, add `"env": { "QUERYWISE_URL": "postgres://..." }`, which is the right place for it in the gitignored local file.

Docs: https://docs.devin.ai/desktop/cascade/mcp

## Use a read-only role

QueryWise's MCP server never writes, and it checks every statement before it runs. The README is clear that a read-only database role is the real boundary and the server's checks are a second layer. Give the agent a role that cannot write in the first place. These are short examples; `'change-me'` is a placeholder, so pick your own password (typing it here puts it in your shell or SQL history).

PostgreSQL:

```sql
CREATE ROLE querywise_ro LOGIN PASSWORD 'change-me';
GRANT CONNECT ON DATABASE mydb TO querywise_ro;
GRANT USAGE ON SCHEMA public TO querywise_ro;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO querywise_ro;
ALTER DEFAULT PRIVILEGES FOR ROLE app_owner IN SCHEMA public GRANT SELECT ON TABLES TO querywise_ro;
```

Replace `app_owner` with the role that creates your tables. The default-privileges line only covers tables created by that role. Other schemas need their own `USAGE` and `SELECT` grants. As an extra layer you can add `ALTER ROLE querywise_ro SET default_transaction_read_only = on;`, but a session can switch it back, so it does not replace the grants above.

MySQL and MariaDB:

```sql
CREATE USER 'querywise_ro'@'localhost' IDENTIFIED BY 'change-me';
GRANT SELECT ON mydb.* TO 'querywise_ro'@'localhost';
```

Use `'localhost'` when the database runs on the same machine, or the specific host or address QueryWise connects from. `'%'` allows any host, so use it only when the database is behind a firewall and the connecting address changes.

SQLite has no roles, and QueryWise runs as the same OS user as your client, so putting the file where the client "can't write" does not work. Either make the file read-only with OS permissions (`chmod 444 data.db`), or point the server at a copy. A copy goes stale, and if the database uses WAL mode, copy the `-wal` and `-shm` files with it. In JSON, write Windows paths with doubled backslashes: `"C:\\data\\app.db"`.

Then use that role in the URL: `postgres://querywise_ro:change-me@localhost/mydb`. Masking rules and row caps are set in `config.toml`, not in the client config (see [Masking sensitive columns](../README.md#masking-sensitive-columns) and [Configuration](../README.md#configuration)).

## Troubleshooting

**The client says the server failed to start, or "command not found".** Desktop apps often do not see the PATH from your shell. Run `which querywise` (or `where querywise` on Windows) and put the full path in `command`, for example `"command": "/home/you/.cargo/bin/querywise"`. A `cargo install` puts the binary in `~/.cargo/bin`.

**It works in a terminal but not in the client.** Check that every path in `args` is absolute, and that the client was restarted after you saved the config.

**Where are the logs?** QueryWise writes nothing to stdout except protocol messages, so reasons for a failure go to stderr, and the client collects that.

- Claude Desktop writes it to `mcp-server-<name>.log` (plus a general `mcp.log`) in `~/Library/Logs/Claude` on macOS, `%APPDATA%\Claude\logs` on Windows and `~/.config/Claude/logs` on Linux.
- VS Code: run MCP: List Servers, pick the server, then Show Output.
- For the other clients, check their MCP settings page for a server status or log view.

**The server exits right away.** It refuses to start, with the reason on stderr. For example: `config.toml` cannot be used, the mask rules do not resolve, the URL is not postgres, mysql or sqlite, the connection fails, the audit log cannot be opened, or the schema cannot be read. Run the same command in a terminal to read the message. Do not pass `--allow-writes`: the MCP server has no such flag.

**What did the agent ask?** The server keeps an audit log by default, in `audit.jsonl` under a `querywise` folder in your user data directory. Read it with `querywise audit tail`. If you set `audit_log` in `config.toml`, use an absolute path: a relative one is resolved against the folder the client starts the server from.
