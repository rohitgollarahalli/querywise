//! How `-e` writes a result: tab-separated text (the default), CSV or JSON.

use crate::db::QueryResult;
use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum OutputFormat {
    /// Tab-separated rows, then a summary line
    #[default]
    Tsv,
    /// RFC 4180 CSV; the summary goes to stderr
    Csv,
    /// A JSON array of objects; the summary goes to stderr
    Json,
}

impl OutputFormat {
    /// True when stdout carries only data (summary and hints go to stderr).
    pub fn data_only(self) -> bool {
        self != OutputFormat::Tsv
    }
}

/// Renders the rows of `result` (no summary line). Every line ends in `\n`.
///
/// Cells are the same text `tsv` shows, so masked values, `<binary>` for a
/// blob (or text that is not valid UTF-8) and the size-cap marker are the
/// same in every format. `null_cells` tells SQL NULL from the text `NULL`.
pub fn render(result: &QueryResult, format: OutputFormat) -> Result<String> {
    match format {
        OutputFormat::Tsv => Ok(tsv(result)),
        OutputFormat::Csv => Ok(csv_text(result)),
        OutputFormat::Json => json_text(result),
    }
}

fn is_null(result: &QueryResult, row: usize, col: usize) -> bool {
    result
        .null_cells
        .get(row)
        .and_then(|r| r.get(col))
        .copied()
        .unwrap_or(false)
}

fn tsv(result: &QueryResult) -> String {
    let mut out = result.columns.join("\t");
    out.push('\n');
    for row in &result.rows {
        out.push_str(&row.join("\t"));
        out.push('\n');
    }
    out
}

/// RFC 4180 quoting. A field is quoted when it holds a comma, a quote, CR or
/// LF, or when it is empty text (so SQL NULL, written as nothing, can be told
/// from an empty string). Lines end in `\n`, like the TUI's CSV export.
fn csv_field(out: &mut String, text: &str, null: bool) {
    if null {
        return;
    }
    if text.is_empty() || text.contains([',', '"', '\r', '\n']) {
        out.push('"');
        out.push_str(&text.replace('"', "\"\""));
        out.push('"');
    } else {
        out.push_str(text);
    }
}

fn csv_text(result: &QueryResult) -> String {
    let mut out = String::new();
    // The names come from the first row, so a result with no rows has none:
    // print nothing rather than a blank line.
    if result.columns.is_empty() {
        return out;
    }
    for (i, name) in result.columns.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        // A header is never NULL; an empty name stays quoted.
        csv_field(&mut out, name, false);
    }
    out.push('\n');
    for (r, row) in result.rows.iter().enumerate() {
        // One lone NULL would be a blank line, which readers skip.
        if row.len() == 1 && is_null(result, r, 0) {
            out.push_str("\"\"\n");
            continue;
        }
        for (c, cell) in row.iter().enumerate() {
            if c > 0 {
                out.push(',');
            }
            csv_field(&mut out, cell, is_null(result, r, c));
        }
        out.push('\n');
    }
    out
}

/// An array of objects, one per line, keys in column order. Every value is a
/// JSON string (or `null`): the cells are text by the time they get here, and
/// a string keeps a 64-bit integer or a long decimal exact where a JSON number
/// would be rounded by the readers that parse it as a double.
fn json_text(result: &QueryResult) -> Result<String> {
    let mut seen = std::collections::HashSet::new();
    if let Some(dup) = result.columns.iter().find(|c| !seen.insert(c.as_str())) {
        anyhow::bail!(
            "duplicate column name \"{dup}\": --format json needs unique names; alias them with AS"
        );
    }
    if result.rows.is_empty() {
        return Ok("[]\n".to_string());
    }
    let keys: Vec<String> = result
        .columns
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<_, _>>()?;
    let mut out = String::from("[\n");
    for (r, row) in result.rows.iter().enumerate() {
        out.push_str(if r == 0 { "{" } else { ",\n{" });
        for (c, cell) in row.iter().enumerate() {
            if c > 0 {
                out.push(',');
            }
            out.push_str(&keys[c]);
            out.push(':');
            if is_null(result, r, c) {
                out.push_str("null");
            } else {
                out.push_str(&serde_json::to_string(cell)?);
            }
        }
        out.push('}');
    }
    out.push_str("\n]\n");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(cols: &[&str], rows: &[&[Option<&str>]]) -> QueryResult {
        QueryResult {
            columns: cols.iter().map(|c| c.to_string()).collect(),
            rows: rows
                .iter()
                .map(|r| r.iter().map(|c| c.unwrap_or("NULL").to_string()).collect())
                .collect(),
            row_count: rows.len(),
            execution_time_ms: 0,
            truncated: false,
            bytes_truncated: false,
            truncated_cells: 0,
            masked_columns: vec![],
            null_cells: rows
                .iter()
                .map(|r| r.iter().map(|c| c.is_none()).collect())
                .collect(),
        }
    }

    fn parse_csv(text: &str) -> Vec<Vec<String>> {
        csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(text.as_bytes())
            .records()
            .map(|r| r.unwrap().iter().map(String::from).collect())
            .collect()
    }

    #[test]
    fn tsv_is_unchanged() {
        let r = res(&["a", "b"], &[&[Some("1"), None]]);
        assert_eq!(render(&r, OutputFormat::Tsv).unwrap(), "a\tb\n1\tNULL\n");
    }

    #[test]
    fn csv_quotes_commas_quotes_and_newlines() {
        let r = res(
            &["a,b", "q"],
            &[
                &[Some("x,y"), Some("say \"hi\"")],
                &[Some("l1\nl2"), Some("cr\r\nlf")],
            ],
        );
        let out = render(&r, OutputFormat::Csv).unwrap();
        assert_eq!(
            out,
            "\"a,b\",q\n\"x,y\",\"say \"\"hi\"\"\"\n\"l1\nl2\",\"cr\r\nlf\"\n"
        );
        let back = parse_csv(&out);
        assert_eq!(back[0], ["a,b", "q"]);
        assert_eq!(back[1], ["x,y", "say \"hi\""]);
        assert_eq!(back[2], ["l1\nl2", "cr\r\nlf"]);
    }

    #[test]
    fn csv_tells_null_from_empty_string_and_the_word_null() {
        let r = res(&["a", "b", "c"], &[&[None, Some(""), Some("NULL")]]);
        assert_eq!(
            render(&r, OutputFormat::Csv).unwrap(),
            "a,b,c\n,\"\",NULL\n"
        );
    }

    #[test]
    fn csv_with_no_rows_prints_nothing_not_a_blank_line() {
        let r = res(&[], &[]);
        assert_eq!(render(&r, OutputFormat::Csv).unwrap(), "");
        assert_eq!(render(&r, OutputFormat::Json).unwrap(), "[]\n");
    }

    #[test]
    fn csv_single_column_null_row_is_not_a_blank_line() {
        let r = res(&["a"], &[&[None], &[Some("")]]);
        // A lone empty field would read as a blank line; quoting keeps the row.
        let out = render(&r, OutputFormat::Csv).unwrap();
        assert_eq!(out, "a\n\"\"\n\"\"\n");
    }

    #[test]
    fn json_is_an_array_of_objects_with_null() {
        let r = res(
            &["id", "name"],
            &[&[Some("1"), None], &[Some("2"), Some("")]],
        );
        let out = render(&r, OutputFormat::Json).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v,
            serde_json::json!([{"id":"1","name":null},{"id":"2","name":""}])
        );
        // Column order is kept.
        assert!(out.find("\"id\"").unwrap() < out.find("\"name\"").unwrap());
    }

    #[test]
    fn json_null_is_not_the_text_null() {
        let r = res(&["a", "b"], &[&[None, Some("NULL")]]);
        let v: serde_json::Value =
            serde_json::from_str(&render(&r, OutputFormat::Json).unwrap()).unwrap();
        assert_eq!(v, serde_json::json!([{"a":null,"b":"NULL"}]));
    }

    #[test]
    fn json_keeps_big_ints_and_decimals_exact() {
        let r = res(
            &["big", "dec"],
            &[&[
                Some("9223372036854775807"),
                Some("0.1000000000000000055511151231257827"),
            ]],
        );
        let out = render(&r, OutputFormat::Json).unwrap();
        assert!(out.contains("\"9223372036854775807\""), "{out}");
        assert!(
            out.contains("\"0.1000000000000000055511151231257827\""),
            "{out}"
        );
    }

    #[test]
    fn json_escapes_control_characters_and_keeps_unicode() {
        let r = res(&["t"], &[&[Some("a\"b\\c\n\t\u{1}é😀")]]);
        let v: serde_json::Value =
            serde_json::from_str(&render(&r, OutputFormat::Json).unwrap()).unwrap();
        assert_eq!(v[0]["t"], "a\"b\\c\n\t\u{1}é😀");
    }

    #[test]
    fn json_with_no_rows_is_an_empty_array() {
        let r = res(&["a"], &[]);
        assert_eq!(render(&r, OutputFormat::Json).unwrap().trim(), "[]");
        assert_eq!(render(&r, OutputFormat::Csv).unwrap(), "a\n");
    }

    #[test]
    fn json_refuses_duplicate_column_names() {
        let r = res(&["a", "a"], &[&[Some("1"), Some("2")]]);
        let err = render(&r, OutputFormat::Json).unwrap_err().to_string();
        assert!(err.contains("duplicate column"), "{err}");
    }

    #[test]
    fn masked_cells_are_text_not_null_in_every_format() {
        let mut r = res(&["email"], &[&[None]]);
        r.rows[0][0] = "***".to_string();
        r.null_cells[0][0] = false;
        r.masked_columns = vec!["email".into()];
        assert_eq!(render(&r, OutputFormat::Csv).unwrap(), "email\n***\n");
        assert!(render(&r, OutputFormat::Json).unwrap().contains("\"***\""));
    }
}
