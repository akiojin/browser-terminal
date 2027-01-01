//! The images a program shows (BT-003 FR-80).
//!
//! A program shows an image with iTerm2's inline image sequence:
//! `ESC ] 1337 ; File = <arguments> : <base64 of an image file> BEL` (or
//! `ST`). Such a sequence is hundreds of kilobytes, and a session's
//! history is a few: kept as it is, one image would push all the text out
//! of it. So the image is lifted out of the output before anything else
//! reads it — the history, the pages, the plain text — and a short
//! reference is left in its place:
//!
//! ```text
//! ESC ] 7373 ; bt ; image ; <id> ; <pixels wide> ; <pixels high> ; <width> ; <height> ; <keep the ratio> ; <stay> BEL
//! ```
//!
//! The image itself is kept here, per session and in memory only, and a
//! page fetches it by its id. What cannot be shown leaves
//! `ESC ] 7373 ; bt ; image ; 0 ; <why> BEL` (`big`, `type`, `data`).

use std::collections::VecDeque;
use std::sync::Arc;

use base64::Engine;

/// The most bytes of one image file.
pub const IMAGE_MAX: usize = 8 * 1024 * 1024;
/// The most bytes of the images kept for one session: the oldest go.
pub const SESSION_IMAGES_MAX: usize = 32 * 1024 * 1024;
/// The most pixels of a side.
const SIDE_MAX: u32 = 16384;
const ARGS_MAX: usize = 1024;
const PREFIX: &[u8] = b"\x1b]1337;File=";
/// The most bytes of a control string that is followed to its end: one
/// that goes on longer is taken to be over (a string that never ends must
/// not hold the output back for ever, where one that is open does).
pub(crate) const STRING_MAX: usize = 16 * 1024 * 1024;
/// One that is no longer than this is given on as a whole.
const STRING_WHOLE: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl Kind {
    pub fn mime(self) -> &'static str {
        match self {
            Kind::Png => "image/png",
            Kind::Jpeg => "image/jpeg",
            Kind::Gif => "image/gif",
            Kind::Webp => "image/webp",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Image {
    pub id: u64,
    pub kind: Kind,
    pub width: u32,
    pub height: u32,
    pub bytes: Arc<Vec<u8>>,
}

impl Image {
    /// One that was lifted out elsewhere, from its bytes.
    pub fn read(id: u64, bytes: Vec<u8>) -> Option<Image> {
        let (kind, width, height) = measure(&bytes)?;
        Some(Image { id, kind, width, height, bytes: Arc::new(bytes) })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum State {
    /// Outside: this many bytes of the opening have been seen.
    #[default]
    Ground,
    Args,
    Data,
    /// `ESC` (or several) inside the sequence: `\` ends it.
    Esc,
    /// Inside another control string: an OSC that is no image, or a DCS,
    /// SOS, PM or APC. It goes through as it is, up to what ends it for a
    /// page (BT-009 FR-54): an ESC, CAN or SUB, of an OSC also a BEL. The
    /// ESC may be an image's: an opening is one wherever it comes. (The
    /// two must agree, or a page would show nothing of an image left in
    /// the output.)
    Osc,
    Str,
}

/// One session's images, and the reader that lifts them out of its output.
#[derive(Debug, Default)]
pub struct Images {
    state: State,
    matched: usize,
    args: Vec<u8>,
    data: Vec<u8>,
    /// More data than an image can be: it is no longer kept.
    over: bool,
    /// The bytes of the control string that is being followed.
    string_len: usize,
    /// The string that the ESC being looked at would end. It goes on when
    /// that ESC is an image's and nothing of the image is left.
    outer: State,
    last_id: u64,
    kept: VecDeque<Image>,
    kept_bytes: usize,
}

/// See [`Images::lift_to`]: so much was read, so much came out of it, and
/// the images up to that number were in it.
#[derive(Clone, Copy)]
pub(crate) struct Cut {
    pub read: usize,
    pub out: usize,
    pub last_id: u64,
}

impl Images {
    /// No control string is open here, and a decoder restarted here lifts
    /// what this one would. This says nothing about the terminal's other
    /// sequences or the UTF-8 decoder's state. (Not seen: a string whose
    /// ESC has a control character or a byte of the text behind it.)
    /// (`lift_to` names other places too: inside a string that it passes on
    /// in parts. Whoever begins there has to know that it is one.)
    pub(crate) fn boundary(&self) -> Option<u64> {
        (self.state == State::Ground && self.matched == 0).then_some(self.last_id)
    }

    pub(crate) fn last_id(&self) -> u64 {
        self.last_id
    }

    /// A session's images, numbered from `after` + 1. (The numbers of
    /// one run of the server must not be those of the run before: the
    /// history that was restored still refers to that run's images, which
    /// are gone, and must not get another image for them.)
    pub fn numbered_after(after: u64) -> Self {
        Images { last_id: after, ..Default::default() }
    }

    /// A session's images, numbered from a number drawn for it: apart
    /// from the numbers of every other run of the server, whatever the
    /// clock says and however many images a run showed. (Between 2^41
    /// and 2^52: a page reads the number without losing any of it.)
    pub fn numbered_apart() -> Self {
        Images::numbered_after(Images::first_apart())
    }

    /// That number.
    pub fn first_apart() -> u64 {
        const FROM: u64 = 1 << 41;
        const TO: u64 = 1 << 52;
        let drawn = uuid::Uuid::new_v4().as_u128() as u64;
        FROM + drawn % (TO - FROM - (1 << 32))
    }

    /// The output with every image sequence that ended in it replaced by
    /// its reference. A sequence that has begun is held back until it
    /// ends (or turns out to be none).
    pub fn lift(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.lift_to(bytes).0
    }

    /// [`Images::lift`], and the last place in `bytes` at which nothing was
    /// waited for: all the output up to there is in what is given.
    pub(crate) fn lift_to(&mut self, bytes: &[u8]) -> (Vec<u8>, Option<Cut>) {
        let mut out = Vec::with_capacity(bytes.len());
        let mut at = 0;
        let mut cut = None;
        while at < bytes.len() {
            // (Outside a sequence, up to the next ESC: as it is.)
            if self.state == State::Ground && self.matched == 0 {
                let next = bytes[at..].iter().position(|&b| b == 0x1b).map_or(bytes.len(), |i| at + i);
                out.extend_from_slice(&bytes[at..next]);
                at = next;
                if at == bytes.len() {
                    break;
                }
            }
            // (Inside another string, up to what may end it: as it is.)
            if matches!(self.state, State::Osc | State::Str) {
                // (No further than the most a string is followed for.)
                let most = at + STRING_MAX.saturating_sub(self.string_len).min(bytes.len() - at);
                let next = bytes[at..most].iter().position(|&b| matches!(b, 0x07 | 0x18 | 0x1a | 0x1b)).map_or(most, |i| at + i);
                out.extend_from_slice(&bytes[at..next]);
                self.string_len += next - at;
                at = next;
                if at == bytes.len() {
                    break;
                }
            }
            if self.holds_nothing() {
                cut = Some(Cut { read: at, out: out.len(), last_id: self.last_id });
            }
            let byte = bytes[at];
            at += 1;
            self.take(byte, &mut out);
        }
        if self.holds_nothing() {
            cut = Some(Cut { read: at, out: out.len(), last_id: self.last_id });
        }
        (out, cut)
    }

    /// (Another string goes through as it comes, but is one thing: a part of
    /// it is of no use. Unless it is so long that waiting for its end costs
    /// more. Not right after an ESC in it: what is put there for a loss would
    /// not end it.)
    fn holds_nothing(&self) -> bool {
        let long = matches!(self.state, State::Osc | State::Str) && self.string_len > STRING_WHOLE;
        self.matched == 0 && (self.state == State::Ground || long)
    }

    fn take(&mut self, byte: u8, out: &mut Vec<u8>) {
        match self.state {
            State::Ground => {
                if byte == PREFIX[self.matched] {
                    self.matched += 1;
                    if self.matched == PREFIX.len() {
                        (self.state, self.matched) = (State::Args, 0);
                    }
                    return;
                }
                // Not the opening after all: what was held back is output.
                out.extend_from_slice(&PREFIX[..self.matched]);
                let held = std::mem::take(&mut self.matched);
                self.outer = State::Ground;
                if held >= 2 {
                    // (`ESC ]` and then something else: another OSC.)
                    (self.state, self.string_len) = (State::Osc, held);
                    self.take(byte, out);
                } else if held == 1 && matches!(byte, b'P' | b'X' | b'^' | b'_') {
                    (self.state, self.string_len) = (State::Str, 2);
                    out.push(byte);
                } else if byte == PREFIX[0] {
                    self.matched = 1;
                } else {
                    out.push(byte);
                }
            }
            State::Osc | State::Str => {
                if self.string_len >= STRING_MAX {
                    self.state = State::Ground;
                    return self.take(byte, out);
                }
                if byte == 0x1b {
                    (self.outer, self.state) = (self.state, State::Ground);
                    return self.take(byte, out);
                }
                out.push(byte);
                self.string_len += 1;
                if matches!(byte, 0x18 | 0x1a) || (byte == 0x07 && self.state == State::Osc) {
                    self.state = State::Ground;
                }
            }
            State::Args => match byte {
                b':' => self.state = State::Data,
                0x07 => self.leave_nothing(), // (ended before any data)
                0x20..=0x7e if self.args.len() < ARGS_MAX => self.args.push(byte),
                _ => self.give_up(byte, out),
            },
            State::Data => match byte {
                0x07 => self.end(out),
                0x1b => self.state = State::Esc,
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'=' => {
                    // (More than an image can be is not kept: it is "big".)
                    if self.data.len() < IMAGE_MAX / 3 * 4 + 8 {
                        self.data.push(byte);
                    } else {
                        self.over = true;
                    }
                }
                _ => self.give_up(byte, out),
            },
            State::Esc => {
                if byte == b'\\' {
                    self.end(out);
                } else if byte != 0x1b {
                    // The ESC began something else: that is read.
                    self.give_up(0x1b, out);
                    self.take(byte, out);
                }
            }
        }
    }

    /// The sequence is none (it does not go on as one): what was taken
    /// for it is dropped, and `byte` is read as output.
    fn give_up(&mut self, byte: u8, out: &mut Vec<u8>) {
        self.leave_nothing();
        self.take(byte, out);
    }

    /// Nothing of the sequence is output, its ESC neither: a string that
    /// was open before it still is, for whoever reads the output.
    fn leave_nothing(&mut self) {
        let (outer, string_len) = (self.outer, self.string_len);
        self.restart();
        (self.state, self.string_len) = (outer, string_len);
    }

    /// The sequence ended: the image is kept and its reference is output.
    fn end(&mut self, out: &mut Vec<u8>) {
        let args = String::from_utf8_lossy(&std::mem::take(&mut self.args)).into_owned();
        let data = std::mem::take(&mut self.data);
        let over = self.over;
        self.leave_nothing();
        let arg = |name: &str| args.split(';').find_map(|pair| pair.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')));
        if arg("inline") != Some("1") {
            return; // a file to download: none is written, and nothing is shown
        }
        self.state = State::Ground; // (what is said of the image begins with an ESC)
        let refused = |why: &str, out: &mut Vec<u8>| out.extend_from_slice(format!("\x1b]7373;bt;image;0;{why}\x07").as_bytes());
        if over {
            return refused("big", out);
        }
        let unpadded = data.iter().rposition(|&b| b != b'=').map_or(0, |i| i + 1);
        let Ok(bytes) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(&data[..unpadded]) else { return refused("data", out) };
        if bytes.is_empty() {
            return refused("data", out);
        }
        if bytes.len() > IMAGE_MAX {
            return refused("big", out);
        }
        let Some((kind, width, height)) = measure(&bytes) else { return refused("type", out) };
        // A size: "auto", cells, pixels or a share of the screen.
        let size = |name: &str| {
            let value = arg(name).unwrap_or("auto");
            let digits = value.strip_suffix("px").or_else(|| value.strip_suffix('%')).unwrap_or(value);
            let ok = !digits.is_empty() && digits.len() <= 5 && digits.bytes().all(|b| b.is_ascii_digit());
            if ok { value.to_string() } else { "auto".to_string() }
        };
        let keep_ratio = if arg("preserveAspectRatio") == Some("0") { 0 } else { 1 };
        let stay = if arg("doNotMoveCursor") == Some("1") { 1 } else { 0 };
        self.last_id += 1;
        let id = self.last_id;
        self.kept_bytes += bytes.len();
        self.kept.push_back(Image { id, kind, width, height, bytes: Arc::new(bytes) });
        while self.kept_bytes > SESSION_IMAGES_MAX {
            let Some(oldest) = self.kept.pop_front() else { break };
            self.kept_bytes -= oldest.bytes.len();
        }
        out.extend_from_slice(format!("\x1b]7373;bt;image;{id};{width};{height};{};{};{keep_ratio};{stay}\x07", size("width"), size("height")).as_bytes());
    }

    /// The shell was started again: a sequence the old one left open is none.
    pub fn restart(&mut self) {
        (self.state, self.matched, self.over, self.string_len, self.outer) = (State::Ground, 0, false, 0, State::Ground);
        self.args.clear();
        self.data = Vec::new();
    }

    pub fn get(&self, id: u64) -> Option<&Image> {
        self.kept.iter().find(|image| image.id == id)
    }
}

/// An image in words, for plain text: `[image 640x480]`. `osc`: what an
/// OSC holds (its start is enough); `None`: it is not the reference of an
/// image that is shown.
pub fn said(osc: &str) -> Option<String> {
    let mut parts = osc.strip_prefix("7373;bt;image;")?.split(';');
    let (id, width, height) = (parts.next()?, parts.next()?, parts.next()?);
    let number = |n: &str| !n.is_empty() && n.len() <= 5 && n.bytes().all(|b| b.is_ascii_digit());
    (id != "0" && number(width) && number(height)).then(|| format!("[image {width}x{height}]"))
}

/// The kind of an image file and its size in pixels, from its first bytes.
pub fn measure(bytes: &[u8]) -> Option<(Kind, u32, u32)> {
    let be16 = |at: usize| bytes.get(at..at + 2).map(|b| u32::from(u16::from_be_bytes([b[0], b[1]])));
    let le16 = |at: usize| bytes.get(at..at + 2).map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])));
    let le24 = |at: usize| bytes.get(at..at + 3).map(|b| u32::from_le_bytes([b[0], b[1], b[2], 0]));
    let found = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let side = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        (Kind::Png, side(16)?, side(20)?)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        (Kind::Gif, le16(6)?, le16(8)?)
    } else if bytes.starts_with(b"\xff\xd8") {
        // The segments, up to the frame header (SOF: C0..CF but the
        // tables C4 and CC and the reserved C8).
        let mut at = 2;
        loop {
            if *bytes.get(at)? != 0xff {
                return None;
            }
            let marker = *bytes.get(at + 1)?;
            match marker {
                0xff => at += 1, // a fill byte
                0x01 | 0xd0..=0xd9 => at += 2,
                0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => break (Kind::Jpeg, be16(at + 7)?, be16(at + 5)?),
                _ => at += 2 + be16(at + 2)? as usize,
            }
        }
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        match bytes.get(12..16)? {
            b"VP8 " if bytes.get(23..26) == Some(b"\x9d\x01\x2a") => (Kind::Webp, le16(26)? & 0x3fff, le16(28)? & 0x3fff),
            b"VP8L" if bytes.get(20) == Some(&0x2f) => {
                let bits = bytes.get(21..25).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))?;
                (Kind::Webp, (bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
            }
            b"VP8X" => (Kind::Webp, le24(24)? + 1, le24(27)? + 1),
            _ => return None,
        }
    } else {
        return None;
    };
    ((1..=SIDE_MAX).contains(&found.1) && (1..=SIDE_MAX).contains(&found.2)).then_some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn png(width: u32, height: u32, extra: usize) -> Vec<u8> {
        let mut file = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        file.extend(width.to_be_bytes());
        file.extend(height.to_be_bytes());
        file.extend([8, 6, 0, 0, 0]);
        file.extend(std::iter::repeat_n(0xa5u8, extra));
        file
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn sequence(args: &str, file: &[u8], end: &str) -> Vec<u8> {
        format!("\x1b]1337;File={args}:{}{end}", b64(file)).into_bytes()
    }

    /// The whole of what comes out when `stream` goes in in pieces of `step`.
    fn lifted(images: &mut Images, stream: &[u8], step: usize) -> String {
        let mut out = Vec::new();
        for piece in stream.chunks(step) {
            out.extend(images.lift(piece));
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn an_image_is_lifted_out_and_a_reference_is_left_whatever_the_pieces() {
        let file = png(640, 480, 3000);
        let mut stream = b"before ".to_vec();
        stream.extend(sequence("inline=1;size=3033;name=cGxvdC5wbmc=", &file, "\x07"));
        stream.extend(b" between ");
        stream.extend(sequence("width=40;height=50%;preserveAspectRatio=0;inline=1;doNotMoveCursor=1", &png(2, 3, 0), "\x1b\\"));
        stream.extend(b" after");
        for step in [1, 2, 7, 1000, 1 << 20] {
            let mut images = Images::default();
            assert_eq!(
                lifted(&mut images, &stream, step),
                "before \x1b]7373;bt;image;1;640;480;auto;auto;1;0\x07 between \x1b]7373;bt;image;2;2;3;40;50%;0;1\x07 after",
                "pieces of {step}"
            );
            let first = images.get(1).unwrap();
            assert_eq!((first.kind, first.width, first.height, first.bytes.as_slice() == file.as_slice()), (Kind::Png, 640, 480, true));
            assert_eq!(images.get(2).unwrap().bytes.len(), png(2, 3, 0).len());
            assert!(images.get(3).is_none());
        }
        // (Numbered from where it is told to.)
        let mut later = Images::numbered_after(1_700_000_000_000);
        assert_eq!(lifted(&mut later, &sequence("inline=1", &png(1, 1, 0), "\x07"), 4096), "\x1b]7373;bt;image;1700000000001;1;1;auto;auto;1;0\x07");
        assert!(later.get(1_700_000_000_001).is_some());
    }

    #[test]
    fn an_image_ends_the_string_that_was_open_before_it() {
        // Its ESC does, on a page as here (BT-009 FR-54): the reference
        // is one there, whatever kind of string it was and whether it was
        // ended. (tmux's wrapping doubles the ESC.)
        let image = String::from_utf8(sequence("inline=1", &png(640, 480, 0), "\x07")).unwrap();
        for before in [
            "\x1bPq", "\x1bX", "\x1b^", "\x1b_", "\x1b]0;title", "\x1b]8;;http://x", "\x1bPtmux;\x1b", "\x1b[3", "\x1b(", "\x1bPq\x1b\x1b\\",
            "\x1bPq#0\x1b\\", "\x1b]0;title\x07", "\x1b]0;title\x1b\\", "\x1bPq\x07", "\x1b_x\x07", "\x1bPq\x18",
        ] {
            for step in [1, 3, 4096] {
                let mut images = Images::default();
                let out = lifted(&mut images, format!("{before}{image}visible\x1b\\after").as_bytes(), step);
                assert_eq!(out, format!("{before}\x1b]7373;bt;image;1;640;480;auto;auto;1;0\x07visible\x1b\\after"), "{before:?} in pieces of {step}");
            }
        }
    }

    #[test]
    fn it_is_known_where_no_string_is_open() {
        for (stream, closed) in [
            ("text", true), ("\x1b]52;c;QUJD", false), ("\x1b]52;c;QUJD\x07", true), ("\x1b]0;t\x1b\\", true), ("\x1b]0;t\x18", true),
            ("\x1bPq", false), ("\x1bPq\x07", false), ("\x1bPq\x1a", true), ("\x1b_x\x1b\\", true), ("\x1b_x\x1b[1m", true), ("\x1b]0;t\x1b", false),
            // An image that leaves nothing behind leaves the string open; a reference ends it.
            ("\x1bPq\x1b]1337;File=:QUJD\x07", false), ("\x1b]0;a\x1b]1337;File=name=x:QUJD\x07", false), ("\x1b_x\x1b]1337;File=a\x07", false),
            ("\x1bPq\x1b]1337;File=inline=1:QU\nJD", false), ("\x1bPq\x1b]1337;File=inline=1:QU\x18", true), ("\x1bPq\x1b]1337;File=inline=1:QUJD\x07", true),
            ("\x1bPq\x1b]1337;File=:QUJD\x07\x1b\\", true), ("\x1bPq\x1b\x1b]1337;File=:QUJD\x07", true),
        ] {
            for step in [1, 3, 4096] {
                let mut images = Images::default();
                lifted(&mut images, stream.as_bytes(), step);
                assert_eq!(images.boundary().is_some(), closed, "{stream:?} in pieces of {step}");
            }
        }
        // One that does not end is over at its most, whatever the pieces.
        for step in [1 << 20, usize::MAX] {
            let mut stream = b"\x1bPq".to_vec();
            stream.resize(STRING_MAX + 1, b'x');
            let mut images = Images::default();
            for piece in stream.chunks(step.min(stream.len())) {
                images.lift(piece);
            }
            assert!(images.boundary().is_some(), "in pieces of {step}");
        }
    }

    #[test]
    fn the_numbers_of_one_run_are_apart_from_those_of_any_other() {
        // (PR #220, review.) Not from the clock — it can be set back, and
        // more images than milliseconds can be shown: from a number drawn
        // for the session each time the server makes it.
        let (mut a, mut b) = (Images::numbered_apart(), Images::numbered_apart());
        let stream = sequence("inline=1", &png(640, 480, 0), "\x07");
        let number = |images: &mut Images| -> u64 {
            let out = lifted(images, &stream, 4096);
            out.strip_prefix("\x1b]7373;bt;image;").and_then(|rest| rest.split(';').next()).unwrap().parse().unwrap()
        };
        let (first, other) = (number(&mut a), number(&mut b));
        assert_eq!(number(&mut a), first + 1);
        // (What a page reads as a number without losing any of it: below 2^53.)
        for n in [first, other] {
            assert!((1u64 << 41..1u64 << 52).contains(&n), "{n}");
        }
        assert!(first.abs_diff(other) > 1_000_000, "two sessions were numbered next to each other: {first}, {other}");
    }

    #[test]
    fn what_is_not_an_image_sequence_goes_through_as_it_is() {
        for stream in [
            "plain text \x1b[31mred\x1b[m \x1b]0;title\x07 \x1b]1337;SetMark\x07 \x1b]1337;CurrentDir=/x\x07 \x1b]133;A\x07",
            "\x1b]1337;Fil\x1b]1337;File.",
            "\x1b\x1b]\x1b]1\x1b]13\x1b]1337;\x1b]1337;F x",
            "日本語 \u{1f680}",
        ] {
            for step in [1, 3, 4096] {
                assert_eq!(lifted(&mut Images::default(), stream.as_bytes(), step), stream, "{stream:?} in pieces of {step}");
            }
        }
        // (An opening that the output ends in is held back: it may go on.)
        let mut images = Images::default();
        assert_eq!(lifted(&mut images, b"a\x1b]1337;Fi", 4096), "a");
        assert_eq!(lifted(&mut images, b"x", 4096), "\x1b]1337;Fix");
    }

    #[test]
    fn what_cannot_be_shown_leaves_the_reason_and_what_is_not_inline_leaves_nothing() {
        let mut images = Images::default();
        // Not an image file of a kind that is shown (an SVG is none).
        assert_eq!(lifted(&mut images, &sequence("inline=1", b"<svg xmlns='http://www.w3.org/2000/svg'/>", "\x07"), 5), "\x1b]7373;bt;image;0;type\x07");
        // Not base64 that can be read; no data at all.
        assert_eq!(lifted(&mut images, b"\x1b]1337;File=inline=1:Q\x07", 5), "\x1b]7373;bt;image;0;data\x07");
        assert_eq!(lifted(&mut images, b"\x1b]1337;File=inline=1:\x07.", 5), "\x1b]7373;bt;image;0;data\x07.");
        // A side of no pixels, or of too many.
        assert_eq!(lifted(&mut images, &sequence("inline=1", &png(0, 5, 0), "\x07"), 4096), "\x1b]7373;bt;image;0;type\x07");
        assert_eq!(lifted(&mut images, &sequence("inline=1", &png(5, 16385, 0), "\x07"), 4096), "\x1b]7373;bt;image;0;type\x07");
        // A file to download (not inline): nothing is kept, nothing is said.
        assert_eq!(lifted(&mut images, &sequence("name=eA==", &png(1, 1, 0), "\x07"), 4096), "");
        assert_eq!(lifted(&mut images, &sequence("inline=0", &png(1, 1, 0), "\x07"), 4096), "");
        // Too big: it is not kept in part.
        let big = sequence("inline=1", &png(10, 10, IMAGE_MAX), "\x07");
        assert_eq!(lifted(&mut images, &big, 65536), "\x1b]7373;bt;image;0;big\x07");
        assert!(images.get(1).is_none() && images.kept_bytes == 0);
        // The next one is shown, and is the first.
        assert_eq!(lifted(&mut images, &sequence("inline=1", &png(1, 1, 0), "\x07"), 4096), "\x1b]7373;bt;image;1;1;1;auto;auto;1;0\x07");
        // Sizes that are not sizes are "auto".
        assert_eq!(
            lifted(&mut images, &sequence("inline=1;width=wide;height=12345678px;preserveAspectRatio=x;doNotMoveCursor=2", &png(1, 1, 0), "\x07"), 4096),
            "\x1b]7373;bt;image;2;1;1;auto;auto;1;0\x07"
        );
        assert_eq!(
            lifted(&mut images, &sequence("height=7;width=300px;inline=1", &png(1, 1, 0), "\x07"), 4096),
            "\x1b]7373;bt;image;3;1;1;300px;7;1;0\x07"
        );
    }

    #[test]
    fn a_sequence_that_does_not_end_does_not_hold_the_output_back() {
        // What is not base64 ends it: the image is none, and what came is read as output.
        let mut images = Images::default();
        assert_eq!(lifted(&mut images, b"\x1b]1337;File=inline=1:QUJDRA", 3), "");
        assert_eq!(lifted(&mut images, b"\r\nPS C:\\> ", 3), "\r\nPS C:\\> ");
        // An ESC that is not the end of it: the sequence it begins is read.
        assert_eq!(lifted(&mut images, b"\x1b]1337;File=inline=1:QUJD\x1b[31mred", 4), "\x1b[31mred");
        assert_eq!(lifted(&mut images, b"\x1b]1337;File=inline=1:QUJD\x1b]0;t\x07", 4), "\x1b]0;t\x07");
        // (Of an ESC that is doubled the last one counts: BT-009 FR-54.)
        assert_eq!(lifted(&mut images, b"\x1b]1337;File=inline=1:Q\x1b\x1b\\.", 1), "\x1b]7373;bt;image;0;data\x07.");
        assert_eq!(lifted(&mut images, b"\x1b]1337;File=inline=1:QUJD\x1b\x1b[31mred", 1), "\x1b[31mred");
        // In the arguments: a control character, or more than they can be.
        assert_eq!(lifted(&mut images, b"\x1b]1337;File=inline=1\x07next", 4), "next");
        assert_eq!(lifted(&mut images, b"\x1b]1337;File=inline=1\nnext", 4), "\nnext");
        let long = format!("\x1b]1337;File={}:QUJD\x07.", "a".repeat(ARGS_MAX + 1));
        assert_eq!(lifted(&mut images, long.as_bytes(), 100), "a:QUJD\x07.", "(what had been taken for arguments is dropped)");
        // After a restart of the shell the open one is forgotten.
        assert_eq!(lifted(&mut images, b"\x1b]1337;File=inline=1:QUJD", 4), "");
        images.restart();
        assert_eq!(lifted(&mut images, b"QUJD\x07ok", 4), "QUJD\x07ok");
        assert!(images.get(1).is_none());
    }

    #[test]
    fn the_oldest_images_go_when_a_session_has_more_than_it_may_keep() {
        let mut images = Images::default();
        let each = 7 * 1024 * 1024; // (four of them are kept, five are too many)
        for n in 1..=6u64 {
            let out = lifted(&mut images, &sequence("inline=1", &png(n as u32, 1, each - png(1, 1, 0).len()), "\x07"), 1 << 20);
            assert_eq!(out, format!("\x1b]7373;bt;image;{n};{n};1;auto;auto;1;0\x07"));
        }
        assert!(images.get(1).is_none() && images.get(2).is_none(), "the oldest are gone");
        assert!((3..=6).all(|n| images.get(n).is_some()));
        assert!(images.kept_bytes <= SESSION_IMAGES_MAX);
    }

    #[test]
    fn the_kind_and_the_pixels_of_an_image_file_are_read_from_its_start() {
        assert_eq!(measure(&png(640, 480, 0)), Some((Kind::Png, 640, 480)));
        assert_eq!(measure(b"GIF89a\x40\x01\xf0\x00\x00\x00\x00"), Some((Kind::Gif, 320, 240)));
        assert_eq!(measure(b"GIF87a\x01\x00\x01\x00"), Some((Kind::Gif, 1, 1)));
        // JPEG: the frame header comes after other segments (and fill bytes).
        let mut jpeg = b"\xff\xd8\xff\xe0\x00\x10JFIF\0\x01\x01\0\0\x01\0\x01\0\0".to_vec();
        jpeg.extend(b"\xff\xdb\x00\x04\x00\x00\xff\xff\xc2\x00\x11\x08\x01\xe0\x02\x80\x03\x01\x22\x00\x02\x11\x01\x03\x11\x01");
        assert_eq!(measure(&jpeg), Some((Kind::Jpeg, 640, 480)));
        assert_eq!(measure(b"\xff\xd8\xff\xc4\x00\x04\x00\x00\xff\xc0\x00\x0b\x08\x00\x02\x00\x03\x01\x01\x11\x00"), Some((Kind::Jpeg, 3, 2)), "a table (C4) is no frame");
        assert_eq!(measure(b"\xff\xd8\xff\xe0\x00\x10JFIF"), None, "cut off before its frame");
        // WebP: lossy, lossless, extended.
        assert_eq!(measure(b"RIFF\x24\0\0\0WEBPVP8 \x18\0\0\0\x30\x01\x00\x9d\x01\x2a\x80\x02\xe0\x01"), Some((Kind::Webp, 640, 480)));
        assert_eq!(measure(b"RIFF\x24\0\0\0WEBPVP8L\x18\0\0\0\x2f\x7f\xc2\x77\x00"), Some((Kind::Webp, 640, 480)));
        assert_eq!(measure(b"RIFF\x24\0\0\0WEBPVP8X\x0a\0\0\0\x10\0\0\0\x7f\x02\x00\xdf\x01\x00"), Some((Kind::Webp, 640, 480)));
        // Not one of them.
        for file in [&b""[..], b"\x89PNG", b"BM\x36\0\0\0", b"<svg/>", b"RIFF\x24\0\0\0WAVEfmt ", b"GIF89a\x01"] {
            assert_eq!(measure(file), None, "{file:?}");
        }
    }
}
