//! S5 spike: shared session runner for the two Rust harnesses. A backend
//! supplies a PTY (write / resize / exit status / close) and a reader for its
//! output; this module drives the fixed session with fixed delays and records
//! the raw bytes, where each step began in the stream, every read chunk, and
//! how the stream ended. The Node harness (pty-node.js) mirrors this file.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub trait Pty {
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    fn resize(&mut self, cols: u16, rows: u16) -> std::io::Result<()>;
    /// Exit code once the shell process has exited.
    fn try_exit(&mut self) -> Option<u32>;
    /// Close the pseudoconsole (after which the reader should reach EOF).
    fn close(&mut self);
    /// Forcibly end the shell process this backend started.
    fn kill(&mut self);
    fn pid(&self) -> u32;
    /// Free-form facts about how the PTY was created (flags etc.).
    fn facts(&self) -> String;
}

#[derive(Default)]
struct Shared {
    bytes: Vec<u8>,
    chunks: Vec<(u128, usize, usize)>, // (ms since start, offset, length)
    eof_ms: Option<u128>,
    read_error: Option<String>,
}

fn size(payload: &str) -> (u16, u16) {
    let (c, r) = payload.split_once('x').expect("COLSxROWS");
    (c.parse().expect("cols"), r.parse().expect("rows"))
}

fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Run one session. `spawn` creates the PTY at the given size and returns the
/// backend plus a reader for its output.
pub fn run(
    harness: &str,
    session_path: &str,
    out_prefix: &str,
    answer_dsr: bool,
    spawn: impl FnOnce(u16, u16) -> (Box<dyn Pty>, Box<dyn Read + Send>),
) {
    let text = std::fs::read_to_string(session_path).expect("read session file");
    let steps: Vec<Vec<&str>> = text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| l.splitn(4, '|').collect())
        .collect();
    assert_eq!(steps[0][2], "spawn", "the first step must be spawn");

    let shared = Arc::new(Mutex::new(Shared::default()));
    let t0 = Instant::now();
    let (cols, rows) = size(steps[0][3]);
    let (mut pty, mut reader) = spawn(cols, rows);
    {
        let shared = shared.clone();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut s = shared.lock().unwrap();
                        let off = s.bytes.len();
                        s.bytes.extend_from_slice(&buf[..n]);
                        s.chunks.push((t0.elapsed().as_millis(), off, n));
                    }
                    Err(e) => {
                        shared.lock().unwrap().read_error = Some(format!("{e}"));
                        break;
                    }
                }
            }
            shared.lock().unwrap().eof_ms = Some(t0.elapsed().as_millis());
        });
    }
    let len = |s: &Arc<Mutex<Shared>>| s.lock().unwrap().bytes.len();

    // Wait `ms`, in 10 ms ticks, counting cursor-position requests (ESC[6n)
    // that arrive and, only when asked to, answering them.
    let mut scanned = 0usize;
    let mut dsr_seen: Vec<(u128, usize)> = Vec::new();
    let mut dsr_answered = 0u32;
    let mut write_errors: Vec<String> = Vec::new();
    let mut wait = |ms: u64, pty: &mut Box<dyn Pty>| {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            let found: Vec<usize> = {
                let s = shared.lock().unwrap();
                let from = scanned.saturating_sub(3);
                let hits = s.bytes[from..].windows(4).enumerate().filter(|(_, w)| *w == b"\x1b[6n").map(|(i, _)| from + i).filter(|&o| o + 4 > scanned).collect();
                scanned = s.bytes.len();
                hits
            };
            for off in found {
                dsr_seen.push((t0.elapsed().as_millis(), off));
                if answer_dsr {
                    let _ = pty.write_all(b"\x1b[1;1R");
                    dsr_answered += 1;
                }
            }
            if Instant::now() >= end {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    let mut marks: Vec<String> = Vec::new();
    for step in &steps {
        let (name, delay, action, payload) = (step[0], step[1].parse::<u64>().expect("delay"), step[2], step[3]);
        marks.push(format!(
            "{{\"name\":{},\"action\":{},\"t_ms\":{},\"offset\":{}}}",
            json_str(name),
            json_str(action),
            t0.elapsed().as_millis(),
            len(&shared)
        ));
        let result = match action {
            "spawn" => Ok(()),
            "type" => pty.write_all(format!("{payload}\r").as_bytes()),
            "resize" => {
                let (c, r) = size(payload);
                pty.resize(c, r)
            }
            other => panic!("unknown action {other}"),
        };
        if let Err(e) = result {
            write_errors.push(format!("{name}: {e}"));
        }
        wait(delay, &mut pty);
    }

    // End of stream: wait for the shell to exit (10 s), then see whether the
    // stream ends by itself (3 s), then close the pseudoconsole and drain (5 s).
    let mut exit_code = None;
    let exit_wait = Instant::now();
    while exit_code.is_none() && exit_wait.elapsed() < Duration::from_secs(10) {
        exit_code = pty.try_exit();
        wait(10, &mut pty);
    }
    let killed = exit_code.is_none();
    if killed {
        pty.kill();
    }
    let (exit_ms, offset_at_exit) = (t0.elapsed().as_millis(), len(&shared));
    let own_eof_wait = Instant::now();
    while shared.lock().unwrap().eof_ms.is_none() && own_eof_wait.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let eof_before_close = shared.lock().unwrap().eof_ms;
    let (close_ms, offset_at_close) = (t0.elapsed().as_millis(), len(&shared));
    pty.close();
    let drain = Instant::now();
    while shared.lock().unwrap().eof_ms.is_none() && drain.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }

    let s = shared.lock().unwrap();
    std::fs::write(format!("{out_prefix}.bin"), &s.bytes).expect("write .bin");
    let chunks: String = s.chunks.iter().map(|(t, o, n)| format!("t_ms={t} offset={o} len={n}\n")).collect();
    std::fs::write(format!("{out_prefix}.chunks.txt"), chunks).expect("write chunks");
    let sha: String = Sha256::digest(&s.bytes).iter().map(|b| format!("{b:02x}")).collect();
    let opt = |v: Option<u128>| v.map(|x| x.to_string()).unwrap_or_else(|| "null".into());
    let dsr: Vec<String> = dsr_seen.iter().map(|(t, o)| format!("{{\"t_ms\":{t},\"offset\":{o}}}")).collect();
    let summary = format!(
        "{{\n  \"harness\": {},\n  \"session\": {},\n  \"facts\": {},\n  \"shell_pid\": {},\n  \"bytes\": {},\n  \"sha256\": \"{sha}\",\n  \"chunks\": {},\n  \"steps\": [\n    {}\n  ],\n  \"cursor_position_requests_seen\": [{}],\n  \"cursor_position_requests_answered\": {dsr_answered},\n  \"write_errors\": [{}],\n  \"exit_code\": {},\n  \"killed_by_harness\": {killed},\n  \"exit_detected_ms\": {exit_ms},\n  \"offset_at_exit\": {offset_at_exit},\n  \"stream_ended_by_itself_ms\": {},\n  \"close_called_ms\": {close_ms},\n  \"offset_at_close\": {offset_at_close},\n  \"eof_ms\": {},\n  \"bytes_after_exit\": {},\n  \"bytes_after_close\": {},\n  \"read_error\": {}\n}}\n",
        json_str(harness),
        json_str(session_path),
        json_str(&pty.facts()),
        pty.pid(),
        s.bytes.len(),
        s.chunks.len(),
        marks.join(",\n    "),
        dsr.join(","),
        write_errors.iter().map(|e| json_str(e)).collect::<Vec<_>>().join(","),
        exit_code.map(|c| c.to_string()).unwrap_or_else(|| "null".into()),
        opt(eof_before_close),
        opt(s.eof_ms),
        s.bytes.len() - offset_at_exit,
        s.bytes.len() - offset_at_close,
        s.read_error.as_deref().map(json_str).unwrap_or_else(|| "null".into()),
    );
    std::fs::write(format!("{out_prefix}.json"), &summary).expect("write summary");
    println!("{harness} bytes={} sha256={} exit_code={exit_code:?} killed={killed} dsr_seen={} eof_before_close={}", s.bytes.len(), &sha[..12], dsr_seen.len(), eof_before_close.is_some());
}
