/// Columns taken by the `"> "` prompt (and the matching continuation indent).
pub const PREFIX_W: usize = 2;

/// Maximum number of undo snapshots kept.
const UNDO_LIMIT: usize = 200;

/// A multi-line text buffer with a cursor, hard-wrapped to the input box width.
///
/// Text is stored as chars and every char is assumed to occupy one column, which
/// matches the wrapping model used for the rest of the UI.
#[derive(Debug, Default)]
pub struct Editor {
    buf: Vec<char>,
    /// Cursor position as a char index into `buf` (0..=len).
    cursor: usize,
    undo: Vec<(Vec<char>, usize)>,
    redo: Vec<(Vec<char>, usize)>,
}

impl Editor {
    pub fn text(&self) -> String {
        self.buf.iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Replace the whole buffer, placing the cursor at the end.
    pub fn set_text(&mut self, s: &str) {
        self.snapshot();
        self.buf = s.chars().collect();
        self.cursor = self.buf.len();
    }

    pub fn clear(&mut self) {
        if !self.buf.is_empty() {
            self.snapshot();
        }
        self.buf.clear();
        self.cursor = 0;
    }

    fn snapshot(&mut self) {
        self.undo.push((self.buf.clone(), self.cursor));
        if self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    pub fn undo(&mut self) {
        if let Some((buf, cursor)) = self.undo.pop() {
            let old = std::mem::replace(&mut self.buf, buf);
            self.redo.push((old, self.cursor));
            self.cursor = cursor;
        }
    }

    pub fn redo(&mut self) {
        if let Some((buf, cursor)) = self.redo.pop() {
            let old = std::mem::replace(&mut self.buf, buf);
            self.undo.push((old, self.cursor));
            self.cursor = cursor;
        }
    }

    pub fn insert_char(&mut self, c: char) {
        self.snapshot();
        self.buf.insert(self.cursor, c);
        self.cursor += 1;
    }

    pub fn newline(&mut self) {
        self.insert_char('\n');
    }

    /// Insert pasted text, normalizing line endings and dropping control chars.
    pub fn insert_str(&mut self, s: &str) {
        let s = s
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ");
        let chars: Vec<char> = s
            .chars()
            .filter(|&c| c == '\n' || !c.is_control())
            .collect();
        if chars.is_empty() {
            return;
        }
        self.snapshot();
        let n = chars.len();
        self.buf.splice(self.cursor..self.cursor, chars);
        self.cursor += n;
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.snapshot();
            self.cursor -= 1;
            self.buf.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.buf.len() {
            self.snapshot();
            self.buf.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.buf.len());
    }

    /// Start index of the logical line containing `pos`.
    fn line_start(&self, pos: usize) -> usize {
        (0..pos)
            .rev()
            .find(|&i| self.buf[i] == '\n')
            .map_or(0, |i| i + 1)
    }

    /// End index (position of the `\n`, or buffer length) of the line containing `pos`.
    fn line_end(&self, pos: usize) -> usize {
        (pos..self.buf.len())
            .find(|&i| self.buf[i] == '\n')
            .unwrap_or(self.buf.len())
    }

    pub fn home(&mut self) {
        self.cursor = self.line_start(self.cursor);
    }

    pub fn end(&mut self) {
        self.cursor = self.line_end(self.cursor);
    }

    fn word_left_pos(&self) -> usize {
        let mut i = self.cursor;
        while i > 0 && self.buf[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !self.buf[i - 1].is_whitespace() {
            i -= 1;
        }
        i
    }

    fn word_right_pos(&self) -> usize {
        let n = self.buf.len();
        let mut i = self.cursor;
        while i < n && self.buf[i].is_whitespace() {
            i += 1;
        }
        while i < n && !self.buf[i].is_whitespace() {
            i += 1;
        }
        i
    }

    pub fn word_left(&mut self) {
        self.cursor = self.word_left_pos();
    }

    pub fn word_right(&mut self) {
        self.cursor = self.word_right_pos();
    }

    pub fn delete_word_back(&mut self) {
        let p = self.word_left_pos();
        if p < self.cursor {
            self.snapshot();
            self.buf.drain(p..self.cursor);
            self.cursor = p;
        }
    }

    pub fn delete_word_forward(&mut self) {
        let p = self.word_right_pos();
        if p > self.cursor {
            self.snapshot();
            self.buf.drain(self.cursor..p);
        }
    }

    /// Delete from the start of the current line to the cursor (Ctrl+U).
    pub fn kill_to_line_start(&mut self) {
        let s = self.line_start(self.cursor);
        if s < self.cursor {
            self.snapshot();
            self.buf.drain(s..self.cursor);
            self.cursor = s;
        }
    }

    /// Delete from the cursor to the end of the current line, or join with the
    /// next line when already at the end (Ctrl+K).
    pub fn kill_to_line_end(&mut self) {
        let e = self.line_end(self.cursor);
        if e > self.cursor {
            self.snapshot();
            self.buf.drain(self.cursor..e);
        } else if e < self.buf.len() {
            self.delete();
        }
    }

    /// Move the cursor one visual row up, given `cw` content columns per row.
    /// Returns false when the cursor is already on the first row.
    pub fn move_up(&mut self, cw: usize) -> bool {
        let cw = cw.max(1);
        let start = self.line_start(self.cursor);
        let col = self.cursor - start;
        if col >= cw {
            self.cursor -= cw;
            return true;
        }
        if start == 0 {
            return false;
        }
        let prev_end = start - 1;
        let prev_start = self.line_start(prev_end);
        let plen = prev_end - prev_start;
        let target = (plen / cw) * cw + col;
        self.cursor = prev_start + target.min(plen);
        true
    }

    /// Move the cursor one visual row down. Returns false on the last row.
    pub fn move_down(&mut self, cw: usize) -> bool {
        let cw = cw.max(1);
        let start = self.line_start(self.cursor);
        let end = self.line_end(self.cursor);
        let len = end - start;
        let col = self.cursor - start;
        if col / cw < len / cw {
            self.cursor = start + (col + cw).min(len);
            return true;
        }
        if end == self.buf.len() {
            return false;
        }
        let next_start = end + 1;
        let nlen = self.line_end(next_start) - next_start;
        self.cursor = next_start + (col % cw).min(nlen);
        true
    }

    /// Lay the text out into visual rows of at most `width` columns (prompt
    /// included). Returns the rows and the cursor's `(row, col)` in that layout.
    ///
    /// Each logical line occupies `len / cw + 1` rows, so a line filled exactly to
    /// the width gets a fresh row for the cursor to sit on.
    pub fn layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let cw = width.saturating_sub(PREFIX_W).max(1);
        let mut rows = Vec::new();
        let mut cursor = (0, PREFIX_W);
        let mut start = 0;
        for (li, line) in self.buf.split(|&c| c == '\n').enumerate() {
            let row0 = rows.len();
            for r in 0..=line.len() / cw {
                let a = (r * cw).min(line.len());
                let b = ((r + 1) * cw).min(line.len());
                let prefix = if li == 0 && r == 0 { "> " } else { "  " };
                let chunk: String = line[a..b].iter().collect();
                rows.push(format!("{prefix}{chunk}"));
            }
            if self.cursor >= start && self.cursor <= start + line.len() {
                let col = self.cursor - start;
                cursor = (row0 + col / cw, PREFIX_W + col % cw);
            }
            start += line.len() + 1;
        }
        (rows, cursor)
    }

    /// Text columns per row for an input box `width` columns wide.
    pub fn content_width(width: usize) -> usize {
        width.saturating_sub(PREFIX_W).max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(s: &str) -> Editor {
        let mut e = Editor::default();
        e.insert_str(s);
        e
    }

    #[test]
    fn inserts_and_deletes() {
        let mut e = editor("hello");
        e.left();
        e.insert_char('X');
        assert_eq!(e.text(), "hellXo");
        e.backspace();
        e.delete();
        assert_eq!(e.text(), "hell");
    }

    #[test]
    fn paste_normalizes_line_endings() {
        let e = editor("a\r\nb\rc\td");
        assert_eq!(e.text(), "a\nb\nc    d");
    }

    #[test]
    fn word_motion_and_deletion() {
        let mut e = editor("one two  three");
        e.delete_word_back();
        assert_eq!(e.text(), "one two  ");
        e.word_left();
        e.word_left();
        e.delete_word_forward();
        assert_eq!(e.text(), " two  ");
    }

    #[test]
    fn undo_and_redo() {
        let mut e = editor("abc");
        e.backspace();
        assert_eq!(e.text(), "ab");
        e.undo();
        assert_eq!(e.text(), "abc");
        e.redo();
        assert_eq!(e.text(), "ab");
    }

    #[test]
    fn kill_line_parts() {
        let mut e = editor("first\nsecond");
        e.left();
        e.left();
        e.kill_to_line_start();
        assert_eq!(e.text(), "first\nnd");
        e.kill_to_line_end();
        assert_eq!(e.text(), "first\n");
    }

    #[test]
    fn layout_wraps_and_places_cursor() {
        // width 6 → 4 content columns per row.
        let e = editor("abcdefgh\nxy");
        let (rows, cursor) = e.layout(6);
        assert_eq!(rows, vec!["> abcd", "  efgh", "  ", "  xy"]);
        assert_eq!(cursor, (3, 4));
    }

    #[test]
    fn vertical_motion_across_wrapped_and_logical_lines() {
        let mut e = editor("abcdefgh\nxy");
        // The first line lays out as [abcd][efgh][], so from the end of "xy" the
        // cursor first lands on the empty third row (clamped to the line end).
        assert!(e.move_up(4));
        assert_eq!(e.cursor, 8);
        assert!(e.move_up(4));
        assert_eq!(e.cursor, 4);
        assert!(e.move_up(4));
        assert_eq!(e.cursor, 0);
        assert!(!e.move_up(4));
        assert!(e.move_down(4));
        assert_eq!(e.cursor, 4);
        assert!(e.move_down(4));
        assert!(e.move_down(4));
        assert_eq!(e.cursor, 9);
        assert!(!e.move_down(4));
    }
}
