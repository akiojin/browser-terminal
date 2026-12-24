//! What is read out of a session's output as it goes by: the bell (BT-003
//! FR-68), the shell's commands (FR-71), the title (FR-72) and the working
//! directory (FR-91).
//!
//! The control sequences are taken apart by `vte`, Alacritty's parser, in
//! one pass for all four. It says what a sequence is; what the sequence
//! means here is this module's, [`crate::commands`]', [`crate::title`]'s
//! and [`crate::osc7`]'s.
//!
//! How a string ends is `vte`'s rule: BEL ends an OSC and no other string;
//! ESC, CAN and SUB end every string. An OSC counts only when it was ended
//! as an OSC is — by BEL or by ST (`ESC \`). `vte` hands over one that was
//! cut off just the same, so what an OSC said is held until the byte
//! behind its ESC tells the two apart.

use crate::commands::Commands;
use crate::osc7::parse_osc7_payload;
use crate::title::clean;
use vte::{Params, Parser, Perform};

/// The most bytes of an OSC that are kept. (A path is far shorter, percent
/// signs and all; `vte`'s own 1024 are not enough for the longest.)
const OSC_MAX: usize = 8192;
/// The most fields `vte` gives of an OSC. It drops the text after them.
const OSC_FIELDS: usize = 16;

/// The most bytes `vte` is given at a time. Behind a byte that is not UTF-8
/// it looks through all it was given for the next ESC: of much text in
/// another encoding, given at once, the time grows with the square.
const PIECE: usize = 1024;

/// What a piece of output said. Of several, the last one.
#[derive(Debug, Default, PartialEq)]
pub struct Read {
    /// A bell rang.
    pub rang: bool,
    /// The title was set; empty: taken away.
    pub title: Option<String>,
    /// The shell reported where it is.
    pub cwd: Option<String>,
}

/// One session's readers. Feed it the output in pieces of any size: where
/// it is cut changes nothing.
pub struct Readers {
    // `new_with_size` is there only while `vte` is built without `std`,
    // that is, while what it keeps of a string has a limit: a build in which
    // something turns `std` on does not compile. (Boxed: it holds the bytes.)
    parser: Box<Parser<OSC_MAX>>,
    held: Option<Said>,
    /// The start of a character that the last piece ended in.
    begun: Vec<u8>,
    read: Read,
    /// The commands the shell's marks tell of.
    pub commands: Commands,
}

impl Default for Readers {
    fn default() -> Self {
        Readers { parser: Box::new(Parser::new_with_size()), held: None, begun: Vec::new(), read: Read::default(), commands: Commands::default() }
    }
}

impl Readers {
    pub fn feed(&mut self, data: &[u8]) -> Read {
        // A character is given to vte whole. Joined by vte (0.15), one of
        // two bytes takes the characters behind it along, unread: of
        // `é BEL 日` in two pieces, cut in the é, the bell is lost.
        let joined;
        let mut data = data;
        if !self.begun.is_empty() {
            joined = [&std::mem::take(&mut self.begun), data].concat();
            data = &joined;
        }
        let (whole, begun) = data.split_at(data.len() - begun_character(data));
        let mut sink = Sink { held: &mut self.held, read: &mut self.read, commands: &mut self.commands };
        let mut at = 0;
        while at < whole.len() {
            // An OSC ended by an ESC is held: that of an ST, or of what
            // cut it off? (One ESC or several: the last one counts.)
            if sink.held.is_some() && whole[at] != 0x1b {
                if let (Some(said), b'\\') = (sink.held.take(), whole[at]) {
                    sink.say(said);
                }
            }
            if sink.held.is_some() {
                self.parser.advance(&mut Passed, &whole[at..=at]);
                at += 1;
            } else {
                let mut piece = &whole[at..];
                if piece.len() > PIECE {
                    piece = &piece[..PIECE - begun_character(&piece[..PIECE])];
                }
                at += self.parser.advance_until_terminated(&mut sink, piece);
            }
        }
        self.begun.extend_from_slice(begun);
        std::mem::take(&mut self.read)
    }

    /// The shell was started again: what the old one left open is over,
    /// and the new one's output is read anew.
    pub fn shell_restarted(&mut self) {
        *self.parser = Parser::new_with_size();
        self.held = None;
        self.begun.clear();
        self.commands.shell_restarted();
    }
}

/// How many bytes at the end of `data` are a character of UTF-8 that is
/// not all there.
fn begun_character(data: &[u8]) -> usize {
    let Some((n, first)) = data.iter().rev().take(3).enumerate().find(|(_, &b)| b & 0xc0 != 0x80) else { return 0 };
    let length = match first {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    if n + 1 < length { n + 1 } else { 0 }
}

/// What an OSC said, until it is known to have ended as one.
enum Said {
    Title(String),
    Cwd(String),
    /// The fields of an `OSC 133` after the number.
    Mark(Vec<Vec<u8>>),
}

impl Said {
    fn of(fields: &[&[u8]]) -> Option<Said> {
        let (&number, rest) = fields.split_first()?;
        if rest.is_empty() {
            return None;
        }
        match number {
            b"133" => Some(Said::Mark(rest.iter().take(2).map(|field| field.to_vec()).collect())),
            b"7" => {
                // Cut at either limit it would be another path.
                let whole = fields.len() < OSC_FIELDS && fields.iter().map(|field| field.len()).sum::<usize>() < OSC_MAX;
                let report = whole.then(|| rest.join(&b';'))?;
                parse_osc7_payload(std::str::from_utf8(&report).ok()?, cfg!(windows)).map(Said::Cwd)
            }
            // (`OSC 02` is an OSC 2.)
            _ if number.iter().all(u8::is_ascii_digit) => match std::str::from_utf8(number).ok()?.parse() {
                Ok(0u32 | 2) => Some(Said::Title(clean(&rest.join(&b';')))),
                _ => None,
            },
            _ => None,
        }
    }
}

struct Sink<'a> {
    held: &'a mut Option<Said>,
    read: &'a mut Read,
    commands: &'a mut Commands,
}

impl Sink<'_> {
    fn say(&mut self, said: Said) {
        match said {
            Said::Title(title) => self.read.title = Some(title),
            Said::Cwd(cwd) => self.read.cwd = Some(cwd),
            Said::Mark(fields) => self.commands.mark(&fields.iter().map(Vec::as_slice).collect::<Vec<_>>()),
        }
    }
}

impl Perform for Sink<'_> {
    /// An OSC is held: the byte behind it is looked at.
    fn terminated(&self) -> bool {
        self.held.is_some()
    }

    fn print(&mut self, c: char) {
        // (DEL is given as a character.)
        if !c.is_control() {
            self.commands.text(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            // (CAN, SUB: what was cut off by one is handed over just before it.)
            0x18 | 0x1a => *self.held = None,
            0x07 => self.read.rang = true,
            b'\n' | b'\r' | b'\t' => self.commands.text(&[byte]),
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, fields: &[&[u8]], bell_terminated: bool) {
        *self.held = Said::of(fields);
        if bell_terminated {
            if let Some(said) = self.held.take() {
                self.say(said);
            }
        }
    }

    fn csi_dispatch(&mut self, _params: &Params, _intermediates: &[u8], _ignore: bool, action: char) {
        if matches!(action, 'H' | 'f') {
            self.commands.cursor_placed();
        }
    }
}

/// For an ESC behind an ESC: it says nothing.
struct Passed;

impl Perform for Passed {}

#[cfg(test)]
mod tests;
