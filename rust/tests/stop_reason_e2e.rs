//! Why the server stopped (Issue #134; BT-006 FR-9, AC-35): the built
//! product, asked to stop by a signal, says in its audit log which signal
//! it was and which process sent it, before it closes its sessions.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "stop-reason-e2e-0123456789abcdef0123456789";

struct Product {
    child: Child,
    dir: PathBuf,
}

impl Drop for Product {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn answers(port: u16, method: &str, path: &str) -> bool {
    let ask = || -> std::io::Result<String> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))?;
        stream.set_read_timeout(Some(Duration::from_secs(20)))?;
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer)?;
        Ok(answer)
    };
    ask().is_ok_and(|answer| answer.starts_with("HTTP/1.1 200"))
}

/// The product, serving with one tab open.
fn product(tag: &str) -> Product {
    let dir = std::env::temp_dir().join(format!("bt-stop-reason-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "port = {port}\ntoken = \"{TOKEN}\"\nbind = \"127.0.0.1\"\nshell = \"/bin/sh\"\ntray_enabled = false\n\
             persist_sessions = true\napi_enabled = true\n"
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_browser-terminal"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .current_dir(&dir)
        .env("HOME", &dir)
        .env("BT_NO_TRAY", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the product");
    let product = Product { child, dir };
    let deadline = Instant::now() + Duration::from_secs(60);
    while !answers(port, "GET", "/sessions") {
        assert!(Instant::now() < deadline, "the product did not start serving");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(answers(port, "POST", "/api/sessions"), "a tab");
    product
}

#[test]
fn a_stop_by_a_signal_is_recorded_with_the_signal_and_its_sender() {
    for (name, signal) in [("SIGTERM", libc::SIGTERM), ("SIGINT", libc::SIGINT), ("SIGHUP", libc::SIGHUP)] {
        let mut product = product(name);
        // Nobody reads its output any more, as after the terminal it was
        // started in went away: that must not cut the stop short.
        drop(product.child.stdout.take());
        // SAFETY: a plain call; the child is not reaped yet.
        assert_eq!(unsafe { libc::kill(product.child.id() as i32, signal) }, 0);
        let status = product.child.wait().unwrap();
        assert_eq!(status.code(), Some(0), "{name}: {status}");
        let log = std::fs::read_to_string(product.dir.join("audit.log")).expect("audit.log");
        let stop = format!("\tsession=server\tvia=server\tserver stopping: {name} from pid {} (", std::process::id());
        let lines: Vec<_> = log.lines().collect();
        let said = lines.iter().position(|line| line.contains(&stop)).unwrap_or_else(|| panic!("{name}: no {stop:?} in\n{log}"));
        let closed = lines.iter().position(|line| line.contains("session closed: server stopped")).expect("the tab's own line");
        assert!(said < closed, "{name}: the reason comes first\n{log}");
        assert_eq!(log.matches("server stopping:").count(), 1, "{log}");
        println!("{}", lines[said]);
    }
}
