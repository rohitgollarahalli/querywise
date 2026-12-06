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
}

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
        match Self::load() {
            Ok(config) => (config, None),
            Err(e) => (
                Self::default(),
                Some(format!("Could not load config.toml, using defaults: {}", e)),
            ),
        }
    }

    /// The AI provider to use: the `--ai-provider` flag, else
    /// `default_ai_provider` from config.toml, else "anthropic".
    pub fn resolve_provider(&self, cli: Option<String>) -> String {
        cli.or_else(|| self.default_ai_provider.clone())
            .unwrap_or_else(|| "anthropic".to_string())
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
