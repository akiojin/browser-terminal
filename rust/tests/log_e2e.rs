//! The product's own log against the real product (BT-005 FR-24, AC-17;
//! BT-006 FR-33, AC-36; Issue #222): what it prints is in `logs/bt.log`,
//! Developer mode adds the step-by-step lines and takes them away again
//! without a restart, and the token is in none of it. Without an icon:
//! what is picked in the menu is written to `BT_DEBUG_TRAY_PICKS` (debug
//! builds).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "log-e2e-token-0123456789abcdef";

struct Product {
    dir: PathBuf,
    port: u16,
    child: Child,
}

impl Product {
    fn start() -> Product {
        let dir = std::env::temp_dir().join(format!("bt-log-e2e-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        std::fs::write(dir.join("config.toml"), format!("port = {port}\ntoken = \"{TOKEN}\"\n")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_browser-terminal"))
            .arg("--config")
            .arg(dir.join("config.toml"))
            .env("BT_NO_TRAY", "1")
            .env("BT_DEBUG_TRAY_PICKS", dir.join("picks"))
            .env("BT_DEBUG_TRAY_DEVELOPER", dir.join("developer"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Product { dir, port, child }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("logs").join("bt.log")).unwrap_or_default()
    }

    fn developer(&self) -> String {
        std::fs::read_to_string(self.dir.join("developer")).unwrap_or_default()
    }

    fn until(&self, what: &str, is: impl Fn(&Product) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !is(self) {
            assert!(Instant::now() < end, "{what}; the log:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn pick(&self, item: &str) {
        let mut picks = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("picks")).unwrap();
        picks.write_all(format!("{item}\n").as_bytes()).unwrap();
    }

    /// `GET <path>` with the token in the query, as the page is opened.
    fn get(&self, path: &str) -> String {
        self.ask(&format!("GET {path}?token={TOKEN}"))
    }

    /// `<method> <path>`, and the answer. (A server that refuses the
    /// request may close before it has read all of it.)
    fn ask(&self, what: &str) -> String {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let _ = write!(stream, "{what} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        answer
    }
}

impl Drop for Product {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn the_log_says_more_in_developer_mode_and_never_the_token() {
    let mut product = Product::start();
    product.until("the start is in the log", |p| p.log().contains(&format!("\tINFO\tbrowser-terminal v{} listening on", env!("CARGO_PKG_VERSION"))));

    // Off: what is asked of the server leaves no line, and there is no submenu.
    assert!(product.get("/version").starts_with("HTTP/1.1 200"));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!product.log().contains("\tDEBUG\t"), "{}", product.log());
    assert_eq!(product.developer(), "");

    // On, while it runs.
    product.pick("channel");
    product.until("the level is said", |p| p.log().contains("log level: debug"));
    product.until("the submenu is there", |p| p.developer().contains("Open log\nOpen log folder\n"));
    product.get("/version");
    product.until("a request is a line", |p| p.log().contains("\tDEBUG\thttp: GET /version -> 200"));

    // Who has no token cannot fill the log: not with one request, not
    // with many.
    for n in 0..30 {
        product.ask(&format!("{} /nowhere/{n}", "M".repeat(50_000)));
    }
    product.until("they are counted", |p| p.log().contains(" requests without the token"));
    std::thread::sleep(Duration::from_millis(300));
    let log = product.log();
    assert!(!log.contains("nowhere") && !log.contains("MMM") && log.len() < 100_000, "{log}");
    assert!(log.contains("\tINFO\tbrowser-terminal v"), "the start is still there");

    // Off again: no line more.
    product.pick("channel");
    product.until("the level is said again", |p| p.log().contains("log level: info"));
    product.until("the submenu is gone", |p| p.developer().is_empty());
    let said = product.log().matches("\tDEBUG\t").count();
    product.get("/version");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(product.log().matches("\tDEBUG\t").count(), said);

    // Quit: the process ends by itself, and its last line is there.
    product.pick("stop");
    product.until("the stop is said", |p| p.log().contains("stopped; the tray stays"));
    product.pick("quit");
    let end = Instant::now() + Duration::from_secs(20);
    while product.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "the product did not end");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!product.log().contains(TOKEN));
}
