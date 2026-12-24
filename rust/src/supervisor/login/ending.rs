//! What a holder does when its login ends (BT-005 FR-22): it ends what it
//! keeps, by itself, and says to its host nothing of that. A tab whose
//! program ended with the login was closed by nobody, and is there again
//! after the next one.
use super::{Event, How};
use crate::pty::{EndHandle, KillHandle};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// How long the end of a program is waited for, once it was asked. (Windows
/// gives a process about 5 s in all.)
const REAPS: Duration = Duration::from_secs(4);
/// The system had begun to end the login when the program ended. That can
/// still be called off: how often it is asked whether it was.
const ASKS: Duration = Duration::from_millis(500);

/// What is on record of it, for whoever looks into the seat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Note {
    /// What the holder kept has ended, or not in time.
    Ended { how: String, reaped: bool },
    /// The end will not be noticed any more. Nothing was ended for this.
    Lost(String),
}

#[derive(Default)]
struct State {
    ended: bool,
    /// The program, from its start on, until it is asked to end.
    program: Option<(KillHandle, EndHandle)>,
    started: bool,
    exited: bool,
}
#[derive(Default)]
pub struct Ending {
    state: Mutex<State>,
    changed: Condvar,
}
impl Ending {
    /// The program runs. `false`: the login has ended, and so has the program.
    pub fn runs(&self, kill: KillHandle, end: EndHandle) -> bool {
        let mut state = self.state.lock().unwrap();
        state.started = true;
        if state.ended {
            drop(state);
            kill();
            end();
            return false;
        }
        if !state.exited {
            state.program = Some((kill, end));
        }
        true
    }

    /// The program has ended. `tell` says so to the host, unless the login
    /// is what ended it. `leaving`: the system has begun to end the login,
    /// and has not called that off.
    pub fn exited(
        self: &Arc<Self>,
        leaving: impl Fn() -> bool + Send + 'static,
        tell: impl FnOnce() + Send + 'static,
    ) {
        let mut state = self.state.lock().unwrap();
        state.exited = true;
        state.program = None;
        let ended = state.ended;
        drop(state);
        self.changed.notify_all();
        if ended {
            return;
        }
        if !leaving() {
            return tell();
        }
        let this = self.clone();
        let waits = move || loop {
            let state = this.state.lock().unwrap();
            let goes_on = |state: &mut State| !state.ended;
            let waited = this.changed.wait_timeout_while(state, ASKS, goes_on);
            if !waited.unwrap().1.timed_out() {
                return;
            }
            if !leaving() {
                return tell();
            }
        };
        let named = std::thread::Builder::new().name("login-called-off".into());
        // (No thread: the host never hears of the exit. The login is ending.)
        let _ = named.spawn(waits);
    }

    /// Inside the notice itself: there may be no time after it. What to put
    /// on record.
    pub fn hears(&self, event: Event) -> Note {
        let how = match event {
            Event::Lost(why) => return Note::Lost(why),
            Event::Ended(How::SignOut) => "sign-out",
            Event::Ended(How::Shutdown) => "shutdown",
            Event::Ended(How::Gone) => "gone",
        };
        let mut state = self.state.lock().unwrap();
        state.ended = true;
        let program = state.program.take();
        drop(state);
        self.changed.notify_all();
        if let Some((kill, end)) = program {
            // (`end` can take its time: the notice does not wait for it.)
            kill();
            let _ = std::thread::Builder::new()
                .name("login-reap".into())
                .spawn(move || end());
        }
        let state = self.state.lock().unwrap();
        let runs = |state: &mut State| state.started && !state.exited;
        let (state, _) = self
            .changed
            .wait_timeout_while(state, REAPS, runs)
            .unwrap();
        Note::Ended {
            how: how.into(),
            reaped: !state.started || state.exited,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    /// A program, how often it was killed and ended, and how often the host
    /// was told of its exit.
    #[derive(Default)]
    struct Rig {
        ending: Arc<Ending>,
        killed: Arc<AtomicUsize>,
        ended: Arc<AtomicUsize>,
        told: Arc<AtomicUsize>,
        leaving: Arc<AtomicBool>,
    }
    fn count(of: &AtomicUsize) -> usize {
        of.load(Ordering::SeqCst)
    }
    fn until(what: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !what() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    impl Rig {
        fn exits(&self) {
            exits(&self.ending, &self.leaving, &self.told);
        }
        /// It starts. `obeys`: it ends when it is killed.
        fn starts(&self, obeys: bool) -> bool {
            let (killed, ended) = (self.killed.clone(), self.ended.clone());
            let its = (self.ending.clone(), self.leaving.clone(), self.told.clone());
            let kill: KillHandle = Arc::new(move || {
                killed.fetch_add(1, Ordering::SeqCst);
                if obeys {
                    exits(&its.0, &its.1, &its.2);
                }
            });
            let end: EndHandle = Arc::new(move || {
                ended.fetch_add(1, Ordering::SeqCst);
            });
            self.ending.runs(kill, end)
        }
        fn hears(&self, how: How) -> bool {
            matches!(self.ending.hears(Event::Ended(how)), Note::Ended { reaped: true, .. })
        }
        /// Whoever would tell the host has had the time to.
        fn told(&self) -> usize {
            std::thread::sleep(ASKS + Duration::from_millis(300));
            count(&self.told)
        }
    }
    fn exits(ending: &Arc<Ending>, leaving: &Arc<AtomicBool>, told: &Arc<AtomicUsize>) {
        let (leaving, told) = (leaving.clone(), told.clone());
        ending.exited(
            move || leaving.load(Ordering::SeqCst),
            move || {
                told.fetch_add(1, Ordering::SeqCst);
            },
        );
    }

    #[test]
    fn a_login_that_ends_takes_the_program_with_it_and_the_host_hears_nothing() {
        for how in [How::SignOut, How::Shutdown, How::Gone] {
            let rig = Rig::default();
            assert!(rig.starts(true));
            assert!(rig.hears(how));
            until(|| count(&rig.ended) == 1);
            assert_eq!((count(&rig.killed), rig.told()), (1, 0));
        }
    }

    #[test]
    fn a_program_that_does_not_end_is_on_record() {
        let rig = Rig::default();
        assert!(rig.starts(false));
        let from = Instant::now();
        assert!(!rig.hears(How::SignOut));
        assert!(from.elapsed() >= REAPS && from.elapsed() < REAPS + Duration::from_secs(2));
    }

    #[test]
    fn a_watch_that_breaks_ends_nothing() {
        let rig = Rig::default();
        assert!(rig.starts(true));
        let lost = rig.ending.hears(Event::Lost("why".into()));
        assert_eq!((lost, count(&rig.killed)), (Note::Lost("why".into()), 0));
        // Its own exit is told as ever, at once.
        rig.exits();
        assert_eq!(count(&rig.told), 1);
    }

    #[test]
    fn nothing_starts_after_the_end_and_nothing_is_waited_for_before_the_start() {
        let rig = Rig::default();
        let from = Instant::now();
        assert!(rig.hears(How::Gone));
        assert!(from.elapsed() < Duration::from_secs(1));
        assert!(!rig.starts(true));
        assert_eq!((count(&rig.killed), count(&rig.ended), rig.told()), (1, 1, 0));
    }

    /// Windows may end the programs before the holder hears of anything.
    #[test]
    fn a_program_that_ended_just_before_its_login_is_no_closed_tab() {
        let rig = Rig::default();
        assert!(rig.starts(true));
        rig.leaving.store(true, Ordering::SeqCst);
        rig.exits();
        // (However long the system takes.)
        assert_eq!(rig.told(), 0);
        assert!(rig.hears(How::SignOut));
        rig.leaving.store(false, Ordering::SeqCst);
        assert_eq!((rig.told(), count(&rig.killed)), (0, 0));
    }

    #[test]
    fn a_program_that_ended_is_told_once_when_the_login_goes_on() {
        let rig = Rig::default();
        assert!(rig.starts(true));
        rig.leaving.store(true, Ordering::SeqCst);
        rig.exits();
        assert_eq!(rig.told(), 0);
        rig.leaving.store(false, Ordering::SeqCst);
        until(|| count(&rig.told) == 1);
        assert_eq!(rig.told(), 1);
    }
}
