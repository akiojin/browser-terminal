//! What the built product does with a store of a format it does not know
//! (Issue #140): the version before, started on the store of the version
//! after — a way back that was taken.
//!
//! The index of the next format is not read. The product starts from
//! `sessions.json` as it was when the index took over from it, and the
//! index and the history files are moved aside whole: not one byte of a
//! history is cut or removed, however long it is.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "store-format-e2e-0123456789abcdef0123456789abcdef";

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

fn get(port: u16, path: &str) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    write!(stream, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n").ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    let status = answer.split_whitespace().nth(1)?.parse().ok()?;
    let body = answer.split_once("\r\n\r\n").map(|(_, body)| body.to_string()).unwrap_or_default();
    Some((status, body))
}

fn rename(port: u16, id: &str, name: &str) {
    let body = format!("{{\"name\":\"{name}\"}}");
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        stream,
        "PATCH /sessions/{id} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The product, started on the config directory `dir` as it is.
fn started(dir: &Path, port: u16) -> Product {
    let child = Command::new(env!("CARGO_BIN_EXE_browser-terminal"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("BT_NO_TRAY", "1")
        .env_remove("BT_PERF_STAGES")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the product");
    let product = Product { child, dir: dir.to_path_buf() };
    let deadline = Instant::now() + Duration::from_secs(60);
    while !matches!(get(port, "/sessions"), Some((200, _))) {
        assert!(Instant::now() < deadline, "the product did not start serving");
        std::thread::sleep(Duration::from_millis(50));
    }
    product
}

/// The index this version wrote.
fn own_index(dir: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(dir.join("sessions.index.json")).ok()?).ok()
}

/// The files of `dir` whose name starts with `prefix`.
fn named(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name().unwrap().to_string_lossy().starts_with(prefix))
        .collect();
    found.sort();
    found
}

#[test]
fn a_store_of_the_next_format_is_not_read_and_is_set_aside_whole() {
    let next = browser_terminal::split::FORMAT + 1;
    let dir = std::env::temp_dir().join(format!("bt-store-format-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("history")).unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    std::fs::write(
        dir.join("config.toml"),
        format!("port = {port}\ntoken = \"{TOKEN}\"\nbind = \"127.0.0.1\"\ntray_enabled = false\npersist_sessions = true\n"),
    )
    .unwrap();
    // `sessions.json`, as it was when the index took over: one tab that
    // had ended ("PS> one\r\n"), before it was renamed and went on.
    std::fs::write(
        dir.join("sessions.json"),
        r#"{"version":1,"sessions":[{"id":"aaaa1111","name":"shell-1","user_name":"then","cwd":null,"created_at":null,"alive":false,"scrollback":"UFM+IG9uZQ0K"}],"past_sessions":[]}"#,
    )
    .unwrap();
    // The store of the next format: the index, its backup, and histories
    // far longer than what this version keeps of one (256 KiB) — an open
    // tab's of 3 MiB, a closed tab's of 1 MiB.
    let history = |len: usize, tag: &str| {
        let mut bytes = b"BTHIST1\n".to_vec();
        bytes.extend_from_slice(&0u64.to_le_bytes());
        let mut n = 0;
        while bytes.len() < 16 + len {
            n += 1;
            bytes.extend_from_slice(format!("{tag} line {n:07}\r\n").as_bytes());
        }
        bytes
    };
    let (open, past) = (history(3 * 1024 * 1024, "open"), history(1024 * 1024, "past"));
    std::fs::write(dir.join("history").join("open-aaaa1111.log"), &open).unwrap();
    std::fs::write(dir.join("history").join("past-cccc3333.log"), &past).unwrap();
    let index = format!(
        r#"{{"version":{next},"migrated_from":null,"sessions":[{{"id":"aaaa1111","name":"shell-1","user_name":"now","cwd":null,"created_at":null,"alive":false,"history":{{"file":"open-aaaa1111.log","start":0,"end":{},"something_new":[1,2,3]}}}}],"past_sessions":[{{"id":"cccc3333","name":"shell-3","closed_at":"2099-01-01T00:00:00Z","history":{{"file":"past-cccc3333.log","bytes":{}}}}}]}}"#,
        open.len() - 16,
        past.len() - 16
    );
    std::fs::write(dir.join("sessions.index.json"), &index).unwrap();
    std::fs::write(dir.join("sessions.index.json.bak"), &index).unwrap();

    let product = started(&dir, port);
    // It starts from `sessions.json`: the tab under the name it had then,
    // and no closed tab.
    let (_, sessions) = get(port, "/sessions").unwrap();
    assert!(sessions.contains("\"aaaa1111\"") && sessions.contains("\"then\"") && !sessions.contains("\"now\""), "{sessions}");
    let (_, closed) = get(port, "/past-sessions").unwrap();
    assert!(!closed.contains("cccc3333"), "{closed}");
    // Its own saves go on, in its own format, in files of their own.
    rename(port, "aaaa1111", "after");
    wait_for("this version's index", || {
        own_index(&dir).is_some_and(|index| index["version"] == next - 1 && index["sessions"][0]["user_name"] == "after")
    });
    std::thread::sleep(Duration::from_millis(1500)); // past the save timer, and one more save's clean-up
    rename(port, "aaaa1111", "after-2");
    wait_for("the save after", || own_index(&dir).is_some_and(|index| index["sessions"][0]["user_name"] == "after-2"));
    product_stopped(product);

    // What the next format had written is all there, byte for byte, moved
    // aside under a name that says when.
    let aside = named(&dir, "history.stale-");
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(std::fs::read(aside[0].join("open-aaaa1111.log")).unwrap(), open, "the open tab's history was cut or changed");
    assert_eq!(std::fs::read(aside[0].join("past-cccc3333.log")).unwrap(), past, "the closed tab's history was cut or changed");
    // (The index it could not read goes where an unreadable one goes.)
    let index_aside = named(&dir, "sessions.index.json.corrupt-");
    assert_eq!(index_aside.len(), 1, "{index_aside:?}");
    assert_eq!(std::fs::read_to_string(&index_aside[0]).unwrap(), index);
    let bak_aside = named(&dir, "sessions.index.json.bak.stale-");
    assert_eq!(bak_aside.len(), 1, "{bak_aside:?}");
    assert_eq!(std::fs::read_to_string(&bak_aside[0]).unwrap(), index);
    // This version's own history of the tab is the short one it read.
    let own = std::fs::read(dir.join("history").join("open-aaaa1111.log")).unwrap();
    assert!(own.len() < 4096 && own[16..].starts_with(b"PS> one\r\n"), "{} bytes", own.len());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The product, ended; its directory stays for the test to look at.
fn product_stopped(mut product: Product) {
    let _ = product.child.kill();
    let _ = product.child.wait();
    std::mem::forget(product);
}
