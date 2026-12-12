//! The plain-text transcript the agent API reads (`/api/transcript`).
//!
//! Each chunk of shell output is stripped of escape sequences and kept
//! with a sequence number (`stripAnsi` and the `transcript` array in
//! `src/server.js`). A client remembers the `seq` it was given and asks
//! for what came after it.

use std::collections::VecDeque;

/// Strip ANSI escape sequences, chunk by chunk, exactly as the Node
/// server's `stripAnsi` does — including its limits: the state does not
/// carry over to the next chunk, so a sequence cut by a chunk boundary
/// leaves its tail in the text.
pub fn strip_ansi(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\x1b' {
            match chars.get(i + 1) {
                Some('[') => {
                    // CSI: consume until a final byte in 0x40..=0x7e
                    i += 2;
                    while i < chars.len() {
                        let code = chars[i] as u32;
                        i += 1;
                        if (0x40..=0x7e).contains(&code) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC: consume until BEL or ESC \
                    i += 2;
                    let from = i;
                    let mut prev = '\0';
                    while i < chars.len() {
                        let c2 = chars[i];
                        i += 1;
                        if c2 == '\x07' || (prev == '\x1b' && c2 == '\\') {
                            // (An image, lifted out of the output, is said
                            // in words: BT-003 FR-80.)
                            let start: String = chars[from..i.min(from + 64)].iter().collect();
                            if let Some(said) = crate::image::said(&start) {
                                out.push_str(&said);
                            }
                            break;
                        }
                        prev = c2;
                    }
                }
                // ESC, the paren, and the charset byte
                Some('(') | Some(')') => i += 3,
                Some(_) => i += 2,
                None => i += 1,
            }
            continue;
        }
        if c == '\n' || c == '\r' || c == '\t' || !c.is_control() {
            out.push(c);
        }
        i += 1;
    }
    out
}

/// Decodes a byte stream to text chunk by chunk. A character split by a
/// chunk boundary is held back until its remaining bytes arrive (node-pty
/// hands the Node server whole characters the same way); invalid bytes
/// become U+FFFD.
#[derive(Debug, Default)]
pub struct Utf8Stream {
    carry: Vec<u8>,
}

impl Utf8Stream {
    pub fn feed(&mut self, data: &[u8]) -> String {
        let joined;
        let mut rest: &[u8] = if self.carry.is_empty() {
            data
        } else {
            self.carry.extend_from_slice(data);
            joined = std::mem::take(&mut self.carry);
            &joined
        };
        let mut out = String::with_capacity(rest.len());
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    out.push_str(text);
                    break;
                }
                Err(e) => {
                    let (valid, after) = rest.split_at(e.valid_up_to());
                    out.push_str(std::str::from_utf8(valid).expect("valid prefix"));
                    match e.error_len() {
                        Some(n) => {
                            out.push('\u{fffd}');
                            rest = &after[n..];
                        }
                        None => {
                            // The start of a character: wait for the rest.
                            self.carry = after.to_vec();
                            break;
                        }
                    }
                }
            }
        }
        out
    }
}

/// What `/api/transcript` answers (field order is the wire order).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct TranscriptView {
    pub session: String,
    pub name: String,
    pub seq: u64,
    pub alive: bool,
    pub text: String,
}

/// One session's transcript: numbered chunks of plain text, the oldest
/// dropped once the total passes its limit.
#[derive(Debug, Default)]
pub struct Transcript {
    entries: VecDeque<(u64, String)>,
    bytes: usize,
    seq: u64,
    decoder: Utf8Stream,
    /// The oldest entry is a restored session's history ([`Self::seed`]).
    seeded: bool,
}

/// The first offset at or after `at` where a character of `text` starts.
fn char_start_from(text: &str, at: usize) -> usize {
    (at..text.len()).find(|&i| text.is_char_boundary(i)).unwrap_or(text.len())
}

/// The end of `replay` that a restored session's text is taken from: all
/// of it up to `limit` (and 64 KiB); of a longer one that much, from the
/// first place in it where a line or a control sequence starts — a
/// sequence cut in two would leave its second half as text. (The text is
/// never longer than the bytes it is taken from: no more than `limit` of
/// it would be kept anyway. Four times as much was read at first, to get
/// nearer to `limit` bytes of text out of output that is mostly
/// sequences: 24 ms for each restored tab of a full-screen program.)
fn seed_tail(replay: &[u8], limit: usize) -> &[u8] {
    let window = limit.max(64 * 1024);
    if replay.len() <= window {
        return replay;
    }
    let from = replay.len() - window;
    let start = (from..replay.len()).find(|&i| replay[i] == 0x1b || replay[i - 1] == b'\n').unwrap_or(from);
    &replay[start..]
}

impl Transcript {
    /// The number of the newest entry (0 while there is none).
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Take in a chunk of shell output. `limit` is the most plain text
    /// kept, in bytes (the Node server keeps about 4x the scrollback cap);
    /// the newest entry is kept whatever its size.
    pub fn feed(&mut self, data: &[u8], limit: usize) {
        let text = self.decoder.feed(data);
        self.push_plain(strip_ansi(&text), limit);
    }

    /// Start from a restored session's replay: one entry holding its text.
    ///
    /// What is kept of a restored session may be far longer than `limit`
    /// (an alt-screen span is kept whole, BT-003 FR-40): the entry holds
    /// the newest `limit` bytes of its text, and later output shortens it
    /// from its start instead of dropping it whole — a restored session
    /// keeps about as much of its recent text as a live one does.
    ///
    /// Of a history that long only the end is read ([`seed_tail`]): its
    /// text is found by taking the control sequences out, and doing that
    /// to all of a full-screen program's output — megabytes of sequences
    /// for a screenful of text — took a start 0.66 s for every 100 MB,
    /// and four times the history's size in memory (Issue #124).
    pub fn seed(&mut self, replay: &[u8], limit: usize) {
        let mut plain = strip_ansi(&String::from_utf8_lossy(seed_tail(replay, limit)));
        if plain.len() > limit {
            plain.drain(..char_start_from(&plain, plain.len() - limit));
        }
        if !plain.is_empty() {
            self.push_plain(plain, usize::MAX);
            self.seeded = true;
        }
    }

    fn push_plain(&mut self, plain: String, limit: usize) {
        if plain.is_empty() {
            return;
        }
        self.seq += 1;
        self.bytes += plain.len();
        self.entries.push_back((self.seq, plain));
        while self.bytes > limit && self.entries.len() > 1 {
            if self.seeded {
                // The restored history is the oldest entry: take the
                // excess off its start (and some more, so that not every
                // chunk of output moves the whole of it).
                let excess = self.bytes - limit;
                let front = &mut self.entries[0].1;
                let cut = char_start_from(front, excess.max(limit / 16).min(front.len()));
                if cut < front.len() {
                    front.drain(..cut);
                    self.bytes -= cut;
                    continue;
                }
                self.seeded = false;
            }
            if let Some((_, old)) = self.entries.pop_front() {
                self.bytes -= old.len();
            }
        }
    }

    /// The text of every entry numbered above `since`, in order.
    pub fn text_since(&self, since: f64) -> String {
        self.entries.iter().filter(|(seq, _)| (*seq as f64) > since).map(|(_, text)| text.as_str()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_what_the_node_server_strips() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m plain"), "red plain");
        assert_eq!(strip_ansi("\x1b]0;title\x07after"), "after");
        assert_eq!(strip_ansi("\x1b]0;title\x1b\\after"), "after");
        assert_eq!(strip_ansi("\x1b(Bx\x1b)0y"), "xy");
        assert_eq!(strip_ansi("\x1b=a\x1b>b"), "ab");
        assert_eq!(strip_ansi("tail\x1b"), "tail");
        // CR, LF and TAB stay; other control characters go.
        assert_eq!(strip_ansi("a\r\n\tb\x07\x08c\u{85}"), "a\r\n\tbc");
        assert_eq!(strip_ansi("日本語 \x1b[1mテスト\x1b[0m"), "日本語 テスト");
        // An unterminated sequence swallows the rest of the chunk.
        assert_eq!(strip_ansi("x\x1b[12;3"), "x");
        assert_eq!(strip_ansi("x\x1b]0;never ends"), "x");
        // An image the server lifted out of the output is said in words.
        assert_eq!(strip_ansi("pic:\x1b]7373;bt;image;1700000000001;640;480;auto;auto;1;0\x07."), "pic:[image 640x480].");
        assert_eq!(strip_ansi("a\x1b]7373;bt;image;3;2;1;auto;auto;1;0\x1b\\b\x1b]7373;bt;image;0;big\x07c"), "a[image 2x1]bc");
    }

    #[test]
    fn a_character_split_across_chunks_is_decoded_whole() {
        let bytes = "日本語".as_bytes();
        let mut stream = Utf8Stream::default();
        assert_eq!(stream.feed(&bytes[..1]), "");
        assert_eq!(stream.feed(&bytes[1..4]), "日");
        assert_eq!(stream.feed(&bytes[4..]), "本語");
        // Invalid bytes become U+FFFD and do not stall the stream.
        assert_eq!(stream.feed(b"a\xffb"), "a\u{fffd}b");
        assert_eq!(stream.feed(b"\xe6"), "");
        assert_eq!(stream.feed(b"x"), "\u{fffd}x");
    }

    #[test]
    fn entries_are_numbered_and_read_from_a_seq() {
        let mut t = Transcript::default();
        assert_eq!((t.seq(), t.text_since(0.0)), (0, String::new()));
        t.feed(b"one\r\n", 1000);
        t.feed(b"\x1b[0m", 1000); // nothing printable: no entry, no number
        t.feed(b"two\r\n", 1000);
        assert_eq!(t.seq(), 2);
        assert_eq!(t.text_since(0.0), "one\r\ntwo\r\n");
        assert_eq!(t.text_since(1.0), "two\r\n");
        assert_eq!(t.text_since(2.0), "");
        assert_eq!(t.text_since(-5.0), "one\r\ntwo\r\n");
    }

    #[test]
    fn the_oldest_entries_go_once_the_limit_is_passed() {
        let mut t = Transcript::default();
        for n in 0..10 {
            t.feed(format!("{n}xxxxxxxxx").as_bytes(), 35);
        }
        // 10 bytes each, at most 35 kept: the last three.
        assert_eq!(t.text_since(0.0), "7xxxxxxxxx8xxxxxxxxx9xxxxxxxxx");
        assert_eq!(t.seq(), 10);
        // One entry larger than the limit is still kept, alone.
        t.feed(&[b'y'; 100], 35);
        assert_eq!(t.text_since(0.0).len(), 100);
    }

    #[test]
    fn a_restored_replay_is_entry_one() {
        let mut t = Transcript::default();
        t.seed(b"old \x1b[33mhistory\x1b[0m\r\n", 1 << 20);
        assert_eq!((t.seq(), t.text_since(0.0)), (1, "old history\r\n".to_string()));
        let mut empty = Transcript::default();
        empty.seed(b"\x1b[0m", 1 << 20);
        assert_eq!(empty.seq(), 0);
    }

    #[test]
    fn a_restored_history_longer_than_the_limit_keeps_its_newest_part() {
        // What is kept of a restored session may be far longer than the
        // transcript's limit (BT-003 FR-40). Entry 1 is its newest part,
        // and the next output shortens it from its start: it does not go
        // as a whole, as an entry of a live session would.
        let mut history = String::new();
        for n in 0..100 {
            history.push_str(&format!("line-{n:03}\r\n"));
        }
        let mut t = Transcript::default();
        t.seed(history.as_bytes(), 200);
        assert_eq!(t.seq(), 1);
        let kept = t.text_since(0.0);
        assert!(kept.len() <= 200 && kept.ends_with("line-099\r\n") && !kept.contains("line-050"), "{kept:?}");

        t.feed(b"new output\r\n", 200);
        assert_eq!(t.seq(), 2);
        let text = t.text_since(0.0);
        assert!(text.len() <= 200, "{} bytes", text.len());
        assert!(text.contains("line-099\r\n") && text.ends_with("new output\r\n"), "the restored history is still there: {text:?}");
        assert_eq!(t.text_since(1.0), "new output\r\n");

        // Enough new output, and nothing of entry 1 is left.
        for _ in 0..20 {
            t.feed(b"new output\r\n", 200);
        }
        assert!(!t.text_since(0.0).contains("line-"));
    }

    /// Issue #124: a full-screen program's history is megabytes of
    /// sequences; the text of a restored session is taken from its end.
    #[test]
    fn of_a_long_restored_history_only_the_end_is_read() {
        let limit = 1024;
        let frame = "\x1b[3;9Hworking \x1b[38;5;196mhard\x1b[0m";
        let mut history = "PS> app\r\n\x1b[?1049h".to_string();
        while history.len() < 2 * 1024 * 1024 {
            history.push_str(frame);
        }
        history.push_str("\x1b[9;1Hthe last frame");
        let tail = seed_tail(history.as_bytes(), limit);
        assert!(tail.len() <= 64 * 1024 && tail.len() > 64 * 1024 - frame.len(), "{} bytes are read", tail.len());
        assert_eq!(tail[0], 0x1b, "from the start of a sequence");
        let mut t = Transcript::default();
        t.seed(history.as_bytes(), limit);
        let text = t.text_since(0.0);
        assert!(text.len() <= limit && text.ends_with("working hardthe last frame"), "{text:?}");
        assert!(text.chars().all(|c| c.is_ascii_lowercase() || c == ' '), "no half of a sequence is in it: {text:?}");

        // Lines: from a line's start. A history that fits is read whole.
        let lines = "line of plain text\r\n".repeat(8192);
        let tail = seed_tail(lines.as_bytes(), limit);
        assert!(tail.len() <= 64 * 1024 && tail.starts_with(b"line of"), "{:?}", String::from_utf8_lossy(&tail[..20]));
        assert_eq!(seed_tail(&lines.as_bytes()[..64 * 1024], limit).len(), 64 * 1024);
        assert_eq!(seed_tail(&lines.as_bytes()[..9000], 4096).len(), 9000);
    }

    #[test]
    fn a_restored_history_is_shortened_at_a_character() {
        let mut t = Transcript::default();
        t.seed("あ".repeat(100).as_bytes(), 100);
        assert_eq!(t.text_since(0.0), "あ".repeat(33));
        t.feed(b"abcd", 100);
        let text = t.text_since(0.0);
        assert!(text.len() <= 100 && text.ends_with("あabcd") && text.starts_with('あ'), "{text:?}");
    }
}
