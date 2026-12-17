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
        let path = match Self::config_path() {
            Ok(path) => path,
            Err(e) => {
                return (
                    Self::default(),
                    Some(format!("Could not find config.toml: {}", e)),
                )
            }
        };
        if !path.exists() {
            return (Self::default(), None);
        }
        let outcome = match std::fs::read_to_string(&path) {
            Ok(content) => Self::parse_for_warning(&content),
            Err(e) => Err(format!("read error: {}", e.kind())),
        };
        match outcome {
            Ok(config) => (config, None),
            Err(why) => (
                Self::default(),
                Some(format!(
                    "Could not load {}, using defaults ({}).",
                    path.display(),
                    why
                )),
            ),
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
