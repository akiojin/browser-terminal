//! `browser-terminal install`, end to end (BT-007 version 5; Windows, macOS).
//!
//! The installer is the product binary of this build, with the launcher
//! entries it carries. The Node version is a stand-in (`tests/node-stub`):
//! the same command line and the same lines, run by the real `node`. Each
//! test has a machine of its own — a config directory (through `APPDATA`;
//! macOS: `HOME`), an install directory, a key of its own in place of the
//! user's `Run` key (macOS: a directory of agents of its own), a task
//! name nobody has — so nothing the machine really uses is looked at or
//! touched. launchd is never asked anything.
#![cfg(any(windows, target_os = "macos"))]

use browser_terminal::autostart::{self, registry};
use browser_terminal::installer::progress::{self, Reached};
use browser_terminal::update::local;
use browser_terminal::update::process::{self, ProcessId};
use bt_install::layout::{self, ENTRY_FILES};
use bt_install::selection::{self, Slot};
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const PRODUCT: &str = env!("CARGO_BIN_EXE_browser-terminal");
const NODE_VERSION: &str = "0.4.0";
const NODE_IMAGE: &str = if cfg!(windows) { "node.exe" } else { "node" };
const STORE: &str = r#"{"version":1,"sessions":[{"id":"sess0001","name":"shell-1","user_name":"build","cwd":"C:\\","created_at":"2026-12-01T10:00:00.000+09:00","alive":true,"scrollback":"aGVsbG8NCg=="},{"id":"sess0002","name":"shell-2","user_name":null,"cwd":"C:\\","created_at":"2026-12-01T11:00:00.000+09:00","alive":true,"scrollback":""}]}"#;

fn wait_for(what: &str, within: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &Path, base: &Path, into: &mut Vec<(String, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap().map(|entry| entry.unwrap()) {
            if entry.path().is_dir() {
                walk(&entry.path(), base, into);
            } else {
                into.push((entry.path().strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/"), fs::read(entry.path()).unwrap_or_default()));
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, dir, &mut found);
    found.sort();
    found
}

#[derive(Debug, PartialEq, Eq)]
enum Who {
    Nobody,
    Node,
    Rust(u32),
}

/// One machine's worth.
/// A port nothing listens on, that no other test of this run was given:
/// the system hands the same number out again once it is free, and the
/// tests here run side by side — one's product would be found on the
/// port of another ("on the port there is Other").
fn unused_port() -> u16 {
    static GIVEN: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
    let mut given = GIVEN.lock().unwrap();
    loop {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        if !given.contains(&port) {
            given.push(port);
            return port;
        }
    }
}

struct World {
    root: PathBuf,
    config_dir: PathBuf,
    install: PathBuf,
    node_tree: PathBuf,
    port: u16,
    token: String,
    key_root: String,
    task: String,
    /// Every Rust product seen answering, to end them at the end: the
    /// processes, not their numbers. The system gives a number to another
    /// process once its process has ended — to an installer another test
    /// runs, to another machine's product — and that one is not this
    /// machine's to end.
    seen: std::sync::Mutex<Vec<ProcessId>>,
    /// Whether terminals are kept, as they are by default.
    keeps: bool,
}

impl World {
    fn new() -> World {
        static N: AtomicUsize = AtomicUsize::new(0);
        // A run that was cut off (Ctrl-C, a time limit) had no end to clean
        // up at: the next one does it for it, before it starts anything.
        static CUT_OFF: std::sync::Once = std::sync::Once::new();
        CUT_OFF.call_once(clean_up_after_runs_that_were_cut_off);
        let id = format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let root = std::env::temp_dir().join(format!("{ROOT_PREFIX}{id}"));
        let _ = fs::remove_dir_all(&root);
        let config_dir = if cfg!(windows) {
            root.join("appdata").join("browser-terminal")
        } else {
            root.join("home").join("Library").join("Application Support").join("browser-terminal")
        };
        fs::create_dir_all(&config_dir).unwrap();
        let node_tree = root.join("node version");
        fs::create_dir_all(node_tree.join("src")).unwrap();
        let stub = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("node-stub").join("src");
        for file in ["tray.js", "server.js"] {
            fs::copy(stub.join(file), node_tree.join("src").join(file)).unwrap();
        }
        let port = unused_port();
        World {
            install: root.join("the install"),
            config_dir,
            node_tree,
            port,
            token: "switch-e2e-token-0123456789abcdef".to_string(),
            key_root: key_root(&id),
            task: format!("browser-terminal-test-switch-{id}"),
            root,
            seen: Default::default(),
            keeps: false,
        }
    }

    /// The machine as the Node version left it: a config and a store.
    fn with_node_data() -> World {
        let world = World::new();
        let shell = if cfg!(windows) {
            PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32").join("cmd.exe")
        } else {
            PathBuf::from("/bin/sh")
        };
        fs::write(
            world.config(),
            format!("port = {}\ntoken = \"{}\"\nbind = \"127.0.0.1\"\npersist_sessions = true\nshell = '{}'\n", world.port, world.token, shell.display()),
        )
        .unwrap();
        fs::write(world.store(), STORE).unwrap();
        world
    }

    fn config(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    fn store(&self) -> PathBuf {
        self.config_dir.join("sessions.json")
    }

    fn place(&self) -> autostart::Place {
        if cfg!(windows) {
            autostart::Place { key: format!(r"{}\Run", self.key_root), value: autostart::VALUE_NAME.to_string() }
        } else {
            autostart::Place { key: self.agents().to_string_lossy().into_owned(), value: autostart::VALUE_NAME.to_string() }
        }
    }

    /// macOS: this machine's directory of agents.
    fn agents(&self) -> PathBuf {
        self.root.join("LaunchAgents")
    }

    /// macOS: the Node version's older agent, as it left it.
    fn older_agent(&self) -> PathBuf {
        self.agents().join("com.akiojin.browser-terminal.plist")
    }

    /// As people have it: terminals are kept.
    fn keeping(mut self) -> World {
        self.keeps = true;
        self
    }

    fn env(&self) -> Vec<(String, String)> {
        let text = |path: PathBuf| path.to_string_lossy().into_owned();
        let mut env: Vec<(String, String)> = vec![
            if cfg!(windows) { ("APPDATA".into(), text(self.root.join("appdata"))) } else { ("HOME".into(), text(self.root.join("home"))) },
            ("BT_NO_TRAY".into(), "1".into()),
            ("BT_DEBUG_AUTOSTART_KEY".into(), self.place().key),
            ("BT_DEBUG_NODE_TASK".into(), self.task.clone()),
            ("BT_DEBUG_SWITCH_QUIET_MS".into(), "300".into()),
            ("NODE_STUB_STATE".into(), text(self.root.join("node state"))),
        ];
        // What the installer does where terminals are kept is to refuse
        // (FR-27, below). Elsewhere the shells end with the product.
        if !self.keeps {
            env.push(("BT_DEBUG_KEEP_TERMINALS".into(), "0".into()));
        }
        env
    }

    /// The Node version's command line.
    fn node(&self, words: &[&str]) -> String {
        self.node_with(words, &[])
    }

    fn node_with(&self, words: &[&str], extra: &[(&str, &str)]) -> String {
        let ran = Command::new("node")
            .arg(self.node_tree.join("src").join("tray.js"))
            .args(words)
            .arg("--config")
            .arg(self.config())
            .envs(self.env())
            .envs(extra.iter().copied())
            .stdin(Stdio::null())
            .output()
            .expect("run node (the tests need Node.js on the PATH)");
        assert!(ran.status.success(), "node {words:?}: {}", String::from_utf8_lossy(&ran.stderr));
        String::from_utf8_lossy(&ran.stdout).into_owned()
    }

    /// The Node version running and registered for the login.
    fn node_running_and_registered(&self) {
        self.node(&["start"]);
        self.node(&["autostart", "on"]);
        assert_eq!(self.who(), Who::Node);
        let registered = self.run_value().expect("the Node version's registration");
        assert!(if cfg!(windows) { registered.starts_with("wscript.exe ") } else { registered != self.entry_command() }, "{registered}");
    }

    /// `browser-terminal install <args>`: exit code and what it said.
    fn install(&self, args: &[&str], extra: &[(&str, &str)]) -> (Option<i32>, String) {
        let ran = Command::new(PRODUCT)
            .arg("install")
            .arg("--dir")
            .arg(&self.install)
            .args(args)
            .envs(self.env())
            .envs(extra.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
        assert!(!said.contains(&self.token), "the installer printed the token");
        (ran.status.code(), said)
    }

    fn switch(&self, extra: &[(&str, &str)]) -> (Option<i32>, String) {
        let tree = self.node_tree.to_string_lossy().into_owned();
        self.install(&["--from-node", &tree, "--yes"], extra)
    }

    fn request(&self, path: &str) -> Option<local::Reply> {
        local::request(&format!("127.0.0.1:{}", self.port), "GET", path, &self.token, None, Duration::from_secs(5)).ok()
    }

    fn who(&self) -> Who {
        let Some(answer) = self.request("/version").and_then(|reply| reply.json()) else { return Who::Nobody };
        match (answer["version"].as_str(), answer["pid"].as_u64()) {
            (Some(NODE_VERSION), _) => Who::Node,
            (Some(version), Some(pid)) => {
                assert_eq!(version, browser_terminal::VERSION);
                self.note(pid as u32);
                Who::Rust(pid as u32)
            }
            other => panic!("who is this: {other:?}"),
        }
    }

    fn rust_pid(&self) -> u32 {
        match self.who() {
            Who::Rust(pid) => pid,
            other => panic!("the Rust version does not serve: {other:?}"),
        }
    }

    /// The ids of the sessions the Rust version serves.
    fn sessions(&self) -> Vec<String> {
        let list = self.request("/sessions").and_then(|reply| reply.json()).expect("the session list");
        let mut ids: Vec<String> = list.as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_string()).collect();
        ids.sort();
        ids
    }

    fn run_value(&self) -> Option<String> {
        registry::read(&self.place()).unwrap()
    }

    fn entry_command(&self) -> String {
        if cfg!(windows) {
            format!("\"{}\"", self.install.join("btw.exe").display())
        } else {
            self.install.join("bt").display().to_string()
        }
    }

    /// What the entry's own `autostart on` wrote: its path as the system has
    /// it, which on macOS is not the one it was called by (`/var` is a link).
    fn assert_the_entry_registered_itself(&self) {
        let value = self.run_value().expect("a registration");
        let real = |path: &str| fs::canonicalize(path.trim_matches('"')).unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(real(&value), real(&self.entry_command()));
    }

    fn record(&self) -> Option<progress::Record> {
        progress::read(&self.install).unwrap()
    }

    /// The running process `pid`, if it is the program `image`: its
    /// number together with the time it was created, which no later
    /// process with that number shares.
    fn process(pid: u32, image: &str) -> Option<ProcessId> {
        let created = process::created_at(pid)?;
        let path = process::image_path(pid)?;
        let named = path.file_name()?.to_string_lossy().eq_ignore_ascii_case(image);
        // (The same process still: the image was asked of the one whose
        // creation time this is.)
        (named && process::created_at(pid) == Some(created)).then_some(ProcessId { pid, created })
    }

    /// Remember the product that just answered as `pid`.
    fn note(&self, pid: u32) {
        if let Some(product) = World::process(pid, layout::PRODUCT_FILE) {
            let mut seen = self.seen.lock().unwrap();
            if !seen.contains(&product) {
                seen.push(product);
            }
        }
    }

    /// Whether the product that was seen answering as `pid` still runs.
    /// A later process with its number is not it.
    fn still_runs(&self, pid: u32) -> bool {
        self.seen.lock().unwrap().iter().any(|product| product.pid == pid && product.is_running())
    }

    /// End the product that answers as `pid` right now, outright.
    fn kill(pid: u32) {
        if let Some(product) = World::process(pid, layout::PRODUCT_FILE) {
            product.kill();
        }
    }

    /// The stand-in's server, if it still runs.
    fn node_server(&self) -> Option<ProcessId> {
        node_server_of(&self.root)
    }

    fn kill_rust(&self) {
        if let Who::Rust(pid) = self.who() {
            World::kill(pid);
            wait_for("the Rust version to be gone", Duration::from_secs(20), || self.who() == Who::Nobody);
        }
    }

    /// The state every completed switch ends in.
    fn assert_switched(&self) {
        let pid = self.rust_pid();
        assert_eq!(self.sessions(), ["sess0001", "sess0002"], "the Node version's sessions, restored under their ids");
        assert_eq!(self.run_value(), Some(self.entry_command()), "AC-7, AC-14: the registration is the fixed entry's and nothing else's");
        assert!(!self.config_dir.join("start-browser-terminal.vbs").exists(), "the Node version's wrapper is gone with its registration");
        let record = self.record().expect("the record of the switch");
        assert_eq!(record.reached, Reached::Done);
        assert_eq!(selection::read(&self.install).unwrap().confirmed(), Slot::A);
        // The stand-in's server is gone (what its pid file names is not
        // that server, running).
        assert!(self.root.join("node state").join("server.pid").exists(), "the stand-in's server was started");
        wait_for("the Node version's server to be gone", Duration::from_secs(10), || self.node_server().is_none());
        assert!(!self.older_agent().exists(), "AC-14: the older agent is not left where the system reads it");
        assert_eq!(self.rust_pid(), pid);
    }

    /// The state before a switch, with the Node version running.
    fn assert_node_as_before(&self, registration: &Option<String>) {
        assert_eq!(self.who(), Who::Node, "the Node version answers");
        assert_eq!(&self.run_value(), registration, "the Node version's registration is as it was");
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // Whoever serves now, also one no assertion got to look at (a
        // product left behind keeps what it inherited open, the test
        // run's output among it).
        if let Some(pid) = self.request("/version").and_then(|reply| reply.json()).and_then(|answer| answer["pid"].as_u64()) {
            World::kill(pid as u32);
        }
        // Exactly the processes that were seen: a number that has gone to
        // another process since is left alone.
        for product in self.seen.lock().unwrap().drain(..) {
            product.kill();
        }
        // And whatever else runs from this machine's directory: a product
        // that does not answer on the port was never seen (Issue #244).
        let cleaned = clean_up(&self.root, 20);
        #[cfg(windows)]
        registry::remove_key(&self.key_root);
        // (A second panic while one is under way would end the whole run.)
        if !std::thread::panicking() {
            assert_eq!(cleaned, Ok(()), "the test leaves processes running");
        }
    }
}

// ---- the end of a machine, and of those a run that was cut off left ----

const ROOT_PREFIX: &str = "bt 切替 e2e-";

fn key_root(id: &str) -> String {
    format!(r"Software\browser-terminal-test\switch-{id}")
}

/// Every process of this system that may be asked, by its number. `Err`:
/// the system gave no list — which is not "nothing runs".
fn all_pids() -> Result<Vec<u32>, String> {
    let listed = if cfg!(windows) { Command::new("tasklist").args(["/FO", "CSV", "/NH"]).output() } else { Command::new("ps").args(["-axo", "pid="]).output() };
    let listed = listed.map_err(|e| format!("the processes cannot be listed: {e}"))?;
    // (`"image","pid",…` — the numbers are ASCII whatever the code page
    // of the names is.)
    let pids: Vec<u32> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| if cfg!(windows) { line.split("\",\"").nth(1)?.parse().ok() } else { line.trim().parse().ok() })
        .collect();
    if !listed.status.success() || !pids.contains(&std::process::id()) {
        return Err(format!("the list of processes is not one: {}", listed.status));
    }
    Ok(pids)
}

/// The processes whose program lies in `root`, as the system says.
fn running_from(root: &Path) -> Result<Vec<(ProcessId, PathBuf)>, String> {
    // (The system names files with every link resolved.)
    let Ok(root) = fs::canonicalize(root) else { return Ok(Vec::new()) };
    let of = |pid| {
        let created = process::created_at(pid)?;
        let image = process::image_path(pid)?;
        let inside = fs::canonicalize(&image).is_ok_and(|image| image.starts_with(&root));
        (inside && process::created_at(pid) == Some(created)).then_some((ProcessId { pid, created }, image))
    };
    Ok(all_pids()?.into_iter().filter_map(of).collect())
}

/// The stand-in's server of the machine in `root`, if the process its
/// pid file names is still it: a `node` that was created before the file
/// was written. (The file stays when the server is ended, and its number
/// goes on to other processes — to another machine's stand-in among them.)
fn node_server_of(root: &Path) -> Option<ProcessId> {
    let file = root.join("node state").join("server.pid");
    let pid = fs::read_to_string(&file).ok()?.trim().parse().ok()?;
    let written = fs::metadata(&file).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    // In the unit of `ProcessId::created` (Windows: FILETIME; macOS:
    // microseconds since the epoch).
    let written = if cfg!(windows) { written.as_nanos() as u64 / 100 + 116_444_736_000_000_000 } else { written.as_micros() as u64 };
    World::process(pid, NODE_IMAGE).filter(|server| server.created <= written)
}

/// End what runs from `root`, then remove it, looking up to `times`
/// times. `Err`: what could not be ended — and the directory is left
/// then: it is what they are found by. (No panic: a test that fails
/// cleans up here as well.)
fn clean_up(root: &Path, times: u32) -> Result<(), String> {
    let mut left = Vec::new();
    for _ in 0..times {
        if let Some(server) = node_server_of(root) {
            server.kill();
        }
        // (A launcher may have started its product between the look and
        // its end: looked at again until nothing is there.)
        left = running_from(root)?;
        if left.is_empty() && (fs::remove_dir_all(root).is_ok() || !root.exists()) {
            break;
        }
        for (process, _) in &left {
            process.kill();
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if left.is_empty() { Ok(()) } else { Err(format!("still running: {left:?}")) }
}

/// The number in the name of a machine's directory (`<prefix><pid>-<n>`):
/// the test run that made it. `None`: not such a name.
fn made_by(root: &Path) -> Option<u32> {
    let (pid, n) = root.file_name()?.to_str()?.strip_prefix(ROOT_PREFIX)?.split_once('-')?;
    n.parse::<usize>().ok()?;
    pid.parse().ok()
}

/// Whether the run that made `root` is over. A number that another run of
/// these tests has by now counts as still running, and so does a process
/// whose program cannot be seen (the test binary was built anew while it
/// ran): that machine is left for a later run.
fn is_cut_off(root: &Path) -> bool {
    let runs = |pid| match process::image_path(pid) {
        Some(image) => image.file_name().is_some_and(|name| name.to_string_lossy().starts_with("switch_e2e")),
        None => process::created_at(pid).is_some(),
    };
    made_by(root).is_some_and(|pid| pid != std::process::id() && !runs(pid))
}

fn clean_up_after_runs_that_were_cut_off() {
    // (Directories only: a link of that name could lead anywhere.)
    let dirs = fs::read_dir(std::env::temp_dir()).into_iter().flatten().flatten().filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
    for root in dirs.map(|entry| entry.path()).filter(|root| is_cut_off(root)) {
        let cleaned = clean_up(&root, 4);
        #[cfg(windows)]
        if let Some(id) = root.file_name().and_then(|name| name.to_str()?.strip_prefix(ROOT_PREFIX)) {
            registry::remove_key(&key_root(id));
        }
        eprintln!("cleaned up after a run that was cut off: {}: {cleaned:?}", root.display());
    }
}

// ---- a first install ----

#[test]
fn a_first_install_places_registers_and_serves_and_running_it_again_changes_nothing() {
    // (A config is there, naming a port of this test's own: a product
    // that makes its own config takes the default port, which the machine
    // the tests run on may be using.)
    let world = World::with_node_data();
    fs::remove_file(world.store()).unwrap();
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("install: installed in "), "{said}");

    // The files of an install — the entries are the ones the product carries.
    for entry in ENTRY_FILES {
        assert!(fs::metadata(world.install.join(entry)).unwrap().len() > 4096, "{entry}");
    }
    assert_eq!(fs::read(layout::product_path(&world.install, Slot::A)).unwrap(), fs::read(PRODUCT).unwrap());
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "a/-");
    assert_eq!(world.run_value(), Some(world.entry_command()));

    // It serves, started through the fixed entry, with the config that was there.
    let pid = world.rust_pid();
    assert!(said.contains(&format!("install: serving (pid {pid})")), "{said}");
    assert!(world.sessions().is_empty());

    // Again: found installed, found serving, nothing restarted.
    // (Not compared: the launcher's log, and what the running product keeps under update/.)
    let placed = |world: &World| tree(&world.install).into_iter().filter(|(name, _)| name != "launcher.log" && !name.starts_with("update/")).collect::<Vec<_>>();
    let before = placed(&world);
    let (code, again) = world.install(&[], &[]);
    assert_eq!(code, Some(0), "{again}");
    assert!(again.contains("install: already installed in ") && again.contains(&format!("install: already serving (pid {pid})")), "{again}");
    assert_eq!(placed(&world), before);
    assert_eq!(world.rust_pid(), pid);
}

#[test]
fn an_install_that_is_told_not_to_neither_registers_nor_starts() {
    let world = World::new();
    let (code, said) = world.install(&["--no-autostart", "--no-start"], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(layout::product_path(&world.install, Slot::A).is_file());
    assert_eq!(world.run_value(), None);
    assert!(!world.config().exists(), "nothing was started, so no config was made");
    assert!(said.contains("not started; start it with "), "{said}");
}

#[test]
fn a_first_install_refuses_where_the_node_version_is_registered_or_serving() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let registration = world.run_value();
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("--from-node") && said.contains("Nothing was changed."), "{said}");
    assert!(!world.install.exists(), "nothing was placed");
    world.assert_node_as_before(&registration);

    // Not registered, but serving: refused as well.
    world.node(&["autostart", "off"]);
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(!world.install.exists());
    world.assert_node_as_before(&None);
}

/// Issue #293: a Node version from v0.4.0-rc.23 on names its process, as
/// the Rust version does. It is still called what it is, and the way on
/// is the switch — not another install's `--dir`.
#[test]
fn a_first_install_sends_a_serving_node_version_that_reports_its_pid_to_the_switch() {
    let world = World::with_node_data();
    world.node_with(&["start"], &[("NODE_STUB_REPORT_PID", "1")]);
    let pid = world.node_server().expect("the Node version's server").pid;
    // (The stand-in says it of itself, also to this test.)
    assert_eq!(world.request("/version").unwrap().json().unwrap()["pid"].as_u64(), Some(pid as u64));
    let data = tree(&world.config_dir);
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("the Node version of browser-terminal") && said.contains(&format!("pid {pid}")) && said.contains("--from-node"), "{said}");
    assert!(!said.contains("another install") && !said.contains("--dir") && said.contains("Nothing was changed."), "{said}");
    assert!(!world.install.exists(), "nothing was placed");
    world.assert_node_as_before(&None);
    assert_eq!(world.node_server().map(|server| server.pid), Some(pid), "the same process still serves");
    assert!(tree(&world.config_dir) == data, "the configuration and the saved sessions are as they were");

    // And that way on works.
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_switched();
}

// ---- the switch ----

/// AC-22: give the recovery instructions while the user can still decline.
fn assert_switch_notice(notice: &str) {
    assert!(notice.contains("切断") && notice.contains("途中で止まります"), "{notice}");
    assert!(notice.contains("ローカルターミナル") && notice.contains("同じコマンドを再実行") && notice.contains("続きから再開"), "{notice}");
}

/// AC-21: the installer is a descendant of the real process serving on
/// the configured port. Start it with a relative script path, as a user
/// running `node src/server.js` would.
fn switch_inside_node(reports_pid: bool) {
    use std::io::{BufRead, BufReader, Write};
    let world = World::with_node_data();
    world.node(&["autostart", "on"]);
    let registration = world.run_value();
    let mut node = Command::new("node");
    node.current_dir(&world.node_tree)
        .arg("src/server.js")
        .arg("--config")
        .arg(world.config())
        .arg(PRODUCT)
        .args(["install", "--dir"])
        .arg(&world.install)
        .arg("--from-node")
        .arg(&world.node_tree)
        .envs(world.env())
        .env_remove("NODE_STUB_REPORT_PID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if reports_pid {
        node.env("NODE_STUB_REPORT_PID", "1");
    }
    let mut server = node.spawn().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    wait_for("the Node parent", Duration::from_secs(10), || world.node_server().is_some());
    let original = world.node_server().unwrap();
    let version = world.request("/version").unwrap().json().unwrap();
    assert_eq!(version["pid"].as_u64(), reports_pid.then_some(server.id() as u64));
    let before = tree(&world.config_dir);
    let mut inside = |mode: &str, recorded: bool| {
        writeln!(server.stdin.as_mut().unwrap(), "{mode}").unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&line).expect("the Node parent must survive to report the result");
        assert_eq!(reply["code"], 1, "{reply}");
        let err = reply["stderr"].as_str().unwrap();
        let out = reply["stdout"].as_str().unwrap();
        if mode == "no-lsof" && !reports_pid {
            assert_switch_notice(out.split_once("Type yes").expect("consent prompt").0);
            assert!(err.contains("not confirmed"), "{err}");
        } else {
            assert!(err.contains("ローカルターミナルから実行してください") && err.contains("切断") && err.contains("outside bt"), "{err}");
            assert!(err.contains(world.node_tree.to_string_lossy().as_ref()), "{err}");
            assert_eq!(err.contains("続きから再開"), recorded, "{err}");
            assert_eq!(err.contains("何も変更していません"), !recorded, "{err}");
            assert!(!err.contains("The placed files stay") && !out.contains("Type yes"), "{reply}");
        }
        assert!(!err.contains(&world.token) && !out.contains(&world.token));
        assert_eq!(world.node_server(), Some(original));
        world.assert_node_as_before(&registration);
        assert_eq!(tree(&world.config_dir), before);
        assert!(!world.install.join("backups").exists());
        out.to_owned()
    };
    inside("interactive", false);
    inside("yes", false);
    assert!(!world.install.exists());

    // First detected at step 4. No recovery, no backup or stop, and
    // the record stays at step 3. Retry inside the same session.
    assert!(inside("late", true).contains("step 3:"));
    let record = world.record().unwrap();
    assert_eq!(record.reached, Reached::Planned);
    assert!(record.backup.is_none());
    assert!(!inside("yes", true).contains("going on with the switch"));
    // Without lsof only the server reporting its own pid is detectable.
    // Otherwise the prompt must explain how to resume before asking.
    #[cfg(target_os = "macos")]
    inside("no-lsof", true);
    // (Up to the plan the steps are gone through again.)
    let again = world.record().unwrap();
    assert_eq!((again.reached, again.initial, again.backup), (record.reached, record.initial, None));

    // The same command outside the session completes the switch.
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(0), "{said}");
    server.wait().unwrap();
    world.assert_switched();
}

#[test]
fn switching_inside_a_node_session_is_refused_even_without_a_reported_pid() {
    switch_inside_node(false);
}

#[test]
fn switching_inside_a_node_session_is_refused_with_a_reported_pid() {
    switch_inside_node(true);
}

#[test]
fn the_switch_takes_over_the_port_the_sessions_and_the_login_and_leaves_the_node_tree_alone() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let node_tree_before = tree(&world.node_tree);
    let config_before = fs::read(world.config()).unwrap();

    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_switched();
    for step in ["step 1:", "step 2:", "step 3:", "step 5:", "step 6:", "step 7: done"] {
        assert!(said.contains(step), "{step} missing:\n{said}");
    }
    // FR-10: the sessions were shown and the loss was named.
    assert!(said.contains("  - build") && said.contains("  - shell-2"), "{said}");
    assert!(said.contains(if cfg!(windows) { "without a final save" } else { "what changed after that copy is lost" }), "{said}");
    assert_switch_notice(said.split_once("the store is copied to").expect("store backup").0);
    assert!(!said.contains("Type yes"), "{said}");

    // AC-11: the Node version's files, byte for byte.
    assert_eq!(tree(&world.node_tree), node_tree_before);
    // The config is the one that was there; it was not rewritten.
    assert_eq!(fs::read(world.config()).unwrap(), config_before);
    // FR-10, 3: the store as the Node version left it, outside the config directory.
    let copy = world.record().unwrap().backup.expect("the copy of the store");
    assert!(!copy.starts_with(&world.config_dir));
    assert_eq!(fs::read_to_string(copy.join("sessions.json")).unwrap(), STORE);

    // Again: complete, nothing to do, the same process serves.
    let pid = world.rust_pid();
    let (code, again) = world.switch(&[]);
    assert_eq!(code, Some(0), "{again}");
    assert!(again.contains("the switch is complete"), "{again}");
    assert_eq!(world.rust_pid(), pid);
}

#[test]
fn a_node_version_that_was_stopped_and_unregistered_is_switched_without_being_started() {
    let world = World::with_node_data();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("is stopped and not registered") && said.contains("note: nothing starts at login now"), "{said}");
    assert!(said.contains("step 4: the Node version is not running"), "{said}");
    assert!(!said.contains("Type yes"), "nothing is stopped, so nothing is asked");
    assert!(!world.root.join("node state").join("server.pid").exists(), "the Node version was never started");
    assert_eq!(world.sessions(), ["sess0001", "sess0002"]);
    assert_eq!(world.run_value(), Some(world.entry_command()));
    assert_eq!(world.record().unwrap().reached, Reached::Done);
    // The Rust version writes the store once it serves: the store as it
    // was is kept here too, outside the config directory.
    assert!(said.contains("the store is copied to"), "{said}");
    let copy = world.record().unwrap().backup.expect("the copy of the store");
    assert!(!copy.starts_with(&world.config_dir));
    assert_eq!(fs::read_to_string(copy.join("sessions.json")).unwrap(), STORE);
}

/// The installer run from a terminal of the product (or of anything that
/// holds its processes in a Job): what it starts must not end with that
/// Job, and it has to be in the session the installer was run in.
#[cfg(windows)]
#[test]
fn the_product_the_installer_starts_outlives_the_job_the_installer_ran_in() {
    use browser_terminal::update::{job::OwnJob, verdict};
    use std::os::windows::io::AsRawHandle;
    fn session_of(pid: u32) -> String {
        let asked = Command::new("powershell").args(["-NoProfile", "-Command", &format!("(Get-Process -Id {pid}).SessionId")]).stdin(Stdio::null()).output().unwrap();
        String::from_utf8_lossy(&asked.stdout).trim().to_string()
    }
    let world = World::with_node_data();
    let job = OwnJob::create(verdict::JOB_KILL_ON_CLOSE).unwrap();
    let tree = world.node_tree.to_string_lossy().into_owned();
    let installer = Command::new(PRODUCT)
        .arg("install")
        .arg("--dir")
        .arg(&world.install)
        .args(["--from-node", &tree, "--yes"])
        .envs(world.env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    job.assign(installer.as_raw_handle() as _).unwrap();
    let ran = installer.wait_with_output().unwrap();
    let said = format!("{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
    assert_eq!(ran.status.code(), Some(0), "{said}");
    let pid = world.rust_pid();
    assert_eq!(session_of(pid), session_of(std::process::id()), "the product runs in the session the installer was run in");
    assert!(!session_of(pid).is_empty());

    // The Job ends, and with it everything in it.
    drop(job);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(world.rust_pid(), pid, "the product is not in the installer's Job");
    assert_eq!(world.sessions(), ["sess0001", "sess0002"]);
}

#[test]
fn without_consent_the_node_version_is_not_stopped() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let registration = world.run_value();
    let tree_arg = world.node_tree.to_string_lossy().into_owned();
    // No --yes, and nobody at the keyboard.
    let (code, said) = world.install(&["--from-node", &tree_arg], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("not confirmed; the Node version was not stopped"), "{said}");
    let (notice, _) = said.split_once("Type yes").unwrap();
    assert_switch_notice(notice);
    world.assert_node_as_before(&registration);
    assert_eq!(fs::read_to_string(world.store()).unwrap(), STORE);
}

/// AC-5 (step 1): what the switch needs is checked before anything is
/// changed.
#[test]
fn a_switch_that_does_not_pass_step_one_changes_nothing() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let registration = world.run_value();
    let config_dir_before = tree(&world.config_dir);

    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_FAIL_AT", "check")]);
    assert_eq!(code, Some(1), "{said}");
    // Not the Node version's tree.
    let (code, wrong) = world.install(&["--from-node", &world.root.to_string_lossy(), "--yes"], &[]);
    assert_eq!(code, Some(1), "{wrong}");
    assert!(wrong.contains("is not the Node version's tree. Nothing was changed."), "{wrong}");

    assert!(!world.install.exists(), "nothing was placed, no record was begun");
    assert_eq!(tree(&world.config_dir), config_dir_before);
    world.assert_node_as_before(&registration);
}

/// AC-5 (steps 2 to 5): a failure before the registrations are touched
/// brings the Node version back, answering and registered as it was — and
/// the installer run again completes the switch.
#[test]
fn a_failure_in_steps_two_to_five_brings_the_node_version_back() {
    for point in ["place", "plan", "stop", "stopped", "start", "serving"] {
        let world = World::with_node_data().keeping();
        world.node_running_and_registered();
        let registration = world.run_value();

        let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_FAIL_AT", point)]);
        assert_eq!(code, Some(1), "{point}: {said}");
        assert!(said.contains(&format!("BT_DEBUG_SWITCH_FAIL_AT={point}")), "{point}: {said}");
        world.assert_node_as_before(&registration);
        let restarted = matches!(point, "stopped" | "start" | "serving");
        assert_eq!(said.contains("The Node version was started again and answers."), restarted, "{point}: {said}");
        assert_eq!(said.contains("The Node version is running, as at the beginning."), !restarted, "{point}: {said}");
        assert_eq!(said.contains("The Rust version was ended."), point == "serving", "{point}: {said}");

        let (code, again) = world.switch(&[]);
        assert_eq!(code, Some(0), "{point}, again: {again}");
        world.assert_switched();
    }
}

/// AC-5: a Node version that was stopped at the beginning is not started
/// by a failure.
#[test]
fn a_failure_leaves_a_node_version_that_was_stopped_stopped() {
    let world = World::with_node_data();
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_FAIL_AT", "serving")]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("The Rust version was ended.") && said.contains("was not running at the beginning and was not started"), "{said}");
    assert_eq!(world.who(), Who::Nobody);
    assert_eq!(world.run_value(), None);
    assert!(!world.root.join("node state").join("server.pid").exists());
}

/// macOS: the Node version's `stop` says "stopped" and its server runs on
/// (with the older agent's file present it asks launchd to end that
/// agent, whoever serves). The installer then tells the server itself to
/// end — the process that holds the port and runs this tree's server —
/// and the switch goes through. The older agent, which `autostart off`
/// does not know, is moved out of the directory the system reads.
#[cfg(target_os = "macos")]
#[test]
fn a_server_the_node_versions_stop_misses_is_ended_and_the_older_agent_is_set_aside() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let older = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>com.akiojin.browser-terminal</string>\n  \
                 <key>ProgramArguments</key>\n  <array>\n    <string>/usr/local/bin/node</string>\n    <string>/somewhere/src/server.js</string>\n  </array>\n</dict>\n</plist>\n";
    fs::write(world.older_agent(), older).unwrap();
    // A copy somebody renamed: no agent, left alone.
    let renamed = world.agents().join("com.browser-terminal.plist.disabled");
    fs::write(&renamed, "an old copy").unwrap();
    let node_tree_before = tree(&world.node_tree);

    let (code, said) = world.switch(&[("NODE_STUB_STOP_DOES_NOTHING", "1")]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("the Node version's `stop` left its server running; the server (pid "), "{said}");
    assert!(said.contains("the Node version's older agent \"com.akiojin.browser-terminal\" was moved to "), "{said}");
    world.assert_switched();
    // Moved, not deleted — and out of the config directory and the Node tree.
    let kept = world.install.join("backups").join("login-registrations").join("com.akiojin.browser-terminal.plist");
    assert_eq!(fs::read_to_string(kept).unwrap(), older);
    assert_eq!(fs::read_to_string(renamed).unwrap(), "an old copy");
    assert_eq!(tree(&world.node_tree), node_tree_before);
}

/// macOS: the tree was renamed while its server runs. Neither the Node
/// version's `stop` nor the installer finds that server by the tree's path: it
/// is named, to be ended by hand, and then the switch goes through.
#[cfg(target_os = "macos")]
#[test]
fn a_server_started_from_the_trees_former_place_is_named_to_be_ended() {
    let mut world = World::with_node_data();
    world.node_running_and_registered();
    let now = world.root.join("moved tree");
    fs::rename(&world.node_tree, &now).unwrap();
    world.node_tree = now;
    let server = world.node_server().unwrap();
    let (code, said) = world.switch(&[("NODE_STUB_STOP_DOES_NOTHING", "1")]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains(&format!("pid {}", server.pid)) && said.contains("end it yourself, then run the same command again"), "{said}");
    assert_eq!(world.node_server(), Some(server.clone()));
    server.kill();
    wait_for("the port", Duration::from_secs(20), || world.who() == Who::Nobody);
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_switched();
}

/// macOS: what holds the port and is not this tree's server is not
/// ended; the switch fails before step 6 and everything stays.
#[cfg(target_os = "macos")]
#[test]
fn something_else_on_the_port_is_never_ended() {
    let world = World::with_node_data();
    // A sibling of the installer: a listener in the test process itself
    // would be an ancestor, so the switch would be refused at step 1.
    // The Node version's `status` calls any listener "running".
    let mut other = Command::new("node")
        .args(["-e", "require('http').createServer((req, res) => res.end('unrelated')).listen(+process.argv[1], '127.0.0.1');
                       process.stdin.on('end', () => process.exit(0)).resume();"])
        .arg(world.port.to_string())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let answers = || world.request("/version").is_some_and(|reply| reply.body == b"unrelated");
    wait_for("the unrelated listener", Duration::from_secs(10), answers);
    world.node(&["autostart", "on"]);
    let registration = world.run_value();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("is not the server of"), "{said}");
    assert_eq!(world.run_value(), registration);
    assert!(answers());
    drop(other.stdin.take());
    assert!(other.wait().unwrap().success());
}

/// FR-10: a Node version that does not give up the port is a failure
/// before step 6; nothing of the login is touched.
#[cfg(windows)]
#[test]
fn a_node_version_that_does_not_stop_fails_the_switch_and_stays() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let registration = world.run_value();
    let (code, said) = world.switch(&[("NODE_STUB_STOP_DOES_NOTHING", "1")]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("the port is still held after 30 s"), "{said}");
    world.assert_node_as_before(&registration);
}

/// AC-13: the installer killed right after each step, and run again,
/// completes the switch. AC-6: at no point are both registered, and
/// between the two operations of step 6 nothing is.
#[test]
fn the_installer_killed_after_any_step_and_run_again_completes_the_switch() {
    for point in ["checked", "placed", "planned", "stopping-node", "node-stopped", "serving", "switching", "unregistered", "registered"] {
        let world = World::with_node_data().keeping();
        world.node_running_and_registered();
        let node_registration = world.run_value();
        let store_before = fs::read_to_string(world.store()).unwrap();

        let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", point)]);
        assert_eq!(code, Some(97), "{point}: {said}");
        // What a kill there leaves.
        let value = world.run_value();
        match point {
            "unregistered" => assert_eq!(value, None, "between the two operations nothing is registered"),
            "registered" => assert_eq!(value, Some(world.entry_command())),
            _ => assert_eq!(value, node_registration, "{point}: the Node version's registration is untouched"),
        }
        if matches!(point, "checked" | "placed" | "planned" | "stopping-node") {
            assert_eq!(world.who(), Who::Node, "{point}");
            assert_eq!(fs::read_to_string(world.store()).unwrap(), store_before, "{point}: the store is untouched");
        }

        let (code, again) = world.switch(&[]);
        assert_eq!(code, Some(0), "{point}, again: {again}");
        assert!(again.contains("going on with the switch that was begun"), "{point}: {again}");
        world.assert_switched();
    }
}

/// AC-13, AC-6: the machine goes down between the two operations of step
/// 6 — neither version runs, nothing is registered. The installer run
/// again starts the Rust version, sees it serve, and only then registers
/// the fixed entry.
#[test]
fn after_the_machine_went_down_in_the_middle_of_step_six_the_installer_starts_rust_and_registers() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", "unregistered")]);
    assert_eq!(code, Some(97), "{said}");
    world.kill_rust();
    assert_eq!((world.who(), world.run_value()), (Who::Nobody, None));
    let store_before = fs::read_to_string(world.store()).unwrap();

    // Cut off once more, right when the Rust version serves again: still nothing registered.
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", "switching")]);
    assert_eq!(code, Some(97), "{said}");
    assert!(said.contains("step 5: the Rust version serves"), "{said}");
    assert_eq!(world.run_value(), None);
    world.rust_pid();

    let (code, again) = world.switch(&[]);
    assert_eq!(code, Some(0), "{again}");
    world.assert_switched();
    let _ = store_before;
}

/// Step 6: a registration of the Node version that its `autostart off`
/// leaves is found by looking — the fixed entry is NOT registered next to
/// it, and nothing is undone (the Rust version goes on serving).
#[test]
fn the_entry_is_never_registered_next_to_a_node_registration() {
    let world = World::with_node_data().keeping();
    world.node_running_and_registered();
    let node_registration = world.run_value();
    let (code, said) = world.switch(&[("NODE_STUB_AUTOSTART_OFF_DOES_NOTHING", "1")]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("left a registration") && said.contains("Run the installer again"), "{said}");
    assert_eq!(world.run_value(), node_registration);
    world.rust_pid();
    assert_eq!(world.record().unwrap().reached, Reached::Switching);

    // With the Node version's command working again, the run goes on.
    let (code, again) = world.switch(&[]);
    assert_eq!(code, Some(0), "{again}");
    world.assert_switched();
}

/// A switch that was cut off, and an ordinary install in its place: nobody
/// goes back from there, so that terminals can be kept (BT-001 FR-16).
#[test]
fn an_ordinary_install_that_goes_through_closes_a_switch_that_was_begun() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", "serving")]);
    assert_eq!(code, Some(97), "{said}");
    world.rust_pid();
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(1), "the Node version is registered: {said}");
    assert_eq!(world.record().unwrap().reached, Reached::Serving);
    world.node(&["autostart", "off"]);
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("the switch from the Node version that was begun here is closed"), "{said}");
    assert_eq!(world.record().unwrap().reached, Reached::Done);
    world.kill_any();
}

/// AC-4: the look of step 3, by the installed product itself, while the
/// Node version serves — the config directory is byte for byte what it
/// was, and the Node version goes on answering.
#[test]
fn the_look_of_step_three_changes_nothing_in_the_config_directory() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let before = tree(&world.config_dir);
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", "planned")]);
    assert_eq!(code, Some(97), "{said}");
    assert!(said.contains("step 3: the Rust version") && said.contains("Readable { sessions: 2 }"), "{said}");
    assert_eq!(tree(&world.config_dir), before);
    assert_eq!(world.who(), Who::Node);
}

#[test]
fn a_store_the_rust_version_cannot_read_stops_the_switch_before_the_node_version_is_touched() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let registration = world.run_value();
    fs::write(world.store(), b"{ this is not a store").unwrap();
    let before = tree(&world.config_dir);
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("cannot read the store the Node version wrote"), "{said}");
    assert_eq!(tree(&world.config_dir), before, "the store was not moved aside");
    world.assert_node_as_before(&registration);
}

#[test]
fn install_takes_no_config_and_says_how_it_is_used() {
    let ran = Command::new(PRODUCT).args(["install", "--config", "x"]).stdin(Stdio::null()).output().unwrap();
    assert_eq!(ran.status.code(), Some(2));
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(said.contains("unknown argument: --config") && said.contains("usage: browser-terminal install"), "{said}");
}

// ---- an install of another version (Issue #127; BT-007 FR-19 – FR-25) ----

/// A version older than this build's, and one newer.
const OLDER: &str = "0.1.0";
const NEWER: &str = "99.0.0";

impl World {
    /// The product binary as `version` (a debug build takes its version
    /// from a trailer): another file, with another hash.
    fn versioned(&self, version: &str) -> PathBuf {
        let dir = self.root.join(format!("download {version}"));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(layout::PRODUCT_FILE);
        // (Copied, then appended to: the copy keeps the permission bits.)
        fs::copy(PRODUCT, &file).unwrap();
        let mut bytes = fs::read(PRODUCT).unwrap();
        bytes.extend_from_slice(format!("\nBT-DEBUG-VERSION:{version}\n").as_bytes());
        fs::write(&file, bytes).unwrap();
        file
    }

    /// `<program> install <args>`: exit code and what it said.
    fn install_by(&self, program: &Path, args: &[&str], extra: &[(&str, &str)]) -> (Option<i32>, String) {
        let ran = Command::new(program)
            .arg("install")
            .arg("--dir")
            .arg(&self.install)
            .args(args)
            .envs(self.env())
            .envs(extra.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
        assert!(!said.contains(&self.token), "the installer printed the token");
        (ran.status.code(), said)
    }

    /// The version that answers on the port, and its pid.
    fn serving(&self) -> Option<(String, u32)> {
        let answer = self.request("/version").and_then(|reply| reply.json())?;
        let pid = answer["pid"].as_u64()? as u32;
        self.note(pid);
        Some((answer["version"].as_str()?.to_string(), pid))
    }

    fn wait_serving(&self, version: &str) -> u32 {
        wait_for(&format!("version {version} to serve"), Duration::from_secs(30), || self.serving().is_some_and(|(v, _)| v == version));
        self.serving().unwrap().1
    }

    /// The machine with `version` installed by its own installer, and
    /// serving the two sessions of the store.
    fn with_installed(version: &str) -> (World, PathBuf, u32) {
        let world = World::with_node_data();
        let installer = world.versioned(version);
        let (code, said) = world.install_by(&installer, &[], &[]);
        assert_eq!(code, Some(0), "{said}");
        let pid = world.wait_serving(version);
        assert_eq!(world.sessions(), ["sess0001", "sess0002"]);
        (world, installer, pid)
    }

    /// End whoever serves (a product), outright.
    fn kill_any(&self) {
        if let Some((_, pid)) = self.serving() {
            World::kill(pid);
            wait_for("the product to be gone", Duration::from_secs(20), || self.request("/version").is_none() && !self.still_runs(pid));
        }
    }

    fn slot_holds(&self, slot: Slot, product: &Path) -> bool {
        fs::read(layout::product_path(&self.install, slot)).ok() == fs::read(product).ok()
    }
}

/// Issue #127, the first refusal ("something else answers on the
/// configured port"): the installer of a newer version, run where an older
/// one serves, brings the install up — the older version is stopped with
/// the user's consent, the new one is placed beside it and started, and
/// the sessions are the same.
#[test]
fn an_install_whose_older_version_serves_is_brought_up_with_its_sessions() {
    let (world, older, old_pid) = World::with_installed(OLDER);
    let registration = world.run_value();
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "a/-");

    // Without consent nothing is stopped, and nothing is said of the Node version.
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("shell-1") || said.contains("build"), "the sessions are shown: {said}");
    assert!(said.contains("not confirmed"), "{said}");
    assert!(!said.contains("Node") && !said.contains("--from-node"), "{said}");
    assert_eq!(world.serving(), Some((OLDER.to_string(), old_pid)), "the older version serves on, the same process");
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "a/-");

    // With it.
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains(&format!("{OLDER} → {}", browser_terminal::VERSION)), "{said}");
    assert!(!said.contains("Node") && !said.contains("--from-node"), "{said}");
    let (version, pid) = world.serving().expect("somebody serves");
    assert_eq!(version, browser_terminal::VERSION);
    assert_ne!(pid, old_pid);
    assert!(said.contains(&format!("install: serving (pid {pid})")), "{said}");
    assert_eq!(world.sessions(), ["sess0001", "sess0002"], "the sessions, under their ids");
    // The new version beside the old one; the record names both.
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "b/a");
    assert!(world.slot_holds(Slot::A, &older), "the older version's slot is as it was");
    assert!(world.slot_holds(Slot::B, Path::new(PRODUCT)));
    wait_for("the older version to be gone", Duration::from_secs(10), || !world.still_runs(old_pid));
    assert_eq!(world.run_value(), registration, "the registration for the login is not touched");
    // The store was copied before the stop.
    let backups: Vec<_> = fs::read_dir(world.install.join("backups")).unwrap().flatten().collect();
    assert_eq!(backups.len(), 1, "{backups:?}");
    // All of it (BT-007 FR-10, 3, version 4): the older version kept the
    // sessions in the index and the history files, and the copy, read as
    // a store, is those sessions with their histories.
    let copy = backups[0].path();
    assert!(copy.join("sessions.index.json").is_file(), "the copy holds no index: {:?}", fs::read_dir(&copy).unwrap().flatten().map(|e| e.file_name()).collect::<Vec<_>>());
    for id in ["sess0001", "sess0002"] {
        assert!(copy.join("history").join(format!("open-{id}.log")).is_file(), "the copy holds no history of {id}");
    }
    let read = browser_terminal::store::read_store(&copy.join("sessions.json"));
    assert!(read.failure.is_none() && read.problems.is_empty(), "{:?} {:?}", read.failure, read.problems);
    assert_eq!(read.layout, browser_terminal::store::Layout::Split);
    assert_eq!(read.plan.sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["sess0001", "sess0002"]);
    assert!(read.plan.sessions.iter().all(|s| !s.scrollback.is_empty()), "a history in the copy is empty");

    // Again: nothing to do.
    let (code, again) = world.install(&[], &[]);
    assert_eq!(code, Some(0), "{again}");
    assert!(again.contains(&format!("install: already serving (pid {pid})")), "{again}");
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "b/a");
}

/// Issue #127, the second refusal ("an install with another version is
/// already here"): with the older version stopped, the installer brings
/// the install up and starts it.
#[test]
fn an_install_whose_older_version_is_stopped_is_brought_up_and_started() {
    let (world, older, _) = World::with_installed(OLDER);
    world.kill_any();
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(!said.contains("Node") && !said.contains("--from-node") && !said.contains("update apply"), "{said}");
    let (version, _) = world.serving().expect("somebody serves");
    assert_eq!(version, browser_terminal::VERSION);
    assert_eq!(world.sessions(), ["sess0001", "sess0002"]);
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "b/a");
    assert!(world.slot_holds(Slot::A, &older));
}

/// `--no-start`: the files and the record only; whoever serves, serves on.
#[test]
fn an_install_brought_up_without_a_start_leaves_the_running_version_alone() {
    let (world, _, old_pid) = World::with_installed(OLDER);
    let (code, said) = world.install(&["--no-start", "--no-autostart"], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "b/a");
    assert_eq!(world.serving(), Some((OLDER.to_string(), old_pid)));
    // The next run finishes it: stop (with consent) and start.
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(world.serving().map(|(version, _)| version).as_deref(), Some(browser_terminal::VERSION));
    assert_eq!(world.sessions(), ["sess0001", "sess0002"]);
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "b/a");
}

/// A new version that cannot be started: the record is put back and the
/// older version answers again, with the sessions.
#[test]
fn an_install_that_cannot_be_brought_up_goes_back_to_the_older_version() {
    for point in ["upgrade-stopped", "upgrade-start"] {
        let (world, older, old_pid) = World::with_installed(OLDER);
        let (code, said) = world.install(&["--yes"], &[("BT_DEBUG_SWITCH_FAIL_AT", point)]);
        assert_eq!(code, Some(1), "{point}: {said}");
        assert!(said.contains(&format!("version {OLDER} serves again")), "{point}: {said}");
        let pid = world.wait_serving(OLDER);
        assert_ne!(pid, old_pid, "{point}: it was stopped and started again");
        assert_eq!(world.sessions(), ["sess0001", "sess0002"], "{point}");
        assert_eq!(selection::read(&world.install).unwrap().to_string(), "a/-", "{point}: the record is as it was");
        assert!(world.slot_holds(Slot::A, &older), "{point}");

        // And the next run does it.
        let (code, said) = world.install(&["--yes"], &[]);
        assert_eq!(code, Some(0), "{point}: {said}");
        assert_eq!(world.serving().map(|(version, _)| version).as_deref(), Some(browser_terminal::VERSION), "{point}");
        assert_eq!(selection::read(&world.install).unwrap().to_string(), "b/a", "{point}");
    }
}

/// The installer ended at any point: running it again finishes.
#[test]
fn an_installer_that_was_cut_off_while_bringing_an_install_up_is_run_again() {
    for point in ["upgrade-placed", "upgrade-committed", "upgrade-stopped"] {
        let (world, _, _) = World::with_installed(OLDER);
        let (code, said) = world.install(&["--yes"], &[("BT_DEBUG_SWITCH_DIE_AT", point)]);
        assert_eq!(code, Some(97), "{point}: {said}");
        let (code, said) = world.install(&["--yes"], &[]);
        assert_eq!(code, Some(0), "{point}: {said}");
        assert_eq!(world.serving().map(|(version, _)| version).as_deref(), Some(browser_terminal::VERSION), "{point}");
        assert_eq!(world.sessions(), ["sess0001", "sess0002"], "{point}");
        assert_eq!(selection::read(&world.install).unwrap().to_string(), "b/a", "{point}");
    }
}

/// An installer does not take an install down to an older version, and
/// says so — not that the Node version is in the way.
#[test]
fn an_install_of_a_newer_version_is_not_taken_down() {
    let (world, newer, pid) = World::with_installed(NEWER);
    for stopped in [false, true] {
        if stopped {
            world.kill_any();
        }
        let (code, said) = world.install(&["--yes"], &[]);
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains(&format!("version {NEWER}")) && said.contains("newer") && said.contains("Nothing was changed."), "{said}");
        assert!(!said.contains("Node") && !said.contains("--from-node"), "{said}");
        assert_eq!(selection::read(&world.install).unwrap().to_string(), "a/-");
        assert!(world.slot_holds(Slot::A, &newer));
        assert!(!layout::product_path(&world.install, Slot::B).exists(), "nothing was placed");
        if !stopped {
            assert_eq!(world.serving(), Some((NEWER.to_string(), pid)));
        }
    }
}

/// Whoever answers on the port and is not this install's product is not
/// ended, whatever it says it is — here: the product of ANOTHER install,
/// of another version.
#[test]
fn a_product_that_is_not_this_installs_is_never_ended() {
    let (world, _, _) = World::with_installed(OLDER);
    world.kill_any();
    // The same machine (config, port), another install directory.
    let elsewhere = world.root.join("another install");
    let other = world.versioned("0.2.0");
    let install_elsewhere = || {
        let ran = Command::new(&other).arg("install").arg("--dir").arg(&elsewhere).arg("--no-autostart").envs(world.env()).stdin(Stdio::null()).output().unwrap();
        (ran.status.code(), format!("{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr)))
    };
    // While the login starts the first install's entry, a second install
    // is refused — and that entry is not called the Node version.
    let (code, said) = install_elsewhere();
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("the login starts browser-terminal from another install") && said.contains("Nothing was changed."), "{said}");
    assert!(!said.contains("Node") && !said.contains("--from-node"), "{said}");
    assert!(!elsewhere.exists(), "nothing was placed");
    registry::remove(&world.place()).unwrap();
    let (code, said) = install_elsewhere();
    assert_eq!(code, Some(0), "{said}");
    let pid = world.wait_serving("0.2.0");

    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("another install") && said.contains("Nothing was changed."), "{said}");
    assert!(!said.contains("Node") && !said.contains("--from-node"), "{said}");
    assert_eq!(world.serving(), Some(("0.2.0".to_string(), pid)), "it serves on, the same process");
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "a/-");
}

// ---- a loose copy the login starts (Issue #249; BT-007 FR-30 – FR-32) ----

impl World {
    /// The machine Issue #249 was found on: `product` is the single file
    /// `<install>/browser-terminal`, the login starts that file, and it
    /// serves the two sessions of the store. There are no slots, no entry
    /// and no selection record.
    fn with_loose(product: &Path) -> (World, PathBuf) {
        let world = World::with_node_data();
        fs::create_dir_all(&world.install).unwrap();
        let file = world.install.join(layout::PRODUCT_FILE);
        fs::copy(product, &file).unwrap();
        registry::write(&world.place(), &World::command_of(&file)).unwrap();
        (world, file)
    }

    fn command_of(file: &Path) -> String {
        if cfg!(windows) { format!("\"{}\"", file.display()) } else { file.display().to_string() }
    }

    /// Start the loose copy as the login does: the file, no arguments.
    fn start_loose(&self, file: &Path, version: &str) -> u32 {
        let mut started = Command::new(file).envs(self.env()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        std::thread::spawn(move || started.wait());
        let pid = self.wait_serving(version);
        // (It says its version before the sessions are back.)
        wait_for("the sessions", Duration::from_secs(30), || self.request("/sessions").is_some_and(|reply| reply.status == 200));
        assert_eq!(self.sessions(), ["sess0001", "sess0002"]);
        pid
    }

    /// The state every completed move ends in.
    fn assert_lifted(&self, file: &Path, product: &Path, what: &str) {
        assert_eq!(self.serving().map(|(version, _)| version).as_deref(), Some(browser_terminal::VERSION), "{what}");
        assert_eq!(self.sessions(), ["sess0001", "sess0002"], "{what}: the sessions, under their ids");
        assert_eq!(self.run_value(), Some(self.entry_command()), "{what}: the login starts the fixed entry");
        assert_eq!(fs::read(file).ok(), fs::read(product).ok(), "{what}: the loose file is as it was");
        let confirmed = selection::read(&self.install).unwrap().confirmed();
        assert!(self.slot_holds(confirmed, Path::new(PRODUCT)), "{what}");
    }
}

/// The older single binary, serving and registered: the installer of a newer
/// version moves it into an install and brings that up — with consent, and
/// without a word of the Node version.
#[test]
fn a_loose_copy_that_serves_is_moved_into_an_install_with_its_sessions() {
    let world = World::with_node_data();
    let older = world.versioned(OLDER);
    let (world, file) = World::with_loose(&older);
    let old_pid = world.start_loose(&file, OLDER);
    let registration = world.run_value();

    // Without consent: it serves on, and the login starts what it started.
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("not confirmed") && !said.contains("Node") && !said.contains("--from-node"), "{said}");
    assert_eq!(world.serving(), Some((OLDER.to_string(), old_pid)));
    assert_eq!(world.run_value(), registration);
    // Not with the registration left to it either.
    let (code, said) = world.install(&["--yes", "--no-autostart"], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("--no-autostart"), "{said}");

    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains(&format!("{OLDER} → {}", browser_terminal::VERSION)) && !said.contains("Node"), "{said}");
    world.assert_lifted(&file, &older, "moved");
    wait_for("the loose copy to be gone", Duration::from_secs(10), || !world.still_runs(old_pid));
    // Its version is the one before: the way back.
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "b/a");
    assert!(world.slot_holds(Slot::A, &older));
    // What the login started is kept.
    let kept: Vec<_> = fs::read_dir(world.install.join("backups").join("login-registrations")).unwrap().flatten().collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(String::from_utf8_lossy(&fs::read(kept[0].path()).unwrap()).contains(layout::PRODUCT_FILE));

    // Again: an install like any other.
    let (_, pid) = world.serving().unwrap();
    let (code, again) = world.install(&[], &[]);
    assert_eq!(code, Some(0), "{again}");
    assert!(again.contains(&format!("install: already serving (pid {pid})")), "{again}");
}

/// Stopped: its version is asked of the file, and the install is started.
#[test]
fn a_loose_copy_that_is_stopped_is_moved_into_an_install_and_started() {
    let world = World::with_node_data();
    let older = world.versioned(OLDER);
    let (world, file) = World::with_loose(&older);
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_lifted(&file, &older, "stopped");
}

/// A move that fails goes back to the version before; one that is cut off
/// anywhere is run again. Until the end the login starts the loose copy.
#[test]
fn a_loose_copys_move_that_fails_or_is_cut_off_can_be_run_again() {
    for (variable, point) in [
        ("BT_DEBUG_SWITCH_FAIL_AT", "upgrade-stopped"),
        ("BT_DEBUG_SWITCH_FAIL_AT", "loose-register"),
        ("BT_DEBUG_SWITCH_DIE_AT", "loose-placed"),
        ("BT_DEBUG_SWITCH_DIE_AT", "upgrade-committed"),
        ("BT_DEBUG_SWITCH_DIE_AT", "upgrade-stopped"),
        ("BT_DEBUG_SWITCH_DIE_AT", "loose-serving"),
    ] {
        let world = World::with_node_data();
        let older = world.versioned(OLDER);
        let (world, file) = World::with_loose(&older);
        world.start_loose(&file, OLDER);
        let (code, said) = world.install(&["--yes"], &[(variable, point)]);
        assert_eq!(code, Some(if variable.ends_with("DIE_AT") { 97 } else { 1 }), "{point}: {said}");
        assert_eq!(world.run_value(), Some(World::command_of(&file)), "{point}: the login starts the loose copy still");
        if (variable, point) == ("BT_DEBUG_SWITCH_FAIL_AT", "upgrade-stopped") {
            assert!(said.contains(&format!("version {OLDER} serves again")), "{point}: {said}");
            world.wait_serving(OLDER);
            assert_eq!(world.sessions(), ["sess0001", "sess0002"], "{point}");
        }
        let (code, said) = world.install(&["--yes"], &[]);
        assert_eq!(code, Some(0), "{point}: {said}");
        world.assert_lifted(&file, &older, point);
    }
}

/// The way out a loose copy names itself: its own file run with `install`.
#[test]
fn a_loose_copy_is_its_own_installer() {
    let (world, file) = World::with_loose(Path::new(PRODUCT));
    world.start_loose(&file, browser_terminal::VERSION);
    let said = world.request("/update/status").and_then(|reply| reply.json()).unwrap()["reason"].as_str().unwrap().to_string();
    assert!(said.contains(layout::PRODUCT_FILE) && said.ends_with("\" install"), "{said}");

    let (code, said) = world.install_by(&file, &["--yes"], &[("BT_DEBUG_SWITCH_FAIL_AT", "loose-stopped")]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("serves again"), "{said}");
    assert_eq!(world.sessions(), ["sess0001", "sess0002"]);
    assert_eq!(world.run_value(), Some(World::command_of(&file)));

    let (code, said) = world.install_by(&file, &["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_lifted(&file, Path::new(PRODUCT), "itself");
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "a/-");
}

/// Never down.
#[test]
fn a_loose_copy_of_a_newer_version_is_left_alone() {
    let world = World::with_node_data();
    let newer = world.versioned(NEWER);
    let (world, file) = World::with_loose(&newer);
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("newer") && said.contains("Nothing was changed.") && !said.contains("Node"), "{said}");
    assert_eq!(world.run_value(), Some(World::command_of(&file)));
    assert_eq!(fs::read_dir(&world.install).unwrap().count(), 1, "nothing was placed");
}

/// The name proves nothing: a registered program that is not the product is
/// neither started nor replaced.
#[test]
fn a_program_that_only_has_the_products_name_is_not_started() {
    let world = World::with_node_data();
    let other = world.root.join("other");
    let started = world.root.join("started");
    fs::write(&other, format!("#!/bin/sh\ntouch '{}'\n", started.display())).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&other, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let (world, file) = World::with_loose(&other);
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("Nothing was changed."), "{said}");
    assert!(!started.exists(), "it was started");
    assert_eq!(world.run_value(), Some(World::command_of(&file)));
    assert_eq!(fs::read_dir(&world.install).unwrap().count(), 1);
}

/// An install that is there already and is not this move's: with the loose
/// copy serving, a failure could go back to neither. Nothing is stopped, and
/// the way out that is named works.
#[test]
fn a_loose_copy_is_not_moved_into_another_versions_install() {
    // (The very version of the installer, or an older one, installed but not
    // registered.)
    for installed in [browser_terminal::VERSION, OLDER] {
        let world = World::with_node_data();
        let loose = world.versioned(if installed == OLDER { "0.0.2" } else { OLDER });
        let running = if installed == OLDER { "0.0.2" } else { OLDER };
        let in_slot = if installed == OLDER { world.versioned(OLDER) } else { PathBuf::from(PRODUCT) };
        let (world, file) = World::with_loose(&loose);
        let slot = layout::product_path(&world.install, Slot::A);
        fs::create_dir_all(slot.parent().unwrap()).unwrap();
        fs::copy(&in_slot, &slot).unwrap();
        fs::write(world.install.join(selection::FILE_NAME), "a\n\n").unwrap();
        let record = selection::read(&world.install).expect("a record").to_string();
        let pid = world.start_loose(&file, running);

        let (code, said) = world.install(&["--yes"], &[("BT_DEBUG_SWITCH_FAIL_AT", "upgrade-stopped")]);
        assert_eq!(code, Some(1), "{installed}: {said}");
        assert_eq!(world.serving(), Some((running.to_string(), pid)), "{installed}: {said}");
        assert!(said.contains("--dir") && said.contains("Nothing was changed.") && !said.contains("Node"), "{installed}: {said}");
        assert_eq!(selection::read(&world.install).unwrap().to_string(), record, "{installed}");
        assert_eq!(world.run_value(), Some(World::command_of(&file)), "{installed}");

        let mut world = world;
        world.install = world.root.join("an install of its own");
        let (code, said) = world.install(&["--yes"], &[]);
        assert_eq!(code, Some(0), "{installed}: {said}");
        world.assert_lifted(&file, &loose, installed);
    }
}

/// Declined on a run after one that was cut off: the version before serves
/// on, and the record stays as the first run left it.
#[test]
fn a_move_declined_after_a_cut_off_run_changes_nothing() {
    let world = World::with_node_data();
    let older = world.versioned(OLDER);
    let (world, file) = World::with_loose(&older);
    let pid = world.start_loose(&file, OLDER);
    let (code, said) = world.install(&["--yes"], &[("BT_DEBUG_SWITCH_DIE_AT", "upgrade-committed")]);
    assert_eq!(code, Some(97), "{said}");
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert_eq!(world.serving(), Some((OLDER.to_string(), pid)), "{said}");
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "b/a", "{said}");
}

/// An older install serves, and the login starts a loose copy of this
/// version: that copy's own `install`, cut off, is completed by a second run.
#[test]
fn a_loose_copy_next_to_a_serving_older_install_is_completed_by_a_second_run() {
    let (world, old, _) = World::with_installed(OLDER);
    let file = world.install.join(layout::PRODUCT_FILE);
    fs::copy(PRODUCT, &file).unwrap();
    registry::write(&world.place(), &World::command_of(&file)).unwrap();
    // Declined: the record is as it was.
    let (code, said) = world.install_by(&file, &[], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert_eq!(selection::read(&world.install).unwrap().to_string(), "a/-", "{said}");
    let (code, said) = world.install_by(&file, &["--yes"], &[("BT_DEBUG_SWITCH_DIE_AT", "upgrade-committed")]);
    assert_eq!(code, Some(97), "{said}");
    let (code, said) = world.install_by(&file, &["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_lifted(&file, Path::new(PRODUCT), "second run");
    assert!(world.slot_holds(Slot::A, &old));
}

/// The product registered with more than its path: not taken over, not
/// called the Node version, and not sent back and forth.
#[test]
fn a_product_registered_with_arguments_is_named_as_what_it_is() {
    let (world, file) = World::with_loose(Path::new(PRODUCT));
    let command = format!("{} --config {}", World::command_of(&file), world.config().display());
    registry::write(&world.place(), &command).unwrap();
    let registered = world.run_value();
    let tree = world.node_tree.to_string_lossy().into_owned();
    for args in [&["--yes"][..], &["--from-node", &tree, "--yes"][..]] {
        let (code, said) = world.install(args, &[]);
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains("the Rust version of browser-terminal as") && said.contains("without --from-node"), "{said}");
        assert!(!said.contains("the Node version is registered") && said.contains("Nothing was changed."), "{said}");
        assert_eq!(world.run_value(), registered);
    }
}

/// So is one under the name a release gives its file.
#[test]
fn a_product_registered_under_another_file_name_is_named_as_what_it_is() {
    let (world, file) = World::with_loose(Path::new(PRODUCT));
    let downloaded = world.root.join(if cfg!(windows) { "browser-terminal-0.5.6-x.exe" } else { "browser-terminal-0.5.6-x" });
    fs::rename(&file, &downloaded).unwrap();
    registry::write(&world.place(), &World::command_of(&downloaded)).unwrap();
    let tree = world.node_tree.to_string_lossy().into_owned();
    for args in [&["--yes"][..], &["--from-node", &tree, "--yes"][..]] {
        let (code, said) = world.install(args, &[]);
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains("the Rust version of browser-terminal as") && said.contains("without --from-node") && said.contains("Nothing was changed."), "{said}");
        assert!(!layout::product_path(&world.install, Slot::A).exists(), "nothing was placed");
    }
}

/// What a registration that is not taken over leads to where an older install
/// is there already: that is brought up, the login is left alone (FR-22), and
/// both are said.
#[test]
fn an_install_brought_up_with_nothing_registered_says_how_to_turn_that_on() {
    let (world, _, _) = World::with_installed(OLDER);
    registry::remove(&world.place()).unwrap();
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(world.run_value(), None);
    let how = said.lines().find(|line| line.contains("start at login: off")).unwrap_or_else(|| panic!("{said}"));
    let entry = how.split('"').nth(1).unwrap();
    let ran = Command::new(entry).args(["autostart", "on"]).envs(world.env()).stdin(Stdio::null()).output().unwrap();
    assert!(ran.status.success(), "{ran:?}");
    world.assert_the_entry_registered_itself();
    // Said only where it is so.
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(!said.contains("start at login: off"), "{said}");
}

/// An older install serves, the login starts a loose copy that is older
/// still, and the run is cut off when nobody serves any more: there is
/// nothing to go back to, and a second run goes on.
#[test]
fn a_run_cut_off_after_the_stop_of_an_older_install_is_completed_by_a_second_run() {
    let (world, old, _) = World::with_installed(OLDER);
    let loose = world.versioned("0.0.2");
    let file = world.root.join("loose").join(layout::PRODUCT_FILE);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::copy(&loose, &file).unwrap();
    registry::write(&world.place(), &World::command_of(&file)).unwrap();
    let (code, said) = world.install(&["--yes"], &[("BT_DEBUG_SWITCH_DIE_AT", "upgrade-stopped")]);
    assert_eq!(code, Some(97), "{said}");
    assert_eq!(world.serving(), None);
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(!said.contains("still serves"), "{said}");
    world.assert_lifted(&file, &loose, "second run");
    assert!(world.slot_holds(Slot::A, &old));
}

/// The loose copy is alive and does not answer on the configured port. It has
/// the data, so the new version could not start: nothing is placed.
#[test]
fn a_loose_copy_that_is_alive_without_serving_is_to_be_quit_first() {
    let world = World::with_node_data();
    let older = world.versioned(OLDER);
    let (mut world, file) = World::with_loose(&older);
    let pid = world.start_loose(&file, OLDER);
    let port = unused_port();
    let config = fs::read_to_string(world.config()).unwrap();
    fs::write(world.config(), config.replace(&format!("port = {}", world.port), &format!("port = {port}"))).unwrap();
    world.port = port;
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("Quit") && said.contains("Nothing was changed.") && !said.contains("Node"), "{said}");
    assert_eq!(fs::read_dir(&world.install).unwrap().count(), 1, "nothing was placed");
    World::kill(pid);
    wait_for("the loose copy to be gone", Duration::from_secs(10), || !world.still_runs(pid));
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_lifted(&file, &older, "quit first");
}

/// The Node version is registered, and a loose Rust copy serves that the login
/// does not start: both ways say to quit it, and then the switch goes on.
#[test]
fn a_loose_copy_that_serves_in_the_node_versions_place_is_to_be_quit_first() {
    for version in [OLDER, browser_terminal::VERSION] {
        let world = World::with_node_data();
        let product = if version == OLDER { world.versioned(OLDER) } else { PathBuf::from(PRODUCT) };
        let (world, file) = World::with_loose(&product);
        registry::remove(&world.place()).unwrap();
        world.node(&["autostart", "on"]);
        let registered = world.run_value();
        let pid = world.start_loose(&file, version);
        let tree = world.node_tree.to_string_lossy().into_owned();
        for args in [&["--yes"][..], &["--from-node", &tree, "--yes"][..]] {
            let (code, said) = world.install(args, &[]);
            assert_eq!(code, Some(1), "{version}: {said}");
            assert!(said.contains("Quit it first") && said.contains("Nothing was changed.") && !said.contains("--from-node"), "{version}: {said}");
            assert_eq!(world.serving(), Some((version.to_string(), pid)), "{version}");
            assert_eq!(world.run_value(), registered, "{version}");
        }
    }
}

/// A copy that serves and is not what the login starts: the way out it names
/// begins with the step the installer asks for.
#[test]
fn an_unregistered_loose_copy_says_to_quit_it_first() {
    let (world, file) = World::with_loose(Path::new(PRODUCT));
    registry::remove(&world.place()).unwrap();
    world.start_loose(&file, browser_terminal::VERSION);
    let said = world.request("/update/status").and_then(|reply| reply.json()).unwrap()["reason"].as_str().unwrap().to_string();
    assert!(said.contains("quit this browser-terminal") && said.ends_with("\" install"), "{said}");
    let (code, refused) = world.install_by(&file, &["--yes"], &[]);
    assert_eq!(code, Some(1), "{refused}");
    assert!(refused.contains("stop it first"), "{refused}");
    world.kill_rust();
    let (code, said) = world.install_by(&file, &["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_lifted(&file, Path::new(PRODUCT), "quit first");
}

/// A Node tree is named, but the login starts the loose Rust copy: nothing
/// is said that would take that copy down.
#[test]
fn a_node_tree_next_to_a_loose_copy_does_not_take_the_copy_down() {
    let (world, file) = World::with_loose(Path::new(PRODUCT));
    fs::remove_file(world.node_tree.join("src").join("tray.js")).unwrap();
    fs::write(world.node_tree.join("package.json"), r#"{"name":"browser-terminal","version":"0.2.0"}"#).unwrap();
    fs::create_dir_all(world.node_tree.join("scripts")).unwrap();
    fs::write(world.node_tree.join("scripts").join("install-service.js"), "").unwrap();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains(&*file.to_string_lossy()) && said.contains("without --from-node") && !said.contains("uninstall"), "{said}");
}

/// macOS: the Node version's older agent next to the loose copy. Both ways
/// say the same, and doing it leads on.
#[cfg(target_os = "macos")]
#[test]
fn the_node_versions_older_agent_next_to_a_loose_copy_is_no_dead_end() {
    let (world, file) = World::with_loose(Path::new(PRODUCT));
    fs::write(world.older_agent(), "<plist/>").unwrap();
    let tree = world.node_tree.to_string_lossy().into_owned();
    for args in [&["--yes"][..], &["--from-node", &tree, "--yes"][..]] {
        let (code, said) = world.install(args, &[]);
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains(&*world.older_agent().to_string_lossy()) && said.contains("without --from-node") && !said.contains("with --from-node"), "{said}");
    }
    fs::rename(world.older_agent(), world.root.join("aside.plist")).unwrap();
    let (code, said) = world.install(&["--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_lifted(&file, Path::new(PRODUCT), "the older agent out of the way");
}

/// Node 0.2.0 has no `src/tray.js`: said as what it is, with what to do.
#[test]
fn a_node_version_without_a_command_line_is_named_and_left_alone() {
    let world = World::with_node_data();
    fs::remove_file(world.node_tree.join("src").join("tray.js")).unwrap();
    fs::write(world.node_tree.join("package.json"), r#"{"name":"browser-terminal","version":"0.2.0"}"#).unwrap();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    // (The tree has no script to take it down, and nothing is registered.)
    assert!(said.contains("Node version 0.2.0") && !said.contains("install-service.js") && said.contains("Nothing was changed."), "{said}");
    assert!(!world.install.exists(), "nothing was placed");
}

// ---- back to the Node version, and to the Rust version again (Issue #406; BT-007 FR-34) ----

impl World {
    /// A completed switch, and then the way back (FR-18, `README.md`): the
    /// entry's registration taken away, the Rust version ended, the Node
    /// version registered (`registered`) and started (`serving`).
    fn back_to_node(registered: bool, serving: bool, extra: &[(&str, &str)]) -> World {
        let world = World::with_node_data();
        world.node_running_and_registered();
        let (code, said) = world.switch(&[]);
        assert_eq!(code, Some(0), "{said}");
        world.assert_switched();
        registry::remove(&world.place()).unwrap();
        world.kill_rust();
        world.node_again(registered, serving, extra);
        world
    }

    fn node_again(&self, registered: bool, serving: bool, extra: &[(&str, &str)]) {
        if registered {
            self.node(&["autostart", "on"]);
        }
        if serving {
            self.node_with(&["start"], extra);
            assert!(self.node_server().is_some());
        }
    }

    /// The entry for a terminal, `bt <words>`.
    fn bt(&self, words: &[&str]) {
        let bt = self.install.join(if cfg!(windows) { "bt.exe" } else { "bt" });
        let ran = Command::new(bt).args(words).envs(self.env()).stdin(Stdio::null()).output().unwrap();
        assert!(ran.status.success(), "bt {words:?}: {}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
    }

    /// `install` names the switch as the way on, and changes nothing.
    fn assert_sent_to_the_switch(&self, what: &str) {
        let before = (self.run_value(), self.request("/version").map(|reply| reply.body));
        let (code, said) = self.install(&["--yes"], &[]);
        assert_eq!(code, Some(1), "{what}: {said}");
        assert!(said.contains("--from-node <its tree>") && said.contains("Nothing was changed."), "{what}: {said}");
        assert_eq!((self.run_value(), self.request("/version").map(|reply| reply.body)), before, "{what}");
    }
}

/// The user went back to the Node version after a completed switch: what the
/// installer names as the way on — the switch — is one. It said "the switch is
/// complete; there is nothing to do".
#[test]
fn after_going_back_to_the_node_version_the_switch_is_made_again() {
    let pid: &[(&str, &str)] = &[("NODE_STUB_REPORT_PID", "1")];
    for (what, registered, serving, extra) in [
        ("registered and serving", true, true, &[][..]),
        ("registered and serving, with its pid", true, true, pid),
        ("registered, stopped", true, false, &[][..]),
        ("serving only", false, true, &[][..]),
    ] {
        let world = World::back_to_node(registered, serving, extra);
        // What the Node version saved since is what counts.
        let store = STORE.replace("\"build\"", "\"since then\"");
        fs::write(world.store(), &store).unwrap();
        world.assert_sent_to_the_switch(what);

        // Without the consent the Node version stays, where it serves.
        if serving {
            let tree = world.node_tree.to_string_lossy().into_owned();
            let (code, said) = world.install(&["--from-node", &tree], &[]);
            assert_eq!(code, Some(1), "{what}: {said}");
            assert!(said.contains("not confirmed") && world.node_server().is_some(), "{what}: {said}");
        }
        let (code, said) = world.switch(&[]);
        assert_eq!(code, Some(0), "{what}: {said}");
        world.assert_switched();
        let copy = world.record().unwrap().backup.expect("the copy of the store");
        assert_eq!(fs::read_to_string(copy.join("sessions.json")).unwrap(), store, "{what}");
        let list = String::from_utf8(world.request("/sessions").unwrap().body).unwrap();
        assert!(list.contains("since then"), "{what}: {list}");

        // And complete again.
        let (code, again) = world.switch(&[]);
        assert_eq!(code, Some(0), "{what}: {again}");
        assert!(again.contains("the switch is complete"), "{what}: {again}");
    }
}

/// The fixed entry is still registered, and the Node version serves.
#[test]
fn a_node_version_that_serves_next_to_the_registered_entry_is_switched_from() {
    let world = World::with_node_data();
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(0), "{said}");
    world.kill_rust();
    world.node_again(false, true, &[]);
    assert_eq!(world.run_value(), Some(world.entry_command()));
    world.assert_sent_to_the_switch("the entry registered");
    // The Node version's own commands would act on the entry's registration:
    // it is to be taken away first, by the entry's own command.
    let node = world.node_server();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    let bt = world.install.join(if cfg!(windows) { "bt.exe" } else { "bt" });
    assert!(said.contains(&format!("\"{}\" autostart off", bt.display())) && said.contains("Nothing was changed."), "{said}");
    assert_eq!((world.run_value(), world.node_server()), (Some(world.entry_command()), node));
    world.bt(&["autostart", "off"]);
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_switched();
}

/// The Rust version serves, and the Node version is registered: nothing is
/// ended, and the way out that is named is one.
#[test]
fn a_node_registration_left_next_to_the_serving_rust_version_is_named_with_the_way_out() {
    // Installed: older, this very product, newer, another build of this version.
    for (version, installer) in [(OLDER, true), (browser_terminal::VERSION, false), (NEWER, true), (browser_terminal::VERSION, true)] {
        let world = World::with_node_data();
        let by = if installer { world.versioned(version) } else { PathBuf::from(PRODUCT) };
        let (code, said) = world.install_by(&by, &[], &[]);
        assert_eq!(code, Some(0), "{version}: {said}");
        let pid = world.wait_serving(version);
        world.node(&["autostart", "on"]);
        world.assert_sent_to_the_switch(version);
        let (code, said) = world.switch(&[]);
        assert_eq!(code, Some(1), "{version}: {said}");
        assert!(said.contains("already serves") && said.contains("autostart on") && !said.contains("autostart off"), "{version}: {said}");
        world.bt(&["autostart", "on"]);
        world.assert_the_entry_registered_itself();
        assert_eq!(world.serving(), Some((version.to_string(), pid)), "{version}: it serves on, the same process");
    }
}

/// The install holds an older version than the installer: brought up on the
/// way. Cut off anywhere, the switch is completed by another run.
#[test]
fn a_switch_made_again_brings_an_older_install_up() {
    for point in ["", "checked", "upgrade-placed", "upgrade-committed", "placed", "stopping-node", "node-stopped", "unregistered"] {
        let (world, older, _) = World::with_installed(OLDER);
        registry::remove(&world.place()).unwrap();
        world.kill_any();
        world.node_running_and_registered();
        if !point.is_empty() {
            let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", point)]);
            assert_eq!(code, Some(97), "{point}: {said}");
        }
        let (code, said) = world.switch(&[]);
        assert_eq!(code, Some(0), "{point}: {said}");
        assert_eq!(world.serving().map(|(version, _)| version).as_deref(), Some(browser_terminal::VERSION), "{point}");
        assert_eq!(world.sessions(), ["sess0001", "sess0002"], "{point}");
        assert_eq!(world.run_value(), Some(world.entry_command()), "{point}");
        assert_eq!(selection::read(&world.install).unwrap().to_string(), "b/a", "{point}");
        assert!(world.slot_holds(Slot::A, &older) && world.slot_holds(Slot::B, Path::new(PRODUCT)), "{point}");
    }
}

/// It holds a newer one: nothing is changed, and that version's own file,
/// which is named, makes the switch.
#[test]
fn a_switch_to_an_install_of_a_newer_version_names_that_versions_own_file() {
    let (world, newer, _) = World::with_installed(NEWER);
    registry::remove(&world.place()).unwrap();
    world.kill_any();
    world.node_running_and_registered();
    let registration = world.run_value();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    let installed = layout::product_path(&world.install, Slot::A);
    assert!(said.contains(NEWER) && said.contains("Nothing was changed.") && said.contains(&format!("\"{}\" install --dir", installed.display())), "{said}");
    world.assert_node_as_before(&registration);
    assert_eq!(world.record(), None);

    let tree = world.node_tree.to_string_lossy().into_owned();
    let (code, said) = world.install_by(&installed, &["--from-node", &tree, "--yes"], &[]);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(world.serving().map(|(version, _)| version).as_deref(), Some(NEWER));
    assert!(world.slot_holds(Slot::A, &newer));
    assert_eq!(world.run_value(), Some(world.entry_command()));
}

/// Where the Rust version was in use, what holds the port is not taken for
/// the Node version because it answers: this test's own process stays. Once
/// it is gone, the switch goes through.
#[test]
fn what_is_not_seen_to_be_the_node_version_is_not_stopped_by_a_switch_made_again() {
    let world = World::back_to_node(true, false, &[]);
    let registration = world.run_value();
    let listener = TcpListener::bind(("127.0.0.1", world.port)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let over = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let serving = std::thread::spawn({
        let over = over.clone();
        move || {
            while !over.load(Ordering::Relaxed) {
                if let Ok((mut asked, _)) = listener.accept() {
                    use std::io::{Read, Write};
                    let _ = asked.set_nonblocking(false);
                    let _ = asked.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = asked.read(&mut [0u8; 4096]);
                    let _ = asked.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nunrelated");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("not seen to be the Node version") && said.contains("switch_e2e") && said.contains("Nothing was changed."), "{said}");
    assert_eq!(world.run_value(), registration);
    assert_eq!(world.record().map(|record| record.reached), Some(Reached::Done), "no new switch was begun");
    over.store(true, Ordering::Relaxed);
    serving.join().unwrap();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(0), "{said}");
}

/// The product is alive and does not serve on the port the Node version has
/// now: it holds the data. Said before the Node version is stopped.
#[test]
fn a_rust_version_alive_without_serving_is_to_be_quit_before_the_switch() {
    let mut world = World::with_node_data();
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(0), "{said}");
    let pid = world.rust_pid();
    registry::remove(&world.place()).unwrap();
    // (It serves on the port it started with.)
    let port = unused_port();
    let config = fs::read_to_string(world.config()).unwrap();
    fs::write(world.config(), config.replace(&format!("port = {}", world.port), &format!("port = {port}"))).unwrap();
    world.port = port;
    world.node_running_and_registered();
    let node = world.node_server();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("Quit it") && said.contains("Nothing was changed."), "{said}");
    assert_eq!(world.node_server(), node, "the Node version was not stopped");
    assert!(world.still_runs(pid));
    World::kill(pid);
    wait_for("the product to be gone", Duration::from_secs(20), || !world.still_runs(pid));
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_switched();
}

/// A switch that was begun — declined, or cut off after the stop — and goes
/// on with an installer of another version: the older of the two is brought
/// up, the newer one is named, and either way it is completed.
#[test]
fn a_switch_begun_by_another_version_is_completed() {
    for point in ["planned", "node-stopped", "serving"] {
        for (first, second) in [(OLDER, browser_terminal::VERSION), (NEWER, browser_terminal::VERSION)] {
            let what = format!("{point}, {first} then {second}");
            let world = World::with_node_data();
            let begun_by = world.versioned(first);
            world.node_running_and_registered();
            let tree = world.node_tree.to_string_lossy().into_owned();
            let args = ["--from-node", &tree, "--yes"];
            let (code, said) = world.install_by(&begun_by, &args, &[("BT_DEBUG_SWITCH_DIE_AT", point)]);
            assert_eq!(code, Some(97), "{what}: {said}");
            let (mut code, mut said) = world.switch(&[]);
            if first == NEWER {
                assert_eq!(code, Some(1), "{what}: {said}");
                let installed = layout::product_path(&world.install, Slot::A);
                assert!(said.contains(&format!("\"{}\" install --dir", installed.display())), "{what}: {said}");
                (code, said) = world.install_by(&installed, &args, &[]);
            } else if point == "serving" {
                assert_eq!(code, Some(1), "{what}: {said}");
                assert!(said.contains("run the same command again") && !said.contains("The Node version is running"), "{what}: {said}");
                world.kill_any();
                (code, said) = world.switch(&[]);
            }
            assert_eq!(code, Some(0), "{what}: {said}");
            let version = if first == NEWER { NEWER } else { browser_terminal::VERSION };
            assert_eq!(world.serving().map(|(version, _)| version).as_deref(), Some(version), "{what}");
            assert_eq!(world.sessions(), ["sess0001", "sess0002"], "{what}");
            assert_eq!(world.run_value(), Some(world.entry_command()), "{what}");
        }
    }
}

/// A switch that was begun with the Node version stopped, or got as far as
/// the login, and the Node version has been in use since: how things are now
/// is what a failure goes back to.
#[test]
fn a_failure_after_the_node_version_was_used_again_goes_back_to_it() {
    for (point, serving) in [("planned", false), ("switching", true)] {
        let world = World::with_node_data();
        world.node_again(true, serving, &[]);
        let registration = world.run_value();
        let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", point)]);
        assert_eq!(code, Some(97), "{point}: {said}");
        if serving {
            world.kill_rust();
        }
        world.node(&["start"]);
        let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_FAIL_AT", "start")]);
        assert_eq!(code, Some(1), "{point}: {said}");
        world.assert_node_as_before(&registration);
        let (code, said) = world.switch(&[]);
        assert_eq!(code, Some(0), "{point}: {said}");
        world.assert_switched();
    }
}

/// A run that goes on finds a Rust version on the port where the Node
/// version was: it is not ended, and the run after it is gone goes on.
#[test]
fn a_switch_that_goes_on_does_not_stop_a_rust_version_in_the_node_versions_place() {
    for (point, says) in [("planned", "Quit it first"), ("node-stopped", "not seen to be the Node version")] {
        let world = World::with_node_data();
        world.node_running_and_registered();
        let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", point)]);
        assert_eq!(code, Some(97), "{point}: {said}");
        world.node(&["stop"]);
        wait_for("the port", Duration::from_secs(20), || world.who() == Who::Nobody);
        let pid = world.start_loose(&world.versioned(OLDER), OLDER);
        let (code, said) = world.switch(&[]);
        assert_eq!(code, Some(1), "{point}: {said}");
        assert!(said.contains(says) && said.contains("run the same command again"), "{point}: {said}");
        assert_eq!(world.serving(), Some((OLDER.to_string(), pid)), "{point}");
        world.kill_any();
        let (code, said) = world.switch(&[]);
        assert_eq!(code, Some(0), "{point}: {said}");
        assert_eq!(world.run_value(), Some(world.entry_command()), "{point}");
    }
    // Declined, and the Rust version that was placed is used since: a switch
    // does not end it, whatever fails.
    let world = World::with_node_data();
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", "planned")]);
    assert_eq!(code, Some(97), "{said}");
    let pid = world.start_loose(&world.install.join(if cfg!(windows) { "btw.exe" } else { "bt" }), browser_terminal::VERSION);
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_FAIL_AT", "stop")]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("already serves"), "{said}");
    assert_eq!(world.rust_pid(), pid);
    world.kill_rust();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(world.run_value(), Some(world.entry_command()));
}

/// The Node version was put back by a failure, used since, and stopped: the
/// copy the switch keeps is of the store the Rust version takes over, not the
/// one an earlier attempt made.
#[test]
fn a_later_attempt_keeps_a_copy_of_the_store_as_it_is_then() {
    for declined in [true, false] {
        let world = World::with_node_data();
        world.node_running_and_registered();
        let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_FAIL_AT", "start")]);
        assert_eq!(code, Some(1), "{said}");
        let first = world.record().unwrap().backup.unwrap();
        if declined {
            let tree = world.node_tree.to_string_lossy().into_owned();
            let (code, said) = world.install(&["--from-node", &tree], &[]);
            assert_eq!(code, Some(1), "{said}");
            assert!(said.contains("not confirmed"), "{said}");
        }
        let store = STORE.replace("\"build\"", "\"since then\"");
        fs::write(world.store(), &store).unwrap();
        world.node(&["stop"]);
        wait_for("the port", Duration::from_secs(20), || world.who() == Who::Nobody);
        let (code, said) = world.switch(&[]);
        assert_eq!(code, Some(0), "declined {declined}: {said}");
        world.assert_switched();
        let copy = world.record().unwrap().backup.unwrap();
        assert_ne!(copy, first, "declined {declined}");
        assert_eq!(fs::read_to_string(copy.join("sessions.json")).unwrap(), store, "declined {declined}");
        assert_eq!(fs::read_to_string(first.join("sessions.json")).unwrap(), STORE, "the earlier copy stays");
    }
}

/// The look at the store (step 3) is made again by a run that goes on: a
/// store the Rust version cannot read stops it before the Node version is.
#[test]
fn a_switch_that_goes_on_looks_at_the_store_again() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let registration = world.run_value();
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", "planned")]);
    assert_eq!(code, Some(97), "{said}");
    fs::write(world.store(), "{ not json").unwrap();
    let node = world.node_server();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    assert_eq!(world.node_server(), node, "the Node version was not stopped: {said}");
    world.assert_node_as_before(&registration);
    assert_eq!(fs::read_to_string(world.store()).unwrap(), "{ not json");
}

/// After the stop, the user started the Rust version by hand, from outside
/// this install: a run that goes on neither ends it nor takes it for its own.
#[test]
fn a_rust_version_started_by_hand_is_not_ended_by_a_switch_that_goes_on() {
    for (begun_by, fail) in [(browser_terminal::VERSION, ""), (OLDER, "upgrade-place")] {
        let world = World::with_node_data();
        world.node_running_and_registered();
        let registration = world.run_value();
        let by = if begun_by == OLDER { world.versioned(OLDER) } else { PathBuf::from(PRODUCT) };
        let tree = world.node_tree.to_string_lossy().into_owned();
        let (code, said) = world.install_by(&by, &["--from-node", &tree, "--yes"], &[("BT_DEBUG_SWITCH_DIE_AT", "node-stopped")]);
        assert_eq!(code, Some(97), "{begun_by}: {said}");
        let by_hand = world.root.join("by hand");
        fs::create_dir_all(&by_hand).unwrap();
        let file = by_hand.join(layout::PRODUCT_FILE);
        fs::copy(PRODUCT, &file).unwrap();
        let pid = world.start_loose(&file, browser_terminal::VERSION);
        let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_FAIL_AT", fail)]);
        assert_eq!(code, Some(1), "{begun_by}: {said}");
        assert!(said.contains("not seen to be the Node version") && said.contains("by hand"), "{begun_by}: {said}");
        assert_eq!((world.rust_pid(), world.run_value()), (pid, registration), "{begun_by}");
        world.kill_rust();
        let (code, said) = world.switch(&[]);
        assert_eq!(code, Some(0), "{begun_by}: {said}");
        assert_eq!(world.run_value(), Some(world.entry_command()), "{begun_by}");
    }
}

/// The Rust version the switch started is alive and does not serve on the
/// port: said at once, and the Node version is not started next to it.
#[test]
fn a_switch_that_goes_on_says_to_quit_a_rust_version_that_does_not_serve() {
    let mut world = World::with_node_data();
    world.node_running_and_registered();
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", "serving")]);
    assert_eq!(code, Some(97), "{said}");
    let pid = world.rust_pid();
    let port = unused_port();
    let config = fs::read_to_string(world.config()).unwrap();
    fs::write(world.config(), config.replace(&format!("port = {}", world.port), &format!("port = {port}"))).unwrap();
    world.port = port;
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("Quit it") && !said.contains("did not answer"), "{said}");
    assert!(world.still_runs(pid) && world.who() == Who::Nobody);
    World::kill(pid);
    wait_for("the product to be gone", Duration::from_secs(20), || !world.still_runs(pid));
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_switched();
}

/// The Node version's tree was moved, or is gone, after the stop.
#[test]
fn a_switch_goes_on_with_a_tree_that_was_moved_and_names_the_way_out_of_one_that_is_gone() {
    for moved in [true, false] {
        let mut world = World::with_node_data();
        world.node_running_and_registered();
        let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_FAIL_AT", "start")]);
        assert_eq!(code, Some(1), "{said}");
        world.node(&["stop"]);
        wait_for("the port", Duration::from_secs(20), || world.who() == Who::Nobody);
        let now = world.root.join("moved tree");
        fs::rename(&world.node_tree, &now).unwrap();
        // The tree as it was: nothing is done with it.
        let (code, said) = world.switch(&[]);
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains("name its tree as it is now") && said.contains("autostart on") && said.contains("Nothing was changed."), "{said}");
        assert_eq!(world.who(), Who::Nobody);
        if moved {
            world.node_tree = now;
            let (code, said) = world.switch(&[]);
            assert_eq!(code, Some(0), "{said}");
            world.assert_switched();
        } else {
            world.bt(&["autostart", "on"]);
            let (code, said) = world.install(&["--yes"], &[]);
            assert_eq!(code, Some(0), "{said}");
            assert_eq!(world.sessions(), ["sess0001", "sess0002"]);
            assert_eq!(world.run_value(), Some(world.entry_command()));
        }
    }
}

/// Wherever `install` sends to the switch, and the Node version's tree is
/// gone or has lost its command line (as an update of the clone does): what
/// the switch says, done, leads to the Rust version.
#[test]
fn a_node_tree_that_is_gone_is_no_dead_end_in_any_state() {
    for (what, installed, registered, serving) in [
        ("first install, registered", false, true, false),
        ("first install, registered and serving", false, true, true),
        ("gone back, registered", true, true, false),
        ("gone back, registered and serving", true, true, true),
        ("gone back, serving", true, false, true),
    ] {
        for whole in [true, false] {
            let what = format!("{what}, {}", if whole { "the tree is gone" } else { "tray.js is gone" });
            let world = if installed {
                World::back_to_node(registered, serving, &[])
            } else {
                let world = World::with_node_data();
                world.node_again(registered, serving, &[]);
                world
            };
            let server = world.node_server();
            fs::remove_dir_all(if whole { world.node_tree.clone() } else { world.node_tree.join("src") }).unwrap();
            world.assert_sent_to_the_switch(&what);
            let registration = world.run_value();
            let (code, said) = world.switch(&[]);
            assert_eq!(code, Some(1), "{what}: {said}");
            assert!(said.contains("Nothing was changed.") && said.contains("without --from-node"), "{what}: {said}");
            assert_eq!((world.run_value(), world.node_server()), (registration, server), "{what}");
            // As it says.
            assert_eq!(said.contains("End its server (pid "), serving, "{what}: {said}");
            if let Some(server) = server.filter(|_| serving) {
                assert!(said.contains(&format!("pid {}", server.pid)), "{what}: {said}");
                server.kill();
                wait_for("the port", Duration::from_secs(20), || world.who() == Who::Nobody);
            }
            assert_eq!(said.contains("\" autostart on`"), installed && registered, "{what}: {said}");
            if registered && installed {
                world.bt(&["autostart", "on"]);
            } else if registered {
                assert!(said.contains(if cfg!(windows) { "reg delete" } else { "move com.browser-terminal.plist" }), "{what}: {said}");
                registry::remove(&world.place()).unwrap();
            }
            let (code, said) = world.install(&["--yes"], &[]);
            assert_eq!(code, Some(0), "{what}: {said}");
            assert_eq!(world.sessions(), ["sess0001", "sess0002"], "{what}");
            assert_eq!(world.run_value(), Some(world.entry_command()), "{what}");
        }
    }
}

/// A mistyped tree on a run that goes on: the one it was begun from is named.
/// And a run that finds the Rust version just being started waits for it.
#[test]
fn a_switch_that_goes_on_names_its_tree_and_waits_for_a_product_that_is_starting() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", "node-stopped")]);
    assert_eq!(code, Some(97), "{said}");
    let tree = world.node_tree.to_string_lossy().into_owned();
    let (code, said) = world.install(&["--from-node", &format!("{tree}x"), "--yes"], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains(&format!("A switch from {tree} was begun here")) && !said.contains("without --from-node"), "{said}");

    let mut started = Command::new(world.install.join(if cfg!(windows) { "btw.exe" } else { "bt" }))
        .envs(world.env())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::spawn(move || started.wait());
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(0), "{said}");
    world.assert_switched();
}

// ---- the tests' own cleanup ----

/// The cleanup at the end of a test ends the products that test saw, not
/// whoever has their numbers by then. (The system gives a number to
/// another process once its process has ended; ended by its number, an
/// installer or a product of another test went down with exit code 1 and
/// not a word.)
#[test]
fn the_cleanup_leaves_a_later_process_with_a_seen_number_alone() {
    let world = World::with_node_data();
    let (code, said) = world.install(&[], &[]);
    assert_eq!(code, Some(0), "{said}");
    let pid = world.rust_pid();
    let product = World::process(pid, layout::PRODUCT_FILE).expect("the product that answers");
    {
        // Another test's machine, which saw a product with this number
        // once — an earlier process, which has ended since.
        let other = World::with_node_data();
        other.seen.lock().unwrap().push(ProcessId { pid, created: product.created - 1 });
    }
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(world.who(), Who::Rust(pid), "this machine's product was ended by another machine's cleanup");
    assert!(product.is_running());
}

/// Issue #244: a product nobody asked, and which does not answer on the
/// machine's port, is ended with its machine as well.
#[test]
fn the_cleanup_ends_a_product_that_was_never_seen_answering() {
    let (world, unseen, root) = world_with_an_unseen_product();
    drop(world);
    assert!(!unseen.is_running(), "the test's product runs on after the test");
    assert!(!root.exists());
}

/// Issue #244: what a run that was cut off left behind — products, and
/// the stand-in's server — is found by the directory it runs from.
#[test]
fn what_a_run_that_was_cut_off_left_is_ended_by_the_next_one() {
    // A run that is over: its number, and that of this one.
    let mut over = Command::new("node").args(["-e", ""]).stdin(Stdio::null()).spawn().unwrap();
    let of = |pid: u32| std::env::temp_dir().join(format!("{ROOT_PREFIX}{pid}-0"));
    let gone = of(over.id());
    let _ = over.wait();
    assert!(is_cut_off(&gone));
    assert!(!is_cut_off(&of(std::process::id())), "a machine of this run");
    for other in ["bt 切替 e2e-", "bt 切替 e2e-12", "bt 切替 e2e-x-1", "bt 切替 e2e-12-x", "bt 更新 e2e-12-1", "12-1"] {
        assert!(!is_cut_off(&std::env::temp_dir().join(other)), "{other}");
    }

    // Cut off: nothing of the machine is dropped.
    let (world, unseen, root) = world_with_an_unseen_product();
    let node = World::with_node_data();
    node.node(&["start"]);
    let server = node.node_server().expect("the stand-in's server");
    let node_root = node.root.clone();
    std::mem::forget((world, node));
    assert!(running_from(&root).unwrap().iter().any(|(process, _)| *process == unseen), "found by its directory");
    assert_eq!((clean_up(&root, 20), clean_up(&node_root, 20)), (Ok(()), Ok(())));
    assert!(!unseen.is_running() && !server.is_running());
    assert!(!root.exists() && !node_root.exists());
}

/// A machine whose product serves on a port the machine's config does
/// not name any more, and which no look has noted.
fn world_with_an_unseen_product() -> (World, ProcessId, PathBuf) {
    let mut world = World::with_node_data();
    let (code, said) = world.install(&["--no-autostart"], &[]);
    assert_eq!(code, Some(0), "{said}");
    let answer = world.request("/version").unwrap().json().unwrap();
    let product = World::process(answer["pid"].as_u64().unwrap() as u32, layout::PRODUCT_FILE).expect("the product that answers");
    world.port = unused_port();
    assert_eq!(world.who(), Who::Nobody);
    assert!(product.is_running() && world.seen.lock().unwrap().is_empty());
    let root = world.root.clone();
    (world, product, root)
}

/// BT-007 FR-27: even an interrupted upgrade must not select a build that
/// cannot account for possible holders, or stop the serving instance.
#[test]
fn supervisor_state_blocks_install_before_selection_or_stop() {
    let (world, _, old_pid) = World::with_installed(OLDER);
    let selection = selection::read(&world.install).unwrap();
    fs::create_dir(world.config_dir.join("pty-supervisor")).unwrap();
    for args in [&["--no-start"][..], &["--yes"][..]] {
        let (code, said) = world.install(args, &[("BT_DEBUG_SWITCH_DIE_AT", "upgrade-committed")]);
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains("supervisor") && said.contains("Quit in its tray icon") && said.contains("Nothing was changed"), "{said}");
        assert_eq!(world.serving(), Some((OLDER.to_string(), old_pid)));
        assert_eq!(selection::read(&world.install).unwrap(), selection);
    }
}

/// A failed step and a later refusal to recover both need explaining.
#[test]
fn supervisor_state_during_switch_failure_keeps_both_reasons_and_prevents_recovery() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let registration = world.run_value();
    let (code, said) = world.switch(&[
        ("NODE_STUB_HOLDER_ON_STOP", "1"),
        ("BT_DEBUG_SWITCH_FAIL_AT", "stopped"),
    ]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("BT_DEBUG_SWITCH_FAIL_AT=stopped"), "{said}");
    assert!(said.contains("supervisor") && said.contains("Recovery deferred"), "{said}");
    assert_eq!(world.who(), Who::Nobody);
    assert_eq!(world.run_value(), registration);
    assert_eq!(world.record().unwrap().reached, Reached::StoppingNode);
    assert_eq!(fs::read_to_string(world.store()).unwrap(), STORE);
    assert!(world.config_dir.join("pty-supervisor").is_dir());
}

/// A plan made before the interruption is no authority to stop Node now.
#[test]
fn supervisor_state_on_resume_leaves_node_and_the_store_untouched() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let registration = world.run_value();
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", "planned")]);
    assert_eq!(code, Some(97), "{said}");
    fs::create_dir(world.config_dir.join("pty-supervisor")).unwrap();
    let before = tree(&world.config_dir);
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", "stopping-node")]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("supervisor"), "{said}");
    assert_eq!(tree(&world.config_dir), before);
    world.assert_node_as_before(&registration);
}

/// The tree is gone and the install holds a version this installer does not
/// replace: the way out ends in that version, not in a refusal.
#[test]
fn with_the_tree_gone_the_installed_version_goes_on_where_it_is_newer() {
    let world = World::with_node_data();
    let by = world.versioned(NEWER);
    let (code, said) = world.install_by(&by, &[], &[]);
    assert_eq!(code, Some(0), "{said}");
    world.wait_serving(NEWER);
    registry::remove(&world.place()).unwrap();
    world.kill_any();
    world.node_running_and_registered();
    fs::rename(&world.node_tree, world.root.join("gone")).unwrap();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    let installed = layout::product_path(&world.install, selection::read(&world.install).unwrap().confirmed());
    let run = format!("the installed version, which this installer does not replace: \"{}\" install --dir \"{}\"", installed.display(), world.install.display());
    assert!(said.contains(&run) && !said.contains("run the installer again without"), "{said}");
    // What it says, done: the server is ended, the entry registered, …
    let server = world.node_server().unwrap();
    assert!(said.contains(&format!("End its server (pid {}).", server.pid)), "{said}");
    server.kill();
    wait_for("the port", Duration::from_secs(20), || world.who() == Who::Nobody);
    world.bt(&["autostart", "on"]);
    // … and the installed version run.
    let (code, said) = world.install_by(&installed, &[], &[]);
    assert_eq!(code, Some(0), "{said}");
    world.wait_serving(NEWER);
    assert_eq!(world.run_value(), Some(world.entry_command()));
    world.kill_any();
}

/// What serves and is not a `node` program is never called the Node version's
/// server, whatever tree was named.
#[test]
fn with_a_mistyped_tree_what_is_not_node_is_named_by_its_program() {
    let world = World::with_node_data();
    world.node(&["autostart", "on"]);
    let loose = world.versioned("0.9.0");
    let pid = world.start_loose(&loose, "0.9.0");
    let mistyped = format!("{}x", world.node_tree.display());
    let (code, said) = world.install(&["--from-node", &mistyped, "--yes"], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(!said.contains("End its server") && said.contains("browser-terminal") && said.contains(&format!("(pid {pid})")) && said.contains("tray menu's Quit"), "{said}");
    assert!(said.contains("download 0.9.0"), "{said}");
    world.kill_any();
}

/// A switch is under way and the tree is mistyped: the right one is named,
/// wherever the switch was cut off.
#[test]
fn with_a_mistyped_tree_the_one_of_the_switch_under_way_is_named() {
    for point in ["planned", "stopping-node", "node-stopped"] {
        let world = World::with_node_data();
        world.node_running_and_registered();
        let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", point)]);
        assert_eq!(code, Some(97), "{said}");
        let mistyped = format!("{}x", world.node_tree.display());
        let (code, said) = world.install(&["--from-node", &mistyped, "--yes"], &[]);
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains(&format!("A switch from {} was begun here", world.node_tree.display())), "{point}: {said}");
    }
}

/// The tree is gone and the login starts another install: that one's
/// registration is not taken over on the way.
#[test]
fn with_the_tree_gone_another_install_registered_is_said_first() {
    let world = World::back_to_node(false, true, &[]);
    let other = world.root.join("other install");
    fs::create_dir_all(&other).unwrap();
    for entry in ENTRY_FILES {
        fs::copy(world.install.join(entry), other.join(entry)).unwrap();
    }
    registry::write(&world.place(), &world.entry_command().replace(&world.install.display().to_string(), &other.display().to_string())).unwrap();
    fs::rename(&world.node_tree, world.root.join("gone")).unwrap();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("from another install") && !said.contains("autostart on"), "{said}");
}

/// Cut off before the selection record was written, the install's commands do
/// nothing yet: they are not named.
#[test]
fn with_the_tree_gone_an_install_without_its_record_is_not_told_to_register() {
    let world = World::with_node_data();
    world.node_running_and_registered();
    let (code, said) = world.switch(&[("BT_DEBUG_SWITCH_DIE_AT", "placed")]);
    assert_eq!(code, Some(97), "{said}");
    fs::remove_file(world.install.join(selection::FILE_NAME)).unwrap();
    fs::rename(&world.node_tree, world.root.join("gone")).unwrap();
    let (code, said) = world.switch(&[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(!said.contains("autostart on"), "{said}");
}
