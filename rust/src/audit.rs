//! The audit log (`audit` in `src/server.js`; BT-006 FR-9).
//!
//! One line per event, appended to `audit.log` in the config directory (or
//! to the config's `audit_log` path):
//!
//! ```text
//! <local RFC 3339 time>\tsession=<label or id>\tvia=<ws|api|server|ui|http>\t<text>\n
//! ```
//!
//! Events include every completed input
//! line typed over a WebSocket TEXT frame (`via=ws`; binary frames are not
//! recorded), every agent API command (`via=api`), the outcome of the
//! restore at start and a session closed by the server (`via=server`).
//! Lock events and agent edits, closes and reopens use session IDs
//! (BT-010 FR-14, BT-006 FR-11 item 23).

use crate::disk::DiskQueue;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct AuditLog {
    path: PathBuf,
    disk: DiskQueue,
}

/// The file the audit log goes to: the config's `audit_log` (relative to
/// the config directory unless absolute), else `audit.log` there.
pub fn audit_log_path(config_dir: &Path, configured: Option<&str>) -> PathBuf {
    match configured.filter(|p| !p.is_empty()) {
        Some(p) if Path::new(p).is_absolute() => PathBuf::from(p),
        Some(p) => config_dir.join(p),
        None => config_dir.join("audit.log"),
    }
}

/// One entry, as it is written. A line break inside the text would forge
/// a second entry: each CR and LF becomes a space. The session label is
/// chosen by the client (`?name=`, the API's `name`), so it is cleaned the
/// same way, and a TAB in it — which would shift the fields — as well.
pub fn format_entry(time: &str, session: &str, via: &str, line: &str) -> String {
    let clean: String = line.chars().map(|c| if c == '\r' || c == '\n' { ' ' } else { c }).collect();
    let session: String =
        session.chars().map(|c| if c == '\r' || c == '\n' || c == '\t' { ' ' } else { c }).collect();
    format!("{time}\tsession={session}\tvia={via}\t{clean}\n")
}

impl AuditLog {
    pub fn new(path: PathBuf, disk: DiskQueue) -> Self {
        AuditLog { path, disk }
    }

    /// Append an entry. The time is the moment of the call; the write
    /// itself happens on the disk thread, in call order. A failed write is
    /// dropped, as with the Node server: logging must not stop the shell.
    pub fn record(&self, session: &str, via: &str, line: &str) {
        let entry = format_entry(&crate::coordinator::now_rfc3339(), session, via, line);
        let path = self.path.clone();
        self.disk.run(move || {
            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                let _ = file.write_all(entry.as_bytes());
            }
        });
    }
}

/// Turns the input typed on one connection into completed lines
/// (`feedInput` in `src/server.js`): CR or LF ends a line, DEL removes the
/// last character, other control characters are not part of the line. An
/// empty line is not an entry.
#[derive(Debug, Default)]
pub struct LineAudit {
    buf: String,
    /// Whether any of the unfinished line — or its end — went to other
    /// sessions as well (BT-006 FR-11, item 17).
    cast: bool,
}

/// The most of one unfinished line that is kept. Input without a line end
/// (a huge paste, a client that never sends one) would otherwise grow the
/// buffer for as long as the connection lives. What is typed past this is
/// still typed into the shell; the entry holds the line's first part.
pub const MAX_AUDIT_LINE_BYTES: usize = 64 * 1024;

impl LineAudit {
    /// Take in typed text; returns the lines it completed.
    pub fn feed(&mut self, text: &str) -> Vec<String> {
        self.feed_cast(text, false).into_iter().map(|(line, _)| line).collect()
    }

    /// As [`feed`](Self::feed), for text that went to other sessions too
    /// (`cast`) or to this one alone: each line with whether any of it —
    /// a character that was typed, or its end — went to others. A line is
    /// typed in pieces, and what the pieces went to can change between
    /// them: the last piece alone does not say it.
    pub fn feed_cast(&mut self, text: &str, cast: bool) -> Vec<(String, bool)> {
        let mut lines = Vec::new();
        for ch in text.chars() {
            if ch == '\r' || ch == '\n' {
                if !self.buf.is_empty() {
                    lines.push((std::mem::take(&mut self.buf), self.cast || cast));
                }
                self.cast = false;
            } else if ch == '\x7f' {
                self.buf.pop();
            } else if !ch.is_control() && self.buf.len() + ch.len_utf8() <= MAX_AUDIT_LINE_BYTES {
                self.buf.push(ch);
                self.cast |= cast;
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_is_one_tab_separated_line() {
        assert_eq!(
            format_entry("2026-12-05T10:00:00.000+09:00", "shell-1", "ws", "echo hi"),
            "2026-12-05T10:00:00.000+09:00\tsession=shell-1\tvia=ws\techo hi\n"
        );
        // A line break in the text cannot start a second entry.
        assert_eq!(format_entry("T", "server", "api", "a\r\nb\nc"), "T\tsession=server\tvia=api\ta  b c\n");
        // Nor can a session label chosen by the client.
        assert_eq!(format_entry("T", "x\nT\tsession=y", "ws", "ls"), "T\tsession=x T session=y\tvia=ws\tls\n");
    }

    #[test]
    fn typed_input_becomes_lines() {
        let mut state = LineAudit::default();
        assert_eq!(state.feed("ec"), Vec::<String>::new());
        assert_eq!(state.feed("ho hi\r"), ["echo hi"]);
        // Backspace (DEL) edits the line; other control bytes are dropped.
        assert_eq!(state.feed("lx\x7fs\x1b\x03 日本\x7f語\n"), ["ls 日語"]);
        // Empty lines are not entries; CRLF does not make a second one.
        assert_eq!(state.feed("\r\n\r\n"), Vec::<String>::new());
        assert_eq!(state.feed("a\r\nb\r"), ["a", "b"]);
        // DEL on an empty line is harmless.
        assert_eq!(state.feed("\x7f\x7fok\r"), ["ok"]);
    }

    #[test]
    fn a_line_says_whether_any_of_it_went_to_other_sessions_too() {
        // (PR #231, review.) What a line is recorded as does not hang on
        // its last piece alone.
        let mut state = LineAudit::default();
        // Typed into several, then into this one only, then ended.
        assert!(state.feed_cast("abc", true).is_empty());
        assert_eq!(state.feed_cast("d\r", false), [("abcd".to_string(), true)]);
        // The other way round: the end went to the others.
        assert!(state.feed_cast("ls", false).is_empty());
        assert_eq!(state.feed_cast("\r", true), [("ls".to_string(), true)]);
        // The next line starts clean; two lines of one piece are told apart.
        assert_eq!(state.feed_cast("pwd\r", false), [("pwd".to_string(), false)]);
        assert_eq!(state.feed_cast("a\rb", true), [("a".to_string(), true)]);
        assert_eq!(state.feed_cast("\r", false), [("b".to_string(), true)]);
        // An empty line is no entry, and leaves nothing for the next one.
        assert!(state.feed_cast("\r", true).is_empty());
        assert_eq!(state.feed_cast("x\r", false), [("x".to_string(), false)]);
        // (`feed`: the lines alone, as before.)
        assert_eq!(state.feed("echo\r"), ["echo"]);
    }

    #[test]
    fn an_endless_line_is_kept_only_up_to_the_limit() {
        let mut state = LineAudit::default();
        for _ in 0..40 {
            assert!(state.feed(&"日本語x".repeat(1000)).is_empty());
        }
        let lines = state.feed("\r");
        assert_eq!(lines.len(), 1);
        assert!(lines[0].len() <= MAX_AUDIT_LINE_BYTES && lines[0].len() > MAX_AUDIT_LINE_BYTES - 4);
        assert!(lines[0].starts_with("日本語x日本語x"));
        // The next line starts clean.
        assert_eq!(state.feed("ls\r"), ["ls"]);
    }

    #[test]
    fn the_log_path_follows_the_config() {
        let dir = Path::new("cfgdir");
        assert_eq!(audit_log_path(dir, None), dir.join("audit.log"));
        assert_eq!(audit_log_path(dir, Some("")), dir.join("audit.log"));
        assert_eq!(audit_log_path(dir, Some("logs/a.log")), dir.join("logs/a.log"));
        let abs = std::env::temp_dir().join("elsewhere.log");
        assert_eq!(audit_log_path(dir, Some(abs.to_str().unwrap())), abs);
    }

    #[test]
    fn entries_are_appended_in_call_order() {
        let dir = std::env::temp_dir().join(format!("bt-audit-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let disk = DiskQueue::start();
        let log = AuditLog::new(dir.join("audit.log"), disk.clone());
        for n in 0..50 {
            log.record("shell-1", "ws", &format!("line {n}"));
        }
        disk.flush();
        let text = std::fs::read_to_string(dir.join("audit.log")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 50);
        for (n, line) in lines.iter().enumerate() {
            let fields: Vec<&str> = line.split('\t').collect();
            assert_eq!(fields.len(), 4, "{line}");
            assert_eq!(&fields[1..], ["session=shell-1", "via=ws", &format!("line {n}")]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
