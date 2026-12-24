//! Restore, split into a plan and its execution (BT-003 FR-7..FR-9).
//!
//! [`plan_restore`] is the pure half: it turns the text of a store
//! (`sessions.json`, the Node server's format) into a plan. It starts
//! nothing and writes nothing, so a candidate in trial mode can call it.
//! The executing half is `Coordinator::execute_restore`, which starts the
//! shells and appends the restore marker.
//!
//! At a normal start the store is read with `store::read_store` (which
//! calls [`plan_restore`] and reads only), and the plan is executed once,
//! after the listener is bound.

use crate::scrollback::retain_scrollback;
use crate::stages;
use base64::Engine;
use serde_json::Value;

/// How much of a session's scrollback a store carries
/// (`PERSIST_SCROLLBACK_BYTES` in `src/session-store.js`).
pub const PERSIST_SCROLLBACK_BYTES: usize = 256 * 1024;

/// User names land in tab titles and menus; keep them short.
pub const MAX_USER_NAME_LENGTH: usize = 64;

/// Forces the parser back to the ground state on the main screen before the
/// marker text (Issue #53): ends a control string that was cut off, a
/// synchronized update and the alternate screen, and resets the scroll
/// region.
///
/// The reset of the scroll region (DECSTBM, `ESC [ r`) also homes the
/// cursor, so text written after it lands on the screen's second row — on
/// top of the history — instead of after its last line (Issue #80). DECSC
/// / DECRC around it (`ESC 7` … `ESC 8`) put the cursor back where the
/// history ended.
///
/// In front of the sequence that leaves the alt screen stands "keep the
/// screen" ([`crate::scrollback::KEEP_SCREEN`], BT-003 FR-42): a
/// full-screen program that was running when the shell ended leaves its
/// last screen in the page's history instead of nothing (Issue #124).
///
/// After it, what a program asks the terminal to SEND is switched off
/// (Issue #247): the program that asked is gone, and the fresh shell did
/// not ask. Left on, mouse reports (`?1000` / `?1002` / `?1003`, in the
/// encodings `?1005` / `?1006` / `?1015`) reached the new shell with every
/// move of the pointer and were echoed as text; focus reports (`?1004`),
/// application cursor keys (`?1`), the application keypad (`?66`) and
/// bracketed paste (`?2004`) are the same kind of leftover. A cursor the
/// program hid (`?25`) is shown again. A program started in the session
/// afterwards sets what it needs itself.
pub const RESTORE_BOUNDARY: &str = "\x07\x1b\\\x1b[?2026l\x1b]7373;bt;keep-screen\x07\x1b[?1049l\x1b[?1;66;1000;1002;1003;1004;1005;1006;1015;2004l\x1b[?25h\x1b7\x1b[r\x1b8";

/// Appended to a restored session's scrollback.
pub const RESTORE_MARKER_TEXT: &str =
    "\r\n\x1b[33m--- session restored after restart; the previous shell and its programs ended ---\x1b[0m\r\n";

/// The same prefix for a reopened past session. (It had the cursor-keeping
/// form first; the restore marker kept the Node server's bytes until
/// Issue #80.)
pub const REOPEN_BOUNDARY: &str = RESTORE_BOUNDARY;

/// Appended to a past session's scrollback when it is reopened (BT-003
/// FR-25): what follows is the fresh shell's output.
pub const REOPEN_MARKER_TEXT: &str =
    "\r\n\x1b[33m--- session reopened; the previous shell and its programs ended ---\x1b[0m\r\n";

/// How long a past session is kept after its tab was closed (BT-003
/// FR-27, owner decision 2026-12-05): 90 days by `closed_at`, and nothing
/// else — there is no cap on how many are kept. Evaluated when the store
/// is saved; each removal is named in the audit log.
pub const PAST_RETENTION_DAYS: i64 = 90;

/// Whether a past session closed at `closed_at` (RFC 3339) has outlived
/// [`PAST_RETENTION_DAYS`] at `now`. A time that cannot be read is not
/// expired: history is not discarded on the strength of a damaged field.
pub fn past_expired(closed_at: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    chrono::DateTime::parse_from_rfc3339(closed_at)
        .is_ok_and(|closed| now.signed_duration_since(closed) > chrono::Duration::days(PAST_RETENTION_DAYS))
}

/// One session as a store records it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSession {
    pub id: String,
    pub name: String,
    pub user_name: Option<String>,
    pub subtitle: Option<String>,
    pub lock: Option<crate::session_lock::Lock>,
    pub cwd: Option<String>,
    pub created_at: Option<String>,
    pub alive: bool,
    pub scrollback: Vec<u8>,
}

/// Where a past session's history is, when it is not in memory: a file of
/// the split store (BT-003 FR-49). It is read when the session is opened —
/// reopened, or its transcript asked for — and not before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastOnDisk {
    pub file: std::path::PathBuf,
    /// How long the history is, as the index says.
    pub bytes: u64,
    /// The file holds `from..` of the session's stream, of which
    /// `start..` is what memory kept when the tab was closed: what is
    /// read when the session is opened (Issue #140: the file is the
    /// whole history). Both 0: all of the file is.
    pub from: u64,
    pub start: u64,
    /// How the history ended, as an open tab's index entry says it.
    pub alt_entry: Option<u64>,
    pub held_end: Option<u64>,
}

/// One past session as a store records it (BT-003 FR-28): a session whose
/// tab was closed. Kept, never restored on its own.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredPast {
    pub id: String,
    pub name: String,
    pub user_name: Option<String>,
    pub subtitle: Option<String>,
    pub lock: Option<crate::session_lock::Lock>,
    pub cwd: Option<String>,
    pub created_at: Option<String>,
    pub last_active_at: Option<String>,
    pub closed_at: Option<String>,
    /// The history — empty while it is `on_disk`.
    pub scrollback: Vec<u8>,
    pub on_disk: Option<PastOnDisk>,
}

impl StoredPast {
    /// How long the history is.
    pub fn bytes(&self) -> usize {
        self.on_disk.as_ref().map_or(self.scrollback.len(), |on_disk| on_disk.bytes as usize)
    }

    /// The history, read from where it is.
    pub fn history(&self) -> std::io::Result<Vec<u8>> {
        match &self.on_disk {
            Some(on_disk) => crate::split::read_past_tail(&on_disk.file, on_disk.start),
            None => Ok(self.scrollback.clone()),
        }
    }
}

/// What a restore would do: the sessions to recreate (the open tabs), in
/// store order, and the past sessions to keep, oldest close first.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RestorePlan {
    pub sessions: Vec<StoredSession>,
    pub past: Vec<StoredPast>,
}

/// Normalize a user-supplied session name: strip control characters, trim,
/// cap the length. Anything unusable becomes `None` ("no name").
pub fn sanitize_user_name(value: &str) -> Option<String> {
    let clean: String = value.chars().filter(|c| !c.is_control()).collect();
    let clean = clean.trim();
    if clean.is_empty() {
        return None;
    }
    Some(clean.chars().take(MAX_USER_NAME_LENGTH).collect())
}

/// The tail of `buf` that is persisted: the cut of what is kept (BT-003
/// FR-37, FR-39), not the replay's. Applied to what this product writes
/// and to a restored history once its marker is appended — never to what
/// is read from the store (FR-38).
pub fn cap_persist_scrollback(buf: Vec<u8>) -> Vec<u8> {
    if buf.len() <= PERSIST_SCROLLBACK_BYTES {
        return buf;
    }
    retain_scrollback(&buf, PERSIST_SCROLLBACK_BYTES).to_vec()
}

/// The bytes appended after a restored session's scrollback. A stream that
/// ends mid-line gets a CRLF BEFORE the boundary reset so the marker starts
/// on a line of its own (Issue #59; BT-003 FR-6).
pub fn restore_suffix(scrollback: &[u8]) -> Vec<u8> {
    marker_suffix(scrollback, RESTORE_BOUNDARY, RESTORE_MARKER_TEXT)
}

/// The bytes appended after a reopened past session's scrollback: the same
/// rule, with the reopen marker — after the history's last line.
pub fn reopen_suffix(scrollback: &[u8]) -> Vec<u8> {
    marker_suffix(scrollback, REOPEN_BOUNDARY, REOPEN_MARKER_TEXT)
}

/// What is appended to the history of a tab no shell could be started for
/// (BT-003 FR-92, Issue #254): `marker`, then why, and what its user can
/// do. Nothing when the history ends with just that: a start that fails as
/// the one before did has nothing to add. `kept`: a store brings the tab
/// back at the next start.
pub fn no_shell_suffix(scrollback: &[u8], marker: fn(&[u8]) -> Vec<u8>, why: &str, kept: bool) -> Vec<u8> {
    // Plain text of a bounded length, whatever the reason holds.
    let why: String = why
        .chars()
        .filter(|c| !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'))
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(NO_SHELL_REASON_CHARS)
        .collect();
    let restart = if kept { ", or restart the server" } else { "" };
    let note = format!(
        "\x1b[33m--- could not start a shell for this tab: {why} ---\r\n\
         --- it takes no input; to try again, close it and reopen it from Past sessions{restart} ---\x1b[0m\r\n"
    );
    if scrollback.ends_with(note.as_bytes()) {
        return Vec::new();
    }
    let mut out = marker(scrollback);
    out.extend_from_slice(note.as_bytes());
    out
}

const NO_SHELL_REASON_CHARS: usize = 300;

fn marker_suffix(scrollback: &[u8], boundary: &str, marker: &str) -> Vec<u8> {
    let mid_line = scrollback.last().is_some_and(|&b| b != b'\n');
    let mut out = Vec::new();
    if mid_line {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(marker.as_bytes());
    out
}

/// Decode base64 the way Node's `Buffer.from(text, 'base64')` does: never
/// fails, skips characters outside the alphabet, accepts the URL-safe
/// alphabet and missing padding.
fn decode_base64_lenient(text: &str) -> Vec<u8> {
    let mut chars: Vec<u8> = Vec::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => chars.push(b),
            b'-' => chars.push(b'+'),
            b'_' => chars.push(b'/'),
            b'=' => break,
            _ => {}
        }
    }
    if chars.len() % 4 == 1 {
        chars.pop(); // a lone trailing sextet carries no byte
    }
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    engine.decode(&chars).unwrap_or_default()
}

/// Build the restore plan from a store's text. Pure: no I/O, no processes.
///
/// `None` means the store as a whole is unusable (corrupt JSON or the wrong
/// shape). Individual malformed records are dropped rather than sinking the
/// rest; every field is re-validated because the file is user-writable.
pub fn plan_restore(text: &str) -> Option<RestorePlan> {
    let raw: Value = stages::startup_timed("store_json", || serde_json::from_str(text)).ok()?;
    let records = raw.as_object()?.get("sessions")?.as_array()?;
    let planning = std::time::Instant::now();
    let mut sessions = Vec::new();
    for r in records {
        let Some(r) = r.as_object() else { continue };
        let Some(id) = r.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let Some(name) = r.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let Some(scrollback) = r.get("scrollback").and_then(Value::as_str) else { continue };
        sessions.push(StoredSession {
            id: id.to_string(),
            name: name.to_string(),
            user_name: r.get("user_name").and_then(Value::as_str).and_then(sanitize_user_name),
            subtitle: r.get("subtitle").and_then(Value::as_str).and_then(sanitize_user_name),
            lock: r.get("lock").and_then(|v| serde_json::from_value(v.clone()).ok()),
            cwd: r.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
            created_at: r.get("created_at").and_then(Value::as_str).map(str::to_string),
            alive: r.get("alive") != Some(&Value::Bool(false)),
            scrollback: decode_base64_lenient(scrollback),
        });
    }
    let past = plan_past(raw.get("past_sessions"), &sessions);
    if stages::on() {
        // (The JSON tree is dropped when this function returns: freeing
        // it is not in any of these.)
        stages::startup("store_plan_ms", planning.elapsed().as_secs_f64() * 1000.0);
        stages::startup("plan_sessions", sessions.len());
        stages::startup("plan_past_sessions", past.len());
        stages::startup("plan_bytes", sessions.iter().map(|s| s.scrollback.len()).sum::<usize>() + past.iter().map(|p| p.bytes()).sum::<usize>());
    }
    Some(RestorePlan { sessions, past })
}

/// The past sessions of a store (`past_sessions`, an addition older
/// readers ignore). Anything unusable here is dropped and never makes the
/// store as a whole unusable: the open tabs must restore regardless.
fn plan_past(raw: Option<&Value>, open: &[StoredSession]) -> Vec<StoredPast> {
    let text = |r: &serde_json::Map<String, Value>, key: &str| {
        r.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
    };
    let mut past: Vec<StoredPast> = Vec::new();
    for r in raw.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
        let Some(r) = r.as_object() else { continue };
        let (Some(id), Some(name)) = (text(r, "id"), text(r, "name")) else { continue };
        let Some(scrollback) = r.get("scrollback").and_then(Value::as_str) else { continue };
        // An id is what every later request names: one session per id,
        // and an open tab wins over a past record of the same id.
        if open.iter().any(|s| s.id == id) || past.iter().any(|p| p.id == id) {
            continue;
        }
        past.push(StoredPast {
            id,
            name,
            user_name: r.get("user_name").and_then(Value::as_str).and_then(sanitize_user_name),
            subtitle: r.get("subtitle").and_then(Value::as_str).and_then(sanitize_user_name),
            lock: r.get("lock").and_then(|v| serde_json::from_value(v.clone()).ok()),
            cwd: text(r, "cwd"),
            created_at: text(r, "created_at"),
            last_active_at: text(r, "last_active_at"),
            closed_at: text(r, "closed_at"),
            scrollback: decode_base64_lenient(scrollback),
            on_disk: None,
        });
    }
    past
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    /// BT-003 FR-92: one line of plain text of a bounded length, once.
    #[test]
    fn the_note_of_a_tab_without_a_shell_is_plain_short_and_not_repeated() {
        let suffix = |history: &[u8], why: &str| String::from_utf8(no_shell_suffix(history, restore_suffix, why, true)).unwrap();
        let hostile = suffix(b"", "no\x1b]0;x\x07\r\n\u{9b}31m \u{202e}cba\u{2028}");
        assert!(hostile.contains("for this tab: no ]0;x    31m cba ---\r\n"), "{hostile:?}");
        assert!(suffix(b"", &"x".repeat(1 << 20)).len() < 1024);
        let first = suffix(b"PS> ", "File not found");
        let history = format!("PS> {first}");
        assert_eq!(suffix(history.as_bytes(), "File not found"), "");
        assert!(suffix(history.as_bytes(), "Access denied").contains("Access denied"));
        assert!(suffix(format!("{history}more").as_bytes(), "File not found").contains("File not found"));
    }

    #[test]
    fn plans_the_sessions_of_a_node_store() {
        let text = format!(
            r#"{{"version":1,"sessions":[
                {{"id":"abc12345","name":"shell-3","user_name":"build","cwd":"C:\\work","created_at":"2026-12-04T10:00:00.000+09:00","alive":true,"scrollback":"{}"}},
                {{"id":"def67890","name":"shell-4","user_name":null,"cwd":null,"created_at":null,"alive":false,"scrollback":""}}
            ]}}"#,
            b64("PS> 日本語\r\n".as_bytes())
        );
        let plan = plan_restore(&text).unwrap();
        assert_eq!(plan.sessions.len(), 2);
        let first = &plan.sessions[0];
        assert_eq!(first.id, "abc12345");
        assert_eq!(first.name, "shell-3");
        assert_eq!(first.user_name.as_deref(), Some("build"));
        assert_eq!(first.cwd.as_deref(), Some("C:\\work"));
        assert_eq!(first.created_at.as_deref(), Some("2026-12-04T10:00:00.000+09:00"));
        assert!(first.alive);
        assert_eq!(first.scrollback, "PS> 日本語\r\n".as_bytes());
        let second = &plan.sessions[1];
        assert_eq!((second.user_name.clone(), second.cwd.clone(), second.alive), (None, None, false));
        assert!(second.scrollback.is_empty());
    }

    #[test]
    fn an_unusable_store_gives_no_plan() {
        assert_eq!(plan_restore("{not json"), None);
        assert_eq!(plan_restore("[]"), None);
        assert_eq!(plan_restore(r#"{"version":1}"#), None);
        assert_eq!(plan_restore(r#"{"sessions":{}}"#), None);
    }

    #[test]
    fn malformed_records_are_dropped_not_fatal() {
        let text = r#"{"sessions":[
            null, 7, {"id":"","name":"n","scrollback":""}, {"id":"i","name":"","scrollback":""},
            {"id":"i","name":"n"}, {"id":"i","name":"n","scrollback":5},
            {"id":"ok","name":"shell-1","scrollback":"","user_name":"  \u0007 ","alive":"no"}
        ]}"#;
        let plan = plan_restore(text).unwrap();
        assert_eq!(plan.sessions.len(), 1);
        let s = &plan.sessions[0];
        assert_eq!(s.id, "ok");
        assert_eq!(s.user_name, None);
        // Only a literal `false` marks a session as exited.
        assert!(s.alive);
    }

    #[test]
    fn an_empty_store_plans_nothing() {
        assert_eq!(plan_restore(r#"{"version":1,"sessions":[]}"#), Some(RestorePlan::default()));
    }

    #[test]
    fn past_sessions_are_planned_apart_from_the_open_tabs() {
        let text = format!(
            r#"{{"version":1,"sessions":[{{"id":"open0001","name":"shell-1","scrollback":""}}],
               "past_sessions":[
                {{"id":"past0001","name":"shell-2","user_name":"build","cwd":"C:\\work","created_at":"2026-12-04T10:00:00.000+09:00","last_active_at":"2026-12-04T11:00:00.000+09:00","closed_at":"2026-12-04T12:00:00.000+09:00","scrollback":"{}"}},
                {{"id":"past0002","name":"shell-3","user_name":null,"cwd":null,"created_at":null,"last_active_at":null,"closed_at":null,"scrollback":""}}
               ]}}"#,
            b64(b"kept\r\n")
        );
        let plan = plan_restore(&text).unwrap();
        assert_eq!(plan.sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["open0001"]);
        assert_eq!(
            plan.past[0],
            StoredPast {
                id: "past0001".into(),
                name: "shell-2".into(),
                user_name: Some("build".into()),
                subtitle: None,
                lock: None,
                cwd: Some("C:\\work".into()),
                created_at: Some("2026-12-04T10:00:00.000+09:00".into()),
                last_active_at: Some("2026-12-04T11:00:00.000+09:00".into()),
                closed_at: Some("2026-12-04T12:00:00.000+09:00".into()),
                scrollback: b"kept\r\n".to_vec(),
                on_disk: None,
            }
        );
        let second = &plan.past[1];
        assert_eq!((second.id.as_str(), &second.cwd, &second.last_active_at, &second.closed_at), ("past0002", &None, &None, &None));
    }

    #[test]
    fn unusable_past_sessions_never_sink_the_open_tabs() {
        // Not an array at all: the open tabs still restore.
        for past in ["7", "null", r#"{"id":"x"}"#, r#""text""#] {
            let text = format!(r#"{{"sessions":[{{"id":"open0001","name":"shell-1","scrollback":""}}],"past_sessions":{past}}}"#);
            let plan = plan_restore(&text).unwrap();
            assert_eq!((plan.sessions.len(), plan.past.len()), (1, 0), "{past}");
        }
        // Malformed records are dropped one by one; so is a record whose
        // id an open tab or an earlier past record already has.
        let text = r#"{"sessions":[{"id":"open0001","name":"shell-1","scrollback":""}],"past_sessions":[
            null, 7, {"id":"","name":"n","scrollback":""}, {"id":"i","name":"n"}, {"id":"i","name":"n","scrollback":5},
            {"id":"open0001","name":"shell-9","scrollback":""},
            {"id":"ok","name":"shell-2","scrollback":""}, {"id":"ok","name":"shell-3","scrollback":""}
        ]}"#;
        let plan = plan_restore(text).unwrap();
        assert_eq!(plan.past.iter().map(|p| (p.id.as_str(), p.name.as_str())).collect::<Vec<_>>(), [("ok", "shell-2")]);
    }

    #[test]
    fn the_plan_keeps_every_past_session_whatever_their_number_or_age() {
        // Retention is by age and is the saving side's business: the plan
        // is pure and drops nothing for being old or for being many.
        let records: Vec<String> = (0..60)
            .map(|n| format!(r#"{{"id":"p{n}","name":"shell-{n}","closed_at":"2020-01-01T00:00:00.000+09:00","scrollback":""}}"#))
            .collect();
        let plan = plan_restore(&format!(r#"{{"sessions":[],"past_sessions":[{}]}}"#, records.join(","))).unwrap();
        assert_eq!(plan.past.len(), 60);
        assert_eq!((plan.past[0].id.as_str(), plan.past[59].id.as_str()), ("p0", "p59"));
    }

    #[test]
    fn a_past_session_expires_after_the_retention_days_by_its_close_time() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-05T12:00:00.000+09:00").unwrap().to_utc();
        // 90 days and a second ago; exactly 90 days ago; yesterday.
        assert!(past_expired("2026-09-06T11:59:59.000+09:00", now));
        assert!(!past_expired("2026-09-06T12:00:00.000+09:00", now));
        assert!(!past_expired("2026-12-04T12:00:00.000+09:00", now));
        // The offset is part of the time: the same instant written in UTC.
        assert!(past_expired("2026-09-06T02:59:59.000Z", now));
        // Closed "in the future" (a clock set back) or unreadable: kept.
        assert!(!past_expired("2027-01-01T00:00:00.000+09:00", now));
        assert!(!past_expired("", now));
        assert!(!past_expired("yesterday", now));
    }

    #[test]
    fn the_reopen_marker_starts_on_its_own_line_too() {
        let mid = reopen_suffix(b"PS> half-typed");
        assert!(mid.starts_with(b"\r\n\x07\x1b\\"));
        let clean = reopen_suffix(b"done\r\n");
        // The scroll region is reset between a cursor save and restore.
        assert!(clean.starts_with(format!("{REOPEN_BOUNDARY}\r\n\x1b[33m--- session reopened").as_bytes()));
        assert!(!String::from_utf8_lossy(&clean).contains("restored after restart"));
    }

    #[test]
    fn base64_is_read_as_leniently_as_node_reads_it() {
        assert_eq!(decode_base64_lenient("aGVsbG8="), b"hello");
        assert_eq!(decode_base64_lenient("aGVsbG8"), b"hello");
        assert_eq!(decode_base64_lenient("aGVs\nbG8="), b"hello");
        assert_eq!(decode_base64_lenient("-_-_"), [0xfb, 0xff, 0xbf]);
        assert_eq!(decode_base64_lenient("aGVsbG8=ignored"), b"hello");
        assert_eq!(decode_base64_lenient("aGVsb"), b"hel");
        assert_eq!(decode_base64_lenient("!!!"), b"");
    }

    #[test]
    fn reading_never_cuts_the_scrollback_whatever_its_size() {
        // BT-003 FR-38 (Issue #110): what the store holds is what the
        // plan holds — an open tab's and a past session's alike.
        let bytes = vec![b'x'; PERSIST_SCROLLBACK_BYTES * 3 + 10];
        let text = format!(
            r#"{{"sessions":[{{"id":"i","name":"n","scrollback":"{0}"}}],"past_sessions":[{{"id":"p","name":"m","closed_at":"2026-12-01T00:00:00.000+09:00","scrollback":"{0}"}}]}}"#,
            b64(&bytes)
        );
        let plan = plan_restore(&text).unwrap();
        assert_eq!(plan.sessions[0].scrollback, bytes);
        assert_eq!(plan.past[0].scrollback, bytes);
    }

    #[test]
    fn what_is_persisted_is_cut_at_a_parser_ground_point() {
        let mut bytes = vec![b'x'; PERSIST_SCROLLBACK_BYTES + 10];
        // Put a CSI across the plain cap target: the cut must skip past it.
        bytes[8..14].copy_from_slice(b"\x1b[31mZ");
        let sb = cap_persist_scrollback(bytes);
        assert_eq!(sb.len(), PERSIST_SCROLLBACK_BYTES - 3);
        assert_eq!(sb[0], b'Z');
    }

    #[test]
    fn what_is_persisted_keeps_an_alt_span_that_a_marker_closed() {
        let mut bytes = b"PS> app\r\n\x1b[?1049h".to_vec();
        bytes.extend(b"\x1b[3;9Hworking ".repeat(PERSIST_SCROLLBACK_BYTES / 8));
        let history = bytes.len();
        let suffix = restore_suffix(&bytes);
        bytes.extend_from_slice(&suffix);
        let kept = cap_persist_scrollback(bytes);
        assert!(kept.starts_with(b"\x1b[?1049h\x1b[3;9Hworking "));
        assert_eq!(kept.len(), history - "PS> app\r\n".len() + suffix.len());
    }

    #[test]
    fn user_names_are_sanitized() {
        assert_eq!(sanitize_user_name("  build box \r\n").as_deref(), Some("build box"));
        assert_eq!(sanitize_user_name("a\u{1b}b\u{7}c").as_deref(), Some("abc"));
        assert_eq!(sanitize_user_name(" \t "), None);
        assert_eq!(sanitize_user_name(&"あ".repeat(70)).unwrap().chars().count(), 64);
    }

    #[test]
    fn the_marker_starts_on_its_own_line() {
        // Mid-line tail: a CRLF completes the dangling line first (#59).
        let mid = restore_suffix(b"PS> half-typed");
        assert!(mid.starts_with(b"\r\n\x07\x1b\\"));
        // A tail already ending in a newline gets no extra blank line.
        let clean = restore_suffix(b"done\r\n");
        assert!(clean.starts_with(format!("{RESTORE_BOUNDARY}\r\n\x1b[33m--- session restored").as_bytes()));
        assert!(clean.ends_with(b"ended ---\x1b[0m\r\n"));
        assert_eq!(restore_suffix(b""), clean);
    }

    #[test]
    fn the_restore_marker_keeps_the_cursor_where_the_history_ended() {
        // Issue #80: the reset of the scroll region (DECSTBM) also moves
        // the cursor to the top of the screen, and the marker was then
        // written over the screen's second row — over a line of the
        // history. The cursor is saved before the reset and put back
        // after it, as for a reopened session.
        let suffix = String::from_utf8(restore_suffix(b"done\r\n")).unwrap();
        let reset = suffix.find("\x1b[r").expect("the scroll region is reset");
        assert!(suffix[..reset].ends_with("\x1b7"), "the cursor is saved right before the reset: {suffix:?}");
        assert!(suffix[reset + 3..].starts_with("\x1b8\r\n\x1b[33m--- session restored"), "and put back right after it: {suffix:?}");
        // One prefix for both markers: only the text differs.
        assert_eq!(RESTORE_BOUNDARY, REOPEN_BOUNDARY);
    }

    #[test]
    fn the_boundary_switches_off_what_a_dead_program_asked_the_terminal_to_send() {
        // Issue #247: a past session whose program had asked for mouse
        // reports was reopened, and every move of the pointer was typed
        // into the new shell.
        for suffix in [restore_suffix(b"done\r\n"), reopen_suffix(b"done\r\n")] {
            let suffix = String::from_utf8(suffix).unwrap();
            let left = suffix.find("\x1b[?1049l").expect("the alt screen is left") + "\x1b[?1049l".len();
            let off = &suffix[left..];
            let end = off.find('l').expect("one reset of private modes");
            assert!(off.starts_with("\x1b[?"), "{suffix:?}");
            let modes: Vec<&str> = off[3..end].split(';').collect();
            for mode in ["1000", "1002", "1003", "1005", "1006", "1015", "1004", "2004", "1", "66"] {
                assert!(modes.contains(&mode), "?{mode} is switched off: {suffix:?}");
            }
            // The server's reader of the history holds 64 bytes of parameters.
            assert!(end - 3 < 64, "{suffix:?}");
            assert!(off[end + 1..].starts_with("\x1b[?25h\x1b7\x1b[r\x1b8"), "the cursor is shown, and the rest is as it was: {suffix:?}");
        }
    }

    /// The conformance harness checks the boundary byte for byte, and it
    /// is JavaScript: it cannot read this constant. Every place of it that
    /// writes the boundary out writes THIS one. (PR #133: `heavy.js` held
    /// a copy of its own, from before the boundary carried "keep the
    /// screen"; its suite runs on Windows only, and that is where the
    /// check that used it failed.)
    #[test]
    fn the_harness_knows_the_boundary_this_product_writes() {
        let as_js: String = RESTORE_BOUNDARY
            .chars()
            .map(|c| match c {
                '\x07' => "\\x07".to_string(),
                '\x1b' => "\\x1b".to_string(),
                '\\' => "\\\\".to_string(),
                c => c.to_string(),
            })
            .collect();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("conformance");
        let mut written_out = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "js") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            // The boundary begins with BEL, ST, "synchronized output off".
            for (n, line) in text.lines().enumerate().filter(|(_, line)| line.contains("\\x07\\x1b\\\\\\x1b[?2026l")) {
                assert!(line.contains(&format!("'{as_js}'")), "{}:{}: a boundary that is not the product's: {line}", path.display(), n + 1);
                written_out += 1;
            }
        }
        assert_eq!(written_out, 1, "the boundary is written out once (protocol.js); the other suites take it from there");
    }
}
