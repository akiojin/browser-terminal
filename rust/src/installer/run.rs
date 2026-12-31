//! `browser-terminal install` — the installer, which is the product
//! itself (BT-007 FR-1, FR-2).
//!
//! ```text
//! browser-terminal install [--dir <install>] [--no-autostart] [--no-start] [--yes]
//! browser-terminal install [--dir <install>] --from-node <tree> [--node <node>] [--yes]
//! ```
//!
//! Without `--from-node`: a first install. The entries, the product in a
//! slot and the selection record are placed, the fixed entry is registered
//! for the login, and the product is started through it.
//!
//! Without `--from-node`, where an install of another version of the Rust
//! product is: that install is brought up to this version ([`bring_up`],
//! FR-19 – FR-26) — this product into a free slot, the selection record
//! replaced as an update's commit replaces it, the version that serves
//! stopped (its sessions shown, and the user's consent asked: `--yes`
//! gives it), this version started. What cannot be started is taken back.
//!
//! Without `--from-node`, where the login starts a loose copy of the
//! product: that copy is moved into an install ([`take_in`], FR-30 –
//! FR-32).
//!
//! With `--from-node`: the switch from the Node version whose tree is
//! named — the seven steps of FR-9, in [`steps`]. The config directory is
//! the one both versions use; nothing of it is copied or converted. What
//! the installer does next is decided by [`progress::next`] from the
//! record and from what is the case, so a run that was cut off is simply
//! run again; a run that fails before the registrations are touched puts
//! things back as they were ([`recover`], FR-11).
//!
//! The config is the default one (the fixed entry takes no arguments, so
//! what it starts reads the default config): there is no `--config`.

use super::node::{self, NodeInstall, Server, Verb};
use super::progress::{self, Initial, Next, NodeAfterFailure, OnFailure, Reached, Record, Seen};
use super::registrations::{self, Found};
use super::{backup, embedded, loose, place, probe, quiet, session};
use crate::autostart::{self, Place};
use crate::update::process::{self, ProcessId};
use super::upgrade;
use crate::update::{local, lock, now_ms, permit, verdict};
use crate::{config, install, store};
use bt_install::layout;
use bt_install::selection::{self, Selection, Slot};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const USAGE: &str = "usage: browser-terminal install [--dir <install directory>] [--no-autostart] [--no-start] [--yes]\n       \
                         browser-terminal install [--dir <install directory>] --from-node <tree of the Node version> [--node <node program>] [--yes]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub dir: PathBuf,
    pub from_node: Option<PathBuf>,
    pub node: PathBuf,
    /// The consent FR-10 (the switch) and FR-21 (an install brought up)
    /// ask for was given on the command line.
    pub yes: bool,
    pub autostart: bool,
    pub start: bool,
}

/// Where an install goes unless told otherwise: per user, next to nothing
/// else (`%LOCALAPPDATA%\browser-terminal`; elsewhere
/// `~/.local/share/browser-terminal`).
pub fn default_dir() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| config::home_dir().join("AppData").join("Local"))
            .join("browser-terminal")
    } else {
        config::home_dir().join(".local").join("share").join("browser-terminal")
    }
}

/// The arguments after `install`.
pub fn parse(args: &[String], default_dir: PathBuf) -> Result<Options, String> {
    let mut options = Options { dir: default_dir, from_node: None, node: "node".into(), yes: false, autostart: true, start: true };
    let (mut node_given, mut it) = (false, args.iter());
    while let Some(flag) = it.next() {
        let mut value = || it.next().filter(|v| !v.is_empty()).ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--dir" => options.dir = value()?.into(),
            "--from-node" => options.from_node = Some(value()?.into()),
            "--node" => {
                options.node = value()?.into();
                node_given = true;
            }
            "--yes" => options.yes = true,
            "--no-autostart" => options.autostart = false,
            "--no-start" => options.start = false,
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if options.from_node.is_some() && !(options.autostart && options.start) {
        return Err("--no-autostart and --no-start do not go with --from-node: the switch ends with the Rust version serving and registered".to_string());
    }
    if options.from_node.is_none() && node_given {
        return Err("--node goes with --from-node".to_string());
    }
    Ok(options)
}

/// `install` as the first argument: install, or switch, and end the
/// process — 0 done, 1 not done, 2 usage.
pub fn answer_install_command() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("install") {
        return;
    }
    let options = parse(&args[1..], default_dir()).unwrap_or_else(|why| {
        eprintln!("{why}\n{USAGE}");
        std::process::exit(2);
    });
    // Before anything is started: neither the product nor the Node
    // version (which starts its server) may take these along.
    keep_standard_handles();
    let machine = Machine::this();
    let done = match &options.from_node {
        None => fresh(&options, &machine).and_then(|()| close_switch(&options)),
        Some(tree) => switch(&options, tree, &machine),
    };
    match done {
        Ok(()) => std::process::exit(0),
        Err(why) => {
            eprintln!("install: {why}");
            std::process::exit(1);
        }
    }
}

/// What of this machine the installer looks at.
struct Machine {
    config_file: PathBuf,
    place: Place,
    task: String,
}

impl Machine {
    fn this() -> Machine {
        Machine { config_file: config::default_config_path(), place: Place::for_this_build(), task: registrations::node_task() }
    }

    fn config_dir(&self) -> PathBuf {
        self.config_file.parent().map(Path::to_path_buf).unwrap_or_default()
    }

    /// Where the configured port is reached, and the token.
    fn address(&self) -> Option<(String, String)> {
        let loaded = config::load_existing(&self.config_file).ok()?;
        Some((local::address(&loaded.cfg.bind, loaded.cfg.port), loaded.cfg.token))
    }

    /// What answers on the configured port says of itself.
    fn answerer(&self) -> Answerer {
        let Some((address, token)) = self.address() else { return Answerer::Nobody };
        match local::request(&address, "GET", "/version", &token, None, Duration::from_secs(3)) {
            Ok(reply) => {
                let answer = reply.json().filter(|_| reply.status == 200);
                let version = answer.as_ref().and_then(|a| a["version"].as_str());
                match (version, answer.as_ref().and_then(response_pid)) {
                    (Some(version), Some(pid)) => Answerer::Product { pid, version: version.to_string() },
                    _ => Answerer::Stranger,
                }
            }
            // Something that listens and does not answer is still somebody.
            Err(_) => match std::net::ToSocketAddrs::to_socket_addrs(&address).ok().and_then(|mut found| found.next()) {
                Some(target) if std::net::TcpStream::connect_timeout(&target, Duration::from_secs(3)).is_ok() => Answerer::Stranger,
                _ => Answerer::Nobody,
            },
        }
    }

    /// Who answers on the configured port.
    fn who(&self) -> Who {
        Who::of(&self.answerer())
    }

    /// Only for refusing a switch. If the version does not report a pid,
    /// look for the actual listeners, regardless of how they were started.
    fn in_node_session(&self, who: Who) -> bool {
        match who {
            Who::Other(Some(pid)) => session::hosted_by(&[pid]),
            Who::Other(None) => config::load_existing(&self.config_file)
                .ok()
                .and_then(|loaded| session::listeners(loaded.cfg.port).ok())
                .is_some_and(|pids| session::hosted_by(&pids)),
            _ => false,
        }
    }

    /// Who answers on the configured port, seen from the install in
    /// `dir`: its own product — the process that answers runs, as the
    /// system says, from one of its slots — or not (FR-20).
    fn serving(&self, dir: &Path) -> Serving {
        self.seen_from(dir, self.answerer())
    }

    /// What answered, seen from the install in `dir`.
    fn seen_from(&self, dir: &Path, answered: Answerer) -> Serving {
        match answered {
            Answerer::Nobody => Serving::Nobody,
            Answerer::Stranger => Serving::Stranger,
            Answerer::Product { pid, version } => {
                // The process is named by pid and creation time, and the
                // file is asked for between two looks at that time: the
                // number has not gone to another process meanwhile.
                let created = process::created_at(pid);
                let image = process::image_path(pid);
                let slot = image.as_deref().and_then(|image| upgrade::slot_of(image, dir));
                match (created, slot) {
                    (Some(created), Some(slot)) if process::created_at(pid) == Some(created) => {
                        Serving::Ours { process: ProcessId { pid, created }, version, slot }
                    }
                    (Some(created), None) if process::created_at(pid) == Some(created) => {
                        Serving::Elsewhere { pid, version, image, process: Some(ProcessId { pid, created }) }
                    }
                    _ => Serving::Elsewhere { pid, version, image, process: None },
                }
            }
        }
    }

    /// The files the processes on the port run from, as the system says:
    /// `None` for one that cannot be seen. On Windows of everything that
    /// listens on that port number, at any address: the Node version's `stop`
    /// ends all of it. Elsewhere of the process that names itself, or of the
    /// listeners where none does.
    fn images_on_the_port(&self, answered: &Answerer) -> Vec<Option<PathBuf>> {
        self.pids_on_the_port(answered).into_iter().map(process::image_path).collect()
    }

    fn pids_on_the_port(&self, answered: &Answerer) -> Vec<u32> {
        let listeners = || config::load_existing(&self.config_file).ok().and_then(|loaded| session::listeners(loaded.cfg.port).ok()).unwrap_or_default();
        match answered {
            Answerer::Nobody => Vec::new(),
            Answerer::Product { pid, .. } if cfg!(windows) => {
                let mut pids = listeners();
                if !pids.contains(pid) {
                    pids.push(*pid);
                }
                pids
            }
            Answerer::Product { pid, .. } => vec![*pid],
            Answerer::Stranger => listeners(),
        }
    }

    /// The configured port can be bound: nobody holds it.
    fn port_is_free(&self) -> bool {
        let Ok(loaded) = config::load_existing(&self.config_file) else { return false };
        std::net::TcpListener::bind((loaded.cfg.bind.as_str(), loaded.cfg.port)).is_ok()
    }

    fn registered(&self, dir: &Path) -> Result<Found, String> {
        registrations::inspect(&self.place, dir, &self.task)
    }

    fn observe(&self, dir: &Path, who: Who) -> Result<Seen, String> {
        let found = self.registered(dir)?;
        Ok(Seen { node_running: matches!(who, Who::Other(_)), rust_serving: matches!(who, Who::Rust(_)), node_registered: found.node_registered(), entry_registered: found.entry })
    }
}

fn response_pid(answer: &serde_json::Value) -> Option<u32> {
    u32::try_from(answer["pid"].as_u64()?).ok().filter(|&pid| pid != 0)
}

/// What answers on the configured port, by what it says.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Answerer {
    Nobody,
    /// A version and pid from `/version`: the Rust product or a Node
    /// version from v0.4.0-rc.23 on.
    Product { pid: u32, version: String },
    /// Anything else, including older Node versions and bare listeners.
    Stranger,
}

/// What answers on the configured port, seen from one install.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Serving {
    Nobody,
    /// The product of this install, running from `slot`.
    Ours { process: ProcessId, version: String, slot: Slot },
    /// It names its version and process, but is not of this install: another
    /// Rust product, or a Node version from v0.4.0-rc.23 on.
    /// `process`: the one `image` was asked of, where that is certain.
    Elsewhere { pid: u32, version: String, image: Option<PathBuf>, process: Option<ProcessId> },
    Stranger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Who {
    Nobody,
    /// The Rust version of this build, as this process.
    Rust(u32),
    /// Something else (usually Node), and its pid if it gave one.
    Other(Option<u32>),
}

impl Who {
    fn of(answered: &Answerer) -> Who {
        match answered {
            Answerer::Nobody => Who::Nobody,
            Answerer::Product { pid, version } if version == crate::update::build::version() => Who::Rust(*pid),
            Answerer::Product { pid, .. } => Who::Other(Some(*pid)),
            Answerer::Stranger => Who::Other(None),
        }
    }
}

fn say(line: impl std::fmt::Display) {
    println!("install: {line}");
}

fn debug_env(name: &str) -> Option<String> {
    if cfg!(debug_assertions) { std::env::var(name).ok().filter(|v| !v.is_empty()) } else { None }
}

/// Fault injection (debug builds): `BT_DEBUG_SWITCH_FAIL_AT=<point>` makes
/// the step at that point fail.
fn fail_at(point: &str) -> Result<(), String> {
    if debug_env("BT_DEBUG_SWITCH_FAIL_AT").as_deref() == Some(point) {
        return Err(format!("BT_DEBUG_SWITCH_FAIL_AT={point}: failing here"));
    }
    Ok(())
}

/// Fault injection (debug builds): `BT_DEBUG_SWITCH_DIE_AT=<point>` ends
/// the installer on the spot, as a kill would.
fn die_at(point: &str) {
    if debug_env("BT_DEBUG_SWITCH_DIE_AT").as_deref() == Some(point) {
        eprintln!("install: BT_DEBUG_SWITCH_DIE_AT={point}: ending the process here");
        std::process::exit(97);
    }
}

fn until(within: Duration, every: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(every);
    }
}

// ---- what both ways share ----

/// Step 2: the entries this build carries, this very binary as the
/// product, the selection record.
fn place_install(dir: &Path) -> Result<place::Placed, String> {
    let product = std::env::current_exe().map_err(|e| format!("this program's own file cannot be found: {e}"))?;
    place_product(dir, &product)
}

/// Step 2 with another product file than this one (a loose copy).
fn place_product(dir: &Path, product: &Path) -> Result<place::Placed, String> {
    let launchers = std::env::temp_dir().join(format!("bt-install-launchers-{}-{}", std::process::id(), now_ms()));
    let placed = embedded::write_into(&launchers).map_err(|e| format!("the launcher entries cannot be written out: {e}")).and_then(|()| {
        let probe = |entry: &Path| install::probe_entry(entry, install::PROBE_TIMEOUT);
        place::place(&place::Placement { install: dir, product, launchers: &launchers, probe: &probe }).map_err(|e| e.to_string())
    });
    let _ = std::fs::remove_dir_all(&launchers);
    placed
}

/// The entry a start goes through: the one the login uses.
fn start_entry(dir: &Path) -> PathBuf {
    dir.join(if cfg!(windows) { "btw.exe" } else { "bt" })
}

/// What this process was given as standard input, output and error stays
/// its own: a process started from here on does not inherit them. What
/// the installer starts lives on after it — the product, through the
/// entry; the Node version's server, through its `start` (FR-11). Holding
/// the installer's output open, either would keep whoever reads that
/// output (a script, a pipe) waiting for as long as it runs.
fn keep_standard_handles() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: a handle of this process, asked of the system; only
            // its inherit flag is cleared.
            unsafe {
                let handle = GetStdHandle(which);
                if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
    }
}

/// Windows: start the entry as a process that is neither a child of the
/// installer nor in a Job the installer is held in — the installer may
/// be run from a terminal of the product, whose Job ends everything in it
/// when that product ends, and a product in a foreign Job cannot own its
/// sessions. The way the updater starts a successor (`update::spawn`):
/// WMI starts this binary as a mediator, which starts the entry and
/// leaves. What WMI starts for a local caller is in the caller's session,
/// on its window station and desktop, so the tray is where the user is.
#[cfg(windows)]
fn start_apart(dir: &Path, entry: &Path) -> Result<(), String> {
    use crate::update::spawn;
    let spec = spawn::Spec {
        program: entry.to_string_lossy().into_owned(),
        args: Vec::new(),
        // The installer's environment is the user's (the mediator's own
        // would be a service's). What a product that runs the installer
        // in one of its terminals says about its own start is left out:
        // the launcher says that anew.
        env: std::env::vars().filter(|(name, _)| !name.starts_with("BT_LAUNCH")).collect(),
        current_dir: dir.to_string_lossy().into_owned(),
    };
    let mediator = std::env::current_exe().map_err(|e| format!("this program's own path: {e}"))?;
    spawn::start_successor(&mediator, &spec, &dir.join("start.spec.json")).map_err(|e| format!("{} cannot be started: {e}", entry.display()))?;
    Ok(())
}

/// Unix: the entry in a session of its own, without a terminal.
#[cfg(unix)]
fn start_apart(_dir: &Path, entry: &Path) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let mut command = std::process::Command::new(entry);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: between fork and exec only `setsid` is called, which is
    // async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut started = command.spawn().map_err(|e| format!("{} cannot be started: {e}", entry.display()))?;
    // (The entry becomes the product, which stays. It is waited for, so
    // that one that ends early leaves nothing behind.)
    std::thread::spawn(move || {
        let _ = started.wait();
    });
    Ok(())
}

/// Step 5: start the Rust version through the fixed entry and see it
/// Ready (it answers on the configured port, as this version) and Stable
/// (the same process still does a while later). Returns its pid.
fn start_rust(dir: &Path, machine: &Machine) -> Result<u32, String> {
    start_version(dir, machine, crate::update::build::version())
}

/// Start what the selection record names through the fixed entry and see
/// it Ready and Stable as `version`. Returns its pid.
fn start_version(dir: &Path, machine: &Machine, version: &str) -> Result<u32, String> {
    start_program(dir, &start_entry(dir), machine, version)
}

/// Start `program` — an entry, or a loose copy — and see it Ready and
/// Stable as `version`. Returns its pid.
fn start_program(dir: &Path, program: &Path, machine: &Machine, version: &str) -> Result<u32, String> {
    // What is started lives on after the installer, whoever started the
    // installer and whatever ends it.
    start_apart(dir, program)?;
    let timing = verdict::TIMING;
    let serves = || match machine.answerer() {
        Answerer::Product { pid, version: found } if found == version => Some(pid),
        _ => None,
    };
    let mut pid = 0;
    let ready = until(Duration::from_millis(timing.ready_within_ms), Duration::from_millis(200), || {
        pid = serves().unwrap_or(0);
        pid != 0
    });
    if !ready {
        return Err(format!("version {version} did not answer on the configured port within {} s", timing.ready_within_ms / 1000));
    }
    std::thread::sleep(Duration::from_millis(timing.stable_after_ms));
    match serves() {
        Some(still) if still == pid => Ok(pid),
        _ => Err(format!("version {version} answered and then stopped answering")),
    }
}

// ---- a first install ----

fn fresh(options: &Options, machine: &Machine) -> Result<(), String> {
    // Before anything is changed.
    let mut loose_copy = None;
    if cfg!(any(windows, target_os = "macos")) {
        let found = machine.registered(&options.dir)?;
        if let Some(other) = &found.elsewhere {
            return Err(upgrade::registered_elsewhere(other, &options.dir));
        }
        if let Some(why) = product_not_moved(&found) {
            return Err(why);
        }
        if found.node_registered() {
            if let Some(why) = unregistered_product_serves(&machine.answerer(), &options.dir) {
                return Err(why);
            }
            return Err(format!(
                "the Node version is registered for the login ({}); switch from it with --from-node <its tree>. Nothing was changed.",
                found.node.join("; ")
            ));
        }
        loose_copy = found.loose;
    }
    // BT-007 FR-27. A fresh machine may have no data directory yet.
    // Even --no-start can replace the selection for the next login.
    let area = machine.config_dir();
    if area.try_exists().map_err(|e| format!("cannot check the data directory: {e}"))? {
        nothing_kept(&area).map_err(|why| format!("{why} Nothing was changed."))?;
    }
    if let Some(file) = loose_copy {
        return take_in(options, machine, &file);
    }
    // Who answers on the port is looked at only where something is to be
    // started. What answers and is not this install's product is never
    // ended, and what is said about it fits what it is (FR-20, FR-26).
    let serving = if options.start { machine.serving(&options.dir) } else { Serving::Nobody };
    match &serving {
        Serving::Stranger => return Err(upgrade::stranger(&machine.address().map(|(address, _)| address).unwrap_or_default())),
        Serving::Elsewhere { pid, version, image, .. } => return Err(upgrade::not_ours(version, *pid, image.as_deref(), &options.dir)),
        Serving::Nobody | Serving::Ours { .. } => {}
    }
    // An install of another version of this product is brought up to this
    // one (FR-19): its confirmed slot holds another file, or — a run that
    // was cut off after the record was replaced — another version of it
    // still serves.
    if let Ok(record) = selection::read(&options.dir) {
        let this = std::env::current_exe().map_err(|e| format!("this program's own file cannot be found: {e}"))?;
        let confirmed = layout::product_path(&options.dir, record.confirmed());
        let placed = confirmed.is_file() && place::same_bytes(&this, &confirmed).map_err(|e| format!("cannot compare with {}: {e}", confirmed.display()))?;
        let another_serves = matches!(&serving, Serving::Ours { version, .. } if version != crate::update::build::version());
        if (confirmed.is_file() && !placed) || another_serves {
            bring_up(options, machine, record, &this, placed, serving)?;
            // It leaves the login alone (FR-22), so it says so where that
            // starts nothing.
            if cfg!(any(windows, target_os = "macos")) && !machine.registered(&options.dir)?.entry {
                say(format!("start at login: off; nothing starts it at the next login. To turn it on: \"{}\" autostart on", options.dir.join(if cfg!(windows) { "bt.exe" } else { "bt" }).display()));
            }
            return Ok(());
        }
    }

    let placed = place_install(&options.dir)?;
    say(format!("{} in {} (slot {})", if placed.fresh { "installed" } else { "already installed" }, options.dir.display(), placed.slot));
    if options.autostart {
        match autostart::set(&machine.place, &options.dir, true) {
            Ok(_) => say(format!("start at login: on ({})", autostart::command(&options.dir))),
            Err(why) if !cfg!(windows) => say(format!("start at login: not registered ({why})")),
            Err(why) => return Err(format!("start at login could not be registered: {why}")),
        }
    }
    if options.start {
        match machine.who() {
            Who::Rust(pid) => say(format!("already serving (pid {pid})")),
            _ => say(format!("serving (pid {})", start_rust(&options.dir, machine)?)),
        }
    } else {
        say(format!("not started; start it with {}", start_entry(&options.dir).display()));
    }
    Ok(())
}

/// A switch from the Node version was begun here, and this ordinary install
/// has gone all the way instead: no Node version is registered, and this
/// version serves. Nobody goes on with the switch, or back (FR-11).
fn close_switch(options: &Options) -> Result<(), String> {
    match progress::read(&options.dir) {
        Ok(Some(record)) if options.start && record.reached != Reached::Done => {
            progress::write(&options.dir, &record.at(Reached::Done, now_ms())).map_err(|e| format!("installed, but the record of the switch that was begun cannot be closed: {e}. Run the installer again."))?;
            say("the switch from the Node version that was begun here is closed: this version is installed and serves");
        }
        Ok(_) => {}
        Err(why) => say(format!("note: {why}. While it is there, the programs in the tabs end with bt ({})", progress::path_in(&options.dir).display())),
    }
    Ok(())
}

/// The login starts the product itself, and it is not moved as things are:
/// why, and what to do. Asked before anything is said about the Node version,
/// by a first install and by the switch alike — neither sends to the other
/// for it.
fn product_not_moved(found: &Found) -> Option<String> {
    if let Some(command) = &found.unmovable {
        return Some(loose::unmovable(command));
    }
    found.loose.as_ref().filter(|_| found.node_registered()).map(|file| loose::beside_the_node_version(file, &found.node))
}

/// The Node version is registered, and what serves is the Rust product from
/// outside this install: neither way — a first install, the switch — ends
/// that process, and each would send to the other.
fn unregistered_product_serves(answered: &Answerer, dir: &Path) -> Option<String> {
    let Answerer::Product { pid, version } = answered else { return None };
    // (This process is the product too, and serves nothing.)
    let image = process::image_path(*pid).filter(|_| *pid != std::process::id())?;
    (install::is_product_file(&image) && upgrade::slot_of(&image, dir).is_none()).then(|| loose::quit_it_first(version, *pid, &image))
}

// ---- an install of another version, brought up (FR-19 – FR-26) ----

/// The sessions the product on the port serves, by the names the user
/// knows them by.
fn sessions_served(machine: &Machine) -> Result<Vec<String>, String> {
    let (address, token) = machine.address().ok_or("the config cannot be read")?;
    let reply = local::request(&address, "GET", "/sessions", &token, None, Duration::from_secs(5)).map_err(|e| format!("the sessions cannot be asked for: {e}"))?;
    let list = reply.json().filter(|_| reply.status == 200).ok_or_else(|| format!("the sessions cannot be asked for (status {})", reply.status))?;
    let name = |session: &serde_json::Value| session["user_name"].as_str().or(session["name"].as_str()).unwrap_or("?").to_string();
    Ok(list.as_array().map(|sessions| sessions.iter().map(name).collect()).unwrap_or_default())
}

/// FR-21: the sessions, what can be lost, and the consent.
fn consent_to_restart(options: &Options, running: &str, sessions: &[String]) -> Result<(), String> {
    let new = crate::update::build::version();
    println!();
    println!("Version {running} will be stopped now and version {new} started in its place. Its shells end with it:");
    println!("{} session(s) will be restored by version {new} as tabs with a fresh shell each, with their history.", sessions.len());
    for name in sessions {
        println!("  - {name}");
    }
    if cfg!(windows) {
        println!("On Windows version {running} is stopped without a final save. The installer waits until the store has");
        println!("not been written for {} s and keeps a copy of it, but what changes between the last save and the", quiet::QUIET_FOR.as_secs());
        println!("stop is lost: the last lines of output, a change of working directory, a renamed session.");
    } else {
        println!("Version {running} saves once more when it is told to stop. The installer waits until the store has");
        println!("not been written for {} s and keeps a copy of it first.", quiet::QUIET_FOR.as_secs());
    }
    println!("Leave the sessions alone until the installer is done.");
    if options.yes {
        return Ok(());
    }
    print!("Type yes to stop version {running} and start version {new}: ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    if answer.trim() == "yes" {
        Ok(())
    } else {
        Err(format!("not confirmed; version {running} was not stopped and serves on (give the consent with --yes, or type yes)"))
    }
}

/// Stop this install's product — exactly the process that was seen to
/// answer — and see the port free. Unix: it is told to end and saves once
/// more; one that does not end is ended. Windows: it is ended outright
/// (there is no way to tell a product without a console to end).
fn stop_ours(running: &ProcessId, version: &str, machine: &Machine) -> Result<(), String> {
    #[cfg(unix)]
    {
        if running.is_running() {
            // SAFETY: a signal to the process that was just seen to be
            // the one meant.
            unsafe { libc::kill(running.pid as libc::pid_t, libc::SIGTERM) };
        }
        if !until(Duration::from_secs(30), Duration::from_millis(100), || !running.is_running()) {
            say(format!("version {version} (pid {}) did not end within 30 s of being told to; it is ended", running.pid));
        }
    }
    if !running.kill() {
        return Err(format!("version {version} (pid {}) could not be stopped", running.pid));
    }
    if !until(Duration::from_secs(30), Duration::from_millis(250), || machine.answerer() == Answerer::Nobody && machine.port_is_free()) {
        return Err(format!(
            "version {version} (pid {}) is stopped, but the port is still held after 30 s (something may start it again, such as a LaunchAgent with KeepAlive)",
            running.pid
        ));
    }
    Ok(())
}

/// The store, copied once it has stopped changing (as before the Node
/// version is stopped: FR-10, 2 and 3).
fn keep_store(dir: &Path, machine: &Machine, name: &str) -> Result<backup::Backup, String> {
    // (Every file of the store: a save of this product may write nothing
    // but a history file.)
    let config_dir = machine.config_dir();
    let stamp = || backup::stamp(&config_dir);
    let needed = debug_env("BT_DEBUG_SWITCH_QUIET_MS").and_then(|ms| ms.parse().ok()).map(Duration::from_millis).unwrap_or(quiet::QUIET_FOR);
    let mut attempt = 0;
    let copied = loop {
        attempt += 1;
        let settled = quiet::wait_on(stamp, needed, Duration::from_secs(120), Duration::from_millis(100)).map_err(|e| e.to_string())?;
        let into = dir.join("backups").join(format!("{name}-{}-{attempt}", now_ms()));
        let copied = backup::take(&config_dir, &into).map_err(|e| e.to_string());
        match copied {
            Ok(copied) if stamp().ok() == Some(settled) => break copied,
            _ if attempt < 5 => {
                let _ = std::fs::remove_dir_all(&into);
            }
            Ok(_) => return Err("the store kept being written while it was copied".to_string()),
            Err(why) => return Err(why),
        }
    };
    say(format!("the store is copied to {} ({})", copied.dir.display(), if copied.files.is_empty() { "there was none".to_string() } else { copied.summary() }));
    Ok(copied)
}

/// Bring the install in `options.dir` — of another version of this
/// product — up to this version (FR-19 – FR-26).
///
/// * `record`: the selection record as it is;
/// * `placed`: its confirmed slot holds this very product already (a run
///   before this one replaced the record and was cut off);
/// * `serving`: who answers on the port — nobody, or this install's
///   product (anything else was refused before).
///
/// In order: (1) the versions — up only; nobody on trial; (2) this
/// product into a free slot, and a look at the store through it; (3) the
/// consent, if a version serves that is to be stopped; (4) a copy of the
/// store; (5) the record replaced: confirmed = the new slot, previous =
/// the slot of the version before — the way back; (6) the version that
/// serves stopped; (7) this version started through the fixed entry, and
/// seen Ready and Stable. A failure after (5) takes the record back and
/// starts the version before again, if it was serving. Nothing is written
/// to say how far a run got: the record and who serves say it.
fn bring_up(options: &Options, machine: &Machine, record: Selection, this: &Path, placed: bool, serving: Serving) -> Result<(), String> {
    let dir = options.dir.as_path();
    let new = crate::update::build::version();
    let nothing = "Nothing was changed.";
    // The version that serves and is not this one: to be stopped.
    let running = match &serving {
        Serving::Ours { process, version, .. } if version != new => Some((*process, version.clone())),
        _ => None,
    };

    // (1) – (5): not yet done by an earlier run.
    let (old, former) = if placed {
        let old = running.as_ref().map(|(_, version)| version.clone()).unwrap_or_else(|| "before".to_string());
        let serves = running.as_ref().map(|(_, version)| format!("; version {version} still serves")).unwrap_or_default();
        say(format!("version {new} is placed in {} already (slot {}){serves}", dir.display(), record.confirmed()));
        (old, None)
    } else {
        let confirmed = layout::product_path(dir, record.confirmed());
        // What is installed: the version that serves from that very slot
        // says it; otherwise the file is asked (probe mode: it starts
        // nothing and writes nothing but its answer).
        let installed = match &serving {
            Serving::Ours { version, slot, .. } if *slot == record.confirmed() => version.clone(),
            _ => install::probe_product(&confirmed, install::PROBE_TIMEOUT)
                .map_err(|why| format!("what is installed in {} (slot {}) does not say which version it is: {why}. {nothing}", dir.display(), record.confirmed()))?,
        };
        if let Some(why) = upgrade::refusal(&installed, new, dir) {
            return Err(why);
        }
        // An update on trial is somebody's; so is a product that is alive
        // and does not answer (its server stopped from the tray).
        match lock::begin_trial(dir) {
            Ok(Some(_free)) => {}
            Ok(None) => return Err(upgrade::on_trial(dir)),
            Err(e) => return Err(format!("the locks of {} cannot be looked at: {e}. {nothing}", dir.display())),
        }
        if options.start && running.is_none() {
            match lock::become_host(dir) {
                Ok(Some(_free)) => {}
                Ok(None) => return Err(upgrade::alive_without_serving(dir)),
                Err(e) => return Err(format!("the locks of {} cannot be looked at: {e}. {nothing}", dir.display())),
            }
        }
        say(format!("version {installed} is installed in {} (slot {}); bringing it up: {installed} → {new}", dir.display(), record.confirmed()));

        fail_at("upgrade-place")?;
        let beside = place::place_beside(dir, this).map_err(|e| format!("{e}. The installed version {installed} is as it was."))?;
        let report = probe::run(&layout::product_path(dir, beside.slot), probe::TIMEOUT)?;
        report.acceptable()?;
        say(format!("version {new} is placed in slot {} beside it; it reads the store ({:?}) and can start a console", beside.slot, report.store));
        die_at("upgrade-placed");

        if let Some((process, version)) = &running {
            let sessions = sessions_served(machine)?;
            consent_to_restart(options, version, &sessions)
                .map_err(|why| format!("{why}. Version {new} lies in slot {}, which nothing starts; the install is as it was.", beside.slot))?;
            if !process.is_running() {
                return Err(format!("version {version} ended meanwhile; run the installer again. The install is as it was."));
            }
        }
        // Also where nothing serves: the new version writes the store
        // once it does.
        keep_store(dir, machine, "before-upgrade")?;

        // A consent prompt and a backup may have taken time.
        nothing_kept(&machine.config_dir())?;
        fail_at("upgrade-commit")?;
        let committed = permit::commit(dir, &beside.record, beside.slot).map_err(|e| format!("{e}. The install is as it was."))?;
        say(format!("the selection record names slot {} now, and slot {} as the version before", committed.selection.confirmed(), beside.record.confirmed()));
        die_at("upgrade-committed");
        (installed, Some((committed.selection, beside.record)))
    };

    // (6), (7) — and back, if they fail.
    let was_serving = running.is_some();
    let rest = (|| -> Result<(), String> {
        if !options.start {
            return Ok(());
        }
        if let Some((process, version)) = &running {
            if placed {
                // (A run before this one got as far as the record: the
                // consent is asked now, and the store copied.)
                consent_to_restart(options, version, &sessions_served(machine)?)?;
                keep_store(dir, machine, "before-upgrade")?;
            }
            nothing_kept(&machine.config_dir())?;
            stop_ours(process, version, machine)?;
            say(format!("version {version} is stopped and the port is free"));
            die_at("upgrade-stopped");
            fail_at("upgrade-stopped")?;
        }
        // Every entry starts the new version, not the one before.
        let now = selection::read(dir).map_err(|e| format!("the selection record: {e}"))?.confirmed();
        let probe = |entry: &Path| install::probe_entry(entry, install::PROBE_TIMEOUT);
        place::probe_entries(dir, now, &probe).map_err(|e| e.to_string())?;
        fail_at("upgrade-start")?;
        let pid = start_version(dir, machine, new)?;
        say(format!("serving (pid {pid})"));
        Ok(())
    })();
    match rest {
        Ok(()) if options.start => Ok(()),
        Ok(()) => {
            say(format!("not started. What runs now is not touched; the next start through {} is version {new}", start_entry(dir).display()));
            Ok(())
        }
        // Not confirmed, a run that got as far as the record before: the
        // very process that served serves on, and nothing is taken back —
        // the next run asks again.
        Err(why) if placed && running.as_ref().is_some_and(|(process, _)| matches!(machine.answerer(), Answerer::Product { pid, .. } if pid == process.pid)) => Err(why),
        Err(why) => Err(take_back(dir, machine, &old, former, was_serving, why)),
    }
}

// ---- a loose copy the login starts, moved into an install (FR-30 – FR-32) ----

/// Move the loose copy `file` — the login starts it, and it is a build of
/// the product (`registrations::loose_registered`) — into the install in
/// `options.dir`, at this version.
///
/// In order: (1) who serves, the versions, where this runs, an install that
/// is there already — nothing is changed where one of them forbids it; (2) the copy's own file into a
/// slot, as a first install; (3) that install brought up to this version
/// ([`bring_up`]: the consent, the copy of the store, the record, the stop,
/// the start, and the way back) — or, where the copy is this very program,
/// served from the slot; (4) the registration: a copy of it kept, and the
/// fixed entry in its place. Until (4) the login starts the loose copy, as
/// before, so there is no moment without a registration. The loose file is
/// left as it is. A run that was cut off is run again.
fn take_in(options: &Options, machine: &Machine, file: &Path) -> Result<(), String> {
    let dir = options.dir.as_path();
    let new = crate::update::build::version();
    let nothing = "Nothing was changed.";
    if !options.autostart {
        return Err(loose::has_to_be_registered(file));
    }
    let this = std::env::current_exe().map_err(|e| format!("this program's own file cannot be found: {e}"))?;
    let same = |a: &Path, b: &Path| place::same_bytes(a, b).map_err(|e| format!("cannot compare {} with {}: {e}", a.display(), b.display()));
    // (1) The process to be stopped is the one that answers on the port
    // and, as the system says, runs from that very file.
    let answers = machine.serving(dir);
    let from_the_file = |image: &Path| matches!((std::fs::canonicalize(image), std::fs::canonicalize(file)), (Ok(image), Ok(file)) if image == file);
    let itself = match &answers {
        Serving::Elsewhere { version, image: Some(image), process: Some(process), .. } if from_the_file(image) => Some((*process, version.clone())),
        _ => None,
    };
    // (Where nothing is to be started, nobody is in the way.)
    let mut serving = if options.start { answers } else { Serving::Nobody };
    let running = itself.clone().filter(|_| options.start);
    let taken_by = |who: Option<(u32, Option<&Path>)>| loose::port_is_taken(file, &machine.address().map(|(address, _)| address).unwrap_or_default(), who);
    match &serving {
        Serving::Stranger => return Err(taken_by(None)),
        Serving::Elsewhere { pid, image, .. } if running.is_none() => return Err(taken_by(Some((*pid, image.as_deref())))),
        // A product that is alive and does not answer keeps the data to
        // itself, and the new version could not start next to it.
        Serving::Nobody if options.start => data_is_free(machine).map_err(|why| loose::alive_without_serving(file, &why))?,
        _ => {}
    }
    let version = match &itself {
        Some((_, version)) => version.clone(),
        None => install::probe_product(file, install::PROBE_TIMEOUT)
            .map_err(|why| format!("the login starts {}, which does not say which version of browser-terminal it is: {why}. {nothing}", file.display()))?,
    };
    let how = loose::lift(file, &version, new, same(&this, file)?)?;
    if running.as_ref().is_some_and(|(process, _)| session::hosted_by(&[process.pid])) {
        return Err(loose::inside_its_session(file));
    }
    // An install that is there already is this move's, begun by a run before
    // this one, if what it would go back to is the loose copy's own version.
    // Another one is brought up only where its own product serves — that is
    // what a failure goes back to then — or where nobody serves and it is at
    // this version already (a run that was cut off after the stop): then
    // there is nothing to stop, and nothing to go back to.
    let there = dir.join(selection::FILE_NAME).exists();
    if there && !matches!(serving, Serving::Ours { .. }) {
        let record = selection::read(dir).map_err(|e| format!("the selection record: {e}. {nothing}"))?;
        let holds = |slot: Slot, what: &Path| {
            let held = layout::product_path(dir, slot);
            Ok::<_, String>(held.is_file() && same(what, &held)?)
        };
        let begun = holds(record.confirmed(), file)?
            || (holds(record.confirmed(), &this)?
                && (itself.is_none() || record.previous().map(|slot| holds(slot, file)).transpose()?.unwrap_or(false)));
        if !begun {
            return Err(loose::another_install(file, dir));
        }
    }
    say(format!("the login starts a loose copy of version {version} ({}); moving it into an install in {}", file.display(), dir.display()));

    // (2)
    if !there {
        fail_at("loose-place")?;
        let placed = place_product(dir, file)?;
        say(format!("version {version} is placed in {} (slot {})", dir.display(), placed.slot));
        die_at("loose-placed");
    }
    let record = selection::read(dir).map_err(|e| format!("the selection record: {e}"))?;
    let confirmed = layout::product_path(dir, record.confirmed());
    let placed = same(&this, &confirmed)?;

    // (3)
    let serves_already = matches!(&serving, Serving::Ours { version, .. } if version == new);
    let another_serves = matches!(&serving, Serving::Ours { .. }) && !serves_already;
    if !placed || another_serves || (how == loose::Lift::Up && !serves_already) {
        if let Some((process, version)) = &running {
            // The running copy counts as the install's own, as the slot
            // that holds it. (Where the record names this version already,
            // that is the one before.)
            serving = Serving::Ours { process: *process, version: version.clone(), slot: record.confirmed() };
        }
        bring_up(options, machine, record, &this, placed, serving)?;
    } else if serves_already {
        say(format!("version {new} serves from the install already"));
    } else if options.start {
        let pid = serve_from_the_slot(options, machine, file, running)?;
        say(format!("serving (pid {pid})"));
    } else {
        say(format!("not started; the next start through {} runs it", start_entry(dir).display()));
    }
    die_at("loose-serving");

    // (4)
    let registered = registrations::keep_copy(&machine.place, &dir.join("backups").join("login-registrations")).and_then(|kept| {
        fail_at("loose-register")?;
        autostart::set(&machine.place, dir, true).map(|_| kept)
    });
    let kept = registered.map_err(|why| {
        format!("the install in {} is complete, but the login still starts {}: {why}. Run the installer again", dir.display(), file.display())
    })?;
    if let Some(kept) = kept {
        say(format!("a copy of the registration for the login is kept in {}; what it said beside the program (log files, environment) is only there now", kept.display()));
    }
    say(format!("start at login: on ({})", autostart::command(dir)));
    say(format!("{} was not changed; nothing starts it any more", file.display()));
    Ok(())
}

/// Whether no product has the data directory (BT-001 FR-17): the lock of the
/// writer is taken and given back. `Err`: who has it.
fn data_is_free(machine: &Machine) -> Result<(), String> {
    let area = machine.config_dir();
    if !area.is_dir() {
        return Ok(());
    }
    crate::supervisor::Writer::default().acquire(&crate::supervisor::data_dir(&area)?)
}

/// BT-007 FR-27: the installer does not end terminals that go on without a
/// server. It says who does.
fn nothing_kept(area: &Path) -> Result<(), String> {
    crate::supervisor::check(area).map_err(|why| {
        format!("{why} Where bt works, Quit in its tray icon ends the programs in its tabs, and `bt supervisor quit` does where bt does not run. Then run the installer again. If it still says so, start bt and choose Quit there. (An update from inside bt needs no Quit.)")
    })
}

/// The loose copy is this very program: its process, if it serves, is
/// stopped — with the consent, after a copy of the store — and the same
/// version started from the slot. A failure starts the loose copy again.
fn serve_from_the_slot(options: &Options, machine: &Machine, file: &Path, running: Option<(ProcessId, String)>) -> Result<u32, String> {
    let dir = options.dir.as_path();
    let Some((process, version)) = running else { return start_rust(dir, machine) };
    consent_to_restart(options, &version, &sessions_served(machine)?)?;
    keep_store(dir, machine, "before-upgrade")?;
    nothing_kept(&machine.config_dir())?;
    let moved = stop_ours(&process, &version, machine).and_then(|()| {
        die_at("loose-stopped");
        fail_at("loose-stopped")?;
        start_rust(dir, machine)
    });
    moved.map_err(|why| {
        if let Answerer::Product { pid, version } = machine.answerer() {
            return format!("{why}. Version {version} serves on (pid {pid}); the login starts {} as before", file.display());
        }
        if let Err(blocked) = nothing_kept(&machine.config_dir()) {
            return format!("{why}. Rollback deferred. {blocked}");
        }
        match start_program(dir, file, machine, &version) {
            Ok(pid) => format!("{why}. {} serves again (pid {pid}), and the login starts it as before", file.display()),
            Err(again) => format!("{why}. {} could not be started again ({again}); start it by hand — the login starts it as before", file.display()),
        }
    })
}

/// FR-23: the new version could not be started. The selection record is
/// put back — to exactly what it was, where this run replaced it — and
/// the version before, if it was serving, is started again through the
/// fixed entry and seen to answer. Returns what to say.
fn take_back(dir: &Path, machine: &Machine, old: &str, former: Option<(Selection, Selection)>, was_serving: bool, why: String) -> String {
    let new = crate::update::build::version();
    if let Err(blocked) = nothing_kept(&machine.config_dir()) {
        return format!("{why}. Rollback deferred. {blocked}");
    }
    let back = match former {
        Some((committed, former)) => permit::restore(dir, &committed, &former).map(|_| ()),
        // (A run before this one replaced the record: its two entries
        // change places, as in an update's rollback.)
        None => permit::roll_back(dir).map(|_| ()),
    };
    if let Err(e) = back {
        return format!(
            "{why}. The selection record could not be put back ({e}): it names version {new}, and the next start through {} runs that",
            start_entry(dir).display()
        );
    }
    let record = selection::read(dir).map(|record| record.to_string()).unwrap_or_default();
    let then = if !was_serving {
        format!("version {old} is installed as before and stays stopped, as it was")
    } else if let Answerer::Product { pid, version } = machine.answerer() {
        format!("version {version} serves on (pid {pid})")
    } else {
        match start_version(dir, machine, old) {
            Ok(pid) => format!("version {old} serves again (pid {pid}), with the sessions restored from the store"),
            Err(again) => format!("version {old} could not be started again ({again}); start it with {}", start_entry(dir).display()),
        }
    };
    format!("{why}. The selection record was put back ({record}): {then}")
}

// ---- the switch from the Node version ----

fn run_node(node: &NodeInstall, verb: Verb) -> Result<String, String> {
    let (program, args) = node.command(verb);
    let ran = std::process::Command::new(&program)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("the Node version's command line cannot be run ({}): {e}", program.display()))?;
    if !ran.status.success() {
        return Err(format!("the Node version's {verb:?} failed: {}", String::from_utf8_lossy(&ran.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&ran.stdout).into_owned())
}

/// What is on the port may be told to stop as the Node version (FR-34): it
/// runs from a `node` program. `by_port`: the Node version's `stop` ends
/// everything that listens on the port number (Windows), so all of it has to
/// — and be seen. Elsewhere that `stop`, and what follows it here, only end
/// the Node version's own server: another listener at another address is not
/// in the way, and where the system does not say what listens it is left to
/// that `stop`.
fn may_be_stopped(images: &[Option<PathBuf>], by_port: bool) -> bool {
    let node = |image: &Option<PathBuf>| upgrade::kind_of(image.as_deref()) == upgrade::Kind::Node;
    if by_port { !images.is_empty() && images.iter().all(node) } else { images.is_empty() || images.iter().any(node) }
}

/// The user went back to the Node version (FR-18) after a switch that was
/// completed: it is registered for the login again, or something that is not
/// this install's product serves.
fn node_is_back(machine: &Machine, dir: &Path) -> Result<bool, String> {
    if machine.registered(dir)?.node_registered() {
        return Ok(true);
    }
    Ok(match machine.serving(dir) {
        Serving::Nobody | Serving::Ours { .. } => false,
        Serving::Stranger => true,
        Serving::Elsewhere { version, image, .. } => image.is_some() || version != crate::update::build::version(),
    })
}

/// The Node version serves, as far as the system says what is on the port.
fn node_serves(machine: &Machine) -> bool {
    let answered = machine.answerer();
    matches!(Who::of(&answered), Who::Other(_)) && {
        let images = machine.images_on_the_port(&answered);
        !images.is_empty() && may_be_stopped(&images, cfg!(windows))
    }
}

/// The install is there and its confirmed slot holds another product than
/// this one: its record.
fn another_version_installed(dir: &Path, this: &Path) -> Result<Option<Selection>, String> {
    let Ok(record) = selection::read(dir) else { return Ok(None) };
    let confirmed = layout::product_path(dir, record.confirmed());
    if !confirmed.is_file() || place::same_bytes(this, &confirmed).map_err(|e| format!("cannot compare with {}: {e}", confirmed.display()))? {
        return Ok(None);
    }
    Ok(Some(record))
}

/// The version that is installed is one this installer does not replace
/// (FR-19): its own file makes the switch, or goes on with it.
fn refuse_the_installed(options: &Options, node: &NodeInstall) -> Result<(), String> {
    match the_installed_stays(options)? {
        Some((installed, why)) => Err(upgrade::switch_with_the_installed(&why, &installed, &options.dir, node)),
        None => Ok(()),
    }
}

/// The file of the installed version and why this installer does not replace
/// it, where that is so.
fn the_installed_stays(options: &Options) -> Result<Option<(PathBuf, String)>, String> {
    let Some(record) = another_version_installed(&options.dir, &this_file()?)? else { return Ok(None) };
    let installed = layout::product_path(&options.dir, record.confirmed());
    let version = install::probe_product(&installed, install::PROBE_TIMEOUT).map_err(|why| {
        format!("what is installed in {} (slot {}) does not say which version it is: {why}. Nothing was changed.", options.dir.display(), record.confirmed())
    })?;
    Ok(upgrade::refusal(&version, crate::update::build::version(), &options.dir).map(|why| (installed, why)))
}

/// The install holds an older version: it is brought up — files and record
/// only (FR-25); whoever serves goes on serving.
fn bring_the_installed_up(options: &Options, machine: &Machine) -> Result<(), String> {
    let this = this_file()?;
    match another_version_installed(&options.dir, &this)? {
        Some(record) => {
            let files_only = Options { autostart: false, start: false, ..options.clone() };
            bring_up(&files_only, machine, record, &this, false, Serving::Nobody)?;
            say("the install is brought up; the switch goes on");
            Ok(())
        }
        None => Ok(()),
    }
}

fn this_file() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("this program's own file cannot be found: {e}"))
}

/// The tree that is named has no command line of the Node version: what to do,
/// whether it was mistyped, moved or is gone. `begun_from`: the tree of a
/// switch that is under way.
fn no_command_line_there(options: &Options, node: &NodeInstall, machine: &Machine, found: &Found, begun_from: Option<&Path>) -> String {
    let answered = machine.answerer();
    let serving = match machine.seen_from(&options.dir, answered.clone()) {
        Serving::Nobody | Serving::Ours { .. } => None,
        _ => {
            let images = machine.images_on_the_port(&answered);
            let is_node = may_be_stopped(&images, cfg!(windows));
            Some(upgrade::OnThePort { pids: machine.pids_on_the_port(&answered), images, is_node })
        }
    };
    let begun_from = begun_from.filter(|tree| tree.join(node::CLI).is_file());
    // (Where that cannot be told, the installer run without --from-node says it.)
    let installed = the_installed_stays(options).ok().flatten().map(|(file, _)| file);
    let way_out = registrations::way_out(found, &machine.place, &options.dir, &node.cli());
    upgrade::no_command_line_there(node, begun_from, serving.as_ref(), &way_out, &options.dir, installed.as_deref())
}

/// Step 1: is everything as the switch needs it? Changes nothing, starts
/// and stops nothing. Returns how things are. `recorded`: the switch that
/// was begun here already.
fn check(options: &Options, node: &NodeInstall, machine: &Machine, recorded: Option<&Record>) -> Result<Initial, String> {
    let nothing = "Nothing was changed.";
    // What the login starts comes first: where that is the Rust version,
    // nothing said about the Node version's tree would be of use — or safe.
    let found = machine.registered(&options.dir)?;
    if let Some(why) = product_not_moved(&found) {
        return Err(why);
    }
    if let Some(file) = &found.loose {
        return Err(loose::is_not_the_node_version(file));
    }
    if let Some(version) = node::without_command_line(&node.tree) {
        return Err(node::no_command_line(&node.tree, &version, &found.node));
    }
    if !node.cli().is_file() {
        if let Some(other) = &found.elsewhere {
            return Err(upgrade::registered_elsewhere(other, &options.dir));
        }
        let begun_from = recorded.filter(|record| record.reached != Reached::Done).map(|record| record.initial.node_tree.as_path());
        return Err(no_command_line_there(options, node, machine, &found, begun_from));
    }
    let loaded = config::load_existing(&machine.config_file)
        .map_err(|e| format!("the config {}: {}. {nothing}", machine.config_file.display(), e.without_content()))?;
    let status = node::parse_status(&run_node(node, Verb::Status)?).map_err(|why| format!("{why}. {nothing}"))?;
    if !status.config_present || status.port != loaded.cfg.port {
        return Err(format!("the Node version does not use the config {} (it says port {}). {nothing}", machine.config_file.display(), status.port));
    }
    // One look at the port: what is decided below is decided about one answer.
    let answered = machine.answerer();
    if found.elsewhere.is_none() {
        if let Some(why) = unregistered_product_serves(&answered, &options.dir) {
            return Err(why);
        }
    }
    // This install's own product serves: there is nothing to switch, and the
    // Node version's `stop` would end it on some systems.
    if let Serving::Ours { process, version, .. } = machine.seen_from(&options.dir, answered.clone()) {
        return Err(upgrade::serves_already(&version, process.pid, &registrations::way_out(&found, &machine.place, &options.dir, &node.cli())));
    }
    if let Some(other) = &found.elsewhere {
        return Err(upgrade::registered_elsewhere(other, &options.dir));
    }
    let who = Who::of(&answered);
    let node_running = match (status.server, who) {
        (Server::Running, Who::Other(_)) => true,
        (Server::Stopped, Who::Nobody) => false,
        (_, Who::Rust(pid)) => return Err(upgrade::serves_already(crate::update::build::version(), pid, "")),
        (server, who) => return Err(format!("the Node version says its server is {server:?}, but on the port there is {who:?}. {nothing}")),
    };
    nobody_is_alive(&options.dir)?;
    if found.entry {
        // The Node version's commands take the entry's registration for
        // their own: they would act on that, not on the Node version.
        return Err(if node_running || found.node_registered() {
            upgrade::entry_beside_the_node_version(&options.dir)
        } else {
            format!("the fixed entry of {} is already registered for the login; there is nothing to switch. {nothing}", options.dir.display())
        });
    }
    let images = machine.images_on_the_port(&answered);
    if node_running && !may_be_stopped(&images, cfg!(windows)) {
        return Err(format!("{} {nothing}", upgrade::not_the_node_version(&images)));
    }
    refuse_the_installed(options, node)?;
    if machine.in_node_session(who) {
        return Err(session::warning(&node.tree, recorded.is_some()));
    }
    Ok(Initial { node_tree: node.tree.clone(), config: machine.config_file.clone(), node_running, node_registered: found.node_registered() })
}

/// FR-10, 1: the sessions, what can be lost, and the consent.
fn consent(options: &Options, sessions: &[String]) -> Result<(), String> {
    println!();
    println!("The Node version will be stopped now. Its shells end with it: {} session(s) will be restored by the Rust", sessions.len());
    println!("version as tabs with a fresh shell each, with their history.");
    for name in sessions {
        println!("  - {name}");
    }
    if cfg!(windows) {
        println!("On Windows the Node version is stopped without a final save. The installer waits until the store has");
        println!("not been written for {} s and keeps a copy of it, but what changes between the last save and the", quiet::QUIET_FOR.as_secs());
        println!("stop is lost: the last lines of output, a change of working directory, a renamed session.");
    } else {
        println!("The Node version saves once more when it is told to stop. The installer waits until the store has");
        println!("not been written for {} s and keeps a copy of it first; if the Node version is ended before its", quiet::QUIET_FOR.as_secs());
        println!("last save is through, what changed after that copy is lost.");
    }
    println!("If you run this in a session hosted by the Node version of bt, stopping it will disconnect this terminal and interrupt the switch.");
    println!("To resume, run the same command again from a local terminal outside bt.");
    println!("Node 版 bt のセッション内で実行すると、このターミナルが切断され、切り替えが途中で止まります。");
    println!("中断した場合は、bt の外のローカルターミナルから同じコマンドを再実行すると、続きから再開できます。");
    println!("Leave the sessions alone until the switch is done.");
    if options.yes {
        return Ok(());
    }
    print!("Type yes to stop the Node version and switch: ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    if answer.trim() == "yes" {
        Ok(())
    } else {
        Err("not confirmed; the Node version was not stopped".to_string())
    }
}

/// FR-10, 2 and 3: wait for the store to rest and copy it, outside the
/// config directory — again if it was written while it was copied. The
/// copy is noted in the record.
fn copy_store(dir: &Path, machine: &Machine, record: &mut Record) -> Result<(), String> {
    record.backup = Some(keep_store(dir, machine, "before-switch")?.dir);
    Ok(())
}

/// Something is on the port, and it is not what the switch may stop.
fn only_the_node_version(machine: &Machine) -> Result<(), SwitchError> {
    let answered = machine.answerer();
    let images = machine.images_on_the_port(&answered);
    if answered == Answerer::Nobody || may_be_stopped(&images, cfg!(windows)) {
        return Ok(());
    }
    Err(SwitchError::NotNode(format!("{} The switch goes on from where it is.", upgrade::not_the_node_version(&images))))
}

/// Alive without serving, this install's product has the data: this version
/// could not start next to it.
fn nobody_is_alive(dir: &Path) -> Result<(), String> {
    if selection::read(dir).is_err() {
        return Ok(());
    }
    match lock::become_host(dir) {
        Ok(Some(_free)) => Ok(()),
        Ok(None) => Err(upgrade::alive_without_serving(dir)),
        Err(e) => Err(format!("the locks of {} cannot be looked at: {e}. Nothing was changed.", dir.display())),
    }
}

/// The copy of the store the record names is not of the store that is there:
/// the Node version — nobody else writes that file — was in use since.
fn copy_is_stale(record: &Record, machine: &Machine) -> bool {
    let Some(copy) = &record.backup else { return true };
    let store = store::store_path(&machine.config_dir());
    let kept = copy.join(store.file_name().expect("the store has a name"));
    if !store.exists() && !kept.exists() { false } else { !place::same_bytes(&store, &kept).unwrap_or(false) }
}

/// The copy of the store ([`copy_store`]) and the stop, right after it.
fn stop_node(dir: &Path, node: &NodeInstall, machine: &Machine, record: &mut Record) -> Result<(), SwitchError> {
    copy_store(dir, machine, record)?;
    advance(dir, record, Reached::StoppingNode)?;
    // (The consent and the copy took time.)
    only_the_node_version(machine)?;
    match run_node(node, Verb::Stop) {
        Err(why) if cfg!(unix) => say(format!("{why}; its server is told to end instead")),
        ran => {
            ran?;
        }
    }
    let free = || machine.who() == Who::Nobody && machine.port_is_free();
    if cfg!(unix) {
        // The Node version's `stop` does not always reach its own server
        // here: with the older agent's file present it asks launchd to
        // end that agent, whoever serves. So, if the port is still held
        // after a while, the process that holds it is told to end — the
        // way the Node version's `stop` does it otherwise — but only a
        // process that runs this tree's server.
        if !until(Duration::from_secs(10), Duration::from_millis(250), free) {
            let ended = end_node_on_the_port(node, machine)?;
            say(format!("the Node version's `stop` left its server running; the server (pid {ended}) was told to end"));
            if !until(Duration::from_secs(120), Duration::from_millis(250), free) {
                return Err(format!("the Node version's server (pid {ended}) was told to end, but the port is still held after 120 s").into());
            }
        }
    } else if !until(Duration::from_secs(30), Duration::from_millis(250), free) {
        return Err("the Node version was told to stop, but the port is still held after 30 s".to_string().into());
    }
    say("the Node version is stopped and the port is free");
    Ok(())
}

/// Whether `command_line` is a process that runs the server of the Node
/// version in `tree`: `node <tree>/src/tray.js …` (the app, which serves)
/// or `node <tree>/src/server.js …`. `trees`: the tree as it was named
/// and as the system resolves it. Unix only: the paths are compared the
/// way this system writes them, against what `ps` says.
#[cfg(unix)]
fn runs_node_server(command_line: &str, trees: &[PathBuf]) -> bool {
    let words: Vec<&str> = command_line.split(' ').collect();
    trees.iter().any(|tree| {
        ["tray.js", "server.js"].iter().any(|script| {
            let script = tree.join("src").join(script).to_string_lossy().into_owned();
            // (A path with spaces is several words of the command line.)
            let parts: Vec<&str> = script.split(' ').collect();
            // Not the first word: that is the program, `node`.
            words.windows(parts.len()).skip(1).any(|window| window == parts.as_slice())
        })
    })
}

/// Unix: tell the Node version's server that holds the configured port
/// to end (SIGTERM: it saves and exits). Only a process whose command
/// line runs this tree's server is touched; anything else on the port is
/// an error and stays. Returns the pid.
#[cfg(unix)]
fn end_node_on_the_port(node: &NodeInstall, machine: &Machine) -> Result<u32, String> {
    let loaded = config::load_existing(&machine.config_file).map_err(|e| format!("the config: {}", e.without_content()))?;
    let holders = session::listeners(loaded.cfg.port)?;
    let mut trees = vec![node.tree.clone()];
    if let Ok(resolved) = std::fs::canonicalize(&node.tree) {
        if resolved != node.tree {
            trees.push(resolved);
        }
    }
    for pid in &holders {
        let Some(created) = process::created_at(*pid) else { continue };
        let asked = std::process::Command::new("ps").args(["-ww", "-o", "command=", "-p", &pid.to_string()]).stdin(std::process::Stdio::null()).output();
        let command_line = asked.map(|ran| String::from_utf8_lossy(&ran.stdout).trim().to_string()).unwrap_or_default();
        if !runs_node_server(&command_line, &trees) {
            continue;
        }
        // The same process still: the number has not gone to another.
        if process::created_at(*pid) != Some(created) {
            continue;
        }
        // SAFETY: a signal to a process that was just identified.
        if unsafe { libc::kill(*pid as libc::pid_t, libc::SIGTERM) } != 0 {
            return Err(format!("the Node version's server (pid {pid}) could not be told to end: {}", std::io::Error::last_os_error()));
        }
        return Ok(*pid);
    }
    Err(format!(
        "the Node version was told to stop, but the port is still held, and what holds it ({}) is not the server of {}, as far as can be seen. If it is the Node \
         version, end it yourself, then run the same command again",
        if holders.is_empty() { "nothing that can be seen".to_string() } else { holders.iter().map(|pid| format!("pid {pid}")).collect::<Vec<_>>().join(", ") },
        node.tree.display()
    ))
}

#[cfg(not(unix))]
fn end_node_on_the_port(_node: &NodeInstall, _machine: &Machine) -> Result<u32, String> {
    Err("not on this system".to_string())
}

fn advance(dir: &Path, record: &mut Record, reached: Reached) -> Result<(), String> {
    *record = record.at(reached, now_ms());
    progress::write(dir, record).map_err(|e| format!("the record of the switch cannot be written: {e}"))?;
    die_at(match reached {
        Reached::Checked => "checked",
        Reached::Placed => "placed",
        Reached::Planned => "planned",
        Reached::StoppingNode => "stopping-node",
        Reached::NodeStopped => "node-stopped",
        Reached::Serving => "serving",
        Reached::Switching => "switching",
        Reached::Done => "done",
    });
    Ok(())
}

/// Refusing to kill our own terminal leaves the switch as it is. Only
/// a failed step calls for recovery (FR-11).
enum SwitchError {
    InNodeSession,
    /// What is on the port is not the Node version: it is left alone, and
    /// the switch stays where it got to.
    NotNode(String),
    Failed(String),
}

impl From<String> for SwitchError {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// This version serves, from a slot of the install in `dir`: its process.
fn served_from_here(machine: &Machine, dir: &Path) -> Option<ProcessId> {
    match machine.serving(dir) {
        Serving::Ours { process, version, .. } if version == crate::update::build::version() => Some(process),
        _ => None,
    }
}

/// Steps 2 to 7, from wherever the record and the machine are.
fn steps(options: &Options, node: &NodeInstall, machine: &Machine, record: &mut Record) -> Result<(), SwitchError> {
    let dir = options.dir.as_path();
    // (On a run that goes on, who serves may have changed since step 1, and
    // so may the installer. This version, served from this install, is what a
    // run before this one started.)
    if served_from_here(machine, dir).is_none() {
        only_the_node_version(machine)?;
    }
    bring_the_installed_up(options, machine)?;
    // (Every step moves on; the bound only ends a run that does not.)
    for _ in 0..16 {
        let who = machine.who();
        let seen = machine.observe(dir, who)?;
        match progress::next(record.reached, seen) {
            Next::Place => {
                fail_at("place")?;
                let placed = place_install(dir)?;
                say(format!("step 2: {} in {} (slot {})", if placed.fresh { "placed" } else { "already placed" }, dir.display(), placed.slot));
                advance(dir, record, Reached::Placed)?;
            }
            Next::Plan => {
                fail_at("plan")?;
                let slot = bt_install::selection::read(dir).map_err(|e| format!("the selection record: {e}"))?.confirmed();
                let report = probe::run(&bt_install::layout::product_path(dir, slot), probe::TIMEOUT)?;
                report.acceptable()?;
                say(format!("step 3: the Rust version {} reads the store ({:?}) and can start a console", report.version, report.store));
                advance(dir, record, Reached::Planned)?;
            }
            Next::StopNode => {
                fail_at("stop")?;
                if seen.node_running {
                    if machine.in_node_session(who) {
                        return Err(SwitchError::InNodeSession);
                    }
                    only_the_node_version(machine)?;
                    let reading = store::read_store(&store::store_path(&machine.config_dir()));
                    let sessions: Vec<String> = reading.plan.sessions.iter().map(|s| s.user_name.clone().unwrap_or_else(|| s.name.clone())).collect();
                    consent(options, &sessions)?;
                    nothing_kept(&machine.config_dir())?;
                    stop_node(dir, node, machine, record)?;
                } else {
                    say("step 4: the Node version is not running; it stays stopped");
                    // The Rust version writes the store once it serves:
                    // the store as the Node version left it is kept in
                    // this case as well.
                    if record.backup.is_none() {
                        copy_store(dir, machine, record)?;
                    }
                    advance(dir, record, Reached::StoppingNode)?;
                }
                fail_at("stopped")?;
                advance(dir, record, Reached::NodeStopped)?;
            }
            Next::StartRust => {
                fail_at("start")?;
                let pid = start_rust(dir, machine)?;
                say(format!("step 5: the Rust version serves on the port (pid {pid})"));
                fail_at("serving")?;
                advance(dir, record, Reached::Serving)?;
            }
            Next::UnregisterNode => {
                advance(dir, record, Reached::Switching)?;
                fail_at("unregister")?;
                run_node(node, Verb::AutostartOff)?;
                // macOS: the older agent, which `autostart off` does not
                // know, goes out of the directory the system reads.
                if let Some(moved) = registrations::set_aside_server_agent(&machine.place, &dir.join("backups").join("login-registrations"))? {
                    say(format!("step 6: the Node version's older agent {:?} was moved to {}", registrations::NODE_SERVER_AGENT, moved.display()));
                }
                let left = machine.registered(dir)?;
                if left.node_registered() {
                    return Err(format!("the Node version's `autostart off` left a registration: {}", left.node.join("; ")).into());
                }
                say("step 6: the Node version is no longer registered for the login");
                die_at("unregistered");
            }
            Next::RegisterEntry => {
                advance(dir, record, Reached::Switching)?;
                fail_at("register")?;
                autostart::set(&machine.place, dir, true).map_err(|why| format!("the fixed entry could not be registered for the login: {why}"))?;
                say(format!("step 6: start at login: {}", autostart::command(dir)));
                die_at("registered");
            }
            Next::Confirm => {
                advance(dir, record, Reached::Switching)?;
                fail_at("confirm")?;
                let Who::Rust(pid) = machine.who() else { return Err("the Rust version stopped answering before the switch was confirmed".to_string().into()) };
                advance(dir, record, Reached::Done)?;
                say(format!("step 7: done. The Rust version serves (pid {pid}) and starts at login."));
                return Ok(());
            }
            Next::Nothing => return Ok(()),
        }
    }
    Err("the switch does not come to an end; the record is kept as it is".to_string().into())
}

/// After a failure (FR-11): back to how things were, where that is still
/// the way; otherwise what to do. Returns what to tell.
fn recover(dir: &Path, node: &NodeInstall, machine: &Machine, record: &Record) -> String {
    let wanted = match progress::on_failure(record) {
        OnFailure::GoOn => {
            return "The registrations for the login were being changed; nothing was undone. Run the installer again: it goes on from here.".to_string()
        }
        OnFailure::Undo(wanted) => wanted,
    };
    let mut told = Vec::new();
    // (Only what the switch started: the product of this install.)
    if let Some(started) = served_from_here(machine, dir) {
        let pid = started.pid;
        let gone = started.kill()
            && until(Duration::from_secs(15), Duration::from_millis(250), || machine.who() == Who::Nobody);
        told.push(if gone { "The Rust version was ended.".to_string() } else { format!("The Rust version (pid {pid}) could NOT be ended.") });
    }
    match wanted {
        NodeAfterFailure::LeaveStopped => told.push("The Node version was not running at the beginning and was not started.".to_string()),
        NodeAfterFailure::EnsureRunning if only_the_node_version(machine).is_err() => {
            told.push("Something else than the Node version serves on the port; the Node version was not started.".to_string())
        }
        NodeAfterFailure::EnsureRunning if matches!(machine.who(), Who::Other(_)) => told.push("The Node version is running, as at the beginning.".to_string()),
        NodeAfterFailure::EnsureRunning => {
            let started = run_node(node, Verb::Start);
            let answers = started.is_ok() && until(Duration::from_secs(60), Duration::from_millis(500), || matches!(machine.who(), Who::Other(_)));
            told.push(match (started, answers) {
                (Ok(_), true) => "The Node version was started again and answers.".to_string(),
                (Ok(_), false) => "The Node version was started again but does NOT answer; start it by hand.".to_string(),
                (Err(why), _) => format!("The Node version could NOT be started again ({why}); start it by hand."),
            });
        }
    }
    told.push("The placed files stay; running the installer again goes on.".to_string());
    told.join(" ")
}

fn switch(options: &Options, tree: &Path, machine: &Machine) -> Result<(), String> {
    if !cfg!(any(windows, target_os = "macos")) {
        return Err("the switch from the Node version is implemented for Windows and macOS only so far. Nothing was changed.".to_string());
    }
    let tree = std::path::absolute(tree).map_err(|e| format!("{}: {e}", tree.display()))?;
    let node = NodeInstall { node: options.node.clone(), tree, config: machine.config_file.clone() };
    let dir = options.dir.as_path();
    let recorded = progress::read(dir).map_err(|e| e.to_string())?;
    // How things were at the beginning is looked at (again) where nothing is
    // under way: no switch was begun, it did not get to the stop, or the
    // Node version serves — or, after a completed switch, is back (FR-34).
    let anew = match &recorded {
        None => true,
        Some(record) if record.reached == Reached::Done => {
            if !node_is_back(machine, dir)? {
                say("the switch is complete; there is nothing to do");
                if machine.who() == Who::Nobody {
                    say(format!("nothing serves on the configured port; start the Rust version with {}", start_entry(dir).display()));
                }
                return Ok(());
            }
            true
        }
        Some(record) => record.reached <= Reached::Planned || node_serves(machine),
    };
    let mut record = if anew {
        let initial = check(options, &node, machine, recorded.as_ref())?;
        say(format!(
            "step 1: the Node version in {} is {} and {} for the login",
            node.tree.display(),
            if initial.node_running { "running" } else { "stopped" },
            if initial.node_registered { "registered" } else { "not registered" }
        ));
        if !initial.node_registered {
            say("note: nothing starts at login now, and that stays so until the switch is through (after it, the Rust version does)");
        }
        fail_at("check")?;
        // Before the record says that a switch is under way.
        nothing_kept(&machine.config_dir()).map_err(|why| format!("{why} Nothing was changed."))?;
        match recorded {
            Some(record) if record.reached != Reached::Done => {
                say(format!("going on with the switch that was begun (it got as far as {:?})", record.reached));
                // (The store may have changed since: the look at it, the copy
                // and all that follows are done again.)
                let record = Record { initial, reached: Reached::Checked, backup: None, ..record };
                progress::write(dir, &record).map_err(|e| format!("the record of the switch cannot be written: {e}"))?;
                record
            }
            completed => {
                if completed.is_some() {
                    say("a switch was completed here before, and the Node version is back: switching from it again");
                }
                let mut record = Record::begin(initial, now_ms());
                advance(dir, &mut record, Reached::Checked)?;
                record
            }
        }
    } else {
        let mut record = recorded.expect("a switch that was begun");
        if !node.cli().is_file() {
            return Err(no_command_line_there(options, &node, machine, &machine.registered(dir)?, Some(&record.initial.node_tree)));
        }
        if record.initial.node_tree != node.tree {
            if record.initial.node_tree.join(node::CLI).is_file() {
                return Err(format!("a switch from {} was begun here; run the installer with that tree", record.initial.node_tree.display()));
            }
            // It was moved: the tree that is named now takes its place.
            record.initial.node_tree = node.tree.clone();
            progress::write(dir, &record).map_err(|e| format!("the record of the switch cannot be written: {e}"))?;
        }
        if machine.in_node_session(machine.who()) {
            return Err(session::warning(&node.tree, true));
        }
        refuse_the_installed(options, &node)?;
        if machine.who() == Who::Nobody {
            if let Err(why) = nobody_is_alive(dir) {
                // (It may be one an earlier run started just now.)
                say("a browser-terminal of this install is running; waiting for it to serve");
                if !until(Duration::from_millis(verdict::TIMING.ready_within_ms), Duration::from_millis(200), || machine.who() != Who::Nobody) {
                    return Err(why);
                }
            }
        }
        say(format!("going on with the switch that was begun (it got as far as {:?})", record.reached));
        // The Node version was used since the copy, and is stopped now.
        if machine.who() == Who::Nobody && copy_is_stale(&record, machine) {
            copy_store(dir, machine, &mut record)?;
            progress::write(dir, &record).map_err(|e| format!("the record of the switch cannot be written: {e}"))?;
        }
        record
    };
    // Also on resume after Plan. Avoid recovery starting a legacy
    // process against an area with unverified PTY holders.
    nothing_kept(&machine.config_dir())?;
    match steps(options, &node, machine, &mut record) {
        Ok(()) => {
            if let Some(copy) = &record.backup {
                say(format!("the copy of the store from before the switch is kept in {}", copy.display()));
            }
            say(format!(
                "the Node version's files in {} were not changed. Do not use its command line (`stop`, `autostart`) from now on: {}",
                node.tree.display(),
                if cfg!(windows) {
                    "on Windows its `stop` ends whatever holds the port, and its `autostart off` removes the Rust version's registration."
                } else {
                    "it takes the Rust version's agent for its own — its `autostart off` removes it, its `autostart on` replaces it, and its `stop` asks launchd to stop it."
                }
            ));
            Ok(())
        }
        Err(SwitchError::InNodeSession) => Err(session::warning(&node.tree, true)),
        Err(SwitchError::NotNode(why)) => Err(why),
        Err(SwitchError::Failed(why)) => {
            if let Err(blocked) = nothing_kept(&machine.config_dir()) {
                return Err(format!("{why}\nRecovery deferred. {blocked}"));
            }
            Err(format!("{why}\n{}", recover(dir, &node, machine, &record)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FR-34: the Node version's `stop` ends what listens on the port number
    /// on Windows, and its own server elsewhere.
    #[test]
    fn what_listens_is_stopped_only_where_it_is_the_node_version() {
        let images = |names: &[&str]| names.iter().map(|name| (!name.is_empty()).then(|| PathBuf::from(name))).collect::<Vec<_>>();
        for (names, on_windows, elsewhere) in [
            (&["x/node.exe"][..], true, true),
            (&["x/node", "x/node"], true, true),
            (&["x/node", "x/wslrelay.exe"], false, true),
            (&["x/node", ""], false, true),
            (&["x/browser-terminal"], false, false),
            (&["x/python3", ""], false, false),
            (&[""], false, false),
            (&[], false, true),
        ] {
            assert_eq!((may_be_stopped(&images(names), true), may_be_stopped(&images(names), false)), (on_windows, elsewhere), "{names:?}");
        }
    }

    #[test]
    fn a_missing_or_invalid_pid_never_names_an_ancestor() {
        use serde_json::json;
        for value in [json!({}), json!({"pid": 0}), json!({"pid": -1}), json!({"pid": 4_294_967_298_u64}), json!({"pid": "2"})] {
            assert_eq!(response_pid(&value), None);
        }
        assert_eq!(response_pid(&json!({"pid": 42})), Some(42));
    }

    fn parsed(args: &[&str]) -> Result<Options, String> {
        parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>(), PathBuf::from("default dir"))
    }

    #[test]
    fn a_first_install_goes_to_the_default_place_registers_and_starts() {
        assert_eq!(
            parsed(&[]).unwrap(),
            Options { dir: "default dir".into(), from_node: None, node: "node".into(), yes: false, autostart: true, start: true }
        );
        let quiet = parsed(&["--dir", "D:/x y", "--no-autostart", "--no-start"]).unwrap();
        assert_eq!((quiet.dir, quiet.autostart, quiet.start), (PathBuf::from("D:/x y"), false, false));
    }

    #[test]
    fn a_switch_names_the_tree_and_may_name_node_and_consent() {
        let switch = parsed(&["--from-node", "D:/src/bt", "--node", "C:/n/node.exe", "--yes"]).unwrap();
        assert_eq!((switch.from_node, switch.node, switch.yes), (Some("D:/src/bt".into()), PathBuf::from("C:/n/node.exe"), true));
        assert!(!parsed(&["--from-node", "t"]).unwrap().yes, "consent is never assumed");
    }

    #[test]
    fn what_does_not_fit_is_a_usage_error() {
        for args in [
            &["--dir"][..],
            &["--from-node"],
            &["--from-node", ""],
            &["--config", "x"],
            &["--force"],
            &["--from-node", "t", "--no-start"],
            &["--from-node", "t", "--no-autostart"],
            &["--node", "n"],
        ] {
            assert!(parsed(args).is_err(), "{args:?}");
        }
        // The consent to stop a running version goes with an install that
        // is brought up, too (FR-21).
        assert!(parsed(&["--yes"]).unwrap().yes);
    }

    // Unix: the question is only asked there, and the command lines are
    // that system's (on Windows `<tree>\src\tray.js` is what is looked for).
    #[cfg(unix)]
    #[test]
    fn only_a_process_that_runs_the_trees_server_is_the_node_version() {
        let trees = [PathBuf::from("/Users/x y/tools/browser-terminal")];
        let yes = |line: &str| runs_node_server(line, &trees);
        assert!(yes("/opt/homebrew/bin/node /Users/x y/tools/browser-terminal/src/tray.js --config /Users/x y/Library/Application Support/browser-terminal/config.toml"));
        assert!(yes("node /Users/x y/tools/browser-terminal/src/server.js"));
        // Another tree, another script, the path only as a prefix or as
        // the program itself, nothing.
        assert!(!yes("node /Users/x y/tools/other/src/tray.js"));
        assert!(!yes("node /Users/x y/tools/browser-terminal/src/update-core.js"));
        assert!(!yes("node /Users/x y/tools/browser-terminal/src/tray.js.bak"));
        assert!(!yes("vim notes-about-/Users/x y/tools/browser-terminal/src/tray.js"));
        assert!(!yes("/Users/x y/tools/browser-terminal/src/tray.js"));
        assert!(!yes(""));
        // The tree as the system resolves it counts as well.
        let both = [PathBuf::from("/tmp/t"), PathBuf::from("/private/tmp/t")];
        assert!(runs_node_server("node /private/tmp/t/src/tray.js --config c", &both));
    }

    #[test]
    fn the_default_place_is_per_user_and_is_not_the_config_directory() {
        let dir = default_dir();
        assert_eq!(dir.file_name().unwrap(), "browser-terminal");
        assert_ne!(Some(dir.as_path()), config::default_config_path().parent());
    }
}
