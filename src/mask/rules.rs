//! Mask rules from config.toml: which columns to hide, and how.
//!
//! ```toml
//! [[mask]]
//! schema  = "public"            # optional, glob
//! table   = "users"             # required, glob
//! columns = ["email", "phone*"] # required, non-empty, globs
//! mode    = "redact"            # redact (default) | hash | partial
//! keep    = 4                   # partial only: trailing characters kept, 1..=8
//! ```
//!
//! Globs know `*` and `?` and compare case-insensitively against names from
//! the catalog. Every mistake in how a rule is written is an error, because a
//! rule that silently does not apply is a leak. A rule that is well formed
//! but matches nothing in the connected database cannot be told from one
//! meant for another database: [`MaskConfig::unmatched`] lists those so the
//! caller can warn.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// How one masked column is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskMode {
    /// `***`
    Redact,
    /// `h:` and 12 hex characters of a keyed hash: equal values match.
    Hash,
    /// `***` and the last `n` characters (only for values of at least `2n`).
    Partial(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RawMode {
    Redact,
    Hash,
    Partial,
}

/// One `[[mask]]` table as written in config.toml.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawMaskRule {
    pub schema: Option<String>,
    pub table: String,
    pub columns: Vec<String>,
    pub mode: Option<RawMode>,
    pub keep: Option<i64>,
}

/// What `mask_filters` does with a query that uses a masked column to filter
/// or sort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MaskFilters {
    Refuse,
    Allow,
}

/// A name pattern with `*` (any run) and `?` (one character), case-insensitive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glob(Vec<char>);

impl Glob {
    pub fn new(pattern: &str) -> Self {
        Glob(pattern.chars().flat_map(char::to_lowercase).collect())
    }

    /// The pattern, lower-cased.
    pub fn text(&self) -> String {
        self.0.iter().collect()
    }

    pub fn matches(&self, name: &str) -> bool {
        let text: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
        let (p, t) = (&self.0, &text);
        let (mut pi, mut ti) = (0, 0);
        let (mut star, mut mark) = (None, 0);
        while ti < t.len() {
            if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) && p[pi] != '*' {
                pi += 1;
                ti += 1;
            } else if pi < p.len() && p[pi] == '*' {
                star = Some(pi);
                mark = ti;
                pi += 1;
            } else if let Some(s) = star {
                pi = s + 1;
                mark += 1;
                ti = mark;
            } else {
                return false;
            }
        }
        while pi < p.len() && p[pi] == '*' {
            pi += 1;
        }
        pi == p.len()
    }
}

#[derive(Debug, Clone)]
pub struct MaskRule {
    pub schema: Option<Glob>,
    pub table: Glob,
    pub columns: Vec<Glob>,
    pub mode: MaskMode,
}

/// The validated masking policy. `MaskConfig::default()` has no rules, which
/// switches the whole feature off.
#[derive(Debug, Clone)]
pub struct MaskConfig {
    pub rules: Vec<MaskRule>,
    pub filters: MaskFilters,
    /// Relations (`table` or `schema.table`, globs) outside the catalog that
    /// are known to hold nothing sensitive.
    pub trusted_relations: Vec<(Option<Glob>, Glob)>,
    /// Lower-case names of extra functions that only transform arguments.
    pub trusted_functions: HashSet<String>,
}

impl Default for MaskConfig {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            filters: MaskFilters::Refuse,
            trusted_relations: Vec::new(),
            trusted_functions: HashSet::new(),
        }
    }
}

fn combine(a: Option<MaskMode>, b: MaskMode) -> Option<MaskMode> {
    match a {
        None => Some(b),
        Some(x) if x == b => Some(x),
        // Two rules disagree: the stricter reading wins.
        Some(_) => Some(MaskMode::Redact),
    }
}

impl MaskConfig {
    pub fn is_active(&self) -> bool {
        !self.rules.is_empty()
    }

    fn table_matches(rule: &MaskRule, schema: Option<&str>, table: &str) -> bool {
        if !rule.table.matches(table) {
            return false;
        }
        match (&rule.schema, schema) {
            (None, _) => true,
            (Some(g), Some(s)) => g.matches(s),
            // SQLite has no schemas; its only one is called "main".
            (Some(g), None) => g.matches("main"),
        }
    }

    /// The mode for `schema.table.column`, if any rule covers it.
    pub fn mode_for(&self, schema: Option<&str>, table: &str, column: &str) -> Option<MaskMode> {
        let mut out = None;
        for r in &self.rules {
            if Self::table_matches(r, schema, table) && r.columns.iter().any(|g| g.matches(column))
            {
                out = combine(out, r.mode);
            }
        }
        out
    }

    /// The mode for one column of a table of the loaded schema.
    ///
    /// A rule that names the column decides. Beyond that, a generated
    /// column of a table that has any masked column is redacted: its value
    /// is computed from other columns of the row, possibly a masked one
    /// (`g TEXT AS (email)`), and its expression is not analysed.
    pub fn column_mode(
        &self,
        table: &crate::db::TableInfo,
        column: &crate::db::ColumnInfo,
    ) -> Option<MaskMode> {
        let schema = table.schema.as_deref();
        let by_rule = self.mode_for(schema, &table.name, &column.name);
        if by_rule.is_some() || !column.generated {
            return by_rule;
        }
        table
            .columns
            .iter()
            .any(|c| self.mode_for(schema, &table.name, &c.name).is_some())
            .then_some(MaskMode::Redact)
    }

    /// The mode for a column of a relation the user marked trusted: the
    /// rules that name the relation, and every rule that names a column like
    /// this one in any table. A trusted view is trusted not to compute
    /// anything sensitive; a column it passes through under its own name is
    /// still that column.
    pub fn mode_for_trusted(
        &self,
        schema: Option<&str>,
        table: &str,
        column: &str,
    ) -> Option<MaskMode> {
        match (
            self.mode_for(schema, table, column),
            self.mode_for_name(column),
        ) {
            (Some(a), Some(b)) => combine(Some(a), b),
            (a, b) => a.or(b),
        }
    }

    /// The mode for a column of that name in any table (used where the table
    /// is not known).
    pub fn mode_for_name(&self, column: &str) -> Option<MaskMode> {
        let mut out = None;
        for r in &self.rules {
            if r.columns.iter().any(|g| g.matches(column)) {
                out = combine(out, r.mode);
            }
        }
        out
    }

    /// One line for every rule, or column pattern of a rule, that matches
    /// nothing in `schema`: such a rule masks nothing in this database, which
    /// is what a misspelt name looks like.
    pub fn unmatched(&self, schema: &crate::db::SchemaInfo) -> Vec<String> {
        let mut out = Vec::new();
        for (i, r) in self.rules.iter().enumerate() {
            let n = i + 1;
            let tables: Vec<_> = schema
                .tables
                .iter()
                .filter(|t| Self::table_matches(r, t.schema.as_deref(), &t.name))
                .collect();
            if tables.is_empty() {
                let schema_part = match &r.schema {
                    Some(s) => format!("schema = \"{}\", ", s.text()),
                    None => String::new(),
                };
                out.push(format!(
                    "[[mask]] #{n} ({schema_part}table = \"{}\") matches no table in this \
                     database, so it masks nothing here. Check the spelling.",
                    r.table.text()
                ));
                continue;
            }
            for g in &r.columns {
                let hit = tables
                    .iter()
                    .any(|t| t.columns.iter().any(|c| g.matches(&c.name)));
                if !hit {
                    out.push(format!(
                        "[[mask]] #{n} (table = \"{}\"): the column pattern \"{}\" matches no \
                         column, so it masks nothing here. Check the spelling.",
                        r.table.text(),
                        g.text()
                    ));
                }
            }
        }
        out
    }

    pub fn is_trusted_relation(&self, schema: Option<&str>, table: &str) -> bool {
        self.trusted_relations.iter().any(|(s, t)| {
            t.matches(table)
                && match (s, schema) {
                    (None, _) => true,
                    (Some(g), Some(x)) => g.matches(x),
                    (Some(_), None) => false,
                }
        })
    }
}

/// Everything wrong with the rules, as one message (config key names only,
/// never values from the file).
pub fn resolve(
    rules: &[RawMaskRule],
    filters: Option<MaskFilters>,
    trusted_relations: &[String],
    trusted_functions: &[String],
) -> Result<MaskConfig, String> {
    let mut out = MaskConfig {
        filters: filters.unwrap_or(MaskFilters::Refuse),
        ..MaskConfig::default()
    };
    for (i, r) in rules.iter().enumerate() {
        let n = i + 1;
        if r.table.trim().is_empty() {
            return Err(format!("[[mask]] #{n}: `table` is empty"));
        }
        if r.schema.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return Err(format!("[[mask]] #{n}: `schema` is empty"));
        }
        if r.columns.is_empty() {
            return Err(format!("[[mask]] #{n}: `columns` must not be empty"));
        }
        if r.columns.iter().any(|c| c.trim().is_empty()) {
            return Err(format!("[[mask]] #{n}: `columns` has an empty name"));
        }
        let mode = match (r.mode.unwrap_or(RawMode::Redact), r.keep) {
            (RawMode::Partial, Some(k)) if (1..=8).contains(&k) => MaskMode::Partial(k as u8),
            (RawMode::Partial, Some(_)) => {
                return Err(format!("[[mask]] #{n}: `keep` must be 1 to 8"));
            }
            (RawMode::Partial, None) => {
                return Err(format!(
                    "[[mask]] #{n}: mode \"partial\" needs `keep` (1 to 8)"
                ));
            }
            (_, Some(_)) => {
                return Err(format!(
                    "[[mask]] #{n}: `keep` only applies to mode \"partial\""
                ));
            }
            (RawMode::Redact, None) => MaskMode::Redact,
            (RawMode::Hash, None) => MaskMode::Hash,
        };
        out.rules.push(MaskRule {
            schema: r.schema.as_deref().map(Glob::new),
            table: Glob::new(&r.table),
            columns: r.columns.iter().map(|c| Glob::new(c)).collect(),
            mode,
        });
    }
    for t in trusted_relations {
        let t = t.trim();
        if t.is_empty() {
            return Err("`mask_trusted_relations` has an empty name".to_string());
        }
        out.trusted_relations.push(match t.rsplit_once('.') {
            Some((s, n)) if !s.is_empty() && !n.is_empty() => (Some(Glob::new(s)), Glob::new(n)),
            Some(_) => return Err("`mask_trusted_relations` has a malformed name".to_string()),
            None => (None, Glob::new(t)),
        });
    }
    for f in trusted_functions {
        let f = f.trim();
        if f.is_empty() {
            return Err("`mask_trusted_functions` has an empty name".to_string());
        }
        out.trusted_functions.insert(f.to_ascii_lowercase());
    }
    Ok(out)
}

/// The top-level keys config.toml may hold that start with `mask`.
pub const MASK_KEYS: [&str; 4] = [
    "mask",
    "mask_filters",
    "mask_trusted_relations",
    "mask_trusted_functions",
];

/// An error for a top-level key that is not one config.toml knows (`known`).
/// A misspelt `[[mask]]` (`[[masks]]`, `[[msak]]`) or `mask_filters` would
/// otherwise be ignored, and masking would be off without a word.
pub fn check_keys(table: &toml::Table, known: &[&str]) -> Result<(), String> {
    for k in table.keys() {
        if known.contains(&k.as_str()) {
            continue;
        }
        // A key is a name the user typed, but say it back only if it looks
        // like one: nothing from the file that could be a secret is echoed.
        let shown = if k.len() <= 40
            && k.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            format!("unknown key `{k}`")
        } else {
            "an unknown key".to_string()
        };
        return Err(if k.to_ascii_lowercase().contains("mask") {
            format!("{shown} (masking keys are: {})", MASK_KEYS.join(", "))
        } else {
            format!(
                "{shown} at the top level (known keys are: {}). If it is a misspelt masking \
                 key, masking would be off",
                known.join(", ")
            )
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<MaskConfig, String> {
        #[derive(Deserialize)]
        struct T {
            #[serde(default)]
            mask: Vec<RawMaskRule>,
            mask_filters: Option<MaskFilters>,
            #[serde(default)]
            mask_trusted_relations: Vec<String>,
            #[serde(default)]
            mask_trusted_functions: Vec<String>,
        }
        let t: T = toml::from_str(text).map_err(|e| e.to_string())?;
        resolve(
            &t.mask,
            t.mask_filters,
            &t.mask_trusted_relations,
            &t.mask_trusted_functions,
        )
    }

    #[test]
    fn config_issue_example_parses() {
        let c = parse(
            "[[mask]]\ntable = \"users\"\ncolumns = [\"email\", \"phone\"]\nmode = \"redact\"\n",
        )
        .unwrap();
        assert_eq!(c.rules.len(), 1);
        assert_eq!(c.mode_for(None, "users", "email"), Some(MaskMode::Redact));
        assert_eq!(
            c.mode_for(Some("public"), "users", "phone"),
            Some(MaskMode::Redact)
        );
        assert_eq!(c.mode_for(None, "users", "id"), None);
        assert_eq!(c.mode_for(None, "orders", "email"), None);
        assert_eq!(c.filters, MaskFilters::Refuse);
    }

    #[test]
    fn config_no_rules_means_off() {
        assert!(!parse("").unwrap().is_active());
    }

    #[test]
    fn config_hash_and_partial() {
        let c = parse(
            "[[mask]]\ntable='t'\ncolumns=['a']\nmode='hash'\n[[mask]]\ntable='t'\ncolumns=['b']\nmode='partial'\nkeep=4\n",
        )
        .unwrap();
        assert_eq!(c.mode_for(None, "t", "a"), Some(MaskMode::Hash));
        assert_eq!(c.mode_for(None, "t", "b"), Some(MaskMode::Partial(4)));
    }

    #[test]
    fn config_globs_and_case() {
        let c =
            parse("[[mask]]\nschema='pub*'\ntable='User?'\ncolumns=['phone*','*_ssn']\n").unwrap();
        assert!(c
            .mode_for(Some("public"), "users", "PHONE_NUMBER")
            .is_some());
        assert!(c.mode_for(Some("PUBLIC"), "USERS", "home_ssn").is_some());
        assert!(c.mode_for(Some("private"), "users", "phone").is_none());
        assert!(c.mode_for(Some("public"), "user", "phone").is_none());
        // A rule with a schema never skips a SQLite table (schema "main").
        let c = parse("[[mask]]\nschema='main'\ntable='t'\ncolumns=['a']\n").unwrap();
        assert!(c.mode_for(None, "t", "a").is_some());
    }

    #[test]
    fn config_glob_matcher_edge_cases() {
        for (p, s, want) in [
            ("*", "", true),
            ("a*b*c", "aXXbYYc", true),
            ("a*b*c", "aXXbYY", false),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("**x", "x", true),
            ("", "", true),
            ("", "a", false),
        ] {
            assert_eq!(Glob::new(p).matches(s), want, "{p} vs {s}");
        }
        // No catastrophic backtracking.
        let long = "a".repeat(5000);
        assert!(!Glob::new("*a*a*a*a*a*b").matches(&long));
    }

    #[test]
    fn config_bad_rules_are_errors() {
        for bad in [
            "[[mask]]\ntable='t'\ncolumns=['a']\nbogus=1\n",
            "[[mask]]\ntable='t'\ncolumns=['a']\nmode='hsah'\n",
            "[[mask]]\ntable='t'\ncolumns=[]\n",
            "[[mask]]\ntable='t'\ncolumns=['']\n",
            "[[mask]]\ntable=''\ncolumns=['a']\n",
            "[[mask]]\ncolumns=['a']\n",
            "[[mask]]\ntable='t'\n",
            "[[mask]]\ntable='t'\ncolumns=['a']\nmode='partial'\n",
            "[[mask]]\ntable='t'\ncolumns=['a']\nmode='partial'\nkeep=0\n",
            "[[mask]]\ntable='t'\ncolumns=['a']\nmode='partial'\nkeep=9\n",
            "[[mask]]\ntable='t'\ncolumns=['a']\nmode='hash'\nkeep=4\n",
            "[[mask]]\ntable='t'\ncolumns=['a']\nkeep=4\n",
            "mask_filters='sometimes'\n",
            "mask_trusted_relations=['']\n",
            "mask_trusted_functions=['']\n",
        ] {
            assert!(parse(bad).is_err(), "should fail: {bad}");
        }
    }

    #[test]
    fn config_conflicting_rules_take_the_stricter_mode() {
        let c = parse(
            "[[mask]]\ntable='t'\ncolumns=['a']\nmode='hash'\n[[mask]]\ntable='*'\ncolumns=['a']\n",
        )
        .unwrap();
        assert_eq!(c.mode_for(None, "t", "a"), Some(MaskMode::Redact));
    }

    #[test]
    fn config_mask_typos_in_top_level_keys_are_errors() {
        let known = ["max_rows", "mask", "mask_filters"];
        for (bad, says) in [
            ("[[masks]]\ntable='t'\n", "`masks`"),
            ("mask_filter='allow'\n", "`mask_filter`"),
            ("Mask2 = 1\n", "`Mask2`"),
            // No "mask" in the name: still caught.
            ("[[msak]]\ntable='t'\n", "`msak`"),
            ("max_row = 5\n", "`max_row`"),
            // A key that does not look like a name is not echoed.
            ("\"sk-ant secret\" = 1\n", "an unknown key"),
        ] {
            let t: toml::Table = toml::from_str(bad).unwrap();
            let e = check_keys(&t, &known).unwrap_err();
            assert!(e.contains(says), "{bad}: {e}");
            assert!(!e.contains("secret"), "{e}");
        }
        let t: toml::Table =
            toml::from_str("mask_filters='allow'\n[[mask]]\ntable='t'\ncolumns=['a']\n").unwrap();
        assert!(check_keys(&t, &known).is_ok());
    }

    #[test]
    fn config_trust_lists() {
        let c = parse("mask_trusted_relations=['reporting.daily','Plain']\nmask_trusted_functions=['My_Round']\nmask_filters='allow'\n").unwrap();
        assert!(c.is_trusted_relation(Some("reporting"), "daily"));
        assert!(!c.is_trusted_relation(Some("other"), "daily"));
        assert!(c.is_trusted_relation(None, "plain"));
        assert!(c.trusted_functions.contains("my_round"));
        assert_eq!(c.filters, MaskFilters::Allow);
    }
}
