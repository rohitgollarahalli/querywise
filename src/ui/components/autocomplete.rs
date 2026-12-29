//! Tab completion of table and column names in the query box.

use crate::db::SchemaInfo;

/// Most names the popup lists.
pub const MAX_ITEMS: usize = 50;

fn is_word_char(c: char) -> bool {
    c == '_' || c == '.' || c.is_alphanumeric()
}

/// The identifier being typed: the run of word characters (letters of any
/// script, digits, `_` and `.`) that ends at the end of `before_cursor`.
/// Empty when the cursor follows a space or an operator.
pub fn word_before_cursor(before_cursor: &str) -> &str {
    let start = before_cursor
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_word_char(*c))
        .last()
        .map_or(before_cursor.len(), |(i, _)| i);
    &before_cursor[start..]
}

/// The part of `word` after its last `.`: the piece a completion replaces.
pub fn fragment(word: &str) -> &str {
    word.rsplit('.').next().unwrap_or(word)
}

fn starts_with_ci(name: &str, prefix: &str) -> bool {
    name.to_lowercase().starts_with(&prefix.to_lowercase())
}

/// Names that complete `word`, sorted and without duplicates.
///
/// - `us` gives table names starting with `us`.
/// - `users.` or `users.na` gives column names of `users`. A schema-qualified
///   table works too: `public.users.na`.
/// - `public.us` gives the tables of schema `public` starting with `us`.
///
/// Matching ignores case. An empty word, or a qualifier that names nothing,
/// gives an empty list.
pub fn completions(word: &str, schema: &SchemaInfo) -> Vec<String> {
    if word.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    match word.rsplit_once('.') {
        None => {
            for t in &schema.tables {
                if starts_with_ci(&t.name, word) {
                    out.push(t.name.clone());
                }
            }
        }
        Some((qualifier, frag)) => {
            if qualifier.is_empty() {
                return Vec::new();
            }
            let eq = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
            for t in &schema.tables {
                let qualified = t
                    .schema
                    .as_ref()
                    .is_some_and(|s| eq(&format!("{s}.{}", t.name), qualifier));
                if eq(&t.name, qualifier) || qualified {
                    for c in &t.columns {
                        if starts_with_ci(&c.name, frag) {
                            out.push(c.name.clone());
                        }
                    }
                }
                if t.schema.as_ref().is_some_and(|s| eq(s, qualifier))
                    && starts_with_ci(&t.name, frag)
                {
                    out.push(t.name.clone());
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out.truncate(MAX_ITEMS);
    out
}

/// `name` as it should be typed into SQL for `db_type`: bare when it is a
/// plain identifier the database reads back unchanged, otherwise quoted
/// (backticks for MySQL, double quotes elsewhere; quote marks inside are
/// doubled). Postgres folds bare names to lower case, so `Notes` is quoted
/// there. Reserved words are not detected.
pub fn quote_name(name: &str, db_type: &str) -> String {
    let mut chars = name.chars();
    let starts_ok = chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic());
    let rest_ok = chars.all(|c| c == '_' || c.is_ascii_alphanumeric());
    let case_ok = db_type != "postgresql" || !name.chars().any(|c| c.is_ascii_uppercase());
    if starts_ok && rest_ok && case_ok {
        return name.to_string();
    }
    let q = if db_type == "mysql" { '`' } else { '"' };
    let inner = name.replace(q, &format!("{q}{q}"));
    format!("{q}{inner}{q}")
}

/// True when `frag` already spells one of `items` the way it would be
/// inserted: the name needs no quoting and matches up to letter case (the
/// database reads both the same). A name that needs quotes is never typed in
/// full bare, so Tab still inserts its quoted form. Completing would add
/// nothing, so the list stays closed and `Enter` runs the query.
pub fn typed_in_full(items: &[String], frag: &str, db_type: &str) -> bool {
    items
        .iter()
        .any(|i| quote_name(i, db_type) == *i && i.to_lowercase() == frag.to_lowercase())
}

/// True when the cursor is inside an unclosed quote: a quoted identifier
/// (`"my us`, `` `us ``) or a string literal (`'us`). Quotes are tracked from
/// the start of the text; a doubled quote inside a quoted run is an escaped
/// quote and keeps it open. `--` and `/* */` comments are skipped. Not
/// understood: `$$` strings and backslash escapes (`'it\\'s'`), which leave
/// the state open, so Tab just cycles panels there. Completing inside quotes
/// would add a second quote pair or put a table name inside a string.
pub fn inside_open_quote(before_cursor: &str) -> bool {
    let mut open: Option<char> = None;
    let mut chars = before_cursor.chars().peekable();
    while let Some(c) = chars.next() {
        match open {
            Some(q) if c == q => open = None,
            Some(_) => {}
            None if matches!(c, '"' | '`' | '\'') => open = Some(c),
            // Comments: an apostrophe in `-- don't` opens nothing.
            None if c == '-' && chars.peek() == Some(&'-') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            None if c == '/' && chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                for c in chars.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    prev = c;
                }
            }
            None => {}
        }
    }
    open.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ColumnInfo, TableInfo, TableKind, TableSpecial};

    fn col(name: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: "TEXT".into(),
            is_nullable: true,
            is_primary_key: false,
            masked: false,
            generated: false,
            hidden: false,
        }
    }

    fn table(name: &str, schema: Option<&str>, cols: &[&str]) -> TableInfo {
        TableInfo {
            name: name.into(),
            schema: schema.map(String::from),
            kind: TableKind::Table,
            columns: cols.iter().map(|c| col(c)).collect(),
            row_count: None,
            special: TableSpecial::None,
        }
    }

    fn schema() -> SchemaInfo {
        SchemaInfo {
            tables: vec![
                table("users", None, &["id", "name", "email", "Notes"]),
                table("uploads", None, &["id", "path"]),
                table("orders", None, &["id", "user_id"]),
                table("café", None, &["crème", "日本語"]),
            ],
            db_type: "sqlite".into(),
            truncated: false,
            warnings: 0,
            first_error: None,
        }
    }

    #[test]
    fn table_prefix() {
        assert_eq!(completions("us", &schema()), ["users"]);
        assert_eq!(completions("u", &schema()), ["uploads", "users"]);
    }

    #[test]
    fn case_is_ignored() {
        assert_eq!(completions("US", &schema()), ["users"]);
        assert_eq!(completions("USERS.NO", &schema()), ["Notes"]);
    }

    #[test]
    fn columns_after_a_dot() {
        assert_eq!(
            completions("users.", &schema()),
            ["Notes", "email", "id", "name"]
        );
        assert_eq!(completions("users.na", &schema()), ["name"]);
    }

    #[test]
    fn nothing_for_unknown_or_empty() {
        assert!(completions("zzz", &schema()).is_empty());
        assert!(completions("nope.", &schema()).is_empty());
        assert!(completions("", &schema()).is_empty());
        assert!(completions(".", &schema()).is_empty());
        assert!(completions("users.zz", &schema()).is_empty());
    }

    #[test]
    fn non_ascii_names() {
        assert_eq!(completions("caf", &schema()), ["café"]);
        assert_eq!(completions("café.", &schema()), ["crème", "日本語"]);
        assert_eq!(completions("café.日", &schema()), ["日本語"]);
    }

    #[test]
    fn schema_qualified_tables() {
        let mut s = schema();
        s.tables
            .push(table("accounts", Some("public"), &["id", "owner"]));
        s.tables.push(table("audit", Some("ops"), &["id"]));
        assert_eq!(completions("public.", &s), ["accounts"]);
        assert_eq!(completions("public.ac", &s), ["accounts"]);
        assert_eq!(completions("public.accounts.o", &s), ["owner"]);
        assert_eq!(completions("accounts.", &s), ["id", "owner"]);
        assert!(completions("ops.ac", &s).is_empty());
    }

    #[test]
    fn duplicate_names_appear_once() {
        let mut s = schema();
        s.tables.push(table("users", Some("archive"), &["id"]));
        assert_eq!(completions("us", &s), ["users"]);
        assert_eq!(completions("users.i", &s), ["id"]);
    }

    #[test]
    fn word_extraction_is_char_safe() {
        assert_eq!(word_before_cursor("SELECT * FROM us"), "us");
        assert_eq!(word_before_cursor("SELECT * FROM "), "");
        assert_eq!(word_before_cursor("SELECT users.na"), "users.na");
        assert_eq!(word_before_cursor("SELECT é"), "é");
        assert_eq!(word_before_cursor("SELECT 日本"), "日本");
        assert_eq!(word_before_cursor("a=\"us"), "us");
        assert_eq!(word_before_cursor(""), "");
        assert_eq!(fragment("users.na"), "na");
        assert_eq!(fragment("us"), "us");
        assert_eq!(fragment("users."), "");
    }

    #[test]
    fn quote_name_leaves_plain_names_bare() {
        assert_eq!(quote_name("users", "postgresql"), "users");
        assert_eq!(quote_name("user_id2", "sqlite"), "user_id2");
        assert_eq!(quote_name("Notes", "sqlite"), "Notes");
        assert_eq!(quote_name("Notes", "mysql"), "Notes");
    }

    #[test]
    fn quote_name_quotes_what_the_database_would_misread() {
        assert_eq!(quote_name("Notes", "postgresql"), "\"Notes\"");
        assert_eq!(quote_name("order items", "postgresql"), "\"order items\"");
        assert_eq!(quote_name("order items", "mysql"), "`order items`");
        assert_eq!(quote_name("2fa", "sqlite"), "\"2fa\"");
        assert_eq!(quote_name("café", "sqlite"), "\"café\"");
        assert_eq!(quote_name("a\"b", "postgresql"), "\"a\"\"b\"");
        assert_eq!(quote_name("a`b", "mysql"), "`a``b`");
    }

    #[test]
    fn typed_in_full_ignores_case_only_for_names_needing_no_quotes() {
        let items = vec!["user".to_string(), "users".to_string(), "Notes".to_string()];
        assert!(typed_in_full(&items, "user", "postgresql"));
        assert!(typed_in_full(&items, "USER", "postgresql"));
        assert!(!typed_in_full(&items, "use", "postgresql"));
        // Bare `notes` is not `"Notes"` on Postgres.
        assert!(!typed_in_full(&items, "notes", "postgresql"));
        assert!(typed_in_full(&items, "notes", "sqlite"));
    }

    #[test]
    fn inside_open_quote_spots_a_quote_before_the_word() {
        assert!(inside_open_quote("select * from \"Us"));
        assert!(inside_open_quote("select * from `us"));
        assert!(inside_open_quote("select * from public.\"Us"));
        assert!(inside_open_quote("select * from \"my us"));
        assert!(inside_open_quote("where name = 'us"));
        assert!(inside_open_quote("select \"a\"\"b"));
        assert!(!inside_open_quote("select * from \"Users\" u"));
        assert!(!inside_open_quote("where name = 'x' and us"));
        assert!(!inside_open_quote("-- don't\nselect * from us"));
        assert!(!inside_open_quote("select 1 /* don't */ from us"));
        assert!(!inside_open_quote("select 1 /* still a comment 'x"));
        assert!(inside_open_quote("-- note\nwhere a = 'us"));
        assert!(!inside_open_quote("select 'a--b' from us"));
        assert!(!inside_open_quote("select * from us"));
        assert!(!inside_open_quote("select * from \"Users\".no"));
        assert!(!inside_open_quote(""));
    }
}
