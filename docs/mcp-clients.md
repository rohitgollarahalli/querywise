# Connecting QueryWise to your AI client

`querywise mcp` is a normal MCP server that talks over stdin and stdout, so any client that can start a local command can use it. This page shows the config for Claude Desktop, Cursor, VS Code, Zed, Codex and Windsurf. For what the server does and what it refuses, see the [MCP server section of the README](../README.md#mcp-server).

Every example below does the same thing: start `querywise mcp` and hand it a database. Swap in your own database, and read [Use a read-only role](#use-a-read-only-role) before you point it at anything you care about.

## Before you start

1. Install QueryWise (see [Install](../README.md#install)) and check that `querywise --version` works in a terminal.
2. Run the server by hand once, to see that it starts: `querywise mcp --file /absolute/path/to/data.db`. It prints nothing and waits for a client. Press Ctrl+C to stop it.
3. Use absolute paths. A client does not start the server from your project folder, so `./data.db` may not resolve.

If your database needs a password, put the URL in the `QUERYWISE_URL` environment variable instead of the arguments. A command-line argument shows up in the process list and in the client's config. Every example below uses `--file` to stay short; the `env` variant is shown once for each file format.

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

## Cursor

Cursor reads `~/.cursor/mcp.json` for every project, or `.cursor/mcp.json` inside one project. If a server name is in both, the project file wins. The format is the same as Claude Desktop:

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

Put the database URL in `env` as shown for Claude Desktop. Do not commit a `.cursor/mcp.json` that holds a password.

## VS Code

VS Code (with Copilot Chat) reads `.vscode/mcp.json` in a workspace. Note that the top-level key is `servers`, not `mcpServers`, and that it wants a `type`:

```json
{
  "servers": {
    "mydb": {
      "type": "stdio",
      "command": "querywise",
      "args": ["mcp", "--file", "/path/to/data.db"]
    }
  }
}
```

There is also a user-profile `mcp.json` that works across workspaces; VS Code's docs do not give its exact path on the page this guide was checked against, so look for it through the MCP entries in the command palette. VS Code's docs mark this `servers` format as the older one and point newer setups to `.mcp.json` at the workspace root with an `mcpServers` key, so if one format is not picked up in your version, try the other.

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

To check it, open Settings, then AI, then MCP Servers. A green dot next to the name means the server is running. Put `QUERYWISE_URL` in `env` for a URL.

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
codex mcp list
```

## Windsurf

Windsurf uses the Claude Desktop format. Its docs name two places for the config file, so the safest way is to use the "Open MCP config file" action in Cascade, which opens the file your install actually reads. Currently the docs list `~/.config/devin/mcp_config.json` on macOS and Linux and `%AppData%/devin/mcp_config.json` on Windows, with `~/.codeium/windsurf/mcp_config.json` for the editor's own discovery.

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

## Use a read-only role

QueryWise's MCP server never writes, and it checks every statement before it runs. Still, the README is clear that a read-only database role is the real boundary and the server's checks are a second layer. Give the agent a role that cannot write in the first place.

PostgreSQL:

```sql
CREATE ROLE querywise_ro LOGIN PASSWORD 'change-me';
GRANT CONNECT ON DATABASE mydb TO querywise_ro;
GRANT USAGE ON SCHEMA public TO querywise_ro;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO querywise_ro;
ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO querywise_ro;
```

MySQL and MariaDB:

```sql
CREATE USER 'querywise_ro'@'%' IDENTIFIED BY 'change-me';
GRANT SELECT ON mydb.* TO 'querywise_ro'@'%';
```

SQLite has no roles. Make a copy of the file and point the server at the copy, or put the file somewhere the client's user cannot write to.

Then use that role in the URL: `postgres://querywise_ro:change-me@localhost/mydb`. Masking rules and row caps are set in `config.toml`, not in the client config (see [Masking sensitive columns](../README.md#masking-sensitive-columns) and [Configuration](../README.md#configuration)).

## Troubleshooting

**The client says the server failed to start, or "command not found".** Desktop apps often do not see the PATH from your shell. Run `which querywise` (or `where querywise` on Windows) and put the full path in `command`, for example `"command": "/home/you/.cargo/bin/querywise"`. A `cargo install` puts the binary in `~/.cargo/bin`.

**It works in a terminal but not in the client.** Check that every path in `args` is absolute, and that the client was restarted after you saved the config.

**Where are the logs?** QueryWise writes nothing to stdout except protocol messages, so reasons for a failure go to stderr, and the client collects that.

- Claude Desktop writes it to `mcp-server-<name>.log` (plus a general `mcp.log`) in `~/Library/Logs/Claude` on macOS, `%APPDATA%\Claude\logs` on Windows and `~/.config/Claude/logs` on Linux.
- VS Code: run MCP: List Servers, pick the server, then Show Output.
- For the other clients, check their MCP settings page for a server status or log view; this guide does not list a path for them.

**The server exits right away.** It refuses to start, with the reason on stderr, when `config.toml` cannot be used, the URL is not postgres, mysql or sqlite, the connection fails, or the audit log cannot be opened. Run the same command in a terminal to read the message. Do not pass `--allow-writes`: the MCP server has no such flag.

**What did the agent ask?** The server keeps an audit log by default. Read it with `querywise audit tail`.
