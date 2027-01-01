//! Scrollback trimming for session replay — a port of `src/scrollback.js`,
//! but for where a sequence ends: that is the page's rule (BT-009 FR-54).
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
    /// An OSC: BEL ends it, and what ends every string.
    Osc,
    /// A DCS, SOS, PM or APC: ESC, CAN and SUB end it (BT-009 FR-54).
    Str,
    /// ESC and an intermediate (`ESC (`, `ESC #`): up to the final byte.
    EscInter,
}

/// Byte-level scanner mirroring TermCore's parser states (`src/ui.html`).
#[derive(Clone)]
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
    /// A parameter byte of the sequence was not kept (there are more
    /// than are held): what the sequence says is not all known.
    csi_cut: bool,
    /// The intermediate behind ESC: `(` and `)` name G0's and G1's
    /// charset. 0 when there is more than one (no set that is drawn).
    intermediate: u8,
    /// How what is written next is drawn.
    drawn: Drawn,
    /// What `ESC 7` / `CSI s` saved, and what `?1049h` / `?1048h` did:
    /// the page's emulator puts them back on `ESC 8` / `CSI u`, and on
    /// `?1049l` / `?1048l` (`saveCursor` and `restoreCursor` in
    /// `src/ui.html`). `None`: nothing was saved since this scanner
    /// began — which, begun in the middle of a stream, does not know
    /// what was saved before.
    saved: Option<Drawn>,
    alt_saved: Option<Drawn>,
}

/// What of a terminal's state decides how the next character is drawn,
/// as far as it is followed here: whether no SGR attribute is set,
/// whether G0 and G1 are the charset a terminal starts with, and whether
/// G1 is the one called (SO; SI calls G0 back).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Drawn {
    sgr: bool,
    g0: bool,
    g1: bool,
    so: bool,
}

impl Drawn {
    /// As by a terminal that has just started.
    const START: Drawn = Drawn { sgr: true, g0: true, g1: true, so: false };

    /// After a state was put back that was not seen saved: an attribute
    /// may be set, and G0 may be another set — until the stream says so
    /// (`CSI m` the attributes, `ESC ( B` the set). What is known of G1
    /// and of the calling is kept: programs that end their output with
    /// the usual two say nothing of those, and a scanner that asked for
    /// them too would mark no line after such a place.
    fn not_known(self) -> Drawn {
        Drawn { sgr: false, g0: false, ..self }
    }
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
            csi_cut: false,
            intermediate: 0,
            drawn: Drawn::START,
            saved: None,
            alt_saved: None,
        }
    }

    /// What is written next is drawn as by a terminal that has just
    /// started — as far as this scanner can tell. Where it cannot (a
    /// state was put back that it did not see saved; a sequence was
    /// longer than it holds), it says no.
    fn plain(&self) -> bool {
        self.drawn == Drawn::START
    }

    /// A saved state is put back. One that was not seen saved is not
    /// known: an attribute may be set, and G0 may be another set — until
    /// the stream says so (`CSI m` the attributes, `ESC ( B` the set).
    fn restore(&mut self, saved: Option<Drawn>) {
        self.drawn = saved.unwrap_or(self.drawn.not_known());
    }

    /// The private modes of the `h` / `l` that just ended, in order:
    /// the alt screen, and what it saves and puts back.
    fn private_modes(&mut self, set: bool) {
        if self.csi_cut {
            // Not all of the sequence was kept: it may have saved, or
            // put back, anything.
            self.saved = None;
            self.alt_saved = None;
            self.restore(None);
        }
        let modes: Vec<Vec<u8>> = self.csi_params.split(|&b| b == b';').map(|field| field.iter().copied().take_while(u8::is_ascii_digit).skip_while(|&b| b == b'0').collect()).collect();
        for mode in modes {
            match mode.as_slice() {
                b"47" | b"1047" => {
                    self.alt = set;
                    self.alt_entry_start = set.then_some(self.seq_start);
                }
                b"1049" => {
                    if set && !self.alt {
                        self.alt_saved = Some(self.drawn);
                    } else if !set && self.alt {
                        let saved = self.alt_saved.take();
                        self.restore(saved);
                    }
                    self.alt = set;
                    self.alt_entry_start = set.then_some(self.seq_start);
                }
                b"1048" if set => self.alt_saved = Some(self.drawn),
                b"1048" => self.restore(self.alt_saved),
                _ => {}
            }
        }
    }

    /// The SGR that just ended. No attribute is set after a reset (no
    /// parameter, or zero). A parameter that only takes one away leaves
    /// what is known as it is: zsh writes `CSI 0m CSI 27m CSI 24m`
    /// before its prompt. After any other — or when not all of the
    /// sequence was kept — one may be set.
    fn sgr(&mut self) {
        let mut plain = self.drawn.sgr;
        for field in self.csi_params.split(|&b| b == b';') {
            let zeros = field.iter().take_while(|&&b| b == b'0').count();
            match &field[zeros..] {
                b"" => plain = true,
                b"22" | b"23" | b"24" | b"25" | b"27" | b"28" | b"29" | b"39" | b"49" => {}
                // (What follows may belong to it: the 0 of `38;5;0`.)
                _ => {
                    plain = false;
                    break;
                }
            }
        }
        self.drawn.sgr = plain && !self.csi_cut;
    }

    fn feed(&mut self, b: u8, i: usize) {
        match self.state {
            State::Ground => match b {
                0x1b => {
                    self.state = State::Esc;
                    self.seq_start = i;
                }
                // SO, SI: G1 is called, G0 is called back.
                0x0e => self.drawn.so = true,
                0x0f => self.drawn.so = false,
                _ => {}
            },
            State::Esc => match b {
                b'[' => {
                    self.state = State::Csi;
                    self.csi_prefix = None;
                    self.csi_params.clear();
                    self.csi_cut = false;
                }
                b']' => self.state = State::Osc,
                b'P' | b'X' | b'^' | b'_' => self.state = State::Str,
                0x20..=0x2f => {
                    self.state = State::EscInter;
                    self.intermediate = b;
                }
                0x1b => self.seq_start = i, // stay in esc
                0x18 | 0x1a => self.state = State::Ground,
                // Another control character, a byte of the text: passed over.
                0x00..=0x1f | 0x7f.. => {}
                _ => {
                    match b {
                        b'c' => {
                            // RIS resets all
                            self.alt = false;
                            self.alt_entry_start = None;
                            self.drawn = Drawn::START;
                            self.saved = None;
                            self.alt_saved = None;
                        }
                        b'7' => self.saved = Some(self.drawn),
                        b'8' => self.restore(self.saved),
                        _ => {}
                    }
                    self.state = State::Ground;
                }
            },
            State::EscInter => match b {
                0x20..=0x2f => {
                    // (`ESC ( % 5`: G0 is a set of which nothing is known.)
                    match self.intermediate {
                        b'(' => self.drawn.g0 = false,
                        b')' => self.drawn.g1 = false,
                        _ => {}
                    }
                    self.intermediate = 0;
                }
                0x30..=0x7e => {
                    match self.intermediate {
                        b'(' => self.drawn.g0 = b == b'B',
                        b')' => self.drawn.g1 = b == b'B',
                        _ => {}
                    }
                    self.state = State::Ground;
                }
                0x1b => {
                    self.state = State::Esc;
                    self.seq_start = i;
                }
                0x18 | 0x1a => self.state = State::Ground,
                _ => {}
            },
            State::Osc | State::Str => match b {
                0x07 if self.state == State::Osc => self.state = State::Ground,
                0x18 | 0x1a => self.state = State::Ground,
                // (Of an ST, or of the sequence that cuts the string off.)
                0x1b => {
                    self.state = State::Esc;
                    self.seq_start = i;
                }
                _ => {}
            },
            State::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    // final byte
                    match (b, self.csi_prefix) {
                        (b'h' | b'l', Some(b'?')) => self.private_modes(b == b'h'),
                        (b'm', None) => self.sgr(),
                        (b's', _) => self.saved = Some(self.drawn),
                        (b'u', None) => self.restore(self.saved),
                        _ => {}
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
                    } else {
                        self.csi_cut = true;
                    }
                } else if b == 0x1b {
                    self.state = State::Esc;
                    self.seq_start = i;
                } else if matches!(b, 0x18 | 0x1a) {
                    self.state = State::Ground;
                }
                // intermediate bytes 0x20-0x2f: ignored, stay in csi
            }
        }
    }
}

// A bounded queue can evict the start of a character or escape.
// Follow its head with the same parser as scrollback. Reaching Ground
// establishes framing only, never the terminal's modes or input safety.
pub(crate) mod cut {
    use super::{Scanner, State};
    use crate::image::STRING_MAX;

    #[derive(Clone)]
    pub struct Head {
        scanner: Scanner,
        continuations: u8,
        /// Length of the control string that is open.
        string: usize,
    }
    impl Default for Head {
        fn default() -> Self {
            Self {
                scanner: Scanner::new(),
                continuations: 0,
                string: 0,
            }
        }
    }
    impl Head {
        fn feed(&mut self, b: u8) {
            self.scanner.feed(b, 0);
            // An empty tail offers no next byte to test. Keep enough
            // state to distinguish a complete character from a prefix.
            self.continuations = match b {
                0xc2..=0xdf => 1,
                0xe0..=0xef => 2,
                0xf0..=0xf4 => 3,
                0x80..=0xbf => self.continuations.saturating_sub(1),
                _ => 0,
            };
            // One that goes on longer than an image can be is taken to be
            // over, as where the images are lifted out (FR-80).
            self.string = match self.scanner.state {
                // (With the two bytes that opened it, as there.)
                State::Osc | State::Str => self.string.max(1) + 1,
                _ => 0,
            };
            if self.string >= STRING_MAX {
                self.scanner.state = State::Ground;
                self.string = 0;
            }
        }
        pub fn consume(&mut self, bytes: impl Iterator<Item = u8>) {
            for b in bytes {
                self.feed(b);
            }
        }
        /// A sequence or a character can begin with this byte here.
        pub fn starts(&self, next: u8) -> bool {
            self.scanner.state == State::Ground && next & 0xc0 != 0x80
        }
        /// Nothing is open.
        pub fn complete(&self) -> bool {
            self.scanner.state == State::Ground && self.continuations == 0
        }
        pub fn safe_offset(&self, bytes: impl Iterator<Item = u8>) -> Option<usize> {
            let mut head = self.clone();
            let mut skipped = 0;
            for b in bytes {
                if head.starts(b) {
                    return Some(skipped);
                }
                head.feed(b);
                skipped += 1;
            }
            head.complete().then_some(skipped)
        }
    }
}

/// An open alt screen may be redrawn many times. Keep stream offsets
/// only, so an attach need neither scan the span nor copy discarded frames.
#[derive(Default)]
struct Redraw {
    /// Keep everything through the last persistent state change.
    prefix: Option<usize>,
    /// Absolute cursor position or ED 2 awaiting its counterpart.
    pending: Option<(usize, bool)>,
    /// Last DECTCEM in the disposable part (ConPTY toggles it often).
    visibility: Option<usize>,
    /// A completed redraw. Later output, even a partial CSI, follows it.
    skip: Option<SkippedFrames>,
}

struct SkippedFrames {
    from: usize,
    to: usize,
    visibility: Option<usize>,
}

impl Redraw {
    fn feed(&mut self, st: &mut Scanner, b: u8, i: usize) {
        let before = st.state;
        let entry = st.alt_entry_start;
        st.feed(b, i);
        if st.alt_entry_start != entry {
            *self = Self { prefix: Some(i + 1), ..Self::default() };
            return;
        }
        if !st.alt || st.state != State::Ground {
            return;
        }
        if before == State::Ground && !matches!(b, 0x0e | 0x0f) {
            self.pending = None;
            return;
        }
        let start = st.seq_start;
        let params = st.csi_params.as_slice();
        // Exact length excludes intermediate bytes (e.g. DECSCUSR),
        // embedded controls and parameters truncated by the scanner.
        if before == State::Csi && i - start == 2 + params.len() + usize::from(st.csi_prefix.is_some()) {
            match (st.csi_prefix, b, params) {
                (Some(b'?'), b'h' | b'l', b"25") => {
                    self.visibility = Some(start);
                    return;
                }
                (None, b'J', b"2") | (None, b'H' | b'f', _) if st.plain() => {
                    let clear = b == b'J';
                    if let Some((to, previous)) = self.pending.take() {
                        if previous != clear {
                            if let Some(from) = self.prefix.filter(|&from| from < to) {
                                self.skip = Some(SkippedFrames { from, to, visibility: self.visibility.filter(|&v| v < to) });
                            }
                            return;
                        }
                    }
                    self.pending = Some((start, clear));
                    return;
                }
                // Drawing, motion and erasure have no effect after CUP
                // and ED 2. SGR must be back at default by that point.
                (None, b'A'..=b'I' | b'K'..=b'P' | b'S' | b'T' | b'X' | b'd' | b'f' | b'm', _) => {
                    self.pending = None;
                    if self.prefix.is_some() || !st.plain() {
                        return;
                    }
                }
                _ => {}
            }
        }
        // Modes, margins, saved cursor, OSC, charsets and unknown
        // controls must survive. Start skipping only in plain state.
        self.prefix = st.plain().then_some(i + 1);
        self.pending = None;
        self.visibility = None;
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
    retain_cut_looking(buf, cap).0
}

/// [`retain_cut`], and how many bytes of `buf` it looked at.
fn retain_cut_looking(buf: &[u8], cap: usize) -> (Kept, usize) {
    if buf.len() <= cap {
        return (Kept { offset: 0, held_until: None }, 0);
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
                    let mut looked = buf.len();
                    for (j, &b) in buf.iter().enumerate().skip(i) {
                        st.feed(b, j);
                        if !st.alt {
                            held_until = Some(j + 1);
                            looked = j + 1;
                            break;
                        }
                    }
                    return (Kept { offset: entry, held_until }, looked);
                }
            }
            if st.state == State::Ground && !st.alt && starts_char(b) {
                return (Kept { offset: i, held_until: None }, i);
            }
        }
        st.feed(b, i);
    }
    // No offset was left to look at after the entry (the buffer ends on
    // it, or the cap is zero): an open span is kept from its entry, as in
    // `scrollback_cut_offset`.
    if st.alt {
        if let Some(entry) = st.alt_entry_start {
            return (Kept { offset: entry, held_until: None }, buf.len());
        }
    }
    // (As in `scrollback_cut_offset`: a single unbroken sequence.)
    (Kept { offset: (target..buf.len()).find(|&i| starts_char(buf[i])).unwrap_or(target), held_until: None }, buf.len())
}

/// The tail of `buf` that is kept ([`retain_cut`]).
pub fn retain_scrollback(buf: &[u8], cap: usize) -> &[u8] {
    &buf[retain_cut(buf, cap).offset..]
}

/// A session's history as its output arrives: what is kept of it
/// ([`retain_cut`], BT-003 FR-37), found without reading it again.
///
/// The cut of what is kept depends on where in the stream the parser
/// would be, and finding that out from the bytes alone means reading
/// them from the start. Done on every piece of output, that is the
/// square of a history that cannot be cut — a full-screen program that
/// keeps running is kept from its entry (Issue #124: at 30 MB the product
/// no longer answered). So the parser's state at the END of the history
/// is carried along and fed the new bytes only; inside an open alt-screen
/// span whose entry is at or before the target the cut is that entry, and
/// nothing is read. Every other case is [`retain_cut`] itself, which
/// reads up to the cut it finds — a piece of output's length, for a
/// history of plain lines.
///
/// Bytes cut off the front are not moved out at once (moving the rest
/// down on every piece of output is the same square, with a large
/// `scrollback_bytes`): the history is `buf[start..]`, and the dead front
/// is closed up once it is half as long as what lives.
pub struct History {
    buf: Vec<u8>,
    /// `buf[start..]` is the history.
    start: usize,
    /// How many bytes were ever cut off the front: the offset, in the
    /// stream this history has seen, of its first byte.
    base: usize,
    /// The parser after the history's last byte; its offsets count in
    /// the stream (see `base`).
    end: Scanner,
    redraw: Redraw,
    /// Below this length the cut does not move (a closed span's entry,
    /// [`Kept::held_until`]); 0: not known.
    held_to: usize,
    /// The stream offset just past the exit of the ended alt-screen span
    /// the history begins with, while the cut is held at its entry
    /// (`held_to`); 0: there is none.
    held_end: usize,
    /// How many bytes were looked at to find cuts (not counting the new
    /// bytes, each of which is fed once).
    looked: u64,
    /// The screen a marker kept, as it was last looked for and the cap it
    /// was looked for with ([`kept_screen`]; offsets in the stream).
    /// `None`: not looked for since the last marker.
    kept: Option<(Option<KeptScreen>, usize)>,
    /// What was let go at the front and is not in the store yet: the
    /// bytes just in front of `base`. `None`: nothing is held (there is
    /// no store).
    unsaved: Option<Vec<u8>>,
    /// The stream offset up to which the store has the history.
    saved: usize,
    /// How many bytes were let go for good without having been saved.
    lost: u64,
    /// The places found since they were last taken ([`Mark`]); kept only
    /// while there is a store.
    marks: Vec<Mark>,
    /// The stream offset of the last line's start that was marked.
    marked: usize,
}

/// A place in a session's stream that the store remembers (Issue #140),
/// so that an older part of the history can be read without reading all
/// that came before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub at: u64,
    pub kind: MarkKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MarkKind {
    /// The start of a line on the main screen, with the parser in its
    /// ground state and no attribute set: a reader may begin here as if
    /// nothing had come before.
    Line = 1,
    /// The sequence that entered the alt screen begins here.
    AltIn = 2,
    /// Just past the sequence that left the alt screen.
    AltOut = 3,
    /// Just past a marker that ended the alt screen and kept its last
    /// screen ([`KEEP_SCREEN`]).
    AltKept = 4,
    /// The marks in front of this one and those behind it are not known
    /// to be all there are between them: marks were lost here (a save
    /// that was not written; a writer that began, and does not know how
    /// the one before it ended). Each mark is still true by itself; an
    /// entry in front is not the entry of an exit behind.
    Break = 5,
    /// The terminal's size from here on ([`Mark::size`]): the mark's
    /// number holds the size beside the offset. (A reader that does not
    /// know the kind leaves the record out.)
    Size = 6,
}

/// A size mark's number: the stream offset in its low 40 bits, the
/// columns and the rows in 12 bits each above them.
const SIZE_AT_BITS: u32 = 40;
const SIZE_MOST: u64 = (1 << 12) - 1;

impl Mark {
    /// "From `at` on the terminal is `cols` × `rows`." `None`: the offset
    /// is beyond what such a mark can say (a tebibyte of output).
    pub fn size(at: u64, cols: u16, rows: u16) -> Option<Mark> {
        (at < 1 << SIZE_AT_BITS).then(|| Mark {
            at: at | (u64::from(cols).min(SIZE_MOST) << SIZE_AT_BITS) | (u64::from(rows).min(SIZE_MOST) << (SIZE_AT_BITS + 12)),
            kind: MarkKind::Size,
        })
    }

    /// The stream offset the mark is at.
    pub fn offset(&self) -> u64 {
        if self.kind == MarkKind::Size {
            self.at & ((1 << SIZE_AT_BITS) - 1)
        } else {
            self.at
        }
    }

    /// The size a size mark says (columns, rows).
    pub fn sized(&self) -> Option<(u16, u16)> {
        (self.kind == MarkKind::Size).then(|| (((self.at >> SIZE_AT_BITS) & SIZE_MOST) as u16, ((self.at >> (SIZE_AT_BITS + 12)) & SIZE_MOST) as u16))
    }
}

impl MarkKind {
    pub fn from_u8(b: u8) -> Option<MarkKind> {
        Some(match b {
            1 => MarkKind::Line,
            2 => MarkKind::AltIn,
            3 => MarkKind::AltOut,
            4 => MarkKind::AltKept,
            5 => MarkKind::Break,
            6 => MarkKind::Size,
            _ => return None,
        })
    }
}

/// A line's start is marked when this much came since the last one.
pub const MARK_EVERY: usize = 256 * 1024;

/// A stretch of a session's stream, read piece by piece from a place a
/// reader may begin at, for what an older part of the history is made
/// from ([`crate::split::read_older`]): where the alt screen is entered
/// and left, and where a reader may begin again.
///
/// What it finds is found from the bytes: the marks beside a history say
/// where to begin reading and which spans need not be read, and nothing
/// else.
pub struct Walk {
    st: Scanner,
    at: usize,
    /// How many bytes of the stretch are not inside an alt-screen span.
    main: u64,
    /// A place to begin again is noted once in each stretch of this
    /// many bytes of the stream (counted from the stream's first byte:
    /// which places are noted does not depend on where the walk began).
    every: u64,
    horizon: u64,
    last_line: Option<u64>,
    last_char: Option<u64>,
    seen: std::collections::VecDeque<Seen>,
}

/// What a [`Walk`] saw, with the count of main-screen bytes up to there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub at: u64,
    pub main: u64,
    pub what: SeenWhat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeenWhat {
    /// The sequence that enters the alt screen begins here.
    AltIn,
    /// The alt screen was left just in front of here.
    AltOut,
    /// A line begins here on the main screen with nothing set: a reader
    /// may begin here as if nothing had come before.
    Line,
    /// A character or a sequence begins here on the main screen (an
    /// attribute may be set, and it may be inside a line).
    Char,
}

impl Walk {
    /// From the stream offset `at`, a place a reader may begin at.
    /// `every`: a place to begin again is noted once in so many bytes.
    /// `horizon`: what lies more main-screen bytes back than this is
    /// forgotten.
    pub fn new(at: u64, every: u64, horizon: u64) -> Self {
        Walk { st: Scanner::new(), at: at as usize, main: 0, every, horizon, last_line: None, last_char: None, seen: std::collections::VecDeque::new() }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            let i = self.at;
            let was_alt = self.st.alt;
            let ground = self.st.state == State::Ground;
            let stretch = i as u64 / self.every;
            if !was_alt && ground && starts_char(b) && self.last_char != Some(stretch) {
                self.last_char = Some(stretch);
                self.seen.push_back(Seen { at: i as u64, main: self.main, what: SeenWhat::Char });
            }
            self.st.feed(b, i);
            self.at += 1;
            // (The sequence that leaves the alt screen is the span's.)
            if !self.st.alt && !was_alt {
                self.main += 1;
            }
            if self.st.alt != was_alt {
                let seen = match self.st.alt_entry_start {
                    Some(entry) if self.st.alt => {
                        // (The sequence that entered was counted as it came.)
                        let of = (i + 1 - entry) as u64 - 1;
                        self.main -= of.min(self.main);
                        Seen { at: entry as u64, main: self.main, what: SeenWhat::AltIn }
                    }
                    _ => Seen { at: (i + 1) as u64, main: self.main, what: SeenWhat::AltOut },
                };
                self.seen.push_back(seen);
            } else if b == b'\n' && !self.st.alt && self.st.state == State::Ground && self.st.plain() && self.last_line != Some((i as u64 + 1) / self.every) {
                self.last_line = Some((i as u64 + 1) / self.every);
                self.seen.push_back(Seen { at: (i + 1) as u64, main: self.main, what: SeenWhat::Line });
            }
        }
        while self.seen.front().is_some_and(|seen| self.main - seen.main > self.horizon) {
            self.seen.pop_front();
        }
    }

    /// The stretch goes on at `to`, behind an alt-screen span that is
    /// not read: the walk is inside it (its entry was fed), and `exit`
    /// is the sequence that left it, which ends at `to`.
    ///
    /// Left the way `?1049` leaves it, what was set at its entry is set
    /// again — as if the span had been read. Otherwise what is set is
    /// not known. (What `ESC 7` saved inside the span is not known
    /// either.)
    pub fn leave(&mut self, exit: &[u8], to: u64) {
        let saved = self.st.alt_saved.is_some();
        self.st.state = State::Ground;
        self.st.saved = None;
        self.at = to as usize - exit.len();
        self.feed(exit);
        let put_back = saved && self.st.alt_saved.is_none() && !self.st.alt;
        if self.st.alt || self.at != to as usize {
            // Not the sequence that leaves: the span has ended all the same.
            self.st.alt = false;
            self.st.alt_entry_start = None;
            self.st.state = State::Ground;
            self.at = to as usize;
            self.seen.push_back(Seen { at: to, main: self.main, what: SeenWhat::AltOut });
        }
        if !put_back {
            self.st.drawn = self.st.drawn.not_known();
        }
    }

    /// Inside an alt-screen span.
    pub fn in_alt(&self) -> bool {
        self.st.alt
    }

    /// How many main-screen bytes the stretch has so far.
    pub fn main(&self) -> u64 {
        self.main
    }

    pub fn seen(&self) -> impl Iterator<Item = &Seen> {
        self.seen.iter()
    }
}

/// How much output is held for a save that does not come (a store that
/// cannot be written). Past this it is let go, and that is put on record.
pub const MAX_UNSAVED_BYTES: usize = 256 * 1024 * 1024;

/// What a restore marker (and a reopen marker) carries in front of the
/// sequence that leaves the alt screen: "keep what is on the screen"
/// (BT-003 FR-42). A page that knows it puts the alt screen's rows into
/// its history before it leaves; one that does not reads over it, as over
/// any OSC it does not know.
pub const KEEP_SCREEN: &str = "\x1b]7373;bt;keep-screen\x07";

/// A screen kept by a marker: where in a history its span is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeptScreen {
    /// The sequence that entered the alt screen: `entry..entry_end`.
    pub entry: usize,
    pub entry_end: usize,
    /// From here to `keep` is what is sent of the span.
    pub tail: usize,
    /// Where [`KEEP_SCREEN`] is.
    pub keep: usize,
}

/// The last screen in `buf` that a marker kept: an alt-screen span that
/// ends with [`KEEP_SCREEN`]. `tail` is the earliest offset at or after
/// `keep - cap` where a parser inside the span is in the ground state at
/// the start of an escape sequence (at a character's first byte, when no
/// sequence starts there any more; the span's first such offset when it
/// is shorter than `cap`).
///
/// A page that is sent the entry, the span from `tail` on and what
/// follows draws the program's last frames on the alt screen and is told
/// to keep them. Sending the span whole would do the same exactly — and
/// take a page 0.2 s to 0.3 s for every megabyte of it (Issue #124). What
/// the tail does not paint again stays blank: a program that only writes
/// what changed can leave gaps.
pub fn kept_screen(buf: &[u8], cap: usize) -> Option<KeptScreen> {
    let keep_bytes = KEEP_SCREEN.as_bytes();
    let mut st = Scanner::new();
    let mut found = None;
    for (i, &b) in buf.iter().enumerate() {
        if b == 0x1b && st.state == State::Ground && st.alt && buf[i..].starts_with(keep_bytes) {
            if let Some(entry) = st.alt_entry_start {
                found = Some((entry, i));
            }
        }
        st.feed(b, i);
    }
    let (entry, keep) = found?;
    // The entry is a CSI: it ends at its first final byte.
    let entry_end = (entry + 2..keep).find(|&i| (0x40..=0x7e).contains(&buf[i])).map_or(keep, |i| i + 1);
    let mut finder = KeptTail::new(entry, entry_end, keep, cap);
    finder.feed(&buf[entry..keep]);
    Some(KeptScreen { entry, entry_end, tail: finder.tail(), keep })
}

/// [`kept_screen`]'s `tail`, found in a span that is read piece by
/// piece from its entry (a span on disk may be far larger than memory
/// should hold): the span's bytes are fed in order, and need not be
/// kept.
pub struct KeptTail {
    st: Scanner,
    at: usize,
    target: usize,
    keep: usize,
    tail: Option<usize>,
    done: bool,
}

impl KeptTail {
    /// `entry..entry_end`: the sequence that entered the alt screen;
    /// `keep`: where [`KEEP_SCREEN`] is. Offsets in the same stream.
    pub fn new(entry: usize, entry_end: usize, keep: usize, cap: usize) -> KeptTail {
        KeptTail { st: Scanner::new(), at: entry, target: keep.saturating_sub(cap).max(entry_end), keep, tail: None, done: false }
    }

    /// The next bytes of the span.
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.done || self.at >= self.keep {
                self.done = true;
                return;
            }
            let i = self.at;
            if i >= self.target && self.st.state == State::Ground && starts_char(b) {
                // The start of a sequence, if there is one: a program
                // positions the cursor before it writes, and text from the
                // middle of a line would be drawn where the cursor happens
                // to be.
                if b == 0x1b {
                    self.tail = Some(i);
                    self.done = true;
                    return;
                }
                self.tail.get_or_insert(i);
            }
            self.st.feed(b, i);
            self.at += 1;
        }
    }

    /// Nothing more needs to be fed.
    pub fn done(&self) -> bool {
        self.done || self.at >= self.keep
    }

    pub fn tail(&self) -> usize {
        self.tail.unwrap_or(self.keep)
    }
}

impl Default for History {
    fn default() -> Self {
        History { buf: Vec::new(), start: 0, base: 0, end: Scanner::new(), redraw: Redraw::default(), held_to: 0, held_end: 0, looked: 0, kept: None, unsaved: None, saved: 0, lost: 0, marks: Vec::new(), marked: 0 }
    }
}

impl std::ops::Deref for History {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buf[self.start..]
    }
}

impl History {
    /// A history that was read from the store and had its marker put
    /// after it: the marker leaves the alt screen and ends on a line's
    /// end, so the parser's state after it is the one it starts in —
    /// known without reading `bytes`.
    pub fn ending_on_the_main_screen(bytes: Vec<u8>) -> Self {
        History { buf: bytes, ..History::default() }
    }

    /// A stored history that goes on, whose first byte is at `base` of the
    /// session's stream: what comes next is of the same program, and may be
    /// drawn on the screen that it had open. Reads `bytes`.
    pub fn continued(bytes: &[u8], base: usize, cap: usize) -> Self {
        let mut history = History { base, saved: base, marked: base, ..History::default() };
        history.push(bytes, cap);
        history.marked = base + bytes.len();
        history
    }

    /// A stored history with its marker after it, whose first byte is at
    /// `base` of the session's stream. `span_end`: the history begins
    /// with an alt-screen span that ends that many bytes in — its cut
    /// stays where it is until `cap` bytes follow the span, and the span
    /// is not read to find that out.
    pub fn restored(bytes: Vec<u8>, base: usize, span_end: Option<usize>, cap: usize) -> Self {
        let span_end = span_end.filter(|&end| end <= bytes.len());
        let bytes_len = bytes.len();
        History {
            buf: bytes,
            base,
            saved: base,
            marked: base + bytes_len,
            held_to: span_end.map_or(0, |end| end.saturating_add(cap)),
            held_end: span_end.map_or(0, |end| base + end),
            ..History::default()
        }
    }

    /// Whether what is let go at the front is held until a save took it
    /// (Issue #140: the store keeps the whole history, so nothing may
    /// leave memory unsaved). Off, what was held is dropped.
    pub fn keep_unsaved(&mut self, keep: bool) {
        match (keep, &self.unsaved) {
            (true, None) => self.unsaved = Some(Vec::new()),
            (false, Some(_)) => self.unsaved = None,
            _ => {}
        }
    }

    /// The store has the history up to the stream offset `to`.
    pub fn mark_saved(&mut self, to: usize) {
        self.saved = to;
    }

    /// What was let go and not saved: the bytes just in front of
    /// [`History::base`]. They are the caller's to save now.
    pub fn take_unsaved(&mut self) -> Vec<u8> {
        self.unsaved.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// What is held for the next save: the bytes just in front of
    /// [`History::base`].
    pub fn unsaved_bytes(&self) -> &[u8] {
        self.unsaved.as_deref().unwrap_or_default()
    }

    /// How many bytes are held for the next save.
    pub fn unsaved(&self) -> usize {
        self.unsaved.as_ref().map_or(0, Vec::len)
    }

    /// How many bytes were let go unsaved since this was last asked.
    pub fn take_lost(&mut self) -> u64 {
        std::mem::take(&mut self.lost)
    }

    /// The offset, in the session's stream, of the history's first byte.
    pub fn base(&self) -> usize {
        self.base
    }

    /// The stream offset of the sequence that entered the alt screen the
    /// history ends in, when it ends in one that it holds from its entry.
    pub fn open_alt_entry(&self) -> Option<usize> {
        self.end.alt_entry_start.filter(|&entry| self.end.alt && entry >= self.base)
    }

    /// The stream offset just past the ended alt-screen span the history
    /// begins with, while its cut is held at that span's entry.
    pub fn held_span_end(&self) -> Option<usize> {
        (self.held_end > self.base).then_some(self.held_end)
    }

    /// `data` after the history, which is not cut.
    pub fn append(&mut self, data: &[u8]) {
        let at = self.base + self.len();
        if self.unsaved.is_none() {
            for (i, &b) in data.iter().enumerate() {
                self.redraw.feed(&mut self.end, b, at + i);
            }
        } else {
            for (i, &b) in data.iter().enumerate() {
                let was_alt = self.end.alt;
                self.redraw.feed(&mut self.end, b, at + i);
                if self.end.alt != was_alt {
                    let mark = match self.end.alt_entry_start {
                        Some(entry) if self.end.alt => Mark { at: entry as u64, kind: MarkKind::AltIn },
                        _ => Mark { at: (at + i + 1) as u64, kind: MarkKind::AltOut },
                    };
                    self.marks.push(mark);
                } else if b == b'\n' && at + i + 1 - self.marked >= MARK_EVERY && !self.end.alt && self.end.plain() && self.end.state == State::Ground {
                    self.marked = at + i + 1;
                    self.marks.push(Mark { at: self.marked as u64, kind: MarkKind::Line });
                }
            }
        }
        self.buf.extend_from_slice(data);
    }

    /// The terminal is `cols` × `rows` from the history's end on: a mark
    /// for the store (kept only while there is one), so that the history
    /// can be read as the terminal read it.
    pub fn mark_size(&mut self, cols: u16, rows: u16) {
        if self.unsaved.is_some() {
            self.marks.extend(Mark::size((self.base + self.len()) as u64, cols, rows));
        }
    }

    /// The places found in the output since this was last asked.
    pub fn take_marks(&mut self) -> Vec<Mark> {
        std::mem::take(&mut self.marks)
    }

    /// A restore marker after the history (see
    /// [`History::ending_on_the_main_screen`]).
    pub fn append_marker(&mut self, marker: &[u8]) {
        self.buf.extend_from_slice(marker);
        let after = self.base + self.len();
        if self.unsaved.is_some() && self.end.alt {
            // The marker ends the span the history ended in.
            let keep = KEEP_SCREEN.as_bytes();
            let kept = marker.windows(keep.len()).any(|w| w == keep);
            self.marks.push(Mark { at: after as u64, kind: if kept { MarkKind::AltKept } else { MarkKind::AltOut } });
        }
        self.marked = after;
        self.end = Scanner::new();
        self.redraw = Redraw::default();
        self.kept = None;
    }

    /// `data` after the history, and the history cut to what is kept
    /// under `cap`.
    pub fn push(&mut self, data: &[u8], cap: usize) {
        self.append(data);
        let len = self.len();
        if len <= cap {
            return;
        }
        // Inside a span that is open, entered at or before the target:
        // the cut is its entry ([`retain_cut`] reads up to the target to
        // find the same).
        if let Some(entry) = self.end.alt_entry_start.filter(|&entry| self.end.alt && entry >= self.base) {
            let entry = entry - self.base;
            if entry <= len - cap {
                self.drop_front(entry);
                (self.held_to, self.held_end) = (0, 0);
                return;
            }
        }
        if len >= self.held_to {
            let (kept, looked) = retain_cut_looking(self, cap);
            self.looked += looked as u64;
            self.held_end = kept.held_until.map_or(0, |end| self.base + end);
            self.drop_front(kept.offset);
            self.held_to = kept.held_until.map_or(0, |end| end - kept.offset + cap);
        }
    }

    /// What a page is sent of the history ([`trim_scrollback`], BT-003
    /// FR-41). Inside an open span entered at or before the target that
    /// is the span from its entry, omitting frames superseded by a
    /// complete redraw (Issue #140 A7) — known without rereading it.
    ///
    /// A screen that a marker kept ([`KEEP_SCREEN`]) and that the cut
    /// would leave out is sent as well, as far as a page needs it to draw
    /// that screen: see [`kept_screen`].
    pub fn replay(&mut self, cap: usize) -> Vec<u8> {
        self.replay_from(cap).1
    }

    /// Where in the history the open span begins that a replay is sent whole.
    fn open_span(&self, cap: usize) -> Option<usize> {
        let entry = self.end.alt_entry_start.filter(|&entry| self.end.alt && entry >= self.base)? - self.base;
        (self.len() > cap && entry <= self.len() - cap).then_some(entry)
    }

    /// What is there of a control sequence that has not ended yet.
    pub fn open_sequence(&self) -> &[u8] {
        let begins = self.end.seq_start.checked_sub(self.base).filter(|_| self.end.state != State::Ground);
        begins.and_then(|from| self.get(from..)).unwrap_or_default()
    }

    /// Where the replay leaves frames out, what it holds after them: only
    /// that can be counted back to from its end.
    pub fn after_frames_left_out(&self, cap: usize) -> Option<&[u8]> {
        self.open_span(cap)?;
        self.redraw.skip.as_ref().map(|skip| &self[skip.to - self.base..])
    }

    /// [`History::replay`], and the stream offset of what it begins with:
    /// what lies in front of that offset is what the page was not sent.
    pub fn replay_from(&mut self, cap: usize) -> (usize, Vec<u8>) {
        if let Some(entry) = self.open_span(cap) {
            if let Some(skip) = &self.redraw.skip {
                let mut out = self[entry..skip.from - self.base].to_vec();
                if let Some(v) = skip.visibility {
                    let at = v - self.base;
                    out.extend_from_slice(&self[at..at + b"\x1b[?25h".len()]);
                }
                out.extend_from_slice(&self[skip.to - self.base..]);
                return (self.base + entry, out);
            }
            return (self.base + entry, self[entry..].to_vec());
        }
        let cut = scrollback_cut_offset(self, cap);
        if cut == 0 {
            return (self.base, self.to_vec());
        }
        // (Looked for once: a kept screen comes into a history with a
        // marker only, and that forgets what was found.)
        let base = self.base;
        let kept = match self.kept {
            Some((found, for_cap)) if for_cap == cap => found,
            _ => {
                let found = kept_screen(self, cap).map(|k| KeptScreen { entry: k.entry + base, entry_end: k.entry_end + base, tail: k.tail + base, keep: k.keep + base });
                self.kept = Some((found, cap));
                found
            }
        };
        match kept.filter(|k| k.entry >= base && k.keep - base < cut) {
            Some(k) => {
                let mut out = self[k.entry - base..k.entry_end - base].to_vec();
                out.extend_from_slice(&self[k.tail - base..]);
                (k.entry, out)
            }
            None => (base + cut, self[cut..].to_vec()),
        }
    }

    /// The history, taken out; nothing is left.
    pub fn take(&mut self) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.buf);
        buf.drain(..self.start);
        *self = History::default();
        buf
    }

    /// How many bytes were looked at to find cuts.
    pub fn looked(&self) -> u64 {
        self.looked
    }

    fn drop_front(&mut self, n: usize) {
        if let Some(unsaved) = &mut self.unsaved {
            // Of `base..base + n`, what the store does not have.
            let from = self.saved.max(self.base);
            let upto = self.base + n;
            if from < upto {
                if unsaved.len() + (upto - from) > MAX_UNSAVED_BYTES {
                    self.lost += (unsaved.len() + (upto - from)) as u64;
                    *unsaved = Vec::new();
                    self.saved = upto;
                } else {
                    let at = self.start + (from - self.base);
                    unsaved.extend_from_slice(&self.buf[at..self.start + n]);
                }
            }
        }
        self.start += n;
        self.base += n;
        let live = self.buf.len() - self.start;
        if self.start > 0 && self.start >= live / 2 {
            self.buf.drain(..self.start);
            self.start = 0;
            // (A long span that went: its room is given back.)
            if self.buf.capacity() > 4 * live.max(4096) {
                self.buf.shrink_to(2 * live);
            }
        }
    }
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

    /// The line marks of a history that `stream` was put into.
    /// A size mark holds the offset and the size in one number; a record
    /// of it is nine bytes like every mark's, and a reader that does not
    /// know the kind leaves it out.
    #[test]
    fn a_size_mark_says_where_and_how_large() {
        let mark = Mark::size(123_456_789_012, 135, 35).unwrap();
        assert_eq!((mark.kind, mark.offset(), mark.sized()), (MarkKind::Size, 123_456_789_012, Some((135, 35))));
        assert_eq!(MarkKind::from_u8(mark.kind as u8), Some(MarkKind::Size));
        // The largest that fits; beyond a tebibyte of output there is none.
        let most = Mark::size((1 << 40) - 1, 4095, 4095).unwrap();
        assert_eq!((most.offset(), most.sized()), ((1 << 40) - 1, Some((4095, 4095))));
        assert_eq!(Mark::size(1 << 40, 80, 24), None);
        // A mark of another kind is where its number says, and says no size.
        let line = Mark { at: 77, kind: MarkKind::Line };
        assert_eq!((line.offset(), line.sized()), (77, None));
        // Kept only while there is a store, like every mark.
        let mut history = History::default();
        history.mark_size(80, 24);
        assert!(history.take_marks().is_empty());
        history.keep_unsaved(true);
        history.push(b"0123456789", 256 * 1024);
        history.mark_size(100, 30);
        assert_eq!(history.take_marks(), [Mark::size(10, 100, 30).unwrap()]);
    }

    fn line_marks(stream: &[u8]) -> usize {
        let mut history = History::default();
        history.keep_unsaved(true);
        for piece in stream.chunks(4096) {
            history.push(piece, 256 * 1024);
        }
        history.take_marks().iter().filter(|m| m.kind == MarkKind::Line).count()
    }

    fn bare_lines(bytes: usize) -> Vec<u8> {
        b"a line with nothing set on it\r\n".iter().copied().cycle().take(bytes / 31 * 31).collect()
    }

    /// A line is marked as a place to begin only where nothing is set —
    /// as the page's emulator would have it, which puts attributes back
    /// with the cursor (`ESC 8`, `CSI u`, leaving `?1049`).
    /// Where a reader that begins in the middle of a stream cannot know
    /// what is put back, or what a sequence longer than it holds said,
    /// no line is a place to begin — until the stream says what is set.
    #[test]
    fn a_walk_takes_no_line_where_it_cannot_know_what_is_set() {
        let lines_seen = |stream: &[u8]| {
            let mut walk = Walk::new(0, 16, u64::MAX);
            walk.feed(stream);
            walk.seen().filter(|seen| seen.what == SeenWhat::Line).count()
        };
        assert_eq!(lines_seen(b"a\r\nb\r\n"), 1, "one candidate for every 16 bytes");
        // Put back what was saved before the walk began (it may have
        // been the line-drawing set): `CSI m` settles the attributes
        // only, `ESC ( B` the set.
        assert_eq!(lines_seen(b"\x1b8\x1b[m0123456789abcdef\r\n0123456789abcdef\r\n"), 0);
        assert_eq!(lines_seen(b"\x1b8\x1b[m\x1b(B0123456789abcdef\r\n"), 1);
        assert_eq!(lines_seen(b"\x1b8\x1bc0123456789abcdef\r\n"), 1);
        // A private-mode sequence longer than is held may have saved, or
        // put back, anything.
        let long = [&b"\x1b[?"[..], &[b'0'; 64][..], b";1048h"].concat();
        let stream = [&b"\x1b[?1048h\x1b[31m"[..], &long[..], b"\x1b[m\x1b[?1048l0123456789abcdef\r\n0123456789abcdef\r\n"].concat();
        assert_eq!(lines_seen(&stream), 0);
        let short = b"\x1b[?1048h\x1b[31m\x1b[m\x1b[?1048l0123456789abcdef\r\n";
        assert_eq!(lines_seen(short), 1, "a short one is known: what was saved was plain");
    }

    #[test]
    fn a_line_is_marked_only_where_no_attribute_can_be_set() {
        let lines = bare_lines(1024 * 1024);
        let after = |prefix: &[u8]| line_marks(&[prefix, &lines[..]].concat());
        assert!(after(b"") >= 3);
        assert!(after(b"\x1b[1;32mgreen\x1b[0m\r\n") >= 3);
        assert_eq!(after(b"\x1b[31m"), 0);
        // Taking attributes away leaves plain what is plain (zsh, before
        // its prompt) — and does not make plain what is not known to be.
        assert!(after(b"\x1b[1m\x1b[7m%\x1b[27m\x1b[1m\x1b[0m\r \r\r\x1b[0m\x1b[27m\x1b[24m\x1b[J% ") >= 3);
        assert!(after(b"\x1b[22;23;24;25;27;28;29;39;49m") >= 3);
        assert!(after(b"\x1b[31m\x1b[0;27m") >= 3);
        for set in ["\x1b[31m\x1b[27m", "\x1b[7m\x1b[24m", "\x1b[27;31m", "\x1b[0;1m", "\x1b[38;5;0m", "\x1b[48;5;27m", "\x1b[38;2;0;0;0m", "\x1b[4:0m", "\x1b8\x1b(B\x1b[27m"] {
            assert_eq!(after(set.as_bytes()), 0, "{set:?}");
        }
        // Saved while red, reset, put back: red again.
        assert_eq!(after(b"\x1b[31m\x1b7\x1b[0m\x1b8"), 0);
        assert_eq!(after(b"\x1b[31m\x1b[s\x1b[0m\x1b[u"), 0);
        assert!(after(b"\x1b7\x1b[31m\x1b8") >= 3);
        // (`CSI > u` and its like are the keyboard protocol's.)
        assert!(after(b"\x1b[31m\x1b[s\x1b[0m\x1b[>1u") >= 3);
        // Put back without having been seen saved: not known — neither
        // the attributes (until `CSI m`) nor the set (until `ESC ( B`).
        assert_eq!(after(b"\x1b8"), 0);
        assert_eq!(after(b"\x1b8\x1b[m"), 0);
        assert!(after(b"\x1b8\x1b[m\x1b(B") >= 3);
        // The alt screen of ?1049 saves on the way in and puts back on
        // the way out; ?47 and ?1047 do not; ?1048 is the saving alone.
        assert_eq!(after(b"\x1b[31m\x1b[?1049h\x1b[0mdrawn\x1b[?1049l"), 0);
        assert!(after(b"\x1b[?1049h\x1b[31mdrawn\x1b[?1049l") >= 3);
        assert_eq!(after(b"\x1b[?1047h\x1b[31mdrawn\x1b[?1047l"), 0);
        assert_eq!(after(b"\x1b[31m\x1b[?1048h\x1b[0m\x1b[?1048l"), 0);
        // A reset whose parameters are more than are held is not known
        // to be one.
        let long = [&b"\x1b["[..], &[b'0'; 64][..], &b";31m"[..]].concat();
        assert_eq!(after(&long), 0);
        // The line-drawing charset, until the usual one is back; a reset
        // of the terminal puts everything back.
        assert_eq!(after(b"\x1b(0"), 0);
        assert!(after(b"\x1b(0lqqk\x1b(B") >= 3);
        // (A set named by two characters: nothing is known of it.)
        assert_eq!(after(b"\x1b(%5"), 0);
        assert!(after(b"\x1b(%5\x1b(B") >= 3);
        assert!(after(b"\x1b[31m\x1b(0\x1bc") >= 3);
        // The same for G1 and its calling (SO): a reader that began after
        // them would draw the text of G1 as plain text, or — begun between
        // the two — know nothing of what SO calls.
        assert_eq!(after(b"\x1b)0"), 0);
        assert_eq!(after(b"\x1b)0\x0e"), 0);
        assert_eq!(after(b"\x0e"), 0);
        assert_eq!(after(b"\x1b)0\x0eqqq\x0f"), 0, "G1 is still the other set");
        assert!(after(b"\x1b)0\x0eqqq\x0f\x1b)B") >= 3);
        assert!(after(b"\x0e\x0f") >= 3);
        assert!(after(b"\x1b)0\x0e\x1bc") >= 3);
        // Saved and put back with the rest.
        assert_eq!(after(b"\x0e\x1b7\x0f\x1b8"), 0);
        assert!(after(b"\x1b7\x0e\x1b)0\x1b8") >= 3);
        assert_eq!(after(b"\x0e\x1b[?1049h\x0fdrawn\x1b[?1049l"), 0);
        // (Put back without having been seen saved: what is known of G1
        // and of the calling stays — the usual recovery still marks lines.)
        assert!(after(b"\x1b8\x1b[m\x1b(B") >= 3);
        assert_eq!(after(b"\x0e\x1b8\x1b[m\x1b(B"), 0);
    }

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
        // A history knows the length AT which the cut moves: one byte
        // less is held — and not looked at again —, that length is not.
        let frames = "\x1b[3;9Hworking ".repeat(40);
        let closed = format!("shell$ app\r\n\x1b[?1049h{frames}\x1b[?1049l");
        let mut history = History::default();
        history.push(&b(&format!("{closed}{}", "y".repeat(10))), 64);
        let span = closed.len() - "shell$ app\r\n".len();
        assert_eq!(history.len(), span + 10);
        let looked = history.looked();
        let moves_at = span + 64;
        for _ in 0..(moves_at - 1 - history.len()) {
            history.push(b"y", 64);
        }
        assert_eq!(history.len(), moves_at - 1, "one byte short: nothing is cut");
        assert_eq!(history.looked(), looked, "and nothing was read to know it");
        assert_eq!(retain_cut(&history, 64).offset, 0);
        history.push(b"y", 64);
        assert_eq!(history.len(), 64, "at that length the span goes");
    }

    /// What a full-screen program writes: positioned lines, frame after
    /// frame, never leaving the alt screen.
    fn frames(bytes: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut n = 0;
        while out.len() < bytes {
            n += 1;
            for row in 1..=30 {
                out.extend_from_slice(format!("\x1b[{row};1H\x1b[2K\x1b[36m{n:06}\x1b[0m working on step {row}").as_bytes());
            }
        }
        out
    }

    #[test]
    fn open_redraw_keeps_the_entry_modes_and_latest_frame_without_cutting_storage() {
        let prefix = b"\x1b[?1049h\x1b[?2004h";
        let frames = b"old\x1b[H\x1b[2Jmiddle\x1b[?25l\x1b[31mred\x1b[m";
        let last = b"\x1b[2J\x1b[1;1Hnew\x1b[3";
        let stream = [prefix.as_slice(), frames, last].concat();
        for saving in [false, true] {
            let mut h = History::default();
            h.keep_unsaved(saving);
            h.push(b"before\r\n", 16);
            for b in &stream {
                h.push(&[*b], 16);
            }
            let expected = [prefix.as_slice(), b"\x1b[?25l", last].concat();
            assert_eq!(h.replay_from(16), (8, expected));
            assert_eq!(&*h, &stream);
            assert_eq!(h.replay(stream.len()), stream);
            h.push(b"2mgreen\x1b[?1049l\x1b[?47hsecond screen", 16);
            assert_eq!(h.replay(16), b"\x1b[?47hsecond screen");
        }
    }

    #[test]
    fn open_redraw_requires_a_real_full_clear_and_independent_cursor_and_style() {
        for tail in [
            "\x1b[2J", "\x1b[H\x1b[J", "\x1b[H\x1b[2K", "\x1b[H\x1b[2 J",
            "\x1b[H\x1b[2", "\x1b[Htext\x1b[2J", "\x1b[41m\x1b[H\x1b[2J",
            // (Inside a string they are its letters.)
            "\x1b]0;[H[2J\x07", "\x1bP[H\x07[2J\x1b\\", "\x1b]0;\x1b[H[2J",
        ] {
            let mut h = History::default();
            let bytes = format!("\x1b[?1047hold画面{tail}");
            h.push(bytes.as_bytes(), 8);
            assert_eq!(h.replay(8), bytes.as_bytes(), "{tail:?}");
        }
    }

    /// Issue #348: the frames before a full redraw are left out after
    /// zsh's prompt too, as after one that only resets.
    #[test]
    fn open_redraw_is_found_after_attributes_were_only_taken_away() {
        let replay = |prompt: &str| {
            let mut h = History::default();
            h.push(format!("{prompt}app\r\n\x1b[?1049h\x1b[2J{}\x1b[0m\x1b[H\x1b[2JLAST", "old frame".repeat(100)).as_bytes(), 8);
            String::from_utf8(h.replay(8).to_vec()).unwrap()
        };
        let zsh = replay("\x1b[0m\x1b[27m\x1b[24m\x1b[J% ");
        assert!(!zsh.contains("old frame") && zsh.ends_with("LAST"), "{zsh:?}");
        assert_eq!(zsh, replay("\x1b[0m$ "));
        assert!(replay("\x1b[7m\x1b[24m% ").contains("old frame"));
    }

    /// Issue #124: the product read a full-screen program's whole history
    /// again on every piece of its output.
    #[test]
    fn inside_an_open_alt_screen_span_nothing_is_read_again() {
        let cap = 64 * 1024;
        let mut history = History::default();
        history.push(b"shell$ app\r\n\x1b[?1049h\x1b[H\x1b[2J", cap);
        let output = frames(4 * 1024 * 1024);
        for piece in output.chunks(1900) {
            history.push(piece, cap);
        }
        // Kept from the entry on, as before.
        assert!(history.starts_with(b"\x1b[?1049h") && history.ends_with(&output[output.len() - 100..]), "{} bytes", history.len());
        assert_eq!(history.len(), "\x1b[?1049h\x1b[H\x1b[2J".len() + output.len());
        // Looked at: no more than what the cap holds, once — not 4 MiB a
        // couple of thousand times over.
        assert!(history.looked() <= 2 * cap as u64, "{} bytes were looked at for {} of output", history.looked(), output.len());
    }

    /// Whatever the pieces the output comes in, what is kept is what
    /// [`retain_cut`] keeps of the whole.
    #[test]
    fn a_history_keeps_what_the_cut_of_the_whole_keeps() {
        let cap = 600;
        let mut stream = Vec::new();
        stream.extend_from_slice("shell$ ls\r\nreadme 日本語.txt\r\n".repeat(30).as_bytes());
        stream.extend_from_slice(b"shell$ app\r\n\x1b[?1049h");
        stream.extend_from_slice(&frames(3000));
        stream.extend_from_slice(b"\x1b[?1049l\x1b]0;title\x07shell$ ");
        stream.extend_from_slice("echo \x1b[31mred\x1b[0m 日本語\r\n".repeat(40).as_bytes());
        stream.extend_from_slice(b"\x1b[?1049h");
        stream.extend_from_slice(&frames(2000));
        for piece in [1usize, 7, 64, 1000] {
            let mut history = History::default();
            let mut whole: Vec<u8> = Vec::new();
            for chunk in stream.chunks(piece) {
                history.push(chunk, cap);
                // The product's rule, on everything that was kept so far
                // and the new piece.
                whole.extend_from_slice(chunk);
                let cut = retain_cut(&whole, cap).offset;
                // (A held closed span: the cut of the whole is at its
                // entry too, so cutting every time changes nothing.)
                whole.drain(..cut);
                assert!(&history[..] == &whole[..], "pieces of {piece}: {} kept, {} expected", history.len(), whole.len());
                assert!(history.replay(cap) == trim_scrollback(&whole, cap), "pieces of {piece}: the replay of {} bytes", whole.len());
            }
        }
    }

    #[test]
    fn a_history_closes_up_its_front_without_moving_the_rest_every_time() {
        let cap = 1 << 20;
        let mut history = History::default();
        let line = b"0001234 compiling module::path::item\r\n";
        for _ in 0..(3 * cap / line.len()) {
            history.push(line, cap);
        }
        assert_eq!(history.len(), cap);
        assert!(history.ends_with(line));
        // Found by reading the new bytes' length each time, no more.
        assert!(history.looked() <= 4 * cap as u64, "{} bytes were looked at", history.looked());
        // What was taken out is the history, from its first byte.
        let len = history.len();
        let taken = history.take();
        assert_eq!((taken.len(), history.len()), (len, 0));
        assert!(taken.ends_with(line));
    }

    #[test]
    fn a_marker_after_a_stored_history_ends_on_the_main_screen() {
        // The store's history ends inside the alt screen; the marker
        // leaves it. What the new shell writes is cut as plain output.
        let cap = 64;
        let mut stored = b"\x1b[?1049h".to_vec();
        stored.extend_from_slice(&frames(500));
        let span = stored.len();
        stored.extend_from_slice(b"\x07\x1b\\\x1b[?1049l--- restored ---\r\n");
        let marked = stored.len();
        let mut history = History::ending_on_the_main_screen(stored);
        // (The span's exit is inside the marker: the cap is counted from there.)
        let after_exit = marked - (span + "\x07\x1b\\\x1b[?1049l".len());
        let short = cap - after_exit - 1;
        history.push(&vec![b'y'; short], cap);
        assert_eq!(history.len(), marked + short, "one byte short of the cap after the exit: the closed span is held");
        history.push(b"y", cap);
        assert_eq!(history.len(), cap, "the cap is full after the exit: the span is gone");
    }

    /// What a restore marker is, as far as the cut is concerned: it ends
    /// what a program left unfinished, says "keep the screen", leaves the
    /// alt screen and writes its line.
    fn marker() -> Vec<u8> {
        format!("\x07\x1b\\\x1b[?2026l{KEEP_SCREEN}\x1b[?1049l\x1b[?1;66;1000;1002;1003;1004;1005;1006;1015;2004l\x1b[?25h\x1b7\x1b[r\x1b8\r\n--- session restored ---\r\n").into_bytes()
    }

    /// BT-003 FR-42: a restored history that ends inside a full-screen
    /// program and is longer than the cap is sent as the entry, the last
    /// `cap` bytes of the program's output and the marker — not the
    /// marker alone (Issue #124), and not the whole span.
    #[test]
    fn a_kept_screen_over_the_cap_is_sent_as_its_entry_and_its_tail() {
        let cap = 4096;
        let mut stored = b"\x1b[?1049h\x1b[H\x1b[2J".to_vec();
        stored.extend_from_slice(&frames(40 * 1024));
        let span = stored.len();
        stored.extend_from_slice(&marker());
        let mut history = History::ending_on_the_main_screen(stored.clone());
        let replay = history.replay(cap);
        // The entry first; then a piece of the span that starts where a
        // parser is in the ground state, no longer than the cap; then
        // everything from the marker on.
        assert!(replay.starts_with(b"\x1b[?1049h\x1b["), "{:?}", String::from_utf8_lossy(&replay[..40]));
        let tail = &replay["\x1b[?1049h".len()..];
        assert!(stored.ends_with(tail));
        let of_the_span = tail.len() - marker().len();
        assert!(of_the_span <= cap && of_the_span > cap - 100, "{of_the_span} bytes of a span of {span}");
        assert_eq!(tail[0], 0x1b, "the tail starts at a sequence's start");
        assert!(replay.ends_with(&marker()));
        // The same again (what was found is remembered), and after the
        // new shell has written.
        assert_eq!(history.replay(cap), replay);
        history.push(b"PS> ", cap);
        let mut longer = replay.clone();
        longer.extend_from_slice(b"PS> ");
        assert_eq!(history.replay(cap), longer);
    }

    #[test]
    fn a_kept_screen_under_the_cap_is_sent_with_everything_before_it() {
        let cap = 64 * 1024;
        let mut stored = b"shell$ app\r\n\x1b[?1049h".to_vec();
        stored.extend_from_slice(&frames(3000));
        stored.extend_from_slice(&marker());
        let mut history = History::ending_on_the_main_screen(stored.clone());
        assert_eq!(history.replay(cap), stored);
    }

    #[test]
    fn a_span_the_program_left_itself_is_not_a_kept_screen() {
        // The program quit: its screen went with it, in every terminal.
        // The marker that came later kept the main screen — nothing.
        let cap = 256;
        let mut stored = b"\x1b[?1049h".to_vec();
        stored.extend_from_slice(&frames(3000));
        stored.extend_from_slice(b"\x1b[?1049lshell$ ");
        stored.extend_from_slice(&marker());
        assert_eq!(kept_screen(&stored, cap), None);
        let mut history = History::ending_on_the_main_screen(stored.clone());
        let replay = history.replay(cap);
        assert_eq!(replay, trim_scrollback(&stored, cap));
        assert!(!replay.windows(8).any(|w| w == b"\x1b[?1049h"));
    }

    #[test]
    fn the_kept_screen_is_the_last_one_a_marker_closed() {
        // Restored twice: the second marker found the main screen.
        let cap = 600;
        let mut stored = b"\x1b[?1049h".to_vec();
        stored.extend_from_slice(&frames(3000));
        let keep = stored.len() + "\x07\x1b\\\x1b[?2026l".len();
        stored.extend_from_slice(&marker());
        stored.extend_from_slice(b"PS> dir\r\n");
        stored.extend_from_slice(&marker());
        let kept = kept_screen(&stored, cap).expect("the first marker kept a screen");
        assert_eq!((kept.entry, kept.entry_end, kept.keep), (0, 8, keep));
        assert!(kept.tail >= keep - cap && kept.tail < keep - cap + 100 && stored[kept.tail] == 0x1b, "{kept:?}");
        // A span shorter than the cap is sent from its first byte.
        assert_eq!(kept_screen(&stored, 1 << 20).map(|k| k.tail), Some(8));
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
    fn a_span_that_cuts_a_string_off_is_kept_from_its_own_esc() {
        // (The ESC that ends what was open is the entry's.)
        for open in ["\x1b]0;title", "\x1bPq", "\x1b(", "\x1b[3", "\x1b\x1b"] {
            let full = b(&format!("prompt{open}\x1b[?1049h{}", "\x1b[2;2Hframe".repeat(40)));
            assert_eq!(scrollback_cut_offset(&full, 100), "prompt".len() + open.len(), "{open:?}");
        }
    }

    #[test]
    fn a_string_ends_as_it_does_on_the_page() {
        // (BT-009 FR-54.) Each is 200 bytes, a sequence of `len`, and 100
        // more: a cut that would fall inside the sequence is made behind it.
        for (sequence, open) in [
            ("\x1b]0;ti\x1b[31m", 0),   // an ESC ends an OSC ...
            ("\x1bPq\x1b[31m", 0),      // ... and a DCS
            ("\x1b_x\x1b(B", 0),        // ... and an APC
            ("\x1b]0;ti\x18", 0),      // CAN, SUB end every string
            ("\x1bPq\x1a", 0),
            ("\x1b[3\x18", 0),         // ... and every sequence
            ("\x1b(\x1a", 0),
            ("\x1b\x18", 0),
            ("\x1b%G", 0),             // an intermediate takes one more byte
            ("\x1b(%5", 0),
            ("\x1b\x07c", 0),          // a control inside a sequence ends nothing
            ("\x1b(\x07B", 0),
            ("\x1bPq\x07", 100),       // a BEL ends no DCS: it is open to the end
            ("\x1b_x\x07", 100),
        ] {
            let mut buf = b(&format!("{}{sequence}{}", "a".repeat(200), "b".repeat(100)));
            let len = sequence.len();
            // Behind an open one the cut falls back to where it was asked for.
            let want = if open == 0 { 200 + len } else { 200 + len - 1 };
            assert_eq!(scrollback_cut_offset(&buf, 101), want, "{sequence:?}");
            // And an ST ends whatever is open.
            buf.extend_from_slice(b"\x1b\\end");
            assert_eq!(scrollback_cut_offset(&buf, 3), buf.len() - 3, "{sequence:?}");
        }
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
