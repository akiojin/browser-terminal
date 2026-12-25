//! macOS, end to end, with nothing stood in for (BT-005): the real
//! launcher (`bt`), the real product in a slot of a real install.
//!
//! * Start at login: `autostart on` writes the LaunchAgent; what it names
//!   is started the way the system starts it at login — that program
//!   alone, no arguments, nothing of a terminal — and the product serves;
//!   the menu's "Start at login" and the command are the same switch.
//! * The tray: with the icon up — in the menu bar of whoever runs this —
//!   the server runs on the process's second thread and is stopped,
//!   started and quit from the menu.
//!
//! A menu cannot be clicked from a test: items are picked through
//! `BT_DEBUG_TRAY_PICKS` (debug builds), and the agent is written to a
//! directory of the test's own (`BT_DEBUG_AUTOSTART_KEY`), never to the
//! one the system reads at login.

#![cfg(target_os = "macos")]

use browser_terminal::autostart;
use bt_install::layout;
use bt_install::selection::{self, Selection, Slot};
use std::fs;
use std::io::Write;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const PRODUCT: &str = env!("CARGO_BIN_EXE_browser-terminal");

/// The entry binary, built from the workspace's `launcher` crate (into
/// the directory `launcher_e2e` builds its first launcher into).
fn launcher() -> PathBuf {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let target = Path::new(PRODUCT).parent().unwrap().parent().unwrap().join("launcher-test-builds").join("L1-test");
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let built = Command::new(cargo)
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .args(["build", "--quiet", "-p", "bt-launcher", "--bin", "bt", "--target-dir"])
                .arg(&target)
                .env("BT_LAUNCHER_BUILD_VERSION", "L1-test")
                .output()
                .expect("run cargo to build the launcher");
            assert!(built.status.success(), "building the launcher failed:\n{}", String::from_utf8_lossy(&built.stderr));
            target.join("debug").join("bt")
        })
        .clone()
}

/// A home directory with a config in the place the product looks for it
/// by default, an install in it, and a LaunchAgents directory.
struct World {
    home: PathBuf,
    install: PathBuf,
    port: u16,
}

impl World {
    fn new() -> World {
        static N: AtomicUsize = AtomicUsize::new(0);
        // Spaces and Japanese, as a user's paths may have.
        let home = std::env::temp_dir().join(format!("bt 自動起動 mac-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&home);
        let install = home.join("インストール先");
        fs::create_dir_all(&install).unwrap();
        fs::copy(launcher(), install.join("bt")).unwrap();
        let product = layout::product_path(&install, Slot::A);
        fs::create_dir_all(product.parent().unwrap()).unwrap();
        fs::copy(PRODUCT, product).unwrap();
        selection::write(&install, &Selection::new(Slot::A, None).unwrap()).unwrap();
        // A port that is free right now.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let config_dir = home.join("Library").join("Application Support").join("browser-terminal");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(config_dir.join("config.toml"), format!("port = {port}\ntoken = \"test-token\"\nbind = \"127.0.0.1\"\n")).unwrap();
        fs::write(home.join("picks"), "").unwrap();
        World { home, install, port }
    }

    fn place(&self) -> autostart::Place {
        let agents = self.home.join("Library").join("LaunchAgents");
        autostart::Place { key: agents.to_str().unwrap().to_string(), value: autostart::VALUE_NAME.to_string() }
    }

    fn agent(&self) -> PathBuf {
        autostart::registry::file(&self.place())
    }

    /// What every process of this world is started with: nothing of the
    /// caller's but what a login gives, this world's home, and the
    /// test's switches.
    fn command(&self, program: &Path, icon: bool) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("BT_DEBUG_AUTOSTART_KEY", self.place().key)
            .env("BT_DEBUG_TRAY_PICKS", self.home.join("picks"))
            .current_dir("/")
            .stdin(Stdio::null());
        if !icon {
            command.env("BT_NO_TRAY", "1");
        }
        command
    }

    /// `bt autostart …`: the command, as a user gives it.
    fn autostart_command(&self, args: &[&str]) -> (Option<i32>, String) {
        let output = self.command(&self.install.join("bt"), false).arg("autostart").args(args).output().unwrap();
        (output.status.code(), format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr)).trim().to_string())
    }

    /// Pick an item as if in the menu.
    fn pick(&self, item: &str) {
        let mut picks = fs::OpenOptions::new().append(true).open(self.home.join("picks")).unwrap();
        writeln!(picks, "{item}").unwrap();
    }

    fn answers(&self) -> bool {
        TcpStream::connect_timeout(&format!("127.0.0.1:{}", self.port).parse().unwrap(), Duration::from_millis(500)).is_ok()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// A started product. Killed on drop; its output is kept in a file.
struct Running {
    child: Child,
    output: PathBuf,
}

impl Running {
    fn start(world: &World, program: &Path, icon: bool) -> Running {
        let output = world.home.join("output.txt");
        let file = fs::File::create(&output).unwrap();
        let child = world.command(program, icon).stdout(file.try_clone().unwrap()).stderr(file).spawn().unwrap();
        Running { child, output }
    }

    fn output(&self) -> String {
        fs::read_to_string(&self.output).unwrap_or_default()
    }

    /// Wait for the process to end by itself; its exit code.
    fn ended(&mut self, within: Duration) -> Option<i32> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < deadline, "the product did not end; its output:\n{}", self.output());
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for(what: &str, running: &Running, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}; the product's output:\n{}", running.output());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The system's own reader of property lists, on the agent as written.
fn plutil(args: &[&str], file: &Path) -> String {
    let output = Command::new("/usr/bin/plutil").args(args).arg(file).output().expect("plutil runs");
    assert!(output.status.success(), "plutil {args:?}: {}", String::from_utf8_lossy(&output.stdout));
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// FR-8, FR-10, FR-12, NFR-1, AC-2 as far as a machine checks it: the
/// agent names `<install>/bt` and nothing else; started as the system
/// starts an agent, that is the product, serving; the menu's switch and
/// the command are one.
#[test]
fn the_registered_entry_starts_the_product_as_a_login_does() {
    let world = World::new();
    assert_eq!(world.autostart_command(&[]), (Some(0), "autostart: off".to_string()));
    assert_eq!(world.autostart_command(&["on"]), (Some(0), "autostart: on".to_string()));
    assert_eq!(world.autostart_command(&["status"]), (Some(0), "autostart: on".to_string()));

    // The agent, as the system reads it.
    plutil(&["-lint"], &world.agent());
    assert_eq!(plutil(&["-extract", "Label", "raw", "-o", "-"], &world.agent()), "com.browser-terminal");
    assert_eq!(plutil(&["-extract", "RunAtLoad", "raw", "-o", "-"], &world.agent()), "true");
    assert_eq!(plutil(&["-extract", "ProgramArguments", "raw", "-o", "-"], &world.agent()), "1", "one program argument: the entry");
    let registered = PathBuf::from(plutil(&["-extract", "ProgramArguments.0", "raw", "-o", "-"], &world.agent()));
    // (The launcher resolves links on the way to itself; the temporary
    // directory is behind one.)
    assert_eq!(registered, fs::canonicalize(&world.install).unwrap().join("bt"));
    // Seen from the slot directly — the other spelling — it is the same
    // registration.
    let from_slot = world.command(&layout::product_path(&world.install, Slot::A), false).arg("autostart").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&from_slot.stdout).trim(), "autostart: on");
    let agent_before = fs::read(world.agent()).unwrap();

    // What a login does with it: that program, no arguments.
    let mut running = Running::start(&world, &registered, false);
    wait_for("the product to serve", &running, || world.answers());
    wait_for("the launcher's line", &running, || running.output().contains("launcher"));
    let output = running.output();
    assert!(output.contains(&format!("listening on http://127.0.0.1:{}/", world.port)), "{output}");
    // Serving did not touch the registration (FR-8).
    assert_eq!(fs::read(world.agent()).unwrap(), agent_before);

    // The menu's "Start at login" is the same switch as the command.
    world.pick("autostart");
    wait_for("the menu to remove the agent", &running, || !world.agent().exists());
    assert_eq!(world.autostart_command(&[]), (Some(0), "autostart: off".to_string()));
    world.pick("autostart");
    wait_for("the menu to write the agent", &running, || world.agent().exists());
    assert_eq!(fs::read(world.agent()).unwrap(), agent_before, "the menu writes what the command writes");
    assert_eq!(world.autostart_command(&["off"]), (Some(0), "autostart: off".to_string()));
    // Turning it off ended nothing that runs.
    assert!(world.answers());

    world.pick("quit");
    assert_eq!(running.ended(Duration::from_secs(40)), Some(0), "{}", running.output());
    assert!(!world.answers());
}

/// FR-1 – FR-4 with the icon up, in a real menu bar: the icon has the
/// process's first thread, the server the second, and Stop, Start and
/// Quit do what they do everywhere.
#[test]
fn with_the_icon_up_the_server_is_stopped_started_and_quit() {
    let world = World::new();
    let mut running = Running::start(&world, &world.install.join("bt"), true);
    wait_for("the product to serve", &running, || world.answers());
    // The icon comes up right after; give it the time, then look at
    // what was said: a tray that cannot be shown says so.
    std::thread::sleep(Duration::from_secs(2));
    assert!(!running.output().contains("tray:"), "{}", running.output());

    world.pick("stop");
    wait_for("the server to stop", &running, || running.output().contains("the terminals go on; the tray stays"));
    assert!(!world.answers());
    assert!(running.child.try_wait().unwrap().is_none(), "the process stays, with its icon");
    world.pick("start");
    wait_for("the server to serve again", &running, || world.answers());
    world.pick("stop");
    wait_for("the server to stop again", &running, || running.output().matches("the terminals go on; the tray stays").count() == 2);
    // Quit while stopped: the process ends, and its icon with it.
    world.pick("quit");
    assert_eq!(running.ended(Duration::from_secs(40)), Some(0), "{}", running.output());
    assert!(!running.output().contains("tray:"), "{}", running.output());
}

/// A stop request from outside (a logout sends SIGTERM) ends the
/// product cleanly while the first thread runs the icon's loop.
#[test]
fn a_stop_request_ends_the_product_while_the_icon_is_up() {
    let world = World::new();
    let mut running = Running::start(&world, &world.install.join("bt"), true);
    wait_for("the product to serve", &running, || world.answers());
    std::thread::sleep(Duration::from_secs(2));
    // (The launcher became the product: the same process.)
    let terminated = Command::new("/bin/kill").args(["-TERM", &running.child.id().to_string()]).status().unwrap();
    assert!(terminated.success());
    assert_eq!(running.ended(Duration::from_secs(40)), Some(0), "{}", running.output());
    assert!(!world.answers());
}
