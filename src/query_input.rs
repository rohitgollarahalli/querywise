//! The text of the query box and its cursor.

use unicode_width::UnicodeWidthStr;

/// Multi-line input. `cursor` counts characters, not bytes, so editing
/// never splits a multi-byte character. Lines are separated by `\n`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryInput {
    text: String,
    cursor: usize,
    /// Column in terminal cells that `up`/`down` aim for, so a short line on
    /// the way does not lose it. Any other move or edit clears it.
    goal: Option<usize>,
}

/// The part of the text that is on screen.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub lines: Vec<String>,
    /// Index of the first shown line in the whole text.
    pub first: usize,
    /// Cursor line, counted from the first shown line.
    pub cursor_row: usize,
    /// Cursor column in terminal cells.
    pub cursor_col: usize,
}

impl QueryInput {
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Cursor position in characters.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// The text left of the cursor.
    pub fn before_cursor(&self) -> &str {
        &self.text[..self.byte_index(self.cursor)]
    }

    /// Replaces the text and puts the cursor at the end.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.goal = None;
        self.text = text.into().replace("\r\n", "\n").replace('\r', "\n");
        self.end();
    }

    pub fn clear(&mut self) {
        self.goal = None;
        self.text.clear();
        self.cursor = 0;
    }

    pub fn insert_char(&mut self, c: char) {
        self.goal = None;
        let c = if c == '\r' { '\n' } else { c };
        let i = self.byte_index(self.cursor);
        self.text.insert(i, c);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) {
        self.goal = None;
        if self.cursor > 0 {
            self.cursor -= 1;
            let i = self.byte_index(self.cursor);
            self.text.remove(i);
        }
    }

    /// Replaces the `n` characters left of the cursor with `with`.
    pub fn replace_before_cursor(&mut self, n: usize, with: &str) {
        let n = n.min(self.cursor);
        let start = self.byte_index(self.cursor - n);
        let end = self.byte_index(self.cursor);
        self.text.replace_range(start..end, with);
        self.cursor = self.cursor - n + with.chars().count();
    }

    pub fn left(&mut self) {
        self.goal = None;
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.goal = None;
        if self.cursor < self.text.chars().count() {
            self.cursor += 1;
        }
    }

    pub fn end(&mut self) {
        self.goal = None;
        self.cursor = self.text.chars().count();
    }

    /// Inserts a line break at the cursor.
    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    /// Number of lines; a trailing `\n` starts an empty last line.
    pub fn line_count(&self) -> usize {
        self.text.split('\n').count()
    }

    /// Cursor line and column, both counted from 0, the column in characters.
    pub fn row_col(&self) -> (usize, usize) {
        let before = self.before_cursor();
        let row = before.matches('\n').count();
        let col = before
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .chars()
            .count();
        (row, col)
    }

    /// Moves to the same column on the line above (or its end, if shorter).
    /// Returns false, and does nothing, on the first line.
    pub fn up(&mut self) -> bool {
        let (row, _) = self.row_col();
        if row == 0 {
            return false;
        }
        self.move_to_line(row - 1);
        true
    }

    /// Moves to the same column on the line below (or its end, if shorter).
    /// Returns false, and does nothing, on the last line.
    pub fn down(&mut self) -> bool {
        let (row, _) = self.row_col();
        if row + 1 >= self.line_count() {
            return false;
        }
        self.move_to_line(row + 1);
        true
    }

    /// Start of the current line.
    pub fn home(&mut self) {
        self.goal = None;
        let (row, _) = self.row_col();
        self.cursor = self.line_start(row);
    }

    /// End of the current line.
    pub fn line_end(&mut self) {
        self.goal = None;
        let (row, _) = self.row_col();
        self.cursor = self.line_start(row) + self.line_len(row);
    }

    /// At most `max_rows` lines around the cursor, scrolled so the cursor
    /// line is inside.
    pub fn view(&self, max_rows: usize) -> View {
        let max_rows = max_rows.max(1);
        let (row, _) = self.row_col();
        let total = self.line_count();
        let first = (row + 1)
            .saturating_sub(max_rows)
            .min(total.saturating_sub(max_rows));
        let lines = self
            .text
            .split('\n')
            .skip(first)
            .take(max_rows)
            .map(str::to_string)
            .collect();
        let line = self.before_cursor().rsplit('\n').next().unwrap_or_default();
        View {
            lines,
            first,
            cursor_row: row - first,
            cursor_col: line.width(),
        }
    }

    /// Moves to line `row` at the goal column, set from the cursor on the
    /// first vertical move.
    fn move_to_line(&mut self, row: usize) {
        let goal = match self.goal {
            Some(g) => g,
            None => self.view_width(),
        };
        self.goal = Some(goal);
        self.cursor = self.line_start(row) + self.col_for_width(row, goal);
    }

    fn view_width(&self) -> usize {
        self.before_cursor()
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .width()
    }

    /// Column on line `row` that is as far right, in terminal cells, as
    /// `target`, without going past the end of the line or into the middle of
    /// a wide character.
    fn col_for_width(&self, row: usize, target: usize) -> usize {
        use unicode_width::UnicodeWidthChar;
        let mut width = 0;
        let mut col = 0;
        for c in self.text.split('\n').nth(row).unwrap_or_default().chars() {
            let w = c.width().unwrap_or(0);
            if width + w > target {
                break;
            }
            width += w;
            col += 1;
        }
        col
    }

    fn line_start(&self, row: usize) -> usize {
        self.text
            .split('\n')
            .take(row)
            .map(|l| l.chars().count() + 1)
            .sum()
    }

    fn line_len(&self, row: usize) -> usize {
        self.text
            .split('\n')
            .nth(row)
            .map_or(0, |l| l.chars().count())
    }

    fn byte_index(&self, chars: usize) -> usize {
        self.text
            .char_indices()
            .nth(chars)
            .map_or(self.text.len(), |(i, _)| i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_before_cursor_swaps_chars_and_keeps_the_rest() {
        let mut q = input("SELECT é FROM t");
        q.cursor = 8;
        q.replace_before_cursor(1, "日本");
        assert_eq!(q.text(), "SELECT 日本 FROM t");
        assert_eq!(q.cursor(), 9);
        q.replace_before_cursor(99, "x");
        assert_eq!(q.text(), "x FROM t");
    }

    fn input(text: &str) -> QueryInput {
        let mut q = QueryInput::default();
        q.set_text(text);
        q
    }

    #[test]
    fn insert_multi_byte_characters_at_end_and_middle() {
        let mut q = QueryInput::default();
        for c in ['é', 'x', '日'] {
            q.insert_char(c);
        }
        assert_eq!(q.text(), "éx日");
        assert_eq!(q.cursor(), 3);

        let mut q = input("ab");
        q.left();
        for c in ['é', 'x', '日'] {
            q.insert_char(c);
        }
        assert_eq!(q.text(), "aéx日b");
        assert_eq!(q.before_cursor(), "aéx日");
    }

    #[test]
    fn backspace_removes_whole_characters() {
        let mut q = input("é x 日");
        let mut seen = Vec::new();
        while q.cursor() > 0 {
            q.backspace();
            seen.push(q.text().to_string());
        }
        assert_eq!(seen, ["é x ", "é x", "é ", "é", ""]);
        q.backspace();
        assert_eq!(q.text(), "");
    }

    #[test]
    fn backspace_in_the_middle() {
        let mut q = input("a日b");
        q.left();
        q.backspace();
        assert_eq!(q.text(), "ab");
        assert_eq!(q.before_cursor(), "a");
    }

    #[test]
    fn left_and_right_step_over_multi_byte_characters() {
        let mut q = input("é日");
        q.left();
        assert_eq!(q.before_cursor(), "é");
        q.left();
        q.left();
        assert_eq!(q.cursor(), 0);
        q.right();
        q.insert_char('x');
        assert_eq!(q.text(), "éx日");
        q.right();
        q.right();
        assert_eq!(q.cursor(), 3);
        assert_eq!(q.before_cursor(), "éx日");
    }

    #[test]
    fn set_text_puts_cursor_at_end() {
        let mut q = input("ab");
        q.left();
        q.set_text("日本é");
        assert_eq!(q.cursor(), 3);
        q.insert_char('!');
        assert_eq!(q.text(), "日本é!");
    }

    #[test]
    fn newline_splits_a_line_at_the_cursor() {
        let mut q = input("SELECT 1 + 1");
        for _ in 0..4 {
            q.left();
        }
        q.insert_newline();
        assert_eq!(q.text(), "SELECT 1\n + 1");
        assert_eq!(q.row_col(), (1, 0));
        assert_eq!(q.line_count(), 2);
    }

    #[test]
    fn backspace_at_line_start_joins_lines() {
        let mut q = input("ab\ncd");
        q.left();
        q.left();
        assert_eq!(q.row_col(), (1, 0));
        q.backspace();
        assert_eq!(q.text(), "abcd");
        assert_eq!(q.row_col(), (0, 2));
    }

    #[test]
    fn trailing_newline_counts_as_a_line() {
        let mut q = input("a");
        q.insert_newline();
        assert_eq!(q.line_count(), 2);
        assert_eq!(q.row_col(), (1, 0));
    }

    #[test]
    fn up_and_down_move_between_lines_and_clamp_the_column() {
        let mut q = input("abcdef\nxy\n日本語é");
        assert_eq!(q.row_col(), (2, 4));
        assert!(q.up());
        assert_eq!(q.row_col(), (1, 2));
        assert!(q.up());
        // The goal column (7 cells) is kept across the short line.
        assert_eq!(q.row_col(), (0, 6));
        assert!(!q.up(), "first line: nothing to move to");
        assert_eq!(q.row_col(), (0, 6));
        assert!(q.down());
        assert!(q.down());
        assert_eq!(q.row_col(), (2, 4));
        assert!(!q.down(), "last line: nothing to move to");
    }

    #[test]
    fn home_and_end_work_on_the_current_line() {
        let mut q = input("日本\nabc");
        q.left();
        q.home();
        assert_eq!(q.row_col(), (1, 0));
        q.line_end();
        assert_eq!(q.row_col(), (1, 3));
        q.up();
        q.line_end();
        assert_eq!(q.row_col(), (0, 2));
        q.home();
        assert_eq!(q.cursor(), 0);
    }

    #[test]
    fn left_and_right_cross_line_breaks() {
        let mut q = input("a\nb");
        q.left();
        q.left();
        assert_eq!(q.row_col(), (0, 1));
        q.right();
        assert_eq!(q.row_col(), (1, 0));
    }

    #[test]
    fn view_scrolls_to_keep_the_cursor_visible() {
        let mut q = input("1\n2\n3\n4\n5\n6\n7\n8");
        let v = q.view(3);
        assert_eq!((v.first, v.cursor_row), (5, 2));
        assert_eq!(v.lines, ["6", "7", "8"]);
        while q.up() {}
        let v = q.view(3);
        assert_eq!((v.first, v.cursor_row), (0, 0));
        assert_eq!(v.lines, ["1", "2", "3"]);
        for _ in 0..4 {
            q.down();
        }
        let v = q.view(3);
        assert_eq!(v.lines, ["3", "4", "5"]);
        assert_eq!(v.cursor_row, 2);
    }

    #[test]
    fn view_reports_display_width_of_the_cursor_column() {
        let q = input("x\n日本é");
        let v = q.view(6);
        assert_eq!((v.cursor_row, v.cursor_col), (1, 5));
    }

    #[test]
    fn up_and_down_keep_the_display_column() {
        let mut q = input("日本語\nabcdef");
        // Column 3 on the ASCII line is 3 cells; the wide line has cells
        // 0-1, 2-3, 4-5, so the cursor stays before the second character.
        for _ in 0..3 {
            q.left();
        }
        assert_eq!(q.row_col(), (1, 3));
        assert!(q.up());
        assert_eq!(q.row_col(), (0, 1));
        q.right();
        assert_eq!(q.row_col(), (0, 2));
        assert!(q.down());
        assert_eq!(q.row_col(), (1, 4));
    }

    #[test]
    fn line_breaks_from_windows_and_old_mac_text_become_newlines() {
        let mut q = QueryInput::default();
        q.set_text("a\r\nb\rc");
        assert_eq!(q.text(), "a\nb\nc");
        assert_eq!(q.line_count(), 3);
        q.insert_char('\r');
        assert_eq!(q.text(), "a\nb\nc\n");
    }

    #[test]
    fn view_with_more_rows_than_lines_shows_everything() {
        let mut q = input("1\n2\n3");
        q.up();
        let v = q.view(6);
        assert_eq!((v.first, v.cursor_row), (0, 1));
        assert_eq!(v.lines, ["1", "2", "3"]);
        let v = q.view(2);
        assert_eq!((v.first, v.cursor_row), (0, 1));
        assert_eq!(v.lines, ["1", "2"]);
    }

    #[test]
    fn goal_column_survives_a_short_or_empty_line() {
        let mut q = input("abcdef\n\nabcdef");
        assert!(q.up());
        assert_eq!(q.row_col(), (1, 0));
        assert!(q.up());
        assert_eq!(q.row_col(), (0, 6));
        assert!(q.down());
        assert!(q.down());
        assert_eq!(q.row_col(), (2, 6));
    }

    #[test]
    fn goal_column_is_reset_by_horizontal_moves_and_edits() {
        let mut q = input("abcdef\n\nabcdef");
        q.up();
        q.up();
        q.left();
        assert_eq!(q.row_col(), (0, 5));
        q.down();
        q.down();
        assert_eq!(q.row_col(), (2, 5), "left reset the goal from 6 to 5");
        let mut q = input("abcdef\n\nabcdefgh");
        q.up();
        q.up();
        q.insert_char('x');
        q.down();
        q.down();
        assert_eq!(q.row_col(), (2, 7), "typing reset the goal from 8 to 7");
        q.up();
        q.up();
        q.home();
        q.down();
        q.down();
        assert_eq!(q.row_col(), (2, 0), "home reset the goal");
        q.up();
        q.up();
        q.line_end();
        q.down();
        q.down();
        assert_eq!(q.row_col(), (2, 7), "line end reset the goal to 7");
        q.set_text("abcdef\n\nabcdef");
        q.up();
        q.set_text("abcdef\n\nabc");
        q.up();
        q.up();
        assert_eq!(q.row_col(), (0, 3));
    }

    #[test]
    fn goal_column_counts_display_cells_with_wide_characters() {
        // "日本語" is 6 cells; the middle line is too short to hold the column.
        let mut q = input("日本語\nab\nabcdef");
        assert!(q.up());
        assert_eq!(q.row_col(), (1, 2));
        assert!(q.up());
        assert_eq!(q.row_col(), (0, 3));
        assert!(q.down());
        assert!(q.down());
        assert_eq!(q.row_col(), (2, 6));
        // Landing inside a wide character stops before it.
        let mut q = input("日本語\nabcde");
        q.up();
        assert_eq!(q.row_col(), (0, 2));
    }
}
