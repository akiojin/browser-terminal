//! Self-update end to end (Windows, macOS), with nothing stood in for but
//! the release service and the shell: a real install directory, the real
//! launcher entries, the real product binary as "old" and "new" version,
//! the real successor start (Windows: WMI; macOS: a session of its own),
//! real terminal sessions (ConPTY; a POSIX PTY).
//!
//! * The release service is a server in this test, on this machine; the
//!   product (a debug build) is pointed at it and told which key to trust.
//! * "Another version" is the product binary with a version trailer
//!   appended (see `update::build`): another file, another hash.
//! * The shell is a stub that adds a line to a file every time it is
//!   started (BT-008 AT-TRIAL) and echoes what it is sent.
//!
//! What is covered: two updates in a row with tabs open (BT-002 AC-1,
//! Issue #81), the trial changing nothing and starting no shell
//! (AT-TRIAL), releases that do not verify (AC-2), the session guard over
//! the endpoint and the command line (BT-004), and a kill at every stage
//! boundary of the handover (BT-008 fault injection).
#![cfg(any(windows, target_os = "macos"))]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use browser_terminal::autostart;
use browser_terminal::update::journal::Journal;
use browser_terminal::update::local::{self, Reply};
use browser_terminal::update::process::ProcessId;
use browser_terminal::update::trial::{self, Order};
use bt_install::layout::{self, ENTRY_FILES};
use bt_install::selection::{self, Selection, Slot};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const PRODUCT: &str = env!("CARGO_BIN_EXE_browser-terminal");
const TARGET: &str = browser_terminal::update::build::TARGET;
const KEY: u8 = 1;
const STRANGER: u8 = 9;
const OLD: &str = "0.5.0";
/// What the system puts behind a program's name.
const EXE: &str = std::env::consts::EXE_SUFFIX;
/// The entry a user starts in a terminal.
const CONSOLE_ENTRY: &str = if cfg!(windows) { "bt.exe" } else { "bt" };

fn target_dir() -> PathBuf {
    Path::new(PRODUCT).parent().unwrap().parent().unwrap().to_path_buf()
}

/// The launcher entries, built once (the same build `launcher_e2e` uses).
fn launcher_dir() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let target = target_dir().join("launcher-test-builds").join("L1-test");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let built = Command::new(cargo)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(["build", "--quiet", "-p", "bt-launcher", "--bin", "bt", "--bin", "btw", "--target-dir"])
            .arg(&target)
            .env("BT_LAUNCHER_BUILD_VERSION", "L1-test")
            .output()
            .expect("run cargo to build the launcher");
        assert!(built.status.success(), "building the launcher failed:\n{}", String::from_utf8_lossy(&built.stderr));
        target.join("debug")
    })
    .clone()
}

/// The shell stub: one line into `BT_TEST_SHELL_COUNT` per start, then it
/// echoes every line it is sent. Sent `spawn`, it starts a child process
/// that stays: something that runs in the session.
fn stub_shell() -> PathBuf {
    static STUB: OnceLock<PathBuf> = OnceLock::new();
    STUB.get_or_init(|| {
        let dir = target_dir().join("update-test-stub");
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("stub.rs");
        fs::write(
            &source,
            r#"use std::io::{BufRead, Write};
fn main() {
    // Its own child: a program that runs in the session.
    if std::env::args().nth(1).as_deref() == Some("child") {
        std::thread::sleep(std::time::Duration::from_secs(120));
        return;
    }
    let session = std::env::var("BROWSER_TERMINAL_SESSION").unwrap_or_default();
    if let Ok(file) = std::env::var("BT_TEST_SHELL_COUNT") {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(file).unwrap();
        // One write: two shells that start together must not mix their lines.
        f.write_all(format!("{} {}\n", std::process::id(), session).as_bytes()).unwrap();
    }
    println!("stub shell for {session}");
    if std::env::var("BT_PROFILE_TEST").as_deref() == Ok("second") {
        println!("profile match");
    }
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim() == "spawn" {
            let child = std::process::Command::new(std::env::current_exe().unwrap()).arg("child").stdin(std::process::Stdio::null()).spawn();
            println!("spawned: {}", child.is_ok());
        }
        println!("got: {line}");
    }
}
"#,
        )
        .unwrap();
        let exe = dir.join(format!("stubshell{EXE}"));
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let built = Command::new(rustc).arg("--edition=2021").arg("-o").arg(&exe).arg(&source).output().expect("run rustc to build the shell stub");
        assert!(built.status.success(), "building the shell stub failed:\n{}", String::from_utf8_lossy(&built.stderr));
        exe
    })
    .clone()
}

/// The product binary as `version`.
fn versioned(version: &str) -> Vec<u8> {
    let mut bytes = fs::read(PRODUCT).unwrap();
    bytes.extend_from_slice(format!("\nBT-DEBUG-VERSION:{version}\n").as_bytes());
    bytes
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn signing_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ------------------------------------------------------- the release service

/// What is wrong with a published release, if anything.
#[derive(Clone, Copy, PartialEq)]
enum Wrong {
    Nothing,
    SignedByAStranger,
    ManifestChangedAfterSigning,
    BinaryCutShort,
}

/// A stand-in for the release service: `/repos/…/releases/latest` and the
/// files of the release it names.
struct Releases {
    base: String,
    files: Arc<Mutex<HashMap<String, (usize, Vec<u8>)>>>,
}

impl Releases {
    fn start() -> Releases {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let files: Arc<Mutex<HashMap<String, (usize, Vec<u8>)>>> = Arc::default();
        let served = files.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let served = served.clone();
                std::thread::spawn(move || {
                    let mut request = Vec::new();
                    let mut byte = [0u8; 1];
                    while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                        request.push(byte[0]);
                    }
                    let text = String::from_utf8_lossy(&request).into_owned();
                    let path = text.split_whitespace().nth(1).unwrap_or("").to_string();
                    let found = served.lock().unwrap().get(&path).cloned();
                    match found {
                        // `announced` may be more than is sent: a download cut short.
                        Some((announced, body)) => {
                            let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {announced}\r\nConnection: close\r\n\r\n").as_bytes());
                            let _ = stream.write_all(&body);
                        }
                        None => {
                            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        }
                    }
                });
            }
        });
        Releases { base, files }
    }

    /// Publish `version` as the latest release. Returns the binary's hash.
    fn publish(&self, version: &str, wrong: Wrong) -> String {
        self.publish_with_store_format(version, wrong, browser_terminal::update::manifest::STORE_FORMAT)
    }

    /// [`Releases::publish`], of a version whose store has the format
    /// `store_format` (the product under test writes
    /// `manifest::STORE_FORMAT`: one more is a store it cannot read).
    fn publish_with_store_format(&self, version: &str, wrong: Wrong, store_format: u64) -> String {
        let binary = versioned(version);
        let sha256 = sha256_hex(&binary);
        let exe = format!("browser-terminal-{version}-{TARGET}{EXE}");
        let manifest = serde_json::to_vec_pretty(&json!({
            "schema": 1,
            "product": "browser-terminal",
            "version": version,
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "store_format": store_format,
            "min_update_from": "0.5.0-rc.1",
            "launcher_compat": 1,
            "artifacts": [{ "name": exe, "os": std::env::consts::OS, "arch": TARGET.split('-').next().unwrap(), "target": TARGET, "size": binary.len(), "sha256": sha256 }],
        }))
        .unwrap();
        let key = signing_key(if wrong == Wrong::SignedByAStranger { STRANGER } else { KEY });
        let mut message = b"browser-terminal-manifest-v1\n".to_vec();
        message.extend_from_slice(&manifest);
        let key_id = hex(&Sha256::digest(key.verifying_key().to_bytes())[..8]);
        let sig = serde_json::to_vec(&json!({ "schema": 1, "signatures": [{ "key_id": key_id, "sig": base64::engine::general_purpose::STANDARD.encode(key.sign(&message).to_bytes()) }] })).unwrap();
        let manifest_sent = if wrong == Wrong::ManifestChangedAfterSigning {
            String::from_utf8(manifest.clone()).unwrap().replace("0.5.0-rc.1", "0.4.0-rc.1").into_bytes()
        } else {
            manifest.clone()
        };
        let sent = if wrong == Wrong::BinaryCutShort { binary[..binary.len() / 2].to_vec() } else { binary.clone() };
        let (m, s) = (format!("browser-terminal-{version}.manifest.json"), format!("browser-terminal-{version}.manifest.json.sig"));
        let url = |name: &str| format!("{}/dl/{version}/{name}", self.base);
        let asset = |name: &str, size: usize| json!({ "name": name, "browser_download_url": url(name), "size": size, "id": 1 });
        let release = json!({ "tag_name": format!("v{version}"), "name": version, "draft": false, "prerelease": version.contains("-rc."),
            "assets": [asset(&exe, binary.len()), asset(&m, manifest_sent.len()), asset(&s, sig.len())] })
        .to_string()
        .into_bytes();
        let mut files = self.files.lock().unwrap();
        files.insert(format!("/dl/{version}/{exe}"), (binary.len(), sent));
        files.insert(format!("/dl/{version}/{m}"), (manifest_sent.len(), manifest_sent));
        files.insert(format!("/dl/{version}/{s}"), (sig.len(), sig));
        files.insert("/repos/akiojin/browser-terminal/releases/latest".to_string(), (release.len(), release));
        sha256
    }
}

// ------------------------------------------------------------------ a page

/// A page attached to a session: the text messages it was sent, and
/// whether its connection was closed.
struct Page {
    status: u16,
    texts: Arc<Mutex<Vec<String>>>,
    /// What the terminal was sent (the replay, then the output).
    bytes: Arc<Mutex<Vec<u8>>>,
    closed: Arc<Mutex<bool>>,
    // (Used where terminals are kept.)
    #[allow(dead_code)]
    out: TcpStream,
}

impl Page {
    fn types(&self) -> Vec<String> {
        self.texts.lock().unwrap().iter().filter_map(|t| serde_json::from_str::<Value>(t).ok()).filter_map(|v| v["type"].as_str().map(String::from)).collect()
    }

    fn closed(&self) -> bool {
        *self.closed.lock().unwrap()
    }

    /// Say something to the server, as a page does.
    #[allow(dead_code)]
    fn say(&self, what: &Value) {
        let text = what.to_string();
        let mut frame = vec![0x81];
        match u16::try_from(text.len()).unwrap() {
            short @ ..126 => frame.push(0x80 | short as u8),
            long => {
                frame.push(0x80 | 126);
                frame.extend(long.to_be_bytes());
            }
        }
        // (A client masks what it sends: with zeros, here.)
        frame.extend([0; 4]);
        frame.extend_from_slice(text.as_bytes());
        (&self.out).write_all(&frame).unwrap();
    }
}

// ----------------------------------------------------------------- the world

/// A host process started through the console entry, with what it printed.
struct Host {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Host {
    fn output(&self) -> String {
        self.lines.lock().unwrap().join("\n")
    }

    fn exit_code(&mut self, within: Duration) -> Option<i32> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }
}

/// One machine's worth: an install, a config directory, a release service.
struct World {
    root: PathBuf,
    install: PathBuf,
    config_dir: PathBuf,
    config: PathBuf,
    count: PathBuf,
    port: u16,
    token: String,
    releases: Releases,
    /// Every product process seen answering, to end them all at the end:
    /// the processes, not their numbers. The system gives a number to
    /// another process once its process has ended — to a command another
    /// test runs, to another world's product — and that one is not this
    /// world's to end.
    seen: Mutex<Vec<ProcessId>>,
    /// What every host that was started has said.
    said: Mutex<Vec<Arc<Mutex<Vec<String>>>>>,
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn wait_for(what: &str, within: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// End a product outright — and only a product: a pid that has gone to
/// another program meanwhile is left alone.
#[cfg(windows)]
fn kill_product(pid: u32) {
    let _ = Command::new("taskkill").args(["/F", "/FI", &format!("PID eq {pid}"), "/FI", &format!("IMAGENAME eq {}", layout::PRODUCT_FILE)]).output();
}

#[cfg(unix)]
fn kill_product(pid: u32) {
    let named = Command::new("ps").args(["-o", "comm=", "-p", &pid.to_string()]).output().unwrap();
    if String::from_utf8_lossy(&named.stdout).trim().ends_with(layout::PRODUCT_FILE) {
        let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).output();
    }
}

/// Put a product binary into a slot, as a program that can be started.
fn place_product(path: &Path, binary: &[u8]) {
    fs::write(path, binary).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Whether `pid` is a running shell stub.
fn stub_runs(pid: u32) -> bool {
    if cfg!(windows) {
        let listed = Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]).output().unwrap();
        String::from_utf8_lossy(&listed.stdout).contains("stubshell.exe")
    } else {
        let listed = Command::new("ps").args(["-o", "comm=", "-p", &pid.to_string()]).output().unwrap();
        String::from_utf8_lossy(&listed.stdout).contains("stubshell")
    }
}

impl World {
    fn new() -> World {
        World::with_shell(Some(stub_shell()))
    }

    /// `shell`: what the sessions run; `None`: the machine's own shell.
    fn with_shell(shell: Option<PathBuf>) -> World {
        static N: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!("bt 更新 e2e-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        let (install, config_dir) = (root.join("install"), root.join("config dir"));
        fs::create_dir_all(&install).unwrap();
        fs::create_dir_all(&config_dir).unwrap();
        for entry in ENTRY_FILES {
            fs::copy(launcher_dir().join(entry), install.join(entry)).unwrap();
        }
        let product = layout::product_path(&install, Slot::A);
        fs::create_dir_all(product.parent().unwrap()).unwrap();
        place_product(&product, &versioned(OLD));
        selection::write(&install, &Selection::new(Slot::A, None).unwrap()).unwrap();

        let (port, token) = (free_port(), "e2e-token-0123456789abcdef".to_string());
        let config = config_dir.join("config.toml");
        fs::write(
            &config,
            format!(
                "port = {port}\ntoken = \"{token}\"\nbind = \"127.0.0.1\"\napi_enabled = true\npersist_sessions = true\n{}",
                shell.map(|shell| format!("shell = '{}'\n", shell.display())).unwrap_or_default()
            ),
        )
        .unwrap();
        World { count: root.join("shell starts.txt"), root, install, config_dir, config, port, token, releases: Releases::start(), seen: Mutex::default(), said: Mutex::default() }
    }

    fn env(&self) -> Vec<(String, String)> {
        vec![
            ("BT_DEBUG_UPDATE_API".into(), self.releases.base.clone()),
            ("BT_DEBUG_UPDATE_KEYS".into(), hex(&signing_key(KEY).verifying_key().to_bytes())),
            ("BT_TEST_SHELL_COUNT".into(), self.count.to_string_lossy().into_owned()),
            // No icon on the desktop the tests run on; the tray's requests
            // are made through `BT_DEBUG_TRAY_PICKS` where a test has any.
            ("BT_NO_TRAY".into(), "1".into()),
            // Start at login is registered under a key of this world's
            // own, never under the one the system reads.
            ("BT_DEBUG_AUTOSTART_KEY".into(), self.autostart().key),
            // The terminals end with bt, as where the version before this one
            // knows of no others. (A test that wants them kept says so.)
            ("BT_DEBUG_KEEP_TERMINALS".into(), "0".into()),
        ]
    }

    /// Where this world's products register start at login.
    fn autostart(&self) -> autostart::Place {
        if cfg!(windows) {
            let name = self.root.file_name().unwrap().to_string_lossy().replace(' ', "-");
            autostart::Place { key: format!(r"Software\browser-terminal-test\{name}\Run"), value: autostart::VALUE_NAME.to_string() }
        } else {
            // macOS: a directory of agents of this world's own.
            autostart::Place { key: self.root.join("LaunchAgents").to_string_lossy().into_owned(), value: autostart::VALUE_NAME.to_string() }
        }
    }

    /// What is registered to start at login: the command itself (Windows),
    /// the program the agent names (macOS).
    fn registered(&self) -> Option<String> {
        #[cfg(windows)]
        return autostart::registry::read(&self.autostart()).unwrap();
        #[cfg(target_os = "macos")]
        return autostart::registry::read(&self.autostart()).unwrap();
    }

    /// `browser-terminal autostart …`, run from the confirmed slot.
    fn autostart_command(&self, args: &[&str]) -> (Option<i32>, String) {
        let ran = Command::new(layout::product_path(&self.install, self.selection().0))
            .arg("autostart")
            .args(args)
            .envs(self.env())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (ran.status.code(), format!("{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr)).trim().to_string())
    }

    /// Pick an item of the tray's menu in a host started with
    /// `BT_DEBUG_TRAY_PICKS` naming [`World::picks`].
    fn pick(&self, item: &str) {
        let mut file = fs::OpenOptions::new().create(true).append(true).open(self.picks()).unwrap();
        writeln!(file, "{item}").unwrap();
    }

    fn picks(&self) -> PathBuf {
        self.root.join("tray picks.txt")
    }

    /// Start the product through the console entry, as a user would.
    fn start_host(&self, extra: &[(&str, &str)]) -> Host {
        let mut command = Command::new(self.install.join(CONSOLE_ENTRY));
        let mut stdin = Stdio::null();
        // (Named, it is a window of its own whatever the default terminal is.
        // It passes on what is written there, and closes when its input ends.)
        if extra.contains(&WINDOW_CLOSES) {
            command = Command::new("conhost.exe");
            command.arg(self.install.join(CONSOLE_ENTRY));
            stdin = Stdio::piped();
        }
        let mut child = command
            .arg("--config")
            .arg(&self.config)
            .envs(self.env())
            .envs(extra.iter().copied())
            .env_remove("BT_DEBUG_UPDATE_DIE_AT")
            .envs(extra.iter().copied())
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        self.said.lock().unwrap().push(lines.clone());
        for stream in [Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>, Box::new(child.stderr.take().unwrap())] {
            let lines = lines.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    lines.lock().unwrap().push(line);
                }
            });
        }
        Host { child, lines }
    }

    fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn request(&self, method: &str, path: &str, body: Option<Value>) -> std::io::Result<Reply> {
        let body = body.map(|b| b.to_string().into_bytes());
        local::request(&self.address(), method, path, &self.token, body.as_deref(), Duration::from_secs(120))
    }

    fn get(&self, path: &str) -> Reply {
        self.request("GET", path, None).unwrap_or_else(|e| panic!("GET {path}: {e}"))
    }

    fn post(&self, path: &str, body: Value) -> Reply {
        self.request("POST", path, Some(body)).unwrap_or_else(|e| panic!("POST {path}: {e}"))
    }

    /// Who answers: `(version, pid)`, if anybody does.
    fn who(&self) -> Option<(String, u32)> {
        let reply = self.request("GET", "/version", None).ok()?;
        let answer = reply.json().filter(|_| reply.status == 200)?;
        let pid = answer["pid"].as_u64()? as u32;
        // (The process that answers now: its number with the time it was
        // created.)
        if let Some(created) = browser_terminal::update::process::created_at(pid) {
            let mut seen = self.seen.lock().unwrap();
            if !seen.contains(&ProcessId { pid, created }) {
                seen.push(ProcessId { pid, created });
            }
        }
        Some((answer["version"].as_str()?.to_string(), pid))
    }

    /// Wait until `version` serves sessions; returns its pid.
    fn wait_serving(&self, version: &str) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let who = self.who();
            if let Some((_, pid)) = who.as_ref().filter(|(answering, _)| answering == version) {
                if self.request("GET", "/sessions", None).is_ok_and(|r| r.status == 200) {
                    return *pid;
                }
            }
            if Instant::now() >= deadline {
                let said: Vec<_> = self.said.lock().unwrap().iter().map(|lines| lines.lock().unwrap().join("\n")).collect();
                panic!("timed out waiting for v{version} to serve sessions; there is {who:?}\n{}\n{}", said.join("\n--- the next host\n"), self.trial_log());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_nobody_answers(&self) {
        wait_for("the port to be free", Duration::from_secs(60), || self.who().is_none());
    }

    fn sessions(&self) -> Vec<(String, String, bool)> {
        let reply = self.get("/sessions");
        assert_eq!(reply.status, 200, "{}", String::from_utf8_lossy(&reply.body));
        let mut list: Vec<(String, String, bool)> = reply
            .json()
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["id"].as_str().unwrap().to_string(), s["name"].as_str().unwrap().to_string(), s["alive"].as_bool().unwrap()))
            .collect();
        list.sort();
        list
    }

    /// The ids of the open tabs, in the order `/sessions` lists them in:
    /// the order of the tabs.
    fn tab_order(&self) -> Vec<String> {
        let reply = self.get("/sessions");
        assert_eq!(reply.status, 200, "{}", String::from_utf8_lossy(&reply.body));
        reply.json().unwrap().as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_string()).collect()
    }

    fn create_session(&self, name: &str) -> String {
        let reply = self.post("/api/sessions", json!({ "name": name }));
        assert_eq!(reply.status, 200, "{}", String::from_utf8_lossy(&reply.body));
        reply.json().unwrap()["id"].as_str().unwrap().to_string()
    }

    fn transcript(&self, session: &str) -> String {
        self.get(&format!("/api/transcript?session={session}&since=0")).json().map(|v| v["text"].as_str().unwrap_or_default().to_string()).unwrap_or_default()
    }

    fn exec_line(&self, session: &str, command: &str) -> Reply {
        let list = self.get("/api/sessions").json().unwrap();
        let info = list.as_array().unwrap().iter().find(|s| s["id"] == session).unwrap();
        let name = info["user_name"].as_str().unwrap_or_else(|| info["name"].as_str().unwrap());
        self.post("/api/exec", json!({
            "session": session, "expected_session": session, "expected_name": name, "command": command
        }))
    }

    /// Type a line into a session and wait until the stub has echoed it.
    fn type_line(&self, session: &str, line: &str) {
        assert_eq!(self.exec_line(session, line).status, 200);
        wait_for("the shell's echo", Duration::from_secs(20), || self.transcript(session).contains(&format!("got: {line}")));
    }

    /// How many shells were started, ever — once the number has stood
    /// still for a moment (a shell writes its line a moment after the
    /// session that started it is listed).
    fn shell_starts(&self) -> usize {
        let read = || fs::read_to_string(&self.count).map(|t| t.lines().count()).unwrap_or(0);
        let (mut count, mut since) = (read(), Instant::now());
        while since.elapsed() < Duration::from_millis(1200) {
            std::thread::sleep(Duration::from_millis(100));
            let now = read();
            if now != count {
                (count, since) = (now, Instant::now());
            }
        }
        count
    }

    fn selection(&self) -> (Slot, Option<Slot>) {
        let record = selection::read(&self.install).unwrap();
        (record.confirmed(), record.previous())
    }

    /// Every file under the config directory, with its bytes.
    fn config_files(&self) -> BTreeMap<String, Vec<u8>> {
        fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    out.insert(format!("{}/", path.strip_prefix(base).unwrap().display()), Vec::new());
                    walk(&path, base, out);
                } else {
                    out.insert(path.strip_prefix(base).unwrap().display().to_string(), fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.config_dir, &self.config_dir, &mut out);
        out
    }

    fn slot_has_product(&self, slot: Slot) -> bool {
        layout::product_path(&self.install, slot).exists()
    }

    /// The headline of the latest run in the update record.
    fn headline(&self) -> String {
        // (Windows: reading the record at the moment it is replaced can
        // fail; it is read again.)
        let mut tries = 0;
        let journal = loop {
            match Journal::open(&self.install, "e2e") {
                Ok(journal) => break journal,
                Err(e) if tries == 50 => panic!("the update record cannot be read: {e}"),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
            tries += 1;
        };
        journal.latest().map(|run| run.headline(browser_terminal::update::now_ms()).to_string()).unwrap_or_default()
    }

    /// Wait until the record's headline is `headline`, word for word.
    ///
    /// The version that takes over opens its service first and writes
    /// "running" into the record right after (`main.rs`: `open_service`,
    /// then `record_committed`) — in between the record says "committed;
    /// service pending", which is true then. So that the new version
    /// answers does not yet mean the record is written: it is waited for.
    /// (The time is a bound for a record that never comes, not a pause.)
    fn wait_headline(&self, headline: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let says = self.headline();
            if says == headline {
                return;
            }
            assert!(Instant::now() < deadline, "the update record says {says:?} and not {headline:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn trial_log(&self) -> String {
        fs::read_to_string(self.install.join("update").join("trial.log")).unwrap_or_default()
    }

    /// `browser-terminal update …`, run from the confirmed slot.
    fn cli(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        Command::new(layout::product_path(&self.install, self.selection().0))
            .arg("update")
            .args(args)
            .arg("--config")
            .arg(&self.config)
            .envs(self.env())
            .envs(extra.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// Attach a page to a session over a WebSocket.
    fn attach(&self, session: &str) -> Page {
        let mut stream = TcpStream::connect(self.address()).unwrap();
        let request = format!(
            "GET /ws?token={}&session={session} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            self.token,
            self.address()
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
            head.push(byte[0]);
        }
        let status: u16 = String::from_utf8_lossy(&head).split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        let (texts, closed): (Arc<Mutex<Vec<String>>>, Arc<Mutex<bool>>) = Default::default();
        let bytes: Arc<Mutex<Vec<u8>>> = Default::default();
        let out = stream.try_clone().unwrap();
        if status == 101 {
            let (texts, closed, bytes) = (texts.clone(), closed.clone(), bytes.clone());
            std::thread::spawn(move || {
                // Server frames are not masked.
                loop {
                    let mut header = [0u8; 2];
                    if stream.read_exact(&mut header).is_err() {
                        break;
                    }
                    let mut length = (header[1] & 0x7f) as u64;
                    if length == 126 {
                        let mut ext = [0u8; 2];
                        if stream.read_exact(&mut ext).is_err() {
                            break;
                        }
                        length = u16::from_be_bytes(ext) as u64;
                    } else if length == 127 {
                        let mut ext = [0u8; 8];
                        if stream.read_exact(&mut ext).is_err() {
                            break;
                        }
                        length = u64::from_be_bytes(ext);
                    }
                    let mut payload = vec![0u8; length as usize];
                    if stream.read_exact(&mut payload).is_err() {
                        break;
                    }
                    match header[0] & 0x0f {
                        1 => texts.lock().unwrap().push(String::from_utf8_lossy(&payload).into_owned()),
                        2 => bytes.lock().unwrap().extend_from_slice(&payload),
                        8 => break,
                        _ => {}
                    }
                }
                *closed.lock().unwrap() = true;
            });
        }
        Page { status, texts, bytes, closed, out }
    }

    /// Ask the host to apply, the way a client does: first for what there
    /// is to confirm, then with the ticket. Returns the last answer.
    fn apply(&self) -> (u16, Value) {
        let first = self.post("/update/apply", json!({}));
        let answer = first.json().unwrap_or(Value::Null);
        if answer["state"] != "confirm" {
            return (first.status, answer);
        }
        let second = self.post("/update/apply", json!({ "version": answer["version"], "ticket": answer["ticket"]["token"] }));
        (second.status, second.json().unwrap_or(Value::Null))
    }

    /// A host with two tabs, each having seen some work.
    fn host_with_two_tabs(&self, extra: &[(&str, &str)]) -> (Host, Vec<(String, String, bool)>) {
        let host = self.start_host(extra);
        self.wait_serving(OLD);
        let (build, logs) = (self.create_session("build"), self.create_session("logs"));
        self.type_line(&build, "cargo build");
        self.type_line(&logs, "tail -f log");
        let sessions = self.sessions();
        assert_eq!(sessions.iter().map(|(_, name, alive)| (name.as_str(), *alive)).collect::<Vec<_>>().len(), 2);
        assert_eq!(self.shell_starts(), 2);
        (host, sessions)
    }

    /// The files of the store (BT-003 FR-43): the index, its `.bak`, and
    /// every file of `history/` — each with its length and when it was
    /// written.
    fn store_stamp(&self) -> Vec<(String, u64, Option<std::time::SystemTime>)> {
        let mut files: Vec<PathBuf> = ["sessions.index.json", "sessions.index.json.bak", "sessions.index.json.tmp"].iter().map(|name| self.config_dir.join(name)).collect();
        if let Ok(entries) = fs::read_dir(self.config_dir.join("history")) {
            files.extend(entries.map(|entry| entry.unwrap().path()));
        }
        files.sort();
        files
            .iter()
            .filter_map(|path| fs::metadata(path).ok().map(|m| (path.strip_prefix(&self.config_dir).unwrap().display().to_string(), m.len(), m.modified().ok())))
            .collect()
    }

    /// The sessions as the store holds them: id → the history's bytes.
    /// Read once the store — the index and every history file — has stood
    /// still for a moment (a save that is under way appends to the history
    /// files and replaces the index when it is whole).
    ///
    /// Read here from the files as BT-003 FR-43 describes them, not with
    /// the product's reader: the index names, for each session, its
    /// history file and the part `start..end` of the session's output
    /// that is its history; the file begins with `BTHIST1\n` and the
    /// offset (eight bytes, little-endian) of its first byte in that
    /// output. A session whose file is missing, is not a history file or
    /// is shorter than the index says fails the test: nothing is read as
    /// "empty".
    fn stored(&self) -> BTreeMap<String, Vec<u8>> {
        let (mut seen, mut since) = (self.store_stamp(), Instant::now());
        while since.elapsed() < Duration::from_millis(2500) {
            std::thread::sleep(Duration::from_millis(100));
            let now = self.store_stamp();
            if now != seen {
                (seen, since) = (now, Instant::now());
            }
        }
        let index: Value = serde_json::from_slice(&fs::read(self.config_dir.join("sessions.index.json")).unwrap()).unwrap();
        assert_eq!(index["version"], browser_terminal::split::FORMAT, "{index}");
        assert_eq!(index["past_sessions"].as_array().map_or(0, Vec::len), 0, "a tab became a past session");
        index["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                let id = s["id"].as_str().unwrap().to_string();
                let history = &s["history"];
                let (start, end) = (history["start"].as_u64().unwrap(), history["end"].as_u64().unwrap());
                let name = history["file"].as_str().unwrap();
                assert_eq!(name, format!("open-{id}.log"), "{id}: the history file's name");
                let file = fs::read(self.config_dir.join("history").join(name)).unwrap_or_else(|e| panic!("{id}: the history file {name} cannot be read: {e}"));
                assert!(file.len() >= 16 && &file[..8] == b"BTHIST1\n", "{id}: {name} is not a history file");
                let origin = u64::from_le_bytes(file[8..16].try_into().unwrap());
                let held = &file[16..];
                assert!(origin <= start && start <= end, "{id}: the index says {start}..{end} of a file that begins at {origin}");
                assert!(end - origin <= held.len() as u64, "{id}: the index says {start}..{end}; {name} holds {} bytes from {origin}", held.len());
                (id, held[(start - origin) as usize..(end - origin) as usize].to_vec())
            })
            .collect()
    }

    /// The names of the history files the index gives the open sessions.
    fn history_files(&self) -> Vec<String> {
        let index: Value = serde_json::from_slice(&fs::read(self.config_dir.join("sessions.index.json")).unwrap()).unwrap();
        index["sessions"].as_array().unwrap().iter().map(|s| Path::new("history").join(s["history"]["file"].as_str().unwrap()).display().to_string()).collect()
    }

    /// Start a program in a session: its shell has a child from now on.
    fn make_busy(&self, session: &str) {
        assert_eq!(self.exec_line(session, "spawn").status, 200);
        wait_for("the program to run in the session", Duration::from_secs(20), || self.transcript(session).contains("spawned: true"));
    }

    /// The restore marker count of every session's history.
    fn markers(&self) -> Vec<usize> {
        self.sessions().iter().map(|(id, _, _)| self.transcript(id).matches("session restored").count()).collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        #[cfg(windows)]
        autostart::registry::remove_key(self.autostart().key.trim_end_matches(r"\Run"));
        let _ = self.who();
        // Exactly the processes that were seen: a number that has gone to
        // another process since is left alone.
        for product in self.seen.lock().unwrap().iter() {
            product.kill();
        }
        for _ in 0..50 {
            // Anything that came up meanwhile.
            if let Some((_, pid)) = self.who() {
                kill_product(pid);
            }
            if fs::remove_dir_all(&self.root).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

// ============================================================ tray and start at login

/// BT-005 FR-8 – FR-11, AC-4: start at login names the install's fixed
/// entry — `btw.exe`, nothing else — and an update, candidate and all,
/// leaves the registration exactly as it is.
#[test]
fn start_at_login_names_the_fixed_entry_and_an_update_leaves_it_alone() {
    let world = World::new();
    assert_eq!(world.autostart_command(&[]), (Some(0), "autostart: off".to_string()));
    assert_eq!(world.autostart_command(&["on"]), (Some(0), "autostart: on".to_string()));
    let registered = world.registered().expect("something is registered");
    // The entry of the install — whose path holds a space and Japanese —,
    // (Windows: quoted,) with nothing after it: no script host, no slot,
    // no version.
    let entry = autostart::entry(&world.install);
    assert_eq!(registered, if cfg!(windows) { format!("\"{}\"", entry.display()) } else { entry.display().to_string() });
    assert!(entry.is_file());

    let _host = world.start_host(&[]);
    world.wait_serving(OLD);
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (status, answer) = world.apply();
    assert_eq!((status, answer["state"].as_str()), (202, Some("handing_over")), "{answer}");
    world.wait_serving("0.5.1");
    assert_eq!(world.selection().0, Slot::B);

    // The same value, byte for byte, and it still names what starts the
    // version the install has now selected.
    assert_eq!(world.registered().as_deref(), Some(registered.as_str()));
    assert_eq!(world.autostart_command(&["status"]), (Some(0), "autostart: on".to_string()));
    // The new version takes it away as the old one put it there.
    assert_eq!(world.autostart_command(&["off"]), (Some(0), "autostart: off".to_string()));
    assert_eq!(world.registered(), None);
    assert_eq!(world.autostart_command(&["sometimes"]).0, Some(2));
}

/// BT-005 FR-1, FR-3, FR-4, FR-19: the tray's Stop, Start and Quit. Stop ends
/// the serving — the tabs are saved, the port is given back — and the process
/// stays, and with it the programs, also those of its own terminals; the
/// settings can be changed meanwhile; Start serves the same tabs again from
/// the same process; Quit ends it all.
#[test]
fn the_trays_stop_and_start_keep_the_process_and_the_tabs() {
    let world = World::new();
    let picks = world.picks();
    let (mut host, before) = world.host_with_two_tabs(&[("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap())]);
    let pid = world.who().unwrap().1;

    world.pick("stop");
    world.wait_nobody_answers();
    assert_eq!(host.exit_code(Duration::from_secs(2)), None, "the process ended with the server\n{}", host.output());
    wait_for("the stop to be said", Duration::from_secs(10), || host.output().contains("stopped, and the terminals go on"));
    // Why is on record (BT-006 FR-9, AC-35).
    let recorded = || fs::read_to_string(world.config_dir.join("audit.log")).unwrap();
    assert!(recorded().contains("\tserver stopping: Stop server in the tray\n"), "{}", recorded());

    // Stopped, the menu still changes the settings: the channel is a line
    // in the config file.
    let config_before = fs::read_to_string(&world.config).unwrap();
    world.pick("channel");
    wait_for("the channel to be written", Duration::from_secs(10), || {
        fs::read_to_string(&world.config).is_ok_and(|text| text.contains("update_channel = \"rc\""))
    });
    world.pick("channel");
    wait_for("the channel to be taken back", Duration::from_secs(10), || {
        fs::read_to_string(&world.config).is_ok_and(|text| text == config_before)
    });
    // And start at login is the registration.
    world.pick("autostart");
    wait_for("start at login to be registered", Duration::from_secs(10), || {
        world.registered().is_some()
    });
    world.pick("autostart");
    wait_for("start at login to be removed", Duration::from_secs(10), || world.registered().is_none());
    assert!(world.who().is_none(), "a setting started the server");

    world.pick("start");
    assert_eq!(world.wait_serving(OLD), pid, "another process serves");
    // The same tabs, open, each with the program that it had (BT-005 FR-19).
    assert_eq!(world.sessions(), before);
    assert_eq!(world.shell_starts(), 2);
    assert_eq!(world.markers(), [0, 0]);
    world.type_line(&before[0].0, "after the start");

    // Still the install's host: it can apply an update after a stop.
    world.releases.publish("0.5.1", Wrong::Nothing);
    let checked = world.post("/update/check", json!({})).json().unwrap();
    assert_eq!(checked["state"], "available", "{checked}");

    // A second round, then Quit while it serves.
    world.pick("stop");
    world.wait_nobody_answers();
    world.pick("start");
    assert_eq!(world.wait_serving(OLD), pid);
    assert_eq!(world.sessions(), before);
    world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
    assert!(world.who().is_none());
    assert!(recorded().contains("\tserver stopping: Quit in the tray\n"), "{}", recorded());

    // Quit while stopped ends the process as well. (A new process reads
    // the picks from the start of the file: a new file.)
    fs::remove_file(&picks).unwrap();
    let mut host = world.start_host(&[("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap())]);
    world.wait_serving(OLD);
    world.pick("stop");
    world.wait_nobody_answers();
    world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
}

/// Issue #129: the tray's two items. With something running in a session
/// the update item announces the update — and, picked again, takes it
/// back: nothing was ended. "Update now" applies at once, and the tabs
/// are open tabs afterwards.
#[test]
fn the_trays_update_is_announced_can_be_cancelled_and_can_be_applied_at_once() {
    let world = World::new();
    let picks = world.picks();
    let shown = world.root.join("tray shown.txt");
    let (mut host, before) = world.host_with_two_tabs(&[
        ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap()),
        ("BT_DEBUG_TRAY_SHOWN", shown.to_str().unwrap()),
        ("BT_DEBUG_UPDATE_NOTICE_MS", "600000"),
    ]);
    let pid = world.who().unwrap().1;
    world.make_busy(&before[0].0);
    let page = world.attach(&before[1].0);
    let item = || said_by_the_update_item(&shown).pop().unwrap_or_default();
    world.releases.publish("0.5.1", Wrong::Nothing);
    let announced = "Updating in 600 s — pick to cancel (v0.5.0 → v0.5.1)";
    // The first pick asks the channel, the next one applies what it
    // offers — which, with something running, is announced.
    let mut last = Instant::now() - Duration::from_secs(10);
    wait_for("the item to say that the update is announced", Duration::from_secs(60), || {
        if last.elapsed() > Duration::from_secs(3) && item() != announced {
            world.pick("update");
            last = Instant::now();
        }
        item() == announced
    });
    wait_for("the page to be told", Duration::from_secs(10), || page.types().contains(&"update-notice".to_string()));
    assert_eq!(world.who(), Some((OLD.to_string(), pid)));
    assert_eq!(world.sessions(), before);
    // Picked again: taken back. Nothing was ended, and it is offered again.
    world.pick("update");
    wait_for("the item to offer the update again", Duration::from_secs(10), || item() == "Update available: v0.5.1 (v0.5.0 → v0.5.1)");
    wait_for("the page to be told that it is off", Duration::from_secs(10), || page.types().contains(&"update-cancelled".to_string()));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(world.who(), Some((OLD.to_string(), pid)));
    assert_eq!(world.sessions(), before);
    assert_eq!(world.shell_starts(), 2);
    assert_eq!(world.selection().0, Slot::A);

    // At once: no notice, whatever runs.
    world.pick("update-now");
    wait_for("the picked update to be applied", Duration::from_secs(120), || world.who().is_some_and(|(version, _)| version == "0.5.1"));
    world.wait_serving("0.5.1");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0), "{}", host.output());
    assert_eq!(world.sessions(), before, "{}", world.trial_log());
    assert_eq!(world.get("/past-sessions").json().unwrap()["sessions"].as_array().unwrap().len(), 0);
    assert_eq!(world.markers(), [1, 1]);
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
    assert!(!said_by_the_update_item(&shown).iter().any(|said| said.contains("session")), "{:?}", said_by_the_update_item(&shown));
}

/// What the tray's update item has said, in order, each change once
/// (`BT_DEBUG_TRAY_SHOWN`: a line per state the menu was sent).
fn said_by_the_update_item(shown: &Path) -> Vec<String> {
    let mut said: Vec<String> = fs::read_to_string(shown).unwrap_or_default().lines().map(str::to_string).collect();
    said.dedup();
    said
}

/// Issue #125 (BT-005 FR-7): the update item always says the version that
/// runs, and says what a check found: nothing newer ("Up to date", until
/// the menu has been opened), something newer (with both versions), or —
/// when the check came to nothing — what it said before.
#[test]
fn the_trays_update_item_says_the_running_version_and_what_a_check_found() {
    let world = World::new();
    let picks = world.picks();
    let shown = world.root.join("tray shown.txt");
    let mut host = world.start_host(&[("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap()), ("BT_DEBUG_TRAY_SHOWN", shown.to_str().unwrap())]);
    world.wait_serving(OLD);
    let said = || said_by_the_update_item(&shown);
    let says = |what: &str, title: &str| {
        wait_for(what, Duration::from_secs(60), || said().last().is_some_and(|last| last == title));
    };
    const IDLE: &str = "Check for updates (v0.5.0)";
    const CHECKING: &str = "Checking for updates… (v0.5.0)";
    says("the item to say the running version", IDLE);

    // The channel has this very version: nothing newer.
    world.releases.publish(OLD, Wrong::Nothing);
    let before = said().len();
    world.pick("update");
    says("the item to say that nothing newer was found", "Up to date (v0.5.0)");
    assert_eq!(said()[before..], [CHECKING, "Up to date (v0.5.0)"]);
    // It stays, until the menu is opened: then it is the plain item again.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(said().last().unwrap(), "Up to date (v0.5.0)");
    world.pick("menu-opened");
    says("the item to be the plain one after the menu was opened", IDLE);
    world.pick("menu-opened");

    // A release that does not verify: the check comes to nothing, and
    // the item does not say "Up to date".
    world.releases.publish("0.5.1", Wrong::SignedByAStranger);
    let before = said().len();
    world.pick("update");
    wait_for("the check that comes to nothing to be over", Duration::from_secs(60), || said().len() >= before + 2);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(said()[before..], [CHECKING, IDLE]);

    // A release that does: offered, with both versions. Opening the menu
    // leaves that as it is.
    world.releases.publish("0.5.1", Wrong::Nothing);
    let before = said().len();
    world.pick("update");
    says("the item to offer the update", "Update available: v0.5.1 (v0.5.0 → v0.5.1)");
    assert_eq!(said()[before..], [CHECKING, "Update available: v0.5.1 (v0.5.0 → v0.5.1)"]);
    world.pick("menu-opened");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(said().last().unwrap(), "Update available: v0.5.1 (v0.5.0 → v0.5.1)");

    // Picked: applied (no session is open), and the new version's item
    // says the new version.
    let before = said().len();
    world.pick("update");
    wait_for("the picked update to be applied", Duration::from_secs(120), || world.who().is_some_and(|(version, _)| version == "0.5.1"));
    world.wait_serving("0.5.1");
    says("the new version's item to say the new version", "Check for updates (v0.5.1)");
    assert_eq!(said()[before], "Updating… (v0.5.0 → v0.5.1)");
    assert!(!said().iter().any(|title| !title.contains("(v0.5.")), "an item without the running version: {:?}", said());
    world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
}

/// BT-005 FR-4 and BT-004: an update picked in the tray is the request the
/// local endpoint takes, with its rules. Open tabs are no reason not to
/// apply (Issue #129): with tabs open — and nothing running in them — the
/// pick applies the update, and the tabs are open tabs afterwards.
#[test]
fn an_update_picked_in_the_tray_is_applied_with_tabs_open() {
    let world = World::new();
    let picks = world.picks();
    let (mut host, before) = world.host_with_two_tabs(&[("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap())]);
    world.releases.publish("0.5.1", Wrong::Nothing);
    // The first pick asks the channel, the next one applies what it offers.
    let mut last = Instant::now() - Duration::from_secs(10);
    wait_for("the picked update to be applied", Duration::from_secs(120), || {
        if last.elapsed() > Duration::from_secs(3) && world.who().is_some_and(|(version, _)| version == OLD) {
            world.pick("update");
            last = Instant::now();
        }
        world.who().is_some_and(|(version, _)| version == "0.5.1")
    });
    world.wait_serving("0.5.1");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0), "{}", host.output());
    assert_eq!(world.sessions(), before, "{}", world.trial_log());
    assert_eq!(world.get("/past-sessions").json().unwrap()["sessions"].as_array().unwrap().len(), 0);
    assert_eq!(world.shell_starts(), 4);
    assert_eq!(world.markers(), [1, 1]);
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
}

// ============================================================ the happy path

/// BT-002 AC-1 and Issue #81: two versions in a row, by self-update alone,
/// with tabs open — and the tabs are still open tabs afterwards, each with
/// a fresh shell and one marker per update. AT-TRIAL 2: exactly as many
/// shells are started as sessions are restored.
#[test]
fn two_updates_in_a_row_keep_the_tabs_open() {
    let world = World::new();
    let (mut host, before) = world.host_with_two_tabs(&[]);
    let old_pid = world.who().unwrap().1;
    let page = world.attach(&before[0].0);
    assert_eq!(page.status, 101);
    world.releases.publish("0.5.1", Wrong::Nothing);

    // The command line, confirming first (BT-004 FR-17): `--confirm`
    // lists the sessions with a ticket and ends nothing.
    let listed = world.cli(&["apply", "--confirm"], &[]);
    let text = String::from_utf8_lossy(&listed.stdout).into_owned();
    assert_eq!(listed.status.code(), Some(3), "{text}\n{}", String::from_utf8_lossy(&listed.stderr));
    assert!(text.contains("2 sessions will be ended, together with every process running in them."), "{text}");
    assert!(text.contains("build") && text.contains("logs"), "{text}");
    assert_eq!(world.sessions(), before);
    assert_eq!(world.shell_starts(), 2);
    let ticket = text.lines().last().unwrap().rsplit(' ').next().unwrap().to_string();

    // The second goes on with exactly those sessions.
    let applied = world.cli(&["apply", "--end-sessions", &ticket], &[]);
    assert_eq!(applied.status.code(), Some(0), "{}\n{}\n{}", String::from_utf8_lossy(&applied.stdout), String::from_utf8_lossy(&applied.stderr), host.output());

    let new_pid = world.wait_serving("0.5.1");
    assert_ne!(new_pid, old_pid);
    // The page was told that this is an update, and then closed.
    wait_for("the page's connection to close", Duration::from_secs(10), || page.closed());
    assert!(page.types().iter().filter(|t| *t == "updating").count() >= 1, "{:?}", page.types());
    assert!(!page.types().contains(&"closed".to_string()), "the page was told its tab closed: {:?}", page.types());
    // The old version left by itself, with success.
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0), "{}", host.output());

    // The same tabs — ids, names — each alive again, none a past session.
    assert_eq!(world.sessions(), before, "{}\n{}", host.output(), world.trial_log());
    assert_eq!(world.get("/past-sessions").json().unwrap()["sessions"].as_array().unwrap().len(), 0);
    // Exactly one shell per restored session, and one marker each.
    assert_eq!(world.shell_starts(), 4);
    assert_eq!(world.markers(), [1, 1]);
    let history: String = before.iter().map(|(id, _, _)| world.transcript(id)).collect();
    assert!(history.contains("got: cargo build") && history.contains("got: tail -f log"), "{history}");
    // The new version is the confirmed one, the old one the way back.
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
    world.wait_headline("updated to 0.5.1");
    let status = world.cli(&["status"], &[]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("last update (0.5.0 -> 0.5.1): updated to 0.5.1"), "{}", String::from_utf8_lossy(&status.stdout));
    // The restored shells work.
    world.type_line(&before[1].0, "after the update");

    // And once more, from the version that was just installed.
    world.releases.publish("0.5.2", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!((code, answer["state"].as_str()), (202, Some("handing_over")), "{answer}");
    let third_pid = world.wait_serving("0.5.2");
    assert_ne!(third_pid, new_pid);
    assert_eq!(world.sessions(), before, "{}", world.trial_log());
    assert_eq!(world.shell_starts(), 6);
    assert_eq!(world.markers(), [2, 2]);
    assert_eq!(world.selection(), (Slot::C, Some(Slot::B)));
    world.wait_headline("updated to 0.5.2");
    // Nothing newer: nothing happens.
    let (code, answer) = world.apply();
    assert_eq!((code, answer["state"].as_str()), (200, Some("up_to_date")), "{answer}");
}

/// Issue #129: open tabs are no reason not to apply. `update apply`, with
/// tabs open and no ticket, applies — and the tabs are open tabs after it.
#[test]
fn profile_rotation_across_real_handover_and_manual_rollback() {
    let world = World::new();
    let mut host = world.start_host(&[]);
    world.wait_serving(OLD);
    let profile = world.post("/profiles", json!({"revision":0,"name":"project","env":[
        {"name":"BT_PROFILE_TEST","mode":"private","value":"first"}
    ]})).json().unwrap();
    let create = || world.post("/api/sessions", json!({"profile_id":profile["id"]})).json().unwrap();
    let first = create();
    let id = first["id"].as_str().unwrap();
    assert_eq!(first["assignment"], 0);
    assert_eq!(world.post("/profiles", json!({"revision":1,"id":profile["id"],"name":"project","env":[
        {"name":"BT_PROFILE_TEST","mode":"private","value":"second"}
    ]})).status, 200);
    assert_eq!(world.get("/sessions").json().unwrap()[0]["assignment"], 0);
    world.releases.publish("0.5.1", Wrong::Nothing);
    assert!(world.cli(&["apply", "--now"], &[]).status.success());
    let pid = world.wait_serving("0.5.1");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0));
    let restored = &world.get("/sessions").json().unwrap()[0];
    assert_eq!(restored["id"], id);
    assert!(restored["assignment"].is_string());
    assert_eq!(world.exec_line(id,"stale").status,409);
    let second = create();
    for session in [id, second["id"].as_str().unwrap()] {
        wait_for("new profile in child", Duration::from_secs(20), || world.transcript(session).contains("profile match"));
    }
    wait_for("both bindings saved", Duration::from_secs(20), || {
        let reading = browser_terminal::store::read_store(&world.config_dir.join("sessions.json"));
        reading.bindings.len() == 2
    });
    kill_product(pid);
    world.wait_nobody_answers();
    let refusal = world.cli(&["rollback"], &[]);
    assert!(!refusal.status.success());
    assert!(String::from_utf8_lossy(&refusal.stdout).contains("2 affected"), "{refusal:?}");
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
    let mut child = Command::new(layout::product_path(&world.install, Slot::B))
        .args(["update","rollback","--config"]).arg(&world.config)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"ROLLBACK\n").unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(world.selection(), (Slot::A, Some(Slot::B)));
}

#[test]
fn an_update_is_applied_with_tabs_open_and_without_a_ticket() {
    let world = World::new();
    let (mut host, before) = world.host_with_two_tabs(&[]);
    let path = format!("/sessions/{}", before[0].0);
    assert_eq!(world.request("PATCH", &path, Some(json!({ "subtitle": "Review" }))).unwrap().status, 200);
    let lock = format!("{path}/lock");
    let issued = world.post(&lock, json!({"owner":"update-test"})).json().unwrap();
    let key = issued["key"].as_str().unwrap();
    world.releases.publish("0.5.1", Wrong::Nothing);
    let applied = world.cli(&["apply"], &[]);
    let said = format!("{}
{}", String::from_utf8_lossy(&applied.stdout), String::from_utf8_lossy(&applied.stderr));
    assert_eq!(applied.status.code(), Some(0), "{said}
{}", host.output());
    assert!(!said.contains("--end-sessions"), "{said}");
    world.wait_serving("0.5.1");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0), "{}", host.output());
    assert_eq!(world.sessions(), before, "{}", world.trial_log());
    let sessions = world.get("/api/sessions").json().unwrap();
    let restored = sessions.as_array().unwrap().iter().find(|s| s["id"] == before[0].0).unwrap();
    assert_eq!(restored["subtitle"], "Review");
    assert_eq!(restored["lock"]["owner"], "update-test");
    assert_eq!(world.request("DELETE", &lock, None).unwrap().status, 409);
    let mut stream = TcpStream::connect(world.address()).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(stream, "DELETE {lock} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nX-BT-Operation-Key: {key}\r\nConnection: close\r\n\r\n", world.address(), world.token).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    assert_eq!(world.get("/past-sessions").json().unwrap()["sessions"].as_array().unwrap().len(), 0);
    assert_eq!(world.shell_starts(), 4);
    assert_eq!(world.markers(), [1, 1]);
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
}

/// Issue #168 (BT-003 FR-62): the order the tabs were given is the order
/// they have after an update — the version that takes over reads it from
/// the store, like everything else of a tab. And moving a tab ends
/// nothing: no shell is started for it.
#[test]
fn the_order_of_the_tabs_is_kept_across_an_update() {
    let world = World::new();
    let (mut host, before) = world.host_with_two_tabs(&[]);
    let third = world.create_session("notes");
    let (build, logs) = (world.tab_order()[0].clone(), world.tab_order()[1].clone());
    assert_eq!(world.tab_order(), [build.clone(), logs.clone(), third.clone()], "a new tab is the last one");
    assert_eq!(before.len(), 2);

    // The last tab to the front, the first to the end.
    let moved = world.post(&format!("/sessions/{third}/move"), json!({ "before": build }));
    assert_eq!(moved.status, 200, "{}", String::from_utf8_lossy(&moved.body));
    let moved = world.post(&format!("/sessions/{build}/move"), json!({ "before": null }));
    assert_eq!(moved.status, 200, "{}", String::from_utf8_lossy(&moved.body));
    let order = [third.clone(), logs.clone(), build.clone()];
    assert_eq!(world.tab_order(), order);
    assert_eq!(world.shell_starts(), 3, "moving a tab started a shell");

    world.releases.publish("0.5.1", Wrong::Nothing);
    let applied = world.cli(&["apply"], &[]);
    assert_eq!(applied.status.code(), Some(0), "{}\n{}\n{}", String::from_utf8_lossy(&applied.stdout), String::from_utf8_lossy(&applied.stderr), host.output());
    world.wait_serving("0.5.1");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0), "{}", host.output());
    // The tabs of before, in the order they were left in.
    assert_eq!(world.tab_order(), order, "{}", world.trial_log());
    assert_eq!(world.shell_starts(), 6);
    // And the new version moves them as well.
    let moved = world.post(&format!("/sessions/{build}/move"), json!({ "before": third }));
    assert_eq!(moved.status, 200, "{}", String::from_utf8_lossy(&moved.body));
    assert_eq!(world.tab_order(), [build, third, logs]);
}

/// BT-003 AC-73: a deleted group does not reappear during handover.
#[test]
fn group_delete_survives_an_update() {
    let world = World::new();
    let (mut host, _) = world.host_with_two_tabs(&[]);
    let tabs = world.tab_order();
    world.type_line(&tabs[0], "keep history");
    let made = world.post("/groups", json!({"name":"done", "sessions":tabs}));
    let id = made.json().unwrap()["id"].as_str().unwrap().to_owned();
    let preview = world.get(&format!("/groups/{id}/delete-preview")).json().unwrap();
    let close = world.post(&format!("/groups/{id}/close"), json!({"confirmation":preview["confirmation"]}));
    assert_eq!(close.status, 200);
    assert!(world.tab_order().is_empty());
    world.releases.publish("0.5.1", Wrong::Nothing);
    let applied = world.cli(&["apply"], &[]);
    assert!(applied.status.success(), "{}", host.output());
    world.wait_serving("0.5.1");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0));
    assert!(world.tab_order().is_empty());
    let groups = world.get("/groups").json().unwrap();
    assert_eq!(groups.as_array().unwrap().len(), 1);
    assert_eq!(groups[0]["id"], "default");
    let past = world.get("/past-sessions").json().unwrap();
    assert!(past["sessions"].as_array().unwrap().iter().any(|s| s["id"] == tabs[0]));
}

/// Issues #169, #258; BT-003 FR-66, FR-84: the groups of tabs — who is in
/// them, their names, colours and folding, where they stand, and the tab
/// of each that was looked at last — are what they were after an update,
/// and grouping starts no shell.
#[test]
fn the_groups_of_tabs_are_kept_across_an_update() {
    let world = World::new();
    let (mut host, before) = world.host_with_two_tabs(&[]);
    let third = world.create_session("notes");
    let (build, logs) = (world.tab_order()[0].clone(), world.tab_order()[1].clone());
    assert_eq!(before.len(), 2);

    // The first and the last tab in a group, folded, and moved to the end.
    let made = world.post("/groups", json!({ "name": "work", "color": "pink", "sessions": [third, build] }));
    assert_eq!(made.status, 200, "{}", String::from_utf8_lossy(&made.body));
    let group = made.json().unwrap()["id"].as_str().unwrap().to_string();
    let folded = world.request("PATCH", &format!("/groups/{group}"), Some(json!({ "collapsed": true }))).unwrap();
    assert_eq!(folded.status, 200, "{}", String::from_utf8_lossy(&folded.body));
    let moved = world.post(&format!("/groups/{group}/move"), json!({ "before": null }));
    assert_eq!(moved.status, 200, "{}", String::from_utf8_lossy(&moved.body));
    // (The tab a person chose in a page: its group remembers it.)
    let chosen = world.post(&format!("/sessions/{third}/active"), json!({}));
    assert_eq!(chosen.status, 200, "{}", String::from_utf8_lossy(&chosen.body));
    // Every tab is in a group: the one left over is in the default group.
    let groups = json!([
        { "id": "default", "name": "General", "color": "grey", "collapsed": false, "sessions": [logs], "last_active": null },
        { "id": group, "name": "work", "color": "pink", "collapsed": true, "sessions": [build, third], "last_active": third },
    ]);
    let order = [logs.clone(), build.clone(), third.clone()];
    assert_eq!(world.get("/groups").json().unwrap(), groups);
    assert_eq!(world.tab_order(), order);
    assert_eq!(world.shell_starts(), 3, "grouping started a shell");

    world.releases.publish("0.5.1", Wrong::Nothing);
    let applied = world.cli(&["apply"], &[]);
    assert_eq!(applied.status.code(), Some(0), "{}\n{}\n{}", String::from_utf8_lossy(&applied.stdout), String::from_utf8_lossy(&applied.stderr), host.output());
    world.wait_serving("0.5.1");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0), "{}", host.output());
    // The groups of before, as they were left.
    assert_eq!(world.get("/groups").json().unwrap(), groups, "{}", world.trial_log());
    assert_eq!(world.tab_order(), order);
    assert_eq!(world.shell_starts(), 6);
    // And the new version ungroups the tabs: its tabs stay, in the default group.
    let apart = world.request("POST", &format!("/groups/{group}/ungroup"), None).unwrap();
    assert_eq!(apart.status, 200, "{}", String::from_utf8_lossy(&apart.body));
    assert_eq!(
        world.get("/groups").json().unwrap(),
        json!([{ "id": "default", "name": "General", "color": "grey", "collapsed": false, "sessions": [logs, build, third], "last_active": null }])
    );
    assert_eq!(world.tab_order(), order);
}

/// Issue #129, BT-004 FR-21 – FR-24: with something running in a session
/// the update is announced — the pages are told, nothing is ended — and
/// for the length of the notice it can be cancelled. Not cancelled, it is
/// applied when the notice is over, by itself. `--now` skips the notice.
#[test]
fn an_update_is_announced_where_something_runs_and_can_be_cancelled() {
    let world = World::new();
    let (mut host, before) = world.host_with_two_tabs(&[("BT_DEBUG_UPDATE_NOTICE_MS", "8000")]);
    let pid = world.who().unwrap().1;
    world.make_busy(&before[0].0);
    let page = world.attach(&before[1].0);
    world.releases.publish("0.5.1", Wrong::Nothing);
    let said = |output: &Output| format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));

    // Announced: who is concerned, how it is stopped, how it goes at once.
    let announced = world.cli(&["apply"], &[]);
    let text = said(&announced);
    assert_eq!(announced.status.code(), Some(0), "{text}");
    assert!(text.contains("v0.5.1 is staged, and announced to the open pages: it is applied in 8 seconds."), "{text}");
    assert!(text.contains("Something runs in 1 session") && text.contains(&format!("{}  {}", before[0].0, before[0].1)), "{text}");
    assert!(!text.contains(&before[1].0), "the session in which nothing runs is not listed: {text}");
    assert!(text.contains("browser-terminal update cancel") && text.contains("browser-terminal update apply --now"), "{text}");
    wait_for("the page to be told", Duration::from_secs(5), || page.types().contains(&"update-notice".to_string()));
    let notice: Value = page.texts.lock().unwrap().iter().filter_map(|t| serde_json::from_str::<Value>(t).ok()).find(|v| v["type"] == "update-notice").unwrap();
    assert_eq!((notice["version"].as_str(), notice["seconds"].as_u64()), (Some("0.5.1"), Some(8)));
    // Nothing was ended, and the sessions work as ever.
    assert_eq!(world.who(), Some((OLD.to_string(), pid)));
    assert_eq!(world.sessions(), before);
    world.type_line(&before[1].0, "during the notice");

    // Cancelled — the way the page's button does it.
    let cancelled = local::request(&world.address(), "POST", &format!("/update/cancel?token={}", world.token), "", Some(b"{}"), Duration::from_secs(10)).unwrap();
    assert_eq!((cancelled.status, cancelled.json().unwrap()["state"].as_str().map(String::from)), (200, Some("cancelled".to_string())));
    wait_for("the page to be told that it is off", Duration::from_secs(5), || page.types().contains(&"update-cancelled".to_string()));
    let nothing = world.cli(&["cancel"], &[]);
    assert_eq!(nothing.status.code(), Some(0));
    assert!(said(&nothing).contains("no update is announced"), "{}", said(&nothing));
    // …and it stays cancelled: the notice runs out and nothing happens.
    std::thread::sleep(Duration::from_secs(10));
    assert_eq!(world.who(), Some((OLD.to_string(), pid)));
    assert_eq!(world.sessions(), before);
    assert_eq!(world.shell_starts(), 2);
    assert_eq!(world.selection(), (Slot::A, None));
    assert!(!page.closed());

    // Announced again, and asked again: still that notice. Then left alone.
    let again = world.cli(&["apply"], &[]);
    assert!(said(&again).contains("applied in 8 seconds"), "{}", said(&again));
    let asked_again = world.cli(&["apply"], &[]);
    assert_eq!(asked_again.status.code(), Some(0));
    assert!(said(&asked_again).contains("v0.5.1 is announced already"), "{}", said(&asked_again));
    let started = Instant::now();
    world.wait_serving("0.5.1");
    assert!(started.elapsed() > Duration::from_secs(4), "it was applied before the notice was over: {:?}", started.elapsed());
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0), "{}", host.output());
    wait_for("the page's connection to close", Duration::from_secs(10), || page.closed());
    assert!(page.types().contains(&"updating".to_string()), "{:?}", page.types());
    assert_eq!(world.sessions(), before, "{}", world.trial_log());
    assert_eq!(world.get("/past-sessions").json().unwrap()["sessions"].as_array().unwrap().len(), 0);
    assert_eq!(world.markers(), [1, 1]);
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
    world.wait_headline("updated to 0.5.1");

    // `--now`: at once, whatever runs — and from the session itself the
    // ordinary way is at once too (the one who asks there knows).
    world.make_busy(&before[0].0);
    world.releases.publish("0.5.2", Wrong::Nothing);
    let now = world.cli(&["apply", "--now"], &[]);
    assert_eq!(now.status.code(), Some(0), "{}", said(&now));
    assert!(said(&now).contains("updating to v0.5.2") && !said(&now).contains("announced"), "{}", said(&now));
    world.wait_serving("0.5.2");
    assert_eq!(world.sessions(), before, "{}", world.trial_log());
    assert_eq!(world.markers(), [2, 2]);
    world.make_busy(&before[0].0);
    world.releases.publish("0.5.3", Wrong::Nothing);
    let own = world.cli(&["apply"], &[("BROWSER_TERMINAL_SESSION", &before[0].0)]);
    assert_eq!(own.status.code(), Some(0), "{}", said(&own));
    assert!(said(&own).contains("updating to v0.5.3"), "{}", said(&own));
    world.wait_serving("0.5.3");
    assert_eq!(world.sessions(), before, "{}", world.trial_log());
}

// ------------------------------------------- tabs open, at the size of Issue #124

/// Made-up output, as `tests/bench/first-read.js` makes it (Issue #124's
/// measurement): lines a build prints — a number, a little colour, text
/// of varying length — `bytes` of them, ending at a line's end.
fn plain_text(bytes: usize, seed: u64) -> Vec<u8> {
    let words = ["compiling", "checking", "running", "ok", "warning: unused", "test result", "finished", "updating", "resolving", "linking"];
    let (mut out, mut n, mut s) = (Vec::with_capacity(bytes + 200), 0u64, seed);
    while out.len() < bytes {
        s = (s * 1103515245 + 12345) & 0x7fff_ffff;
        n += 1;
        let item = "module::path::item_".repeat(1 + ((s >> 8) % 4) as usize);
        out.extend_from_slice(format!("\x1b[32m{n:07}\x1b[0m {} {item}{}\r\n", words[(s % 10) as usize], radix36(s)).as_bytes());
    }
    out
}

/// What a full-screen program writes: the alt screen entered, then frame
/// after frame of positioned, coloured lines; never left — the history
/// ends inside the alt screen, and is kept whole (Issue #114).
fn alt_frames(bytes: usize, seed: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes + 4000);
    out.extend_from_slice(b"\x1b[?1049h\x1b[H\x1b[2J");
    let (mut s, mut frame) = (seed, 0u64);
    while out.len() < bytes {
        frame += 1;
        out.extend_from_slice(b"\x1b[H");
        for row in 1..=30 {
            s = (s * 1103515245 + 12345) & 0x7fff_ffff;
            out.extend_from_slice(format!("\x1b[{row};1H\x1b[2K\x1b[36m{frame:06}\x1b[0m working on step {} {}", radix36(s), "-".repeat(((s >> 6) % 40) as usize)).as_bytes());
        }
    }
    out
}

fn radix36(mut n: u64) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    digits.reverse();
    String::from_utf8(digits).unwrap()
}

/// Issue #129's acceptance: tabs open — several in which nothing runs,
/// one with a large history — an update applied, and afterwards every tab
/// is an open tab and no history is missing.
///
/// The size is the one Issue #124 is measured at: the histories are made
/// the way `tests/bench/first-read.js` makes them, and the large one is
/// `BT_E2E_BIG_MB` megabytes of a full-screen program's output (30 unless
/// said: the largest session on the machine the issue is about; 100 is
/// the benchmark's largest).
///
/// "Not missing" is judged on the STORE: what the store held of each
/// session before the update is, byte for byte, the beginning of what it
/// holds after it. What the page is sent on attaching is checked for the
/// session of ordinary lines; that a full-screen history above 256 KiB
/// is kept and not shown after a restore is the product's rule (BT-003
/// FR-41) and Issue #124's subject, and not judged here.
fn tabs_stay_open_across_an_update(apply: &[&str], notice_ms: &str) {
    let world = World::new();
    let big_mb: usize = std::env::var("BT_E2E_BIG_MB").ok().and_then(|mb| mb.parse().ok()).unwrap_or(30);
    // Eight tabs: six small ones, one of ordinary lines just under what
    // is kept of them (256 KiB), one large one.
    let mut tabs: Vec<(String, String, Vec<u8>)> = (1..=6).map(|i| (format!("idle000{i}"), format!("idle {i}"), plain_text(2000, i))).collect();
    tabs.push(("plain001".into(), "lines".into(), plain_text(200 * 1024, 7)));
    tabs.push(("bigalt01".into(), "full screen".into(), alt_frames(big_mb * 1024 * 1024, 8)));
    {
        let mut file = std::io::BufWriter::new(fs::File::create(world.config_dir.join("sessions.json")).unwrap());
        write!(file, "{{\n\"version\": 1,\n\"sessions\": [\n").unwrap();
        for (i, (id, name, data)) in tabs.iter().enumerate() {
            let record = json!({ "id": id, "name": name, "user_name": null, "cwd": null, "created_at": "2026-12-01T00:00:00.000+09:00", "alive": true,
                "scrollback": base64::engine::general_purpose::STANDARD.encode(data) });
            write!(file, "{record}{}", if i + 1 < tabs.len() { ",\n" } else { "\n" }).unwrap();
        }
        write!(file, "],\n\"past_sessions\": []\n}}\n").unwrap();
    }
    // (The store of format 1 the old version starts from. It is read once
    // and stays as it is — BT-003 FR-46: its length, time and content are
    // compared at the end.)
    let planted = world.config_dir.join("sessions.json");
    let planted_stamp = |file: &Path| (fs::metadata(file).unwrap().len(), fs::metadata(file).unwrap().modified().unwrap(), sha256_hex(&fs::read(file).unwrap()));
    let planted_before = planted_stamp(&planted);
    let mut host = world.start_host(&[("BT_DEBUG_UPDATE_NOTICE_MS", notice_ms)]);
    wait_for("the old version to serve the restored tabs", Duration::from_secs(300), || {
        world.who().is_some_and(|(version, _)| version == OLD) && world.request("GET", "/sessions", None).is_ok_and(|r| r.status == 200)
    });
    let before = world.sessions();
    assert_eq!(before.len(), 8, "{}", host.output());
    assert!(before.iter().all(|(_, _, alive)| *alive), "{before:?}");
    assert_eq!(world.shell_starts(), 8);
    // Work in two of them; something runs in a third.
    world.type_line("plain001", "before the update");
    world.type_line("bigalt01", "before the update");
    world.make_busy("idle0003");
    // The store, once it holds all of that (a save follows the output
    // after a moment, and takes its time at this size).
    let has = |history: &[u8], needle: &[u8]| history.windows(needle.len()).rev().take(4096).any(|w| w == needle);
    let mut stored_before = BTreeMap::new();
    wait_for("the store to hold what was typed", Duration::from_secs(180), || {
        stored_before = world.stored();
        ["plain001", "bigalt01"].iter().all(|id| stored_before.get(*id).is_some_and(|h| has(h, b"got: before the update")))
            && stored_before.get("idle0003").is_some_and(|h| has(h, b"spawned: true"))
    });
    assert_eq!(stored_before.len(), 8);
    for (id, _, data) in &tabs {
        assert!(stored_before[id].starts_with(data), "{id}: the store does not hold the history it was started with");
    }
    let page = world.attach("plain001");
    world.releases.publish("0.5.1", Wrong::Nothing);

    let asked = Instant::now();
    let applied = world.cli(apply, &[]);
    let said = format!("{}\n{}", String::from_utf8_lossy(&applied.stdout), String::from_utf8_lossy(&applied.stderr));
    assert_eq!(applied.status.code(), Some(0), "{said}\n{}", host.output());
    assert!(!said.contains("--end-sessions") && !said.contains("ticket"), "{said}");
    let answered = asked.elapsed();
    wait_for("the new version to serve the tabs", Duration::from_secs(600), || {
        world.who().is_some_and(|(version, _)| version == "0.5.1") && world.request("GET", "/sessions", None).is_ok_and(|r| r.status == 200)
    });
    println!(
        "tabs open across an update ({apply:?}, {big_mb} MB): the command answered after {answered:.1?}, v0.5.1 served the tabs after {:.1?}",
        asked.elapsed()
    );
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
    wait_for("the page's connection to close", Duration::from_secs(10), || page.closed());
    assert!(page.types().contains(&"updating".to_string()) && !page.types().contains(&"closed".to_string()), "{:?}", page.types());

    // Every tab is an open tab: the same ids and names, each alive, none
    // a past session, each with exactly one new shell.
    assert_eq!(world.sessions(), before, "{}\n{}", host.output(), world.trial_log());
    assert_eq!(world.get("/past-sessions").json().unwrap()["sessions"].as_array().unwrap().len(), 0);
    assert_eq!(world.shell_starts(), 16);
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
    world.wait_headline("updated to 0.5.1");

    // Nothing is missing — in the store: what it held is the beginning
    // of what it holds, and what follows is the restore marker and the
    // new shell.
    let mut stored_after = BTreeMap::new();
    wait_for("the store to hold the restored tabs", Duration::from_secs(180), || {
        stored_after = world.stored();
        stored_after.len() == 8 && stored_after.iter().all(|(id, holds)| stored_before.get(id).is_some_and(|held| holds.len() > held.len()))
    });
    assert_eq!(stored_after.keys().collect::<Vec<_>>(), stored_before.keys().collect::<Vec<_>>());
    for (id, held) in &stored_before {
        let holds = &stored_after[id];
        assert!(
            holds.starts_with(held),
            "{id}: the store held {} bytes before the update and holds {} after it, and they do not begin alike",
            held.len(),
            holds.len()
        );
        let added = String::from_utf8_lossy(&holds[held.len()..]).into_owned();
        assert_eq!(added.matches("session restored after restart").count(), 1, "{id}: {added:?}");
    }
    assert_eq!(planted_stamp(&planted), planted_before, "sessions.json was written");
    // …and on the page, for the tab of ordinary lines: the replay holds
    // its first line, its last line, and what was typed before the update.
    let page = world.attach("plain001");
    wait_for("the replay to end", Duration::from_secs(60), || page.types().contains(&"replay_end".to_string()));
    let replay = page.bytes.lock().unwrap().clone();
    let lines = &tabs[6].2;
    let last_line = lines[..lines.len() - 2].rsplit(|b| *b == b'\n').next().unwrap();
    let first_line = lines.split(|b| *b == b'\n').next().unwrap();
    let has = |needle: &[u8]| replay.windows(needle.len()).any(|w| w == needle);
    assert!(has(first_line) && has(last_line), "the replay of {} bytes does not hold the history's first and last line", replay.len());
    assert!(has(b"got: before the update"), "what was typed before the update is not in the replay");
    // The restored shells work.
    world.type_line("bigalt01", "after the update");
    world.type_line("idle0003", "after the update");
}

/// The ordinary way: something runs in one of the tabs, so the update is
/// announced, and applied when the notice is over.
#[test]
fn tabs_with_a_large_history_stay_open_across_an_update() {
    tabs_stay_open_across_an_update(&["apply"], "3000");
}

/// At once: no notice.
#[test]
fn tabs_with_a_large_history_stay_open_across_an_update_applied_at_once() {
    tabs_stay_open_across_an_update(&["apply", "--now"], "600000");
}

// ====================================================== releases that do not verify

/// BT-002 AC-2: a release signed by an unknown key, a manifest changed
/// after signing, a download cut short — each is refused, and the running
/// binary, the selection record and the sessions are as they were.
#[test]
fn a_release_that_does_not_verify_changes_nothing() {
    let world = World::new();
    let (_host, before) = world.host_with_two_tabs(&[]);
    let pid = world.who().unwrap().1;
    for (wrong, state, why) in [
        (Wrong::SignedByAStranger, "refused", "trusts"),
        (Wrong::ManifestChangedAfterSigning, "refused", "signature"),
        (Wrong::BinaryCutShort, "failed", "broke off"),
    ] {
        world.releases.publish("0.5.1", wrong);
        let (code, answer) = world.apply();
        assert_eq!((code, answer["state"].as_str()), (200, Some(state)), "{answer}");
        assert!(answer["error"].as_str().unwrap().contains(why), "{answer}");
        assert_eq!(world.selection(), (Slot::A, None));
        assert!(!world.slot_has_product(Slot::B) && !world.slot_has_product(Slot::C), "something was left in a free slot");
        assert_eq!(world.who(), Some((OLD.to_string(), pid)));
        assert_eq!(world.sessions(), before);
        assert_eq!(world.shell_starts(), 2);
        // The command line says the same, with a failure exit code.
        let cli = world.cli(&["apply"], &[]);
        assert_eq!(cli.status.code(), Some(1), "{}", String::from_utf8_lossy(&cli.stdout));
        assert!(String::from_utf8_lossy(&cli.stderr).contains(why), "{}", String::from_utf8_lossy(&cli.stderr));
    }
    // A build is told which keys to trust at build time: without the
    // test's key, the very same good release is refused.
    world.releases.publish("0.5.1", Wrong::Nothing);
    let check = world.post("/update/check", json!({})).json().unwrap();
    assert_eq!(check["state"], "available", "{check}");
}

// ================================================================ the guard

/// BT-004 AC-2, AC-3, AC-9: a ticket is good for the sessions it lists.
#[test]
fn a_ticket_is_good_only_for_the_sessions_it_lists() {
    let world = World::new();
    let (_host, before) = world.host_with_two_tabs(&[]);
    world.releases.publish("0.5.1", Wrong::Nothing);

    let first = world.post("/update/apply", json!({})).json().unwrap();
    assert_eq!(first["state"], "confirm", "{first}");
    assert_eq!(first["ticket"]["needs_confirmation"], true);
    assert_eq!(first["ticket"]["sessions"].as_array().unwrap().len(), 2);
    let old_ticket = first["ticket"]["token"].as_str().unwrap().to_string();

    // Output and a rename do not make the ticket stale…
    world.type_line(&before[0].0, "still working");
    assert_eq!(world.request("PATCH", &format!("/sessions/{}", before[0].0), Some(json!({ "name": "renamed" }))).unwrap().status, 200);
    // …a new session does: going on asks again, and ends nothing.
    let third = world.create_session("third");
    let again = world.post("/update/apply", json!({ "version": "0.5.1", "ticket": old_ticket })).json().unwrap();
    assert_eq!((again["state"].as_str(), again["changed"].as_bool()), (Some("confirm"), Some(true)), "{again}");
    assert_eq!(again["ticket"]["sessions"].as_array().unwrap().len(), 3);
    assert_eq!(world.sessions().len(), 3);
    assert!(world.sessions().iter().all(|(_, _, alive)| *alive));
    assert_eq!(world.shell_starts(), 3);
    assert_eq!(world.selection(), (Slot::A, None));

    // The command line with the old ticket: listed again, exit code 3.
    let stale = world.cli(&["apply", "--end-sessions", &old_ticket], &[]);
    let text = String::from_utf8_lossy(&stale.stdout).into_owned();
    assert_eq!(stale.status.code(), Some(3), "{text}");
    assert!(text.contains("the sessions changed since that ticket was given; nothing was ended"), "{text}");
    // Run inside one of the sessions, it says so first (FR-19).
    let inside = world.cli(&["apply", "--confirm"], &[("BROWSER_TERMINAL_SESSION", &third)]);
    let text = String::from_utf8_lossy(&inside.stdout).into_owned();
    assert!(text.starts_with("WARNING: this command is running inside a session that the update will end."), "{text}");
    // "Force" is not the word for applying at once.
    let forced = world.cli(&["apply", "--force"], &[]);
    assert_eq!(forced.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&forced.stderr).contains("there is no --force: `update apply --now`"));
    assert_eq!(world.sessions().len(), 3);

    // Something that is not a ticket is not one.
    assert_eq!(world.post("/update/apply", json!({ "version": "0.5.1", "ticket": "let me in" })).status, 400);
    // Without the token, nothing answers.
    let unauthorized = local::request(&world.address(), "POST", "/update/apply", "wrong", Some(b"{}"), Duration::from_secs(10)).unwrap();
    assert_eq!(unauthorized.status, 401);
}

/// BT-002 FR-12, AC-7: with no product running the command line stages
/// the new version and stops there — nothing is started, nothing selected.
#[test]
fn without_a_running_product_the_command_line_only_stages() {
    let world = World::new();
    world.releases.publish("0.5.1", Wrong::Nothing);
    let staged = world.cli(&["apply"], &[("BT_LAUNCHER_VERSION", "L1-test"), ("BT_LAUNCHER_ENTRY", "bt"), ("BT_LAUNCH_ID", "x"), ("BT_LAUNCH_SLOT", "a"), ("BT_LAUNCH_REASON", "confirmed")]);
    let text = String::from_utf8_lossy(&staged.stdout).into_owned();
    assert_eq!(staged.status.code(), Some(0), "{text}\n{}", String::from_utf8_lossy(&staged.stderr));
    assert!(text.contains("v0.5.1 is staged in slot b.") && text.contains("nothing was started and nothing was selected"), "{text}");
    assert!(world.slot_has_product(Slot::B));
    assert_eq!(world.selection(), (Slot::A, None));
    assert!(world.who().is_none(), "something was started");
    assert!(!world.config_dir.join("sessions.json").exists());

    // Started later, the product is still the old version; applying then
    // tries and confirms the new one.
    let _host = world.start_host(&[]);
    world.wait_serving(OLD);
    let (code, answer) = world.apply();
    assert_eq!((code, answer["state"].as_str()), (202, Some("handing_over")), "{answer}");
    world.wait_serving("0.5.1");
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
}

// ================================================================ the trial

/// A candidate, started as the updater starts it, by this test standing
/// in for the predecessor (which stays alive and never issues a permit).
fn start_candidate(world: &World, run_id: &str, sha256: &str) -> Child {
    start_candidate_with(world, run_id, sha256, Stdio::null(), ProcessId::current())
}

/// [`start_candidate`], saying where what the candidate prints goes (the
/// updater starts it with nowhere).
fn start_candidate_with(world: &World, run_id: &str, sha256: &str, stderr: Stdio, predecessor: ProcessId) -> Child {
    candidate(world, run_id, sha256, predecessor).stderr(stderr).spawn().unwrap()
}

fn candidate(world: &World, run_id: &str, sha256: &str, predecessor: ProcessId) -> Command {
    let order = Order {
        format: 1,
        run_id: run_id.to_string(),
        candidate_slot: "b".into(),
        candidate_sha256: sha256.to_string(),
        predecessor,
        predecessor_slot: "a".into(),
        from_version: OLD.into(),
        to_version: "0.5.1".into(),
    };
    trial::write_order(&world.install, &order).unwrap();
    let mut command = Command::new(layout::product_path(&world.install, Slot::B));
    command
        .arg("--trial")
        .arg(trial::order_path(&world.install))
        .arg("--config")
        .arg(&world.config)
        .envs(world.env())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// What the predecessor does last: the permit for the candidate that
/// answered `ready` to `/trial`.
fn permit_candidate(world: &World, run_id: &str, sha256: &str, ready: &Value, predecessor: ProcessId) {
    use browser_terminal::update::{now_ms, permit};
    let now = now_ms();
    permit::issue(&world.install, &permit::Permit {
        format: permit::FORMAT, run_id: run_id.into(), candidate_slot: "b".into(), candidate_sha256: sha256.into(),
        candidate: serde_json::from_value(ready["process"].clone()).unwrap(), predecessor_slot: "a".into(), predecessor,
        issued_at_ms: now, expires_at_ms: now + 60_000, expected_selection: selection::read(&world.install).unwrap().encode(),
    }).unwrap();
}

/// Among the terminals there is what no version knows: nobody can say what
/// runs, and nothing may be started beside it (BT-001 FR-17).
fn something_unknown_is_kept(world: &World) {
    let state = world.config_dir.join("pty-supervisor");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("activation.json"), b"{").unwrap();
}

/// BT-002 FR-46/47. The test owns the data lock like a different install.
/// The trial must still answer. Hold its predecessor alive until the test
/// decides what the candidate will find between Ready and Commit.
fn supervisor_trial(state_appeared: bool) {
    let world = World::new();
    let lock = fs::File::create(world.config_dir.join("bt-writer.lock")).unwrap();
    if !state_appeared {
        lock.try_lock().unwrap();
    }
    let store = world.config_dir.join("sessions.json");
    fs::write(&store, b"would be quarantined").unwrap();
    let binary = versioned("0.5.1");
    let sha = sha256_hex(&binary);
    let product = layout::product_path(&world.install, Slot::B);
    fs::create_dir_all(product.parent().unwrap()).unwrap();
    place_product(&product, &binary);
    let mut stub = Command::new(stub_shell()).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    let predecessor = ProcessId { pid: stub.id(), created: browser_terminal::update::process::created_at(stub.id()).unwrap() };
    let mut candidate = start_candidate_with(&world, "writer-trial", &sha, Stdio::null(), predecessor);
    wait_for("candidate on trial", Duration::from_secs(60), || world.who().is_some_and(|(_, pid)| pid == candidate.id()));
    let ready = world.get("/trial").json().unwrap();
    assert_eq!(world.get("/sessions").status, 503);
    assert!(!world.config_dir.join("bt-writer.json").exists());
    if state_appeared {
        something_unknown_is_kept(&world);
    }
    permit_candidate(&world, "writer-trial", &sha, &ready, predecessor);
    drop(stub.stdin.take());
    stub.wait().unwrap();
    wait_for("candidate to refuse or serve", Duration::from_secs(60), || {
        candidate.try_wait().unwrap().is_some() || world.who().is_some_and(|(_, pid)| pid == candidate.id()) && world.request("GET", "/sessions", None).is_ok_and(|r| r.status == 200)
    });
    assert!(candidate.try_wait().unwrap().is_some_and(|s| !s.success()), "{}", world.trial_log());
    if state_appeared {
        assert_eq!(world.selection(), (Slot::A, None), "unsafe Commit");
        assert!(world.trial_log().contains("something unknown is among them"), "{}", world.trial_log());
        // Nobody else was there: the confirmed version is, and says so.
        assert_eq!(world.who().map(|(version, _)| version).as_deref(), Some(OLD), "{}", world.trial_log());
        assert!(world.config_dir.join("pty-supervisor/activation.json").is_file());
        assert_eq!(world.shell_starts(), 0);
        return;
    }
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)), "writer lock must wait until after Commit");
    assert!(world.trial_log().contains("writer"), "{}", world.trial_log());
    assert_eq!(fs::read(&store).unwrap(), b"would be quarantined");
    assert!(!world.config_dir.join("sessions.index.json").exists());
    assert_eq!(world.shell_starts(), 0);
}

#[test]
fn supervisor_state_appearing_after_ready_prevents_commit() {
    supervisor_trial(true);
}

#[test]
fn supervisor_writer_contention_after_commit_never_opens_service() {
    supervisor_trial(false);
}

#[test]
fn supervisor_unverified_at_manual_rollback_keeps_the_selection() {
    let world = World::new();
    let previous = layout::product_path(&world.install, Slot::B);
    fs::create_dir_all(previous.parent().unwrap()).unwrap();
    place_product(&previous, &versioned("0.4.9"));
    selection::write(&world.install, &Selection::new(Slot::A, Some(Slot::B)).unwrap()).unwrap();
    fs::write(world.config_dir.join("sessions.json"), br#"{"version":1,"sessions":[],"past_sessions":[]}"#).unwrap();
    something_unknown_is_kept(&world);
    let mut child = Command::new(layout::product_path(&world.install, Slot::A))
        .args(["update", "rollback", "--config"]).arg(&world.config)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(b"ROLLBACK\n");
    let result = child.wait_with_output().unwrap();
    assert_eq!(world.selection(), (Slot::A, Some(Slot::B)));
    assert!(!result.status.success() && String::from_utf8_lossy(&result.stderr).contains("something unknown is among the terminals"), "{result:?}");
}

/// BT-008 AT-TRIAL: on trial the candidate starts no shell, leaves every
/// file of the config directory byte for byte as it was, lists no session,
/// attaches nobody — and says "an update is under way", not "no such
/// session". A damaged store is reported as a plan and left where it is.
/// Killed before the commit, it leaves a store the current version
/// restores from, one marker per session.
///
/// The store is every file of it (BT-003 FR-43, FR-46): the index and its
/// `.bak`, the history files, and the `sessions.json` the host started
/// from, which stays as it was. A `sessions.json` written after the index
/// — the store a start would read, setting the index aside — is a plan as
/// well: nothing is set aside on trial.
#[test]
fn a_candidate_on_trial_changes_nothing_and_starts_no_shell() {
    let world = World::new();
    // The host starts from a store of format 1 (one past session)…
    let planted = format!(
        "{}\n",
        json!({ "version": 1, "sessions": [], "past_sessions": [{ "id": "old00001", "name": "old", "user_name": null, "cwd": null,
            "created_at": "2026-12-01T00:00:00.000+09:00", "last_active_at": null, "closed_at": chrono::Utc::now().to_rfc3339(),
            "scrollback": base64::engine::general_purpose::STANDARD.encode(b"PS> long ago\r\n") }] })
    );
    fs::write(world.config_dir.join("sessions.json"), &planted).unwrap();
    // …and leaves two saved sessions: it was killed.
    let (mut host, before) = world.host_with_two_tabs(&[]);
    // The delayed save: until the store holds what the two tabs put out.
    // (A wait of 1.5 s was not always enough: on a loaded machine the host
    // was killed with an index that listed no session yet — CI's Windows,
    // run 48434276150.) Read leniently: the host is writing these files.
    wait_for("the host to save its two tabs", Duration::from_secs(30), || {
        let Some(index) = fs::read(world.config_dir.join("sessions.index.json")).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) else { return false };
        let Some(sessions) = index["sessions"].as_array() else { return false };
        let held = |s: &Value| s["history"]["file"].as_str().and_then(|file| fs::read(world.config_dir.join("history").join(file)).ok()).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default();
        sessions.len() == 2 && sessions.iter().zip(["cargo build", "tail -f log"]).all(|(s, typed)| held(s).contains(typed))
    });
    kill_product(world.who().unwrap().1);
    let _ = host.exit_code(Duration::from_secs(10));
    world.wait_nobody_answers();
    let binary = versioned("0.5.1");
    fs::create_dir_all(layout::product_path(&world.install, Slot::B).parent().unwrap()).unwrap();
    place_product(&layout::product_path(&world.install, Slot::B), &binary);

    // The host wrote the store: the index (which says what it took over
    // from), a history file for each of the two tabs and for the past
    // session, each holding what its session put out — and `sessions.json`
    // is the file it was.
    let files = world.config_files();
    assert_eq!(files.get("sessions.json").map(Vec::as_slice), Some(planted.as_bytes()), "sessions.json was written");
    let index: Value = serde_json::from_slice(files.get("sessions.index.json").expect("the host wrote no index")).unwrap();
    assert_eq!((index["version"].as_u64(), index["migrated_from"]["len"].as_u64()), (Some(u64::from(browser_terminal::split::FORMAT)), Some(planted.len() as u64)), "{index}");
    let sorted = |mut ids: Vec<String>| {
        ids.sort();
        ids
    };
    let listed = sorted(before.iter().map(|(id, _, _)| id.clone()).collect());
    assert_eq!(sorted(index["sessions"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_string()).collect()), listed);
    assert!(files.contains_key("history/"), "{:?}", files.keys().collect::<Vec<_>>());
    let history_files = world.history_files();
    assert_eq!(history_files.len(), 2);
    for (file, typed) in history_files.iter().zip(["cargo build", "tail -f log"]) {
        let held = files.get(file).unwrap_or_else(|| panic!("the host wrote no {file}"));
        assert!(held.starts_with(b"BTHIST1\n") && String::from_utf8_lossy(held).contains(typed), "{file} does not hold {typed:?}");
    }
    let past_file = Path::new("history").join("past-old00001.log").display().to_string();
    assert!(files.get(&past_file).is_some_and(|held| held.ends_with(b"PS> long ago\r\n")), "{:?}", files.keys().collect::<Vec<_>>());
    let mut candidate = start_candidate(&world, "run-trial", &sha256_hex(&binary));
    wait_for("the candidate to answer", Duration::from_secs(60), || world.who().is_some_and(|(version, _)| version == "0.5.1"));

    // Its ready report: the restore as a plan.
    let report = world.get("/trial");
    assert_eq!(report.status, 200);
    let report = report.json().unwrap();
    assert_eq!(report["run_id"], "run-trial");
    assert_eq!(report["process"]["pid"].as_u64(), Some(candidate.id() as u64));
    assert_eq!((report["bound"].as_bool(), report["pty_ok"].as_bool()), (Some(true), Some(true)), "{report}");
    assert_eq!(report["store"], json!({ "readable": { "sessions": 2 } }), "{report}");

    // Everything else: 503, saying that an update is under way.
    for (method, path) in [
        ("GET", "/sessions".to_string()),
        ("GET", "/past-sessions".to_string()),
        ("GET", "/".to_string()),
        ("GET", "/profiles/manage".to_string()),
        ("POST", "/profiles".to_string()),
        ("GET", "/api/sessions".to_string()),
        ("POST", "/api/sessions".to_string()),
        ("POST", "/api/exec".to_string()),
        ("POST", "/api/groups".to_string()),
        ("GET", "/api/profiles".to_string()),
        ("POST", format!("/api/sessions/{}/close", before[0].0)),
        ("GET", format!("/api/sessions/{}/history.txt", before[0].0)),
        ("POST", "/perf".to_string()),
        ("POST", "/update/apply".to_string()),
        ("GET", "/update/status".to_string()),
        ("DELETE", format!("/sessions/{}", before[0].0)),
        ("PATCH", format!("/sessions/{}", before[0].0)),
        ("POST", format!("/sessions/{}/close", before[0].0)),
        ("GET", format!("/api/transcript?session={}", before[0].0)),
    ] {
        // (Each with a body, whether the request has a use for one or
        // not: the answer is made by the head alone, and it must arrive
        // all the same — see `server::http`.)
        let reply = world
            .request(method, &path, Some(json!({ "name": "x", "session": before[0].0, "command": "dir" })))
            .unwrap_or_else(|e| panic!("{method} {path}: no answer from the candidate on trial: {e}"));
        assert_eq!((reply.status, reply.json()), (503, Some(json!({ "updating": true }))), "{method} {path}");
    }
    // A page that comes back for its session is put off, not told that
    // the session is gone; nobody gets a new one either.
    for session in [before[0].0.as_str(), "new"] {
        let page = world.attach(session);
        assert_eq!(page.status, 503, "{session}");
    }
    // Without the token: nothing, as always.
    assert_eq!(local::request(&world.address(), "GET", "/trial", "wrong", None, Duration::from_secs(10)).unwrap().status, 401);

    // Long enough for a delayed save to have happened, had there been one.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(world.shell_starts(), 2, "a shell was started on trial");
    assert_eq!(world.config_files(), files, "the config directory changed on trial");
    assert_eq!(world.selection(), (Slot::A, None));
    candidate.kill().unwrap();
    candidate.wait().unwrap();
    world.wait_nobody_answers();
    assert_eq!(world.config_files(), files, "the config directory changed when the candidate was killed");

    // A `sessions.json` written after the index (an older version ran
    // here meanwhile): a start would read it and set the index and the
    // histories aside. On trial that is the plan — its one session — and
    // nothing is set aside, renamed or written.
    let newer = format!(
        "{}\n",
        json!({ "version": 1, "sessions": [{ "id": "newer001", "name": "newer", "user_name": null, "cwd": null, "created_at": "2026-12-02T00:00:00.000+09:00",
            "alive": true, "scrollback": base64::engine::general_purpose::STANDARD.encode(b"PS> written by the version before\r\n") }], "past_sessions": [] })
    );
    fs::write(world.config_dir.join("sessions.json"), &newer).unwrap();
    let with_newer = world.config_files();
    let mut candidate = start_candidate(&world, "run-newer", &sha256_hex(&binary));
    wait_for("the candidate to answer", Duration::from_secs(60), || world.who().is_some_and(|(version, _)| version == "0.5.1"));
    let report = world.get("/trial").json().unwrap();
    assert_eq!(report["store"], json!({ "readable": { "sessions": 1 } }), "{report}");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(world.shell_starts(), 2, "a shell was started on trial");
    assert_eq!(world.config_files(), with_newer, "the config directory changed on trial");
    candidate.kill().unwrap();
    candidate.wait().unwrap();
    world.wait_nobody_answers();
    assert_eq!(world.config_files(), with_newer, "the config directory changed when the candidate was killed");
    fs::write(world.config_dir.join("sessions.json"), &planted).unwrap();

    // A damaged store — the index, and the `sessions.json` beside it:
    // reported as "would have to be set aside" — and not set aside, not
    // renamed, not touched.
    for (name, run) in [("sessions.index.json", "run-damaged-index"), ("sessions.json", "run-damaged-one")] {
        let good = fs::read(world.config_dir.join(name)).unwrap();
        fs::write(world.config_dir.join(name), b"{ damaged").unwrap();
        let damaged = world.config_files();
        let mut candidate = start_candidate(&world, run, &sha256_hex(&binary));
        wait_for("the candidate to answer", Duration::from_secs(60), || world.who().is_some_and(|(version, _)| version == "0.5.1"));
        let report = world.get("/trial").json().unwrap();
        assert!(report["store"]["needs_setting_aside"]["why"].as_str().is_some_and(|why| why.contains("parse")), "{name}: {report}");
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(world.config_files(), damaged, "{name}");
        candidate.kill().unwrap();
        candidate.wait().unwrap();
        world.wait_nobody_answers();
        assert_eq!(world.config_files(), damaged, "{name}");
        fs::write(world.config_dir.join(name), &good).unwrap();
    }

    // No config: no trial, and none is created.
    let moved = world.root.join("config.toml.away");
    fs::rename(&world.config, &moved).unwrap();
    let mut candidate = start_candidate(&world, "run-no-config", &sha256_hex(&binary));
    let status = candidate.wait().unwrap();
    assert!(!status.success());
    assert!(!world.config.exists(), "a candidate created a config");
    assert!(world.trial_log().contains("cannot go on: failed to load config") && world.trial_log().contains("it cannot be read: "), "{}", world.trial_log());

    // A config that was edited into something that does not parse: the
    // parser quotes the line it stumbled over — here the one with the
    // token. The candidate's log, which stays on disk, says that the
    // config could not be used and nothing of what is in it.
    let secret = "edited-token-fedcba9876543210";
    for broken in [format!("port = {}\ntoken = \"{secret}\" trailing\n", world.port), format!("token = \"{secret}\"\ntoken = \"{secret}\"\n")] {
        fs::write(&world.config, &broken).unwrap();
        let before = world.trial_log().len();
        let candidate = start_candidate_with(&world, "run-bad-config", &sha256_hex(&binary), Stdio::piped(), ProcessId::current());
        let ended = candidate.wait_with_output().unwrap();
        assert!(!ended.status.success());
        let said = String::from_utf8_lossy(&ended.stderr).into_owned();
        assert!(said.contains("failed to load config"), "{said}");
        let logged = world.trial_log()[before..].to_string();
        assert!(logged.contains("cannot go on: failed to load config") && logged.contains("it is not a valid config"), "{logged}");
        assert!(!logged.contains(secret) && !logged.contains("token"), "the log quotes the config: {logged}");
        assert_eq!(fs::read_to_string(&world.config).unwrap(), broken, "the candidate changed the config");
    }
    // Nowhere in what the updater keeps.
    for entry in fs::read_dir(world.install.join("update")).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            assert!(!String::from_utf8_lossy(&fs::read(&path).unwrap()).contains(secret), "{} holds the token", path.display());
        }
    }
    fs::remove_file(&world.config).unwrap();
    fs::rename(&moved, &world.config).unwrap();

    // The candidates are gone; the current version starts on the same
    // directory and restores both sessions, one marker each — from the
    // index: `sessions.json` is still the file the host started from.
    assert_eq!(world.config_files(), files, "the store is not what the host left");
    let _ = fs::remove_file(trial::order_path(&world.install));
    let _host = world.start_host(&[]);
    world.wait_serving(OLD);
    assert_eq!(world.sessions(), before);
    assert_eq!(world.shell_starts(), 4);
    assert_eq!(world.markers(), [1, 1]);
    assert_eq!(fs::read(world.config_dir.join("sessions.json")).unwrap(), planted.as_bytes(), "sessions.json was written");
}

// ========================================================== fault injection

/// The CLI can itself be running in a shell ended by this update (#253).
#[test]
fn apply_survives_the_requesting_shell_disconnecting() {
    let world = World::new();
    let (host, before) = world.host_with_two_tabs(&[("BT_DEBUG_UPDATE_PAUSE_SAVED", "1")]);
    world.releases.publish("0.5.1", Wrong::Nothing);
    let mut cli = TcpStream::connect(world.address()).unwrap();
    let body = r#"{"mode":"now"}"#;
    write!(cli, "POST /update/apply HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        world.address(), world.token, body.len()).unwrap();
    wait_for("shell shutdown", Duration::from_secs(60), || host.output().contains("paused after final save"));
    drop(cli);
    let during = world.get("/sessions");
    let status = world.get("/update/status").json().unwrap();
    wait_for("handover despite disconnect", Duration::from_secs(20), || host.output().contains("handing over to v0.5.1"));
    world.wait_serving("0.5.1");
    world.wait_headline("updated to 0.5.1");
    assert_eq!(world.sessions(), before);
    assert_eq!(during.status, 503);
    assert_eq!(during.json().unwrap()["updating"], true);
    assert_eq!(status["latest"]["phase"], "quiescing");
}

/// Apply an update with the process that reaches `point` dying there.
/// Returns the world, the host and the sessions as they were.
fn update_dying_at(point: &str) -> (World, Host, Vec<(String, String, bool)>) {
    let world = World::new();
    let (host, before) = world.host_with_two_tabs(&[("BT_DEBUG_UPDATE_DIE_AT", point)]);
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!((code, answer["state"].as_str()), (202, Some("handing_over")), "{point}: {answer}");
    (world, host, before)
}

/// The candidate dies before it is ready: the old version never left. It
/// takes the port again, every tab gets a shell again under its id, and
/// the record says the update failed and the old version is back.
#[test]
fn a_candidate_that_dies_on_trial_leaves_the_old_version_serving() {
    let (world, host, before) = update_dying_at("candidate:ready");
    let old_pid = host.child.id();
    wait_for("the old version to resume", Duration::from_secs(60), || host.output().contains("update: service resumed as v0.5.0"));
    let (version, pid) = world.who().unwrap();
    assert_eq!(version, OLD);
    assert_ne!(pid, 0);
    let _ = old_pid;
    assert_eq!(world.sessions(), before, "{}", host.output());
    assert_eq!(world.shell_starts(), 4);
    assert_eq!(world.markers(), [1, 1]);
    assert_eq!(world.selection(), (Slot::A, None));
    let headline = world.headline();
    assert!(headline.starts_with("update to 0.5.1 failed; service running; 0.5.0 is back"), "{headline}");
    assert!(host.output().contains("update: not applied: the candidate ended while it was on trial"), "{}", host.output());
    // Nothing of the handover is left for anyone to act on.
    assert!(!trial::order_path(&world.install).exists());
    // It works, and can be asked again.
    world.type_line(&before[0].0, "after the failed update");
    let first = world.post("/update/apply", json!({})).json().unwrap();
    assert_eq!(first["state"], "confirm", "{first}");
}

/// BT-002 AC-5, NFR-3: the candidate is killed after the old version left
/// and before the commit. Nobody serves — and the selection record still
/// names the old version, so the next start is the old version, with the
/// sessions restored and the run closed as failed.
#[test]
fn a_candidate_killed_before_the_commit_changes_no_selection_and_the_next_start_recovers() {
    for point in ["candidate:permit-taken", "candidate:before-commit"] {
        let (world, mut host, before) = update_dying_at(point);
        assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{point}: {}", host.output());
        world.wait_nobody_answers();
        assert_eq!(world.selection(), (Slot::A, None), "{point}");

        let next = world.start_host(&[]);
        world.wait_serving(OLD);
        assert_eq!(world.sessions(), before, "{point}: {}", next.output());
        assert_eq!(world.shell_starts(), 4, "{point}");
        assert_eq!(world.markers(), [1, 1], "{point}");
        let headline = world.headline();
        assert!(headline.starts_with("update to 0.5.1 failed; service failed; 0.5.0 is back"), "{point}: {headline}");
        assert!(next.output().contains("update: 0.5.0 -> 0.5.1: update to 0.5.1 failed"), "{point}: {}", next.output());
    }
}

/// BT-002 FR-36, AC-8: killed right after the commit. The selection names
/// the new version; the next start is the new version, it restores the
/// sessions — once — and the record says committed with a failed service,
/// never "updated".
#[test]
fn a_candidate_killed_after_the_commit_is_what_starts_next_and_the_record_says_so() {
    for point in ["candidate:after-commit", "candidate:before-restore"] {
        let (world, mut host, before) = update_dying_at(point);
        assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{point}: {}", host.output());
        world.wait_nobody_answers();
        assert_eq!(world.selection(), (Slot::B, Some(Slot::A)), "{point}");
        assert_eq!(world.shell_starts(), 2, "{point}: a shell was started before the restore");

        let next = world.start_host(&[]);
        world.wait_serving("0.5.1");
        assert_eq!(world.sessions(), before, "{point}: {}", next.output());
        assert_eq!(world.shell_starts(), 4, "{point}");
        assert_eq!(world.markers(), [1, 1], "{point}");
        let headline = world.headline();
        assert!(headline.starts_with("update to 0.5.1 committed; service failed"), "{point}: {headline}");
        assert!(!headline.contains("updated to"), "{point}: {headline}");
    }
}

/// BT-002 FR-31: the old version dies before it issued the permit. The
/// candidate does not confirm itself; it starts the confirmed version
/// through the fixed entry, waits for its answer, and leaves. The
/// selection record is not touched.
#[test]
fn a_predecessor_that_dies_before_the_permit_is_replaced_by_the_confirmed_version() {
    for point in ["predecessor:after-start", "predecessor:after-ready", "predecessor:before-permit"] {
        let (world, mut host, before) = update_dying_at(point);
        assert_eq!(host.exit_code(Duration::from_secs(60)), Some(97), "{point}: {}", host.output());
        // The candidate notices, and the old version comes back by itself.
        let pid = world.wait_serving(OLD);
        assert_ne!(pid, host.child.id());
        assert_eq!(world.selection(), (Slot::A, None), "{point}");
        assert_eq!(world.sessions(), before, "{point}: {}", world.trial_log());
        assert_eq!(world.shell_starts(), 4, "{point}");
        assert_eq!(world.markers(), [1, 1], "{point}");
        wait_for("the candidate's last line", Duration::from_secs(30), || world.trial_log().contains("the confirmed version answers again"));
        assert!(world.trial_log().contains("not confirmed: the predecessor ended without a handover permit"), "{point}: {}", world.trial_log());
        let headline = world.headline();
        assert!(headline.starts_with("update to 0.5.1 failed; service failed; 0.5.0 is back"), "{point}: {headline}");
    }
}

/// The old version dies the moment the permit is on disk: that is all the
/// candidate needs. It confirms itself and serves.
#[test]
fn a_predecessor_that_dies_right_after_the_permit_is_succeeded() {
    let (world, mut host, before) = update_dying_at("predecessor:after-permit");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(97), "{}", host.output());
    world.wait_serving("0.5.1");
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
    assert_eq!(world.sessions(), before, "{}", world.trial_log());
    assert_eq!(world.shell_starts(), 4);
    assert_eq!(world.markers(), [1, 1]);
    world.wait_headline("updated to 0.5.1");
}

/// The candidate comes up and never answers: the old version waits as
/// long as Ready may take, ends it, and takes up service again.
#[test]
fn a_candidate_that_never_answers_is_ended_and_the_old_version_resumes() {
    let world = World::new();
    let (host, before) = world.host_with_two_tabs(&[("BT_DEBUG_UPDATE_HANG_AT", "candidate:ready")]);
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!((code, answer["state"].as_str()), (202, Some("handing_over")), "{answer}");
    wait_for("the old version to resume", Duration::from_secs(90), || host.output().contains("update: service resumed as v0.5.0"));
    assert!(host.output().contains("update: not applied: the candidate was not ready"), "{}
candidate: {}", host.output(), world.trial_log());
    assert_eq!(world.who().map(|(version, _)| version).as_deref(), Some(OLD));
    assert_eq!(world.sessions(), before);
    assert_eq!(world.shell_starts(), 4);
    assert_eq!(world.selection(), (Slot::A, None));
    // The candidate is gone: nothing holds the trial lock, the slot can
    // be staged into again.
    let first = world.post("/update/apply", json!({})).json().unwrap();
    assert_eq!(first["state"], "confirm", "{first}");
}

const NO_WAY_BACK: &str = "After this update the previous version cannot read the sessions any more: there is no way back with the sessions intact.";

/// BT-002 FR-15, BT-006 FR-19 (2026-12-09): an update that raises the
/// store's format is not applied on the normal way without the consent to
/// exactly that — not by the command line, not by a request, with a notice
/// or without sessions to announce it to — and nothing is ended. With the
/// consent it is applied.
#[test]
fn an_update_that_raises_the_store_format_needs_the_consent_on_the_normal_way() {
    let world = World::new();
    let (_host, before) = world.host_with_two_tabs(&[]);
    let pid = world.who().unwrap().1;
    world.releases.publish_with_store_format("0.5.1", Wrong::Nothing, browser_terminal::update::manifest::STORE_FORMAT + 1);

    let untouched = |what: &str| {
        assert_eq!(world.who(), Some((OLD.to_string(), pid)), "{what}");
        assert_eq!(world.sessions(), before, "{what}");
        assert_eq!(world.selection(), (Slot::A, None), "{what}");
    };
    let cli = world.cli(&["apply"], &[]);
    let said = format!("{}\n{}", String::from_utf8_lossy(&cli.stdout), String::from_utf8_lossy(&cli.stderr));
    assert_eq!(cli.status.code(), Some(3), "{said}");
    assert!(said.contains("v0.5.1 is staged and not applied.") && said.contains(NO_WAY_BACK) && said.contains("Applying needs --accept-store-format."), "{said}");
    untouched("apply");
    let answer = world.post("/update/apply", json!({ "mode": "apply" })).json().unwrap();
    assert_eq!((answer["state"].as_str(), answer["fallback_stops"].as_bool()), (Some("needs_consent"), Some(true)), "{answer}");
    // Confirming first: the ticket alone does not go on either.
    let confirm = world.post("/update/apply", json!({})).json().unwrap();
    assert_eq!((confirm["state"].as_str(), confirm["fallback_stops"].as_bool()), (Some("confirm"), Some(true)), "{confirm}");
    let again = world.post("/update/apply", json!({ "version": "0.5.1", "ticket": confirm["ticket"]["token"] })).json().unwrap();
    assert_eq!(again["state"], "confirm", "{again}");
    untouched("the ticket without the consent");
    assert_eq!(world.shell_starts(), 2, "a shell was ended and started again");

    let cli = world.cli(&["apply", "--accept-store-format"], &[]);
    let said = format!("{}\n{}", String::from_utf8_lossy(&cli.stdout), String::from_utf8_lossy(&cli.stderr));
    assert_eq!(cli.status.code(), Some(0), "{said}");
    world.wait_serving("0.5.1");
    assert_eq!(world.sessions(), before);
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
}

/// The same update on the forced way (`--now`; 2026-12-09, Issue #124):
/// asking for it to be applied at once is the consent. It is applied
/// without `--accept-store-format` — and it is said, to whoever asked and
/// in what the product prints, that there is no way back with the
/// sessions intact, and that this was not asked.
#[test]
fn an_update_that_raises_the_store_format_is_applied_at_once_on_the_forced_way_and_says_so() {
    let world = World::new();
    let (host, before) = world.host_with_two_tabs(&[]);
    world.releases.publish_with_store_format("0.5.1", Wrong::Nothing, browser_terminal::update::manifest::STORE_FORMAT + 1);

    let cli = world.cli(&["apply", "--now"], &[]);
    let said = format!("{}\n{}", String::from_utf8_lossy(&cli.stdout), String::from_utf8_lossy(&cli.stderr));
    assert_eq!(cli.status.code(), Some(0), "{said}");
    assert!(said.contains("updating to v0.5.1"), "{said}");
    assert!(said.contains(NO_WAY_BACK), "it is not said that there is no way back: {said}");
    assert!(said.contains("--now") && said.contains("--accept-store-format was not asked for"), "{said}");
    world.wait_serving("0.5.1");
    assert_eq!(world.sessions(), before);
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
    world.wait_headline("updated to 0.5.1");
    assert!(
        host.output().contains("update: v0.5.1 raises the store's format: the version before cannot read the sessions any more. Applied at once, as asked: the consent was not asked for"),
        "{}",
        host.output()
    );
}

/// The forced way as a request (the tray's "at once" item makes the same
/// one): `{"mode": "now"}` without `accept_store_format`.
#[test]
fn the_forced_request_says_that_the_consent_was_implied() {
    let world = World::new();
    let (_host, before) = world.host_with_two_tabs(&[]);
    world.releases.publish_with_store_format("0.5.1", Wrong::Nothing, browser_terminal::update::manifest::STORE_FORMAT + 1);
    let reply = world.post("/update/apply", json!({ "mode": "now" }));
    let answer = reply.json().unwrap();
    assert_eq!((reply.status, answer["state"].as_str()), (202, Some("handing_over")), "{answer}");
    assert_eq!((answer["fallback_stops"].as_bool(), answer["store_format_consent"].as_str()), (Some(true), Some("implied")), "{answer}");
    world.wait_serving("0.5.1");
    assert_eq!(world.sessions(), before);
}

/// What of the store (BT-003 FR-43) a final save cannot write.
enum Unwritable {
    /// The index: it is written to `sessions.index.json.tmp` first, and a
    /// directory of that name is in the way.
    Index,
    /// The history of one session: a directory is where its file was.
    /// The index and the other session's history can be written.
    OneHistory,
}

/// BT-004 AC-5, NFR-2: the final save cannot be written. Nothing is
/// ended: the same shells, the same server, "failed: final save" — and
/// once the store can be written again, the update goes through.
#[test]
fn a_final_save_that_fails_ends_no_session() {
    a_final_save_that_fails(Unwritable::Index);
}

/// The same, where it is one session's history that cannot be written
/// (BT-003 FR-45: the final save is the histories and the index).
#[test]
fn a_final_save_that_cannot_write_one_history_ends_no_session() {
    a_final_save_that_fails(Unwritable::OneHistory);
}

fn a_final_save_that_fails(unwritable: Unwritable) {
    let world = World::new();
    let (_host, before) = world.host_with_two_tabs(&[]);
    let pid = world.who().unwrap().1;
    let page = world.attach(&before[0].0);
    world.releases.publish("0.5.1", Wrong::Nothing);
    // The store as it is before anything is in the way: both sessions,
    // with what was typed.
    let stored_before = world.stored();
    assert_eq!(stored_before.len(), 2);
    let history = world.config_dir.join("history").join(format!("open-{}.log", before[0].0));
    let (in_the_way, moved_away) = match unwritable {
        Unwritable::Index => (world.config_dir.join("sessions.index.json.tmp"), None),
        Unwritable::OneHistory => (history.clone(), Some(world.config_dir.join("history").join("moved-away"))),
    };
    if let Some(away) = &moved_away {
        fs::rename(&history, away).unwrap();
    }
    fs::create_dir(&in_the_way).unwrap();
    // Something to save: the final save has output to bring that is not
    // on disk yet (the delayed save of it fails as well).
    world.type_line(&before[0].0, "typed before the final save");
    world.type_line(&before[1].0, "typed before the final save");
    let (code, answer) = world.apply();
    assert_eq!((code, answer["state"].as_str(), answer["error"].as_str()), (200, Some("failed"), Some("failed: final save")), "{answer}");
    assert_eq!(world.who(), Some((OLD.to_string(), pid)));
    assert_eq!(world.sessions(), before);
    assert_eq!(world.shell_starts(), 2, "a shell was ended and started again");
    assert_eq!(world.selection(), (Slot::A, None));
    // The page was told, and told again that it is over; it stays attached.
    wait_for("the page to hear that service resumed", Duration::from_secs(10), || page.types().contains(&"resumed".to_string()));
    assert!(page.types().contains(&"updating".to_string()) && !page.closed(), "{:?}", page.types());
    // The shells are the ones that were there: they still answer.
    world.type_line(&before[0].0, "still here");
    // Without a ticket and at once (BT-004 FR-26, AC-15): the final save
    // is not skipped by either way — nothing is ended, and it says why.
    for way in [&["apply"][..], &["apply", "--now"]] {
        let cli = world.cli(way, &[]);
        let said = String::from_utf8_lossy(&cli.stderr).into_owned();
        assert_eq!(cli.status.code(), Some(1), "{way:?}: {said}\n{}", String::from_utf8_lossy(&cli.stdout));
        assert!(said.contains("the update was not applied: failed: final save"), "{way:?}: {said}");
        assert_eq!(world.who(), Some((OLD.to_string(), pid)));
        assert_eq!(world.sessions(), before);
    }
    assert_eq!(world.shell_starts(), 2, "a shell was ended and started again");
    // The confirmation is still there for whoever asks for it.
    let cli = world.cli(&["apply", "--confirm"], &[]);
    assert_eq!(cli.status.code(), Some(3), "{}", String::from_utf8_lossy(&cli.stderr));
    let headline = world.headline();
    assert!(headline.starts_with("update to 0.5.1 failed; service running"), "{headline}");

    fs::remove_dir(&in_the_way).unwrap();
    if let Some(away) = &moved_away {
        fs::rename(away, &history).unwrap();
    }
    let (code, answer) = world.apply();
    assert_eq!((code, answer["state"].as_str()), (202, Some("handing_over")), "{answer}");
    world.wait_serving("0.5.1");
    assert_eq!(world.sessions(), before);
    // The final save that went through brought everything: what the store
    // held before, what was typed while it could not be written, and —
    // written by the new version — one restore marker.
    let stored_after = world.stored();
    assert_eq!(stored_after.keys().collect::<Vec<_>>(), stored_before.keys().collect::<Vec<_>>());
    for (id, held) in &stored_before {
        let holds = &stored_after[id];
        assert!(holds.starts_with(held), "{id}: the store does not begin with what it held before the failed saves");
        let added = String::from_utf8_lossy(&holds[held.len()..]).into_owned();
        assert!(added.contains("got: typed before the final save") && added.contains("got: still here") == (*id == before[0].0), "{id}: {added:?}");
        assert_eq!(added.matches("session restored after restart").count(), 1, "{id}: {added:?}");
    }
}

/// The product holds its shells in a Job of its own: killed outright, it
/// leaves no shell behind — and the next version, started
/// through the mediator, is not in that Job (every update test above
/// would lose its candidate with the old version otherwise).
#[test]
fn a_killed_host_leaves_no_shell_behind() {
    let world = World::new();
    let (mut host, _before) = world.host_with_two_tabs(&[]);
    let shells: Vec<u32> = fs::read_to_string(&world.count).unwrap().lines().map(|line| line.split(' ').next().unwrap().parse().unwrap()).collect();
    assert_eq!(shells.len(), 2);
    let running = stub_runs;
    assert!(shells.iter().all(|pid| running(*pid)), "the shells are not running to begin with");
    kill_product(world.who().unwrap().1);
    let _ = host.exit_code(Duration::from_secs(10));
    wait_for("the shells to end with the host", Duration::from_secs(15), || !shells.iter().any(|pid| running(*pid)));
}

// ============================================================== the real page

/// Run the browser side (`conformance/update-ui.js`): a real browser on
/// the real page, two tabs, the update applied while they are open.
fn page_across_an_update(world: &World, mode: &[&str]) {
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("conformance");
    assert!(
        conformance.join("node_modules").join("playwright-core").exists(),
        "this test drives a browser: run `npm ci` in rust/conformance first"
    );
    let ran = Command::new("node")
        .current_dir(&conformance)
        .arg("update-ui.js")
        .args([format!("http://{}", world.address()).as_str(), world.token.as_str(), "0.5.1"])
        .args(mode)
        .stdin(Stdio::null())
        .output()
        .expect("run node");
    assert!(
        ran.status.success(),
        "the page did not come through the update:
{}
{}
candidate: {}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr),
        world.trial_log()
    );
}

/// A world whose tabs have a shell that the page's script knows the prompt of:
/// PowerShell, or a bash with a home of its own. The second value belongs in
/// the host's environment.
fn world_for_the_page() -> (World, Vec<(&'static str, String)>) {
    if cfg!(windows) {
        return (World::with_shell(None), vec![]);
    }
    let world = World::with_shell(Some("/bin/bash".into()));
    let home = world.root.join("home");
    fs::create_dir_all(&home).unwrap();
    // (What `writePosixHome` of `conformance/lib.js` writes.)
    fs::write(home.join(".bash_profile"), "PS1='bt$ '\nunset PROMPT_COMMAND\nunset HISTFILE\n").unwrap();
    (world, vec![("HOME", home.to_str().unwrap().to_owned())])
}

/// Issue #81 with the real page (BT-002 FR-32, FR-33): the page says an
/// update is under way, keeps its tabs, and comes back by itself to the
/// tab it was on — history, restore line once, a shell that answers.
#[test]
#[ignore = "drives a browser through rust/conformance (npm ci there first); CI runs it after the conformance harness"]
fn the_page_keeps_its_tabs_across_an_update() {
    let (world, home) = world_for_the_page();
    // Hold the handover across a full five-second session list poll.
    let mut env = vec![("BT_DEBUG_UPDATE_PAUSE_SAVED", "1")];
    env.extend(home.iter().map(|(name, value)| (*name, value.as_str())));
    let mut host = world.start_host(&env);
    world.wait_serving(OLD);
    world.releases.publish("0.5.1", Wrong::Nothing);
    page_across_an_update(&world, &[]);
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0), "{}", host.output());
    assert_eq!(world.who().map(|(version, _)| version).as_deref(), Some("0.5.1"));
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
    world.wait_headline("updated to 0.5.1");
}

/// The same when the update fails on trial: the old version takes the
/// port again and the page comes back to it, tabs and all.
#[test]
#[ignore = "drives a browser through rust/conformance (npm ci there first); CI runs it after the conformance harness"]
fn the_page_keeps_its_tabs_when_the_update_fails() {
    let (world, home) = world_for_the_page();
    let mut env = vec![("BT_DEBUG_UPDATE_DIE_AT", "candidate:ready")];
    env.extend(home.iter().map(|(name, value)| (*name, value.as_str())));
    let host = world.start_host(&env);
    world.wait_serving(OLD);
    world.releases.publish("0.5.1", Wrong::Nothing);
    page_across_an_update(&world, &["failed"]);
    assert!(host.output().contains("update: service resumed as v0.5.0"), "{}", host.output());
    assert_eq!(world.who().map(|(version, _)| version).as_deref(), Some(OLD));
    assert_eq!(world.selection(), (Slot::A, None));
}

/// BT-001 FR-16: nobody has asked for it. Started by its own entry, and with
/// a version before it that knows of kept terminals, bt leaves the programs
/// alone when it is updated and when it is killed, and Quit ends them.
#[test]
fn the_programs_in_the_tabs_go_on_over_an_update_and_a_crash() {
    struct Ends<'a>(&'a World);
    impl Drop for Ends<'_> {
        fn drop(&mut self) {
            for pid in fs::read_to_string(&self.0.count).unwrap_or_default().lines().filter_map(|l| l.split(' ').next()?.parse().ok()) {
                if std::thread::panicking() && stub_runs(pid) {
                    ProcessId { pid, created: browser_terminal::update::process::created_at(pid).unwrap_or(0) }.kill();
                }
            }
        }
    }
    let world = World::new();
    let _ends = Ends(&world);
    let picks = world.picks();
    let env = [("BT_DEBUG_KEEP_TERMINALS", ""), ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap())];
    let (mut host, before) = world.host_with_two_tabs(&env);
    let shells: Vec<u32> = fs::read_to_string(&world.count).unwrap().lines().map(|l| l.split(' ').next().unwrap().parse().unwrap()).collect();
    let go_on = |host: &Host| {
        assert_eq!(world.sessions(), before, "{}\n{}", host.output(), world.trial_log());
        assert_eq!(world.shell_starts(), 2, "{}", host.output());
        assert!(shells.iter().all(|pid| stub_runs(*pid)), "{}", host.output());
    };
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    let pid = world.wait_serving("0.5.1");
    world.wait_headline("updated to 0.5.1");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0), "{}", host.output());
    go_on(&host);

    kill_product(pid);
    world.wait_nobody_answers();
    std::thread::sleep(Duration::from_secs(1));
    assert!(shells.iter().all(|pid| stub_runs(*pid)));
    let mut next = world.start_host(&env);
    let pid = world.wait_serving("0.5.1");
    go_on(&next);

    world.pick(&format!("quit@{pid}"));
    assert_eq!(next.exit_code(Duration::from_secs(60)), Some(0), "{}", next.output());
    wait_for("the programs to end", Duration::from_secs(20), || !shells.iter().any(|pid| stub_runs(*pid)) && !world.config_dir.join("pty-supervisor").exists());
}

/// BT-007 FR-11: until the switch from the Node version is through, the
/// installer can go back, and ends this server with all that it has started.
#[test]
fn new_terminals_are_kept_once_the_switch_from_the_node_version_is_through() {
    use browser_terminal::installer::progress::{self, Initial, Reached, Record};
    let world = World::new();
    let picks = world.picks();
    let initial = Initial { node_tree: world.root.clone(), config: world.config.clone(), node_running: false, node_registered: false };
    let record = Record::begin(initial, 1);
    progress::write(&world.install, &record.at(Reached::NodeStopped, 2)).unwrap();
    let mut host = world.start_host(&[("BT_DEBUG_KEEP_TERMINALS", ""), ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap())]);
    world.wait_serving(OLD);
    let kept = |id: &str| world.config_dir.join("pty-supervisor").join(id).join("startup").exists();
    let first = world.create_session("first");
    wait_for("its shell", Duration::from_secs(20), || world.shell_starts() == 1);
    assert!(!kept(&first) && host.output().contains("the switch from the Node version is not through yet"), "{}", host.output());
    // The same server, and nobody told it.
    progress::write(&world.install, &record.at(Reached::Done, 3)).unwrap();
    let second = world.create_session("second");
    wait_for("its shell", Duration::from_secs(20), || world.shell_starts() == 2);
    assert!(!kept(&first) && kept(&second), "{}", host.output());
    world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
}

/// Two servers of one install, each with a config of its own: one of them
/// updates it, and the other is not the confirmed version any more. It goes on
/// with its terminals, closes them and ends them at Quit (BT-005 FR-21).
#[test]
fn a_server_goes_on_with_its_terminals_when_another_one_has_updated_the_install() {
    let world = World::new();
    let picks = world.picks();
    let (mut host, before) = world.host_with_two_tabs(&[("BT_DEBUG_KEEP_TERMINALS", ""), ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap())]);
    let shells: Vec<u32> = fs::read_to_string(&world.count).unwrap().lines().map(|l| l.split(' ').next().unwrap().parse().unwrap()).collect();
    let state = world.config_dir.join("pty-supervisor");
    let kept = |id: &str| state.join(id).join("startup").exists();
    assert!(before.iter().all(|(id, _, _)| kept(id)), "{}", host.output());
    let next = layout::product_path(&world.install, Slot::B);
    fs::create_dir_all(next.parent().unwrap()).unwrap();
    place_product(&next, &versioned("0.5.1"));
    selection::write(&world.install, &Selection::new(Slot::B, Some(Slot::A)).unwrap()).unwrap();

    // Both answer still, a new one ends with this server, and one is closed.
    let third = world.create_session("third");
    wait_for("its shell", Duration::from_secs(20), || world.shell_starts() == 3);
    assert!(!kept(&third), "{}", host.output());
    world.type_line(&before[0].0, "typed after the update");
    wait_for("what was typed", Duration::from_secs(20), || world.transcript(&before[0].0).contains("typed after the update"));
    assert_eq!(world.post(&format!("/api/sessions/{}/close", before[0].0), json!({})).status, 200);
    wait_for("the closed one to end", Duration::from_secs(20), || !kept(&before[0].0));
    assert_eq!(shells.iter().filter(|pid| stub_runs(**pid)).count(), 1, "{}", host.output());
    world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
    wait_for("the programs to end", Duration::from_secs(20), || !shells.iter().any(|pid| stub_runs(*pid)) && !state.exists());
}

/// When Quit comes (BT-002 FR-49), and who is asked.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Quit {
    /// The old version, which does not hear whom it has started.
    #[cfg_attr(not(unix), allow(dead_code))]
    Starting,
    /// The old version, while the next one is being tried.
    Trying,
    /// The old version, which has handed over already.
    HandedOver,
    /// The next version, which is alone and not committed.
    Alone,
    /// The next version, committed, and before it has the tabs.
    Committed,
}

/// Not Quit in the tray: the black window that bt was started in is closed.
/// Windows leaves it 5 seconds then.
const WINDOW_CLOSES: (&str, &str) = ("BT_TEST_WINDOW_CLOSES", "1");

/// Close the console window of this process, as its ✕ does.
#[cfg(windows)]
fn close_the_window_of(world: &World, pid: u32) {
    let script = world.root.join("close.ps1");
    fs::write(
        &script,
        r#"
$k = Add-Type -PassThru -Namespace BtTest -Name Window -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern bool FreeConsole();
[DllImport("kernel32.dll")] public static extern bool AttachConsole(uint pid);
[DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow();
[DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassNameW(IntPtr w, System.Text.StringBuilder name, int max);
[DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr w, uint message, IntPtr a, IntPtr b);
'@
[void]$k::FreeConsole()
if (-not $k::AttachConsole([uint32]$args[0])) { exit 2 }
$window = $k::GetConsoleWindow()
[void]$k::FreeConsole()
$name = New-Object System.Text.StringBuilder 100
[void]$k::GetClassNameW($window, $name, 100)
# (A terminal has it: the window that is seen is another one.)
if ($name.ToString() -ne 'ConsoleWindowClass') { [Console]::Error.WriteLine("window $window of class '$name'"); exit 3 }
if (-not $k::PostMessageW($window, 0x10, [IntPtr]::Zero, [IntPtr]::Zero)) { exit 4 }
exit 0
"#,
    )
    .unwrap();
    let mut command = Command::new("powershell.exe");
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000); // CREATE_NO_WINDOW
    let ran = command.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]).arg(&script).arg(pid.to_string()).output().unwrap();
    let why = match ran.status.code() {
        Some(0) => return,
        Some(2) => "it has no console",
        Some(3) => "it has no window of the classic console",
        _ => "it failed",
    };
    panic!("the window of {pid} was not closed: {why}\n{}", String::from_utf8_lossy(&ran.stderr));
}

/// Wherever it comes: bt ends, everything it had ends with it, and the tabs
/// are there at the next start.
fn quits_during_an_update(when: Quit, extra: &[(&str, &str)]) {
    let world = World::new();
    let (picks, gate) = (world.picks(), world.root.join("gate"));
    fs::write(&gate, []).unwrap();
    let gate_name = gate.to_str().unwrap();
    let mut env = vec![("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap()), ("BT_DEBUG_UPDATE_GATE", gate_name)];
    let (point, waits) = match when {
        Quit::Starting => (Some(("BT_DEBUG_UPDATE_DIE_AT", "mediator:after-start")), "on trial"),
        Quit::Trying => (None, "on trial"),
        Quit::HandedOver => (Some(("BT_DEBUG_UPDATE_WAIT_AT", "predecessor:after-permit")), "waiting at predecessor:after-permit"),
        Quit::Alone => (Some(("BT_DEBUG_UPDATE_WAIT_AT", "candidate:before-commit")), "waiting at candidate:before-commit"),
        Quit::Committed => (Some(("BT_DEBUG_UPDATE_WAIT_AFTER_COMMIT", gate_name)), "waiting after commit"),
    };
    env.extend(point);
    env.extend(extra);
    let (mut host, before) = world.host_with_two_tabs(&env);
    let old = world.who().unwrap().1;
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    wait_for(waits, Duration::from_secs(60), || world.trial_log().contains(waits));
    let asked = match when {
        Quit::Starting | Quit::Trying | Quit::HandedOver => old,
        Quit::Alone | Quit::Committed => world.who().unwrap().1,
    };
    assert_eq!(asked == old, matches!(when, Quit::Starting | Quit::Trying | Quit::HandedOver));
    let closes = extra.contains(&WINDOW_CLOSES);
    #[cfg(windows)]
    if closes {
        let created = browser_terminal::update::process::created_at(asked).unwrap();
        close_the_window_of(&world, asked);
        let from = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(500));
        fs::remove_file(&gate).unwrap();
        // (Before Windows ends it, which is after 5 seconds.)
        wait_for("bt to end by itself", Duration::from_secs(30), || browser_terminal::update::process::created_at(asked) != Some(created));
        let took = from.elapsed();
        assert!(took < Duration::from_millis(4500), "{took:?}\n{}", host.output());
        // (Its launcher had the same window.)
        host.exit_code(Duration::from_secs(60));
    }
    if !closes {
        world.pick(&format!("quit@{asked}"));
        // (Until it has been read.)
        std::thread::sleep(Duration::from_millis(500));
        fs::remove_file(&gate).unwrap();
        assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
    }
    let shells = || -> Vec<u32> { fs::read_to_string(&world.count).unwrap().lines().map(|l| l.split(' ').next().unwrap().parse().unwrap()).collect() };
    let said = || format!("{when:?}\n{}\n{}", host.output(), world.trial_log());
    wait_for("every shell to end", Duration::from_secs(60), || world.who().is_none() && !shells().iter().any(|pid| stub_runs(*pid)));
    // Why is on record (BT-006 FR-9), by each that was asked or told.
    let audit = fs::read_to_string(world.config_dir.join("audit.log")).unwrap();
    let reasons: Vec<_> = audit.lines().filter_map(|line| line.split_once("\tserver stopping: ").map(|(_, why)| why)).collect();
    let expected: &[&str] = match when {
        Quit::HandedOver if closes => &["the console window was closed (during the handover: the next process ends too)", "Quit, or a signal, during the update"],
        Quit::HandedOver => &["Quit in the tray (during the handover: the next process ends too)", "Quit, or a signal, during the update"],
        _ if closes => &["the console window was closed"],
        _ => &["Quit in the tray"],
    };
    assert_eq!(reasons, expected, "{}", said());
    // (Also not a moment later.)
    std::thread::sleep(Duration::from_secs(2));
    assert!(world.who().is_none(), "{}", said());
    // None was started only to end.
    assert_eq!(shells().len(), 2, "{}", said());
    assert!(!world.config_dir.join("pty-supervisor").exists(), "{}", said());
    let (slots, version, headline) = match when {
        Quit::Starting | Quit::Trying => ((Slot::A, None), OLD, "no update applied; service stopped as before"),
        _ => ((Slot::B, Some(Slot::A)), "0.5.1", "updated to 0.5.1"),
    };
    assert_eq!(world.selection(), slots, "{}", said());
    assert!(world.headline().starts_with(headline), "{}\n{}", world.headline(), said());
    let _next = world.start_host(extra);
    world.wait_serving(version);
    assert_eq!(world.sessions(), before, "{}", said());
    for ((id, _, _), line) in before.iter().map(|tab| (tab, ["cargo build", "tail -f log"])) {
        let text = world.transcript(id);
        assert_eq!(line.iter().filter(|line| text.contains(&format!("got: {line}"))).count(), 1, "{text}");
    }
    wait_for("a new shell for each tab", Duration::from_secs(20), || shells().len() == 4);
    for (id, _, _) in &before {
        let _ = world.request("DELETE", &format!("/sessions/{id}"), None);
    }
    wait_for("the shells to go", Duration::from_secs(20), || !shells().iter().any(|pid| stub_runs(*pid)));
    // (Where they were kept: also those that kept them.)
    wait_for("the holders to go", Duration::from_secs(20), || !world.config_dir.join("pty-supervisor").exists());
}

#[test]
fn a_quit_while_an_update_is_being_tried_comes_first() {
    quits_during_an_update(Quit::Trying, &[]);
}
/// The one that starts the next version was hit too, and could not say whom it
/// had started: nobody brings bt back.
#[cfg(unix)]
#[test]
fn a_quit_while_the_next_version_is_started_is_not_undone() {
    quits_during_an_update(Quit::Starting, &[]);
}
#[test]
fn a_quit_after_the_handover_is_for_the_next_version() {
    quits_during_an_update(Quit::HandedOver, &[]);
}
#[cfg(windows)]
#[test]
fn a_window_that_is_closed_during_an_update_ends_all() {
    for when in [Quit::Trying, Quit::HandedOver] {
        quits_during_an_update(when, &[WINDOW_CLOSES]);
    }
}
#[test]
fn a_quit_before_the_commit_ends_nothing_half() {
    quits_during_an_update(Quit::Alone, &[]);
    quits_during_an_update(Quit::Committed, &[]);
}


/// Quit as soon as the next version serves, and before it has written that
/// down: the update is on record as what it was, and not as one whose service
/// failed (BT-002 FR-36, FR-49).
#[test]
fn a_quit_right_after_an_update_leaves_it_on_record() {
    let world = World::new();
    let (picks, gate) = (world.picks(), world.root.join("gate"));
    fs::write(&gate, []).unwrap();
    let env = [
        ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap()),
        ("BT_DEBUG_UPDATE_GATE", gate.to_str().unwrap()),
        ("BT_DEBUG_UPDATE_WAIT_AT", "candidate:before-record"),
    ];
    let (mut host, before) = world.host_with_two_tabs(&env);
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
    let waits = "waiting at candidate:before-record";
    wait_for(waits, Duration::from_secs(60), || world.trial_log().contains(waits));
    world.pick(&format!("quit@{}", world.who().unwrap().1));
    // (Until it stops, which goes on record before it does.)
    let audit = world.config_dir.join("audit.log");
    wait_for("the end", Duration::from_secs(20), || fs::read_to_string(&audit).unwrap().contains("server stopping: Quit in the tray"));
    std::thread::sleep(Duration::from_secs(1));
    fs::remove_file(&gate).unwrap();
    wait_for("bt to end", Duration::from_secs(30), || world.who().is_none());
    world.wait_headline("updated to 0.5.1");
    // (The process goes a moment after its port.)
    std::thread::sleep(Duration::from_secs(2));
    let _next = world.start_host(&[]);
    world.wait_serving("0.5.1");
    assert_eq!((world.headline().as_str(), world.sessions()), ("updated to 0.5.1", before), "{}", world.trial_log());
}

/// Every tab waits, and says why; nobody starts a second shell for one.
fn all_wait(world: &World, before: &[(String, String, bool)], shells: usize) {
    let rows = world.get("/sessions").json().unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), before.len(), "{rows:?}");
    for (id, _, _) in before {
        let row = rows.iter().find(|row| row["id"] == *id).unwrap();
        let why = row["held"].as_str().unwrap_or_default();
        assert!(why.contains("the terminals that were kept cannot be told") && row["alive"] != true, "{row}");
    }
    assert_eq!(world.shell_starts(), shells);
    assert!(world.config_dir.join("pty-supervisor/activation.json").is_file());
}

/// What nobody knows appears after the selection changed, before the restore:
/// the candidate keeps the commit and serves, and its tabs wait.
#[test]
fn supervisor_state_after_commit_keeps_the_selection_and_the_tabs_wait() {
    let world = World::new();
    let gate = world.root.join("wait after commit");
    fs::write(&gate, []).unwrap();
    let (mut host, before) = world.host_with_two_tabs(&[
        ("BT_DEBUG_UPDATE_WAIT_AFTER_COMMIT", gate.to_str().unwrap()),
    ]);
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!((code, answer["state"].as_str()), (202, Some("handing_over")), "{answer}");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
    wait_for("the committed candidate before restore", Duration::from_secs(30), || {
        world.trial_log().contains("waiting after commit") || world.shell_starts() > before.len()
    });
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
    assert_eq!(world.shell_starts(), before.len());
    let stamp = world.store_stamp();
    assert!(!stamp.is_empty());
    something_unknown_is_kept(&world);
    fs::remove_file(&gate).unwrap();
    world.wait_serving("0.5.1");
    world.wait_headline("updated to 0.5.1");
    all_wait(&world, &before, before.len());
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
}

/// It appears before an update: that is not applied, and the version that
/// is there goes on with its own tabs, whose programs were its own.
#[test]
fn supervisor_state_that_nobody_knows_stops_an_update() {
    let world = World::new();
    let picks = world.picks();
    let (mut host, before) = world.host_with_two_tabs(&[("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap())]);
    let pid = world.who().unwrap().1;
    world.releases.publish("0.5.1", Wrong::Nothing);
    something_unknown_is_kept(&world);
    let (code, answer) = world.apply();
    assert_eq!((code, answer["state"].as_str()), (202, Some("handing_over")), "{answer}");
    wait_for("the old version to resume", Duration::from_secs(60), || host.output().contains("update: service resumed as v0.5.0"));
    assert!(host.output().contains("something unknown is among them"), "{}\n{}", host.output(), world.trial_log());
    assert_eq!(world.who(), Some((OLD.to_string(), pid)));
    assert_eq!(world.selection(), (Slot::A, None));
    assert_eq!(world.sessions(), before);
    assert!(world.config_dir.join("pty-supervisor/activation.json").is_file());
    world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
}

/// BT-001 FR-7/16: OS refusal of the confirmed executable makes the
/// launcher try the previous version. It, too, looks before it restores.
#[test]
fn supervisor_state_also_holds_the_tabs_of_the_previous_version() {
    let world = World::new();
    let picks = world.picks();
    let (mut host, before) = world.host_with_two_tabs(&[("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap())]);
    world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
    let broken = layout::product_path(&world.install, Slot::B);
    fs::create_dir_all(broken.parent().unwrap()).unwrap();
    place_product(&broken, b"invalid executable");
    selection::write(&world.install, &Selection::new(Slot::B, Some(Slot::A)).unwrap()).unwrap();
    something_unknown_is_kept(&world);
    fs::remove_file(&picks).unwrap();
    let mut previous = world.start_host(&[("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap())]);
    world.wait_serving(OLD);
    all_wait(&world, &before, 2);
    world.pick("quit");
    assert_eq!(previous.exit_code(Duration::from_secs(60)), Some(0), "{}", previous.output());
    // Without it, the same version has them back.
    fs::remove_dir_all(world.config_dir.join("pty-supervisor")).unwrap();
    let mut previous = world.start_host(&[]);
    world.wait_serving(OLD);
    assert_eq!(world.sessions(), before);
    assert_eq!(world.shell_starts(), 4);
    assert_eq!(world.selection(), (Slot::B, Some(Slot::A)));
    // And an update from there is the way out (BT-001 FR-8).
    world.releases.publish("0.5.2", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    world.wait_serving("0.5.2");
    world.wait_headline("updated to 0.5.2");
    assert_eq!(previous.exit_code(Duration::from_secs(20)), Some(0), "{}", previous.output());
    assert_eq!(world.sessions(), before);
}

#[cfg(all(feature = "supervisor-lab", debug_assertions))]
#[path = "../spikes/291/comparison.rs"]
mod comparison;

#[cfg(all(feature = "supervisor-lab", debug_assertions))]
#[path = "support/kept_updates.rs"]
mod kept_updates;

#[cfg(all(feature = "supervisor-lab", debug_assertions))]
#[path = "support/real_cli.rs"]
mod real_cli;
