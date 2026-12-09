//! "The store has stopped changing" (BT-007 FR-10, 2).
//!
//! On Windows the Node version is stopped without a final save, so the
//! installer stops it at a moment when nothing waits to be saved: the
//! store's stamp — when it was last written, and how long it is — has not
//! changed for much longer than the Node version's save delay (about one
//! second after output or a change of directory). The judgement is kept
//! apart from the clock and the file, so that it can be tested.

use std::path::Path;
use std::time::{Duration, SystemTime};

/// How long the store has to stay unchanged (FR-10: five seconds or more).
pub const QUIET_FOR: Duration = Duration::from_secs(5);

/// What is compared: `None` for "no such file".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp(pub Option<(SystemTime, u64)>);

/// The stamp of the file at `path`.
pub fn stamp(path: &Path) -> std::io::Result<Stamp> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Stamp(Some((meta.modified()?, meta.len())))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Stamp(None)),
        Err(e) => Err(e),
    }
}

/// Fed with the stamp as it is seen over time; says when it has been the
/// same for long enough.
#[derive(Debug, Clone)]
pub struct Quiet {
    needed: Duration,
    /// The stamp seen last, and when it was first seen.
    same_since: Option<(Stamp, Duration)>,
}

impl Quiet {
    pub fn new(needed: Duration) -> Quiet {
        Quiet { needed, same_since: None }
    }

    /// `seen` at `now` (time since any fixed start). `true`: the stamp
    /// has been this one for the whole time needed, as far as it was
    /// looked at. A changed stamp starts the time anew.
    pub fn observe(&mut self, seen: Stamp, now: Duration) -> bool {
        match self.same_since {
            Some((stamp, since)) if stamp == seen => now.saturating_sub(since) >= self.needed,
            _ => {
                self.same_since = Some((seen, now));
                self.needed.is_zero()
            }
        }
    }
}

/// Why [`wait`] gave up.
#[derive(Debug)]
pub enum NotQuiet {
    /// The store kept changing until the limit.
    StillChanging { waited: Duration },
    Unreadable(std::io::Error),
}

impl std::fmt::Display for NotQuiet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotQuiet::StillChanging { waited } => write!(f, "the store was still being written after {} s", waited.as_secs()),
            NotQuiet::Unreadable(e) => write!(f, "the store cannot be looked at: {e}"),
        }
    }
}

/// Look at the store every `every` until it has been unchanged for
/// `needed`; give up after `limit`. Returns the stamp it settled at —
/// the caller stops the Node version right after (FR-10).
pub fn wait(store: &Path, needed: Duration, limit: Duration, every: Duration) -> Result<Stamp, NotQuiet> {
    wait_on(|| stamp(store), needed, limit, every)
}

/// [`wait`], on a stamp that `look` takes — of a store that is more than
/// one file (`backup::stamp`).
pub fn wait_on(look: impl Fn() -> std::io::Result<Stamp>, needed: Duration, limit: Duration, every: Duration) -> Result<Stamp, NotQuiet> {
    let started = std::time::Instant::now();
    let mut quiet = Quiet::new(needed);
    loop {
        let seen = look().map_err(NotQuiet::Unreadable)?;
        let now = started.elapsed();
        if quiet.observe(seen, now) {
            return Ok(seen);
        }
        if now >= limit {
            return Err(NotQuiet::StillChanging { waited: now });
        }
        std::thread::sleep(every);
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::Scratch;
    use super::*;

    fn at(seconds: u64, len: u64) -> Stamp {
        Stamp(Some((SystemTime::UNIX_EPOCH + Duration::from_secs(seconds), len)))
    }

    fn s(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn the_store_is_quiet_once_its_stamp_stayed_the_same_for_the_time_needed() {
        let mut quiet = Quiet::new(s(5));
        assert!(!quiet.observe(at(100, 10), s(0)), "the first look proves nothing");
        assert!(!quiet.observe(at(100, 10), s(4)));
        assert!(quiet.observe(at(100, 10), s(5)));
        assert!(quiet.observe(at(100, 10), s(9)));
    }

    #[test]
    fn a_save_starts_the_time_anew() {
        let mut quiet = Quiet::new(s(5));
        quiet.observe(at(100, 10), s(0));
        // Written again at 4 s: quiet no earlier than 9 s.
        assert!(!quiet.observe(at(104, 10), s(4)));
        assert!(!quiet.observe(at(104, 10), s(8)));
        assert!(quiet.observe(at(104, 10), s(9)));
        // Same time stamp, other length (a coarse file-system clock).
        assert!(!quiet.observe(at(104, 11), s(10)));
        assert!(quiet.observe(at(104, 11), s(15)));
    }

    #[test]
    fn a_store_that_is_not_there_is_quiet_while_it_stays_away() {
        let mut quiet = Quiet::new(s(5));
        assert!(!quiet.observe(Stamp(None), s(0)));
        assert!(quiet.observe(Stamp(None), s(5)));
        // It appears: that is a change.
        assert!(!quiet.observe(at(1, 2), s(6)));
    }

    #[test]
    fn waiting_ends_when_the_file_is_left_alone_and_gives_up_while_it_is_written() {
        let dir = Scratch::new("quiet");
        let store = dir.path().join("sessions.json");
        std::fs::write(&store, b"{}").unwrap();
        let settled = wait(&store, Duration::from_millis(60), s(5), Duration::from_millis(10)).unwrap();
        assert_eq!(settled, stamp(&store).unwrap());

        // A writer that never rests.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (store, stop) = (store.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut n = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    n += 1;
                    std::fs::write(&store, "x".repeat(n % 4096 + 1)).unwrap();
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        let gave_up = wait(&store, Duration::from_millis(400), Duration::from_millis(900), Duration::from_millis(10));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
        assert!(matches!(gave_up, Err(NotQuiet::StillChanging { .. })), "{gave_up:?}");
    }

    #[test]
    fn no_store_has_the_stamp_of_no_file() {
        let dir = Scratch::new("quiet-none");
        assert_eq!(stamp(&dir.path().join("sessions.json")).unwrap(), Stamp(None));
    }
}
