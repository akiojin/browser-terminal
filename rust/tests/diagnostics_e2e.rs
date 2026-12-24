//! What the tray shows for developers about the running product (BT-005
//! FR-25, AC-18; Issue #223): the built product, its values compared with
//! what the system, the disk and this test's own connections say.
//!
//! There is no icon where tests run: the submenu is read from
//! `BT_DEBUG_TRAY_DEVELOPER`, and picks are made through
//! `BT_DEBUG_TRAY_PICKS` (debug builds).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const TOKEN: &str = "diagnostics-e2e-0123456789abcdef0123456789";
const MIB: f64 = 1024.0 * 1024.0;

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

impl Product {
    /// On a store with one tab that had ended (no shell is started for
    /// it) and 3 MiB of history. Developer mode is off.
    fn start() -> Product {
        let dir = std::env::temp_dir().join(format!("bt-diagnostics-e2e-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("history")).unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        std::fs::write(dir.join("config.toml"), format!("port = {port}\ntoken = \"{TOKEN}\"\nbind = \"127.0.0.1\"\n")).unwrap();
        let history = "0123456789 compiling module::path\r\n".repeat(90_000);
        let mut file = b"BTHIST1\n".to_vec();
        file.extend_from_slice(&0u64.to_le_bytes());
        file.extend_from_slice(history.as_bytes());
        std::fs::write(dir.join("history").join("open-aaaa1111.log"), &file).unwrap();
        std::fs::write(
            dir.join("sessions.index.json"),
            format!(
                r#"{{"version":{},"migrated_from":null,"sessions":[{{"id":"aaaa1111","name":"shell-1","user_name":null,"cwd":null,"created_at":null,"alive":false,"history":{{"file":"open-aaaa1111.log","from":0,"start":0,"end":{}}}}}],"past_sessions":[]}}"#,
                browser_terminal::split::FORMAT,
                history.len()
            ),
        )
        .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_browser-terminal"))
            .arg("--config")
            .arg(dir.join("config.toml"))
            .current_dir(&dir)
            .env("HOME", &dir)
            .env("USERPROFILE", &dir)
            .env("BT_NO_TRAY", "1")
            .env("BT_DEBUG_TRAY_PICKS", dir.join("picks"))
            .env("BT_DEBUG_TRAY_DEVELOPER", dir.join("developer"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the product");
        let product = Product { child, dir, port };
        wait_for("the product to serve", || product.sessions().is_some());
        product
    }

    fn pick(&self, name: &str) {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("picks")).unwrap();
        file.write_all(format!("{name}\n").as_bytes()).unwrap();
    }

    fn shown_file(&self) -> PathBuf {
        self.dir.join("developer")
    }

    /// The submenu as it is; empty while it is not in the menu.
    fn shown(&self) -> Vec<String> {
        std::fs::read_to_string(self.shown_file()).unwrap_or_default().lines().map(str::to_string).collect()
    }

    fn shows(&self, title: &str) -> bool {
        self.shown().iter().any(|line| line == title)
    }

    /// What stands after `name: ` in the submenu. (The file may be read in
    /// the middle of being written: then once more.)
    fn value(&self, name: &str) -> String {
        let mut value = None;
        wait_for(name, || {
            value = self.shown().iter().find_map(|line| line.strip_prefix(name)?.strip_prefix(": ").map(str::to_string));
            value.is_some()
        });
        value.unwrap()
    }

    /// `GET /sessions`; `None` while it does not answer 200.
    fn sessions(&self) -> Option<String> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(20))).ok()?;
        write!(stream, "GET /sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n").ok()?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).ok()?;
        answer.starts_with("HTTP/1.1 200").then_some(answer)
    }

    /// A page: a WebSocket connection to `session`. Dropped, it is closed.
    fn connect(&self, session: &str) -> TcpStream {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        write!(
            stream,
            "GET /ws?token={TOKEN}&session={session} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            self.port
        )
        .unwrap();
        let mut head = [0u8; 12];
        stream.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"HTTP/1.1 101");
        stream
    }

    /// The store's files, added up here.
    fn stored(&self) -> u64 {
        let size = |path: &Path| std::fs::metadata(path).map_or(0, |meta| meta.len());
        let beside = ["sessions.json", "sessions.json.bak", "sessions.index.json", "sessions.index.json.bak", "sessions.index.json.before-default-group"];
        let history = std::fs::read_dir(self.dir.join("history")).unwrap().map(|entry| size(&entry.unwrap().path()));
        beside.iter().map(|name| size(&self.dir.join(name))).chain(history).sum()
    }
}

/// Issue #400: a browser keeps its connection open. The server that was does
/// not go on answering it: it has no sessions any more.
#[test]
fn a_connection_that_is_kept_open_ends_with_the_server() {
    let product = Product::start();
    let mut browser = TcpStream::connect(("127.0.0.1", product.port)).unwrap();
    browser.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    write!(browser, "GET /version HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let mut some = [0; 4096];
    assert!(browser.read(&mut some).unwrap() > 0);
    product.pick("stop");
    while browser.read(&mut some).expect("it is still open") > 0 {}
    wait_for("the server to be stopped", || TcpStream::connect(("127.0.0.1", product.port)).is_err());
    product.pick("start");
    wait_for("the server again", || product.sessions().is_some());
    product.pick("quit");
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "waited in vain for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The memory of `pid` in bytes as another program sees it: the resident
/// size (Windows: the working set), and on Windows the private bytes.
fn seen_from_outside(pid: u32) -> Vec<f64> {
    let output = if cfg!(windows) {
        let ask = format!("$p = Get-Process -Id {pid}; \"$($p.WorkingSet64) $($p.PrivateMemorySize64)\"");
        Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", &ask]).output()
    } else {
        Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]).output()
    }
    .expect("ask the system");
    let unit = if cfg!(windows) { 1.0 } else { 1024.0 };
    let numbers: Vec<f64> = String::from_utf8_lossy(&output.stdout).split_ascii_whitespace().map(|n| n.parse::<f64>().unwrap() * unit).collect();
    assert_eq!(numbers.len(), if cfg!(windows) { 2 } else { 1 }, "{output:?}");
    numbers
}

/// The numbers in front of `MiB`, in bytes.
fn mebibytes(shown: &str) -> Vec<f64> {
    shown.split(", ").map(|part| part.split(" MiB").next().unwrap().parse::<f64>().unwrap() * MIB).collect()
}

#[test]
fn the_submenu_for_developers_shows_what_is_the_case() {
    let started = Instant::now();
    let mut product = Product::start();
    let first = product.connect("aaaa1111");

    // Off: no submenu, whatever happens, and nobody writes it.
    assert_eq!(product.shown(), Vec::<String>::new());

    // On: the values are there, without a restart.
    product.pick("channel");
    let mut shown = Vec::new();
    wait_for("the values", || {
        shown = product.shown();
        shown.len() > 5 && shown[1] == "Sessions: 1 open (0 running)"
    });
    let names: Vec<&str> = shown.iter().map(|line| line.split(':').next().unwrap()).collect();
    assert_eq!(names[..5], ["Uptime", "Sessions", "Store", "Memory", "Connected clients"]);
    assert_eq!(product.value("Connected clients"), "1");
    // (Seconds, in the first minute.)
    let uptime = product.value("Uptime");
    if let Some(seconds) = uptime.strip_suffix(" s") {
        assert!(seconds.parse::<u64>().unwrap() <= started.elapsed().as_secs() + 1, "{uptime}");
    } else {
        assert!(started.elapsed() > Duration::from_secs(55), "{uptime}");
    }

    // A second page with a shell of its own, then without the first page.
    let second = product.connect("new");
    wait_for("the new session", || product.shows("Sessions: 2 open (1 running)") && product.shows("Connected clients: 2"));
    drop(first);
    wait_for("the page to be gone", || product.shows("Connected clients: 1"));

    // The memory is what another program sees (both move: compared until
    // they were read close enough to each other).
    let pid = product.child.id();
    let mut seen = (Vec::new(), Vec::new());
    wait_for("the memory to be the one seen from outside", || {
        seen = (mebibytes(&product.value("Memory")), seen_from_outside(pid));
        seen.0.iter().zip(&seen.1).all(|(shown, outside)| (shown - outside).abs() < 2.0 * MIB)
    });
    println!("memory shown {:?}, from outside {:?}", seen.0, seen.1);

    // The store is the sum of its files.
    assert!(product.stored() as f64 > 2.9 * MIB);
    wait_for("the store's size", || {
        let shown = mebibytes(&product.value("Store"))[0];
        (shown - product.stored() as f64).abs() < 0.06 * MIB
    });

    // Stopped: the process still has an age and memory, still measured.
    product.pick("stop");
    wait_for("the server to be stopped", || product.shows("Sessions: server stopped"));
    assert_eq!([product.value("Store"), product.value("Connected clients")], ["server stopped"; 2]);
    assert!(product.value("Memory").contains(" MiB "));
    let written = |product: &Product| std::fs::metadata(product.shown_file()).unwrap().modified().unwrap();
    let before = written(&product);
    wait_for("the next measurement while stopped", || written(&product) > before + Duration::from_secs(3));
    drop(second);
    product.pick("start");
    wait_for("the sessions again", || product.shows("Sessions: 2 open (2 running)") || product.shows("Sessions: 2 open (1 running)"));

    // Off again: gone, and nothing is measured any more.
    product.pick("channel");
    wait_for("the submenu to be gone", || product.shown().is_empty());
    std::thread::sleep(Duration::from_secs(1));
    let before: SystemTime = written(&product);
    std::thread::sleep(Duration::from_secs(7));
    assert_eq!((written(&product), product.shown()), (before, Vec::new()));

    product.pick("quit");
    let mut code = None;
    wait_for("the end of the process", || {
        code = product.child.try_wait().unwrap();
        code.is_some()
    });
    assert_eq!(code.unwrap().code(), Some(0));
}
