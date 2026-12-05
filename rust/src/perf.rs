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
            let written = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| file.write_all(line.as_bytes()));
            let _ = done.send(written.is_ok());
        });
        wait.await.unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
