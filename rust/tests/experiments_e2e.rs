//! The experiments of Developer mode (Issue #225; BT-005 AC-20, BT-006
//! AC-38) with the built product: picked in the tray's submenu — through
//! `BT_DEBUG_TRAY_PICKS`, a menu cannot be clicked from a test —, kept in
//! the config, and told to the pages that are open.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOKEN: &str = "experiments-e2e-0123456789abcdef0123456789";

struct Product {
    child: Option<Child>,
    dir: PathBuf,
    port: u16,
}

impl Drop for Product {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Product {
    /// The product on a config of its own, with no experiment and no
    /// Developer mode.
    fn new() -> Product {
        let dir = std::env::temp_dir().join(format!("bt-experiments-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut product = Product { child: None, dir, port };
        std::fs::write(product.dir.join("config.toml"), product.plain_config()).unwrap();
        product.start();
        product
    }

    fn plain_config(&self) -> String {
        format!("# mine\nport = {}\ntoken = \"{TOKEN}\"\npersist_sessions = true\n", self.port)
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.dir.join("config.toml")).unwrap()
    }

    fn start(&mut self) {
        // (A new process reads the picks from the start of the file.)
        std::fs::write(self.dir.join("picks"), "").unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_browser-terminal"))
            .arg("--config")
            .arg(self.dir.join("config.toml"))
            .current_dir(&self.dir)
            .env("HOME", &self.dir)
            .env("USERPROFILE", &self.dir)
            .env("BT_NO_TRAY", "1")
            .env("BT_DEBUG_TRAY_PICKS", self.dir.join("picks"))
            .env("BT_DEBUG_TRAY_DEVELOPER", self.dir.join("submenu"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the product");
        self.child = Some(child);
        wait_for("the product to serve", || self.get("/sessions").starts_with("HTTP/1.1 200"));
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn get(&self, path: &str) -> String {
        let mut answer = String::new();
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", self.port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
            let _ = write!(stream, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n");
            let _ = stream.read_to_string(&mut answer);
        }
        answer
    }

    fn pick(&self, item: &str) {
        let mut file = std::fs::OpenOptions::new().append(true).open(self.dir.join("picks")).unwrap();
        file.write_all(format!("{item}\n").as_bytes()).unwrap();
    }

    /// The submenu for developers as it is in the menu; empty: it is not there.
    fn submenu(&self) -> String {
        std::fs::read_to_string(self.dir.join("submenu")).unwrap_or_default()
    }

    /// A page: every text message it gets, and its hello.
    fn attach(&self, session: &str) -> (Arc<Mutex<Vec<String>>>, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        write!(
            stream,
            "GET /ws?token={TOKEN}&session={session} HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 101"), "{}", String::from_utf8_lossy(&head));
        let texts: Arc<Mutex<Vec<String>>> = Default::default();
        let got = texts.clone();
        std::thread::spawn(move || while let Some((kind, payload)) = frame(&mut stream) {
            if kind == 1 {
                got.lock().unwrap().push(String::from_utf8_lossy(&payload).into_owned());
            }
        });
        wait_for("the hello", || !texts.lock().unwrap().is_empty());
        let hello = texts.lock().unwrap()[0].clone();
        (texts, hello)
    }
}

/// One frame from the server (they are not masked): its kind and content.
fn frame(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut header = [0u8; 2];
    stream.read_exact(&mut header).ok()?;
    let mut length = (header[1] & 0x7f) as u64;
    if length >= 126 {
        let mut long = [0u8; 8];
        stream.read_exact(&mut long[if length == 126 { 6 } else { 0 }..]).ok()?;
        length = u64::from_be_bytes(long);
    }
    let mut payload = vec![0u8; length as usize];
    stream.read_exact(&mut payload).ok()?;
    Some((header[0] & 0x0f, payload))
}

fn wait_for(what: &str, mut is: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !is() {
        assert!(Instant::now() < deadline, "waited in vain for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether a message has anything to say of experiments: the word as a
/// type or a field (it is in the name of this test's directory too).
fn names_experiments(text: &str) -> bool {
    text.contains(r#""experiments""#)
}

/// What a page was told of the experiments, message by message.
fn told(page: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    page.lock().unwrap().iter().filter(|text| names_experiments(text)).cloned().collect()
}

#[test]
fn an_experiment_is_switched_in_the_tray_and_the_open_pages_follow() {
    const ON: &str = r#"{"type":"experiments","experiments":["sample"]}"#;
    const OFF: &str = r#"{"type":"experiments","experiments":[]}"#;
    let mut product = Product::new();
    let plain = product.plain_config();
    let (page, hello) = product.attach("new");
    let session = serde_json::from_str::<serde_json::Value>(&hello).unwrap()["id"].as_str().unwrap().to_string();
    assert_eq!(told(&page), [""; 0], "off: nothing is said of experiments, in the hello neither");

    // Without Developer mode there is no submenu, and the pick counts for nothing.
    product.pick("sample");
    assert_eq!(product.submenu(), "");
    wait_for("the pick to be refused", || {
        std::fs::read_to_string(product.dir.join("logs").join("bt.log")).is_ok_and(|log| log.contains("tray: sample needs Developer mode"))
    });
    // Developer mode: the submenu is there with the item. It alone turns nothing on.
    product.pick("channel");
    wait_for("the submenu", || product.submenu().lines().any(|title| title == "Sample experiment"));
    assert_eq!(product.config(), format!("{plain}update_channel = \"rc\"\n"));
    assert_eq!(told(&page), [""; 0]);

    // On: the config names it, the page that is here is told, and the
    // hello of a later page says so.
    product.pick("sample");
    wait_for("the page to be told that it is on", || told(&page) == [ON]);
    assert_eq!(product.config(), format!("{plain}update_channel = \"rc\"\nexperiments = [\"sample\"]\n"));
    assert!(product.attach(&session).1.ends_with(r#","experiments":["sample"]}"#));

    // Developer mode off: off with it, though the config still names it.
    product.pick("channel");
    wait_for("the page to be told that it is off", || told(&page) == [ON, OFF]);
    wait_for("the submenu to go", || product.submenu().is_empty());
    assert_eq!(product.config(), format!("{plain}experiments = [\"sample\"]\n"));
    assert!(!names_experiments(&product.attach(&session).1));

    // On again; and it is on for the first page after a restart.
    product.pick("channel");
    wait_for("the page to be told that it is on again", || told(&page) == [ON, OFF, ON]);
    product.stop();
    product.start();
    let (page, hello) = product.attach("new");
    assert!(hello.ends_with(r#","experiments":["sample"]}"#), "{hello}");
    // Switched off by its own item.
    product.pick("sample");
    wait_for("the page to be told that it is off", || told(&page) == [hello.as_str(), OFF]);
    assert_eq!(product.config(), format!("{plain}update_channel = \"rc\"\n"));
}
