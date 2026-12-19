//! FR-18 item 4b. Only enabled by a recorded Quit of a disposable install.
use crate::{
    disk::DiskQueue,
    update::{journal::write_atomically, process::ProcessId},
};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};

static REQUEST: OnceLock<PathBuf> = OnceLock::new();
static FINAL: OnceLock<PathBuf> = OnceLock::new();
static FIXTURE: OnceLock<(PathBuf, Instant)> = OnceLock::new();

pub fn arm(dir: &Path) {
    if dir.join("pause-during-save").is_file() {
        let _ = FIXTURE.set((dir.to_owned(), Instant::now()));
    }
}

// Keep the last committed index distinguishable from the final snapshot.
// Never defer the shutdown save or alter either file on disk.
pub(crate) fn defer() -> bool {
    FINAL.get().is_none()
        && FIXTURE.get().is_some_and(|(dir, start)| {
            start.elapsed() < Duration::from_secs(90)
                && dir.join("pause-during-save").is_file()
                && dir.join("defer-until-quit").is_file()
                && !dir.join("abort").exists()
        })
}

pub fn requested(dir: &Path) {
    let _ = REQUEST.set(dir.to_owned());
}

pub(crate) fn begin(disk: &DiskQueue) {
    if let Some(dir) = REQUEST.get() {
        // A queued save could absorb the final snapshot. Drain earlier
        // writes while the actor owns shutdown, then arm only its save.
        disk.flush();
        let _ = FINAL.set(dir.clone());
    }
}

pub(crate) fn before_index_swap(tmp: &Path) {
    let Some(dir) = FINAL.get() else { return };
    let gate = dir.join("pause-during-save");
    if !gate.is_file()
        || tmp.parent().and_then(|p| p.canonicalize().ok()).as_deref() != dir.parent()
    {
        return;
    }
    let pid = serde_json::to_vec(&ProcessId::current()).unwrap();
    if write_atomically(&dir.join("during-save"), &pid).is_err() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while gate.is_file() && !dir.join("abort").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}
