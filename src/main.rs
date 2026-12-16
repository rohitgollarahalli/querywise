use anyhow::Result;
use clap::Parser;
use querywise::app::App;

#[derive(Parser)]
#[command(
    name = "querywise",
    version,
    about = "AI-powered universal database TUI client"
)]
struct Cli {
    /// Database connection URL (e.g., postgres://user:pass@localhost/db)
    #[arg(short, long)]
    url: Option<String>,

    /// Path to SQLite database file
    #[arg(short, long)]
    file: Option<String>,

    /// Execute a single query and exit
    #[arg(short, long)]
    execute: Option<String>,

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

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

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

    let (config, config_warning) = querywise::config::AppConfig::load_with_warning();
    if let Some(warning) = config_warning {
        eprintln!("warning: {}", warning);
    }
    let ai_provider = config.resolve_provider(cli.ai_provider);
    let mut app = App::new(conn_url, ai_provider).await?;

    if cli.allow_writes {
        app.set_safe_mode(false);
    }

    if let Some(query) = &cli.execute {
        app.execute_and_print(query).await?;
    } else {
        app.run().await?;
    }

    Ok(())
}
