//! `perf.log` — the page's performance snapshots (`POST /perf` in
//! `src/server.js`; the page posts them only with `?perf=1`).
//!
//! Each snapshot is appended as one JSON line, stamped with the server's
//! clock. The Node server writes the file into its working directory;
//! here it goes to the config directory (BT-006 FR-15): a server started
//! from a login item or a tray has no working directory anybody would
//! look in.

use crate::disk::DiskQueue;
use serde_json::{Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use tokio::sync::oneshot;

/// The largest snapshot accepted (the Node server refuses a declared
/// length above this with 413).
pub const MAX_PERF_BODY_BYTES: usize = 64 * 1024;

pub const PERF_LOG_NAME: &str = "perf.log";

/// One line of `perf.log`: `Object.assign({ server_ts }, body)` as JSON.
/// `server_ts` comes first; a `server_ts` in the body replaces the value
/// (as there) and the other keys keep the order they were sent in.
pub fn perf_line(server_ts: &str, body: &Map<String, Value>) -> String {
    let mut line = Map::new();
    line.insert("server_ts".to_string(), Value::String(server_ts.to_string()));
    for (key, value) in body {
        line.insert(key.clone(), value.clone());
    }
    let mut text = serde_json::to_string(&Value::Object(line)).expect("serialize a JSON value");
    text.push('\n');
    text
}

#[derive(Debug, Clone)]
pub struct PerfLog {
    path: PathBuf,
    disk: DiskQueue,
}

impl PerfLog {
    /// `perf.log` in the config directory.
    pub fn in_dir(config_dir: &Path, disk: DiskQueue) -> Self {
        PerfLog { path: config_dir.join(PERF_LOG_NAME), disk }
    }

    /// Append one line; answers whether it was written. The write happens
    /// on the disk thread (lines of two requests cannot interleave).
    pub async fn append(&self, line: String) -> bool {
        let (done, wait) = oneshot::channel();
        let path = self.path.clone();
        self.disk.run(move || {
            let _ = done.send(append_line(&path, &line).is_ok());
        });
        wait.await.unwrap_or(false)
    }
}

/// Append `line` (which ends with its line feed) to the file at `path`.
///
/// A write that broke off halfway — a full disk — leaves a piece of a
/// line with no line feed at the end of the file. The next line must not
/// be glued to that piece: it then starts on a line of its own, and the
/// piece stays as the one unreadable line it is.
pub(crate) fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::OpenOptions::new().create(true).read(true).append(true).open(path)?;
    let mut bytes = Vec::with_capacity(line.len() + 1);
    if file.metadata()?.len() > 0 {
        let mut last = [0_u8; 1];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            bytes.push(b'\n');
        }
    }
    bytes.extend_from_slice(line.as_bytes());
    // One write: the line of another process cannot land inside this one.
    file.write_all(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_after_a_piece_left_by_a_failed_write_starts_on_its_own_line() {
        let dir = std::env::temp_dir().join(format!("bt-perf-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("perf.log");
        // A whole line, then the piece a write that broke off left behind.
        std::fs::write(&path, "{\"server_ts\":\"a\",\"n\":1}\n{\"server_ts\":").unwrap();
        append_line(&path, "{\"server_ts\":\"b\",\"n\":2}\n").unwrap();
        append_line(&path, "{\"server_ts\":\"c\",\"n\":3}\n").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, [
            "{\"server_ts\":\"a\",\"n\":1}",
            "{\"server_ts\":",
            "{\"server_ts\":\"b\",\"n\":2}",
            "{\"server_ts\":\"c\",\"n\":3}",
        ]);
        assert!(text.ends_with('\n'));
        // The whole lines read alone; only the piece does not.
        let readable = lines.iter().filter(|l| serde_json::from_str::<Value>(l).is_ok()).count();
        assert_eq!(readable, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_first_line_of_a_new_or_empty_file_gets_no_line_feed_before_it() {
        let dir = std::env::temp_dir().join(format!("bt-perf-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let fresh = dir.join("fresh.log");
        append_line(&fresh, "{\"n\":1}\n").unwrap();
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "{\"n\":1}\n");
        let empty = dir.join("empty.log");
        std::fs::write(&empty, "").unwrap();
        append_line(&empty, "{\"n\":1}\n").unwrap();
        append_line(&empty, "{\"n\":2}\n").unwrap();
        assert_eq!(std::fs::read_to_string(&empty).unwrap(), "{\"n\":1}\n{\"n\":2}\n");
        // A directory in the file's place: an error, nothing written.
        let taken = dir.join("taken.log");
        std::fs::create_dir(&taken).unwrap();
        assert!(append_line(&taken, "{\"n\":1}\n").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn object(text: &str) -> Map<String, Value> {
        match serde_json::from_str(text).unwrap() {
            Value::Object(map) => map,
            other => panic!("not an object: {other}"),
        }
    }

    #[test]
    fn a_line_is_the_body_stamped_with_the_servers_time_first() {
        assert_eq!(
            perf_line("2026-12-05T10:00:00.000+09:00", &object(r#"{"kind":"bt-perf","n":1,"a":{"z":1,"b":[1,2]}}"#)),
            "{\"server_ts\":\"2026-12-05T10:00:00.000+09:00\",\"kind\":\"bt-perf\",\"n\":1,\"a\":{\"z\":1,\"b\":[1,2]}}\n"
        );
        assert_eq!(perf_line("T", &object("{}")), "{\"server_ts\":\"T\"}\n");
        // The page cannot choose the stamp's place; its value wins, as
        // with Object.assign.
        assert_eq!(perf_line("T", &object(r#"{"x":1,"server_ts":"mine"}"#)), "{\"server_ts\":\"mine\",\"x\":1}\n");
        // A line break in the body cannot forge a second line.
        let line = perf_line("T", &object(r#"{"note":"a\nb\r\n{\"server_ts\":\"forged\"}"}"#));
        assert_eq!(line.matches('\n').count(), 1);
        assert!(line.ends_with("}\n"));
        assert_eq!(perf_line("T", &object(r#"{"日本語":"テスト"}"#)), "{\"server_ts\":\"T\",\"日本語\":\"テスト\"}\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lines_are_appended_in_order_and_a_failed_write_is_reported() {
        let dir = std::env::temp_dir().join(format!("bt-perf-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let disk = DiskQueue::start();
        let log = PerfLog::in_dir(&dir, disk.clone());
        std::fs::write(dir.join(PERF_LOG_NAME), "earlier\n").unwrap();
        assert!(log.append("one\n".into()).await);
        assert!(log.append("two\n".into()).await);
        assert_eq!(std::fs::read_to_string(dir.join(PERF_LOG_NAME)).unwrap(), "earlier\none\ntwo\n");

        // The directory is gone: reported, and the next one works again
        // once it is back.
        let missing = PerfLog::in_dir(&dir.join("not-there"), disk.clone());
        assert!(!missing.append("x\n".into()).await);
        // A directory in the file's place.
        let blocked = dir.join("blocked");
        std::fs::create_dir_all(blocked.join(PERF_LOG_NAME)).unwrap();
        assert!(!PerfLog::in_dir(&blocked, disk).append("x\n".into()).await);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
