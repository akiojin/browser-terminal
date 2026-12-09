//! The stage lines of the first read (Issue #124): the built product,
//! started on a small store, writes them to `perf.log` when it is asked to
//! by `BT_PERF_STAGES=1` — and writes nothing when it is not.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "stages-e2e-0123456789abcdef0123456789abcdef";

struct Product {
    child: Child,
    dir: PathBuf,
    port: u16,
}

impl Drop for Product {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// `GET path` with the token; the status and the body.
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

/// The product on a store of two sessions that had ended (no shell is
/// started for them) and one past session, serving.
fn started(name: &str, measuring: bool) -> Product {
    let dir = std::env::temp_dir().join(format!("bt-stages-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let port = free_port();
    std::fs::write(
        dir.join("config.toml"),
        format!("port = {port}\ntoken = \"{TOKEN}\"\nbind = \"127.0.0.1\"\ntray_enabled = false\npersist_sessions = true\n"),
    )
    .unwrap();
    // "PS> one\r\n", "PS> two\r\n", "PS> old\r\n"
    std::fs::write(
        dir.join("sessions.json"),
        r#"{"version":1,"sessions":[
            {"id":"aaaa1111","name":"shell-1","user_name":null,"cwd":null,"created_at":null,"alive":false,"scrollback":"UFM+IG9uZQ0K"},
            {"id":"bbbb2222","name":"shell-2","user_name":null,"cwd":null,"created_at":null,"alive":false,"scrollback":"UFM+IHR3bw0K"}
        ],"past_sessions":[
            {"id":"cccc3333","name":"shell-3","closed_at":"2099-01-01T00:00:00Z","scrollback":"UFM+IG9sZA0K"}
        ]}"#,
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_browser-terminal"));
    command
        .arg("--config")
        .arg(dir.join("config.toml"))
        .current_dir(&dir)
        .env("HOME", &dir)
        .env("USERPROFILE", &dir)
        .env("BT_NO_TRAY", "1")
        .env_remove("BT_PERF_STAGES")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if measuring {
        command.env("BT_PERF_STAGES", "1");
    }
    let product = Product { child: command.spawn().expect("start the product"), dir, port };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some((200, body)) = get(port, "/sessions") {
            assert_eq!(body.matches("\"id\"").count(), 2, "{body}");
            break;
        }
        assert!(Instant::now() < deadline, "the product did not start serving");
        std::thread::sleep(Duration::from_millis(50));
    }
    product
}

fn lines(dir: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(dir.join("perf.log"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("every line of perf.log is JSON"))
        .collect()
}

fn of_kind<'a>(lines: &'a [serde_json::Value], kind: &str) -> Vec<&'a serde_json::Value> {
    lines.iter().filter(|line| line["kind"] == kind).collect()
}

/// Rename a session: a change that is saved at once.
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

#[test]
fn asked_to_the_product_writes_the_stages_of_the_startup_and_of_a_save() {
    let product = started("on", true);

    // The startup: one line, written by the time sessions are answered.
    let all = lines(&product.dir);
    let startup = of_kind(&all, "bt-startup");
    assert_eq!(startup.len(), 1, "{all:?}");
    let startup = startup[0];
    assert!(startup["server_ts"].is_string());
    let store = std::fs::metadata(product.dir.join("sessions.json")).map(|m| m.len());
    // (Nothing was saved yet: the file is the one that was read.)
    assert_eq!(startup["store_bytes"].as_u64(), store.ok(), "{startup}");
    assert_eq!((startup["plan_sessions"].as_u64(), startup["plan_past_sessions"].as_u64()), (Some(2), Some(1)));
    // "PS> one\r\n" and its two likes: nine bytes each.
    assert_eq!(startup["plan_bytes"].as_u64(), Some(27));
    for stage in ["store_read_ms", "store_utf8_ms", "store_json_ms", "store_plan_ms", "store_stamp_ms", "restore_ms", "restore_cut_ms", "restore_transcript_ms"] {
        assert!(startup[stage].as_f64().is_some_and(|ms| ms >= 0.0), "{stage}: {startup}");
    }
    // In the order the start goes through them.
    let at = |name: &str| startup[name].as_f64().unwrap_or_else(|| panic!("{name}: {startup}"));
    assert!(at("at_config_loaded_ms") <= at("at_store_planned_ms"));
    assert!(at("at_store_planned_ms") <= at("at_bound_ms"));
    assert!(at("at_bound_ms") <= at("at_restored_ms"));
    // No shell was started for sessions that had ended.
    assert!(startup.get("restore_shells_ms").is_none(), "{startup}");

    // The first save writes what `sessions.json` held in the split
    // layout: every history, whole (the copy in the coordinator, the
    // write in the disk thread).
    wait_for("the first save is measured", || !of_kind(&lines(&product.dir), "bt-save").is_empty());
    let all = lines(&product.dir);
    let save = of_kind(&all, "bt-save")[0];
    assert_eq!((save["sessions"].as_u64(), save["past_sessions"].as_u64()), (Some(2), Some(1)), "{save}");
    assert_eq!((save["rewritten"].as_u64(), save["appended"].as_u64()), (Some(3), Some(0)), "{save}");
    assert!(save["rewritten_bytes"].as_u64().is_some_and(|n| n > 27), "the histories and their restore markers: {save}");
    assert!(save["index_bytes"].as_u64().is_some_and(|n| n > 0));
    assert!(save["write_ms"].as_f64().is_some_and(|ms| ms >= 0.0), "{save}");

    // A save after it brings what changed: here a name, and no history.
    rename(product.port, "aaaa1111", "renamed");
    wait_for("the second save is measured", || of_kind(&lines(&product.dir), "bt-save").len() >= 2);
    let all = lines(&product.dir);
    let save = of_kind(&all, "bt-save")[1];
    assert_eq!((save["brought_bytes"].as_u64(), save["rewritten"].as_u64(), save["appended"].as_u64()), (Some(0), Some(0), Some(0)), "{save}");
    let snapshot = of_kind(&all, "bt-snapshot");
    assert!(!snapshot.is_empty() && snapshot[0]["copy_ms"].as_f64().is_some(), "{all:?}");
    assert_eq!(of_kind(&all, "bt-startup").len(), 1, "the startup is written once");
}

#[test]
fn not_asked_the_product_measures_nothing_and_writes_no_perf_log() {
    let product = started("off", false);
    let one = std::fs::read(product.dir.join("sessions.json")).unwrap();
    rename(product.port, "aaaa1111", "renamed");
    // The save has happened: the store holds the new name — in its
    // index; `sessions.json` is as it was read (BT-003 FR-45).
    wait_for("the rename is saved", || {
        std::fs::read_to_string(product.dir.join("sessions.index.json")).is_ok_and(|text| text.contains("renamed"))
    });
    assert_eq!(std::fs::read(product.dir.join("sessions.json")).unwrap(), one);
    assert!(!product.dir.join("perf.log").exists());
}
