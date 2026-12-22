//! The text of the query box and its cursor.

/// Single-line input. `cursor` counts characters, not bytes, so editing
/// never splits a multi-byte character.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryInput {
    text: String,
    cursor: usize,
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
        self.text = text.into();
        self.end();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn insert_char(&mut self, c: char) {
        let i = self.byte_index(self.cursor);
        self.text.insert(i, c);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            let i = self.byte_index(self.cursor);
            self.text.remove(i);
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        if self.cursor < self.text.chars().count() {
            self.cursor += 1;
        }
    }

    pub fn end(&mut self) {
        self.cursor = self.text.chars().count();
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
}
