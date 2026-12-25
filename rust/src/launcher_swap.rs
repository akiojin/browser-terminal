//! Replacing the launcher's entry binaries (BT-001 FR-9; spike S4).
//!
//! A normal update never touches the entries. This is the explicit command
//! that does, one entry at a time. On Windows, with its two entries, that
//! means: at every moment — also when the command is killed half-way — at
//! least one entry still starts the product. Unix has the one entry `bt`:
//! between its rename and the end of the copy there is none, and a command
//! killed there leaves none until the replacement is run again or the
//! product is started, either one directly from its slot
//! (`<install>/slots/<slot>/browser-terminal`).
//!
//! For one entry `X` with sibling `Y` (the procedure S4 proved, with the
//! three rules it added):
//!
//! ```text
//! 0. refuse while Y.old exists or Y does not start the product      (rule 3)
//! 1. if X.old exists — an earlier replacement of X was interrupted: (rule 2)
//!      X is the new build and starts the product -> remove X.old, done
//!      otherwise -> remove X, rename X.old back to X, and go on
//! 2. rename X -> X.old
//! 3. copy the new build to X, flushed
//! 4. start the product through X (launch probe); if that fails:
//!      note the refusal (X.refused), remove X (if it cannot be removed
//!      because it is running: rename it to X.rejected), rename X.old
//!      back to X, drop the note, fail
//! 5. remove X.old; if the system refuses — the old entry is still
//!    running, which is the normal case for the entry this command was
//!    started through — the replacement is complete and the removal is
//!    left to a later start                                          (rule 1)
//! ```
//!
//! What the files say after an interruption: `X.old` present means a
//! replacement of X did not finish, and `X.old` is always the complete
//! earlier build; X itself is then missing, partial, or the complete new
//! build. A new build that was refused in step 4 is never left as X: so an
//! X next to an `X.old` is a build nobody has refused. [`recover`] is rule 2
//! at the product's start, where there is no new build at hand: an X that
//! starts the product is kept, anything else is put back. Should a refused
//! build ever be impossible to move away, the note `X.refused` stays, and
//! with it nothing keeps that X: it is put back as soon as that works.
//! `X.rejected`, `X.rejected.1`, … are rubbish, removed when they can be.
//!
//! One replacement or recovery at a time: both hold a lock on
//! `launcher-swap.lock` in the install directory (the file stays; it is
//! empty and nothing decides by its presence).

use crate::install::ProbeReport;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub const LOCK_FILE: &str = "launcher-swap.lock";
const OLD_SUFFIX: &str = ".old";
const REJECTED_SUFFIX: &str = ".rejected";
const REFUSED_SUFFIX: &str = ".refused";

/// The points between the steps, where a replacement can be cut off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    BeforeRename,
    AfterRename,
    MidCopy,
    AfterCopy,
    AfterVerify,
}

impl Stage {
    pub const ALL: [Stage; 5] = [Stage::BeforeRename, Stage::AfterRename, Stage::MidCopy, Stage::AfterCopy, Stage::AfterVerify];

    pub fn name(self) -> &'static str {
        match self {
            Stage::BeforeRename => "before-rename",
            Stage::AfterRename => "after-rename",
            Stage::MidCopy => "mid-copy",
            Stage::AfterCopy => "after-copy",
            Stage::AfterVerify => "after-verify",
        }
    }
}

/// Starts the product through an entry binary and returns its answer, or
/// why there was none ([`crate::install::probe_entry`]).
pub type Probe<'a> = &'a dyn Fn(&Path) -> Result<ProbeReport, String>;

pub struct Swap<'a> {
    pub install: &'a Path,
    /// The directory holding the new build of every entry.
    pub new_builds: &'a Path,
    /// The entries' file names (`layout::ENTRY_FILES`).
    pub entries: &'a [&'a str],
    /// If given, the launcher version the new entries must report.
    pub expect_version: Option<&'a str>,
    pub probe: Probe<'a>,
    /// Called at every stage with the entry's name; `false` stops the
    /// replacement right there, with the files as they are — what a kill
    /// at that point leaves. Tests only; otherwise always `true`.
    pub at: &'a dyn Fn(&str, Stage) -> bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The new build was put in place and starts the product.
    Replaced,
    /// The entry already was the new build; nothing was touched.
    AlreadyCurrent,
    /// An earlier, interrupted replacement had got as far as a working new
    /// build; its leftover was dealt with.
    Finished,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub change: Change,
    /// The old file could not be removed yet (it is still running). The
    /// replacement is complete; a later start removes the file.
    pub old_file_pending: bool,
    /// The launcher version the entry reported, where it was asked.
    pub launcher_version: Option<String>,
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.change {
            Change::Replaced => "replaced",
            Change::AlreadyCurrent => "already the new build",
            Change::Finished => "an earlier replacement had completed; finished it",
        })?;
        if let Some(version) = &self.launcher_version {
            write!(f, " (launcher v{version})")?;
        }
        if self.old_file_pending {
            f.write_str("; the old file is still in use and will be removed at a later start")?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum SwapError {
    /// Another replacement or recovery holds the lock.
    Busy,
    /// The new build of an entry is missing or empty. Nothing was touched.
    NewBuild { entry: String, error: String },
    /// Rule 3: the sibling has an unfinished replacement.
    SiblingPending { sibling: String },
    /// Rule 3: the sibling does not start the product.
    SiblingBroken { sibling: String, why: String },
    Io { step: &'static str, error: io::Error },
    /// The new build did not start the product (or reported another
    /// version). `restored`: the earlier build is back in place.
    NotVerified { why: String, restored: bool },
    /// Cut off by `Swap::at`.
    Stopped,
}

impl fmt::Display for SwapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SwapError::Busy => f.write_str("another launcher replacement is in progress"),
            SwapError::NewBuild { entry, error } => write!(f, "the new build of {entry} cannot be used: {error}"),
            SwapError::SiblingPending { sibling } => {
                write!(f, "{sibling}{OLD_SUFFIX} exists: the replacement of {sibling} has to finish first")
            }
            SwapError::SiblingBroken { sibling, why } => {
                write!(f, "{sibling} does not start the product ({why}); it is the only other entry, so this one is not touched")
            }
            SwapError::Io { step, error } => write!(f, "{step}: {error}"),
            SwapError::NotVerified { why, restored: true } => {
                write!(f, "the new build did not start the product ({why}); the earlier build is back in place")
            }
            SwapError::NotVerified { why, restored: false } => {
                write!(f, "the new build did not start the product ({why}), and the earlier build could NOT be put back")
            }
            SwapError::Stopped => f.write_str("stopped"),
        }
    }
}

fn io_at(step: &'static str) -> impl Fn(io::Error) -> SwapError {
    move |error| SwapError::Io { step, error }
}

fn with_suffix(entry: &Path, suffix: &str) -> PathBuf {
    let mut name = entry.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn old_of(entry: &Path) -> PathBuf {
    with_suffix(entry, OLD_SUFFIX)
}

/// Take the entry at `path` out of the way: remove it, or — a running
/// program cannot be removed on Windows, but it can be renamed — move it
/// to `<entry>.rejected`.
/// An earlier `.rejected` may itself still be running: then the next free
/// name of `<entry>.rejected.1`, `.2`, … is used.
fn take_out(path: &Path) -> io::Result<()> {
    let Err(refused) = remove_if_present(path) else { return Ok(()) };
    let first = with_suffix(path, REJECTED_SUFFIX);
    let names = std::iter::once(first.clone()).chain((1..100).map(|n| with_suffix(&first, &format!(".{n}"))));
    for rejected in names {
        let _ = fs::remove_file(&rejected);
        if fs::symlink_metadata(&rejected).is_err() && fs::rename(path, &rejected).is_ok() {
            return Ok(());
        }
    }
    Err(refused)
}

/// Remove the `.rejected` files that can be removed by now.
fn remove_rejected(install: &Path, entries: &[&str]) {
    let Ok(listing) = fs::read_dir(install) else { return };
    for file in listing.flatten() {
        let name = file.file_name();
        let name = name.to_string_lossy();
        if entries.iter().any(|entry| name.strip_prefix(entry).is_some_and(|rest| rest.starts_with(REJECTED_SUFFIX))) {
            let _ = fs::remove_file(file.path());
        }
    }
}

/// The lock. Released when dropped — and by the system when the process
/// ends, however it ends.
struct Lock(fs::File);

impl Drop for Lock {
    /// Unlocked, not only closed. On Unix the lock belongs to the open
    /// file, and a child process forked while it was held has a copy of
    /// the descriptor until it execs: closing ours alone would leave the
    /// lock held for that moment, and the next replacement would be
    /// turned away as `Busy` (seen in the tests, which run beside others
    /// that start processes).
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn lock(install: &Path) -> Result<Lock, SwapError> {
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(install.join(LOCK_FILE))
        .map_err(io_at("opening the lock file"))?;
    match file.try_lock() {
        Ok(()) => Ok(Lock(file)),
        Err(fs::TryLockError::WouldBlock) => Err(SwapError::Busy),
        Err(fs::TryLockError::Error(error)) => Err(SwapError::Io { step: "locking", error }),
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn read_new_build(swap: &Swap, entry: &str) -> Result<Vec<u8>, SwapError> {
    let unusable = |error: String| SwapError::NewBuild { entry: entry.to_string(), error };
    let path = swap.new_builds.join(entry);
    let bytes = fs::read(&path).map_err(|e| unusable(format!("{}: {e}", path.display())))?;
    if bytes.is_empty() {
        return Err(unusable(format!("{} is empty", path.display())));
    }
    Ok(bytes)
}

/// The probe's answer, checked against the expected launcher version.
fn verify(swap: &Swap, entry: &Path) -> Result<String, String> {
    let report = (swap.probe)(entry)?;
    let version = report.launch.map(|l| l.launcher_version).unwrap_or_default();
    match swap.expect_version {
        Some(expected) if expected != version => Err(format!("it reports launcher v{version}, not v{expected}")),
        _ => Ok(version),
    }
}

/// Replace every entry, one at a time. An entry whose replacement was
/// interrupted earlier goes first; then the order of `swap.entries`.
/// Returns what was done, and the entry that stopped it, if one did —
/// nothing after that entry is touched.
pub fn replace_all(swap: &Swap) -> (Vec<(String, Outcome)>, Option<(String, SwapError)>) {
    let mut done = Vec::new();
    // Everything that can refuse the whole command comes first.
    let mut builds = Vec::new();
    for entry in swap.entries {
        match read_new_build(swap, entry) {
            Ok(bytes) => builds.push((*entry, bytes)),
            Err(e) => return (done, Some((entry.to_string(), e))),
        }
    }
    let _lock = match lock(swap.install) {
        Ok(lock) => lock,
        Err(e) => return (done, Some((swap.entries.first().copied().unwrap_or_default().to_string(), e))),
    };
    remove_rejected(swap.install, swap.entries);
    builds.sort_by_key(|(entry, _)| !old_of(&swap.install.join(entry)).exists());
    for (entry, new_build) in &builds {
        match replace_locked(swap, entry, new_build) {
            Ok(outcome) => done.push((entry.to_string(), outcome)),
            Err(e) => return (done, Some((entry.to_string(), e))),
        }
    }
    (done, None)
}

/// Replace one entry.
pub fn replace_entry(swap: &Swap, entry: &str) -> Result<Outcome, SwapError> {
    let new_build = read_new_build(swap, entry)?;
    let _lock = lock(swap.install)?;
    replace_locked(swap, entry, &new_build)
}

fn replace_locked(swap: &Swap, entry: &str, new_build: &[u8]) -> Result<Outcome, SwapError> {
    let path = swap.install.join(entry);
    let old = old_of(&path);
    let stage = |stage: Stage| if (swap.at)(entry, stage) { Ok(()) } else { Err(SwapError::Stopped) };
    let is_new_build = || fs::read(&path).is_ok_and(|bytes| bytes == new_build);

    // 0. The sibling must be whole and working: it is what still starts
    //    the product while this entry is being replaced.
    for sibling in swap.entries.iter().filter(|other| **other != entry) {
        let sibling_path = swap.install.join(sibling);
        if old_of(&sibling_path).exists() {
            return Err(SwapError::SiblingPending { sibling: sibling.to_string() });
        }
        if let Err(why) = (swap.probe)(&sibling_path) {
            return Err(SwapError::SiblingBroken { sibling: sibling.to_string(), why });
        }
    }

    // 1. An earlier replacement of this entry did not finish.
    let refused = with_suffix(&path, REFUSED_SUFFIX);
    if old.exists() {
        // (A build noted as refused is never finished, only undone.)
        if !refused.exists() && is_new_build() {
            if let Ok(version) = verify(swap, &path) {
                let old_file_pending = remove_if_present(&old).is_err();
                return Ok(Outcome { change: Change::Finished, old_file_pending, launcher_version: Some(version) });
            }
        }
        take_out(&path).map_err(io_at("removing the unfinished entry"))?;
        fs::rename(&old, &path).map_err(io_at("putting the earlier build back"))?;
        let _ = fs::remove_file(&refused);
    } else if is_new_build() {
        // The same bytes are not enough: it must also start the product
        // and be the expected version. If it does not, it goes through the
        // whole procedure like any other build (which puts a fresh copy
        // in place, or refuses the new build for what it is).
        if let Ok(version) = verify(swap, &path) {
            return Ok(Outcome { change: Change::AlreadyCurrent, old_file_pending: false, launcher_version: Some(version) });
        }
    }

    // 2. Move the current build aside. A running entry can be renamed.
    stage(Stage::BeforeRename)?;
    let had_old = match fs::rename(&path, &old) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(io_at("renaming the entry aside")(e)),
    };
    stage(Stage::AfterRename)?;

    // From here on a failure puts the earlier build back.
    // The refused build never stays in place (`take_out`).
    let put_back = || take_out(&path).is_ok() && (!had_old || fs::rename(&old, &path).is_ok());

    // 3. The new build, flushed to disk.
    let copied = (|| {
        let mut file = fs::File::create(&path)?;
        let (first, rest) = new_build.split_at(new_build.len() / 2);
        file.write_all(first)?;
        if !(swap.at)(entry, Stage::MidCopy) {
            return Ok(false);
        }
        file.write_all(rest)?;
        file.sync_all()?;
        drop(file);
        fs::set_permissions(&path, fs::metadata(swap.new_builds.join(entry))?.permissions())?;
        Ok(true)
    })();
    match copied {
        Ok(true) => {}
        Ok(false) => return Err(SwapError::Stopped),
        Err(error) => {
            put_back();
            return Err(SwapError::Io { step: "copying the new build", error });
        }
    }
    stage(Stage::AfterCopy)?;

    // 4. It must start the product.
    let version = match verify(swap, &path) {
        Ok(version) => version,
        Err(why) => {
            // The note first: whatever happens next, nothing may keep
            // this build. It goes again once the earlier build is back.
            let _ = fs::File::create(&refused);
            let restored = put_back();
            if restored {
                let _ = fs::remove_file(&refused);
            }
            return Err(SwapError::NotVerified { why, restored });
        }
    };
    stage(Stage::AfterVerify)?;

    // 5. The old file goes — unless it is still running.
    let old_file_pending = had_old && remove_if_present(&old).is_err();
    Ok(Outcome { change: Change::Replaced, old_file_pending, launcher_version: Some(version) })
}

/// What [`recover`] did about one leftover `.old`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovered {
    /// The entry in place starts the product: the leftover was removed.
    Kept,
    /// As `Kept`, but the leftover is still in use; a later start removes it.
    KeptOldFilePending,
    /// The entry in place was missing or did not start the product: the
    /// earlier build is back. The replacement has to be run again.
    PutBack { why: String },
    Failed { error: String },
}

impl fmt::Display for Recovered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Recovered::Kept => f.write_str("an interrupted replacement had completed; removed the old file"),
            Recovered::KeptOldFilePending => {
                f.write_str("an interrupted replacement had completed; the old file is still in use and stays for now")
            }
            Recovered::PutBack { why } => {
                write!(f, "an interrupted replacement was undone ({why}); the earlier launcher is back — run the replacement again")
            }
            Recovered::Failed { error } => write!(f, "an interrupted replacement could not be undone: {error}"),
        }
    }
}

/// Rule 2 at the product's start: for every entry with a leftover `.old`,
/// keep the entry in place if it starts the product, otherwise put the
/// earlier build back. Returns what was done per entry (empty: nothing was
/// left over). `Err(Busy)`: a replacement is running right now — its
/// files are not leftovers.
pub fn recover(install: &Path, entries: &[&str], probe: Probe) -> Result<Vec<(String, Recovered)>, SwapError> {
    remove_rejected(install, entries);
    if !entries.iter().any(|entry| old_of(&install.join(entry)).exists()) {
        return Ok(Vec::new());
    }
    let _lock = lock(install)?;
    let mut done = Vec::new();
    for entry in entries {
        let path = install.join(entry);
        let old = old_of(&path);
        if !old.exists() {
            continue;
        }
        // A build that was refused is not asked again whether it starts.
        let refused = with_suffix(&path, REFUSED_SUFFIX);
        let starts = if refused.exists() { Err("the new build had been refused".to_string()) } else { probe(&path).map(drop) };
        let what = match starts {
            Ok(()) if remove_if_present(&old).is_ok() => Recovered::Kept,
            Ok(()) => Recovered::KeptOldFilePending,
            Err(why) => match take_out(&path).and_then(|()| fs::rename(&old, &path)) {
                Ok(()) => {
                    let _ = fs::remove_file(&refused);
                    Recovered::PutBack { why }
                }
                Err(e) => Recovered::Failed { error: e.to_string() },
            },
        };
        done.push((entry.to_string(), what));
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    //! The procedure over plain files and a stand-in probe: a file "starts
    //! the product" when its content is a whole `LAUNCHER <version>\n…`.
    //! The same procedure with real binaries: `tests/launcher_e2e.rs`.

    use super::*;
    use crate::install::LaunchInfo;
    use std::cell::RefCell;

    const ENTRIES: &[&str] = &["btw.exe", "bt.exe"];
    const TAIL: &str = "…the rest of the program…\n";

    fn build(version: &str) -> String {
        format!("LAUNCHER {version}\n{}", TAIL.repeat(20))
    }

    fn fake_probe(entry: &Path) -> Result<ProbeReport, String> {
        let text = fs::read_to_string(entry).map_err(|e| format!("it cannot be started: {e}"))?;
        let version = text.strip_prefix("LAUNCHER ").and_then(|rest| rest.split('\n').next()).filter(|_| text.ends_with(TAIL));
        let Some(version) = version else { return Err("it cannot be started: bad format".to_string()) };
        let launch = LaunchInfo {
            launcher_version: version.to_string(),
            entry: entry.file_stem().unwrap().to_string_lossy().into_owned(),
            id: "id".into(),
            slot: "a".into(),
            reason: "confirmed".into(),
        };
        Ok(ProbeReport { product_version: "0.5.0".into(), launch: Some(launch), waits_for_kept: true })
    }

    /// An install with both entries at L1 and a directory with the L2 builds.
    struct Rig {
        dir: PathBuf,
    }

    impl Rig {
        fn new() -> Rig {
            let dir = std::env::temp_dir().join(format!("bt-入口交換-{}", uuid::Uuid::new_v4().simple()));
            fs::create_dir_all(dir.join("install")).unwrap();
            fs::create_dir_all(dir.join("new")).unwrap();
            let rig = Rig { dir };
            for entry in ENTRIES {
                fs::write(rig.install().join(entry), build("L1")).unwrap();
                fs::write(rig.new_builds().join(entry), build("L2")).unwrap();
            }
            rig
        }

        fn install(&self) -> PathBuf {
            self.dir.join("install")
        }

        fn new_builds(&self) -> PathBuf {
            self.dir.join("new")
        }

        /// `bt.exe=L1 bt.exe.old=L1 btw.exe=partial`, the lock file left out.
        fn state(&self) -> String {
            let mut names: Vec<String> =
                fs::read_dir(self.install()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            let describe = |name: &String| {
                let text = fs::read_to_string(self.install().join(name)).unwrap();
                let what = match fake_probe(&self.install().join(name)) {
                    Ok(report) => report.launch.unwrap().launcher_version,
                    Err(_) if text.is_empty() => "empty".to_string(),
                    Err(_) => "partial".to_string(),
                };
                format!("{name}={what}")
            };
            names.iter().filter(|n| *n != LOCK_FILE).map(describe).collect::<Vec<_>>().join(" ")
        }

        fn starts(&self, entry: &str) -> bool {
            fake_probe(&self.install().join(entry)).is_ok()
        }

        fn swap_with<'a>(&'a self, install: &'a Path, new: &'a Path, at: &'a dyn Fn(&str, Stage) -> bool) -> Swap<'a> {
            Swap { install, new_builds: new, entries: ENTRIES, expect_version: Some("L2"), probe: &fake_probe, at }
        }

        fn replace_all(&self) -> (Vec<(String, Outcome)>, Option<(String, SwapError)>) {
            let (install, new) = (self.install(), self.new_builds());
            replace_all(&self.swap_with(&install, &new, &|_, _| true))
        }

        fn replace_entry(&self, entry: &str) -> Result<Outcome, SwapError> {
            let (install, new) = (self.install(), self.new_builds());
            replace_entry(&self.swap_with(&install, &new, &|_, _| true), entry)
        }

        /// Replace `entry`, cut off at `stage`.
        fn interrupt(&self, entry: &str, stage: Stage) {
            let (install, new) = (self.install(), self.new_builds());
            let at = move |e: &str, s: Stage| !(e == entry && s == stage);
            let result = replace_entry(&self.swap_with(&install, &new, &at), entry);
            assert!(matches!(result, Err(SwapError::Stopped)), "{result:?}");
        }

        fn recover(&self) -> Vec<(String, Recovered)> {
            recover(&self.install(), ENTRIES, &fake_probe).unwrap()
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn replaced(version: &str) -> Outcome {
        Outcome { change: Change::Replaced, old_file_pending: false, launcher_version: Some(version.to_string()) }
    }

    const BOTH_L1: &str = "bt.exe=L1 btw.exe=L1";
    const BOTH_L2: &str = "bt.exe=L2 btw.exe=L2";

    #[test]
    fn both_entries_are_replaced_one_at_a_time() {
        let rig = Rig::new();
        let seen = RefCell::new(Vec::new());
        let (install, new) = (rig.install(), rig.new_builds());
        let at = |entry: &str, stage: Stage| {
            seen.borrow_mut().push(format!("{entry} {} [{}]", stage.name(), rig.state()));
            true
        };
        let (done, failed) = replace_all(&rig.swap_with(&install, &new, &at));
        assert!(failed.is_none(), "{failed:?}");
        assert_eq!(done, [("btw.exe".to_string(), replaced("L2")), ("bt.exe".to_string(), replaced("L2"))]);
        assert_eq!(rig.state(), BOTH_L2);
        // The GUI entry first, then the console entry; and at every stage
        // the entry that is not being replaced is whole.
        assert_eq!(
            *seen.borrow(),
            [
                "btw.exe before-rename [bt.exe=L1 btw.exe=L1]",
                "btw.exe after-rename [bt.exe=L1 btw.exe.old=L1]",
                "btw.exe mid-copy [bt.exe=L1 btw.exe=partial btw.exe.old=L1]",
                "btw.exe after-copy [bt.exe=L1 btw.exe=L2 btw.exe.old=L1]",
                "btw.exe after-verify [bt.exe=L1 btw.exe=L2 btw.exe.old=L1]",
                "bt.exe before-rename [bt.exe=L1 btw.exe=L2]",
                "bt.exe after-rename [bt.exe.old=L1 btw.exe=L2]",
                "bt.exe mid-copy [bt.exe=partial bt.exe.old=L1 btw.exe=L2]",
                "bt.exe after-copy [bt.exe=L2 bt.exe.old=L1 btw.exe=L2]",
                "bt.exe after-verify [bt.exe=L2 bt.exe.old=L1 btw.exe=L2]",
            ]
        );
    }

    #[test]
    fn replacing_again_touches_nothing() {
        let rig = Rig::new();
        rig.replace_all();
        let (done, failed) = rig.replace_all();
        assert!(failed.is_none());
        let current = Outcome { change: Change::AlreadyCurrent, old_file_pending: false, launcher_version: Some("L2".into()) };
        assert_eq!(done, [("btw.exe".to_string(), current.clone()), ("bt.exe".to_string(), current)]);
        assert_eq!(rig.state(), BOTH_L2);
    }

    /// The files a kill at each stage leaves (S4 check 2).
    fn state_after_interrupt(entry: &str, stage: Stage) -> String {
        let other = if entry == "bt.exe" { "btw.exe" } else { "bt.exe" };
        let mut files = vec![format!("{other}=L1")];
        match stage {
            Stage::BeforeRename => files.push(format!("{entry}=L1")),
            Stage::AfterRename => files.push(format!("{entry}.old=L1")),
            Stage::MidCopy => files.extend([format!("{entry}=partial"), format!("{entry}.old=L1")]),
            Stage::AfterCopy | Stage::AfterVerify => files.extend([format!("{entry}=L2"), format!("{entry}.old=L1")]),
        }
        // As `state()` lists them: by file name.
        files.sort_by(|a, b| a.split('=').next().cmp(&b.split('=').next()));
        files.join(" ")
    }

    #[test]
    fn cut_off_at_any_stage_one_entry_still_starts_the_product_and_a_rerun_converges() {
        for entry in ENTRIES {
            let sibling = ENTRIES.iter().find(|e| *e != entry).unwrap();
            for stage in Stage::ALL {
                let rig = Rig::new();
                rig.interrupt(entry, stage);
                assert_eq!(rig.state(), state_after_interrupt(entry, stage), "{entry} {stage:?}");
                // The untouched sibling always works; the entry itself only
                // before the rename and once the copy is complete.
                assert!(rig.starts(sibling), "{entry} {stage:?}");
                assert_eq!(rig.starts(entry), !matches!(stage, Stage::AfterRename | Stage::MidCopy), "{entry} {stage:?}");

                // Rule 3: while this entry's replacement is unfinished, the
                // sibling is not touched.
                if stage != Stage::BeforeRename {
                    let refused = rig.replace_entry(sibling).unwrap_err();
                    assert!(matches!(&refused, SwapError::SiblingPending { sibling: s } if s == entry), "{refused}");
                    assert_eq!(rig.state(), state_after_interrupt(entry, stage), "{entry} {stage:?}");
                }

                // Running the command again finishes: the interrupted entry
                // first, then the other one.
                let (done, failed) = rig.replace_all();
                assert!(failed.is_none(), "{entry} {stage:?}: {failed:?}");
                assert_eq!(rig.state(), BOTH_L2, "{entry} {stage:?}");
                if stage != Stage::BeforeRename {
                    assert_eq!(done[0].0, *entry, "{entry} {stage:?}");
                    let finished = matches!(stage, Stage::AfterCopy | Stage::AfterVerify);
                    assert_eq!(done[0].1.change, if finished { Change::Finished } else { Change::Replaced }, "{entry} {stage:?}");
                }
                assert_eq!(done[1].1.change, Change::Replaced);
                // And once more: nothing left to do.
                assert!(rig.replace_all().0.iter().all(|(_, o)| o.change == Change::AlreadyCurrent));
            }
        }
    }

    #[test]
    fn recovery_at_start_keeps_a_working_entry_and_puts_back_anything_else() {
        for entry in ENTRIES {
            let other = ENTRIES.iter().find(|e| *e != entry).unwrap();
            for stage in Stage::ALL {
                let rig = Rig::new();
                rig.interrupt(entry, stage);
                let recovered = rig.recover();
                let (expected_state, expected): (String, Vec<Recovered>) = match stage {
                    Stage::BeforeRename => (BOTH_L1.to_string(), vec![]),
                    Stage::AfterRename | Stage::MidCopy => (BOTH_L1.to_string(), vec![]),
                    Stage::AfterCopy | Stage::AfterVerify => {
                        let mut files = [format!("{entry}=L2"), format!("{other}=L1")];
                        files.sort();
                        (files.join(" "), vec![Recovered::Kept])
                    }
                };
                assert_eq!(rig.state(), expected_state, "{entry} {stage:?}");
                match stage {
                    Stage::AfterRename | Stage::MidCopy => {
                        assert_eq!(recovered.len(), 1);
                        assert_eq!(recovered[0].0, *entry);
                        assert!(matches!(&recovered[0].1, Recovered::PutBack { why } if why.starts_with("it cannot be started")), "{recovered:?}");
                    }
                    _ => assert_eq!(recovered.iter().map(|(_, r)| r.clone()).collect::<Vec<_>>(), expected, "{entry} {stage:?}"),
                }
                // Both entries start the product again, nothing is left
                // over, a second recovery finds nothing — and the
                // replacement can be run to its end.
                assert!(rig.starts("bt.exe") && rig.starts("btw.exe"), "{entry} {stage:?}");
                assert!(rig.recover().is_empty());
                assert!(rig.replace_all().1.is_none());
                assert_eq!(rig.state(), BOTH_L2);
            }
        }
    }

    #[test]
    fn recovery_handles_every_leftover_it_finds() {
        // Not reachable through the procedure (rule 3), but files are files.
        let rig = Rig::new();
        fs::write(rig.install().join("bt.exe.old"), build("L0")).unwrap();
        fs::write(rig.install().join("btw.exe.old"), build("L0")).unwrap();
        fs::write(rig.install().join("btw.exe"), "LAUNCHER L1\nhalf").unwrap();
        let recovered = rig.recover();
        assert_eq!(recovered.len(), 2);
        assert_eq!(recovered[1], ("bt.exe".to_string(), Recovered::Kept));
        assert!(matches!(recovered[0], (ref e, Recovered::PutBack { .. }) if e == "btw.exe"));
        assert_eq!(rig.state(), "bt.exe=L1 btw.exe=L0");
    }

    #[test]
    fn a_sibling_that_does_not_start_the_product_stops_the_replacement() {
        for (entry, sibling) in [("bt.exe", "btw.exe"), ("btw.exe", "bt.exe")] {
            for broken in ["missing", "partial", "empty"] {
                let rig = Rig::new();
                let path = rig.install().join(sibling);
                match broken {
                    "missing" => fs::remove_file(&path).unwrap(),
                    "partial" => fs::write(&path, "LAUNCHER L1\nhal").unwrap(),
                    _ => fs::write(&path, "").unwrap(),
                }
                let before = rig.state();
                let refused = rig.replace_entry(entry).unwrap_err();
                assert!(matches!(&refused, SwapError::SiblingBroken { sibling: s, .. } if s == sibling), "{refused}");
                assert_eq!(rig.state(), before, "the working entry was touched");
                assert!(rig.starts(entry));
            }
        }
    }

    #[test]
    fn a_new_build_that_does_not_start_the_product_is_taken_out_again() {
        let rig = Rig::new();
        fs::write(rig.new_builds().join("btw.exe"), "LAUNCHER L2\ncut sho").unwrap();
        let (done, failed) = rig.replace_all();
        assert!(done.is_empty());
        let (entry, error) = failed.unwrap();
        assert_eq!(entry, "btw.exe");
        assert!(matches!(&error, SwapError::NotVerified { restored: true, .. }), "{error}");
        assert!(error.to_string().ends_with("the earlier build is back in place"), "{error}");
        // Nothing changed, nothing left over; bt.exe was never reached.
        assert_eq!(rig.state(), BOTH_L1);
    }

    #[test]
    fn a_new_build_of_another_version_than_expected_is_taken_out_again() {
        let rig = Rig::new();
        fs::write(rig.new_builds().join("btw.exe"), build("L3")).unwrap();
        let (_, failed) = rig.replace_all();
        let (_, error) = failed.unwrap();
        assert!(matches!(&error, SwapError::NotVerified { why, restored: true } if why == "it reports launcher vL3, not vL2"), "{error}");
        assert_eq!(rig.state(), BOTH_L1);
    }

    /// The entry in place and the "new" build are the same bytes — but not
    /// the version that was asked for. Same bytes are not a success.
    #[test]
    fn an_entry_identical_to_a_new_build_of_the_wrong_version_is_not_a_success() {
        let rig = Rig::new();
        for entry in ENTRIES {
            fs::write(rig.new_builds().join(entry), build("L1")).unwrap();
        }
        let (done, failed) = rig.replace_all();
        assert!(done.is_empty(), "{done:?}");
        let (_, error) = failed.unwrap();
        assert!(matches!(&error, SwapError::NotVerified { why, restored: true } if why == "it reports launcher vL1, not vL2"), "{error}");
        assert_eq!(rig.state(), BOTH_L1);
    }

    /// The entry in place has the new build's bytes but does not start the
    /// product (here: the probe refuses it; on Unix, a lost permission to
    /// execute). It is put in place afresh, not reported as fine.
    #[test]
    fn an_entry_identical_to_the_new_build_that_does_not_start_is_replaced() {
        let rig = Rig::new();
        rig.replace_all();
        let refused = std::cell::Cell::new(true);
        let probe = |entry: &Path| {
            if entry.ends_with("bt.exe") && refused.replace(false) {
                return Err("it cannot be started: Permission denied".to_string());
            }
            fake_probe(entry)
        };
        let (install, new) = (rig.install(), rig.new_builds());
        let swap = Swap { install: &install, new_builds: &new, entries: ENTRIES, expect_version: Some("L2"), probe: &probe, at: &|_, _| true };
        assert_eq!(replace_entry(&swap, "bt.exe").unwrap(), replaced("L2"));
        assert_eq!(rig.state(), BOTH_L2);
    }

    /// A refused build that could not be moved away (so: X, X.old and the
    /// note). It starts the product — and is still not kept, neither by
    /// the recovery at a start nor by a later replacement.
    #[test]
    fn a_build_noted_as_refused_is_never_kept() {
        for by_replacement in [false, true] {
            let rig = Rig::new();
            fs::rename(rig.install().join("bt.exe"), rig.install().join("bt.exe.old")).unwrap();
            fs::write(rig.install().join("bt.exe"), build("L2")).unwrap();
            fs::write(rig.install().join("bt.exe.refused"), "").unwrap();
            if by_replacement {
                // (The new build offered now is the very same L2.)
                assert!(rig.replace_all().1.is_none());
                assert_eq!(rig.state(), BOTH_L2);
            } else {
                let why = "the new build had been refused".to_string();
                assert_eq!(rig.recover(), [("bt.exe".to_string(), Recovered::PutBack { why })]);
                assert_eq!(rig.state(), BOTH_L1);
            }
        }
    }

    /// The name `.rejected` is taken and cannot be freed (here: a directory
    /// that is not empty; on Windows, an earlier refused build still
    /// running): the next name is used.
    #[test]
    fn a_second_build_is_taken_out_while_the_first_rejected_one_is_still_there() {
        let rig = Rig::new();
        let entry = rig.install().join("bt.exe");
        let taken = rig.install().join("bt.exe.rejected");
        fs::create_dir(&taken).unwrap();
        fs::write(taken.join("in use"), "").unwrap();
        // An entry that cannot be removed, but renamed: a directory too.
        fs::remove_file(&entry).unwrap();
        fs::create_dir(&entry).unwrap();
        fs::write(entry.join("in use"), "").unwrap();
        take_out(&entry).unwrap();
        assert!(!entry.exists() && taken.join("in use").exists());
        assert!(rig.install().join("bt.exe.rejected.1").join("in use").exists());
    }

    #[test]
    fn rejected_leftovers_are_removed_when_they_can_be() {
        let rig = Rig::new();
        fs::write(rig.install().join("bt.exe.rejected"), build("L9")).unwrap();
        assert!(rig.recover().is_empty());
        assert_eq!(rig.state(), BOTH_L1);
        fs::write(rig.install().join("btw.exe.rejected"), build("L9")).unwrap();
        fs::write(rig.install().join("bt.exe.rejected.3"), build("L9")).unwrap();
        assert!(rig.replace_all().1.is_none());
        assert_eq!(rig.state(), BOTH_L2);
    }

    #[test]
    fn a_missing_or_empty_new_build_refuses_the_whole_command() {
        for (entry, make_unusable) in [("bt.exe", true), ("bt.exe", false), ("btw.exe", true)] {
            let rig = Rig::new();
            let path = rig.new_builds().join(entry);
            if make_unusable {
                fs::remove_file(&path).unwrap();
            } else {
                fs::write(&path, "").unwrap();
            }
            let (done, failed) = rig.replace_all();
            assert!(done.is_empty());
            let (failed_entry, error) = failed.unwrap();
            assert_eq!(failed_entry, entry);
            assert!(matches!(error, SwapError::NewBuild { .. }), "{error}");
            // Not even the entry whose new build is fine was touched.
            assert_eq!(rig.state(), BOTH_L1);
        }
    }

    #[test]
    fn an_entry_that_is_missing_altogether_is_put_in_place() {
        let rig = Rig::new();
        fs::remove_file(rig.install().join("bt.exe")).unwrap();
        // btw.exe cannot be replaced while bt.exe does not work (rule 3)…
        assert!(matches!(rig.replace_entry("btw.exe"), Err(SwapError::SiblingBroken { .. })));
        // …so the missing one is put in place first.
        assert_eq!(rig.replace_entry("bt.exe").unwrap(), replaced("L2"));
        assert_eq!(rig.replace_entry("btw.exe").unwrap(), replaced("L2"));
        assert_eq!(rig.state(), BOTH_L2);
    }

    #[test]
    fn only_one_replacement_or_recovery_runs_at_a_time() {
        let rig = Rig::new();
        rig.interrupt("bt.exe", Stage::MidCopy);
        let before = rig.state();
        let held = lock(&rig.install()).unwrap();
        assert!(matches!(rig.replace_entry("bt.exe"), Err(SwapError::Busy)));
        let (done, failed) = rig.replace_all();
        assert!(done.is_empty() && matches!(failed, Some((_, SwapError::Busy))));
        // A product that starts during a replacement leaves its files alone.
        assert!(matches!(recover(&rig.install(), ENTRIES, &fake_probe), Err(SwapError::Busy)));
        assert_eq!(rig.state(), before);
        drop(held);
        assert_eq!(rig.recover().len(), 1);
        assert_eq!(rig.state(), BOTH_L1);
    }

    #[test]
    fn recovery_without_leftovers_does_nothing_and_needs_no_lock() {
        let rig = Rig::new();
        let _held = lock(&rig.install()).unwrap();
        assert!(recover(&rig.install(), ENTRIES, &|_: &Path| panic!("nothing to probe")).unwrap().is_empty());
        assert_eq!(rig.state(), BOTH_L1);
    }

    #[test]
    fn outcomes_read_as_sentences() {
        let pending = Outcome { change: Change::Replaced, old_file_pending: true, launcher_version: Some("0.5.1".into()) };
        assert_eq!(pending.to_string(), "replaced (launcher v0.5.1); the old file is still in use and will be removed at a later start");
        assert_eq!(replaced("0.5.1").to_string(), "replaced (launcher v0.5.1)");
        let pending_sibling = SwapError::SiblingPending { sibling: "bt.exe".into() };
        assert_eq!(pending_sibling.to_string(), "bt.exe.old exists: the replacement of bt.exe has to finish first");
    }
}
