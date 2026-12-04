//! successor <cell>: self-record, then serve `ok pid=<pid>` on 127.0.0.1:17937
//! and append a heartbeat every 2 s (the first one right after the bind).

use s2::{append, describe_error, identity, now_ms};
use std::io::Write;
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

fn main() {
    let cell = std::env::args().nth(1).unwrap_or_else(|| "-".into());
    let pid = std::process::id();
    append("successor-self.log", &format!("t={} cell={cell} {}", now_ms(), identity()));
    let listener = match TcpListener::bind("127.0.0.1:17937") {
        Ok(l) => l,
        Err(e) => {
            let why = describe_error(&e);
            append("successor-self.log", &format!("t={} cell={cell} pid={pid} bind_error {why}", now_ms()));
            std::process::exit(2);
        }
    };
    let hb_cell = cell.clone();
    thread::spawn(move || loop {
        append("successor-heartbeat.log", &format!("t={} cell={hb_cell} pid={pid}", now_ms()));
        thread::sleep(Duration::from_secs(2));
    });
    for mut stream in listener.incoming().flatten() {
        let _ = stream.write_all(format!("ok pid={pid}\n").as_bytes());
    }
}
