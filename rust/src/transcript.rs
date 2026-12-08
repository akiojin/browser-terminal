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
                    let mut prev = '\0';
                    while i < chars.len() {
                        let c2 = chars[i];
                        i += 1;
                        if c2 == '\x07' || (prev == '\x1b' && c2 == '\\') {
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
    pub fn seed(&mut self, replay: &[u8], limit: usize) {
        let mut plain = strip_ansi(&String::from_utf8_lossy(replay));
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
