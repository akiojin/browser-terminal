//! What a past session ends with, as a few lines of text: the preview a
//! list of past sessions shows under each name (`GET
//! /past-sessions/<id>/preview`; Issue #161, BT-003 FR-58).
//!
//! The text is made as a download of a history makes it ([`crate::plain`],
//! BT-003 FR-55): the output is read onto a screen of the size the
//! terminal had, so a screen that was drawn again adds no line. What a
//! full-screen program drew is not in it: of a session that was closed
//! inside one, the preview is what the main screen held before it.
//!
//! Only the end of the history is looked at: what memory held when the
//! tab was closed (what a reopen replays). Where that is in a file, at
//! most [`READ_MOST`] bytes of it are read — never the whole history
//! file, however long it is.

use crate::plain::PlainHistory;
use crate::scrollback::retain_cut;
use crate::store::PastRecord;
use std::io;
use std::sync::Arc;

/// A preview has at most this many lines: the last ones that are not blank.
pub const LINES: usize = 6;
/// A line of a preview has at most this many characters (the last of
/// them `…`, where the line was longer).
pub const LINE_CHARS: usize = 200;
/// At most this much of a history file is read for a preview.
pub const READ_MOST: u64 = 1024 * 1024;
/// This much of what was read is made into text at a time: the end
/// first, and what lies in front of it only if the end shows nothing.
const TEXT_BYTES: usize = 64 * 1024;
/// How many times a part is made into text before the preview is empty.
const LOOKS: usize = 4;
/// The size a history is read at where none is known.
const SIZE_UNKNOWN: (u16, u16) = (80, 24);

/// The sizes a terminal had, each with the stream offset it holds from.
pub type Sizes = Vec<(u64, (u16, u16))>;

/// What a preview is made of.
#[derive(Debug, Clone)]
pub struct Source {
    pub record: Arc<PastRecord>,
    /// Of a session whose tab was closed in this run: the stream offset
    /// of the first byte of `record.scrollback`, and the sizes its
    /// terminal had. (Of the others the store's marks say the sizes.)
    pub known: Option<(u64, Sizes)>,
    /// Where the history files are (`None`: there is no store).
    pub history: Option<std::path::PathBuf>,
}

/// The end of a history, as it was read.
#[derive(Debug, PartialEq)]
pub struct Tail<'a> {
    /// The stream offset of the first byte.
    pub at: u64,
    pub bytes: std::borrow::Cow<'a, [u8]>,
    pub sizes: Sizes,
}

/// The end of the history of a past session, read from where it is. Of
/// a session that was closed inside a full-screen program, it ends where
/// that program began.
pub fn tail(source: &Source) -> io::Result<Tail<'_>> {
    let record = &source.record;
    let nothing = |at: u64| Tail { at, bytes: Vec::new().into(), sizes: Vec::new() };
    match &record.on_disk {
        Some(on_disk) => match on_disk.alt_entry {
            // Closed inside a full-screen program: what was in front of
            // it — also in front of what memory held: the file has it.
            Some(entry) => Ok(from_file(&on_disk.file, on_disk.from, Some(entry), on_disk.start)?.unwrap_or_else(|| nothing(entry))),
            None => {
                // (It begins with a full-screen program that ended: a
                // reader may begin behind that.)
                let begin = on_disk.held_end.filter(|&end| end >= on_disk.start).unwrap_or(on_disk.start);
                match from_file(&on_disk.file, begin, None, begin)? {
                    Some(tail) => Ok(tail),
                    // All that was read is a full-screen program's, which
                    // nothing said: what was in front of it, as above.
                    None => Ok(from_file(&on_disk.file, on_disk.from, Some(begin), begin)?.unwrap_or_else(|| nothing(begin))),
                }
            }
        },
        None => {
            // In memory: all of it is at hand, and it begins where a
            // reader may begin.
            let (first, mut sizes) = source.known.clone().unwrap_or_default();
            let all = &record.scrollback[..];
            let entry = record.closed.as_ref().and_then(|closed| closed.last.alt_entry);
            let to = entry.and_then(|entry| usize::try_from(entry.checked_sub(first)?).ok()).filter(|&to| to <= all.len()).unwrap_or(all.len());
            // Closed inside a full-screen program that drew for long:
            // memory let go of what the program was started from. The
            // tab's file has it, once the close is saved.
            if let (Some(entry), Some(closed), Some(history)) = (entry, &record.closed, &source.history) {
                if to < TEXT_BYTES {
                    let file = crate::split::past_file(history, &record.id);
                    if let Ok(Some(mut tail)) = from_file(&file, closed.disk_from, Some(entry), first) {
                        if tail.at + tail.bytes.len() as u64 == entry && tail.bytes.len() > to {
                            tail.sizes.append(&mut sizes);
                            tail.sizes.sort_by_key(|&(at, _)| at);
                            return Ok(tail);
                        }
                    }
                }
            }
            Ok(Tail { at: first, bytes: all[..to].into(), sizes })
        }
    }
}

/// The sequences that enter the alt screen, and those that leave it.
const ALT_IN: [&[u8]; 3] = [b"\x1b[?1049h", b"\x1b[?1047h", b"\x1b[?47h"];
const ALT_OUT: [&[u8]; 3] = [b"\x1b[?1049l", b"\x1b[?1047l", b"\x1b[?47l"];

/// The end of `floor..end` of the stream, from the history file `file`
/// (`end`: `None` is the file's end), with the sizes its marks say: no
/// more than [`READ_MOST`] of it. `kept`: where what memory kept of the
/// history begins — a place a reader may begin at.
///
/// Where the limit cuts it, the state of the stream there is not known,
/// and what is read says it: behind the end of a full-screen program, if
/// one ends in it before another begins; otherwise behind a line's end.
/// `None`: it was cut inside a full-screen program that drew all of it
/// (what memory kept begins with that program, and it does not end).
fn from_file(file: &std::path::Path, floor: u64, end: Option<u64>, kept: u64) -> io::Result<Option<Tail<'static>>> {
    let (at, mut bytes) = crate::split::read_past_end(file, floor, end, READ_MOST)?;
    let mut skip = 0;
    if at > floor && at != kept {
        // (The first sequence that leaves the alt screen, or enters it.)
        let first = bytes.iter().enumerate().filter(|&(_, &b)| b == 0x1b).find_map(|(i, _)| {
            let leaves = ALT_OUT.iter().find(|seq| bytes[i..].starts_with(seq)).map(|seq| (true, i + seq.len()));
            leaves.or_else(|| ALT_IN.iter().any(|seq| bytes[i..].starts_with(seq)).then_some((false, i)))
        });
        skip = match first {
            Some((true, behind)) => behind,
            // (What memory keeps beyond its cap begins with the program
            // that it cannot cut: BT-003 FR-37.)
            None if at > kept && {
                let (_, head) = crate::split::read_past_end(file, kept, Some(kept + 16), 16)?;
                ALT_IN.iter().any(|seq| head.starts_with(seq))
            } =>
            {
                return Ok(None)
            }
            _ => bytes.iter().position(|&b| b == b'\n').map_or(0, |line_end| line_end + 1),
        };
    }
    bytes.drain(..skip);
    Ok(Some(Tail { at: at + skip as u64, bytes: bytes.into(), sizes: crate::split::read_past_sizes(file) }))
}

/// The last lines of `text` that are not blank, as a preview shows them.
fn pick(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text
        .split('\n')
        .rev()
        .map(str::trim_end)
        .filter(|line| !line.trim_start().is_empty())
        .take(LINES)
        .map(|line| {
            if line.chars().count() > LINE_CHARS {
                line.chars().take(LINE_CHARS - 1).chain(['…']).collect()
            } else {
                line.to_string()
            }
        })
        .collect();
    lines.reverse();
    lines
}

/// The preview of a history that ends with `tail`.
pub fn last_lines(tail: &Tail) -> Vec<String> {
    let bytes = &tail.bytes[..];
    let mut end = bytes.len();
    for _ in 0..LOOKS {
        // (Where a reader may begin: the cut of what is kept.)
        let cut = retain_cut(&bytes[..end], TEXT_BYTES).offset.min(end);
        let mut plain = PlainHistory::new(tail.sizes.clone(), SIZE_UNKNOWN);
        let mut text = String::new();
        plain.feed(tail.at + cut as u64, &bytes[cut..end], &mut text);
        plain.finish(&mut text);
        let lines = pick(&text);
        // (Nothing to show in this part — a full-screen program drew all
        // of it, say: what lies in front of it.)
        if !lines.is_empty() || cut == 0 {
            return lines;
        }
        end = cut;
    }
    Vec::new()
}

/// The preview of a past session: its last lines. `Err`: its history
/// could not be read.
pub fn lines(source: &Source) -> io::Result<Vec<String>> {
    tail(source).map(|tail| last_lines(&tail))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(scrollback: &[u8]) -> Arc<PastRecord> {
        Arc::new(PastRecord { binding: None, profile: None,
            id: "aaaa1111".into(),
            name: "shell-1".into(),
            user_name: None,
            subtitle: None,
            lock: None,
            cwd: String::new(),
            created_at: String::new(),
            last_active_at: None,
            closed_at: String::new(),
            scrollback: scrollback.to_vec(),
            on_disk: None,
            closed: None,
        })
    }

    /// The preview of a session whose history is `scrollback`, in memory.
    fn of(scrollback: &[u8]) -> Vec<String> {
        lines(&Source { record: record(scrollback), known: None, history: None }).unwrap()
    }

    fn sized(scrollback: &[u8], first: u64, sizes: &[(u64, (u16, u16))]) -> Vec<String> {
        lines(&Source { record: record(scrollback), known: Some((first, sizes.to_vec())), history: None }).unwrap()
    }

    #[test]
    fn a_preview_is_the_last_lines_that_are_not_blank() {
        assert_eq!(of(b"PS> echo \x1b[32mhi\x1b[0m\r\nhi\r\nPS> "), ["PS> echo hi", "hi", "PS>"]);
        // No more than six, the last ones; blank lines are not counted.
        let mut many = Vec::new();
        for n in 1..=9 {
            many.extend_from_slice(format!("line {n}\r\n\r\n   \r\n").as_bytes());
        }
        assert_eq!(of(&many), ["line 4", "line 5", "line 6", "line 7", "line 8", "line 9"]);
        // The indentation of a line is kept; the blanks at its end are not.
        assert_eq!(of(b"fn main() {\r\n    body();   \r\n}\r\n"), ["fn main() {", "    body();", "}"]);
    }

    #[test]
    fn a_history_with_nothing_to_show_has_an_empty_preview() {
        assert_eq!(of(b""), [] as [&str; 0]);
        assert_eq!(of(b"\r\n\r\n   \r\n"), [] as [&str; 0]);
        assert_eq!(of(b"\x1b[?25l\x1b[2J\x1b[H\x1b]0;title\x07\x1b[?25h"), [] as [&str; 0]);
        // A prompt alone is a preview of one line.
        assert_eq!(of(b"\x1b]0;C:\\work\x07PS C:\\work> "), ["PS C:\\work>"]);
    }

    /// A Windows console draws its whole screen again for a page that
    /// attaches, with positions: the lines are there once (BT-003 FR-55).
    #[test]
    fn a_screen_that_was_drawn_again_adds_no_line() {
        let once = b"PS> dir\r\none.txt\r\ntwo.txt\r\nPS> ";
        // (As a console sends it: each row as `text ESC[K CR LF`.)
        let again = b"\x1b[?25l\x1b[HPS> dir\x1b[K\r\none.txt\x1b[K\r\ntwo.txt\x1b[K\r\nPS>\x1b[K\x1b[1C\x1b[?25h";
        let mut stream = once.to_vec();
        stream.extend_from_slice(again);
        stream.extend_from_slice(again);
        assert_eq!(of(&stream), ["PS> dir", "one.txt", "two.txt", "PS>"]);
        // A progress line that was written over itself is its last state.
        assert_eq!(of(b"PS> build\r\n 10%\r 50%\r100%\r\ndone\r\n"), ["PS> build", "100%", "done"]);
    }

    /// The text is put into a page as it is: nothing in it is markup to
    /// the server, and no control character is left in it.
    #[test]
    fn a_preview_is_text_as_it_was_written() {
        assert_eq!(of(b"<img src=x onerror=alert(1)>\r\n<b>&amp;</b> \"q\" 'q'\r\n"), ["<img src=x onerror=alert(1)>", "<b>&amp;</b> \"q\" 'q'"]);
        assert_eq!(of("日本語の行\r\n\x07bell\x00nul\r\n".as_bytes()), ["日本語の行", "bellnul"]);
        let lines = of(b"\x1b]8;;http://example.com\x07link\x1b]8;;\x07\x1b[1;31m red\x1b[m\r\n");
        assert_eq!(lines, ["link red"]);
        assert!(lines.iter().all(|line| !line.chars().any(char::is_control)));
    }

    #[test]
    fn a_long_line_is_cut() {
        let long = "x".repeat(500);
        let lines = of(format!("{long}\r\nshort\r\n").as_bytes());
        assert_eq!(lines[0].chars().count(), LINE_CHARS);
        assert_eq!(lines[0], format!("{}…", "x".repeat(LINE_CHARS - 1)));
        assert_eq!(lines[1], "short");
        // Counted in characters, cut between them.
        let wide = "あ".repeat(300);
        let lines = of(format!("{wide}\r\n").as_bytes());
        assert_eq!(lines, [format!("{}…", "あ".repeat(LINE_CHARS - 1))]);
        // A line of exactly the most is whole.
        assert_eq!(of("y".repeat(LINE_CHARS).as_bytes()), ["y".repeat(LINE_CHARS)]);
    }

    /// A session that was closed inside a full-screen program: what that
    /// program drew is not text (BT-003 FR-55), and the preview is what
    /// the main screen held before it — the command that started it.
    #[test]
    fn a_session_closed_in_a_full_screen_program_shows_what_was_before_it() {
        let mut stream = b"PS> echo before\r\nbefore\r\nPS> vim notes.txt\r\n".to_vec();
        let entry = stream.len() as u64;
        stream.extend_from_slice(b"\x1b[?1049h\x1b[2J\x1b[H~\r\n~\r\n\x1b[24;1H\"notes.txt\" [New]");
        assert_eq!(of(&stream), ["PS> echo before", "before", "PS> vim notes.txt"]);

        // The program drew for a long time: far more than is made into
        // text at once. Without anything that says where it began…
        for n in 0..20_000 {
            stream.extend_from_slice(format!("\x1b[{};1H\x1b[Kframe {n}", n % 24 + 1).as_bytes());
        }
        assert!(stream.len() > 4 * TEXT_BYTES);
        assert_eq!(of(&stream), ["PS> echo before", "before", "PS> vim notes.txt"]);
        // …and with the place the store keeps of it (the tab's last save).
        let mut closed = (*record(&stream)).clone();
        closed.closed = Some(crate::split::Closed {
            last: crate::split::OpenSave { binding: None, profile: None, pinned: false, color: None, untouched: false,
                id: "aaaa1111".into(),
                name: "shell-1".into(),
                user_name: None,
                subtitle: None,
                lock: None,
                cwd: String::new(),
                created_at: String::new(),
                alive: false,
                start: 1000,
                from: 1000,
                bytes: Vec::new(),
                alt_entry: Some(1000 + entry),
                held_end: None,
                marks: Vec::new(),
                adopt: None,
            },
            disk_from: 0,
        });
        let source = Source { record: Arc::new(closed), known: Some((1000, Vec::new())), history: None };
        let read = tail(&source).unwrap();
        assert_eq!((read.at, read.bytes.len() as u64), (1000, entry), "read up to where the program began");
        assert_eq!(last_lines(&read), ["PS> echo before", "before", "PS> vim notes.txt"]);

        // A program that ran and ended: the lines after it are the preview.
        let ended = b"PS> vim a\r\n\x1b[?1049h\x1b[Htext of the program\x1b[?1049l\r\nPS> echo after\r\nafter\r\n";
        assert_eq!(of(ended), ["PS> vim a", "PS> echo after", "after"]);
    }

    /// The output is read at the size the terminal had (BT-003 FR-55): a
    /// console writes to positions on its screen, and they are places in
    /// the text only on a screen of that size.
    #[test]
    fn a_preview_is_read_at_the_size_the_terminal_had() {
        // Six lines on a screen of five rows — the first has left it —
        // and then the last row is written again, by its position.
        let stream = b"a\r\nb\r\nc\r\nd\r\ne\r\nf\x1b[5;1H\x1b[KF";
        assert_eq!(sized(stream, 0, &[(0, (40, 5))]), ["a", "b", "c", "d", "e", "F"]);
        // The size that held where the text begins is the one before it;
        // the stream offsets are those of the session's stream.
        assert_eq!(sized(stream, 700, &[(0, (80, 24)), (650, (40, 5))]), ["a", "b", "c", "d", "e", "F"]);
        // Without a size it is read as 80 × 24: row 5 is where "e" is.
        assert_eq!(of(stream), ["a", "b", "c", "d", "F", "f"]);
    }

    fn long_lines(bytes: usize) -> (Vec<u8>, usize) {
        let mut stream = Vec::new();
        let mut n = 0;
        while stream.len() < bytes {
            stream.extend_from_slice(format!("line {n} of a long history\r\n").as_bytes());
            n += 1;
        }
        (stream, n)
    }

    /// A history in memory is at hand whole, and begins where a reader
    /// may begin: its end is found from there, however long it is.
    #[test]
    fn a_long_history_in_memory_shows_its_end() {
        let (stream, n) = long_lines(3 * READ_MOST as usize);
        let expected: Vec<String> = (n - 6..n).map(|n| format!("line {n} of a long history")).collect();
        assert_eq!(sized(&stream, 5000, &[]), expected);
    }

    /// A directory of history files that is removed when the test ends.
    struct Files(std::path::PathBuf);

    impl Files {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("bt-preview-test-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            Files(dir)
        }

        /// A past session whose history file holds `stream` from the
        /// stream offset `from` on, of which memory kept `start..`.
        fn past(&self, from: u64, start: u64, stream: &[u8]) -> crate::restore::PastOnDisk {
            let file = self.0.join("past-aaaa1111.log");
            let mut held = b"BTHIST1\n".to_vec();
            held.extend_from_slice(&from.to_le_bytes());
            held.extend_from_slice(stream);
            std::fs::write(&file, held).unwrap();
            crate::restore::PastOnDisk { file, bytes: stream.len() as u64, from, start, alt_entry: None, held_end: None }
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn on_disk(on_disk: crate::restore::PastOnDisk) -> Source {
        let mut past = (*record(b"")).clone();
        past.on_disk = Some(on_disk);
        Source { record: Arc::new(past), known: None, history: None }
    }

    /// However long the history in a file: no more of it than
    /// [`READ_MOST`] is read, and that begins at a line's start.
    #[test]
    fn a_long_history_in_a_file_is_read_at_its_end_only() {
        let files = Files::new();
        let (stream, n) = long_lines(3 * READ_MOST as usize);
        let expected: Vec<String> = (n - 6..n).map(|n| format!("line {n} of a long history")).collect();
        // All of the file is what memory kept (a large `scrollback_bytes`).
        let source = on_disk(files.past(7000, 7000, &stream));
        let read = tail(&source).unwrap();
        assert!(read.bytes.len() as u64 <= READ_MOST && read.bytes.len() as u64 > READ_MOST - 100, "{}", read.bytes.len());
        assert!(read.bytes.starts_with(b"line "), "{:?}", String::from_utf8_lossy(&read.bytes[..30]));
        assert_eq!(read.at + read.bytes.len() as u64, 7000 + stream.len() as u64);
        assert_eq!(last_lines(&read), expected);
        // Memory kept the last 1000 bytes of it: those are read, as they are.
        let start = 7000 + stream.len() as u64 - 1000;
        let short = on_disk(files.past(7000, start, &stream));
        let read_short = tail(&short).unwrap();
        assert_eq!((read_short.at, &read_short.bytes[..]), (start, &stream[stream.len() - 1000..]));
    }

    /// A history in a file that is longer than is read, of a store that
    /// does not say how it ends (one written before the store kept that):
    /// what is read says whether a full-screen program drew it.
    #[test]
    fn a_long_history_in_a_file_that_a_full_screen_program_drew() {
        let files = Files::new();
        let mut frames = b"\x1b[?1049h\x1b[2J\x1b[H".to_vec();
        let mut n = 0;
        while frames.len() < 2 * READ_MOST as usize {
            frames.extend_from_slice(format!("\x1b[{};1H\x1b[Kframe {n} of the program", n % 24 + 1).as_bytes());
            n += 1;
        }
        // Still inside the program, which is all that memory kept: there
        // is nothing to show — and nothing the program drew is shown.
        assert_eq!(lines(&on_disk(files.past(500, 500, &frames))).unwrap(), [] as [String; 0]);
        // The same with what was in front of the program in the file.
        let mut whole = b"PS> echo before\r\nbefore\r\nPS> vim notes.txt\r\n".to_vec();
        let entry = 500 + whole.len() as u64;
        whole.extend_from_slice(&frames);
        assert_eq!(lines(&on_disk(files.past(500, entry, &whole))).unwrap(), ["PS> echo before", "before", "PS> vim notes.txt"]);
        // …and the same where the store says where the program began.
        let mut said = files.past(500, entry, &whole);
        said.alt_entry = Some(entry);
        let said = on_disk(said);
        let read = tail(&said).unwrap();
        assert_eq!(read.bytes.len() as u64, entry - 500, "only what is in front of the program is read");
        assert_eq!(last_lines(&read), ["PS> echo before", "before", "PS> vim notes.txt"]);

        // The program ended, and the shell went on: what came after it.
        let mut ended = frames.clone();
        ended.extend_from_slice(b"\x1b[?1049l\r\nPS> echo after\r\nafter\r\nPS> ");
        assert_eq!(lines(&on_disk(files.past(500, 500, &ended))).unwrap(), ["PS> echo after", "after", "PS>"]);
        // The same where the store says where the program ended.
        let mut held = files.past(500, 500, &ended);
        held.held_end = Some(500 + frames.len() as u64 + 8);
        let held = on_disk(held);
        let read = tail(&held).unwrap();
        assert_eq!(read.at, 500 + frames.len() as u64 + 8, "read from behind the program");
        assert_eq!(last_lines(&read), ["PS> echo after", "after", "PS>"]);
    }

    /// A history file that is not there, or is not one: an error.
    #[test]
    fn a_history_that_cannot_be_read_is_an_error() {
        let files = Files::new();
        let mut gone = files.past(0, 0, b"PS> ");
        gone.file = files.0.join("past-none.log");
        assert_eq!(lines(&on_disk(gone)).unwrap_err().kind(), io::ErrorKind::NotFound);
        let other = files.past(0, 0, b"PS> ");
        std::fs::write(&other.file, b"something else altogether").unwrap();
        assert_eq!(lines(&on_disk(other)).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
