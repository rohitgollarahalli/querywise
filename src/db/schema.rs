use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct SchemaInfo {
    pub tables: Vec<TableInfo>,
    pub db_type: String,
    /// True when the table list is incomplete: the catalog row cap cut the
    /// list, or cut the per-table fallback reads short.
    #[serde(default)]
    pub truncated: bool,
    /// How many tables could not be read in full: columns missing or partial,
    /// or the table skipped because its own read failed.
    #[serde(default)]
    pub warnings: usize,
    /// The first error message behind `warnings`, for the notice.
    #[serde(default)]
    pub first_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableInfo {
    pub name: String,
    /// Schema the table lives in; `None` on SQLite.
    pub schema: Option<String>,
    pub kind: TableKind,
    pub columns: Vec<ColumnInfo>,
    /// The planner's estimate, never a `COUNT(*)`. `None` when the database
    /// has no estimate (SQLite, views, tables never analyzed).
    pub row_count: Option<i64>,
    /// SQLite: a virtual table, or a table a virtual table keeps its data
    /// in. Their rows are reachable under more than one name.
    #[serde(default)]
    pub special: TableSpecial,
}

/// What else a SQLite table is, besides a table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TableSpecial {
    #[default]
    None,
    /// `CREATE VIRTUAL TABLE ... USING module(args)`, with its text as
    /// stored in `sqlite_master` (`None` if there is none to read).
    Virtual { sql: Option<String> },
    /// A shadow table: the storage of the virtual table `owner` (`None`
    /// when SQLite calls it a shadow table and no virtual table of ours
    /// has a name it starts with).
    Shadow { owner: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TableKind {
    Table,
    View,
}

#[derive(Debug, Clone, Serialize)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub is_nullable: bool,
    pub is_primary_key: bool,
    /// A `[[mask]]` rule covers this column. Set when the schema is loaded.
    #[serde(default)]
    pub masked: bool,
    /// A generated (computed) column: its values come from other columns of
    /// the row.
    #[serde(default)]
    pub generated: bool,
    /// A column `SELECT *` does not return (a hidden column of a SQLite
    /// virtual table). It can still be read by name.
    #[serde(default)]
    pub hidden: bool,
}

impl SchemaInfo {
    /// `s` as an identifier for this database: always quoted, with the
    /// dialect's quote character (backtick on MySQL, `"` elsewhere) doubled
    /// inside. Bare names are not safe: reserved words (`user`, `order`) and
    /// mixed-case names need the quotes, and MySQL reads `"x"` as a string.
    fn quote(&self, s: &str) -> String {
        let q = if self.db_type == "mysql" { '`' } else { '"' };
        let doubled = format!("{q}{q}");
        format!("{q}{}{q}", s.replace(q, &doubled))
    }

    /// Whether `table` needs its schema in front: its schema is not the
    /// first in the list (the list is in `search_path` order) or the same
    /// name exists in more than one schema.
    fn qualified<'a>(&self, table: &'a TableInfo) -> Option<&'a str> {
        let schema = table.schema.as_ref()?;
        let first = self.tables.first().and_then(|t| t.schema.as_ref());
        let dup = self.tables.iter().filter(|t| t.name == table.name).count() > 1;
        (dup || first != Some(schema)).then_some(schema.as_str())
    }

    /// The name to show for `table`, unquoted: bare when it is unambiguous,
    /// `schema.name` when it needs its schema.
    pub fn display_name(&self, table: &TableInfo) -> String {
        match self.qualified(table) {
            Some(schema) => format!("{schema}.{}", table.name),
            None => table.name.clone(),
        }
    }

    /// The name of `table` as SQL, every part quoted.
    fn sql_name(&self, table: &TableInfo) -> String {
        match self.qualified(table) {
            Some(schema) => format!("{}.{}", self.quote(schema), self.quote(&table.name)),
            None => self.quote(&table.name),
        }
    }

    /// A short line for the schema panel when the list or its columns are
    /// incomplete. The reason is in [`error_line`](Self::error_line).
    pub fn notice(&self) -> Option<String> {
        let mut parts = vec![];
        if self.truncated {
            parts.push("Table list incomplete (catalog row cap reached)".to_string());
        }
        if self.warnings > 0 {
            parts.push(format!(
                "{} table(s) have incomplete or missing columns",
                self.warnings
            ));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// The first error behind the warnings: its first non-empty line, at most
    /// 120 characters.
    pub fn error_line(&self) -> Option<String> {
        let line = self
            .first_error
            .as_deref()?
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())?;
        Some(line.chars().take(120).collect())
    }

    pub fn to_ddl(&self) -> String {
        let mut ddl = String::new();
        if self.truncated {
            ddl.push_str(
                "-- NOTE: the table list is incomplete (the catalog row cap was reached)\n",
            );
        }
        if self.warnings > 0 {
            ddl.push_str(&format!(
                "-- NOTE: {} table(s) have incomplete or missing columns\n",
                self.warnings
            ));
        }
        if self
            .tables
            .iter()
            .any(|t| t.columns.iter().any(|c| c.masked))
        {
            ddl.push_str(
                "-- NOTE: columns marked `-- masked` hold sensitive data. Their values are hidden \
                 from you, and queries that filter, sort or compute on them are refused.\n",
            );
        }
        if !ddl.is_empty() {
            ddl.push('\n');
        }
        for table in &self.tables {
            let name = self.sql_name(table);
            // The comment is one line of text: control characters in a name
            // (a newline would end the comment) become `?`.
            let shown: String = self
                .display_name(table)
                .chars()
                .map(|c| if c.is_control() { '?' } else { c })
                .collect();
            let what = match table.kind {
                TableKind::Table => "Table",
                TableKind::View => "View (read only)",
            };
            match table.row_count {
                Some(n) => ddl.push_str(&format!("-- {what}: {shown} (~{n} rows)\n")),
                None => ddl.push_str(&format!("-- {what}: {shown}\n")),
            }
            ddl.push_str(&format!("CREATE TABLE {name} (\n"));
            // A hidden column of a virtual table is no column to list.
            let shown_cols: Vec<&ColumnInfo> = table.columns.iter().filter(|c| !c.hidden).collect();
            let last = shown_cols.len().saturating_sub(1);
            let cols: Vec<String> = shown_cols
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let mut parts = format!("  {} {}", self.quote(&c.name), c.data_type);
                    if c.is_primary_key {
                        parts.push_str(" PRIMARY KEY");
                    }
                    if !c.is_nullable {
                        parts.push_str(" NOT NULL");
                    }
                    if i != last {
                        parts.push(',');
                    }
                    if c.generated {
                        parts.push_str(" -- generated (computed, read only)");
                    }
                    if c.masked {
                        parts.push_str(" -- masked");
                    }
                    parts
                })
                .collect();
            ddl.push_str(&cols.join("\n"));
            ddl.push_str("\n);\n\n");
        }
        ddl
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(schema: Option<&str>, name: &str, kind: TableKind) -> TableInfo {
        TableInfo {
            name: name.into(),
            schema: schema.map(Into::into),
            kind,
            columns: vec![],
            row_count: None,
            special: TableSpecial::None,
        }
    }

    fn info(tables: Vec<TableInfo>, truncated: bool) -> SchemaInfo {
        SchemaInfo {
            tables,
            db_type: "postgresql".into(),
            truncated,
            warnings: 0,
            first_error: None,
        }
    }

    fn with_db(mut s: SchemaInfo, db_type: &str) -> SchemaInfo {
        s.db_type = db_type.into();
        s
    }

    fn col(name: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: "text".into(),
            is_nullable: true,
            is_primary_key: false,
            masked: false,
            generated: false,
            hidden: false,
        }
    }

    #[test]
    fn same_name_in_two_schemas_is_qualified() {
        let s = info(
            vec![
                t(Some("public"), "users", TableKind::Table),
                t(Some("public"), "orders", TableKind::Table),
                t(Some("app"), "users", TableKind::Table),
                t(Some("app"), "logs", TableKind::Table),
            ],
            false,
        );
        let ddl = s.to_ddl();
        assert!(ddl.contains("CREATE TABLE \"public\".\"users\" ("), "{ddl}");
        assert!(ddl.contains("CREATE TABLE \"app\".\"users\" ("), "{ddl}");
        assert!(ddl.contains("CREATE TABLE \"app\".\"logs\" ("), "{ddl}");
        assert!(ddl.contains("CREATE TABLE \"orders\" ("), "{ddl}");
        assert_eq!(s.display_name(&s.tables[1]), "orders");
        assert_eq!(s.display_name(&s.tables[2]), "app.users");
    }

    #[test]
    fn single_schema_and_sqlite_stay_bare() {
        let s = info(vec![t(Some("public"), "a", TableKind::Table)], false);
        assert_eq!(s.display_name(&s.tables[0]), "a");
        let s = info(vec![t(None, "a", TableKind::Table)], false);
        assert_eq!(s.display_name(&s.tables[0]), "a");
    }

    #[test]
    fn notice_is_short_and_the_error_is_separate() {
        let mut s = info(vec![], false);
        assert_eq!(s.notice(), None);
        assert_eq!(s.error_line(), None);
        s.warnings = 2;
        assert_eq!(
            s.notice().unwrap(),
            "2 table(s) have incomplete or missing columns"
        );
        s.truncated = true;
        let n = s.notice().unwrap();
        assert!(
            n.contains("Table list incomplete (catalog row cap reached)"),
            "{n}"
        );
        s.first_error = Some("no such table: main.t".into());
        assert!(!s.notice().unwrap().contains("no such table"));
        assert_eq!(s.error_line().unwrap(), "no such table: main.t");
    }

    #[test]
    fn error_line_is_the_first_line_cut_to_120_chars() {
        let mut s = info(vec![], false);
        s.first_error = Some("first line\nsecond line".into());
        assert_eq!(s.error_line().unwrap(), "first line");
        s.first_error = Some("x".repeat(500));
        let l = s.error_line().unwrap();
        assert_eq!(l.chars().count(), 120, "{l}");
        s.first_error = Some("\n\nlate".into());
        assert_eq!(s.error_line().unwrap(), "late");
        s.first_error = Some("  ".into());
        assert_eq!(s.error_line(), None);
    }

    #[test]
    fn ddl_marks_views_and_truncation() {
        let s = info(vec![t(None, "v", TableKind::View)], true);
        let ddl = s.to_ddl();
        assert!(ddl.contains("-- View (read only): v"), "{ddl}");
        assert!(ddl.contains("incomplete"), "{ddl}");
        assert!(!info(vec![], false).to_ddl().contains("incomplete"));
        let mut s = info(vec![t(None, "v", TableKind::View)], false);
        s.warnings = 3;
        assert!(
            s.to_ddl()
                .contains("-- NOTE: 3 table(s) have incomplete or missing columns"),
            "{}",
            s.to_ddl()
        );
    }

    #[test]
    fn postgres_ddl_quotes_reserved_and_mixed_case_names() {
        let mut user = t(Some("public"), "user", TableKind::Table);
        user.columns = vec![col("order"), col("Name")];
        let s = info(vec![user, t(Some("Foo"), "bar", TableKind::Table)], false);
        let ddl = s.to_ddl();
        assert!(ddl.contains("CREATE TABLE \"user\" ("), "{ddl}");
        assert!(ddl.contains("  \"order\" text"), "{ddl}");
        assert!(ddl.contains("  \"Name\" text"), "{ddl}");
        assert!(ddl.contains("CREATE TABLE \"Foo\".\"bar\" ("), "{ddl}");
    }

    #[test]
    fn mysql_ddl_uses_backticks() {
        let mut o = t(Some("shop"), "Orders", TableKind::Table);
        o.columns = vec![col("key")];
        let s = with_db(info(vec![o], false), "mysql");
        let ddl = s.to_ddl();
        assert!(ddl.contains("CREATE TABLE `Orders` ("), "{ddl}");
        assert!(ddl.contains("  `key` text"), "{ddl}");
        assert!(!ddl.contains('"'), "{ddl}");
    }

    #[test]
    fn sqlite_ddl_uses_double_quotes() {
        let s = with_db(
            info(vec![t(None, "a b", TableKind::Table)], false),
            "sqlite",
        );
        assert!(s.to_ddl().contains("CREATE TABLE \"a b\" ("));
    }

    #[test]
    fn embedded_quote_characters_are_doubled() {
        let mut w = t(None, "we\"ird", TableKind::Table);
        w.columns = vec![col("c\"d")];
        let s = with_db(info(vec![w], false), "sqlite");
        let ddl = s.to_ddl();
        assert!(ddl.contains("CREATE TABLE \"we\"\"ird\" ("), "{ddl}");
        assert!(ddl.contains("  \"c\"\"d\" text"), "{ddl}");
        let mut w = t(Some("d"), "we`ird", TableKind::Table);
        w.columns = vec![col("c`d")];
        let s = with_db(info(vec![w], false), "mysql");
        let ddl = s.to_ddl();
        assert!(ddl.contains("CREATE TABLE `we``ird` ("), "{ddl}");
        assert!(ddl.contains("  `c``d` text"), "{ddl}");
    }

    #[test]
    fn tui_names_are_unquoted() {
        let s = info(
            vec![
                t(Some("public"), "a", TableKind::Table),
                t(Some("Foo"), "bar", TableKind::Table),
                t(Some("Foo"), "we\"ird", TableKind::Table),
            ],
            false,
        );
        assert_eq!(s.display_name(&s.tables[1]), "Foo.bar");
        assert_eq!(s.display_name(&s.tables[2]), "Foo.we\"ird");
        let s = info(vec![t(None, "My Table", TableKind::Table)], false);
        assert_eq!(s.display_name(&s.tables[0]), "My Table");
    }

    #[test]
    fn ddl_comment_replaces_control_characters() {
        let s = info(
            vec![t(None, "a\nDROP TABLE x;\r\u{7}b", TableKind::Table)],
            false,
        );
        let ddl = s.to_ddl();
        for line in ddl.lines() {
            if line.starts_with("-- Table:") {
                assert_eq!(line, "-- Table: a?DROP TABLE x;??b");
            }
        }
        assert!(ddl.contains("-- Table: a?DROP TABLE x;??b\n"), "{ddl:?}");
        // The identifier itself keeps the real characters, quoted.
        assert!(
            ddl.contains("CREATE TABLE \"a\nDROP TABLE x;\r\u{7}b\" ("),
            "{ddl:?}"
        );
    }

    #[test]
    fn ddl_marks_masked_columns_and_keeps_the_commas() {
        let mut email = col("email");
        email.masked = true;
        let mut t = t(None, "users", TableKind::Table);
        t.columns = vec![col("id"), email, col("name")];
        let ddl = info(vec![t], false).to_ddl();
        assert!(ddl.contains("\"email\" text, -- masked\n"), "{ddl}");
        assert!(ddl.contains("\"id\" text,\n"), "{ddl}");
        assert!(ddl.contains("\"name\" text\n);"), "{ddl}");
        assert!(ddl.contains("cannot") || ddl.contains("hidden"), "{ddl}");
        // No masked column, no note and no marks.
        let mut plain = t_users();
        plain.columns = vec![col("id")];
        let ddl = info(vec![plain], false).to_ddl();
        assert!(!ddl.contains("masked"), "{ddl}");
    }

    fn t_users() -> TableInfo {
        t(None, "users", TableKind::Table)
    }

    #[test]
    fn ddl_has_no_values() {
        // The schema type has nowhere to hold a sample value; the DDL is
        // names and types only.
        let mut c = col("email");
        c.masked = true;
        let mut tbl = t_users();
        tbl.columns = vec![c];
        tbl.row_count = Some(5);
        let ddl = info(vec![tbl], false).to_ddl();
        assert!(!ddl.contains('@'), "{ddl}");
    }
}
