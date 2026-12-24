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
    spawned(dir, port, measuring, 2)
}

/// The product, started on the config directory `dir` as it is, and
/// serving its `sessions` sessions.
fn spawned(dir: PathBuf, port: u16, measuring: bool, sessions: usize) -> Product {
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
            assert_eq!(body.matches("\"id\"").count(), sessions, "{body}");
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

/// Issue #124's targets, at a size CI can carry (the 100 MB numbers are
/// taken with `tests/bench/first-read.js`): a store of 14 MB — a tab that
/// ended inside a full-screen program (8 MB), a tab of ordinary lines, and
/// thirty closed tabs — is started as after an update, on the index and
/// the history files the start before wrote.
///
/// What is checked is what makes the times what they are, not the times
/// (but for one generous bound): this start reads the index and not
/// `sessions.json`; it reads no history of a closed tab (one of them is
/// gone, and nothing notices); the save after it brings what the new shell
/// printed and writes no history anew; a rename brings nothing.
#[test]
fn a_start_on_a_large_split_store_reads_what_it_needs_and_a_save_brings_what_is_new() {
    use base64::Engine;
    const PAST: usize = 30;
    const PAST_BYTES: usize = 200 * 1024;
    let dir = std::env::temp_dir().join(format!("bt-stages-large-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let port = free_port();
    std::fs::write(
        dir.join("config.toml"),
        format!("port = {port}\ntoken = \"{TOKEN}\"\nbind = \"127.0.0.1\"\ntray_enabled = false\npersist_sessions = true\n"),
    )
    .unwrap();
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let lines_of = |len: usize, tag: &str| {
        let mut text = Vec::with_capacity(len + 64);
        let mut n = 0;
        while text.len() < len {
            n += 1;
            text.extend_from_slice(format!("{tag}-{n:07} compiling module::path::item\r\n").as_bytes());
        }
        text
    };
    // The full-screen program: the entry of the alt screen, and frames.
    let mut alt = b"\x1b[?1049h\x1b[H\x1b[2J".to_vec();
    let mut frame = 0;
    while alt.len() < 8 * 1024 * 1024 {
        frame += 1;
        for row in 1..=30 {
            alt.extend_from_slice(format!("\x1b[{row};1H\x1b[2Kframe-{frame} row {row} working").as_bytes());
        }
    }
    {
        let mut store = std::io::BufWriter::new(std::fs::File::create(dir.join("sessions.json")).unwrap());
        write!(store, "{{\"version\":1,\"sessions\":[").unwrap();
        write!(store, "{{\"id\":\"aaaa1111\",\"name\":\"full screen\",\"user_name\":null,\"cwd\":null,\"created_at\":null,\"alive\":false,\"scrollback\":\"{}\"}},", encode(&alt)).unwrap();
        write!(store, "{{\"id\":\"bbbb2222\",\"name\":\"lines\",\"user_name\":null,\"cwd\":null,\"created_at\":null,\"alive\":true,\"scrollback\":\"{}\"}}", encode(&lines_of(200 * 1024, "open"))).unwrap();
        write!(store, "],\"past_sessions\":[").unwrap();
        for i in 0..PAST {
            let comma = if i + 1 < PAST { "," } else { "" };
            write!(store, "{{\"id\":\"past{i:04}\",\"name\":\"closed-{i}\",\"closed_at\":\"2099-01-01T00:00:00Z\",\"scrollback\":\"{}\"}}{comma}", encode(&lines_of(PAST_BYTES, "past")[..PAST_BYTES])).unwrap();
        }
        write!(store, "]}}").unwrap();
    }
    let one = std::fs::metadata(dir.join("sessions.json")).unwrap();
    let (one_len, one_written) = (one.len(), one.modified().unwrap());
    let history = dir.join("history");
    let written = |name: &str| std::fs::metadata(history.join(name)).unwrap().modified().unwrap();

    // The start that reads `sessions.json` and writes the split store.
    {
        let mut first = spawned(dir.clone(), port, true, 2);
        wait_for("the first start saves", || !of_kind(&lines(&first.dir), "bt-save").is_empty() && first.dir.join("sessions.index.json").exists());
        // (The new shell's first lines are saved a moment after them.)
        std::thread::sleep(Duration::from_millis(2500));
        // Ended, and the directory stays (dropping a `Product` removes it).
        let _ = first.child.kill();
        let _ = first.child.wait();
        std::mem::forget(first);
    }
    assert!(history.join("open-aaaa1111.log").is_file() && history.join("past-past0000.log").is_file());
    assert!(std::fs::metadata(history.join("open-aaaa1111.log")).unwrap().len() >= 8 * 1024 * 1024, "the full-screen program's history is kept whole");
    let alt_len = std::fs::metadata(history.join("open-aaaa1111.log")).unwrap().len();
    let past_written = written("past-past0001.log");
    // One closed tab's history goes away behind the product's back.
    std::fs::remove_file(history.join("past-past0000.log")).unwrap();
    std::fs::remove_file(dir.join("perf.log")).unwrap();

    // The start that every later start is like.
    let asked = Instant::now();
    let product = spawned(dir.clone(), port, true, 2);
    let served = asked.elapsed();
    let all = lines(&product.dir);
    let startup = of_kind(&all, "bt-startup")[0];
    assert!(startup["store_split_read_ms"].as_f64().is_some(), "the index was not read: {startup}");
    assert!(startup.get("store_json_ms").is_none() && startup.get("store_read_ms").is_none(), "sessions.json was read again: {startup}");
    assert!(startup["restore_cut_ms"].as_f64().is_none_or(|ms| ms < 50.0), "the history was read to find its cut: {startup}");
    // Generous, and still far below what reading 14 MB of JSON and base64
    // in this build takes: the product serves its list.
    assert!(served < Duration::from_secs(5), "the start took {served:?}");
    // The closed tabs are all listed, with their sizes — the one whose
    // history is gone as well: no history of a closed tab was looked at.
    let (status, past) = get(port, "/past-sessions").expect("the past sessions");
    assert_eq!(status, 200);
    assert_eq!(past.matches("\"id\"").count(), PAST, "{}", &past[..past.len().min(400)]);
    assert_eq!(past.matches(&format!("\"bytes\":{PAST_BYTES}")).count(), PAST, "the sizes come from the index");

    // The save after the start: what the new shell printed, appended —
    // not the megabytes that are in the store already.
    wait_for("the save after the start", || !of_kind(&lines(&product.dir), "bt-save").is_empty());
    let all = lines(&product.dir);
    let save = of_kind(&all, "bt-save")[0];
    assert_eq!((save["sessions"].as_u64(), save["past_sessions"].as_u64()), (Some(2), Some(PAST as u64)), "{save}");
    assert_eq!((save["rewritten"].as_u64(), save["rewritten_bytes"].as_u64()), (Some(0), Some(0)), "a history was written anew: {save}");
    assert!(save["brought_bytes"].as_u64().is_some_and(|n| n < 64 * 1024), "the save brought more than what is new: {save}");
    // A rename: nothing of any history. (What the new shell prints comes
    // when it comes, and may be in the same save. Then the next one tells.)
    let mut saves = Vec::new();
    for n in 1.. {
        let before = of_kind(&lines(&product.dir), "bt-save").len();
        rename(port, "bbbb2222", &format!("renamed {n}"));
        wait_for("the save of the rename", || of_kind(&lines(&product.dir), "bt-save").len() > before);
        let all = lines(&product.dir);
        let save = of_kind(&all, "bt-save")[before];
        assert_eq!((save["rewritten"].as_u64(), save["rewritten_bytes"].as_u64()), (Some(0), Some(0)), "{save}");
        assert!(save["brought_bytes"].as_u64().is_some_and(|n| n < 64 * 1024), "the rename brought more than what is new: {save}");
        let brought = (save["brought_bytes"].as_u64(), save["appended"].as_u64());
        saves.push(brought);
        if brought == (Some(0), Some(0)) {
            break;
        }
        assert!(n < 20, "every rename brought something: {saves:?}");
        std::thread::sleep(Duration::from_millis(500));
    }
    // The full-screen program's history got this start's restore marker
    // appended, and nothing else; a closed tab's history file was not
    // written; and `sessions.json` is the file it was.
    let grown = std::fs::metadata(history.join("open-aaaa1111.log")).unwrap().len() - alt_len;
    assert!((1..1024).contains(&grown), "the history of 8 MB grew by {grown} bytes");
    assert_eq!(written("past-past0001.log"), past_written);
    assert!(!history.join("past-past0000.log").exists(), "the history that was gone was written from nothing");
    let one = std::fs::metadata(dir.join("sessions.json")).unwrap();
    assert_eq!((one.len(), one.modified().unwrap()), (one_len, one_written), "sessions.json was written");
}
