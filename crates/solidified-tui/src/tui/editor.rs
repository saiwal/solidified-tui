//! A small multi-line text editor for composing posts: cursor movement,
//! editing anywhere, word wrap with correct cursor placement. Positions are in
//! chars (not bytes), so multi-byte text is safe everywhere.

use unicode_width::UnicodeWidthChar;

#[derive(Debug, Clone)]
pub struct Editor {
    lines: Vec<Vec<char>>,
    /// Cursor: line index and char column (0..=len).
    row: usize,
    col: usize,
    /// Column kept while moving up/down through shorter lines.
    want_col: Option<usize>,
    /// First visible wrapped row (kept by `view`).
    pub scroll: usize,
    /// One line only (titles): newlines become spaces.
    single_line: bool,
}

/// Empty, with the one line every editor has (a derived default had none).
impl Default for Editor {
    fn default() -> Self {
        Self {
            lines: vec![Vec::new()],
            row: 0,
            col: 0,
            want_col: None,
            scroll: 0,
            single_line: false,
        }
    }
}

impl Editor {
    pub fn new(text: &str) -> Self {
        let mut e = Self::default();
        e.insert_str(text);
        e
    }

    pub fn single_line(text: &str) -> Self {
        let mut e = Self {
            single_line: true,
            ..Default::default()
        };
        e.insert_str(text);
        e
    }

    pub fn text(&self) -> String {
        self.lines
            .iter()
            .map(|l| l.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The cursor is on the first / last line (multi-line fields hand ↑/↓
    /// on to the next field there).
    pub fn at_top(&self) -> bool {
        self.row == 0
    }

    pub fn at_bottom(&self) -> bool {
        self.row + 1 == self.lines.len()
    }

    pub fn is_blank(&self) -> bool {
        self.lines
            .iter()
            .all(|l| l.iter().all(|c| c.is_whitespace()))
    }

    fn line(&self) -> &Vec<char> {
        &self.lines[self.row]
    }

    pub fn insert_char(&mut self, c: char) {
        if c == '\n' {
            if self.single_line {
                return self.insert_char(' ');
            }
            let rest = self.lines[self.row].split_off(self.col);
            self.lines.insert(self.row + 1, rest);
            self.row += 1;
            self.col = 0;
        } else if c != '\r' {
            self.lines[self.row].insert(self.col, if c == '\t' { ' ' } else { c });
            self.col += 1;
        }
        self.want_col = None;
    }

    /// Pastes text at the cursor (bracketed paste arrives as one string).
    /// Terminals often send line breaks in a paste as `\r`: treat `\r\n` and a
    /// lone `\r` as a newline.
    pub fn insert_str(&mut self, s: &str) {
        for c in s.replace("\r\n", "\n").replace('\r', "\n").chars() {
            self.insert_char(c);
        }
    }

    pub fn backspace(&mut self) {
        if self.col > 0 {
            self.col -= 1;
            self.lines[self.row].remove(self.col);
        } else if self.row > 0 {
            let line = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.lines[self.row].len();
            self.lines[self.row].extend(line);
        }
        self.want_col = None;
    }

    pub fn delete(&mut self) {
        if self.col < self.line().len() {
            self.lines[self.row].remove(self.col);
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].extend(next);
        }
        self.want_col = None;
    }

    pub fn left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.line().len();
        }
        self.want_col = None;
    }

    pub fn right(&mut self) {
        if self.col < self.line().len() {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
        self.want_col = None;
    }

    /// Up/down by logical line, keeping the column across shorter lines.
    pub fn vertical(&mut self, delta: isize) {
        let want = *self.want_col.get_or_insert(self.col);
        let max = self.lines.len() as isize - 1;
        self.row = (self.row as isize + delta).clamp(0, max) as usize;
        self.col = want.min(self.line().len());
    }

    pub fn home(&mut self) {
        self.col = 0;
        self.want_col = None;
    }

    pub fn end(&mut self) {
        self.col = self.line().len();
        self.want_col = None;
    }

    pub fn doc_start(&mut self) {
        (self.row, self.col, self.want_col) = (0, 0, None);
    }

    pub fn doc_end(&mut self) {
        self.row = self.lines.len() - 1;
        self.col = self.line().len();
        self.want_col = None;
    }

    /// Start of the previous word (crossing line starts).
    pub fn word_left(&mut self) {
        if self.col == 0 {
            return self.left();
        }
        let l = self.line();
        let mut c = self.col;
        while c > 0 && l[c - 1].is_whitespace() {
            c -= 1;
        }
        while c > 0 && !l[c - 1].is_whitespace() {
            c -= 1;
        }
        self.col = c;
        self.want_col = None;
    }

    /// End of the next word (crossing line ends).
    pub fn word_right(&mut self) {
        let len = self.line().len();
        if self.col == len {
            return self.right();
        }
        let l = self.line();
        let mut c = self.col;
        while c < len && l[c].is_whitespace() {
            c += 1;
        }
        while c < len && !l[c].is_whitespace() {
            c += 1;
        }
        self.col = c;
        self.want_col = None;
    }

    /// Ctrl+W: delete back to the start of the word.
    pub fn delete_word_back(&mut self) {
        let end = (self.row, self.col);
        self.word_left();
        if self.row == end.0 {
            self.lines[self.row].drain(self.col..end.1);
        } else {
            // Crossed a line start: same as backspace at column 0.
            self.row = end.0;
            self.col = end.1;
            self.backspace();
        }
    }

    /// Ctrl+U: delete to the start of the line.
    pub fn delete_to_start(&mut self) {
        self.lines[self.row].drain(..self.col);
        self.col = 0;
    }

    /// Ctrl+K: delete to the end of the line.
    pub fn delete_to_end(&mut self) {
        let c = self.col;
        self.lines[self.row].truncate(c);
    }

    /// Word-wraps for `width` columns. Returns the visible rows (`height` of
    /// them, scrolled so the cursor is on screen) and the cursor's
    /// position within them as (row, col) in screen cells.
    pub fn view(&mut self, width: usize, height: usize) -> (Vec<String>, (usize, usize)) {
        let width = width.max(2);
        let mut rows: Vec<String> = Vec::new();
        let mut cursor = (0, 0);
        for (li, line) in self.lines.iter().enumerate() {
            let segs = wrap(line, width);
            for (si, &(s, e)) in segs.iter().enumerate() {
                let last = si + 1 == segs.len();
                if li == self.row && self.col >= s && (self.col < e || (last && self.col == e)) {
                    let x: usize = line[s..self.col]
                        .iter()
                        .map(|c| c.width().unwrap_or(0))
                        .sum();
                    cursor = (rows.len(), x);
                }
                rows.push(line[s..e].iter().collect());
            }
        }
        // Cursor at the very end of a full row wraps to the next one.
        if cursor.1 >= width {
            cursor = (cursor.0 + 1, 0);
            if cursor.0 >= rows.len() {
                rows.push(String::new());
            }
        }
        let height = height.max(1);
        if cursor.0 < self.scroll {
            self.scroll = cursor.0;
        } else if cursor.0 >= self.scroll + height {
            self.scroll = cursor.0 + 1 - height;
        }
        let visible = rows.into_iter().skip(self.scroll).take(height).collect();
        (visible, (cursor.0 - self.scroll, cursor.1))
    }
}

/// Splits a line into char ranges of at most `width` cells, breaking after
/// the last space when one fits (word wrap), else mid-word.
pub fn wrap(line: &[char], width: usize) -> Vec<(usize, usize)> {
    if line.is_empty() {
        return vec![(0, 0)];
    }
    let mut out = Vec::new();
    let mut s = 0;
    while s < line.len() {
        let mut w = 0;
        let mut e = s;
        while e < line.len() {
            let cw = line[e].width().unwrap_or(0);
            if w + cw > width {
                break;
            }
            w += cw;
            e += 1;
        }
        if e < line.len()
            && let Some(sp) = (s + 1..=e).rev().find(|&i| line[i - 1] == ' ')
        {
            e = sp;
        }
        if e == s {
            e = s + 1; // a char wider than the whole width
        }
        out.push((s, e));
        s = e;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_anywhere() {
        let mut e = Editor::new("hello world");
        e.home();
        e.insert_str("Oh, ");
        assert_eq!(e.text(), "Oh, hello world");
        e.end();
        e.word_left();
        e.insert_char('\n');
        assert_eq!(e.text(), "Oh, hello \nworld");
        e.backspace();
        assert_eq!(e.text(), "Oh, hello world");
        e.doc_start();
        e.delete();
        assert_eq!(e.text(), "h, hello world");
        e.end();
        e.delete_word_back();
        assert_eq!(e.text(), "h, hello ");
        e.home();
        e.word_right();
        e.delete_to_end();
        assert_eq!(e.text(), "h,");
        e.end();
        e.delete_to_start();
        assert_eq!(e.text(), "");
    }

    #[test]
    fn vertical_keeps_the_column_and_unicode_is_safe() {
        let mut e = Editor::new("ünïcödé line\nab\nanother line");
        e.doc_start();
        for _ in 0..7 {
            e.right(); // after "ünïcödé"
        }
        e.vertical(1); // "ab": clamps to 2
        e.vertical(1); // back to column 8
        e.insert_char('X');
        assert_eq!(e.text(), "ünïcödé line\nab\nanotherX line");
        e.doc_start();
        e.right();
        e.backspace();
        assert_eq!(e.text().lines().next(), Some("nïcödé line"));
        assert!(Editor::new("  \n ").is_blank());
    }

    #[test]
    fn pasted_line_breaks_survive_any_convention() {
        for paste in ["one\ntwo", "one\rtwo", "one\r\ntwo"] {
            assert_eq!(Editor::new(paste).text(), "one\ntwo", "{paste:?}");
        }
    }

    #[test]
    fn single_line_titles_have_no_newlines() {
        let mut t = Editor::single_line("a\nb");
        t.insert_char('\n');
        assert_eq!(t.text(), "a b ");
    }

    #[test]
    fn wrapped_view_places_the_cursor() {
        let mut e = Editor::new("the quick brown fox jumps");
        e.doc_end();
        let (rows, cur) = e.view(10, 10);
        assert_eq!(rows, ["the quick ", "brown fox ", "jumps"]);
        assert_eq!(cur, (2, 5));
        e.doc_start();
        for _ in 0..12 {
            e.right(); // inside "brown"
        }
        assert_eq!(e.view(10, 10).1, (1, 2));
        // Scrolls to keep the cursor visible.
        e.doc_end();
        let (rows, cur) = e.view(10, 2);
        assert_eq!((rows.len(), cur.0), (2, 1));
        // Wide characters count as two cells.
        let mut w = Editor::new("日本語テキスト");
        w.doc_end();
        let (rows, cur) = w.view(6, 5);
        assert_eq!(rows, ["日本語", "テキス", "ト"]);
        assert_eq!(cur, (2, 2));
    }
}
