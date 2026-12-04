//! OSC 7 working-directory tracking — a port of the tracker in `src/cwd.js`.
//! On Windows this is the only cwd source the Node server has: the cwd stays
//! at the spawn directory unless the shell reports `ESC ] 7 ; file://…`.

const OPEN: &[u8] = b"\x1b]7;";

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// `decodeURIComponent`: `None` for a malformed escape or invalid UTF-8.
pub(crate) fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            // Exactly two hex digits. (`from_str_radix` alone would also
            // take a sign: "%+1" must not decode.)
            let hex = bytes.get(i + 1..i + 3)?;
            let digit = |b: u8| (b as char).to_digit(16);
            out.push((digit(hex[0])? * 16 + digit(hex[1])?) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Parse one OSC 7 payload (`file://host/path`, without the introducer and
/// the terminator). Returns the decoded path, or `None` for anything that is
/// not a local file URL.
pub fn parse_osc7_payload(payload: &str, windows: bool) -> Option<String> {
    let rest = payload.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    if !host.is_empty() && host != "localhost" {
        return None;
    }
    let mut path = percent_decode(&rest[slash..])?;
    let b = path.as_bytes();
    if windows && b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        path.remove(0);
    }
    (!path.is_empty()).then_some(path)
}

/// Stateful tracker: feed it raw PTY output chunks; it returns the new cwd
/// whenever a complete OSC 7 sequence arrives, and buffers a sequence that
/// is split across chunks.
#[derive(Default)]
pub struct Osc7Tracker {
    buf: Vec<u8>,
}

impl Osc7Tracker {
    pub fn feed(&mut self, chunk: &[u8]) -> Option<String> {
        self.buf.extend_from_slice(chunk);
        let mut found = None;
        loop {
            let Some(start) = find(&self.buf, OPEN) else {
                // Keep the longest tail that could be the start of a split
                // introducer (ESC, ESC ], or ESC ] 7). The Node tracker
                // keeps only the first two and so misses a chunk boundary
                // right before the `;`.
                let keep = (1..OPEN.len()).rev().find(|&n| self.buf.ends_with(&OPEN[..n])).unwrap_or(0);
                self.buf.drain(..self.buf.len() - keep);
                break;
            };
            let rest = &self.buf[start + OPEN.len()..];
            let bel = find(rest, b"\x07");
            let st = find(rest, b"\x1b\\");
            let (end, term_len) = match (bel, st) {
                (Some(bel), st) if st.is_none_or(|st| bel < st) => (bel, 1),
                (_, Some(st)) => (st, 2),
                _ => {
                    // Incomplete sequence: wait for more data, but do not
                    // let a runaway buffer grow without bound.
                    self.buf.drain(..start);
                    if self.buf.len() > 8192 {
                        self.buf.clear();
                    }
                    break;
                }
            };
            if let Some(cwd) = std::str::from_utf8(&rest[..end]).ok().and_then(|p| parse_osc7_payload(p, cfg!(windows))) {
                found = Some(cwd);
            }
            self.buf = rest[end + term_len..].to_vec();
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_parsing() {
        assert_eq!(parse_osc7_payload("file:///home/u/dir", false).as_deref(), Some("/home/u/dir"));
        assert_eq!(parse_osc7_payload("file://localhost/tmp/a%20b", false).as_deref(), Some("/tmp/a b"));
        assert_eq!(parse_osc7_payload("file:///C:/Users/me", true).as_deref(), Some("C:/Users/me"));
        assert_eq!(parse_osc7_payload("file:///C:/Users/me", false).as_deref(), Some("/C:/Users/me"));
        assert_eq!(parse_osc7_payload("file://otherhost/tmp", false), None);
        assert_eq!(parse_osc7_payload("http://localhost/tmp", false), None);
        assert_eq!(parse_osc7_payload("file://nohostslash", false), None);
        assert_eq!(parse_osc7_payload("file:///bad%zzescape", false), None);
        // A sign is not a hex digit, and an escape needs both digits.
        assert_eq!(percent_decode("%+1"), None);
        assert_eq!(percent_decode("%-1"), None);
        assert_eq!(percent_decode("%4"), None);
        assert_eq!(percent_decode("%"), None);
        assert_eq!(percent_decode("%4a%4A").as_deref(), Some("JJ"));
        assert_eq!(parse_osc7_payload("file:///%E6%97%A5%E6%9C%AC", false).as_deref(), Some("/日本"));
    }

    #[test]
    fn tracker_finds_sequences_with_either_terminator() {
        let mut t = Osc7Tracker::default();
        assert_eq!(t.feed(b"out\x1b]7;file:///a\x07more").as_deref(), Some("/a"));
        assert_eq!(t.feed(b"\x1b]7;file:///b\x1b\\").as_deref(), Some("/b"));
        assert_eq!(t.feed(b"plain output"), None);
    }

    #[test]
    fn tracker_joins_a_sequence_split_across_chunks() {
        let mut t = Osc7Tracker::default();
        assert_eq!(t.feed(b"x\x1b"), None);
        assert_eq!(t.feed(b"]7;file:///sp"), None);
        assert_eq!(t.feed(b"lit\x07").as_deref(), Some("/split"));
    }

    #[test]
    fn tracker_joins_an_introducer_split_at_any_byte() {
        let seq = b"\x1b]7;file:///any/where\x07";
        for cut in 1..seq.len() {
            let mut t = Osc7Tracker::default();
            assert_eq!(t.feed(b"noise"), None);
            let first = t.feed(&seq[..cut]);
            let second = t.feed(&seq[cut..]);
            assert_eq!(first.or(second).as_deref(), Some("/any/where"), "split at {cut}");
        }
    }

    #[test]
    fn the_last_of_several_sequences_wins() {
        let mut t = Osc7Tracker::default();
        assert_eq!(t.feed(b"\x1b]7;file:///one\x07\x1b]7;file:///two\x07").as_deref(), Some("/two"));
    }

    #[test]
    fn a_runaway_unterminated_sequence_is_dropped() {
        let mut t = Osc7Tracker::default();
        assert_eq!(t.feed(b"\x1b]7;file:///"), None);
        assert_eq!(t.feed(&vec![b'a'; 9000]), None);
        // The stale opener is gone: this terminator closes nothing.
        assert_eq!(t.feed(b"\x07"), None);
    }
}
