//! SQLite virtual tables and their shadow tables: which of them must be
//! masked whole because their rows are a masked column under another name.
//!
//! - An FTS table with `content=t` holds no text of its own: it reads `t`
//!   when queried, like a view. If `t` has a masked column, every column of
//!   the FTS table is masked. If `t` cannot be found, or is not a plain
//!   table, the FTS table is masked whole.
//! - FTS and rtree tables store their rows in ordinary tables (`x_content`,
//!   `x_data`, `x_idx`, `x_docsize`, `x_config`, `x_segments`, `x_segdir`,
//!   `x_stat`, `x_node`, `x_parent`, `x_rowid`). If the virtual table has a
//!   masked column, by rule or by the rule above, every column of every
//!   shadow table of it is masked.
//! - A virtual table of a module we do not know (`fts5vocab` reads the
//!   terms of another table; an extension can read anything), one whose
//!   definition cannot be read, and a shadow table with no known owner are
//!   masked whole as soon as any rule is configured.

use super::rules::MaskConfig;
use crate::db::{SchemaInfo, TableInfo, TableKind, TableSpecial};

/// Modules whose tables hold only what was inserted into them (or, with
/// `content=`, what one named table holds).
const KNOWN_MODULES: [&str; 5] = ["fts3", "fts4", "fts5", "rtree", "rtree_i32"];

/// A `CREATE VIRTUAL TABLE` statement, as far as masking needs it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VirtualDef {
    /// Lower case.
    pub module: String,
    /// The `content=` table, if the option is there and not empty.
    pub content: Option<String>,
}

/// Splits SQL text into top-level pieces: quoted runs (`'..'`, `".."`,
/// `` `..` ``, `[..]`) stay whole.
fn skip_quoted(chars: &[char], i: usize) -> usize {
    let close = match chars[i] {
        '\'' => '\'',
        '"' => '"',
        '`' => '`',
        '[' => ']',
        _ => return i + 1,
    };
    let mut j = i + 1;
    while j < chars.len() {
        if chars[j] == close {
            // A doubled quote is the quote itself.
            if close != ']' && j + 1 < chars.len() && chars[j + 1] == close {
                j += 2;
                continue;
            }
            return j + 1;
        }
        j += 1;
    }
    chars.len()
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    let c: Vec<char> = t.chars().collect();
    if c.len() >= 2 {
        let (a, b) = (c[0], c[c.len() - 1]);
        let pair = matches!((a, b), ('\'', '\'') | ('"', '"') | ('`', '`') | ('[', ']'));
        if pair {
            let inner: String = c[1..c.len() - 1].iter().collect();
            return match a {
                '[' => inner,
                q => inner.replace(&format!("{q}{q}"), &q.to_string()),
            };
        }
    }
    t.to_string()
}

/// Reads the module and the `content=` option out of a `CREATE VIRTUAL
/// TABLE` statement. `None` when the text is not understood.
pub(crate) fn parse_virtual(sql: &str) -> Option<VirtualDef> {
    let chars: Vec<char> = sql.chars().collect();
    // The first bare word `USING`, outside quotes.
    let mut i = 0;
    let mut word = String::new();
    let mut after_using = None;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, '\'' | '"' | '`' | '[') {
            word.clear();
            i = skip_quoted(&chars, i);
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            word.push(c);
            i += 1;
            continue;
        }
        if word.eq_ignore_ascii_case("using") {
            after_using = Some(i);
            break;
        }
        word.clear();
        i += 1;
    }
    let mut i = after_using?;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let start = i;
    while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
        i += 1;
    }
    let module: String = chars[start..i]
        .iter()
        .collect::<String>()
        .to_ascii_lowercase();
    if module.is_empty() {
        return None;
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let mut content = None;
    if i < chars.len() {
        if chars[i] != '(' {
            return None;
        }
        // Arguments: split on commas at depth one, outside quotes.
        i += 1;
        let mut depth = 1;
        let mut arg = String::new();
        let mut args = Vec::new();
        while i < chars.len() && depth > 0 {
            let c = chars[i];
            if matches!(c, '\'' | '"' | '`' | '[') {
                let j = skip_quoted(&chars, i);
                arg.extend(&chars[i..j]);
                i = j;
                continue;
            }
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                break;
            }
            if c == ',' && depth == 1 {
                args.push(std::mem::take(&mut arg));
            } else {
                arg.push(c);
            }
            i += 1;
        }
        if depth != 0 {
            return None;
        }
        args.push(arg);
        for a in args {
            if let Some((k, v)) = a.split_once('=') {
                if k.trim().eq_ignore_ascii_case("content") {
                    let v = unquote(v);
                    // `content=''` is a contentless table: nothing to read.
                    content = (!v.is_empty()).then_some(v);
                }
            }
        }
    }
    Some(VirtualDef { module, content })
}

/// For every table of `schema` (same order): whether all of its columns
/// must be masked because of what the table is. Only SQLite has such
/// tables; with no rules nothing is masked.
pub(crate) fn mask_whole(cfg: &MaskConfig, schema: &SchemaInfo) -> Vec<bool> {
    let n = schema.tables.len();
    if !cfg.is_active()
        || schema
            .tables
            .iter()
            .all(|t| t.special == TableSpecial::None)
    {
        return vec![false; n];
    }
    let by_rule = |t: &TableInfo| t.columns.iter().any(|c| cfg.column_mode(t, c).is_some());
    let find = |name: &str| {
        schema
            .tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    };
    // Virtual tables first: whole, and whether they have any masked column.
    let mut whole = vec![false; n];
    let mut tainted = vec![false; n];
    for (i, t) in schema.tables.iter().enumerate() {
        let TableSpecial::Virtual { sql } = &t.special else {
            continue;
        };
        let def = sql.as_deref().and_then(parse_virtual);
        whole[i] = match def {
            None => true,
            Some(d) if !KNOWN_MODULES.contains(&d.module.as_str()) => true,
            Some(VirtualDef { content: None, .. }) => false,
            Some(VirtualDef {
                content: Some(target),
                ..
            }) => match find(&target) {
                // The content table's rows are this table's rows.
                Some(c) if c.kind == TableKind::Table && c.special == TableSpecial::None => {
                    by_rule(c)
                }
                // Not found, a view, or another virtual table.
                _ => true,
            },
        };
        tainted[i] = whole[i] || by_rule(t);
    }
    for (i, t) in schema.tables.iter().enumerate() {
        let TableSpecial::Shadow { owner } = &t.special else {
            continue;
        };
        whole[i] = match owner {
            None => true,
            Some(o) => schema
                .tables
                .iter()
                .position(|v| v.name.eq_ignore_ascii_case(o))
                .is_none_or(|v| tainted[v]),
        };
    }
    whole
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_parses_create_virtual_table() {
        let p = |s| parse_virtual(s);
        assert_eq!(
            p("CREATE VIRTUAL TABLE ft USING fts5(name, email, content='users', content_rowid='id')"),
            Some(VirtualDef {
                module: "fts5".into(),
                content: Some("users".into())
            })
        );
        for (sql, content) in [
            ("CREATE VIRTUAL TABLE t USING fts4(a, b, content=\"My Table\")", Some("My Table")),
            ("create virtual table if not exists main.t using FTS5 (a, CONTENT = users)", Some("users")),
            ("CREATE VIRTUAL TABLE t USING fts5(a, content=[u s], tokenize='porter')", Some("u s")),
            ("CREATE VIRTUAL TABLE t USING fts5(a, content='')", None),
            ("CREATE VIRTUAL TABLE t USING fts5(a, content_rowid='id')", None),
            ("CREATE VIRTUAL TABLE \"using\" USING fts5(a, content='it''s')", Some("it's")),
            ("CREATE VIRTUAL TABLE t USING fts5(a, tokenize = 'unicode61 separators ''(,'' ', content=u)", Some("u")),
        ] {
            let d = p(sql).unwrap_or_else(|| panic!("{sql}"));
            assert!(d.module.starts_with("fts"), "{sql}");
            assert_eq!(d.content.as_deref(), content, "{sql}");
        }
        assert_eq!(
            p("CREATE VIRTUAL TABLE r USING rtree(id, a, b)")
                .unwrap()
                .module,
            "rtree"
        );
        assert_eq!(
            p("CREATE VIRTUAL TABLE v USING fts5vocab(ft2, 'row')")
                .unwrap()
                .module,
            "fts5vocab"
        );
        assert_eq!(p("CREATE VIRTUAL TABLE v USING mod").unwrap().module, "mod");
        for bad in [
            "CREATE TABLE t (a)",
            "CREATE VIRTUAL TABLE t USING",
            "CREATE VIRTUAL TABLE t USING fts5(a, content='u'",
            "CREATE VIRTUAL TABLE t USING fts5 a",
            "",
        ] {
            assert_eq!(p(bad), None, "{bad}");
        }
    }
}
