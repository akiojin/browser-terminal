//! A session's output as plain text, for a download of its whole history
//! (`GET /sessions/<id>/history.txt`; Issue #140).
//!
//! The stream is read piece by piece and its state carries over from one
//! piece to the next: a sequence or a character cut by a boundary is read
//! as one. What comes out is the text of the lines as they were written —
//! not a terminal: there is one line, the one being written, and no
//! screen.
//!
//! - Escape sequences and control characters are left out.
//! - What a full-screen program drew (the alt screen) is left out.
//! - Within the line being written, a carriage return, a backspace, a
//!   tab, "erase in line" and the cursor's moves along the line are
//!   followed: a progress line that is rewritten in place is one line,
//!   with its last state.
//! - Moves between lines are not followed (there is no screen to move
//!   on): what a program draws by addressing rows comes out in the order
//!   it was written.

use crate::transcript::Utf8Stream;

/// A line that never ends is given out in pieces of this many characters.
const LINE_MAX: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum State {
    #[default]
    Ground,
    Esc,
    /// After `ESC (` and its like: one more character belongs to it.
    Charset,
    Csi,
    /// An OSC: ends with BEL or ST.
    Osc,
    /// A DCS, SOS, PM or APC: ends with ST.
    Str,
    /// `ESC` inside an OSC or a string: `\` ends it.
    StrEsc(bool),
}

#[derive(Debug, Default)]
pub struct PlainText {
    utf8: Utf8Stream,
    state: State,
    params: String,
    alt: bool,
    line: Vec<char>,
    col: usize,
}

impl PlainText {
    pub fn new() -> Self {
        Self::default()
    }

    /// The next bytes of the stream; the text of the lines they end is
    /// appended to `out`.
    pub fn feed(&mut self, bytes: &[u8], out: &mut String) {
        let text = self.utf8.feed(bytes);
        for c in text.chars() {
            self.take(c, out);
        }
    }

    /// The stream's end: the line being written, as far as it got.
    pub fn finish(&mut self, out: &mut String) {
        self.flush(out);
    }

    /// Something that is not of the stream, on a line of its own.
    pub fn note(&mut self, note: &str, out: &mut String) {
        if !self.line.is_empty() {
            self.flush(out);
            out.push('\n');
        }
        out.push_str(note);
        out.push('\n');
    }

    fn flush(&mut self, out: &mut String) {
        out.extend(self.line.drain(..));
        self.col = 0;
    }

    fn put(&mut self, c: char, out: &mut String) {
        if self.alt {
            return;
        }
        if self.col < self.line.len() {
            self.line[self.col] = c;
        } else {
            self.line.resize(self.col, ' ');
            self.line.push(c);
        }
        self.col += 1;
        if self.line.len() >= LINE_MAX {
            self.flush(out);
        }
    }

    fn take(&mut self, c: char, out: &mut String) {
        match self.state {
            State::Ground => match c {
                '\x1b' => self.state = State::Esc,
                '\n' if !self.alt => {
                    self.flush(out);
                    out.push('\n');
                }
                '\r' if !self.alt => self.col = 0,
                '\x08' if !self.alt => self.col = self.col.saturating_sub(1),
                '\t' if !self.alt => {
                    let to = (self.col / 8 + 1) * 8;
                    if self.line.len() < to {
                        self.line.resize(to, ' ');
                    }
                    self.col = to;
                }
                c if c.is_control() => {}
                c => self.put(c, out),
            },
            State::Esc => {
                self.state = match c {
                    '[' => {
                        self.params.clear();
                        State::Csi
                    }
                    ']' => State::Osc,
                    'P' | 'X' | '^' | '_' => State::Str,
                    '(' | ')' | '*' | '+' | '#' | '%' | ' ' => State::Charset,
                    '\x1b' => State::Esc,
                    'c' => {
                        self.alt = false; // a reset of the terminal
                        State::Ground
                    }
                    _ => State::Ground,
                }
            }
            State::Charset => self.state = State::Ground,
            State::Csi => match c {
                '\x1b' => self.state = State::Esc,
                '\x18' | '\x1a' => self.state = State::Ground,
                c if ('\x40'..='\x7e').contains(&c) => {
                    self.state = State::Ground;
                    self.csi(c);
                }
                // (A sequence is not this long: what follows is not one.)
                c if (' '..='?').contains(&c) && self.params.len() < 64 => self.params.push(c),
                c if (' '..='?').contains(&c) => {}
                _ => {} // a control character inside a sequence
            },
            State::Osc => match c {
                '\x07' => self.state = State::Ground,
                '\x1b' => self.state = State::StrEsc(true),
                _ => {}
            },
            State::Str => {
                if c == '\x1b' {
                    self.state = State::StrEsc(false);
                }
            }
            State::StrEsc(osc) => {
                self.state = match c {
                    '\\' => State::Ground,
                    '\x1b' => State::StrEsc(osc),
                    '\x07' if osc => State::Ground,
                    _ if osc => State::Osc,
                    _ => State::Str,
                }
            }
        }
    }

    fn csi(&mut self, last: char) {
        let private = self.params.starts_with('?');
        let numbers: Vec<usize> = self.params.trim_start_matches('?').split(';').map(|n| n.parse().unwrap_or(0)).collect();
        let first = numbers.first().copied().unwrap_or(0);
        match last {
            'h' | 'l' if private => {
                if numbers.iter().any(|n| matches!(n, 47 | 1047 | 1049)) {
                    self.alt = last == 'h';
                }
            }
            _ if self.alt || private => {}
            'K' => match first {
                0 => self.line.truncate(self.col),
                1 => {
                    let upto = (self.col + 1).min(self.line.len());
                    self.line[..upto].fill(' ');
                }
                2 => self.line.clear(),
                _ => {}
            },
            'C' => self.col = (self.col + first.max(1)).min(LINE_MAX),
            'D' => self.col = self.col.saturating_sub(first.max(1)),
            'G' | '`' => self.col = first.max(1).min(LINE_MAX) - 1,
            'H' | 'f' => self.col = numbers.get(1).copied().unwrap_or(1).max(1).min(LINE_MAX) - 1,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text of `stream`, fed in pieces of `step` bytes.
    fn text(stream: &[u8], step: usize) -> String {
        let mut plain = PlainText::new();
        let mut out = String::new();
        for piece in stream.chunks(step) {
            plain.feed(piece, &mut out);
        }
        plain.finish(&mut out);
        out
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

    #[test]
    fn what_a_full_screen_program_drew_is_left_out() {
        same_in_any_pieces(
            b"before\r\n$ vim\x1b[?1049h\x1b[2J\x1b[3;5Hthe program's screen\r\nmore of it\x1b[?1049l\r\nafter\r\n",
            "before\n$ vim\nafter\n",
        );
        // The older ways in and out; a reset of the terminal ends it too.
        same_in_any_pieces(b"a\x1b[?47hX\x1b[?47lb\x1b[?1047hY\x1b[?1047lc\x1b[?1049hZ\x1bcd\r\n", "abcd\n");
    }

    #[test]
    fn a_line_that_never_ends_is_given_out_in_pieces() {
        let stream = vec![b'x'; LINE_MAX * 2 + 10];
        let mut plain = PlainText::new();
        let mut out = String::new();
        plain.feed(&stream, &mut out);
        assert_eq!(out.len(), LINE_MAX * 2, "held back: {}", stream.len() - out.len());
        plain.finish(&mut out);
        assert_eq!(out.len(), stream.len());
    }

    #[test]
    fn a_note_is_on_a_line_of_its_own() {
        let mut plain = PlainText::new();
        let mut out = String::new();
        plain.feed(b"one\r\ntwo", &mut out);
        plain.note("[a note]", &mut out);
        plain.feed(b"three\r\n", &mut out);
        plain.note("[another]", &mut out);
        assert_eq!(out, "one\ntwo\n[a note]\nthree\n[another]\n");
    }
}
