// src/db/bookmarks.rs
//
// Query bookmarks for QueryWise.
//
// Save frequently used queries with labels for quick recall.
// Persisted to ~/.config/querywise/bookmarks.json.
// Addresses GitHub issue #6.

use anyhow::{Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::db::fsutil::{parse_error_location, set_aside_corrupt, write_private, SetAside};

const MAX_BOOKMARKS: usize = 100;

/// A single bookmarked query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bookmark {
    /// User-defined label for the bookmark
    pub label: String,
    /// The SQL query or natural language question
    pub query: String,
    /// Optional database/connection identifier
    pub database: Option<String>,
    /// When the bookmark was created
    pub created_at: Timestamp,
    /// How many times the bookmark has been used
    pub use_count: u64,
    /// When it was last used
    pub last_used: Option<Timestamp>,
}

impl Bookmark {
    pub fn new(label: String, query: String, database: Option<String>) -> Self {
        Self {
            label,
            query,
            database,
            created_at: Timestamp::now(),
            use_count: 0,
            last_used: None,
        }
    }

    /// Record a use of this bookmark.
    pub fn record_use(&mut self) {
        self.use_count += 1;
        self.last_used = Some(Timestamp::now());
    }
}

/// Manager for query bookmarks with persistence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookmarkManager {
    bookmarks: Vec<Bookmark>,
    #[serde(skip)]
    file_path: Option<PathBuf>,
}

impl BookmarkManager {
    /// Create a new BookmarkManager that persists to the default config directory.
    pub fn new() -> Result<Self> {
        Self::load().map(|(manager, _warning)| manager)
    }

    /// Like `new`, but also returns a warning to show the user when an
    /// unreadable bookmarks file had to be set aside.
    pub fn load() -> Result<(Self, Option<String>)> {
        let config_dir = dirs::config_dir()
            .context("Could not find config directory")?
            .join("querywise");

        std::fs::create_dir_all(&config_dir).context("Could not create config directory")?;
        Self::load_from(config_dir.join("bookmarks.json"))
    }

    /// Load bookmarks from `file_path`. If the file exists but does not parse,
    /// it is renamed to `<name>.corrupt-<timestamp>` (never overwritten) and a
    /// warning is returned alongside an empty manager.
    pub fn load_from(file_path: PathBuf) -> Result<(Self, Option<String>)> {
        Self::load_with(file_path, &set_aside_corrupt)
    }

    /// `load_from` with the set-aside step injectable, so tests can drive the
    /// retry branches.
    fn load_with(
        file_path: PathBuf,
        set_aside: &dyn Fn(&Path, &[u8]) -> std::io::Result<SetAside>,
    ) -> Result<(Self, Option<String>)> {
        let mut manager = Self {
            bookmarks: Vec::new(),
            file_path: Some(file_path.clone()),
        };
        let mut warning = None;

        // A second pass only happens when another instance changed the file
        // between our read and the set-aside.
        for attempt in 0..2 {
            let data = match std::fs::read(&file_path) {
                Ok(data) => data,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(e).context("Could not read bookmarks file"),
            };
            let e = match serde_json::from_slice::<Vec<Bookmark>>(&data) {
                Ok(saved) => {
                    manager.bookmarks = saved;
                    break;
                }
                Err(e) => e,
            };
            match set_aside(&file_path, &data)
                .context("Could not set aside the corrupt bookmarks file")?
            {
                SetAside::Moved(backup) => {
                    warning = Some(format!(
                        "Bookmarks file could not be read ({}). Moved it to {} and started empty.",
                        parse_error_location(&e),
                        backup.display()
                    ));
                    break;
                }
                SetAside::Gone => break,
                SetAside::Changed if attempt == 0 => continue,
                SetAside::Changed => anyhow::bail!(
                    "Bookmarks file kept changing while it was loaded; it was left as it is"
                ),
            }
        }

        Ok((manager, warning))
    }

    /// Create an in-memory manager (for testing).
    pub fn in_memory() -> Self {
        Self {
            bookmarks: Vec::new(),
            file_path: None,
        }
    }

    /// Add a new bookmark. Returns an error if the label already exists.
    pub fn add(&mut self, label: String, query: String, database: Option<String>) -> Result<()> {
        if self.bookmarks.len() >= MAX_BOOKMARKS {
            anyhow::bail!(
                "Maximum of {} bookmarks reached. Remove some first.",
                MAX_BOOKMARKS
            );
        }

        if self.bookmarks.iter().any(|b| b.label == label) {
            anyhow::bail!("Bookmark with label '{}' already exists. Use a different label or remove it first.", label);
        }

        let bookmark = Bookmark::new(label, query, database);
        self.bookmarks.push(bookmark);
        self.save()?;
        Ok(())
    }

    /// Remove a bookmark by label.
    pub fn remove(&mut self, label: &str) -> Result<Bookmark> {
        let idx = self
            .bookmarks
            .iter()
            .position(|b| b.label == label)
            .context(format!("No bookmark with label '{}'", label))?;

        let removed = self.bookmarks.remove(idx);
        self.save()?;
        Ok(removed)
    }

    /// Get a bookmark by label and record its use.
    pub fn get_and_use(&mut self, label: &str) -> Option<String> {
        if let Some(bookmark) = self.bookmarks.iter_mut().find(|b| b.label == label) {
            bookmark.record_use();
            let query = bookmark.query.clone();
            let _ = self.save(); // best-effort save
            Some(query)
        } else {
            None
        }
    }

    /// Get a bookmark by index (for TUI list selection) and record its use.
    pub fn get_by_index(&mut self, index: usize) -> Option<String> {
        if let Some(bookmark) = self.bookmarks.get_mut(index) {
            bookmark.record_use();
            let query = bookmark.query.clone();
            let _ = self.save();
            Some(query)
        } else {
            None
        }
    }

    /// List all bookmarks.
    pub fn list(&self) -> &[Bookmark] {
        &self.bookmarks
    }

    /// Search bookmarks by label or query content.
    pub fn search(&self, query: &str) -> Vec<&Bookmark> {
        let query_lower = query.to_lowercase();
        self.bookmarks
            .iter()
            .filter(|b| {
                b.label.to_lowercase().contains(&query_lower)
                    || b.query.to_lowercase().contains(&query_lower)
            })
            .collect()
    }

    /// Get bookmarks sorted by most frequently used.
    pub fn most_used(&self, limit: usize) -> Vec<&Bookmark> {
        let mut sorted: Vec<&Bookmark> = self.bookmarks.iter().collect();
        sorted.sort_by_key(|a| std::cmp::Reverse(a.use_count));
        sorted.truncate(limit);
        sorted
    }

    /// Get the number of bookmarks.
    pub fn count(&self) -> usize {
        self.bookmarks.len()
    }

    /// Format bookmarks for TUI display.
    pub fn format_list(&self) -> Vec<String> {
        if self.bookmarks.is_empty() {
            return vec![
                "  No bookmarks saved. Use :bookmark <label> to save the last query.".to_string(),
            ];
        }

        let mut lines = Vec::new();
        for (i, b) in self.bookmarks.iter().enumerate() {
            let truncated_query = if b.query.chars().count() > 60 {
                format!("{}...", b.query.chars().take(57).collect::<String>())
            } else {
                b.query.clone()
            };
            lines.push(format!(
                "  [{}] {} — {} (used {} times)",
                i + 1,
                b.label,
                truncated_query,
                b.use_count,
            ));
        }
        lines
    }

    /// Save bookmarks to disk.
    fn save(&self) -> Result<()> {
        if let Some(ref path) = self.file_path {
            let data = serde_json::to_string_pretty(&self.bookmarks)
                .context("Could not serialize bookmarks")?;
            write_private(path, &data).context("Could not write bookmarks file")?;
        }
        Ok(())
    }
}

impl Default for BookmarkManager {
    fn default() -> Self {
        Self::in_memory()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add_and_list() {
        let mut mgr = BookmarkManager::in_memory();
        mgr.add(
            "active-users".into(),
            "SELECT * FROM users WHERE active = true".into(),
            None,
        )
        .unwrap();
        assert_eq!(mgr.count(), 1);
        assert_eq!(mgr.list()[0].label, "active-users");
    }

    #[test]
    fn test_duplicate_label_rejected() {
        let mut mgr = BookmarkManager::in_memory();
        mgr.add("test".into(), "SELECT 1".into(), None).unwrap();
        assert!(mgr.add("test".into(), "SELECT 2".into(), None).is_err());
    }

    #[test]
    fn test_remove() {
        let mut mgr = BookmarkManager::in_memory();
        mgr.add("to-remove".into(), "SELECT 1".into(), None)
            .unwrap();
        let removed = mgr.remove("to-remove").unwrap();
        assert_eq!(removed.label, "to-remove");
        assert_eq!(mgr.count(), 0);
    }

    #[test]
    fn test_remove_nonexistent() {
        let mut mgr = BookmarkManager::in_memory();
        assert!(mgr.remove("nope").is_err());
    }

    #[test]
    fn test_get_and_use() {
        let mut mgr = BookmarkManager::in_memory();
        mgr.add("test".into(), "SELECT 1".into(), None).unwrap();

        let query = mgr.get_and_use("test");
        assert_eq!(query, Some("SELECT 1".to_string()));
        assert_eq!(mgr.list()[0].use_count, 1);

        mgr.get_and_use("test");
        assert_eq!(mgr.list()[0].use_count, 2);
    }

    #[test]
    fn test_search() {
        let mut mgr = BookmarkManager::in_memory();
        mgr.add(
            "users-active".into(),
            "SELECT * FROM users WHERE active = true".into(),
            None,
        )
        .unwrap();
        mgr.add(
            "orders-total".into(),
            "SELECT SUM(total) FROM orders".into(),
            None,
        )
        .unwrap();

        let results = mgr.search("users");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].label, "users-active");

        let results = mgr.search("SELECT");
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn test_most_used() {
        let mut mgr = BookmarkManager::in_memory();
        mgr.add("a".into(), "SELECT 1".into(), None).unwrap();
        mgr.add("b".into(), "SELECT 2".into(), None).unwrap();

        mgr.get_and_use("a");
        mgr.get_and_use("b");
        mgr.get_and_use("b");
        mgr.get_and_use("b");

        let top = mgr.most_used(1);
        assert_eq!(top[0].label, "b");
        assert_eq!(top[0].use_count, 3);
    }

    #[test]
    fn test_max_bookmarks() {
        let mut mgr = BookmarkManager::in_memory();
        for i in 0..MAX_BOOKMARKS {
            mgr.add(format!("bm-{}", i), format!("SELECT {}", i), None)
                .unwrap();
        }
        assert!(mgr
            .add("one-too-many".into(), "SELECT 999".into(), None)
            .is_err());
    }

    #[test]
    fn test_format_list_empty() {
        let mgr = BookmarkManager::in_memory();
        let lines = mgr.format_list();
        assert!(lines[0].contains("No bookmarks"));
    }

    #[test]
    fn test_get_by_index() {
        let mut mgr = BookmarkManager::in_memory();
        mgr.add("first".into(), "SELECT 1".into(), None).unwrap();
        mgr.add("second".into(), "SELECT 2".into(), None).unwrap();

        assert_eq!(mgr.get_by_index(0), Some("SELECT 1".to_string()));
        assert_eq!(mgr.get_by_index(1), Some("SELECT 2".to_string()));
        assert_eq!(mgr.get_by_index(99), None);
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "qw-bm-{}-{}-{}",
            name,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("bookmarks.json")
    }

    #[test]
    fn corrupt_file_is_set_aside_not_overwritten() {
        let path = temp_file("corrupt");
        std::fs::write(&path, "{ not json").unwrap();

        let (mut mgr, warning) = BookmarkManager::load_from(path.clone()).unwrap();
        assert!(warning.unwrap().contains("corrupt-"));
        assert_eq!(mgr.count(), 0);

        mgr.add("a".into(), "SELECT 1".into(), None).unwrap();
        let backups: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            std::fs::read_to_string(backups[0].path()).unwrap(),
            "{ not json"
        );
    }

    #[test]
    fn warning_does_not_quote_file_contents() {
        let path = temp_file("secret");
        std::fs::write(&path, r#"["hunter2-password"]"#).unwrap();
        let (_, warning) = BookmarkManager::load_from(path).unwrap();
        let warning = warning.unwrap();
        assert!(!warning.contains("hunter2"), "{warning}");
        assert!(warning.contains("line 1"), "{warning}");
    }

    #[test]
    fn second_corrupt_file_does_not_replace_the_first_backup() {
        let path = temp_file("twice");
        std::fs::write(&path, "first bad").unwrap();
        BookmarkManager::load_from(path.clone()).unwrap();
        std::fs::write(&path, "second bad").unwrap();
        BookmarkManager::load_from(path.clone()).unwrap();
        let mut contents: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        contents.sort();
        assert_eq!(contents, vec!["first bad", "second bad"]);
    }

    #[test]
    fn save_leaves_no_temp_file_behind() {
        let path = temp_file("tmp");
        let (mut mgr, _) = BookmarkManager::load_from(path.clone()).unwrap();
        mgr.add("a".into(), "SELECT 1".into(), None).unwrap();
        let leftovers = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn failed_save_removes_its_temp_file() {
        let path = temp_file("failsave");
        // Renaming a file over a directory fails, after the temp file exists.
        std::fs::create_dir(&path).unwrap();
        assert!(write_private(&path, "[]").is_err());
        let leftovers = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn valid_file_loads_without_warning() {
        let path = temp_file("valid");
        let (mut mgr, _) = BookmarkManager::load_from(path.clone()).unwrap();
        mgr.add("a".into(), "SELECT 1".into(), None).unwrap();
        let (again, warning) = BookmarkManager::load_from(path).unwrap();
        assert!(warning.is_none());
        assert_eq!(again.count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn file_is_private_even_if_it_existed_with_wider_mode() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_file("mode");
        std::fs::write(&path, "[]").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (mut mgr, _) = BookmarkManager::load_from(path.clone()).unwrap();
        mgr.add("a".into(), "SELECT 1".into(), None).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn empty_hint_names_the_real_command() {
        let lines = BookmarkManager::in_memory().format_list();
        assert!(lines[0].contains(":bookmark <label>"));
    }

    // Compatibility guard: bookmarks written by earlier releases keep loading
    // and are written back in a format those releases can read.
    #[test]
    fn old_bookmarks_file_loads_and_resaves_same_instants() {
        let dir = std::env::temp_dir().join(format!("qw-bm-compat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bookmarks.json");
        let old = r#"[{"label":"a","query":"SELECT 1","database":null,
            "created_at":"2026-03-01T04:00:15.123456789Z","use_count":2,
            "last_used":"2026-03-02T10:00:00Z"}]"#;
        std::fs::write(&path, old).unwrap();
        let (mut mgr, warning) = BookmarkManager::load_from(path.clone()).unwrap();
        assert!(warning.is_none());
        assert_eq!(mgr.count(), 1);
        mgr.add("b".into(), "SELECT 2".into(), None).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let first = &raw[0];
        let created = first["created_at"].as_str().unwrap();
        assert_eq!(created, "2026-03-01T04:00:15.123456789Z");
        assert_eq!(first["last_used"].as_str().unwrap(), "2026-03-02T10:00:00Z");
        assert!(raw[1]["created_at"].as_str().unwrap().ends_with('Z'));
        assert!(raw[1]["last_used"].is_null());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn second_changed_is_an_error_and_leaves_the_file() {
        let path = temp_file("changed-twice");
        std::fs::write(&path, "{ not json").unwrap();
        let calls = std::cell::Cell::new(0);
        let err = BookmarkManager::load_with(path.clone(), &|_, _| {
            calls.set(calls.get() + 1);
            Ok(SetAside::Changed)
        })
        .expect_err("must fail");
        assert_eq!(calls.get(), 2);
        assert!(err.to_string().contains("kept changing"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn gone_gives_an_empty_manager_without_a_warning() {
        let path = temp_file("gone");
        std::fs::write(&path, "{ not json").unwrap();
        let (mgr, warning) = BookmarkManager::load_with(path, &|_, _| Ok(SetAside::Gone)).unwrap();
        assert!(warning.is_none());
        assert_eq!(mgr.count(), 0);
    }

    #[test]
    fn unreadable_file_on_the_second_pass_is_an_error() {
        let path = temp_file("reload-error");
        std::fs::write(&path, "{ not json").unwrap();
        let err = BookmarkManager::load_with(path.clone(), &|p, _| {
            std::fs::remove_file(p).unwrap();
            std::fs::create_dir(p).unwrap();
            Ok(SetAside::Changed)
        })
        .expect_err("must fail");
        assert!(
            err.to_string().contains("Could not read bookmarks file"),
            "{err}"
        );
    }
}
