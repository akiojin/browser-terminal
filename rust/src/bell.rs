//! The bell (BEL, 0x07) in a shell's output (BT-003 FR-68): a tab nobody
//! is looking at says that its program rang.
//!
//! A BEL is a bell only where a terminal would ring: the BEL that ends an
//! escape string (`ESC ] 0 ; title BEL`) is that string's end. The
//! tracker follows the output as far as that takes — escape, control
//! sequence, string — in the way the page's terminal does, and keeps its
//! place over the ends of the chunks the output comes in.

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum State {
    #[default]
    Ground,
    /// After ESC.
    Esc,
    /// After `ESC (`, `ESC )` or `ESC #`: the next byte is theirs.
    EscOne,
    /// In a control sequence (`ESC [` … final byte).
    Csi,
    /// In an escape string (OSC, DCS, SOS, PM, APC), up to BEL or `ESC \`.
    Str,
    /// After an ESC inside a string.
    StrEsc,
}

#[derive(Default)]
pub struct BellTracker {
    state: State,
}

impl BellTracker {
    /// Take in the next bytes of the output. `true`: a bell rang in them.
    pub fn feed(&mut self, chunk: &[u8]) -> bool {
        let mut rang = false;
        for &b in chunk {
            self.state = match (self.state, b) {
                (State::Ground, 0x07) => {
                    rang = true;
                    State::Ground
                }
                (State::Ground, 0x1b) => State::Esc,
                (State::Ground, _) => State::Ground,
                (State::Esc, b'[') => State::Csi,
                (State::Esc, b']' | b'P' | b'X' | b'^' | b'_') => State::Str,
                (State::Esc, b'(' | b')' | b'#') => State::EscOne,
                (State::EscOne, _) => State::Ground,
                (State::Esc, 0x1b) => State::Esc,
                (State::Esc, _) => State::Ground,
                // (A control character inside a control sequence is acted on.)
                (State::Csi, 0x07) => {
                    rang = true;
                    State::Csi
                }
                (State::Csi, 0x1b) => State::Esc,
                (State::Csi, 0x40..=0x7e) => State::Ground,
                (State::Csi, _) => State::Csi,
                (State::Str, 0x07) => State::Ground,
                (State::Str, 0x1b) => State::StrEsc,
                (State::Str, _) => State::Str,
                (State::StrEsc, b'\\') => State::Ground,
                (State::StrEsc, 0x1b) => State::StrEsc,
                (State::StrEsc, _) => State::Str,
            };
        }
        rang    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rings(chunks: &[&[u8]]) -> Vec<bool> {
        let mut t = BellTracker::default();
        chunks.iter().map(|c| t.feed(c)).collect()
    }

    #[test]
    fn a_bel_in_the_text_is_a_bell() {
        assert_eq!(rings(&[b"\x07"]), [true]);
        assert_eq!(rings(&[b"build done\x07\r\n"]), [true]);
        assert_eq!(rings(&[b"no bell here", b"", b"nor here\r\n"]), [false, false, false]);
        assert_eq!(rings(&[b"a", b"\x07", b"b"]), [false, true, false]);
        // Colors around it change nothing; nor does text in UTF-8.
        assert_eq!(rings(&["\x1b[31m日本語\x1b[0m\x07".as_bytes()]), [true]);
    }

    #[test]
    fn the_bel_that_ends_an_escape_string_is_not_a_bell() {
        assert_eq!(rings(&[b"\x1b]0;a title\x07"]), [false]);
        assert_eq!(rings(&[b"\x1b]7;file://host/dir\x07PS> "]), [false]);
        assert_eq!(rings(&[b"\x1b]8;;https://example.com/\x07link\x1b]8;;\x07"]), [false]);
        // …and the bell after it is one.
        assert_eq!(rings(&[b"\x1b]0;a title\x07\x07"]), [true]);
        // A string that ends with ESC \ has no BEL of its own: the next one rings.
        assert_eq!(rings(&[b"\x1b]0;a title\x1b\\\x07"]), [true]);
        assert_eq!(rings(&[b"\x1bP1$r0m\x1b\\", b"\x07"]), [false, true]);
    }

    #[test]
    fn a_string_cut_by_the_end_of_a_chunk_is_still_a_string() {
        assert_eq!(rings(&[b"\x1b", b"]0;ti", b"tle", b"\x07", b"\x07"]), [false, false, false, false, true]);
        assert_eq!(rings(&[b"\x1b]0;title\x1b", b"\\\x07"]), [false, true]);
        // An ESC inside a string that does not end it: still inside.
        assert_eq!(rings(&[b"\x1b]0;a\x1bb\x07", b"\x07"]), [false, true]);
    }

    #[test]
    fn a_control_sequence_is_followed_to_its_end() {
        assert_eq!(rings(&[b"\x1b[2J\x1b[1;1H\x07"]), [true]);
        assert_eq!(rings(&[b"\x1b[", b"38;5;", b"196m", b"red\x07"]), [false, false, false, true]);
        // A letter after ESC that opens nothing: back in the text.
        assert_eq!(rings(&[b"\x1bM\x07", b"\x1b(B\x07"]), [true, true]);
        // ESC ( , ESC ) and ESC # take one more character, whatever it is
        // (the page's terminal reads it as theirs): a BEL there is none.
        assert_eq!(rings(&[b"\x1b(\x07", b"\x07"]), [false, true]);
        assert_eq!(rings(&[b"\x1b)", b"\x07\x07"]), [false, true]);
        assert_eq!(rings(&[b"\x1b#\x07"]), [false]);
        assert_eq!(rings(&[b"\x1b#8\x07"]), [true]);
    }
}