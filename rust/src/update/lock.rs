//! The two locks that say who is alive (BT-002 FR-22).
//!
//! * the **trial lock** — a candidate holds it from its start to its end;
//! * the **host lock** — a product in ordinary service holds it.
//!
//! Both are locks on files, held by an open handle: when the process ends,
//! however it ends, the system lets go. Nothing is written to say "I am
//! running", so nothing stale is ever read.
//!
//! What follows from them at an ordinary start:
//!
//! * the trial lock is held → a trial is under way. The starting product
//!   does nothing and leaves ([`Start::Withdraw`]).
//! * neither lock is held → nobody is alive; a run the record still shows
//!   as open was abandoned and may be closed as failed
//!   ([`Start::Serve`] with `nobody_was_alive`). Only then: while either
//!   lock is held, an open run is somebody's.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use super::stage::UPDATE_DIR;

pub const TRIAL_LOCK: &str = "trial.lock";
pub const HOST_LOCK: &str = "host.lock";

/// A lock that is held for as long as this value lives.
#[derive(Debug)]
pub struct Held {
    _file: File,
    pub name: &'static str,
}

fn open(install: &Path, name: &str) -> io::Result<File> {
    let dir = install.join(UPDATE_DIR);
    fs::create_dir_all(&dir)?;
    fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(name))
}

/// Take the lock `name`; `Ok(None)`: someone else holds it.
fn try_take(install: &Path, name: &'static str) -> io::Result<Option<Held>> {
    let file = open(install, name)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Held { _file: file, name })),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// A candidate's first act: the trial lock, kept until the trial is over
/// — it serves as the host, or it has given up.
/// `Ok(None)`: another candidate is on trial; this one does not start.
///
/// (An ordinary start asks "is a trial under way?" by taking this lock
/// for an instant; a candidate that meets that instant asks again.)
pub fn begin_trial(install: &Path) -> io::Result<Option<Held>> {
    for _ in 0..5 {
        if let Some(held) = try_take(install, TRIAL_LOCK)? {
            return Ok(Some(held));
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    Ok(None)
}

/// A candidate that has committed goes into ordinary service: the host
/// lock, taken before it lets go of the trial lock. `Ok(None)`: the
/// predecessor still holds it — it has not gone yet.
pub fn become_host(install: &Path) -> io::Result<Option<Held>> {
    try_take(install, HOST_LOCK)
}

/// What an ordinary start finds.
#[derive(Debug)]
pub enum Start {
    /// A trial is under way: do nothing and leave.
    Withdraw,
    /// Another product is in service here already.
    AlreadyServing,
    /// Go on. `nobody_was_alive`: neither lock was held when this process
    /// came — open runs in the record were abandoned.
    Serve { host: Held, nobody_was_alive: bool },
}

/// An ordinary start of the product from an install.
pub fn ordinary_start(install: &Path) -> io::Result<Start> {
    // The trial lock is only looked at, never kept: taking it for a moment
    // and letting go is how "is it held?" is asked.
    // Others look the same way, so for an instant it can be one of them.
    let Some(trial) = begin_trial(install)? else { return Ok(Start::Withdraw) };
    let host = try_take(install, HOST_LOCK)?;
    drop(trial);
    Ok(match host {
        Some(host) => Start::Serve { host, nobody_was_alive: true },
        None => Start::AlreadyServing,
    })
}

/// The same for a process whose predecessor has just ended. The system can
/// say that a process is gone before it has let go of its locks.
pub fn start_after(install: &Path, patience: Duration) -> io::Result<Start> {
    let until = Instant::now() + patience;
    loop {
        match ordinary_start(install)? {
            Start::AlreadyServing if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            start => return Ok(start),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::stage::testing::Install;
    use super::*;

    #[test]
    fn a_trial_under_way_makes_an_ordinary_start_withdraw() {
        let install = Install::new();
        let trial = begin_trial(&install.0).unwrap().unwrap();
        assert!(matches!(ordinary_start(&install.0).unwrap(), Start::Withdraw));
        // Also while a predecessor is still in service next to it.
        let host = become_host(&install.0).unwrap().unwrap();
        assert!(matches!(ordinary_start(&install.0).unwrap(), Start::Withdraw));
        drop(trial);
        assert!(matches!(ordinary_start(&install.0).unwrap(), Start::AlreadyServing));
        drop(host);
        assert!(matches!(ordinary_start(&install.0).unwrap(), Start::Serve { nobody_was_alive: true, .. }));
    }

    #[test]
    fn a_successor_waits_for_the_lock_of_the_one_before_it() {
        let install = Install::new();
        let host = become_host(&install.0).unwrap().unwrap();
        assert!(matches!(start_after(&install.0, Duration::from_millis(60)).unwrap(), Start::AlreadyServing));
        let leaving = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(host);
        });
        assert!(matches!(start_after(&install.0, Duration::from_secs(20)).unwrap(), Start::Serve { .. }));
        leaving.join().unwrap();
    }

    #[test]
    fn there_is_one_candidate_and_one_host_at_a_time() {
        let install = Install::new();
        let trial = begin_trial(&install.0).unwrap().unwrap();
        assert!(begin_trial(&install.0).unwrap().is_none());
        let host = become_host(&install.0).unwrap().unwrap();
        assert!(become_host(&install.0).unwrap().is_none());
        assert_eq!((trial.name, host.name), (TRIAL_LOCK, HOST_LOCK));
        drop(host);
        assert!(become_host(&install.0).unwrap().is_some());
    }

    /// The start keeps the host lock: a second ordinary start sees it.
    #[test]
    fn an_ordinary_start_holds_the_host_lock_from_then_on() {
        let install = Install::new();
        let Start::Serve { host, nobody_was_alive } = ordinary_start(&install.0).unwrap() else { panic!() };
        assert!(nobody_was_alive);
        assert!(matches!(ordinary_start(&install.0).unwrap(), Start::AlreadyServing));
        // The look at the trial lock did not keep it.
        let trial = begin_trial(&install.0).unwrap();
        assert!(trial.is_some());
        drop(host);
    }

    /// A lock ends with its process — nothing has to be cleaned up.
    #[test]
    fn a_lock_goes_when_its_holder_does() {
        let install = Install::new();
        let holder = std::thread::spawn({
            let dir = install.0.clone();
            move || {
                let _trial = begin_trial(&dir).unwrap().unwrap();
            }
        });
        holder.join().unwrap();
        assert!(matches!(ordinary_start(&install.0).unwrap(), Start::Serve { nobody_was_alive: true, .. }));
    }
}
