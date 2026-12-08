//! Scrollback trimming for session replay — a port of `src/scrollback.js`.
//!
//! The server keeps the last `cap` bytes of PTY output per session and
//! replays them verbatim when a tab reattaches. Cutting at an arbitrary byte
//! offset would let the replay start mid-UTF-8 character, mid-CSI, or after
//! an alt-screen ENTER whose frames then land on the main grid. The cut is
//! therefore made only where a VT parser would be in the ground state on the
//! main screen — or, when the whole tail lives inside the alt screen, at the
//! alt-screen entry itself. The result may exceed `cap`; a plain byte cap is
//! a spec violation (BT-003 FR-3).

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    Csi,
    Osc,
    OscEsc,
    Charset,
    EscHash,
}

/// Byte-level scanner mirroring TermCore's parser states (`src/ui.html`).
struct Scanner {
    state: State,
    /// Inside the alternate screen.
    alt: bool,
    /// Offset of the ESC that began the active alt entry.
    alt_entry_start: Option<usize>,
    /// Offset of the ESC that began the current sequence.
    seq_start: usize,
    csi_prefix: Option<u8>,
    csi_params: Vec<u8>,
}

impl Scanner {
    fn new() -> Self {
        Scanner {
            state: State::Ground,
            alt: false,
            alt_entry_start: None,
            seq_start: 0,
            csi_prefix: None,
            csi_params: Vec::new(),
        }
    }

    fn feed(&mut self, b: u8, i: usize) {
        match self.state {
            State::Ground => {
                if b == 0x1b {
                    self.state = State::Esc;
                    self.seq_start = i;
                }
            }
            State::Esc => match b {
                b'[' => {
                    self.state = State::Csi;
                    self.csi_prefix = None;
                    self.csi_params.clear();
                }
                // ] P X ^ _ — TermCore consumes DCS/SOS/PM/APC like OSC
                b']' | b'P' | b'X' | b'^' | b'_' => self.state = State::Osc,
                b'(' | b')' => self.state = State::Charset,
                b'#' => self.state = State::EscHash,
                0x1b => self.seq_start = i, // stay in esc
                _ => {
                    if b == b'c' {
                        // RIS resets all
                        self.alt = false;
                        self.alt_entry_start = None;
                    }
                    self.state = State::Ground;
                }
            },
            State::Charset | State::EscHash => self.state = State::Ground,
            State::Osc => {
                if b == 0x07 {
                    self.state = State::Ground;
                } else if b == 0x1b {
                    self.state = State::OscEsc;
                }
            }
            State::OscEsc => {
                // `\` terminates, anything else falls back into the string
                self.state = if b == b'\\' { State::Ground } else { State::Osc };
            }
            State::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    // final byte
                    if self.csi_prefix == Some(b'?') && (b == b'h' || b == b'l') && self.has_alt_mode() {
                        self.alt = b == b'h';
                        self.alt_entry_start = if self.alt { Some(self.seq_start) } else { None };
                    }
                    self.state = State::Ground;
                } else if (0x30..=0x3f).contains(&b) {
                    // parameter / prefix bytes
                    if self.csi_params.is_empty()
                        && self.csi_prefix.is_none()
                        && matches!(b, b'?' | b'>' | b'<' | b'=')
                    {
                        self.csi_prefix = Some(b);
                    } else if self.csi_params.len() < 64 {
                        self.csi_params.push(b);
                    }
                } else if b == 0x1b {
                    self.state = State::Esc;
                    self.seq_start = i;
                }
                // intermediate bytes 0x20-0x2f: ignored, stay in csi
            }
        }
    }

    /// Whether the collected parameters name an alt-screen mode (47, 1047,
    /// 1049). Mirrors `params.split(';').map(p => parseInt(p, 10))`: each
    /// field counts by its leading run of decimal digits.
    fn has_alt_mode(&self) -> bool {
        self.csi_params.split(|&b| b == b';').any(|field| {
            let digits = field.iter().take_while(|b| b.is_ascii_digit()).count();
            let mut num = &field[..digits];
            while num.len() > 1 && num[0] == b'0' {
                num = &num[1..];
            }
            matches!(num, b"47" | b"1047" | b"1049")
        })
    }
}

fn starts_char(b: u8) -> bool {
    b & 0xc0 != 0x80
}

/// The offset at which `buf` may be cut so the tail replays cleanly; 0 keeps
/// everything. Prefers the earliest offset at/after `len - cap` where the
/// parser is in the ground state on the main screen and the byte there
/// starts a UTF-8 character.
pub fn scrollback_cut_offset(buf: &[u8], cap: usize) -> usize {
    if buf.len() <= cap {
        return 0;
    }
    let target = buf.len() - cap;
    let mut st = Scanner::new();
    for (i, &b) in buf.iter().enumerate() {
        if i >= target && st.state == State::Ground && !st.alt && starts_char(b) {
            return i;
        }
        st.feed(b, i);
    }
    // No main-screen ground point inside the window: if the stream ends
    // inside the alt screen, keep its entry sequence so the replay enters
    // the alt screen too (the buffer may exceed cap while an app stays in
    // the alt screen; it trims back down once the app leaves).
    if st.alt {
        if let Some(entry) = st.alt_entry_start {
            return entry;
        }
    }
    // Last resort (a single unbroken sequence longer than the cap): at
    // least stay on a UTF-8 character boundary.
    (target..buf.len()).find(|&i| starts_char(buf[i])).unwrap_or(target)
}

/// The tail of `buf` that is kept.
pub fn trim_scrollback(buf: &[u8], cap: usize) -> &[u8] {
    &buf[scrollback_cut_offset(buf, cap)..]
}

/// In-place variant used on the live per-session buffer.
pub fn trim_scrollback_in_place(buf: &mut Vec<u8>, cap: usize) {
    let off = scrollback_cut_offset(buf, cap);
    if off > 0 {
        buf.drain(..off);
    }
}

/// Where what is KEPT of a session's output may be cut (BT-003 FR-37).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kept {
    /// The tail from here on is kept; 0 keeps everything.
    pub offset: usize,
    /// The cut sits at the entry of an alt-screen span that has ended:
    /// the offset (in `buf`) just past the span's exit. Appending to the
    /// buffer moves the cut only once `cap` bytes follow that offset.
    pub held_until: Option<usize>,
}

/// The cut of what is kept (the store, the session's history), as opposed
/// to the cut of what is replayed ([`scrollback_cut_offset`], the Node
/// version's rule). The same points qualify — the parser in the ground
/// state on the main screen, a UTF-8 character's first byte — with one
/// difference: a target (`len - cap`) inside an alt-screen span cuts at
/// that span's ENTRY, also when the span has ended. The replay's rule
/// lands behind the exit there and drops the span whole, however recent:
/// a restore marker leaves the alt screen, so a session that was restored
/// while a full-screen program ran lost all of its history (Issue #110).
pub fn retain_cut(buf: &[u8], cap: usize) -> Kept {
    if buf.len() <= cap {
        return Kept { offset: 0, held_until: None };
    }
    let target = buf.len() - cap;
    let mut st = Scanner::new();
    for (i, &b) in buf.iter().enumerate() {
        if i >= target {
            if st.alt {
                // (A span that was entered after the target is not the
                // one the target is in: the scan goes on, as the replay's.)
                if let Some(entry) = st.alt_entry_start.filter(|&entry| entry <= target) {
                    // Where this span ends, if it does.
                    let mut held_until = None;
                    for (j, &b) in buf.iter().enumerate().skip(i) {
                        st.feed(b, j);
                        if !st.alt {
                            held_until = Some(j + 1);
                            break;
                        }
                    }
                    return Kept { offset: entry, held_until };
                }
            }
            if st.state == State::Ground && !st.alt && starts_char(b) {
                return Kept { offset: i, held_until: None };
            }
        }
        st.feed(b, i);
    }
    // No offset was left to look at after the entry (the buffer ends on
    // it, or the cap is zero): an open span is kept from its entry, as in
    // `scrollback_cut_offset`.
    if st.alt {
        if let Some(entry) = st.alt_entry_start {
            return Kept { offset: entry, held_until: None };
        }
    }
    // (As in `scrollback_cut_offset`: a single unbroken sequence.)
    Kept { offset: (target..buf.len()).find(|&i| starts_char(buf[i])).unwrap_or(target), held_until: None }
}

/// The tail of `buf` that is kept ([`retain_cut`]).
pub fn retain_scrollback(buf: &[u8], cap: usize) -> &[u8] {
    &buf[retain_cut(buf, cap).offset..]
}

/// [`retain_cut`] on the live per-session buffer. Returns the length at
/// which the cut moves next (0: unknown, look again): with the cut held
/// at a closed span's entry, every look at a shorter buffer would scan
/// the whole of it to find the same place.
pub fn retain_in_place(buf: &mut Vec<u8>, cap: usize) -> usize {
    let kept = retain_cut(buf, cap);
    if kept.offset > 0 {
        buf.drain(..kept.offset);
    }
    kept.held_until.map_or(0, |end| end - kept.offset + cap)
}

#[cfg(test)]
mod tests {
    //! Ported from the scrollback cases in `tests/session-features.test.js`
    //! ("scrollback trim: replay must start at a parser ground point" and
    //! "scrollback trim: irregular scanner paths"). The expected offsets are
    //! the Node suite's literals. The TermCore replay comparison of that
    //! suite is covered by `rust/conformance/scrollback-parity.js`, which
    //! runs the Node function and this one on the same inputs.
    use super::*;

    fn b(s: &str) -> Vec<u8> {
        s.as_bytes().to_vec()
    }

    fn with_tail(prefix: &str) -> Vec<u8> {
        b(&format!("{prefix}{}", "x".repeat(300)))
    }

    // --- the cut of what is kept (BT-003 FR-37) ---

    #[test]
    fn what_is_kept_is_cut_like_the_replay_where_the_target_is_on_the_main_screen() {
        for buf in [with_tail("\x1b[31mred"), with_tail("日本語"), with_tail("\x1b[?1049hA\x1b[?1049l")] {
            assert_eq!(retain_cut(&buf, 100).offset, scrollback_cut_offset(&buf, 100));
        }
        let small = b(&"x".repeat(50));
        assert_eq!(retain_cut(&small, 100), Kept { offset: 0, held_until: None });
    }

    #[test]
    fn a_closed_alt_span_under_the_target_is_kept_from_its_entry() {
        // The replay's cut drops the whole span (it lands after its
        // exit); what is kept starts at the span's entry.
        let frames = "\x1b[3;9Hworking ".repeat(40);
        let buf = b(&format!("shell$ app\r\n\x1b[?1049h{frames}\x1b[?1049l--- restored ---\r\n"));
        let entry = "shell$ app\r\n".len();
        let exit_end = entry + "\x1b[?1049h".len() + frames.len() + "\x1b[?1049l".len();
        assert_eq!(scrollback_cut_offset(&buf, 64), exit_end);
        assert_eq!(retain_cut(&buf, 64), Kept { offset: entry, held_until: Some(exit_end) });
        assert_eq!(retain_scrollback(&buf, 64).len(), buf.len() - entry);
    }

    #[test]
    fn the_span_goes_as_a_whole_once_the_target_is_past_its_exit() {
        let frames = "\x1b[3;9Hworking ".repeat(40);
        let closed = format!("shell$ app\r\n\x1b[?1049h{frames}\x1b[?1049l");
        // One byte short of the cap after the exit: still held.
        let held = b(&format!("{closed}{}", "y".repeat(64)));
        assert_eq!(retain_cut(&held, 64).offset, closed.len());
        let short = b(&format!("{closed}{}", "y".repeat(63)));
        assert_eq!(retain_cut(&short, 64).offset, "shell$ app\r\n".len());
    }

    #[test]
    fn a_span_that_is_still_open_is_kept_from_its_entry_and_held_by_nothing() {
        let buf = b(&format!("shell$ app\r\n\x1b[?1049h{}", "\x1b[3;9Hworking ".repeat(40)));
        assert_eq!(retain_cut(&buf, 64), Kept { offset: "shell$ app\r\n".len(), held_until: None });
    }

    #[test]
    fn a_target_inside_the_entry_sequence_keeps_the_span_too() {
        // The target falls between ESC and the final byte of the entry.
        let frames = "\x1b[3;9Hworking ".repeat(4);
        let tail = format!("[?1049h{frames}\x1b[?1049l");
        let buf = b(&format!("{}\x1b{tail}", "x".repeat(200)));
        let kept = retain_cut(&buf, tail.len() - 2);
        assert_eq!(kept.offset, 200);
    }

    #[test]
    fn a_span_that_starts_after_the_target_is_not_what_the_cut_waits_for() {
        // The target is inside a sequence that was cut short, BEFORE the
        // span's entry: the exception is for a target inside a span, so
        // this is cut as the replay is — after the span, where the first
        // ground point on the main screen is.
        let buf = b(&format!("{}\x1b[38;5\x1b[?1049h\x1b[?25l\x1b[?1049lyyyy", "x".repeat(200)));
        assert_eq!(scrollback_cut_offset(&buf, 30), buf.len() - 4);
        assert_eq!(retain_cut(&buf, 30), Kept { offset: buf.len() - 4, held_until: None });
        // Still open at the end, it is kept from its entry (the fallback).
        let open = b(&format!("{}\x1b[38;5\x1b[?1049h\x1b[?25lframe", "x".repeat(200)));
        assert_eq!(scrollback_cut_offset(&open, 20), 206);
        assert_eq!(retain_cut(&open, 20), Kept { offset: 206, held_until: None });
    }

    #[test]
    fn a_buffer_that_ends_on_the_entry_itself_is_kept_from_the_entry() {
        // The scan ends right after the entry's final byte: no offset is
        // left at which to look, and the cut must still not fall inside
        // the entry sequence (the replay's rule keeps the entry here too).
        let buf = b(&format!("{}\x1b[?1049h", "x".repeat(200)));
        assert_eq!(scrollback_cut_offset(&buf, 4), 200);
        assert_eq!(retain_cut(&buf, 4), Kept { offset: 200, held_until: None });
        // A cap of zero keeps an open span as well, like the replay's rule.
        let open = b(&format!("{}\x1b[?1049hframe", "x".repeat(200)));
        assert_eq!(scrollback_cut_offset(&open, 0), 200);
        assert_eq!(retain_cut(&open, 0), Kept { offset: 200, held_until: None });
    }

    #[test]
    fn the_live_buffer_may_grow_to_one_byte_short_of_where_the_span_goes() {
        // `retain_in_place` names the length AT which the cut moves: one
        // byte less is held, that length is not.
        let frames = "\x1b[3;9Hworking ".repeat(40);
        let closed = format!("shell$ app\r\n\x1b[?1049h{frames}\x1b[?1049l");
        let mut buf = b(&format!("{closed}{}", "y".repeat(10)));
        let moves_at = retain_in_place(&mut buf, 64);
        let span = closed.len() - "shell$ app\r\n".len();
        assert_eq!(buf.len(), span + 10);
        assert_eq!(moves_at, span + 64);
        buf.extend(std::iter::repeat(b'y').take(moves_at - 1 - buf.len()));
        assert_eq!(retain_cut(&buf, 64).offset, 0, "one byte short: nothing is cut");
        buf.push(b'y');
        assert_eq!(buf.len(), moves_at);
        assert_eq!(retain_cut(&buf, 64).offset, span, "at that length the span goes");
    }

    #[test]
    fn under_cap_keeps_everything() {
        let small = b(&"x".repeat(50));
        assert_eq!(scrollback_cut_offset(&small, 100), 0);
        assert_eq!(trim_scrollback(&small, 100).len(), 50);
    }

    #[test]
    fn plain_text_cuts_at_the_cap_target() {
        let ascii = b(&"x".repeat(300));
        assert_eq!(scrollback_cut_offset(&ascii, 100), 200);
        assert_eq!(trim_scrollback(&ascii, 100).len(), 100);
    }

    #[test]
    fn cut_lands_on_a_utf8_character_boundary() {
        // "あ" is 3 bytes (E3 81 82): byte 200 is the third byte of a char.
        let wide = b(&"あ".repeat(100));
        assert_eq!(scrollback_cut_offset(&wide, 100), 201);
        assert_eq!(trim_scrollback(&wide, 100), "あ".repeat(33).as_bytes());
    }

    #[test]
    fn mid_csi_cut_skips_to_the_sequence_end() {
        let csi = b(&format!("{}\x1b[38;5;196mCOLOR", "x".repeat(250)));
        assert_eq!(trim_scrollback(&csi, 13), b"COLOR");
    }

    #[test]
    fn mid_osc_cut_skips_to_the_terminator() {
        let osc = b(&format!("{}\x1b]0;TITLE\x07{}", "y".repeat(100), "z".repeat(50)));
        assert_eq!(trim_scrollback(&osc, 55), "z".repeat(50).as_bytes());
    }

    #[test]
    fn alt_screen_tail_keeps_the_entry_sequence() {
        let head = "shell$ codex\r\n";
        let enter = "\x1b[?1049h";
        let frame = "\x1b[H\x1b[2JTUI-FRAME-1\x1b[3;1Hstatus: working";
        let filler = "\x1b[3;9Hworking ".repeat(30);
        let full = b(&format!("{head}{enter}{frame}{filler}"));
        let trimmed = trim_scrollback(&full, 200);
        assert_eq!(&trimmed[..enter.len()], enter.as_bytes());
        // The kept tail is longer than the cap: the entry is retained.
        assert!(trimmed.len() > 200);
        assert_eq!(scrollback_cut_offset(&full, 200), head.len());
    }

    #[test]
    fn string_sequences_are_consumed_like_osc() {
        for opener in ["\x1bP", "\x1bX", "\x1b^", "\x1b_"] {
            let buf = with_tail(&format!("{opener}payload\x1b\\"));
            assert_eq!(scrollback_cut_offset(&buf, 100), buf.len() - 100, "{opener:?}");
        }
    }

    #[test]
    fn charset_sequences_consumed() {
        let buf = with_tail("\x1b(0\x1b)B");
        assert_eq!(scrollback_cut_offset(&buf, 100), buf.len() - 100);
    }

    #[test]
    fn esc_hash_sequence_consumed() {
        assert_eq!(scrollback_cut_offset(&with_tail("\x1b#8"), 100), 203);
    }

    #[test]
    fn doubled_esc_still_parses_the_csi() {
        assert_eq!(scrollback_cut_offset(&with_tail("\x1b\x1b[31m"), 100), 206);
    }

    #[test]
    fn osc_with_stray_esc_inside_is_consumed_to_bel() {
        assert_eq!(scrollback_cut_offset(&with_tail("\x1b]0;ti\x1bXtle\x07"), 100), 212);
    }

    #[test]
    fn csi_aborted_by_esc_reparses_cleanly() {
        assert_eq!(scrollback_cut_offset(&with_tail("\x1b[38;5\x1b[31m"), 100), 211);
    }

    #[test]
    fn prefixed_csi_and_47_only_alt_enter_exit_parse() {
        let buf = with_tail("\x1b[>4;1m\x1b[?25l\x1b[?47h\x1b[?47l");
        assert_eq!(scrollback_cut_offset(&buf, 100), buf.len() - 100);
    }

    #[test]
    fn ris_resets_alt_state_before_the_cut() {
        let ris = b(&format!("\x1b[?1049h{}\x1bc{}", "f".repeat(150), "y".repeat(150)));
        assert_eq!(scrollback_cut_offset(&ris, 100), ris.len() - 100);
    }

    #[test]
    fn unbroken_csi_falls_back_to_the_boundary_scan() {
        let long_csi = b(&format!("\x1b[{}", "1".repeat(300)));
        assert_eq!(scrollback_cut_offset(&long_csi, 100), 202);
    }

    #[test]
    fn unterminated_osc_falls_back_to_the_boundary_scan() {
        let long_osc = b(&format!("ab\x1b]0;{}", "t".repeat(300)));
        assert_eq!(scrollback_cut_offset(&long_osc, 100), long_osc.len() - 100);
    }

    #[test]
    fn all_continuation_tail_returns_the_raw_target() {
        let mut cont = b(&"a".repeat(10));
        cont.extend(std::iter::repeat(0x80u8).take(300));
        assert_eq!(scrollback_cut_offset(&cont, 100), 210);
    }

    #[test]
    fn empty_buffer_is_tolerated() {
        assert_eq!(scrollback_cut_offset(&[], 100), 0);
    }

    // --- beyond the Node cases: parseInt semantics of the mode list ---------

    #[test]
    fn alt_mode_is_found_among_several_modes() {
        // ?1049 listed second, with a leading zero, and with a sub-parameter.
        for enter in ["\x1b[?25;1049h", "\x1b[?01049h", "\x1b[?1049:1h"] {
            let full = b(&format!("prompt\r\n{enter}{}", "\x1b[2;2Hframe".repeat(40)));
            assert_eq!(scrollback_cut_offset(&full, 100), 8, "{enter:?}");
        }
        // 10490 is not an alt mode: the cut stays a plain ground cut.
        let not_alt = with_tail("\x1b[?10490h");
        assert_eq!(scrollback_cut_offset(&not_alt, 100), not_alt.len() - 100);
    }

    #[test]
    fn in_place_trim_matches_the_slice_trim() {
        let mut buf = b(&format!("{}\x1b[38;5;196mCOLOR", "x".repeat(250)));
        let expected = trim_scrollback(&buf, 13).to_vec();
        trim_scrollback_in_place(&mut buf, 13);
        assert_eq!(buf, expected);
    }
}
