//! A session's output as plain text, for a download of its whole history
//! (`GET /sessions/<id>/history.txt`; Issue #140).
//!
//! The stream is read piece by piece and its state carries over from one
//! piece to the next: a sequence or a character cut by a boundary is read
//! as one. What comes out is the text of the lines that left the screen —
//! the stream is read onto a screen of the terminal's size, as a terminal
//! reads it, and a row that scrolls off its top is a line of the text.
//!
//! - Escape sequences and control characters are left out.
//! - What a full-screen program drew (the alt screen) is left out.
//! - The cursor is followed, along the row and between the rows: a
//!   progress line that is rewritten in place is one line, with its last
//!   state; a screen that is drawn again over itself (a Windows console
//!   does that for every page that attaches) adds no line.
//! - A line that wrapped at the screen's last column is one line.
//! - What a row held when the screen was cleared stays in the text: a
//!   clear from the top down gives the rows out before it erases them.
//!
//! The stream does not say how large the terminal was. The reader is
//! told (the session's size); a position beyond that size makes the
//! screen that much larger from there on.

use crate::transcript::Utf8Stream;
use std::collections::VecDeque;

/// A screen is at most this large (a position beyond is the edge).
const COLS_MOST: usize = 2000;
const ROWS_MOST: usize = 500;

/// A cell nothing was written to (a blank; behind the last written cell
/// of a row it is not text at all).
const UNSET: char = '\0';
/// The second cell of a character two columns wide.
const SECOND: char = '\u{1}';

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum State {
    #[default]
    Ground,
    Esc,
    /// After `ESC (` and its like: up to the final character.
    Inter,
    Csi,
    /// An OSC: BEL ends it, and what ends every string.
    Osc,
    /// The `ESC` that ended an OSC: of an ST, or it was cut off.
    OscEsc,
    /// A DCS, SOS, PM or APC: ESC, CAN and SUB end it (BT-009 FR-53).
    Str,
}

/// How many columns a character takes: none (it joins the one before),
/// one or two. The page's rule (`tcCharWidth` in `src/ui.html`), from the
/// page's tables ([`crate::width_table`]: made from Unicode's data by the
/// same program) — a place on a line is the same place here and there.
fn width(c: char) -> usize {
    let cp = c as u32;
    let within = |table: &[(u32, u32)]| {
        table
            .binary_search_by(|&(first, last)| {
                if cp < first {
                    std::cmp::Ordering::Greater
                } else if cp > last {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok()
    };
    if cp < 0x300 {
        1
    } else if within(crate::width_table::ZERO) {
        0
    } else if within(crate::width_table::WIDE) {
        2
    } else {
        1
    }
}
/// One row of the screen.
#[derive(Debug, Clone, Default)]
struct Row {
    cells: Vec<char>,
    /// The line goes on in the row below: it wrapped at the last column.
    wrapped: bool,
    /// Characters without a width, each behind the cell it joins.
    joined: Vec<(usize, char)>,
    /// The images that begin in the row, in words (BT-003 FR-80), each
    /// in front of the cell it begins at. They take no cell: the text
    /// that is there stays (a page draws an image under the text).
    images: Vec<(usize, String)>,
}

impl Row {
    fn new(cols: usize) -> Row {
        Row { cells: vec![UNSET; cols], wrapped: false, joined: Vec::new(), images: Vec::new() }
    }

    fn blank(&self) -> bool {
        self.images.is_empty() && self.cells.iter().all(|&c| c == UNSET)
    }

    fn clear(&mut self) {
        self.cells.fill(UNSET);
        self.joined.clear();
        self.images.clear();
        self.wrapped = false;
    }

    /// Cells `from..to` are erased.
    fn erase(&mut self, from: usize, to: usize) {
        let to = to.min(self.cells.len());
        if from >= to {
            return;
        }
        // (A character two columns wide goes whole.)
        if self.cells[from] == SECOND && from > 0 {
            self.cells[from - 1] = UNSET;
        }
        if to < self.cells.len() && self.cells[to] == SECOND {
            self.cells[to] = UNSET;
        }
        self.cells[from..to].fill(UNSET);
        self.joined.retain(|&(at, _)| at < from || at >= to);
    }


    /// The row's text: up to its last written cell — and, where the line
    /// ends in this row, without the blanks at its end (a console pads
    /// rows with them, and erases with them).
    fn text(&self, out: &mut String) {
        let ends = |c: char| c == UNSET || (c == ' ' && !self.wrapped);
        let len = self.cells.iter().rposition(|&c| !ends(c)).map_or(0, |last| last + 1);
        // (Up to an image that begins behind the text: the blanks in front of it are kept.)
        let len = self.images.iter().map(|&(at, _)| at.min(self.cells.len())).fold(len, usize::max);
        for (at, &c) in self.cells[..len].iter().enumerate() {
            for (_, said) in self.images.iter().filter(|(cell, _)| *cell == at) {
                out.push_str(said);
            }
            match c {
                SECOND => {}
                UNSET => out.push(' '),
                c => out.push(c),
            }
            if !self.joined.is_empty() {
                out.extend(self.joined.iter().filter(|&&(cell, _)| cell == at).map(|&(_, c)| c));
            }
        }
        for (_, said) in self.images.iter().filter(|(cell, _)| *cell >= len) {
            out.push_str(said);
        }
    }
}

#[derive(Debug)]
pub struct PlainText {
    utf8: Utf8Stream,
    state: State,
    params: String,
    alt: bool,
    cols: usize,
    /// The screen, top row first: always `rows` of them.
    screen: VecDeque<Row>,
    row: usize,
    col: usize,
    /// The last column was written: the next character wraps.
    wrap_next: bool,
    saved: (usize, usize),
    /// This many rows from the top were given out by a clear and are
    /// blank since: they are not lines again when they scroll off.
    cleared: usize,
    /// The text ends inside a line (a wrapped row was given out).
    open: bool,
}

impl PlainText {
    /// A reader for a terminal of `cols` × `rows`.
    pub fn new(cols: u16, rows: u16) -> Self {
        let (cols, rows) = ((cols as usize).clamp(2, COLS_MOST), (rows as usize).clamp(1, ROWS_MOST));
        PlainText {
            utf8: Utf8Stream::default(),
            state: State::Ground,
            params: String::new(),
            alt: false,
            cols,
            screen: (0..rows).map(|_| Row::new(cols)).collect(),
            row: 0,
            col: 0,
            wrap_next: false,
            saved: (0, 0),
            cleared: 0,
            open: false,
        }
    }

    /// The terminal is `cols` × `rows` from here on. Rows that no longer
    /// fit leave at the top, as lines (blank rows below the cursor go
    /// first, without a trace); more rows are blank rows at the bottom —
    /// as a Windows console does it. Another width wraps the lines of
    /// the screen anew.
    pub fn resize(&mut self, cols: u16, rows: u16, out: &mut String) {
        let (cols, rows) = ((cols as usize).clamp(2, COLS_MOST), (rows as usize).clamp(1, ROWS_MOST));
        if cols != self.cols {
            self.rewrap(cols);
        }
        while self.rows() > rows {
            if self.rows() - 1 > self.row && self.screen.back().is_some_and(Row::blank) {
                self.screen.pop_back();
            } else {
                self.scroll(out);
                self.screen.pop_back();
                self.row = self.row.saturating_sub(1);
            }
        }
        while self.rows() < rows {
            self.screen.push_back(Row::new(self.cols));
        }
        self.wrap_next = false;
    }

    /// The screen's lines, wrapped at `cols` instead of the width they
    /// have. The screen has as many rows afterwards as that takes (never
    /// fewer than it had): [`PlainText::resize`] lets the surplus go.
    /// (Characters without a width are not carried over. The images in
    /// words are: each stays in front of the character it was in front of.)
    fn rewrap(&mut self, cols: usize) {
        let had = self.rows();
        // The lines: each the cells of the rows it wrapped over.
        let last = self.screen.iter().rposition(|row| !row.blank()).map_or(self.row, |last| last.max(self.row));
        let mut lines: Vec<Vec<char>> = Vec::new();
        let mut line: Vec<char> = Vec::new();
        // (Where the cursor is: its line, and the cell in it.)
        let mut cursor = (0, 0);
        // (The images in words: the line, the cell in it, the words.)
        let mut images: Vec<(usize, usize, String)> = Vec::new();
        for (at, row) in self.screen.iter().enumerate().take(last + 1) {
            if at == self.row {
                cursor = (lines.len(), line.len() + self.col);
            }
            images.extend(row.images.iter().map(|(cell, said)| (lines.len(), line.len() + cell, said.clone())));
            let len = if row.wrapped { row.cells.len() } else { row.cells.iter().rposition(|&c| c != UNSET).map_or(0, |last| last + 1) };
            line.extend_from_slice(&row.cells[..len]);
            if !row.wrapped || at == last {
                lines.push(std::mem::take(&mut line));
            }
        }
        let mut screen: VecDeque<Row> = VecDeque::new();
        let mut place = (0, 0);
        for (n, cells) in lines.iter().enumerate() {
            screen.push_back(Row::new(cols));
            let mut col = 0;
            for (i, &c) in cells.iter().enumerate() {
                // (A character two columns wide is not cut in two.)
                let wide = cells.get(i + 1) == Some(&SECOND);
                if col == cols || (wide && col + 1 == cols) {
                    screen.back_mut().expect("a row").wrapped = true;
                    screen.push_back(Row::new(cols));
                    col = 0;
                }
                if n == cursor.0 && i == cursor.1 {
                    place = (screen.len() - 1, col);
                }
                let row = screen.back_mut().expect("a row");
                row.images.extend(images.iter().filter(|(line, cell, _)| *line == n && *cell == i).map(|(_, _, said)| (col, said.clone())));
                row.cells[col] = c;
                col += 1;
            }
            // (Behind the line's text — a line that is an image alone, too.)
            let row = screen.back_mut().expect("a row");
            row.images.extend(images.iter().filter(|(line, cell, _)| *line == n && *cell >= cells.len()).map(|(_, cell, said)| ((col + cell - cells.len()).min(cols), said.clone())));
            if n == cursor.0 && cursor.1 >= cells.len() {
                place = (screen.len() - 1, (col + cursor.1 - cells.len()).min(cols - 1));
            }
        }
        while screen.len() < had {
            screen.push_back(Row::new(cols));
        }
        self.cols = cols;
        self.screen = screen;
        (self.row, self.col) = place;
    }

    /// The next bytes of the stream; the text of the lines that left the
    /// screen is appended to `out`.
    pub fn feed(&mut self, bytes: &[u8], out: &mut String) {
        let text = self.utf8.feed(bytes);
        for c in text.chars() {
            self.take(c, out);
        }
    }

    /// The stream's end: the lines the screen still shows, down to the
    /// last one that holds anything (or the cursor's, if that is below).
    pub fn finish(&mut self, out: &mut String) {
        let last = self.screen.iter().rposition(|row| !row.blank()).map_or(self.row, |last| last.max(self.row));
        for at in self.cleared.min(last)..=last {
            let row = &self.screen[at];
            row.text(out);
            self.open = row.wrapped;
            if at < last && !row.wrapped {
                out.push('\n');
            }
        }
        if !self.screen[last].blank() {
            self.open = true;
        }
        for row in self.screen.iter_mut() {
            row.clear();
        }
        (self.row, self.col, self.wrap_next, self.cleared) = (0, 0, false, 0);
    }

    /// Something that is not of the stream, on a line of its own. (What
    /// the stream did in between is not known: the screen begins anew.)
    pub fn note(&mut self, note: &str, out: &mut String) {
        self.finish(out);
        if self.open {
            out.push('\n');
        }
        self.open = false;
        out.push_str(note);
        out.push('\n');
    }

    fn rows(&self) -> usize {
        self.screen.len()
    }

    /// A row leaves the screen at the top: it is a line of the text.
    fn give(&mut self, row: &Row, out: &mut String) {
        row.text(out);
        if !row.wrapped {
            out.push('\n');
        }
        self.open = row.wrapped;
    }

    fn scroll(&mut self, out: &mut String) {
        let top = self.screen.pop_front().expect("a screen has a row");
        if self.cleared > 0 {
            self.cleared -= 1;
        } else {
            self.give(&top, out);
        }
        let mut top = top;
        top.clear();
        self.screen.push_back(top);
        // (What was saved moves with the text.)
        self.saved.0 = self.saved.0.saturating_sub(1);
    }

    /// A line feed that the stream says (not a wrap): the row it leaves
    /// ends there, also one that had wrapped before it was written again
    /// (a Windows console does the same with its rows).
    fn feed_line(&mut self, out: &mut String) {
        self.screen[self.row].wrapped = false;
        self.line_feed(out);
    }

    fn line_feed(&mut self, out: &mut String) {
        self.wrap_next = false;
        if self.row + 1 == self.rows() {
            self.scroll(out);
        } else {
            self.row += 1;
        }
    }

    /// The cursor goes to `row`, `col` (from 0). A position beyond the
    /// screen: the terminal was larger than was said.
    fn go(&mut self, row: usize, col: usize) {
        let (row, col) = (row.min(ROWS_MOST - 1), col.min(COLS_MOST - 1));
        if col >= self.cols {
            self.cols = col + 1;
            for r in self.screen.iter_mut() {
                r.cells.resize(self.cols, UNSET);
            }
        }
        while row >= self.rows() {
            self.screen.push_back(Row::new(self.cols));
        }
        (self.row, self.col, self.wrap_next) = (row, col, false);
    }

    fn put(&mut self, c: char, out: &mut String) {
        if self.alt {
            return;
        }
        let wide = width(c);
        if wide == 0 {
            // (It joins the character before the cursor, if there is one.)
            let at = if self.wrap_next { Some(self.col) } else { self.col.checked_sub(1) };
            if let Some(at) = at {
                let row = &mut self.screen[self.row];
                let at = if row.cells[at] == SECOND && at > 0 { at - 1 } else { at };
                if row.cells[at] != UNSET {
                    row.joined.push((at, c));
                }
            }
            return;
        }
        // (A character two columns wide does not fit in the last column.)
        if self.wrap_next || (wide == 2 && self.col + 1 >= self.cols) {
            self.screen[self.row].wrapped = true;
            self.col = 0;
            self.line_feed(out);
        }
        let row = &mut self.screen[self.row];
        row.erase(self.col, self.col + wide);
        row.cells[self.col] = c;
        if wide == 2 {
            row.cells[self.col + 1] = SECOND;
        }
        self.cleared = 0;
        if self.col + wide >= self.cols {
            self.col = self.cols - 1;
            self.wrap_next = true;
        } else {
            self.col += wide;
        }
    }

    /// The whole of row `at` is erased. In a clear from the top down —
    /// every row above is blank — what the row held is given out first.
    fn erase_row(&mut self, at: usize, out: &mut String) {
        if self.screen[at].blank() {
            self.screen[at].wrapped = false;
            return;
        }
        if self.screen.iter().take(at).all(Row::blank) {
            // (The blank rows above it that no clear gave out are lines.)
            for _ in self.cleared.min(at)..at {
                out.push('\n');
            }
            let row = std::mem::take(&mut self.screen[at]);
            self.give(&row, out);
            self.screen[at] = row;
            self.cleared = at + 1;
        }
        self.screen[at].clear();
    }

    /// An OSC ended. An image's reference (BT-003 FR-80) is said in
    /// words, where the image is: `[image 640x480]`. Every other OSC is
    /// nothing in the text.
    fn osc(&mut self, out: &mut String) {
        let said = crate::image::said(&self.params);
        if self.alt {
            return;
        }
        // (The words take no cell and move nothing: what the row holds,
        // and what is written over the image later, stays.)
        if let Some(said) = said {
            let _ = out;
            let at = if self.wrap_next { self.cols } else { self.col };
            self.screen[self.row].images.push((at, said));
            self.cleared = 0;
        }
    }

    fn take(&mut self, c: char, out: &mut String) {
        match self.state {
            State::Ground => match c {
                '\x1b' => self.state = State::Esc,
                _ if self.alt => {}
                '\n' | '\x0b' | '\x0c' => self.feed_line(out),
                '\r' => (self.col, self.wrap_next) = (0, false),
                '\x08' => (self.col, self.wrap_next) = (self.col.saturating_sub(1), false),
                '\t' => (self.col, self.wrap_next) = (((self.col / 8 + 1) * 8).min(self.cols - 1), false),
                c if c.is_control() => {}
                c => self.put(c, out),
            },
            State::Esc => {
                self.state = match c {
                    '[' => {
                        self.params.clear();
                        State::Csi
                    }
                    ']' => {
                        self.params.clear();
                        State::Osc
                    }
                    'P' | 'X' | '^' | '_' => State::Str,
                    ' '..='/' => State::Inter,
                    '\x18' | '\x1a' => State::Ground,
                    // (A control character, a character of the text: passed over.)
                    c if !(' '..='~').contains(&c) => State::Esc,
                    'c' => {
                        // A reset of the terminal: the main screen, cleared.
                        self.alt = false;
                        self.erase_display(2, out);
                        (self.row, self.col, self.wrap_next, self.saved) = (0, 0, false, (0, 0));
                        State::Ground
                    }
                    _ => {
                        if !self.alt {
                            match c {
                                '7' => self.saved = (self.row, self.col),
                                '8' => self.go(self.saved.0, self.saved.1),
                                'D' => self.feed_line(out),
                                'E' => {
                                    self.col = 0;
                                    self.feed_line(out);
                                }
                                'M' => (self.row, self.wrap_next) = (self.row.saturating_sub(1), false),
                                _ => {}
                            }
                        }
                        State::Ground
                    }
                }
            }
            State::Inter => match c {
                '\x1b' => self.state = State::Esc,
                '0'..='~' | '\x18' | '\x1a' => self.state = State::Ground,
                _ => {}
            },
            State::Csi => match c {
                '\x1b' => self.state = State::Esc,
                '\x18' | '\x1a' => self.state = State::Ground,
                c if ('\x40'..='\x7e').contains(&c) => {
                    self.state = State::Ground;
                    self.csi(c, out);
                }
                // (A sequence is not this long: what follows is not one.)
                c if (' '..='?').contains(&c) && self.params.len() < 64 => self.params.push(c),
                c if (' '..='?').contains(&c) => {}
                _ => {} // a control character inside a sequence
            },
            State::Osc => match c {
                '\x07' => {
                    self.state = State::Ground;
                    self.osc(out);
                }
                '\x18' | '\x1a' => self.state = State::Ground,
                '\x1b' => self.state = State::OscEsc,
                // (Its start is kept: enough to know an image's reference.)
                _ if self.params.len() < 64 => self.params.push(c),
                _ => {}
            },
            State::OscEsc => match c {
                '\\' => {
                    self.state = State::Ground;
                    self.osc(out);
                }
                '\x1b' => {}
                // It was cut off: the ESC begins something else.
                c => {
                    self.state = State::Esc;
                    self.take(c, out);
                }
            },
            State::Str => match c {
                '\x1b' => self.state = State::Esc,
                '\x18' | '\x1a' => self.state = State::Ground,
                _ => {}
            },
        }
    }

    /// "Erase in display": below the cursor (0), above it (1), all (2).
    fn erase_display(&mut self, what: usize, out: &mut String) {
        let (row, col) = (self.row, self.col);
        match what {
            0 => {
                if col == 0 {
                    self.erase_row(row, out);
                } else {
                    let cols = self.cols;
                    self.screen[row].erase(col, cols);
                    self.screen[row].wrapped = false;
                }
                for at in row + 1..self.rows() {
                    self.erase_row(at, out);
                }
            }
            1 => {
                for at in 0..row {
                    self.erase_row(at, out);
                }
                self.screen[row].erase(0, col + 1);
            }
            2 => {
                for at in 0..self.rows() {
                    self.erase_row(at, out);
                }
            }
            _ => {} // (3: what scrolled off is the text; it stays.)
        }
    }

    fn csi(&mut self, last: char, out: &mut String) {
        let private = self.params.starts_with(['?', '>', '<', '=']);
        let numbers: Vec<usize> = self.params.trim_start_matches(['?', '>', '<', '=']).split(';').map(|n| n.parse().unwrap_or(0)).collect();
        let first = numbers.first().copied().unwrap_or(0);
        let n = first.max(1);
        if private {
            if matches!(last, 'h' | 'l') && self.params.starts_with('?') && numbers.iter().any(|n| matches!(n, 47 | 1047 | 1049)) {
                self.alt = last == 'h';
            }
            return;
        }
        // (A sequence with an intermediate — `ESC[0 q` — is none of these.)
        if self.alt || self.params.ends_with(|c: char| (' '..='/').contains(&c)) {
            return;
        }
        let (row, col, cols, rows) = (self.row, self.col, self.cols, self.rows());
        match last {
            'K' => match first {
                0 if col == 0 => self.erase_row(row, out),
                0 => {
                    self.screen[row].erase(col, cols);
                    self.screen[row].wrapped = false;
                }
                1 => self.screen[row].erase(0, col + 1),
                2 => self.erase_row(row, out),
                _ => {}
            },
            'J' => self.erase_display(first, out),
            'X' => self.screen[row].erase(col, col + n),
            'P' => {
                let cells = &mut self.screen[row];
                let n = n.min(cols - col);
                cells.erase(col, col + n);
                cells.cells.drain(col..col + n);
                cells.cells.resize(cols, UNSET);
                cells.joined.retain_mut(|(at, _)| {
                    if *at >= col {
                        *at -= n;
                    }
                    true
                });
            }
            '@' => {
                let cells = &mut self.screen[row];
                let n = n.min(cols - col);
                cells.erase(col, col); // (nothing; a wide character at the cursor stays whole)
                cells.cells.splice(col..col, std::iter::repeat(UNSET).take(n));
                cells.cells.truncate(cols);
                cells.joined.retain_mut(|(at, _)| {
                    if *at >= col {
                        *at += n;
                    }
                    *at < cols
                });
            }
            'A' => (self.row, self.wrap_next) = (row.saturating_sub(n), false),
            'B' | 'e' => (self.row, self.wrap_next) = ((row + n).min(rows - 1), false),
            'C' | 'a' => (self.col, self.wrap_next) = ((col + n).min(cols - 1), false),
            'D' => (self.col, self.wrap_next) = (col.saturating_sub(n), false),
            'E' => (self.row, self.col, self.wrap_next) = ((row + n).min(rows - 1), 0, false),
            'F' => (self.row, self.col, self.wrap_next) = (row.saturating_sub(n), 0, false),
            'G' | '`' => self.go(row, n - 1),
            'd' => self.go(n - 1, col),
            'H' | 'f' => self.go(n - 1, numbers.get(1).copied().unwrap_or(1).max(1) - 1),
            'S' => {
                for _ in 0..n.min(rows) {
                    self.scroll(out);
                }
            }
            's' => self.saved = (row, col),
            'u' => self.go(self.saved.0, self.saved.1),
            _ => {}
        }
    }
}

/// A history as plain text: the stream with the sizes its terminal had
/// (each with the stream offset it holds from, oldest first).
#[derive(Debug)]
pub struct PlainHistory {
    plain: PlainText,
    sizes: Vec<(u64, (u16, u16))>,
    next: usize,
}

impl PlainHistory {
    /// `now`: the size where none is known. (What came before the first
    /// size that is known is read at that size.)
    pub fn new(sizes: Vec<(u64, (u16, u16))>, now: (u16, u16)) -> Self {
        let (cols, rows) = sizes.first().map_or(now, |&(_, size)| size);
        PlainHistory { plain: PlainText::new(cols, rows), sizes, next: 0 }
    }

    /// `bytes` of the stream, the first of them at the offset `at`.
    pub fn feed(&mut self, at: u64, bytes: &[u8], out: &mut String) {
        let mut from = 0;
        while let Some(&(since, (cols, rows))) = self.sizes.get(self.next).filter(|&&(since, _)| since < at + bytes.len() as u64) {
            let cut = (since.saturating_sub(at) as usize).max(from);
            self.plain.feed(&bytes[from..cut], out);
            self.plain.resize(cols, rows, out);
            from = cut;
            self.next += 1;
        }
        self.plain.feed(&bytes[from..], out);
    }

    /// See [`PlainText::note`].
    pub fn note(&mut self, note: &str, out: &mut String) {
        self.plain.note(note, out);
    }

    /// See [`PlainText::finish`].
    pub fn finish(&mut self, out: &mut String) {
        self.plain.finish(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text of `stream`, fed in pieces of `step` bytes.
    fn text(stream: &[u8], step: usize) -> String {
        text_on((80, 24), stream, step)
    }

    /// The same, on a screen of `size` (columns, rows).
    fn text_on(size: (u16, u16), stream: &[u8], step: usize) -> String {
        let mut plain = PlainText::new(size.0, size.1);
        let mut out = String::new();
        for piece in stream.chunks(step) {
            plain.feed(piece, &mut out);
        }
        plain.finish(&mut out);
        out
    }

    #[test]
    fn an_image_is_said_in_words_where_it_is() {
        // BT-003 FR-80: the reference the server leaves for an image.
        same_in_any_pieces(b"plot: \x1b]7373;bt;image;3;640;480;auto;auto;1;0\x07\r\nnext\r\n", "plot: [image 640x480]\nnext\n");
        same_in_any_pieces(b"a\x1b]7373;bt;image;12;2;3;40;50%;0;1\x1b\\b\r\n", "a[image 2x3]b\n");
        // One that is cut off is none (BT-009 FR-53).
        same_in_any_pieces(b"a\x1b]7373;bt;image;12;2;3;40;50%;0;1\x18b\x1b]7373;bt;image;12;2;3;40;50%;0;1\x1b[1mc\r\n", "abc\n");
        // One that could not be shown, other OSCs, and what only looks like one: nothing.
        same_in_any_pieces(b"a\x1b]7373;bt;image;0;big\x07b\x1b]0;title\x07c\x1b]7373;bt;image;1;x;2\x07d\x1b]7373;bt;image;1;640\x07e\r\n", "abcde\n");
        // In the alternate screen nothing is text.
        same_in_any_pieces(b"m\x1b[?1049h\x1b]7373;bt;image;3;640;480;auto;auto;1;0\x07\x1b[?1049l\r\n", "m\n");
        // (PR #220, review.) The words take no cell: text that is there stays, and so does text written after.
        same_in_any_pieces(b"ABCDEF\r\x1b]7373;bt;image;3;1;1;auto;auto;1;1\x07\r\nnext\r\n", "[image 1x1]ABCDEF\nnext\n");
        same_in_any_pieces(b"\x1b]7373;bt;image;3;1;1;auto;auto;1;1\x07\rABC\r\n", "[image 1x1]ABC\n");
        same_in_any_pieces(b"AB  \x1b]7373;bt;image;3;9;9;auto;auto;1;0\x07\r\n", "AB  [image 9x9]\n");
        // A part of the row erased: they stay (as the image does on a page).
        same_in_any_pieces(b"AB\x1b]7373;bt;image;3;9;9;auto;auto;1;0\x07\x1b[1D\x1b[K\r\n", "A [image 9x9]\n");
    }

    #[test]
    fn an_image_in_words_stays_where_it_is_when_the_width_changes() {
        // (PR #220, review.) The lines are wrapped again at the new width: the words go with their place.
        let image = "\x1b]7373;bt;image;3;9;9;auto;auto;1;1\x07";
        for (cols, expected) in [(40, "ab[image 9x9]cdefghij\n[image 9x9]\nlast\n"), (4, "ab[image 9x9]cdefghij\n[image 9x9]\nlast\n"), (200, "ab[image 9x9]cdefghij\n[image 9x9]\nlast\n")] {
            let mut plain = PlainText::new(10, 6);
            let mut out = String::new();
            plain.feed(format!("ab{image}cdefghij\r\n{image}\r\nlast").as_bytes(), &mut out);
            plain.resize(cols, 6, &mut out);
            plain.feed(b"\r\n", &mut out);
            plain.finish(&mut out);
            assert_eq!(out, expected, "at {cols} columns");
        }
    }

    /// Whatever the pieces: one byte at a time is the same text.
    fn same_in_any_pieces(stream: &[u8], expected: &str) {
        for step in [1, 2, 3, 7, 4096] {
            assert_eq!(text(stream, step), expected, "in pieces of {step}");
        }
    }

    #[test]
    fn sequences_and_control_characters_are_left_out_whatever_the_pieces() {
        same_in_any_pieces(
            "\x1b[1;32mPS C:\\>\x1b[0m echo \x1b]0;a title\x07日本語\r\n\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\\r\n\x1bPq#0;2;0;0;0\x1b\\after\x07 bell\r\n\x1b(Bdone".as_bytes(),
            "PS C:\\> echo 日本語\nlink\nafter bell\ndone",
        );
    }

    #[test]
    fn a_line_rewritten_in_place_is_one_line_with_its_last_state() {
        same_in_any_pieces(b"10%\r50%\r100%\r\nabc\x08\x08XY\r\nlong line here\r\x1b[Kshort\r\nabcdef\x1b[3G\x1b[K!\r\na\tb\r\n", "100%\naXY\nshort\nab!\na       b\n");
        // A cursor moved along the line; a return without a new line at the end.
        same_in_any_pieces(b"abc\x1b[2D-\x1b[5C+\r\nrest\r", "a-c    +\nrest");
    }

    /// The columns are counted as the page counts them (Issue #179): a
    /// place on the line is the same place in both.
    #[test]
    fn a_character_takes_the_columns_the_page_gives_it() {
        // An emoji is two columns wide: column 3 is the cell after it.
        same_in_any_pieces("\u{1f680}x\x1b[3Gy\r\n".as_bytes(), "\u{1f680}y\n");
        same_in_any_pieces("\u{2705}ok\x1b[3G!\r\n\u{1fae8}a\x1b[3Gb\r\n".as_bytes(), "\u{2705}!k\n\u{1fae8}b\n");
        // Marks and joiners take none: they stay with the character before them.
        same_in_any_pieces("e\u{301}x\x1b[2Gy\r\n\u{0915}\u{094d}z\x1b[2G!\r\na\u{200b}b\x1b[2Gc\r\n".as_bytes(), "e\u{301}y\n\u{0915}\u{094d}!\na\u{200b}c\n");
        // What was one column before, and is: a letter with a diacritic, a box line, a symbol that is not an emoji.
        same_in_any_pieces("\u{e9}\u{2500}\u{2190}x\x1b[4Gy\r\n".as_bytes(), "\u{e9}\u{2500}\u{2190}y\n");
        assert_eq!([width('a'), width('\u{3042}'), width('\u{4e00}'), width('\u{ac00}'), width('\u{ff21}'), width('\u{1f680}'), width('\u{1f1ef}')], [1, 2, 2, 2, 2, 2, 1]);
        assert_eq!([width('\u{301}'), width('\u{200d}'), width('\u{fe0f}'), width('\u{1160}'), width('\u{e0100}')], [0, 0, 0, 0, 0]);
    }

    #[test]
    fn what_a_full_screen_program_drew_is_left_out() {
        same_in_any_pieces(
            b"before\r\n$ vim\x1b[?1049h\x1b[2J\x1b[3;5Hthe program's screen\r\nmore of it\x1b[?1049l\r\nafter\r\n",
            "before\n$ vim\nafter\n",
        );
        // The older ways in and out; a reset of the terminal ends it too (and clears the screen).
        same_in_any_pieces(b"a\x1b[?47hX\x1b[?47lb\x1b[?1047hY\x1b[?1047lc\x1b[?1049hZ\x1bcd\r\n", "abc\nd\n");
    }

    /// On a screen of `size`: whatever the pieces, the same text.
    fn same_on(size: (u16, u16), stream: &[u8], expected: &str) {
        for step in [1, 2, 3, 7, 4096] {
            assert_eq!(text_on(size, stream, step), expected, "in pieces of {step}");
        }
    }

    // What follows is what a Windows console (ConPTY) sends, as it was
    // captured from one (Issue #140, the two findings in history.txt) —
    // on a smaller screen, with shorter lines.

    /// A page attaches: the console draws its whole screen again, from
    /// the top row down, each row as `text ESC[K CR LF`. The rows are
    /// the lines the screen already shows: none of them is a new line.
    #[test]
    fn a_console_that_draws_its_screen_again_adds_no_line() {
        let mut stream = Vec::new();
        for n in 1..=8 {
            stream.extend_from_slice(format!("line-{n}\r\n").as_bytes());
        }
        stream.extend_from_slice(b"PS> ");
        let before = text_on((20, 5), &stream, 4096);
        assert_eq!(before, "line-1\nline-2\nline-3\nline-4\nline-5\nline-6\nline-7\nline-8\nPS>");
        // (The screen shows line-5 … line-8 and the prompt.)
        let again = b"\x1b[?25l\x1b[Hline-5\x1b[K\r\nline-6\x1b[K\r\nline-7\x1b[K\r\nline-8\x1b[K\r\nPS>\x1b[K\x1b[1C\x1b[?25h";
        stream.extend_from_slice(again);
        stream.extend_from_slice(again); // and a second page
        stream.extend_from_slice(b"echo done\r\ndone\r\nPS> ");
        same_on((20, 5), &stream, "line-1\nline-2\nline-3\nline-4\nline-5\nline-6\nline-7\nline-8\nPS> echo done\ndone\nPS>");
    }

    /// A line longer than the screen is wide, while the screen scrolls:
    /// the console sends a row, CR LF, goes back to the last column of
    /// the row above (`ESC[r;cH`), writes that column's character again
    /// and goes on — the line wraps there. It is one line.
    #[test]
    fn a_line_the_console_wraps_is_one_line() {
        let mut stream = Vec::new();
        // (Four short lines first: the cursor is on the last row.)
        stream.extend_from_slice(b"a\r\nb\r\nc\r\n");
        let mut expected = String::from("a\nb\nc\n");
        for n in 0..6 {
            // 25 characters on a screen of 10 columns: 10, 10 and 5.
            let line = format!("L{n}-abcdefghijklmnopqrstuv");
            assert_eq!(line.len(), 25);
            stream.extend_from_slice(line[..10].as_bytes());
            stream.extend_from_slice(b"\r\n\x1b[3;10H");
            stream.extend_from_slice(line[9..20].as_bytes());
            stream.extend_from_slice(b"\r\n\x1b[3;10H");
            stream.extend_from_slice(line[19..].as_bytes());
            stream.extend_from_slice(b"\r\n");
            expected.push_str(&line);
            expected.push('\n');
        }
        same_on((10, 4), &stream, &expected);
        // The same line written in one go (a screen that does not scroll
        // yet, any other terminal): one line as well.
        same_on((10, 4), b"L0-abcdefghijklmnopqrstu\r\nnext\r\n", "L0-abcdefghijklmnopqrstu\nnext\n");
    }

    /// `cls`: the console erases its rows one by one from the top and
    /// writes the prompt on the first. What the rows held was written:
    /// it stays in the text.
    #[test]
    fn what_a_cleared_screen_held_stays_in_the_text() {
        same_on(
            (20, 4),
            b"a\r\n\r\nPS> cls\r\n\x1b[?25l\x1b[m\x1b[H\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\x1b[H\x1b[?25h\x1b[3JPS> next\r\nout\r\n",
            "a\n\nPS> cls\nPS> next\nout\n",
        );
        // "Erase the display" itself (`clear` elsewhere), and a reset.
        same_on((20, 4), b"one\r\ntwo\r\n\x1b[H\x1b[2J\x1b[3Jthree\r\n", "one\ntwo\nthree\n");
        same_on((20, 4), b"one\r\ntwo\x1bcthree\r\n", "one\ntwo\nthree\n");
    }

    /// The console draws a command line as it is edited: with positions,
    /// "erase characters", and characters two columns wide in front.
    #[test]
    fn a_command_line_drawn_by_positions_is_the_line_as_it_ended() {
        // (A suggestion behind what was typed, then erased.)
        same_on(
            (40, 6),
            "PS C:\\日本> \x1b[97m1\x1b[2m..4000 | % x\x1b[1;14H\x1b[m\x1b[97m\x081\x1b[90m..\x1b[97m5\x1b[20X\r\n\x1b[mout\r\n".as_bytes(),
            "PS C:\\日本> 1..5\nout\n",
        );
        // A row above is written again in place; rows are not added.
        same_on((20, 6), b"p1\r\np2\r\n\x1b[2AP1!\r\nP2!\r\n", "P1!\nP2!\n");
        same_on((20, 6), b"one\r\ntwo\r\n\x1b[1;1Hthe first\x1b[3;1H", "the first\ntwo\n");
    }

    /// A suggestion behind what was typed, longer than the row: it wraps
    /// onto the next row. The command line is then drawn again, shorter,
    /// and the suggestion's rest is erased (captured from a Windows
    /// console whose shell suggests from its history). The row that had
    /// wrapped ends where the line feed left it: what follows is a line
    /// of its own.
    #[test]
    fn a_row_that_wrapped_and_is_left_by_a_line_feed_ends_there() {
        same_on(
            (20, 6),
            b"PS> \x1b[97m1\x1b[2m\x1b[3m..60 | % { a long one }\x1b[1;6H\x1b[m\x1b[1;5H1..3            \r\n\x1b[10X\x1b[10C\x1b[1;5H1..3\r\n\x1b[mout-1\r\nout-2\r\n",
            "PS> 1..3\nout-1\nout-2\n",
        );
        // (A line that wrapped and was not written again stays one line.)
        same_on((10, 6), b"0123456789abc\r\nnext\r\n", "0123456789abc\nnext\n");
    }

    #[test]
    fn empty_lines_are_lines() {
        same_on((20, 4), b"a\r\n\r\n\r\nb\r\n1\r\n2\r\n3\r\n\r\n4\r\n", "a\n\n\nb\n1\n2\n3\n\n4\n");
    }

    /// The text of `stream` read with the sizes its terminal had (each
    /// from the offset it holds from), in pieces of `step` bytes.
    fn history_text(sizes: &[(u64, (u16, u16))], now: (u16, u16), stream: &[u8], step: usize) -> String {
        let mut plain = PlainHistory::new(sizes.to_vec(), now);
        let mut out = String::new();
        for (n, piece) in stream.chunks(step).enumerate() {
            plain.feed((n * step) as u64, piece, &mut out);
        }
        plain.finish(&mut out);
        out
    }

    /// The page becomes smaller and larger again (captured from a
    /// Windows console, on a smaller screen): after each change the
    /// console draws its screen again — fewer rows, the top ones gone;
    /// then more rows, blank ones at the bottom. No line is lost and
    /// none is there twice, as long as the sizes are known.
    #[test]
    fn a_terminal_that_changes_its_height_loses_no_line_and_adds_none() {
        let mut stream = Vec::new();
        for n in 1..=8 {
            stream.extend_from_slice(format!("line-{n}\r\n").as_bytes());
        }
        stream.extend_from_slice(b"PS> ");
        let smaller = stream.len() as u64;
        // (Three rows: line-7, line-8 and the prompt.)
        stream.extend_from_slice(b"\x1b[?25l\x1b[Hline-7\x1b[K\r\nline-8\x1b[K\r\nPS>\x1b[K\x1b[1C\x1b[?25h");
        let larger = stream.len() as u64;
        stream.extend_from_slice(b"\x1b[?25l\x1b[Hline-7\x1b[K\r\nline-8\x1b[K\r\nPS>\x1b[K\r\n\x1b[K\r\n\x1b[K\x1b[3;5H\x1b[?25h");
        stream.extend_from_slice(b"echo done\r\ndone\r\nPS> ");
        let expected = "line-1\nline-2\nline-3\nline-4\nline-5\nline-6\nline-7\nline-8\nPS> echo done\ndone\nPS>";
        let sizes = [(0, (20, 5)), (smaller, (20, 3)), (larger, (20, 5))];
        for step in [1, 2, 3, 7, 4096] {
            assert_eq!(history_text(&sizes, (20, 5), &stream, step), expected, "in pieces of {step}");
        }
        // Read at one size throughout (a history from before the sizes
        // were kept), the smaller screen's redraw lands on the rows of
        // other lines: this is what the sizes are kept for.
        assert_ne!(history_text(&[], (20, 5), &stream, 4096), expected);
    }

    /// Another width: the lines on the screen are wrapped anew, and the
    /// console draws them again as they are wrapped now.
    #[test]
    fn a_terminal_that_changes_its_width_wraps_its_lines_anew() {
        let line = "abcdefghijklmnopqrstuvwxy"; // 25: three rows of 10, two of 20
        let mut stream = format!("one\r\n{line}\r\nPS> ").into_bytes();
        let wider = stream.len() as u64;
        stream.extend_from_slice(format!("\x1b[?25l\x1b[Hone\x1b[K\r\n{line}\x1b[K\r\nPS>\x1b[K\r\n\x1b[K\x1b[4;5H\x1b[?25h").as_bytes());
        let narrower = stream.len() as u64;
        // (Five columns: the line takes five rows, and four rows are the
        // screen — "one" and the line's first row have left it. A row
        // that is full is not followed by "erase to the end".)
        stream.extend_from_slice(b"\x1b[?25l\x1b[Hfghijklmnopqrstuvwxy\r\nPS>\x1b[K\x1b[1C\x1b[?25h");
        stream.extend_from_slice(b"next\r\n");
        let sizes = [(0, (10, 5)), (wider, (20, 5)), (narrower, (5, 5))];
        for step in [1, 3, 4096] {
            assert_eq!(history_text(&sizes, (5, 5), &stream, step), format!("one\n{line}\nPS> next\n"), "in pieces of {step}");
        }
    }

    /// A size that holds from before the first byte, two at one offset
    /// (the later one counts), and a history without any: the size now.
    #[test]
    fn a_history_is_read_at_the_sizes_that_are_known() {
        let stream = b"0123456789abcdefghij\r\nend\r\n";
        // (Wrapped or not, a line is a line: the width shows in what a
        // position means.)
        let at_ten = b"0123456789\r\n\x1b[1;10H9abc\r\n";
        assert_eq!(history_text(&[(0, (10, 4))], (80, 24), at_ten, 4096), "0123456789abc\n");
        assert_eq!(history_text(&[(0, (40, 4)), (0, (10, 4))], (80, 24), at_ten, 4096), "0123456789abc\n");
        assert_eq!(history_text(&[], (10, 4), at_ten, 4096), "0123456789abc\n");
        assert_eq!(history_text(&[], (80, 24), stream, 4096), "0123456789abcdefghij\nend\n");
    }

    /// A line that never ends: no more of it is held than a screen holds.
    #[test]
    fn a_line_that_never_ends_is_given_out_as_it_leaves_the_screen() {
        let stream = vec![b'x'; 300_000];
        let mut plain = PlainText::new(80, 24);
        let mut out = String::new();
        plain.feed(&stream, &mut out);
        assert!(stream.len() - out.len() <= 80 * 24, "held back: {}", stream.len() - out.len());
        plain.finish(&mut out);
        assert_eq!(out.len(), stream.len());
        assert!(!out.contains(char::from(10)));
    }

    #[test]
    fn a_note_is_on_a_line_of_its_own() {
        let mut plain = PlainText::new(80, 24);
        let mut out = String::new();
        plain.feed(b"one\r\ntwo", &mut out);
        plain.note("[a note]", &mut out);
        plain.feed(b"three\r\n", &mut out);
        plain.note("[another]", &mut out);
        assert_eq!(out, "one\ntwo\n[a note]\nthree\n[another]\n");
    }
}
