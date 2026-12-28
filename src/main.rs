use anyhow::Result;
use clap::{Parser, Subcommand};
use querywise::app::App;
use querywise::output::OutputFormat;

#[derive(Parser)]
#[command(
    name = "querywise",
    version,
    about = "AI-powered universal database TUI client"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Database connection URL (e.g., postgres://user:pass@localhost/db)
    #[arg(short, long)]
    url: Option<String>,

    /// Path to SQLite database file
    #[arg(short, long)]
    file: Option<String>,

    /// Execute a single query and exit
    #[arg(short, long)]
    execute: Option<String>,

    /// Output format for -e: tsv (default), csv or json. With csv and json,
    /// stdout holds only the data; the summary and hints go to stderr.
    #[arg(long, value_enum, default_value_t, requires = "execute")]
    format: OutputFormat,

    /// Allow queries that change data or schema. Without it, safe (read-only)
    /// mode is on: one read statement at a time, and the database refuses
    /// writes. In the TUI, Ctrl+S toggles it.
    #[arg(long)]
    allow_writes: bool,

    /// AI provider: anthropic, openai, ollama (default: default_ai_provider from
    /// config.toml, else anthropic)
    #[arg(long)]
    ai_provider: Option<String>,

    /// Ollama model name (e.g., codellama, mistral). Only used with
    /// --ai-provider ollama; an ollama_model set in config.toml takes
    /// precedence. Other providers use a fixed model.
    #[arg(short, long)]
    model: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Work with the audit log
    Audit {
        #[command(subcommand)]
        action: AuditCommand,
    },
    /// Serve this database to AI agents over MCP (stdio). Always read-only.
    Mcp(McpArgs),
}

#[derive(clap::Args)]
struct McpArgs {
    /// Path to SQLite database file
    #[arg(short, long, conflicts_with = "url")]
    file: Option<String>,

    /// Database connection URL. Better: set QUERYWISE_URL, so the password
    /// stays out of the process list.
    #[arg(short, long, alias = "dsn")]
    url: Option<String>,
}

#[derive(Subcommand)]
enum AuditCommand {
    /// Print the last entries of the audit log, one line each
    Tail {
        /// How many entries to show
        #[arg(short = 'n', long, default_value_t = 20)]
        lines: usize,

        /// Keep running and print new entries as they are written
        #[arg(long)]
        follow: bool,

        /// Audit log to read (default: audit_log from config.toml, else
        /// <data dir>/querywise/audit.jsonl)
        #[arg(long)]
        path: Option<std::path::PathBuf>,
    },
}

fn audit_tail(lines: usize, follow: bool, path: Option<std::path::PathBuf>) -> Result<()> {
    use querywise::audit;
    let path = match path {
        Some(p) => p,
        None => {
            let (config, warning) = querywise::config::AppConfig::load_with_warning();
            if let Some(warning) = warning {
                eprintln!("warning: {}", warning);
            }
            config
                .resolved_audit_path()
                .ok_or_else(|| anyhow::anyhow!("no data directory; pass --path"))?
        }
    };
    let (entries, offset) = audit::tail(&path, lines)
        .map_err(|e| anyhow::anyhow!("cannot read audit log {}: {}", path.display(), e))?;
    for line in entries {
        println!("{}", audit::format_line(&line));
    }
    if follow {
        let mut follower = audit::Follower::new(&path, offset);
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            for line in follower
                .poll()
                .map_err(|e| anyhow::anyhow!("cannot read audit log: {}", e))?
            {
                println!("{}", audit::format_line(&line));
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Some(Command::Audit {
        action:
            AuditCommand::Tail {
                lines,
                follow,
                path,
            },
    }) = cli.command
    {
        return audit_tail(lines, follow, path);
    }

    if let Some(Command::Mcp(args)) = &cli.command {
        let top_level = [
            ("--url", cli.url.is_some()),
            ("--file", cli.file.is_some()),
            ("--execute", cli.execute.is_some()),
            ("--allow-writes", cli.allow_writes),
            ("--ai-provider", cli.ai_provider.is_some()),
            ("--model", cli.model.is_some()),
        ];
        if let Some((flag, _)) = top_level.iter().find(|(_, set)| *set) {
            return Err(anyhow::anyhow!(
                "{flag} was given before `mcp`: options for the MCP server go after `mcp` \
                 (only --file and --url). The MCP server is always read-only, so \
                 --allow-writes and -e do not apply"
            ));
        }
        let conn_url = if let Some(file) = &args.file {
            format!("sqlite:{}", file)
        } else if let Some(url) = &args.url {
            url.clone()
        } else {
            match std::env::var("QUERYWISE_URL") {
                Ok(u) if !u.trim().is_empty() => u,
                _ => {
                    return Err(anyhow::anyhow!(
                        "Provide --file, --url or the QUERYWISE_URL environment variable\n\n\
                         Examples:\n  \
                         querywise mcp --file ./data.db\n  \
                         QUERYWISE_URL=postgres://user:pass@localhost/mydb querywise mcp"
                    ))
                }
            }
        };
        return querywise::mcp::run(conn_url).await;
    }

    let conn_url = if let Some(file) = &cli.file {
        format!("sqlite:{}", file)
    } else if let Some(url) = &cli.url {
        url.clone()
    } else {
        return Err(anyhow::anyhow!(
            "Provide a connection URL (-u) or SQLite file (-f)\n\n\
             Examples:\n  \
             querywise -u postgres://user:pass@localhost/mydb\n  \
             querywise -u mysql://user:pass@localhost/mydb\n  \
             querywise -f ./data.db"
        ));
    };

    // If --model is passed, set it as env var so provider picks it up
    if let Some(model) = &cli.model {
        std::env::set_var("OLLAMA_MODEL", model);
    }

    let loaded = querywise::config::AppConfig::load_checked();
    if let Some(warning) = loaded.warning {
        eprintln!("warning: {}", warning);
    }
    // `-e` has no screen to show a locked gate on: stop with an error. The
    // TUI starts with the gate locked and says why (see App::new).
    if let (Some(message), Some(_)) = (&loaded.refuse_queries, &cli.execute) {
        return Err(anyhow::anyhow!("{}", message));
    }
    let config = loaded.config;
    let ai_provider = config.resolve_provider(cli.ai_provider);
    let mut app = App::new(conn_url, ai_provider).await?;

    if cli.allow_writes {
        app.set_safe_mode(false);
    }

    // After --allow-writes is applied: the advice is for safe mode only.
    let role_notice = app.role_notice().await;
    if let Some(query) = &cli.execute {
        if let Some((_, notice)) = role_notice {
            eprintln!("warning: {notice}");
        }
        app.execute_and_print_as(query, cli.format).await?;
    } else {
        if let Some((can_write, notice)) = role_notice {
            app.show_role_notice(can_write, notice);
        }
        app.run().await?;
    }

    Ok(())
}
