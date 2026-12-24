//! The hold on a seat's input while its terminal's state is not proven
//! (BT-009 FR-52). Decisions only: nothing here reads, writes or shows.
//!
//! A hold ends in two ways. The program's own reset (RIS) can make the
//! terminal known again; or the owner of the seat asks for 「端末状態を
//! 初期化して再描画」, which gives a [`Ticket`]. Both need the same proof: the
//! state of the page's terminal and one obtained independently of it, at the
//! same place, are equal. A redraw alone proves nothing about the modes the
//! program believes are set.
use super::{Reason, State};
use std::sync::atomic::{AtomicU64, Ordering};

/// Input that waits for the seat. More than this is refused, not kept.
pub const UNSENT_MAX: usize = 8 * 1024 * 1024;

/// Why input is not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// The state is not known.
    Unknown(Reason),
    /// The states were compared and differ.
    Mismatch,
    /// A reset was asked for and is not confirmed yet.
    Resetting,
    /// The seat, its lock or its profile is not what it was, or this person
    /// may not act on it. A reset does not settle that.
    Refused,
    /// The reset did not lead to a known state. What is left is the seat's
    /// explicit restart (BT-011 FR-14 to 16).
    RestartNeeded,
}
impl Held {
    pub fn id(self) -> &'static str {
        match self {
            Self::Unknown(r) => r.id(),
            Self::Mismatch => "state-mismatch",
            Self::Resetting => "resetting",
            Self::Refused => "refused",
            Self::RestartNeeded => "restart-needed",
        }
    }
}

/// Input that was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Held(Held),
    /// The seat does not read: [`UNSENT_MAX`] is waiting already.
    Full,
}

/// One reset. It is good for one confirmation, and for none after another
/// reset or another reason to hold.
#[derive(Debug, PartialEq, Eq)]
pub struct Ticket(u64);
/// One hold. Witnesses taken for it prove nothing about a later one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Case(u64);
/// No two holds of this process have the same number, whatever the seat.
fn number() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// What a confirmation rests on: where, and the digest of the state there,
/// but for the two things a redraw can't set and no input depends on (see
/// `State::on_page`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Witness {
    pub at: u64,
    pub digest: [u8; 32],
}
impl Witness {
    pub fn of(at: u64, state: &State) -> Self {
        Self {
            at,
            digest: state.on_page().digest(),
        }
    }
}

#[derive(Debug)]
pub struct Hold {
    why: Option<Held>,
    /// Input that was taken and not sent yet, from the page and the HTTP API.
    unsent: Vec<Vec<u8>>,
    waiting: usize,
    case: u64,
}

impl Hold {
    /// A seat that nothing is known of yet takes no input.
    pub fn new(why: Reason) -> Self {
        Self {
            why: Some(Held::Unknown(why)),
            unsent: Vec::new(),
            waiting: 0,
            case: number(),
        }
    }
    pub fn why(&self) -> Option<Held> {
        self.why
    }
    /// The hold there is now. Ask before the witnesses for it are taken.
    pub fn case(&self) -> Case {
        Case(self.case)
    }

    /// Hold. Input that is not sent yet is dropped, never sent later.
    pub fn hold(&mut self, why: Held) {
        self.why = Some(why);
        self.unsent.clear();
        self.waiting = 0;
        self.case = number();
    }

    /// Input for the seat, from a WebSocket or the HTTP API alike.
    pub fn input(&mut self, bytes: &[u8]) -> Result<(), Refusal> {
        match self.why {
            Some(why) => Err(Refusal::Held(why)),
            None if bytes.len() > UNSENT_MAX - self.waiting => Err(Refusal::Full),
            None => {
                self.waiting += bytes.len();
                self.unsent.push(bytes.to_vec());
                Ok(())
            }
        }
    }
    /// What may be written to the seat now. `allowed` checks the target (the
    /// seat's birth, lock and profile) at this moment.
    pub fn take(&mut self, allowed: impl FnOnce() -> bool) -> Vec<Vec<u8>> {
        if self.why.is_none() && !allowed() {
            self.hold(Held::Refused);
        }
        self.waiting = 0;
        std::mem::take(&mut self.unsent)
    }

    /// The restore, or the program's own reset, made the state known: both
    /// witnesses were taken for `case`.
    pub fn known(
        &mut self,
        case: Case,
        ours: Witness,
        theirs: Witness,
        allowed: impl FnOnce() -> bool,
    ) -> bool {
        if case.0 != self.case || !matches!(self.why, Some(Held::Unknown(_) | Held::Mismatch)) {
            return false;
        }
        self.settle(ours, theirs, allowed, Held::Mismatch)
    }

    /// The person asked to reset the terminal and draw it again.
    pub fn reset(&mut self, allowed: impl FnOnce() -> bool) -> Option<Ticket> {
        self.hold(Held::Resetting);
        if !allowed() {
            self.hold(Held::Refused);
            return None;
        }
        Some(Ticket(self.case))
    }
    fn is_open(&self, ticket: &Ticket) -> bool {
        self.why == Some(Held::Resetting) && self.case == ticket.0
    }

    /// The reset is done: `theirs` was obtained for this ticket, after it.
    pub fn confirm(
        &mut self,
        ticket: Ticket,
        ours: Witness,
        theirs: Witness,
        allowed: impl FnOnce() -> bool,
    ) -> bool {
        if !self.is_open(&ticket) {
            return false;
        }
        self.settle(ours, theirs, allowed, Held::RestartNeeded)
    }
    /// The reset can't be confirmed (no answer, or still not known).
    pub fn failed(&mut self, ticket: Ticket) {
        if self.is_open(&ticket) {
            self.hold(Held::RestartNeeded);
        }
    }

    fn settle(
        &mut self,
        ours: Witness,
        theirs: Witness,
        allowed: impl FnOnce() -> bool,
        otherwise: Held,
    ) -> bool {
        if ours != theirs {
            self.hold(otherwise);
        } else if !allowed() {
            self.hold(Held::Refused);
        } else {
            self.hold(otherwise);
            self.why = None;
            return true;
        }
        false
    }
}
