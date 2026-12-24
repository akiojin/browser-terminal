//! Stops a save of this thread at one of its steps: as a product that ends
//! there (nothing after it runs), or as a disk that refuses from there on.
use std::cell::Cell;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stop {
    Crash,
    /// This many steps are refused, the first one half done.
    Full(usize),
}

thread_local! {
    static PLAN: Cell<Option<(usize, Stop)>> = const { Cell::new(None) };
    static SEEN: Cell<usize> = const { Cell::new(0) };
    static UNREADABLE: Cell<usize> = const { Cell::new(0) };
    static LINKLESS: Cell<bool> = const { Cell::new(false) };
    static ROOM: Cell<usize> = const { Cell::new(usize::MAX) };
}

/// What a crash unwinds with, to tell it from a failed assertion.
pub struct Crashed;

/// `run`, stopped at its step `at` (from 0). Answers `None` for a crash, and
/// how many steps were passed.
pub fn at<T>(at: usize, stop: Stop, run: impl FnOnce() -> T) -> (Option<T>, usize) {
    SEEN.set(0);
    PLAN.set(Some((at, stop)));
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    PLAN.set(None);
    let done = match done {
        Ok(done) => Some(done),
        Err(e) if e.is::<Crashed>() => None,
        Err(e) => std::panic::resume_unwind(e),
    };
    (done, SEEN.get())
}

/// The next `many` looks at a history file of this thread are refused.
pub fn unreadable(many: usize) {
    UNREADABLE.set(many);
}

/// This thread's file system has no hard links, or has them again.
pub fn linkless(yes: bool) {
    LINKLESS.set(yes);
}

/// A write of more than `bytes` at once has no room on this thread's disk.
pub fn room(bytes: usize) {
    ROOM.set(bytes);
}

pub fn open(path: &Path) -> io::Result<File> {
    match UNREADABLE.get() {
        0 => File::open(path),
        many => {
            UNREADABLE.set(many - 1);
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
}

pub fn link(from: &Path, to: &Path) -> io::Result<()> {
    if LINKLESS.get() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    step()?;
    std::fs::hard_link(from, to)
}

fn stops() -> Option<Stop> {
    let n = SEEN.replace(SEEN.get() + 1);
    let (at, stop) = PLAN.get()?;
    let hit = match stop {
        Stop::Crash => n == at,
        Stop::Full(many) => (at..at.saturating_add(many)).contains(&n),
    };
    hit.then_some(stop)
}

fn end(stop: Stop) -> io::Error {
    match stop {
        // (Without the panic hook's report: it is not one.)
        Stop::Crash => std::panic::resume_unwind(Box::new(Crashed)),
        Stop::Full(_) => io::ErrorKind::StorageFull.into(),
    }
}

pub fn step() -> io::Result<()> {
    stops().map_or(Ok(()), |stop| Err(end(stop)))
}

pub fn put(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    let Some(stop) = stops().or((bytes.len() > ROOM.get()).then_some(Stop::Full(1))) else {
        return file.write_all(bytes);
    };
    file.write_all(&bytes[..bytes.len() / 2])?;
    Err(end(stop))
}
