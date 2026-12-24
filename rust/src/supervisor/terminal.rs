//! The state of the terminal at the place where a seat's output goes on
//! (BT-009 FR-51/52, BT-003 FR-87).
//!
//! A page rebuilds its screen by reading the history again. That is enough
//! while the history is whole. Once its beginning was cut off, what was set
//! there is gone: the modes a program set when it started, the screen under
//! the alternate one, the cursor it saved. So the writer follows the output
//! with [`Follower`], a terminal with the page's rules, and records its
//! [`State`] with the history.
//!
//! The place is the last one at or before the end of the saved output where
//! no character and no control sequence is begun. Up to there the state is
//! recorded; the bytes from there on are read again, once. (The state only
//! changes when a sequence ends, so while one is open the screen as it is
//! now is the screen at that place.)
//!
//! What can't be proven is not guessed: [`Follower::state`] gives the reason
//! instead, and the input is held ([`hold::Hold`]).
//!
//! Requests the page's terminal ignores (mouse encodings `?1005` and
//! `?1015`, `?2031`, the console's `?9001`, Kitty's `CSI > 1 u`,
//! modifyOtherKeys) are not in force before the restart nor after it. They
//! hold nothing. `tests/terminal-state.test.js` tries every mode there is and
//! fails when the page begins to act on one that is not followed here.

mod redraw;
mod screen;
mod state;
#[cfg(test)]
mod tests;

pub mod hold;
pub use redraw::Inexpressible;
pub use state::{Difference, Item, State, STATE_MAX, VERSION};

use screen::Screen;

/// More cells than this are not followed (a page of 1000 × 250 has fewer).
const CELLS_MAX: usize = 256 * 1024;
/// The longest parameters of a control sequence. The page has no limit.
const PARAMS_MAX: usize = 4096;
/// What the page keeps of an escape string, in UTF-16 units.
const STRING_MAX: usize = 2048;

/// Why the state of a terminal is not known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reason {
    /// Output is missing in between.
    #[default]
    OutputGap,
    /// An image whose size in cells depends on the page's font.
    ImageSize,
    /// More than is followed or recorded: the screen, a sequence, a cell.
    TooLarge,
    /// The record is of a version this build does not know.
    UnknownVersion,
    /// The record holds something this build does not know.
    Unlisted,
    /// The record contradicts itself.
    Damaged,
}
impl Reason {
    /// For the page, the CLI and the audit log; not a text for people.
    pub fn id(self) -> &'static str {
        match self {
            Self::OutputGap => "output-gap",
            Self::ImageSize => "image-size",
            Self::TooLarge => "state-too-large",
            Self::UnknownVersion => "unknown-version",
            Self::Unlisted => "unlisted-state",
            Self::Damaged => "damaged-record",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unknown {
    pub reason: Reason,
}
impl std::fmt::Display for Unknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "terminal state unknown: {}", self.reason.id())
    }
}
impl std::error::Error for Unknown {}

/// Which parts of the screen are not known, and why. A part is known again
/// when something sets all of it: the cursor by an absolute position, a
/// screen when it is erased whole. A reset (RIS) sets everything.
#[derive(Clone, Copy, Debug, Default)]
struct Doubt {
    all: bool,
    cursor: bool,
    main: bool,
    alt: bool,
    saved: bool,
    alt_saved: bool,
    tabs: bool,
    why: Reason,
}
impl Doubt {
    fn any(&self) -> bool {
        self.all
            || self.cursor
            || self.main
            || self.alt
            || self.saved
            || self.alt_saved
            || self.tabs
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Parsing {
    Ground,
    Esc,
    Charset(usize),
    Hash,
    /// An escape string; it ends with BEL or ESC \.
    Str,
    StrEsc,
    Csi,
}

/// A seat's terminal, followed from the start of its output or from a
/// recorded state. `feed` takes what the page is sent: the output with its
/// images already replaced by references (BT-003 FR-89).
#[derive(Clone, Debug)]
pub struct Follower {
    screen: Screen,
    at: u64,
    safe: u64,
    parsing: Parsing,
    /// OSC, and not one of the other strings, which mean nothing.
    osc: bool,
    text: String,
    units: usize,
    over: bool,
    prefix: u8,
    inter: String,
    utf8: Utf8,
}

impl Follower {
    /// A terminal as a program finds it, before the first output.
    pub fn new(cols: u16, rows: u16) -> Self {
        let (cols, rows, fits) = size(cols, rows);
        let mut new = Self::over(Screen::new(cols, rows), 0);
        new.oversize(fits);
        new
    }

    /// Go on from a recorded state: `at` is the place it was taken at.
    pub fn resume(state: &State, at: u64) -> Result<Self, Unknown> {
        Ok(Self::over(state.to_screen()?, at))
    }

    fn over(screen: Screen, at: u64) -> Self {
        Self {
            screen,
            at,
            safe: at,
            parsing: Parsing::Ground,
            osc: false,
            text: String::new(),
            units: 0,
            over: false,
            prefix: 0,
            inter: String::new(),
            utf8: Utf8::default(),
        }
    }
    fn oversize(&mut self, fits: bool) {
        if !fits {
            self.doubt_all(Reason::TooLarge);
        }
    }
    fn doubt_all(&mut self, why: Reason) {
        self.screen.doubt.all = true;
        self.screen.doubt.why = why;
    }

    /// How much was read, and the last place where the output can go on.
    pub fn read(&self) -> u64 {
        self.at
    }
    pub fn safe(&self) -> u64 {
        self.safe
    }

    /// The state at [`Self::safe`].
    pub fn state(&self) -> Result<(u64, State), Unknown> {
        let doubt = &self.screen.doubt;
        if doubt.any() {
            return Err(Unknown { reason: doubt.why });
        }
        let state = State::of(&self.screen);
        state.encode()?;
        Ok((self.safe, state))
    }

    /// The terminal has another size from here on (`scrollback::Mark`).
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (cols, rows, fits) = size(cols, rows);
        self.screen.resize(cols, rows);
        self.oversize(fits);
    }

    /// The output up to `to` is missing. It goes on there, outside of any
    /// sequence (`replay::Loss::resume`). Whatever it set is not known, so
    /// neither is anything else until the program resets the terminal.
    pub fn lost(&mut self, to: u64) {
        self.at = to;
        self.safe = to;
        self.parsing = Parsing::Ground;
        self.utf8 = Utf8::default();
        self.doubt_all(Reason::OutputGap);
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.at += 1;
            if b < 0x80 && !self.utf8.begun() {
                self.char(char::from(b));
            } else {
                let mut out = self.utf8.push(b);
                while let Some(c) = out.0.take() {
                    self.char(c);
                    out.0 = out.1.take();
                }
            }
            if self.parsing == Parsing::Ground {
                self.safe = self.at - self.utf8.held as u64;
            }
        }
    }

    fn char(&mut self, c: char) {
        match self.parsing {
            Parsing::Ground => match c {
                '\u{1b}' => self.parsing = Parsing::Esc,
                '\0'..='\u{1f}' | '\u{7f}' => self.screen.control(c as u8),
                _ => self.screen.print(c),
            },
            Parsing::Esc => {
                self.parsing = match c {
                    '[' => {
                        self.text.clear();
                        self.inter.clear();
                        self.prefix = 0;
                        self.over = false;
                        Parsing::Csi
                    }
                    ']' | 'P' | 'X' | '^' | '_' => {
                        self.text.clear();
                        self.units = 0;
                        self.over = false;
                        self.osc = c == ']';
                        Parsing::Str
                    }
                    '(' => Parsing::Charset(0),
                    ')' => Parsing::Charset(1),
                    '#' => Parsing::Hash,
                    '\u{1b}' => Parsing::Esc,
                    _ => {
                        self.screen.esc(c);
                        Parsing::Ground
                    }
                }
            }
            Parsing::Charset(g) => {
                self.screen.pen.charsets[g] = c == '0';
                self.parsing = Parsing::Ground;
            }
            Parsing::Hash => {
                if c == '8' {
                    self.screen.align();
                }
                self.parsing = Parsing::Ground;
            }
            Parsing::Str => match c {
                '\u{7}' => self.end_string(),
                '\u{1b}' => self.parsing = Parsing::StrEsc,
                _ if self.units < STRING_MAX => {
                    if self.osc {
                        self.text.push(c);
                    }
                    self.units += c.len_utf16();
                }
                _ => self.over = true,
            },
            Parsing::StrEsc => match c {
                '\\' => self.end_string(),
                _ => self.parsing = Parsing::Str,
            },
            Parsing::Csi => match c {
                '\u{40}'..='\u{7e}' => {
                    self.parsing = Parsing::Ground;
                    if self.over {
                        self.doubt_all(Reason::TooLarge);
                    } else {
                        self.screen.csi(self.prefix, &self.inter, &self.text, c);
                    }
                }
                '<'..='?' if self.text.is_empty() && self.prefix == 0 => self.prefix = c as u8,
                '\u{30}'..='\u{3f}' if self.text.len() < PARAMS_MAX => self.text.push(c),
                '\u{30}'..='\u{3f}' => self.over = true,
                '\u{20}'..='\u{2f}' if self.inter.len() < 4 => self.inter.push(c),
                '\u{1b}' => self.parsing = Parsing::Esc,
                _ => {}
            },
        }
    }
    fn end_string(&mut self) {
        self.parsing = Parsing::Ground;
        if self.osc {
            self.screen.osc(&self.text, self.over);
        }
    }
}

/// As the page takes it, and whether it is followed at that size.
fn size(cols: u16, rows: u16) -> (usize, usize, bool) {
    let (cols, rows) = (usize::from(cols).max(2), usize::from(rows).max(1));
    if cols * rows > CELLS_MAX {
        return (2, 1, false);
    }
    (cols, rows, true)
}

/// `tcCharWidth`
fn width(c: char) -> usize {
    let cp = c as u32;
    let within = |table: &[(u32, u32)]| {
        let i = table.partition_point(|&(_, last)| last < cp);
        table.get(i).is_some_and(|&(first, _)| first <= cp)
    };
    match cp {
        0..=0x1f | 0x7f => 0,
        ..=0x2ff => 1,
        _ if within(crate::width_table::ZERO) => 0,
        _ if within(crate::width_table::WIDE) => 2,
        _ => 1,
    }
}

/// The page's `TextDecoder("utf-8")`: a broken character becomes one U+FFFD
/// for each part of it that could have been the start of one. (It also drops
/// a byte order mark at the very start; there it would join no character.)
#[derive(Clone, Debug)]
struct Utf8 {
    cp: u32,
    need: u8,
    /// Bytes of a character that is not whole yet.
    held: u8,
    low: u8,
    high: u8,
}
impl Default for Utf8 {
    fn default() -> Self {
        Self {
            cp: 0,
            need: 0,
            held: 0,
            low: 0x80,
            high: 0xbf,
        }
    }
}
impl Utf8 {
    fn begun(&self) -> bool {
        self.held > 0
    }
    /// The characters that this byte ends: at most a broken one and itself.
    fn push(&mut self, b: u8) -> (Option<char>, Option<char>) {
        const BROKEN: Option<char> = Some(char::REPLACEMENT_CHARACTER);
        if self.held > 0 {
            if !(self.low..=self.high).contains(&b) {
                *self = Self::default();
                let (c, _) = self.push(b);
                return (BROKEN, c);
            }
            (self.low, self.high) = (0x80, 0xbf);
            self.cp = self.cp << 6 | u32::from(b & 0x3f);
            self.held += 1;
            if self.held <= self.need {
                return (None, None);
            }
            let c = char::from_u32(self.cp);
            *self = Self::default();
            return (c, None);
        }
        let (need, bits) = match b {
            0x00..=0x7f => return (Some(char::from(b)), None),
            0xc2..=0xdf => (1, b & 0x1f),
            0xe0..=0xef => (2, b & 0x0f),
            0xf0..=0xf4 => (3, b & 0x07),
            _ => return (BROKEN, None),
        };
        self.need = need;
        self.cp = bits.into();
        self.held = 1;
        match b {
            0xe0 => self.low = 0xa0,
            0xed => self.high = 0x9f,
            0xf0 => self.low = 0x90,
            0xf4 => self.high = 0x8f,
            _ => {}
        }
        (None, None)
    }
}
