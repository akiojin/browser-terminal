//! The first rollout of PTY retention (BT-001 FR-16/17).
//!
//! Reserve `pty-supervisor/` in the data directory. A retaining writer must
//! publish it BEFORE creating the first holder and keep it until all holders,
//! their descendants and outstanding records have been accounted for. This
//! version has no common protocol with any holder. Even an empty directory,
//! a partial activation or an orphan record therefore defers the whole restore.
//! Looking only at the store would miss unsaved seats and persistence-off runs.

use crate::update::{journal, process::ProcessId};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const STATE: &str = "pty-supervisor";
/// In it, beside the seats: the recovery records (BT-003 FR-87).
pub const RECORDS: &str = "records";
const LOCK: &str = "bt-writer.lock";
const OWNER: &str = "bt-writer.json";

/// Resolve once so an alias cannot redirect subsequent store operations
/// away from the lock. A bare relative --config has an empty parent.
pub fn data_dir(dir: &Path) -> Result<PathBuf, String> {
    dir.join(".")
        .canonicalize()
        .map_err(|e| format!("cannot locate the data writer directory: {e}"))
}

/// Read-only, including during a trial. Only a positively absent state
/// permits this version's legacy restore. Never follow or remove a link.
pub fn check(dir: &Path) -> Result<(), String> {
    let path = dir.join(STATE);
    let reason = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && dir.is_dir() => return Ok(()),
        Err(e) => format!("cannot check PTY supervisor state: {e}"),
        Ok(_) => "this version cannot verify PTY supervisor state".to_owned(),
    };
    Err(format!(
        "restore deferred: {reason} at {}. Use the version that enabled PTY retention to check the sessions and complete shutdown before retrying. Do not delete the records.",
        path.display()
    ))
}

/// The acceptance on real machines (BT-008 FR-18 to FR-21), for each system on
/// its own. The record of the tests is in `spikes/291/ACCEPTANCE.md`. A system
/// that has not passed them is not named here, and nothing is kept there.
const ACCEPTED: bool = cfg!(any(windows, target_os = "macos"));

/// Whether this version has to do with terminals that a process of their own
/// keeps (BT-001 FR-14): it goes on with those that are left. Whether new ones
/// are kept is for [`enable::Rollout`] to say.
///
/// Not for a copy that is not installed: it could not start a holder, nor
/// tell whose the ones are that it finds. It is as a version that knows of
/// none: its own terminals end with it, and it holds where there are others.
pub fn keeps() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    (ACCEPTED && !compared() || asked_for()) && *INSTALLED.get_or_init(|| crate::install::current_install().is_some())
}

/// The comparison of the ways to keep a terminal (`spikes/291/comparison.rs`)
/// has a seat of its own, beside a server that keeps none.
fn compared() -> bool {
    cfg!(all(feature = "supervisor-lab", debug_assertions)) && std::env::var_os("BT_DEBUG_SUPERVISOR_RUN").is_some()
}

/// Only a build for the tests can be told to, before the acceptance.
fn asked_for() -> bool {
    let lab = cfg!(all(
        feature = "supervisor-lab",
        debug_assertions,
        any(windows, target_os = "macos")
    ));
    lab && std::env::var_os("BT_DEBUG_KEEP_TERMINALS").is_some_and(|v| v == "1")
}

/// Terminals that an earlier server left behind: whoever keeps its own can
/// look at them seat by seat (BT-003 FR-86), and nobody else may start
/// anything beside them.
pub fn left_behind(area: &Path) -> Result<(), String> {
    if keeps() {
        return Ok(());
    }
    check(area)
}

/// Whether there are terminals (or what is left of some) that no server ends
/// by going.
pub fn anything_kept(area: &Path) -> bool {
    area.join(STATE).exists()
}

/// The same, and nobody has asked them to end either: with a quit on record
/// they end by themselves (BT-005 FR-21). Where only files are left of them
/// there is nothing to go on. (What cannot be told counts as something.)
pub fn anything_goes_on(area: &Path) -> bool {
    let quit = || shutdown::requests(area).is_ok_and(|found| !found.readable.is_empty());
    #[cfg(any(windows, target_os = "macos"))]
    let over = || holder::left::nothing_runs(area).unwrap_or(false);
    #[cfg(not(any(windows, target_os = "macos")))]
    let over = || false;
    anything_kept(area) && !quit() && !over()
}

/// The system is ending this login, where it can be asked (Windows).
pub fn login_is_ending() -> bool {
    #[cfg(any(windows, target_os = "macos"))]
    return login::is_ending();
    #[cfg(not(any(windows, target_os = "macos")))]
    false
}

/// Ready and Commit must both reject unknown state in the real store. Who
/// keeps terminals asks every holder there is (BT-002 FR-46).
pub fn check_trial(area: &Path) -> Result<(), String> {
    #[cfg(any(windows, target_os = "macos"))]
    if keeps() {
        return holder::query::check_left(area);
    }
    check(area)?;
    #[cfg(all(
        feature = "supervisor-lab",
        debug_assertions,
        any(windows, target_os = "macos")
    ))]
    holder::check_fixture_trial(area)?;
    Ok(())
}

/// The same question of a restart, whose next host is of the same version. A
/// seat that is held stays that, and is no reason against it.
pub fn check_successor(area: &Path) -> Result<(), String> {
    #[cfg(any(windows, target_os = "macos"))]
    if keeps() {
        return holder::query::check_place(area);
    }
    let _ = area;
    Ok(())
}

/// A final, read-only restore result for this serving (BT-003 FR-10/86).
/// Even an empty list can mean a hold: the store may be unavailable or
/// omit seats. Discard the plan, including all history and lock material.
#[derive(Default)]
pub struct RestoreHold(OnceLock<Vec<serde_json::Value>>);

impl RestoreHold {
    pub fn record(&self, why: &str, reading: Option<&crate::store::StoreReading>) {
        crate::log_warn!("{why}");
        self.0.get_or_init(|| {
            reading
                .into_iter()
                .flat_map(|r| &r.plan.sessions)
                .map(|s| {
                    serde_json::json!({
                        "id": s.id,
                        "name": s.name,
                        "user_name": s.user_name,
                        "restore_pending": true,
                        "alive": null,
                    })
                })
                .collect()
        });
    }

    pub fn sessions(&self) -> Option<&[serde_json::Value]> {
        self.0.get().map(Vec::as_slice)
    }
}

/// The resident owns this across tray Stop/Start and failed handovers.
/// A trial can share the cell, but cannot fill it before Commit.
#[derive(Default)]
pub struct Writer {
    held: OnceLock<(PathBuf, File)>,
    #[cfg(any(windows, target_os = "macos"))]
    ownership: std::sync::RwLock<holder::Ownership>,
    /// This process looks after what is kept, and serves nobody: for the
    /// terminals no bt is there (BT-005 FR-19).
    #[cfg(any(windows, target_os = "macos"))]
    aside: std::sync::atomic::AtomicBool,
}

impl Writer {
    /// The data directory, once this process has it.
    pub fn area(&self) -> Option<&Path> {
        self.held.get().map(|(dir, _)| dir.as_path())
    }

    /// `dir` is the resolved store directory, independent of the configured
    /// port, config file name, executable and install's host/trial locks.
    /// Lock failure refuses startup. After success the caller must check
    /// supervisor state separately, keeping ownership even during a hold.
    pub fn acquire(&self, dir: &Path) -> Result<(), String> {
        if let Some((held, _)) = self.held.get() {
            if held != dir {
                return Err(
                    "restore deferred: the writer's data directory changed; quit and start again"
                        .into(),
                );
            }
            return Ok(());
        }

        let path = dir.join(LOCK);
        let failed =
            |e: io::Error| format!("cannot take the data writer lock {}: {e}", path.display());
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        }
        let file = options.open(&path).map_err(failed)?;
        if !file.metadata().map_err(failed)?.is_file() {
            return Err(failed(io::Error::other("not a regular file")));
        }
        let description = dir.join(OWNER);
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::Error(e)) => return Err(failed(e)),
            Err(fs::TryLockError::WouldBlock) => {
                let who = owner(&description)
                    .ok()
                    .flatten()
                    .filter(ProcessId::is_running)
                    .map_or_else(|| "unknown PID".into(), |id| format!("PID {}", id.pid));
                return Err(format!(
                    "another data writer ({who}) holds {}. Quit that instance explicitly before retrying.",
                    path.display()
                ));
            }
        }
        // Windows prevents other processes from reading an exclusively
        // locked file. Keep the advisory identity separate on both systems.
        // An existing unrecognized file could even be a user's --config.
        // A diagnostic failure must never decide ownership.
        if owner(&description).is_ok() {
            let identity =
                serde_json::to_vec(&ProcessId::current()).expect("numeric process identity");
            let _ = journal::write_atomically(&description, &identity);
        }
        self.held
            .set((dir.to_owned(), file))
            .map_err(|_| "the data writer was already acquired".to_owned())
    }
}

/// Only for the message on contention. Stale metadata never grants access,
/// prevents a restart or authorizes stopping another process.
fn owner(path: &Path) -> io::Result<Option<ProcessId>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(m) if !m.is_file() || m.len() > 256 => {
            return Err(io::Error::other("unrecognized writer description"))
        }
        Ok(_) => {}
    }
    let id = serde_json::from_reader(File::open(path)?.take(256))?;
    Ok(Some(id))
}

// BT-003 FR-87..89. The output that a holder keeps for the next host, and
// the positions both sides prove to each other. Nothing here gives the
// product a seat before the rollout gates have been met.
pub mod output;
pub mod replay;
// Files and decisions only (BT-005 FR-21).
pub mod shutdown;
// What a manual rollback asks and ends first (BT-002 FR-48).
#[cfg(any(test, windows, target_os = "macos", all(debug_assertions, feature = "supervisor-lab")))]
pub mod rollback;

// BT-009 FR-51/52. Only for the tabs whose PTY a holder keeps.
pub mod terminal;

// No ordinary startup or restore path calls the holder controller.
#[cfg(any(windows, target_os = "macos"))]
pub mod enable;
#[cfg(any(windows, target_os = "macos"))]
pub mod holder;
#[cfg(any(windows, target_os = "macos"))]
pub mod host;
// BT-005 FR-22. A holder watches its login only where its host says so, and
// no host does before that is proven on a real computer (`watches_login`).
#[cfg(any(test, windows, target_os = "macos"))]
pub mod login;

/// Whether holders that this process starts end with their login (BT-005
/// FR-22). Where bt keeps terminals they do: a login's end that is not noticed
/// leaves programs behind. Before that only a build for the comparison can be
/// told to.
#[cfg(any(windows, target_os = "macos"))]
fn watches_login() -> bool {
    ACCEPTED || cfg!(all(feature = "supervisor-lab", debug_assertions))
        && std::env::var_os("BT_DEBUG_WATCH_LOGIN").is_some_and(|v| v == "1")
}
pub mod identity;

// `bt supervisor …` (BT-006 FR-30).
pub mod cli;
#[cfg(any(windows, target_os = "macos"))]
mod operate;
#[cfg(any(windows, target_os = "macos"))]
mod secret;

#[cfg(all(
    feature = "supervisor-lab",
    debug_assertions,
    any(windows, target_os = "macos")
))]
#[path = "../spikes/291/save_probe.rs"]
pub mod save_probe;

#[cfg(all(
    test,
    debug_assertions,
    feature = "supervisor-lab",
    target_os = "macos"
))]
#[path = "../spikes/291/spool.rs"]
mod spool;

#[cfg(all(test, not(feature = "supervisor-lab")))]
mod tests {
    /// BT-001 FR-15: there is no place for a holder beside a program that is
    /// not installed (as this one).
    #[test]
    fn a_copy_that_is_not_installed_keeps_nothing() {
        assert!(!super::keeps());
    }
}
