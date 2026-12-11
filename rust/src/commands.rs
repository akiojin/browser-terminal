//! Shell integration (BT-003 FR-71): the commands of a session, found by
//! the marks a shell puts in its output — `OSC 133 ; A` (a prompt
//! starts), `B` (what is typed starts), `C` (the command runs) and
//! `D[;code]` (it ended, with that exit code).
//!
//! A shell says these only when it is set up to (the README shows how);
//! of one that is not, nothing is known here.

use std::collections::VecDeque;

/// The most commands kept for a session; the oldest go first.
pub const MAX_COMMANDS: usize = 100;
/// The most kept of what was typed, in bytes (its start).
pub const MAX_COMMAND_BYTES: usize = 4 * 1024;
/// The most kept of a command's output, in bytes (its end).
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// As much of an OSC as is read to know whether it is one of ours.
const MAX_OSC: usize = 64;

/// One command, as `/api/commands` gives it (field order is the wire order).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CommandView {
    pub n: u64,
    /// `typing`, `running` or `done`.
    pub state: &'static str,
    pub exit: Option<i64>,
    pub command: String,
    pub output: String,
    pub truncated: bool,
}

#[derive(Debug, Default)]
struct Entry {
    n: u64,
    done: bool,
    exit: Option<i64>,
    command: Vec<u8>,
    output: Vec<u8>,
    truncated: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum State {
    #[default]
    Ground,
    Esc,
    /// After `ESC (`, `ESC )` or `ESC #`: the next byte is theirs.
    EscOne,
    Csi,
    Osc,
    OscEsc,
    /// DCS, SOS, PM, APC: to their end.
    Str,
    StrEsc,
}

/// One session's commands.
#[derive(Debug, Default)]
pub struct Commands {
    state: State,
    osc: Vec<u8>,
    /// A mark was seen: the shell is set up.
    integrated: bool,
    /// What is typed since `B` (no `C` yet).
    typing: Option<Vec<u8>>,
    /// The newest of `list` runs (`C` seen, no `D` yet).
    running: bool,
    list: VecDeque<Entry>,
    last_n: u64,
}

fn text_of(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `bytes` without its end-of-line characters at both ends.
fn trimmed(bytes: &[u8]) -> &[u8] {
    let is = |b: &u8| matches!(b, b'\r' | b'\n');
    let from = bytes.iter().position(|b| !is(b)).unwrap_or(bytes.len());
    let to = bytes.iter().rposition(|b| !is(b)).map_or(from, |i| i + 1);
    &bytes[from..to]
}

impl Commands {
    /// Whether the shell has said a mark.
    pub fn integrated(&self) -> bool {
        self.integrated
    }

    /// Take in a chunk of the shell's output.
    pub fn feed(&mut self, data: &[u8]) {
        for &b in data {
            self.state = match (self.state, b) {
                (State::Ground, 0x1b) => State::Esc,
                (State::Ground, _) => {
                    self.text(b);
                    State::Ground
                }
                (State::Esc, b'[') => State::Csi,
                (State::Esc, b']') => {
                    self.osc.clear();
                    State::Osc
                }
                (State::Esc, b'P' | b'X' | b'^' | b'_') => State::Str,
                (State::Esc, b'(' | b')' | b'#') => State::EscOne,
                (State::Esc, 0x1b) => State::Esc,
                (State::Esc, _) => State::Ground,
                (State::EscOne, _) => State::Ground,
                (State::Csi, 0x40..=0x7e) => {
                    // The cursor is put somewhere while a line is typed: the
                    // screen is drawn again (a Windows console does so when
                    // its size changes), and what was read so far is that
                    // drawing — the prompt, empty rows — not what is typed.
                    // What is typed is what follows.
                    if matches!(b, b'H' | b'f') {
                        if let Some(typed) = &mut self.typing {
                            typed.clear();
                        }
                    }
                    State::Ground
                }
                (State::Csi, 0x1b) => State::Esc,
                (State::Csi, _) => State::Csi,
                (State::Osc, 0x07) => {
                    self.mark();
                    State::Ground
                }
                (State::Osc, 0x1b) => State::OscEsc,
                (State::Osc, _) => {
                    if self.osc.len() < MAX_OSC {
                        self.osc.push(b);
                    }
                    State::Osc
                }
                (State::OscEsc, b'\\') => {
                    self.mark();
                    State::Ground
                }
                // (Anything else after ESC ends the string without a mark.)
                (State::OscEsc, b'[') => State::Csi,
                (State::OscEsc, b']') => {
                    self.osc.clear();
                    State::Osc
                }
                (State::OscEsc, _) => State::Ground,
                (State::Str, 0x1b) => State::StrEsc,
                (State::Str, _) => State::Str,
                (State::StrEsc, b'\\') => State::Ground,
                (State::StrEsc, 0x1b) => State::StrEsc,
                (State::StrEsc, _) => State::Str,
            };
        }
    }

    /// A byte of text (not of a control sequence).
    fn text(&mut self, b: u8) {
        // (Of the control characters, the ends of lines and the tab are text.)
        if b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t') || b == 0x7f {
            return;
        }
        if let Some(typed) = &mut self.typing {
            // (Past the limit the first line is over: the rest may be output.)
            if typed.len() < MAX_COMMAND_BYTES + MAX_OUTPUT_BYTES {
                typed.push(b);
            }
        } else if self.running {
            if let Some(entry) = self.list.back_mut() {
                entry.output.push(b);
                if entry.output.len() > MAX_OUTPUT_BYTES * 2 {
                    cut_start(&mut entry.output);
                    entry.truncated = true;
                }
            }
        }
    }

    /// The OSC that just ended, if it is one of the marks.
    fn mark(&mut self) {
        let Some(rest) = self.osc.strip_prefix(b"133;") else { return };
        let (kind, params) = match rest.split_first() {
            Some((kind, params)) if params.first().is_none_or(|b| *b == b';') => (*kind, params.get(1..).unwrap_or(&[])),
            _ => return,
        };
        match kind {
            b'A' => {
                // A prompt: what ran is over (a shell may say no D), and
                // what was typed and never run is dropped.
                self.end(None);
                self.typing = None;
            }
            b'B' => {
                self.end(None);
                self.typing = Some(Vec::new());
            }
            b'C' => {
                self.end(None);
                let mut command = self.typing.take().unwrap_or_default();
                command.truncate(MAX_COMMAND_BYTES);
                self.push(Entry { command: trimmed(&command).to_vec(), ..Entry::default() });
                self.running = true;
            }
            b'D' => {
                let code = params.split(|b| *b == b';').next().and_then(|p| std::str::from_utf8(p).ok()).and_then(|p| p.parse::<i64>().ok());
                if self.running {
                    self.end(code);
                } else if let Some(typed) = self.typing.take() {
                    // A shell that says no C: the first line is what was
                    // typed, the rest is what it wrote.
                    let at = typed.iter().position(|b| *b == b'\n').map_or(typed.len(), |i| i + 1);
                    let (first, rest) = typed.split_at(at);
                    let mut command = trimmed(first).to_vec();
                    command.truncate(MAX_COMMAND_BYTES);
                    if !command.is_empty() || !trimmed(rest).is_empty() {
                        self.push(Entry { command, output: rest.to_vec(), ..Entry::default() });
                        self.running = true;
                        self.end(code);
                    }
                }
            }
            _ => return,
        }
        self.integrated = true;
    }

    fn push(&mut self, mut entry: Entry) {
        self.last_n += 1;
        entry.n = self.last_n;
        self.list.push_back(entry);
        while self.list.len() > MAX_COMMANDS {
            self.list.pop_front();
        }
    }

    /// The command that runs has ended.
    fn end(&mut self, exit: Option<i64>) {
        if !std::mem::take(&mut self.running) {
            return;
        }
        if let Some(entry) = self.list.back_mut() {
            entry.done = true;
            entry.exit = exit;
            if entry.output.len() > MAX_OUTPUT_BYTES {
                cut_start(&mut entry.output);
                entry.truncated = true;
            }
        }
    }

    /// The shell was started again: what ran is over, and the new shell's
    /// output is read anew.
    pub fn shell_restarted(&mut self) {
        self.end(None);
        self.typing = None;
        self.state = State::Ground;
        self.osc.clear();
    }

    /// The commands numbered above `since`, oldest first; the last one may
    /// be the one that is typed.
    pub fn view(&self, since: u64) -> Vec<CommandView> {
        let mut out: Vec<CommandView> = self
            .list
            .iter()
            .filter(|e| e.n > since)
            .map(|e| {
                let cut = e.output.len() > MAX_OUTPUT_BYTES;
                let output = if cut { &e.output[tail_start(&e.output)..] } else { &e.output[..] };
                CommandView {
                    n: e.n,
                    state: if e.done { "done" } else { "running" },
                    exit: e.exit,
                    command: text_of(&e.command),
                    output: text_of(output),
                    truncated: e.truncated || cut,
                }
            })
            .collect();
        if let Some(typed) = &self.typing {
            if self.last_n + 1 > since {
                let first = typed.split(|b| *b == b'\n').next().unwrap_or(&[]);
                let first = &first[..first.len().min(MAX_COMMAND_BYTES)];
                out.push(CommandView { n: self.last_n + 1, state: "typing", exit: None, command: text_of(trimmed(first)), output: String::new(), truncated: false });
            }
        }
        out
    }
}

/// Where the last [`MAX_OUTPUT_BYTES`] of `bytes` start, at a character.
fn tail_start(bytes: &[u8]) -> usize {
    let from = bytes.len().saturating_sub(MAX_OUTPUT_BYTES);
    (from..bytes.len()).find(|&i| bytes[i] & 0xc0 != 0x80).unwrap_or(bytes.len())
}

fn cut_start(bytes: &mut Vec<u8>) {
    let at = tail_start(bytes);
    bytes.drain(..at);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fed(chunks: &[&[u8]]) -> Commands {
        let mut c = Commands::default();
        for chunk in chunks {
            c.feed(chunk);
        }
        c
    }

    fn brief(c: &Commands) -> Vec<(u64, &'static str, Option<i64>, String, String)> {
        c.view(0).into_iter().map(|v| (v.n, v.state, v.exit, v.command, v.output)).collect()
    }

    #[test]
    fn the_marks_of_a_shell_give_its_commands_with_their_exit_codes() {
        let mut c = Commands::default();
        assert!(!c.integrated());
        assert_eq!(brief(&c), []);
        c.feed(b"banner\r\n");
        assert!(!c.integrated(), "text is no mark");
        // A prompt, with the colours a prompt has.
        c.feed(b"\x1b]133;A\x07\x1b[32m$ \x1b[0m\x1b]133;B\x07");
        assert!(c.integrated());
        assert_eq!(brief(&c), [(1, "typing", None, String::new(), String::new())]);
        c.feed(b"echo \x1b[1mhi\x1b[0m");
        assert_eq!(brief(&c), [(1, "typing", None, "echo hi".to_string(), String::new())]);
        // Enter: it runs.
        c.feed(b"\r\n\x1b]133;C\x07");
        assert_eq!(brief(&c), [(1, "running", None, "echo hi".to_string(), String::new())]);
        c.feed(b"hi\r\n");
        assert_eq!(brief(&c), [(1, "running", None, "echo hi".to_string(), "hi\r\n".to_string())]);
        // It ended; the next prompt; a command that fails. (ST ends a mark as BEL does.)
        c.feed(b"\x1b]133;D;0\x1b\\\x1b]133;A\x1b\\$ \x1b]133;B\x1b\\false\r\n\x1b]133;C\x1b\\\x1b]133;D;1\x1b\\");
        assert_eq!(
            brief(&c),
            [(1, "done", Some(0), "echo hi".to_string(), "hi\r\n".to_string()), (2, "done", Some(1), "false".to_string(), String::new())]
        );
        // Only what is newer than what the caller has.
        assert_eq!(c.view(1).iter().map(|v| v.n).collect::<Vec<_>>(), [2]);
        assert_eq!(c.view(2), []);
        // The text of the prompt is nobody's.
        c.feed(b"\x1b]133;A\x07prompt> ");
        assert_eq!(brief(&c).len(), 2);
    }

    #[test]
    fn a_mark_cut_in_two_by_the_chunks_is_read_and_other_sequences_are_not_text() {
        let c = fed(&[b"\x1b]13", b"3;B\x07l", b"s\r\n\x1b", b"]133;C\x07", b"\x1b]0;title\x07a\x1b[3", b"1mb\x1bPq#0\x1b\\c\x1b(Bd\x07\x08", b"\x1b]133;D;", b"12\x07"]);
        assert_eq!(brief(&c), [(1, "done", Some(12), "ls".to_string(), "abcd".to_string())]);
        // Extra fields of a mark are read past; an exit code that is no number is none.
        let c = fed(&[b"\x1b]133;A;cl=m;aid=7\x07\x1b]133;B;x=y\x07id\r\n\x1b]133;C;\x07out\x1b]133;D;err=x\x07"]);
        assert_eq!(brief(&c), [(1, "done", None, "id".to_string(), "out".to_string())]);
        let c = fed(&[b"\x1b]133;C\x07\x1b]133;D;-3;aid=7\x07"]);
        assert_eq!(brief(&c), [(1, "done", Some(-3), String::new(), String::new())]);
        // What is not a mark: another OSC, 133 with no letter, a letter with more to it, 1337.
        let c = fed(&[b"\x1b]133\x07\x1b]133;\x07\x1b]133;CD\x07\x1b]1337;C\x07\x1b]133;Z\x07\x1b]7;file://h/p\x07x"]);
        assert!(!c.integrated());
        assert_eq!(brief(&c), []);
    }

    #[test]
    fn a_shell_that_says_only_part_of_the_marks_is_followed_as_far_as_it_says() {
        // No C (a prompt function alone): the first line is the command.
        let c = fed(&[b"\x1b]133;D;0\x07\x1b]133;A\x07PS> \x1b]133;B\x07dir x\r\nline 1\r\nline 2\r\n\x1b]133;D;5\x07\x1b]133;A\x07PS> \x1b]133;B\x07"]);
        assert_eq!(
            brief(&c),
            [(1, "done", Some(5), "dir x".to_string(), "line 1\r\nline 2\r\n".to_string()), (2, "typing", None, String::new(), String::new())]
        );
        // Enter on an empty line makes no command; nor does a line that was given up.
        let c = fed(&[b"\x1b]133;A\x07$ \x1b]133;B\x07\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07abc^C\r\n\x1b]133;A\x07$ \x1b]133;B\x07"]);
        assert_eq!(brief(&c), [(1, "typing", None, String::new(), String::new())]);
        // No D: the next prompt ends the command, with no exit code.
        let c = fed(&[b"\x1b]133;B\x07a\r\n\x1b]133;C\x07out\x1b]133;A\x07$ \x1b]133;B\x07b\r\n\x1b]133;C\x07"]);
        assert_eq!(brief(&c), [(1, "done", None, "a".to_string(), "out".to_string()), (2, "running", None, "b".to_string(), String::new())]);
        // A D with nothing before it (the first prompt of a shell) is no command.
        let c = fed(&[b"\x1b]133;D;0\x07"]);
        assert!(c.integrated());
        assert_eq!(brief(&c), []);
    }

    #[test]
    fn a_screen_drawn_again_while_a_line_is_typed_is_not_what_was_typed() {
        // As a Windows console does it when the page that attaches has
        // another size: the rows of the screen, then the cursor back in
        // its place, then the echo of the keys.
        let c = fed(&[b"\x1b]133;A\x07marked> \x1b]133;B\x07", b"\x1b[2J\x1b[Hmarked>\r\n\r\n\r\n\r\n\x1b[1;9H", b"lines 23\r\n\x1b]133;C\x07out"]);
        assert_eq!(brief(&c), [(1, "running", None, "lines 23".to_string(), "out".to_string())]);
        // (Colours and the like do not count as that.)
        let c = fed(&[b"\x1b]133;B\x07\x1b[32mgit\x1b[0m \x1b[Kstatus\r\n\x1b]133;C\x07"]);
        assert_eq!(brief(&c), [(1, "running", None, "git status".to_string(), String::new())]);
    }

    #[test]
    fn only_so_many_commands_and_so_much_of_each_are_kept() {
        let mut c = Commands::default();
        for i in 0..(MAX_COMMANDS + 5) {
            c.feed(format!("\x1b]133;B\x07c{i}\r\n\x1b]133;C\x07\x1b]133;D;0\x07").as_bytes());
        }
        let view = c.view(0);
        assert_eq!(view.len(), MAX_COMMANDS);
        assert_eq!((view[0].n, view[0].command.as_str()), (6, "c5"), "the numbers are not given again");
        assert_eq!(view.last().unwrap().n, (MAX_COMMANDS + 5) as u64);
        // A long output: its end is kept, cut at a character, and said to be cut.
        let mut c = fed(&[b"\x1b]133;C\x07start"]);
        let filler = "あ".repeat(MAX_OUTPUT_BYTES);
        c.feed(filler.as_bytes());
        c.feed(b"the end");
        let running = &c.view(0)[0];
        assert!(running.truncated && running.output.len() <= MAX_OUTPUT_BYTES && running.output.ends_with("あthe end"));
        assert!(!running.output.contains('\u{fffd}'));
        c.feed(b"\x1b]133;D;0\x07");
        let done = &c.view(0)[0];
        assert!(done.truncated && done.output.len() <= MAX_OUTPUT_BYTES && done.output.ends_with("the end") && !done.output.starts_with("start"));
        // What was typed: its start.
        let mut c = fed(&[b"\x1b]133;B\x07"]);
        c.feed("x".repeat(MAX_COMMAND_BYTES + 100).as_bytes());
        assert_eq!(c.view(0)[0].command.len(), MAX_COMMAND_BYTES);
        c.feed(b"\r\n\x1b]133;C\x07\x1b]133;D\x07");
        assert_eq!(c.view(0)[0].command.len(), MAX_COMMAND_BYTES);
    }

    #[test]
    fn a_shell_started_again_ends_what_ran() {
        let mut c = fed(&[b"\x1b]133;B\x07top\r\n\x1b]133;C\x07screen\x1b]0;unfinished"]);
        c.shell_restarted();
        assert_eq!(brief(&c), [(1, "done", None, "top".to_string(), "screen".to_string())]);
        // (The title that was never ended does not swallow the new shell's marks.)
        c.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        assert_eq!(brief(&c).last().unwrap(), &(2, "typing", None, String::new(), String::new()));
    }
}
