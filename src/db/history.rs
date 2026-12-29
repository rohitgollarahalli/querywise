use anyhow::Result;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::db::fsutil::{parse_error_location, set_aside_corrupt, write_private, SetAside};

const MAX_HISTORY_ENTRIES: usize = 1000;
const HISTORY_FILE: &str = "history.json";

/// A single entry in the query history log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// The original user input (natural language or raw SQL)
    pub input: String,
    /// The final SQL that was executed (may differ from input after AI translation)
    pub sql: String,
    /// Whether the query succeeded
    pub success: bool,
    /// Number of rows returned
    pub row_count: usize,
    /// Execution time in milliseconds
    pub execution_time_ms: u64,
    /// Timestamp of execution
    pub timestamp: Timestamp,
    /// Database type this was run against
    pub db_type: String,
}

/// Persistent query history backed by a JSON file in the user's config directory.
///
/// Supports:
/// - Appending entries
/// - Fuzzy search across inputs and SQL
/// - Reverse chronological navigation (like shell Ctrl+R)
/// - Deduplication of consecutive identical inputs
pub struct QueryHistory {
    entries: Vec<HistoryEntry>,
    path: PathBuf,
    /// Current position in reverse-navigation (-1 = not browsing)
    nav_index: Option<usize>,
    /// Set when the existing file could not be read or set aside: we keep it
    /// untouched and do not save this session.
    save_disabled: bool,
}

impl QueryHistory {
    /// Load history from disk, or create a new empty history if the file doesn't exist.
    pub fn load() -> Self {
        Self::load_with_warning().0
    }

    /// Like `load`, but also returns a warning to show the user when the
    /// history file could not be used.
    pub fn load_with_warning() -> (Self, Option<String>) {
        Self::load_from_with_warning(Self::history_path())
    }

    /// Load history from a specific path (also used by tests).
    #[cfg(test)]
    pub(crate) fn load_from(path: PathBuf) -> Self {
        Self::load_from_with_warning(path).0
    }

    /// Load from `path`. A file that does not parse (or is not UTF-8) is
    /// renamed to `<name>.corrupt-<timestamp>` and history starts empty. A
    /// file that cannot be read for another reason (permissions, ...) is left
    /// untouched and saving is turned off for this session. Either way the
    /// original bytes are never overwritten, and a warning is returned.
    pub(crate) fn load_from_with_warning(path: PathBuf) -> (Self, Option<String>) {
        Self::load_with(path, &set_aside_corrupt)
    }

    /// `load_from_with_warning` with the set-aside step injectable, so tests
    /// can drive the retry branches.
    fn load_with(
        path: PathBuf,
        set_aside: &dyn Fn(&Path, &[u8]) -> std::io::Result<SetAside>,
    ) -> (Self, Option<String>) {
        let mut history = Self {
            entries: Vec::new(),
            path,
            nav_index: None,
            save_disabled: false,
        };
        let mut warning = None;

        // A second pass only happens when another instance changed the file
        // between our read and the set-aside.
        for attempt in 0..2 {
            let data = match fs::read(&history.path) {
                Ok(data) => data,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => {
                    history.save_disabled = true;
                    warning = Some(format!(
                        "History file could not be read ({}). It was left as it is and history will not be saved this session.",
                        e
                    ));
                    break;
                }
            };
            let reason = match std::str::from_utf8(&data) {
                Err(_) => "not valid UTF-8".to_string(),
                Ok(text) => match serde_json::from_str::<Vec<HistoryEntry>>(text) {
                    Ok(entries) => {
                        history.entries = entries;
                        break;
                    }
                    Err(e) => parse_error_location(&e),
                },
            };
            match set_aside(&history.path, &data) {
                Ok(SetAside::Moved(backup)) => {
                    warning = Some(format!(
                        "History file could not be read ({}). Moved it to {} and started empty.",
                        reason,
                        backup.display()
                    ));
                    break;
                }
                // Another instance already moved it aside: nothing to keep.
                Ok(SetAside::Gone) => break,
                Ok(SetAside::Changed) if attempt == 0 => continue,
                Ok(SetAside::Changed) => {
                    history.save_disabled = true;
                    warning = Some(
                        "History file kept changing while it was loaded. It was left as it is and history will not be saved this session.".to_string(),
                    );
                }
                Err(e) => {
                    history.save_disabled = true;
                    warning = Some(format!(
                        "History file could not be read ({}) and could not be moved aside ({}). It was left as it is and history will not be saved this session.",
                        reason, e
                    ));
                    break;
                }
            }
        }

        (history, warning)
    }

    /// Append a new entry and persist to disk.
    /// Skips if the input is identical to the most recent entry (deduplication).
    pub fn push(&mut self, entry: HistoryEntry) -> Result<()> {
        // Deduplicate consecutive identical inputs
        if let Some(last) = self.entries.last() {
            if last.input == entry.input {
                return Ok(());
            }
        }

        self.entries.push(entry);

        // Trim to max size (keep most recent)
        if self.entries.len() > MAX_HISTORY_ENTRIES {
            let drain_count = self.entries.len() - MAX_HISTORY_ENTRIES;
            self.entries.drain(0..drain_count);
        }

        self.save()?;
        self.nav_index = None; // Reset navigation on new entry
        Ok(())
    }

    /// Fuzzy-search history by input or SQL content.
    /// Returns entries in reverse chronological order (most recent first).
    /// Scoring: exact substring match > word match > character match.
    pub fn search(&self, query: &str) -> Vec<&HistoryEntry> {
        if query.is_empty() {
            return self.entries.iter().rev().take(50).collect();
        }

        let q = query.to_lowercase();
        let mut scored: Vec<(usize, &HistoryEntry)> = self
            .entries
            .iter()
            .filter_map(|e| {
                let input_lower = e.input.to_lowercase();
                let sql_lower = e.sql.to_lowercase();
                let score =
                    Self::fuzzy_score(&input_lower, &q).max(Self::fuzzy_score(&sql_lower, &q));
                if score > 0 {
                    Some((score, e))
                } else {
                    None
                }
            })
            .collect();

        // Sort by score desc, then by recency (index desc)
        scored.sort_by_key(|a| std::cmp::Reverse(a.0));
        scored.into_iter().map(|(_, e)| e).take(50).collect()
    }

    /// Inputs containing `needle` (case-insensitive), newest first, each
    /// distinct input once (its newest copy). An empty needle matches everything.
    pub fn matching_inputs(&self, needle: &str) -> Vec<&str> {
        let n = needle.to_lowercase();
        let mut seen = std::collections::HashSet::new();
        self.entries
            .iter()
            .rev()
            .filter(|e| e.input.to_lowercase().contains(&n))
            .map(|e| e.input.as_str())
            .filter(|input| seen.insert(*input))
            .collect()
    }

    /// Navigate backward through history (older entries).
    /// Returns the input string at the new position, or None if at the start.
    pub fn navigate_back(&mut self, current_input: &str) -> Option<&str> {
        if self.entries.is_empty() {
            return None;
        }

        let new_index = match self.nav_index {
            None => {
                // Start navigation from most recent
                self.entries.len().saturating_sub(1)
            }
            Some(0) => return None, // Already at oldest
            Some(i) => i.saturating_sub(1),
        };

        // Skip entries identical to current input when starting
        if self.nav_index.is_none() && self.entries[new_index].input == current_input {
            if new_index == 0 {
                return None;
            }
            self.nav_index = Some(new_index.saturating_sub(1));
        } else {
            self.nav_index = Some(new_index);
        }

        self.nav_index.map(|i| self.entries[i].input.as_str())
    }

    /// Navigate forward through history (newer entries).
    /// Returns None when back at the current (unsaved) input.
    pub fn navigate_forward(&mut self) -> Option<&str> {
        match self.nav_index {
            None => None,
            Some(i) if i + 1 >= self.entries.len() => {
                self.nav_index = None;
                None // Signal: restore original input
            }
            Some(i) => {
                self.nav_index = Some(i + 1);
                Some(self.entries[i + 1].input.as_str())
            }
        }
    }

    /// Reset navigation state (called when user types new input).
    pub fn reset_navigation(&mut self) {
        self.nav_index = None;
    }

    /// Returns true if we're currently in history navigation mode.
    pub fn is_navigating(&self) -> bool {
        self.nav_index.is_some()
    }

    /// Total number of history entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return the most recent N entries (for display in UI).
    pub fn recent(&self, n: usize) -> Vec<&HistoryEntry> {
        self.entries.iter().rev().take(n).collect()
    }

    fn save(&self) -> Result<()> {
        if self.save_disabled {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&self.entries)?;
        // History can hold names, emails and secrets typed into queries, so
        // write it atomically with private permissions (same as bookmarks).
        write_private(&self.path, &json)?;
        Ok(())
    }

    fn history_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("querywise")
            .join(HISTORY_FILE)
    }

    /// Simple fuzzy scoring:
    /// - 100 points for exact substring match
    /// - 10 points per matching word
    /// - 1 point per matching character (in order)
    fn fuzzy_score(haystack: &str, needle: &str) -> usize {
        if haystack.contains(needle) {
            return 100 + (100 - needle.len().min(100)); // Prefer shorter matches
        }

        let mut score = 0usize;

        // Word-level matching
        for word in needle.split_whitespace() {
            if haystack.contains(word) {
                score += 10;
            }
        }

        // Character-level sequential matching
        let mut hay_chars = haystack.chars();
        for c in needle.chars() {
            if hay_chars.any(|h| h == c) {
                score += 1;
            }
        }

        score
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_history_path(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "qw-history-{}-{}-{}",
            name,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("history.json")
    }

    fn make_entry(input: &str, sql: &str, success: bool) -> HistoryEntry {
        HistoryEntry {
            input: input.to_string(),
            sql: sql.to_string(),
            success,
            row_count: 0,
            execution_time_ms: 10,
            timestamp: Timestamp::now(),
            db_type: "sqlite".to_string(),
        }
    }

    #[test]
    fn test_fuzzy_score_exact_match() {
        let score = QueryHistory::fuzzy_score("select * from users", "users");
        assert!(score >= 100);
    }

    #[test]
    fn test_fuzzy_score_no_match() {
        let score = QueryHistory::fuzzy_score("select * from orders", "xyz123");
        assert_eq!(score, 0);
    }

    #[test]
    fn test_deduplication() {
        let mut h = QueryHistory {
            entries: Vec::new(),
            path: PathBuf::from("/tmp/test_history.json"),
            nav_index: None,
            save_disabled: false,
        };
        h.push(make_entry("show users", "SELECT * FROM users", true))
            .ok();
        h.push(make_entry("show users", "SELECT * FROM users", true))
            .ok();
        assert_eq!(h.len(), 1, "Consecutive duplicates should be deduplicated");
    }

    #[test]
    fn matching_inputs_lists_a_repeated_query_once() {
        let h = QueryHistory {
            entries: vec![
                make_entry("show users", "SELECT * FROM users", true),
                make_entry("count users", "SELECT count(*) FROM users", true),
                make_entry("query 1", "SELECT 1", true),
                make_entry("show users", "SELECT * FROM users", true),
            ],
            path: PathBuf::from("/tmp/test_match_dedup.json"),
            nav_index: None,
            save_disabled: false,
        };
        assert_eq!(
            h.matching_inputs("users"),
            vec!["show users", "count users"]
        );
    }

    #[test]
    fn test_navigation_back_and_forward() {
        let mut h = QueryHistory {
            entries: vec![
                make_entry("query 1", "SELECT 1", true),
                make_entry("query 2", "SELECT 2", true),
                make_entry("query 3", "SELECT 3", true),
            ],
            path: PathBuf::from("/tmp/test_nav.json"),
            nav_index: None,
            save_disabled: false,
        };

        assert_eq!(h.navigate_back(""), Some("query 3"));
        assert_eq!(h.navigate_back(""), Some("query 2"));
        assert_eq!(h.navigate_forward(), Some("query 3"));
        assert_eq!(h.navigate_forward(), None); // back to current
    }

    #[test]
    fn test_search_returns_relevant_results() {
        let h = QueryHistory {
            entries: vec![
                make_entry("show all users", "SELECT * FROM users", true),
                make_entry(
                    "count orders today",
                    "SELECT COUNT(*) FROM orders WHERE date = TODAY()",
                    true,
                ),
                make_entry(
                    "find active users",
                    "SELECT * FROM users WHERE active = 1",
                    true,
                ),
            ],
            path: PathBuf::from("/tmp/test_search.json"),
            nav_index: None,
            save_disabled: false,
        };

        let results = h.search("users");
        assert!(!results.is_empty());
        // Search is fuzzy, so weaker matches may trail; the exact matches must come first.
        assert!(results.len() >= 2);
        assert!(results[..2]
            .iter()
            .all(|e| e.input.contains("users") || e.sql.contains("users")));
    }

    #[test]
    fn test_max_history_size() {
        let mut h = QueryHistory {
            entries: Vec::new(),
            path: PathBuf::from("/tmp/test_max.json"),
            nav_index: None,
            save_disabled: false,
        };
        for i in 0..=MAX_HISTORY_ENTRIES + 10 {
            let _ = h.push(make_entry(&format!("query {}", i), "SELECT 1", true));
        }
        assert!(h.len() <= MAX_HISTORY_ENTRIES);
    }

    #[cfg(unix)]
    #[test]
    fn push_writes_history_with_private_mode() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_history_path("mode");
        let mut h = QueryHistory {
            entries: Vec::new(),
            path: path.clone(),
            nav_index: None,
            save_disabled: false,
        };

        h.push(make_entry("email me", "SELECT 'a@b.com'", true))
            .unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "history must not be readable by other users");
    }

    #[cfg(unix)]
    #[test]
    fn leftover_wide_temp_file_is_fixed_to_private_mode() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_history_path("tmp-mode");
        let mut tmp_name = path.as_os_str().to_owned();
        tmp_name.push(format!(".{}.tmp", std::process::id()));
        let tmp = PathBuf::from(tmp_name);
        std::fs::write(&tmp, "leftover").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o666)).unwrap();

        let mut h = QueryHistory {
            entries: Vec::new(),
            path: path.clone(),
            nav_index: None,
            save_disabled: false,
        };
        h.push(make_entry("query", "SELECT 1", true)).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "leftover temp file must be tightened");
        assert!(!tmp.exists(), "temp file must be consumed by the rename");
    }

    #[test]
    fn existing_history_file_still_loads() {
        let path = temp_history_path("load");
        let mut h = QueryHistory {
            entries: Vec::new(),
            path: path.clone(),
            nav_index: None,
            save_disabled: false,
        };
        h.push(make_entry("show users", "SELECT * FROM users", true))
            .unwrap();

        let loaded = QueryHistory::load_from(path);
        let recent = loaded.recent(1);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].input, "show users");
        assert_eq!(recent[0].sql, "SELECT * FROM users");
    }

    fn backups_of(path: &std::path::Path) -> Vec<PathBuf> {
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .map(|e| e.path())
            .collect()
    }

    #[test]
    fn corrupt_file_is_set_aside_not_overwritten() {
        let path = temp_history_path("corrupt");
        std::fs::write(&path, "{ not json").unwrap();

        let mut h = QueryHistory::load_from(path.clone());
        assert_eq!(h.len(), 0);
        h.push(make_entry("q", "SELECT 1", true)).unwrap();

        let backups = backups_of(&path);
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read_to_string(&backups[0]).unwrap(), "{ not json");
        assert_eq!(QueryHistory::load_from(path).len(), 1);
    }

    #[test]
    fn second_corrupt_file_does_not_replace_the_first_backup() {
        let path = temp_history_path("twice");
        std::fs::write(&path, "first bad").unwrap();
        QueryHistory::load_from(path.clone());
        std::fs::write(&path, "second bad").unwrap();
        QueryHistory::load_from(path.clone());
        let mut contents: Vec<String> = backups_of(&path)
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect();
        contents.sort();
        assert_eq!(contents, vec!["first bad", "second bad"]);
    }

    #[test]
    fn invalid_utf8_file_is_kept_too() {
        let path = temp_history_path("utf8");
        std::fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        let mut h = QueryHistory::load_from(path.clone());
        h.push(make_entry("q", "SELECT 1", true)).unwrap();
        let backups = backups_of(&path);
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).unwrap(), vec![0xff, 0xfe, 0x00]);
    }

    #[test]
    fn missing_file_starts_empty_without_backup() {
        let path = temp_history_path("missing");
        let h = QueryHistory::load_from(path.clone());
        assert_eq!(h.len(), 0);
        assert!(backups_of(&path).is_empty());
    }

    #[test]
    fn unreadable_file_is_left_untouched_and_not_saved_over() {
        // A directory at the history path: reading fails with something
        // other than NotFound or bad content.
        let path = temp_history_path("unreadable");
        std::fs::create_dir(&path).unwrap();
        let mut h = QueryHistory::load_from(path.clone());
        let _ = h.push(make_entry("q", "SELECT 1", true));
        assert!(path.is_dir(), "the unreadable path must not be replaced");
        assert!(backups_of(&path).is_empty());
        assert!(h.save_disabled, "saving must be switched off");
    }

    #[cfg(unix)]
    fn make_unreadable(path: &std::path::Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Running as root ignores the mode: then this test cannot apply.
        std::fs::read(path).is_err()
    }

    #[cfg(unix)]
    #[test]
    fn permission_denied_file_is_not_saved_over() {
        let path = temp_history_path("denied");
        std::fs::write(&path, "precious").unwrap();
        if !make_unreadable(&path) {
            return;
        }
        let (mut h, warning) = QueryHistory::load_from_with_warning(path.clone());
        assert!(h.save_disabled);
        assert!(warning.unwrap().contains("will not be saved"));
        h.push(make_entry("q", "SELECT 1", true)).unwrap();
        // Restore access to inspect the bytes.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "precious");
        assert!(backups_of(&path).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn corrupt_file_that_cannot_be_moved_is_not_saved_over() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_history_path("nomove");
        std::fs::write(&path, "{ not json").unwrap();
        let dir = path.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let probe = dir.join("probe");
        let writable = std::fs::write(&probe, "x").is_ok();
        if writable {
            // Running as root: the read-only directory is not enforced.
            let _ = std::fs::remove_file(&probe);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let (mut h, warning) = QueryHistory::load_from_with_warning(path.clone());
        let _ = h.push(make_entry("q", "SELECT 1", true));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(h.save_disabled);
        let warning = warning.unwrap();
        assert!(warning.contains("could not be moved aside"), "{warning}");
        assert!(warning.contains("will not be saved"), "{warning}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
        assert!(backups_of(&path).is_empty());
    }

    #[test]
    fn warning_does_not_quote_file_contents() {
        let path = temp_history_path("secret");
        std::fs::write(&path, r#"[{"input": "SELECT secret FROM t"}]"#).unwrap();
        let (_, warning) = QueryHistory::load_from_with_warning(path.clone());
        let warning = warning.unwrap();
        assert!(!warning.contains("SELECT secret"), "{warning}");
        assert!(warning.contains("line 1"), "{warning}");

        let path = temp_history_path("secret-type");
        std::fs::write(&path, r#"["hunter2-password"]"#).unwrap();
        let (_, warning) = QueryHistory::load_from_with_warning(path);
        assert!(!warning.unwrap().contains("hunter2"));
    }

    #[test]
    fn invalid_utf8_warning_says_so() {
        let path = temp_history_path("utf8-warn");
        std::fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        let (_, warning) = QueryHistory::load_from_with_warning(path);
        assert!(warning.unwrap().contains("not valid UTF-8"));
    }

    #[test]
    fn corrupt_file_gives_a_warning_naming_the_backup() {
        let path = temp_history_path("warn");
        std::fs::write(&path, "{ not json").unwrap();
        let (_, warning) = QueryHistory::load_from_with_warning(path);
        assert!(warning.unwrap().contains("corrupt-"));
    }

    #[test]
    fn valid_and_missing_files_give_no_warning() {
        let path = temp_history_path("nowarn");
        let (_, w) = QueryHistory::load_from_with_warning(path.clone());
        assert!(w.is_none());
        let mut h = QueryHistory::load_from(path.clone());
        h.push(make_entry("q", "SELECT 1", true)).unwrap();
        let (h, w) = QueryHistory::load_from_with_warning(path);
        assert!(w.is_none());
        assert_eq!(h.len(), 1);
    }

    #[test]
    fn unreadable_file_warns_and_disables_saving() {
        let path = temp_history_path("unreadable-warn");
        std::fs::create_dir(&path).unwrap();
        let (h, warning) = QueryHistory::load_from_with_warning(path);
        assert!(warning.unwrap().contains("will not be saved"));
        assert!(h.save_disabled);
    }

    // Compatibility guard: history.json files written by earlier releases
    // (timestamps from the old date library) must still load with the same
    // instants, and what we write back must stay readable by those releases.
    const FIXTURE: &str = include_str!("../../tests/fixtures/history_chrono.json");

    fn instant_nanos(e: &HistoryEntry) -> i128 {
        e.timestamp.as_nanosecond()
    }

    fn parse_nanos(s: &str) -> i128 {
        s.parse::<Timestamp>().unwrap().as_nanosecond()
    }

    #[test]
    fn old_history_file_loads_with_same_instants() {
        let path = temp_history_path("compat");
        std::fs::write(&path, FIXTURE).unwrap();
        let h = QueryHistory::load_from(path);
        assert_eq!(h.len(), 5, "every fixture entry must load");
        let got: Vec<i128> = h.entries.iter().map(instant_nanos).collect();
        assert_eq!(got[0], got[1]);
        assert_eq!(got[1], got[2]);
        assert_eq!(got[0], 1_772_337_615_123_456_789);
        assert_eq!(got[3], 1_772_357_415_000_000_000);
        assert_eq!(got[4] % 1_000_000_000, 699_361_478);
    }

    #[test]
    fn resaved_history_is_still_rfc3339_with_same_instants() {
        let path = temp_history_path("compat-resave");
        std::fs::write(&path, FIXTURE).unwrap();
        let mut h = QueryHistory::load_from(path.clone());
        h.push(make_entry("one more", "SELECT 99", true)).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let orig: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        for (new, old) in raw.as_array().unwrap().iter().zip(orig.as_array().unwrap()) {
            let n = new["timestamp"].as_str().unwrap();
            let o = old["timestamp"].as_str().unwrap();
            assert_eq!(parse_nanos(n), parse_nanos(o), "{n} vs {o}");
        }
        assert_eq!(raw.as_array().unwrap().len(), 6);
    }

    #[test]
    fn second_changed_disables_saving_and_leaves_the_file() {
        let path = temp_history_path("changed-twice");
        std::fs::write(&path, "{ not json").unwrap();
        let calls = std::cell::Cell::new(0);
        let (h, warning) = QueryHistory::load_with(path.clone(), &|_, _| {
            calls.set(calls.get() + 1);
            Ok(SetAside::Changed)
        });
        assert_eq!(calls.get(), 2);
        assert!(h.save_disabled);
        assert!(warning.unwrap().contains("kept changing"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn gone_ends_the_load_quietly() {
        let path = temp_history_path("gone");
        std::fs::write(&path, "{ not json").unwrap();
        let calls = std::cell::Cell::new(0);
        let (h, warning) = QueryHistory::load_with(path, &|_, _| {
            calls.set(calls.get() + 1);
            Ok(SetAside::Gone)
        });
        assert_eq!(calls.get(), 1);
        assert!(!h.save_disabled);
        assert!(warning.is_none());
        assert_eq!(h.len(), 0);
    }

    #[test]
    fn unreadable_file_on_the_second_pass_disables_saving() {
        let path = temp_history_path("reload-error");
        std::fs::write(&path, "{ not json").unwrap();
        // After the first Changed, the path becomes a directory: the reload
        // fails with an error that is not NotFound.
        let (h, warning) = QueryHistory::load_with(path.clone(), &|p, _| {
            std::fs::remove_file(p).unwrap();
            std::fs::create_dir(p).unwrap();
            Ok(SetAside::Changed)
        });
        assert!(h.save_disabled);
        assert!(warning.unwrap().contains("could not be read"));
        assert!(path.is_dir());
    }
}
