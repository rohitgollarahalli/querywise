pub mod connections;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Every key config.toml may hold at the top level: the fields of
/// [`AppConfig`]. Any other key stops all queries (see `load_file`).
pub const KEYS: [&str; 16] = [
    "anthropic_api_key",
    "openai_api_key",
    "ollama_url",
    "ollama_model",
    "default_ai_provider",
    "max_rows",
    "statement_timeout_secs",
    "max_cell_bytes",
    "max_result_bytes",
    "audit",
    "audit_log",
    "mask",
    "mask_filters",
    "mask_trusted_relations",
    "mask_trusted_functions",
    "mcp",
];

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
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
    /// Columns whose values must never leave the process unmasked. See
    /// `crate::mask::rules`. Any mistake in a mask key stops all queries.
    #[serde(default)]
    pub mask: Vec<crate::mask::rules::RawMaskRule>,
    /// `refuse` (default) or `allow`: what to do with a query that filters or
    /// sorts on a masked column.
    pub mask_filters: Option<crate::mask::MaskFilters>,
    /// Views and tables outside the catalog that are known to hold nothing
    /// sensitive (`table` or `schema.table`, globs).
    #[serde(default)]
    pub mask_trusted_relations: Vec<String>,
    /// Extra functions that only transform their arguments.
    #[serde(default)]
    pub mask_trusted_functions: Vec<String>,
    /// Settings for `querywise mcp` only (the TUI and `-e` ignore them).
    #[serde(default)]
    pub mcp: McpConfig,
}

/// The `[mcp]` table: limits for the MCP server, lower than the TUI's
/// because the reader is an AI agent with a context budget. They live here
/// and not in flags: an MCP client's config file is often writable by the
/// agent, this file is not. There is deliberately no key that makes the
/// server write; an unknown key stops all queries.
#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    /// Most rows one query returns. Missing or 0 means 200.
    pub max_rows: Option<usize>,
    /// Most bytes of text one cell keeps. Missing or 0 means 8192.
    pub max_cell_bytes: Option<usize>,
    /// Most bytes of cell text one result keeps, and the most bytes in any
    /// tool reply. Missing or 0 means 131072.
    pub max_result_bytes: Option<usize>,
    /// Write the audit log. Missing means true (unlike the TUI).
    pub audit: Option<bool>,
    /// Seconds `list_tables` and `describe_table` reuse one schema read.
    /// Missing means 60; 0 means no cache.
    pub schema_cache_secs: Option<u64>,
}

impl McpConfig {
    /// Refuses a cap above its maximum, with the key and the limit named.
    pub fn check_limits(&self) -> Result<(), String> {
        let checks = [
            ("max_rows", self.max_rows, crate::mcp::MAX_MCP_MAX_ROWS),
            (
                "max_cell_bytes",
                self.max_cell_bytes,
                crate::mcp::MAX_MCP_MAX_CELL_BYTES,
            ),
            (
                "max_result_bytes",
                self.max_result_bytes,
                crate::mcp::MAX_MCP_MAX_RESULT_BYTES,
            ),
        ];
        for (key, value, max) in checks {
            if let Some(v) = value {
                if v > max {
                    return Err(format!(
                        "[mcp] {key} = {v} is above the highest allowed value, {max}. QueryWise runs no queries until it is lowered."
                    ));
                }
            }
        }
        Ok(())
    }
}

/// What `AppConfig::load_checked` found.
pub struct LoadedConfig {
    pub config: AppConfig,
    /// Set when the config directory could not be found at all (no file can
    /// exist then, so defaults apply).
    pub warning: Option<String>,
    /// Set when a config file exists but cannot be read or parsed: run no
    /// queries, and show this message. There is no guessing at what the file
    /// meant; any file we cannot read might have turned auditing on.
    pub refuse_queries: Option<String>,
}

/// Longest statement timeout: 24 days, which stays below Postgres's
/// `statement_timeout` maximum of i32::MAX milliseconds (about 24.8 days).
pub const MAX_STATEMENT_TIMEOUT_SECS: u64 = 2_073_600;

impl AppConfig {
    /// Load config.toml, or an error for any file that `load_checked` would
    /// refuse queries for. Never falls back to defaults for a file that
    /// exists but cannot be read.
    pub fn load() -> Result<Self> {
        let loaded = Self::load_checked();
        match loaded.refuse_queries {
            Some(message) => Err(anyhow::anyhow!(message)),
            None => Ok(loaded.config),
        }
    }

    /// Load config.toml for callers that only want to warn (`audit tail`).
    /// A broken file gives defaults and the refusal text as the warning.
    pub fn load_with_warning() -> (Self, Option<String>) {
        let loaded = Self::load_checked();
        (loaded.config, loaded.warning.or(loaded.refuse_queries))
    }

    /// Load config.toml. A file that does not exist means defaults. A file
    /// that exists but cannot be read (permission, invalid UTF-8, any I/O
    /// error) or parsed means queries must be refused: `refuse_queries` holds
    /// the message, with the path and the reason (never the file's text).
    pub fn load_checked() -> LoadedConfig {
        // Only "this system has no config directory at all" means defaults:
        // no file can exist then. The directory is not created here, so a
        // config behind a directory we cannot search reaches `load_file` and
        // its permission error refuses queries instead of being skipped.
        let path = match dirs::config_dir() {
            Some(dir) => dir.join("querywise").join("config.toml"),
            None => {
                return LoadedConfig {
                    config: Self::default(),
                    warning: Some(
                        "Could not find this system's config directory; using defaults".to_string(),
                    ),
                    refuse_queries: None,
                }
            }
        };
        match Self::load_file(&path) {
            Ok(config) => LoadedConfig {
                config,
                warning: None,
                refuse_queries: None,
            },
            Err(message) => LoadedConfig {
                config: Self::default(),
                warning: None,
                refuse_queries: Some(message),
            },
        }
    }

    /// Reads and parses one config file. `Ok(default)` only if the file does
    /// not exist; every other failure is an `Err` with a message naming the
    /// path and the reason.
    pub fn load_file(path: &std::path::Path) -> Result<Self, String> {
        let fail = |why: String| {
            format!(
                "Cannot use {}: {}. QueryWise runs no queries while its config cannot be read, because it might turn auditing or masking on. Fix the file or move it away, then start again.",
                path.display(),
                why
            )
        };
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(fail(format!("read error: {}", e))),
        };
        let content = String::from_utf8(bytes)
            .map_err(|_| fail("read error: the file is not valid UTF-8".to_string()))?;
        // A key that does not mean what its author thinks can be a leak (a
        // misspelt `[[mask]]` is masking switched off), so an unknown key
        // stops the queries like an unreadable file does. The raw table is
        // checked first, to name the key.
        let table: toml::Table =
            toml::from_str(&content).map_err(|e| fail(Self::position(&content, &e)))?;
        crate::mask::rules::check_keys(&table, &KEYS).map_err(fail)?;
        let config = Self::parse_for_warning(&content).map_err(fail)?;
        config.resolved_masks().map_err(fail)?;
        Ok(config)
    }

    /// Parse config text. The error only says where and what kind of failure
    /// it was: toml's own message can quote the offending line, which may hold
    /// an API key.
    fn parse_for_warning(content: &str) -> Result<Self, String> {
        toml::from_str(content).map_err(|e| Self::position(content, &e))
    }

    fn position(content: &str, e: &toml::de::Error) -> String {
        match e.span() {
            Some(span) => {
                let before = &content[..span.start.min(content.len())];
                let line = before.matches('\n').count() + 1;
                let col = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
                format!("invalid TOML or value at line {}, column {}", line, col)
            }
            None => "invalid TOML".to_string(),
        }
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

    pub fn resolved_mcp_max_rows(&self) -> usize {
        match self.mcp.max_rows {
            Some(n) if n > 0 => n,
            _ => crate::mcp::DEFAULT_MCP_MAX_ROWS,
        }
    }

    pub fn resolved_mcp_max_cell_bytes(&self) -> usize {
        match self.mcp.max_cell_bytes {
            Some(n) if n > 0 => n,
            _ => crate::mcp::DEFAULT_MCP_MAX_CELL_BYTES,
        }
    }

    pub fn resolved_mcp_max_result_bytes(&self) -> usize {
        match self.mcp.max_result_bytes {
            Some(n) if n > 0 => n,
            _ => crate::mcp::DEFAULT_MCP_MAX_RESULT_BYTES,
        }
    }

    /// Seconds the MCP server reuses a schema read. 0 means every call reads.
    pub fn resolved_mcp_schema_cache_secs(&self) -> u64 {
        self.mcp
            .schema_cache_secs
            .unwrap_or(crate::mcp::DEFAULT_MCP_SCHEMA_CACHE_SECS)
    }

    /// Whether the MCP server writes the audit log. On unless `[mcp] audit =
    /// false`.
    pub fn resolved_mcp_audit(&self) -> bool {
        self.mcp.audit.unwrap_or(true)
    }

    /// The validated masking policy; no rules means masking is off.
    pub fn resolved_masks(&self) -> Result<crate::mask::MaskConfig, String> {
        crate::mask::rules::resolve(
            &self.mask,
            self.mask_filters,
            &self.mask_trusted_relations,
            &self.mask_trusted_functions,
        )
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

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("qw-cfg-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("config.toml")
    }

    #[test]
    fn load_file_treats_only_a_missing_file_as_defaults() {
        let p = scratch("missing");
        assert_eq!(AppConfig::load_file(&p).unwrap().max_rows, None);
        std::fs::write(&p, "max_rows = 7\n").unwrap();
        assert_eq!(AppConfig::load_file(&p).unwrap().max_rows, Some(7));
        for bad in [
            &b"audit = \"true\"\n"[..],
            b"\"audit\" = true\nx = [",
            b"\xff\xfe",
        ] {
            std::fs::write(&p, bad).unwrap();
            let e = AppConfig::load_file(&p).unwrap_err();
            assert!(
                e.contains(p.to_str().unwrap()) && e.contains("move it away"),
                "{e}"
            );
        }
        // A directory where the file should be is an I/O error, not defaults.
        let d = scratch("isdir");
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        assert!(AppConfig::load_file(&d).is_err());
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

    #[test]
    fn mask_config_loads_from_file_and_bad_mask_config_refuses_queries() {
        let p = scratch("mask");
        std::fs::write(
            &p,
            "mask_filters = \"allow\"\n[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\n",
        )
        .unwrap();
        let c = AppConfig::load_file(&p).unwrap();
        let m = c.resolved_masks().unwrap();
        assert!(m.is_active());
        assert_eq!(m.filters, crate::mask::MaskFilters::Allow);
        // Every mistake in a mask key stops the queries: it never falls back
        // to "no masking".
        for bad in [
            "[[masks]]\ntable = \"users\"\ncolumns = [\"email\"]\n",
            "mask_filter = \"allow\"\n",
            "[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\nmode = \"hsah\"\n",
            "[[mask]]\ntable = \"users\"\ncolumns = []\n",
            "[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\nkeep = 3\n",
            "[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\nextra = 1\n",
            "mask = \"users.email\"\n",
            // A typo without "mask" in it, and any other unknown key.
            "[[msak]]\ntable = \"users\"\ncolumns = [\"email\"]\n",
            "max_row = 5\n",
            "[mask_rules]\nx = 1\n",
            // Top-level keys written after a [[mask]] table belong to that
            // table in TOML: an unknown field of the rule.
            "[[mask]]\ntable = \"users\"\ncolumns = [\"email\"]\nmask_filters = \"allow\"\n",
        ] {
            std::fs::write(&p, bad).unwrap();
            let e = AppConfig::load_file(&p).unwrap_err();
            assert!(e.contains("runs no queries"), "{bad}: {e}");
        }
    }

    #[test]
    fn unknown_key_is_named_and_every_real_key_is_known() {
        let p = scratch("keys");
        std::fs::write(&p, "[[msak]]\ntable = \"users\"\ncolumns = [\"email\"]\n").unwrap();
        let e = AppConfig::load_file(&p).unwrap_err();
        assert!(e.contains("unknown key `msak`"), "{e}");
        // Every field of the struct, set, written out and read back: a field
        // added without its name in KEYS fails here (and this literal stops
        // compiling until the field is listed).
        let full = AppConfig {
            anthropic_api_key: Some("a".into()),
            openai_api_key: Some("b".into()),
            ollama_url: Some("c".into()),
            ollama_model: Some("d".into()),
            default_ai_provider: Some("ollama".into()),
            max_rows: Some(1),
            statement_timeout_secs: Some(2),
            max_cell_bytes: Some(3),
            max_result_bytes: Some(4),
            audit: Some(false),
            audit_log: Some("/x/a.jsonl".into()),
            mask: vec![crate::mask::rules::RawMaskRule {
                schema: None,
                table: "users".into(),
                columns: vec!["email".into()],
                mode: None,
                keep: None,
            }],
            mask_filters: Some(crate::mask::MaskFilters::Refuse),
            mask_trusted_relations: vec!["v".into()],
            mask_trusted_functions: vec!["f".into()],
            mcp: McpConfig {
                max_rows: Some(5),
                max_cell_bytes: Some(6),
                max_result_bytes: Some(7),
                audit: Some(true),
                schema_cache_secs: Some(8),
            },
        };
        let text = toml::to_string(&full).unwrap();
        let table: toml::Table = toml::from_str(&text).unwrap();
        let mut written: Vec<&str> = table.keys().map(String::as_str).collect();
        let mut known = KEYS.to_vec();
        written.sort_unstable();
        known.sort_unstable();
        assert_eq!(written, known);
        std::fs::write(&p, text).unwrap();
        let c = AppConfig::load_file(&p).unwrap();
        assert_eq!(c.max_result_bytes, Some(4));
        assert!(c.resolved_masks().unwrap().is_active());
    }

    #[test]
    fn mcp_table_parses_and_defaults_are_tight() {
        let c = AppConfig::default();
        assert_eq!(c.resolved_mcp_max_rows(), 200);
        assert_eq!(c.resolved_mcp_max_cell_bytes(), 8192);
        assert_eq!(c.resolved_mcp_max_result_bytes(), 131_072);
        assert!(c.resolved_mcp_audit());
        assert_eq!(c.resolved_mcp_schema_cache_secs(), 60);
        let c: AppConfig = toml::from_str(
            "[mcp]\nmax_rows = 0\nmax_cell_bytes = 0\nmax_result_bytes = 0\naudit = false\n",
        )
        .unwrap();
        assert_eq!(c.resolved_mcp_max_rows(), 200);
        assert_eq!(c.resolved_mcp_max_cell_bytes(), 8192);
        assert_eq!(c.resolved_mcp_max_result_bytes(), 131_072);
        assert!(!c.resolved_mcp_audit());
        let c: AppConfig =
            toml::from_str("[mcp]\nmax_rows = 7\nmax_cell_bytes = 9\nmax_result_bytes = 4096\n")
                .unwrap();
        assert_eq!(c.resolved_mcp_max_rows(), 7);
        assert_eq!(c.resolved_mcp_max_cell_bytes(), 9);
        assert_eq!(c.resolved_mcp_max_result_bytes(), 4096);
        assert!(c.resolved_mcp_audit());
        // The top-level caps are independent of the [mcp] ones.
        assert_eq!(c.resolved_max_rows(), 1000);
    }

    #[test]
    fn mcp_schema_cache_secs_defaults_to_60_and_zero_means_off() {
        let c: AppConfig = toml::from_str("[mcp]\nschema_cache_secs = 5\n").unwrap();
        assert_eq!(c.resolved_mcp_schema_cache_secs(), 5);
        let c: AppConfig = toml::from_str("[mcp]\nschema_cache_secs = 0\n").unwrap();
        assert_eq!(c.resolved_mcp_schema_cache_secs(), 0);
        assert!(toml::from_str::<AppConfig>("[mcp]\nschema_cache_secs = -1\n").is_err());
        assert!(toml::from_str::<AppConfig>("[mcp]\nschema_cache_secs = \"x\"\n").is_err());
    }

    #[test]
    fn mcp_caps_above_the_maximum_are_refused() {
        let ok: AppConfig = toml::from_str(
            "[mcp]\nmax_rows = 10000\nmax_cell_bytes = 1048576\nmax_result_bytes = 8388608\n",
        )
        .unwrap();
        assert!(ok.mcp.check_limits().is_ok());
        for bad in [
            "max_rows = 10001",
            "max_cell_bytes = 1048577",
            "max_result_bytes = 9000000000000000000",
        ] {
            let c: AppConfig = toml::from_str(&format!("[mcp]\n{bad}\n")).unwrap();
            let e = c.mcp.check_limits().unwrap_err();
            assert!(
                e.contains(bad.split(' ').next().unwrap()) && e.contains("highest"),
                "{e}"
            );
        }
    }

    #[test]
    fn a_bad_mcp_table_stops_all_queries() {
        let p = scratch("mcpbad");
        std::fs::write(&p, "[mcp]\nmax_rows = 5\naudit = true\n").unwrap();
        assert!(AppConfig::load_file(&p).is_ok());
        for bad in [
            "[mcp]\nmax_row = 5\n",
            "[mpc]\nmax_rows = 5\n",
            "[mcp]\nread_only = false\n",
            "[mcp]\nallow_writes = true\n",
            "mcp = 5\n",
            "[mcp]\nmax_rows = -1\n",
        ] {
            std::fs::write(&p, bad).unwrap();
            let e = AppConfig::load_file(&p).unwrap_err();
            assert!(e.contains("runs no queries"), "{bad}: {e}");
        }
    }

    #[test]
    fn keys_has_sixteen_entries() {
        assert_eq!(KEYS.len(), 16);
        assert!(KEYS.contains(&"mcp"));
    }

    #[test]
    fn no_mask_keys_means_masking_is_off() {
        let c = AppConfig::default();
        assert!(!c.resolved_masks().unwrap().is_active());
    }
}
