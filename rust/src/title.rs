//! The title a program gives its terminal (OSC 0 and OSC 2; Issue #184).
//!
//! `ESC ] 0 ; text` and `ESC ] 2 ; text`, ended by BEL or by ST (`ESC \`),
//! are read out of the session's output as it goes by; the last one is
//! the session's title, which `/sessions` lists. OSC 1 (the icon's name
//! alone) and every other OSC are passed over.

/// The most bytes of a title that are read (what follows is dropped).
const READ_MAX: usize = 1024;
/// The most characters of a title that are kept.
pub const TITLE_MAX: usize = 256;
/// The most bytes of a string that is no OSC (DCS, SOS, PM, APC) that are
/// passed over as one: one that has not ended by then never will, and
/// titles are read again. (A picture a program draws is such a string;
/// they are not this long.)
const STRING_MAX: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum State {
    #[default]
    Ground,
    /// After `ESC`.
    Esc,
    /// After `ESC ]`: the number is to come.
    Osc,
    /// In the number of an OSC, digit by digit (`None`: not a number).
    Number(Option<u32>),
    /// In the text of an OSC; `true`: of a title (it is collected).
    Text(bool),
    /// After `ESC` in the text: `\` ends the OSC.
    TextEsc(bool),
    /// In a string of another kind (DCS, SOS, PM, APC): what is in it is
    /// its own, whatever it looks like, up to its end.
    Str,
    /// After `ESC` in such a string: `\` ends it.
    StrEsc,
}

/// Reads the titles out of a stream of output, in pieces of any size.
#[derive(Debug, Default)]
pub struct TitleTracker {
    state: State,
    text: Vec<u8>,
    /// The bytes of the string of another kind that is being passed over.
    passed: usize,
}

impl TitleTracker {
    /// The next piece of output. `Some`: the title was set in it (the
    /// last one, if several were) — an empty one takes the title away.
    pub fn feed(&mut self, chunk: &[u8]) -> Option<String> {
        let mut found = None;
        for &b in chunk {
            self.state = match self.state {
                State::Ground => {
                    if b == 0x1b {
                        State::Esc
                    } else {
                        State::Ground
                    }
                }
                State::Esc => match b {
                    b']' => State::Osc,
                    // (DCS, SOS, PM, APC.)
                    b'P' | b'X' | b'^' | b'_' => {
                        self.passed = 0;
                        State::Str
                    }
                    0x1b => State::Esc,
                    _ => State::Ground,
                },
                State::Osc => match b {
                    b'0'..=b'9' => State::Number(Some(u32::from(b - b'0'))),
                    // (No number: no title, whatever the text.)
                    b';' => State::Text(false),
                    0x07 | 0x18 | 0x1a => State::Ground,
                    0x1b => State::TextEsc(false),
                    _ => State::Number(None),
                },
                State::Number(n) => match b {
                    b'0'..=b'9' => State::Number(n.and_then(|n| n.checked_mul(10)?.checked_add(u32::from(b - b'0')))),
                    b';' => {
                        self.text.clear();
                        State::Text(matches!(n, Some(0) | Some(2)))
                    }
                    0x07 => State::Ground,
                    0x1b => State::TextEsc(false),
                    0x18 | 0x1a => State::Ground,
                    _ => State::Number(None),
                },
                State::Text(title) => match b {
                    0x07 => {
                        if title {
                            found = Some(clean(&self.text));
                        }
                        State::Ground
                    }
                    0x1b => State::TextEsc(title),
                    // (CAN and SUB end a sequence without its effect.)
                    0x18 | 0x1a => State::Ground,
                    _ => {
                        if title && self.text.len() < READ_MAX {
                            self.text.push(b);
                        }
                        State::Text(title)
                    }
                },
                State::Str | State::StrEsc => {
                    self.passed += 1;
                    match (self.state, b) {
                        (_, 0x18 | 0x1a) => State::Ground,
                        (State::StrEsc, b'\\') => State::Ground,
                        _ if self.passed > STRING_MAX => State::Ground,
                        (_, 0x1b) => State::StrEsc,
                        _ => State::Str,
                    }
                }
                State::TextEsc(title) => match b {
                    b'\\' => {
                        if title {
                            found = Some(clean(&self.text));
                        }
                        State::Ground
                    }
                    // (Another sequence began: this one is given up.)
                    b']' => State::Osc,
                    0x1b => State::Esc,
                    _ => State::Ground,
                },
            };
        }
        found
    }
}

/// A title as it is kept: its text (what is not UTF-8 is replaced),
/// without control characters, without the blanks around it, and no
/// longer than [`TITLE_MAX`] characters.
pub(crate) fn clean(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let shown: String = text.chars().filter(|c| !c.is_control()).collect();
    shown.trim().chars().take(TITLE_MAX).collect::<String>().trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The titles a stream sets, fed in pieces of `step` bytes.
    fn titles(stream: &[u8], step: usize) -> Vec<String> {
        let mut tracker = TitleTracker::default();
        stream.chunks(step).filter_map(|piece| tracker.feed(piece)).collect()
    }

    #[test]
    fn osc_0_and_osc_2_set_the_title_ended_by_bel_or_st() {
        for step in [1, 2, 3, 5, 4096] {
            assert_eq!(titles(b"a\x1b]0;vim README.md\x07b", step), ["vim README.md"], "in pieces of {step}");
            assert_eq!(titles(b"\x1b]2;me@host: ~/src\x1b\\rest", step), ["me@host: ~/src"], "in pieces of {step}");
            assert_eq!(titles("\x1b]0;日本語 のタイトル\x07".as_bytes(), step), ["日本語 のタイトル"], "in pieces of {step}");
        }
        // Several in one piece: the last one.
        assert_eq!(titles(b"\x1b]0;one\x07\x1b]2;two\x07\x1b]0;three\x1b\\", 4096), ["three"]);
        // An empty title takes the title away.
        assert_eq!(titles(b"\x1b]0;\x07", 4096), [""]);
        assert_eq!(titles(b"\x1b]2;   \x1b\\", 4096), [""]);
    }

    #[test]
    fn other_sequences_are_no_title() {
        for step in [1, 3, 4096] {
            // The icon's name, the directory, a link, a colour, a mark of the shell.
            assert_eq!(titles(b"\x1b]1;icon\x07\x1b]7;file:///x\x07\x1b]8;;http://x\x1b\\t\x1b]8;;\x1b\\\x1b]10;?\x07\x1b]133;A\x07", step), [] as [&str; 0], "in pieces of {step}");
            // Numbers that only begin like 0 or 2, or are no number.
            assert_eq!(titles(b"\x1b]00x;a\x07\x1b]20;b\x07\x1b]02;c\x07\x1b]2x;d\x07\x1b];e\x07\x1b]99999999999999999999;f\x07", step), ["c"], "in pieces of {step}");
            // Text that is no sequence; a CSI; a string of another kind.
            assert_eq!(titles(b"]0;not one\x07 \x1b[0;1m \x1bPq0;title\x1b\\ \x1b^0;x\x1b\\", step), [] as [&str; 0], "in pieces of {step}");
        }
    }

    #[test]
    fn what_is_in_a_string_of_another_kind_is_no_title() {
        for step in [1, 3, 4096] {
            // A DCS, an SOS, a PM and an APC that carry what looks like a title: it is theirs.
            assert_eq!(titles(b"\x1bPq\x1b]2;fake\x07\x1b\\", step), [] as [&str; 0], "in pieces of {step}");
            assert_eq!(titles(b"\x1bX\x1b]0;a\x07\x1b\\\x1b^\x1b]2;b\x07\x1b\\\x1b_\x1b]2;c\x1b\x1b\\", step), [] as [&str; 0], "in pieces of {step}");
            // After its end, titles are read again.
            assert_eq!(titles(b"\x1bPq\x1b]2;fake\x07\x1b\\\x1b]2;real\x07", step), ["real"], "in pieces of {step}");
            // CAN and SUB end it; so does a string that never ends, once it is too long to be one.
            assert_eq!(titles(b"\x1bPq\x18\x1b]2;one\x07", step), ["one"], "in pieces of {step}");
            assert_eq!(titles(b"\x1b_x\x1a\x1b]2;two\x07", step), ["two"], "in pieces of {step}");
        }
        let mut endless = b"\x1bP".to_vec();
        endless.resize(STRING_MAX + 16, b'x');
        endless.extend_from_slice(b"\x1b]2;after\x07");
        assert_eq!(titles(&endless, 4096), ["after"]);
    }

    #[test]
    fn a_sequence_that_is_given_up_sets_nothing_and_the_next_one_is_read() {
        for step in [1, 2, 4096] {
            // Cancelled; another sequence begun inside it; an escape that ends nothing.
            assert_eq!(titles(b"\x1b]0;gone\x18\x1b]0;kept\x07", step), ["kept"], "in pieces of {step}");
            assert_eq!(titles(b"\x1b]0;gone\x1b]2;kept\x07", step), ["kept"], "in pieces of {step}");
            assert_eq!(titles(b"\x1b]0;gone\x1b[0m\x07\x1b]2;kept\x1b\\", step), ["kept"], "in pieces of {step}");
            assert_eq!(titles(b"\x1b]0;never ended", step), [] as [&str; 0], "in pieces of {step}");
        }
    }

    #[test]
    fn a_title_is_kept_clean_and_short() {
        // Control characters go; the blanks around it go; what is not UTF-8 is replaced.
        assert_eq!(titles(b"\x1b]0;  a\tb\rc\x7f  \x07", 4096), ["abc"]);
        assert_eq!(titles(b"\x1b]0;x\xff\xfey\x07", 4096), ["x\u{fffd}\u{fffd}y"]);
        // No longer than 256 characters, however long it was written (and what is read of it has an end).
        let long = [b"\x1b]0;".as_slice(), "あ".repeat(5000).as_bytes(), b"\x07"].concat();
        let kept = titles(&long, 4096);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].chars().count(), TITLE_MAX);
        assert!(kept[0].chars().all(|c| c == 'あ'));
        let mut tracker = TitleTracker::default();
        tracker.feed(&[b"\x1b]0;".as_slice(), &[b'x'; 100_000]].concat());
        assert!(tracker.text.len() <= READ_MAX);
        assert_eq!(tracker.feed(b"\x07").map(|t| t.len()), Some(TITLE_MAX));
    }
}
