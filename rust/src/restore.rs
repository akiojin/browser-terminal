//! Restore, split into a plan and its execution (BT-003 FR-7..FR-9).
//!
//! [`plan_restore`] is the pure half: it turns the text of a store
//! (`sessions.json`, the Node server's format) into a plan. It starts
//! nothing and writes nothing, so a candidate in trial mode can call it.
//! The executing half is `Coordinator::execute_restore`, which starts the
//! shells and appends the restore marker.
//!
//! Scope of this slice: the store is NOT read at a normal start and nothing
//! is ever saved — persistence is a later slice. The split exists now
//! because the WS protocol depends on it (`hello.restored`, `replay_end`),
//! and it is driven only by the `--dev-restore-from` flag that the
//! conformance harness uses.

use crate::scrollback::trim_scrollback;
use base64::Engine;
use serde_json::Value;

/// How much of a session's scrollback a store carries
/// (`PERSIST_SCROLLBACK_BYTES` in `src/session-store.js`).
pub const PERSIST_SCROLLBACK_BYTES: usize = 256 * 1024;

/// User names land in tab titles and menus; keep them short.
pub const MAX_USER_NAME_LENGTH: usize = 64;

/// Forces the parser back to the ground state on the main screen before the
/// marker text (see `RESTORE_BOUNDARY` in `src/session-store.js`, Issue #53).
pub const RESTORE_BOUNDARY: &str = "\x07\x1b\\\x1b[?2026l\x1b[?1049l\x1b[r";

/// Appended to a restored session's scrollback.
pub const RESTORE_MARKER_TEXT: &str =
    "\r\n\x1b[33m--- session restored after restart; the previous shell and its programs ended ---\x1b[0m\r\n";

/// One session as a store records it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSession {
    pub id: String,
    pub name: String,
    pub user_name: Option<String>,
    pub cwd: Option<String>,
    pub created_at: Option<String>,
    pub alive: bool,
    pub scrollback: Vec<u8>,
}

/// What a restore would do: the sessions to recreate, in store order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RestorePlan {
    pub sessions: Vec<StoredSession>,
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

/// The tail of `buf` that may be persisted or restored.
pub fn cap_persist_scrollback(buf: Vec<u8>) -> Vec<u8> {
    if buf.len() <= PERSIST_SCROLLBACK_BYTES {
        return buf;
    }
    trim_scrollback(&buf, PERSIST_SCROLLBACK_BYTES).to_vec()
}

/// The bytes appended after a restored session's scrollback. A stream that
/// ends mid-line gets a CRLF BEFORE the boundary reset so the marker starts
/// on a line of its own (Issue #59; BT-003 FR-6).
pub fn restore_suffix(scrollback: &[u8]) -> Vec<u8> {
    let mid_line = scrollback.last().is_some_and(|&b| b != b'\n');
    let mut out = Vec::new();
    if mid_line {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(RESTORE_BOUNDARY.as_bytes());
    out.extend_from_slice(RESTORE_MARKER_TEXT.as_bytes());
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
    let raw: Value = serde_json::from_str(text).ok()?;
    let records = raw.as_object()?.get("sessions")?.as_array()?;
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
            cwd: r.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
            created_at: r.get("created_at").and_then(Value::as_str).map(str::to_string),
            alive: r.get("alive") != Some(&Value::Bool(false)),
            scrollback: cap_persist_scrollback(decode_base64_lenient(scrollback)),
        });
    }
    Some(RestorePlan { sessions })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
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
    fn oversized_scrollback_is_cut_at_a_parser_ground_point() {
        let mut bytes = vec![b'x'; PERSIST_SCROLLBACK_BYTES + 10];
        // Put a CSI across the plain cap target: the cut must skip past it.
        bytes[8..14].copy_from_slice(b"\x1b[31mZ");
        let text = format!(r#"{{"sessions":[{{"id":"i","name":"n","scrollback":"{}"}}]}}"#, b64(&bytes));
        let sb = &plan_restore(&text).unwrap().sessions[0].scrollback;
        assert_eq!(sb.len(), PERSIST_SCROLLBACK_BYTES - 3);
        assert_eq!(sb[0], b'Z');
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
        assert!(clean.starts_with(b"\x07\x1b\\\x1b[?2026l\x1b[?1049l\x1b[r\r\n\x1b[33m--- session restored"));
        assert!(clean.ends_with(b"ended ---\x1b[0m\r\n"));
        assert_eq!(restore_suffix(b""), clean);
    }
}
