pub mod connections;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct AppConfig {
    pub anthropic_api_key: Option<String>,
    pub openai_api_key: Option<String>,
    pub ollama_url: Option<String>,
    pub ollama_model: Option<String>,
    pub default_ai_provider: Option<String>,
    /// Most rows one query returns. Missing or 0 means the default (1000).
    pub max_rows: Option<usize>,
    /// Seconds one query may run. Missing or 0 means the default (30).
    pub statement_timeout_secs: Option<u64>,
    /// Most bytes of text one cell keeps, not counting the "… [truncated, N
    /// bytes in all]" marker added on top. Missing or 0 means the default
    /// (65536). There is no upper bound: a very large value turns the cap off.
    pub max_cell_bytes: Option<usize>,
    /// Most bytes of cell text one result keeps, not counting column names or
    /// markers. Missing or 0 means the default (16 MiB). There is no upper
    /// bound: a very large value turns the cap off.
    pub max_result_bytes: Option<usize>,
    /// Write an audit log of every query and refusal. Missing means false in
    /// the TUI and `-e`.
    pub audit: Option<bool>,
    /// Where the audit log goes. Missing or empty means
    /// `<data dir>/querywise/audit.jsonl`.
    pub audit_log: Option<String>,
}

/// What `AppConfig::load_checked` found.
pub struct LoadedConfig {
    pub config: AppConfig,
    pub warning: Option<String>,
    /// Set when the file did not parse but its text asks for auditing: run no
    /// queries, and show this message.
    pub refuse_queries: Option<String>,
}

/// True if some line of the raw text looks like `audit = true` (the same
/// as the pattern `^\s*audit\s*=\s*true`), whether or not the file parses.
fn raw_text_sets_audit_true(text: &str) -> bool {
    text.lines().any(|line| {
        line.trim_start()
            .strip_prefix("audit")
            .and_then(|r| r.trim_start().strip_prefix('='))
            .is_some_and(|r| r.trim_start().starts_with("true"))
    })
}

/// Longest statement timeout: 24 days, which stays below Postgres's
/// `statement_timeout` maximum of i32::MAX milliseconds (about 24.8 days).
pub const MAX_STATEMENT_TIMEOUT_SECS: u64 = 2_073_600;

impl AppConfig {
    pub fn load() -> Result<Self> {
        let path = Self::config_path()?;
        if path.exists() {
            let content = std::fs::read_to_string(&path)?;
            Ok(toml::from_str(&content)?)
        } else {
            Ok(Self::default())
        }
    }

    /// Load config.toml, falling back to defaults. If the file exists but
    /// cannot be read or parsed, the second value says so, so the caller can
    /// tell the user instead of silently ignoring their settings.
    pub fn load_with_warning() -> (Self, Option<String>) {
        let loaded = Self::load_checked();
        (loaded.config, loaded.warning)
    }

    /// Like `load_with_warning`, and also says when queries must be refused:
    /// the file exists, does not parse, and has a line that sets
    /// `audit = true`. Falling back to defaults there would silently turn
    /// auditing off.
    pub fn load_checked() -> LoadedConfig {
        let path = match Self::config_path() {
            Ok(path) => path,
            Err(e) => {
                return LoadedConfig {
                    config: Self::default(),
                    warning: Some(format!("Could not find config.toml: {}", e)),
                    refuse_queries: None,
                }
            }
        };
        if !path.exists() {
            return LoadedConfig {
                config: Self::default(),
                warning: None,
                refuse_queries: None,
            };
        }
        let (outcome, wants_audit) = match std::fs::read_to_string(&path) {
            Ok(content) => (
                Self::parse_for_warning(&content),
                raw_text_sets_audit_true(&content),
            ),
            Err(e) => (Err(format!("read error: {}", e.kind())), false),
        };
        match outcome {
            Ok(config) => LoadedConfig {
                config,
                warning: None,
                refuse_queries: None,
            },
            Err(why) => LoadedConfig {
                config: Self::default(),
                warning: Some(format!(
                    "Could not load {}, using defaults ({}).",
                    path.display(),
                    why
                )),
                refuse_queries: wants_audit.then(|| {
                    format!(
                        "{} has `audit = true` but could not be parsed ({}); queries are refused so nothing runs unaudited. Fix the file and restart.",
                        path.display(),
                        why
                    )
                }),
            },
        }
    }

    /// Parse config text. The error only says where and what kind of failure
    /// it was: toml's own message can quote the offending line, which may hold
    /// an API key.
    fn parse_for_warning(content: &str) -> Result<Self, String> {
        toml::from_str(content).map_err(|e| match e.span() {
            Some(span) => {
                let before = &content[..span.start.min(content.len())];
                let line = before.matches('\n').count() + 1;
                let col = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
                format!("invalid TOML or value at line {}, column {}", line, col)
            }
            None => "invalid TOML".to_string(),
        })
    }

    /// The AI provider to use: the `--ai-provider` flag, else
    /// `default_ai_provider` from config.toml, else "anthropic".
    pub fn resolve_provider(&self, cli: Option<String>) -> String {
        cli.or_else(|| self.default_ai_provider.clone())
            .unwrap_or_else(|| "anthropic".to_string())
    }

    pub fn resolved_max_rows(&self) -> usize {
        match self.max_rows {
            Some(n) if n > 0 => n,
            _ => crate::db::DEFAULT_MAX_ROWS,
        }
    }

    pub fn resolved_max_cell_bytes(&self) -> usize {
        match self.max_cell_bytes {
            Some(n) if n > 0 => n,
            _ => crate::db::DEFAULT_MAX_CELL_BYTES,
        }
    }

    pub fn resolved_max_result_bytes(&self) -> usize {
        match self.max_result_bytes {
            Some(n) if n > 0 => n,
            _ => crate::db::DEFAULT_MAX_RESULT_BYTES,
        }
    }

    pub fn resolved_audit(&self) -> bool {
        self.audit.unwrap_or(false)
    }

    /// The audit log path: `audit_log` if set and not blank, else the default.
    /// None only when the platform has no data directory.
    pub fn resolved_audit_path(&self) -> Option<PathBuf> {
        match self.audit_log.as_deref().map(str::trim) {
            Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
            _ => crate::audit::default_path(),
        }
    }

    pub fn resolved_statement_timeout(&self) -> std::time::Duration {
        match self.statement_timeout_secs {
            Some(n) if n > 0 => std::time::Duration::from_secs(n.min(MAX_STATEMENT_TIMEOUT_SECS)),
            _ => crate::db::DEFAULT_STATEMENT_TIMEOUT,
        }
    }

    pub fn config_path() -> Result<PathBuf> {
        let dir = dirs::config_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not find config directory"))?
            .join("querywise");
        std::fs::create_dir_all(&dir)?;
        Ok(dir.join("config.toml"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_warning_gives_position_but_not_the_line() {
        let text = "ollama_url = \"x\"\nanthropic_api_key = sk-ant-SECRET\n";
        let err = AppConfig::parse_for_warning(text).unwrap_err();
        assert!(err.contains("line 2"), "{}", err);
        assert!(!err.contains("SECRET"), "{}", err);
    }

    #[test]
    fn raw_text_audit_true_is_spotted_even_in_broken_files() {
        assert!(raw_text_sets_audit_true("audit = true\n"));
        assert!(raw_text_sets_audit_true("x = [\n  audit=true"));
        assert!(raw_text_sets_audit_true("   audit   =   true # note"));
        assert!(!raw_text_sets_audit_true("audit = false"));
        assert!(!raw_text_sets_audit_true("audit_log = \"true\""));
        assert!(!raw_text_sets_audit_true("# audit = true"));
        assert!(!raw_text_sets_audit_true("auditing = true"));
        assert!(!raw_text_sets_audit_true("x = 1"));
    }

    #[test]
    fn limits_default_when_missing_or_zero() {
        let mut c = AppConfig::default();
        assert_eq!(c.resolved_max_rows(), 1000);
        assert_eq!(c.resolved_statement_timeout().as_secs(), 30);
        c.max_rows = Some(0);
        c.statement_timeout_secs = Some(0);
        assert_eq!(c.resolved_max_rows(), 1000);
        assert_eq!(c.resolved_statement_timeout().as_secs(), 30);
        let c: AppConfig = toml::from_str("max_rows = 50\nstatement_timeout_secs = 5").unwrap();
        assert_eq!(c.resolved_max_rows(), 50);
        assert_eq!(c.resolved_statement_timeout().as_secs(), 5);
    }

    #[test]
    fn byte_caps_default_when_missing_or_zero_and_reject_negatives() {
        let c = AppConfig::default();
        assert_eq!(c.resolved_max_cell_bytes(), 64 * 1024);
        assert_eq!(c.resolved_max_result_bytes(), 16 * 1024 * 1024);
        let c: AppConfig = toml::from_str("max_cell_bytes = 0\nmax_result_bytes = 0").unwrap();
        assert_eq!(c.resolved_max_cell_bytes(), 64 * 1024);
        assert_eq!(c.resolved_max_result_bytes(), 16 * 1024 * 1024);
        let c: AppConfig = toml::from_str("max_cell_bytes = 100\nmax_result_bytes = 5000").unwrap();
        assert_eq!(c.resolved_max_cell_bytes(), 100);
        assert_eq!(c.resolved_max_result_bytes(), 5000);
        // Negative values do not parse into an unsigned key.
        assert!(toml::from_str::<AppConfig>("max_cell_bytes = -1").is_err());
        assert!(toml::from_str::<AppConfig>("max_result_bytes = -1").is_err());
    }

    #[test]
    fn audit_keys_default_off_and_validate_types() {
        let c = AppConfig::default();
        assert!(!c.resolved_audit());
        assert_eq!(c.resolved_audit_path(), crate::audit::default_path());
        let c: AppConfig = toml::from_str("audit = true\naudit_log = \"/x/a.jsonl\"").unwrap();
        assert!(c.resolved_audit());
        assert_eq!(c.resolved_audit_path(), Some(PathBuf::from("/x/a.jsonl")));
        let c: AppConfig = toml::from_str("audit_log = \"  \"").unwrap();
        assert_eq!(c.resolved_audit_path(), crate::audit::default_path());
        assert!(toml::from_str::<AppConfig>("audit = \"yes\"").is_err());
        assert!(toml::from_str::<AppConfig>("audit_log = 5").is_err());
    }

    #[test]
    fn statement_timeout_is_clamped_to_24_days() {
        let mut c = AppConfig {
            statement_timeout_secs: Some(u64::MAX),
            ..Default::default()
        };
        assert_eq!(c.resolved_statement_timeout().as_secs(), 2_073_600);
        assert!(c.resolved_statement_timeout().as_millis() < i32::MAX as u128);
        c.statement_timeout_secs = Some(2_073_601);
        assert_eq!(c.resolved_statement_timeout().as_secs(), 2_073_600);
    }

    #[test]
    fn provider_flag_beats_config_beats_default() {
        let mut config = AppConfig::default();
        assert_eq!(config.resolve_provider(None), "anthropic");
        config.default_ai_provider = Some("ollama".to_string());
        assert_eq!(config.resolve_provider(None), "ollama");
        assert_eq!(
            config.resolve_provider(Some("openai".to_string())),
            "openai"
        );
    }
}
