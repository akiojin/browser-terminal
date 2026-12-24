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
/// The system had begun to end the login when the program ended. So long the
/// end of the login is waited for: it can still be called off.
const CALLED_OFF: Duration = Duration::from_secs(60);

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
    /// is what ended it. `leaving`: the system has begun to end the login.
    pub fn exited(self: &Arc<Self>, leaving: bool, tell: impl FnOnce() + Send + 'static) {
        let mut state = self.state.lock().unwrap();
        state.exited = true;
        state.program = None;
        let ended = state.ended;
        drop(state);
        self.changed.notify_all();
        if ended {
            return;
        }
        if !leaving {
            return tell();
        }
        let this = self.clone();
        let waits = move || {
            let state = this.state.lock().unwrap();
            let goes_on = |state: &mut State| !state.ended;
            let waited = this.changed.wait_timeout_while(state, CALLED_OFF, goes_on);
            if waited.unwrap().1.timed_out() {
                tell();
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    fn program(ending: &Arc<Ending>, obeys: bool) -> (KillHandle, EndHandle, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let (count, on) = (asked.clone(), ending.clone());
        let kill: KillHandle = Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            if obeys {
                on.exited(false, || panic!("the host was told"));
            }
        });
        let count = asked.clone();
        let end: EndHandle = Arc::new(move || {
            count.fetch_add(10, Ordering::SeqCst);
        });
        (kill, end, asked)
    }
    fn ended(note: &Note) -> bool {
        matches!(note, Note::Ended { reaped: true, .. })
    }

    #[test]
    fn a_login_that_ends_takes_the_program_with_it_and_the_host_hears_nothing() {
        for how in [How::SignOut, How::Shutdown, How::Gone] {
            let ending = Arc::new(Ending::default());
            let (kill, end, asked) = program(&ending, true);
            assert!(ending.runs(kill, end));
            assert!(ended(&ending.hears(Event::Ended(how))));
            let until = Instant::now() + Duration::from_secs(5);
            while asked.load(Ordering::SeqCst) != 11 {
                assert!(Instant::now() < until);
                std::thread::yield_now();
            }
        }
    }

    #[test]
    fn a_program_that_does_not_end_is_on_record() {
        let ending = Arc::new(Ending::default());
        let (kill, end, _) = program(&ending, false);
        assert!(ending.runs(kill, end));
        let from = Instant::now();
        let note = ending.hears(Event::Ended(How::SignOut));
        assert!(matches!(note, Note::Ended { reaped: false, .. }), "{note:?}");
        assert!(from.elapsed() >= REAPS && from.elapsed() < REAPS + Duration::from_secs(1));
    }

    #[test]
    fn a_watch_that_breaks_ends_nothing() {
        let ending = Arc::new(Ending::default());
        let (kill, end, asked) = program(&ending, true);
        assert!(ending.runs(kill, end));
        assert_eq!(ending.hears(Event::Lost("why".into())), Note::Lost("why".into()));
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        // Its own exit is told as ever.
        let (tx, rx) = mpsc::channel();
        ending.exited(false, move || tx.send(()).unwrap());
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn nothing_starts_after_the_end_and_nothing_is_waited_for_before_the_start() {
        let ending = Arc::new(Ending::default());
        let from = Instant::now();
        assert!(ended(&ending.hears(Event::Ended(How::Gone))));
        assert!(from.elapsed() < Duration::from_secs(1));
        let (kill, end, asked) = program(&ending, true);
        assert!(!ending.runs(kill, end));
        assert_eq!(asked.load(Ordering::SeqCst), 11);
    }

    /// Windows ends the programs before the holder hears of anything.
    #[test]
    fn a_program_that_ended_just_before_its_login_is_no_closed_tab() {
        let ending = Arc::new(Ending::default());
        let (kill, end, asked) = program(&ending, true);
        assert!(ending.runs(kill, end));
        ending.exited(true, || panic!("the host was told"));
        assert!(ended(&ending.hears(Event::Ended(How::SignOut))));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }
}
