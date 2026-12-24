//! What happens to the held seats before a manual rollback swaps the
//! selection record (BT-002 FR-48, BT-004 FR-29, BT-011 FR-18).
//!
//! The version gone back to may know nothing of holders, or it is not known
//! whether it does: then every held seat ends first, and only for a user
//! who has seen which. No host is running; the caller has the install's
//! locks and the data writer's, and keeps them until the record is swapped.
//! A caller that knows that the other version can take over every holder
//! has no need of any of this.
//!
//! `make_way` decides and says why not. It never touches the record: only
//! after `Ok` may the caller swap it. Whatever comes in between, it can be
//! called again and goes on from what is on record.
use super::shutdown::{self, Save, Seat, Standing, Target, Word};
use std::{collections::BTreeMap, io, path::Path, time::Duration};
use uuid::Uuid;

/// A held seat, as its holder and the store tell of it just now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub target: Target,
    /// The revision of its lock; `None`: not locked (BT-010 FR-18).
    pub lock: Option<String>,
    /// For the user only.
    pub name: Option<String>,
}

/// The way to the holders. Everything is asked of them anew each time.
pub trait Holders {
    /// Every seat that is held in this area. One that has ended is not, also
    /// where its directory is still there. `Err`: that cannot be told
    /// completely — one that does not answer, a directory that cannot be read.
    fn held(&mut self) -> io::Result<Vec<Held>>;
    /// The final save of these seats, history and what the holders still have.
    fn save(&mut self, seats: &[Held]) -> Save;
    /// Take away what is left of a start that is confirmed to have ended:
    /// the seat's directory and the copy of the holder. Asked again, also for
    /// one of which nothing is left, it goes on where it was cut off.
    fn release(&mut self, ended: &Target) -> io::Result<()>;
}

/// How the seats differ from what the user agreed to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// Held now, and not shown.
    pub new: Vec<String>,
    /// Shown, and not held any more.
    pub ended: Vec<String>,
    /// The same seat with another start, holder or lock.
    pub other: Vec<String>,
}

/// Every held seat has ended and nothing of it is left. In it: the
/// shutdowns that led there, an earlier one too, each with how its final
/// save and its seats went. They are off the record now, so tell the user.
pub type Ended = Vec<Standing>;

/// (Seats of an earlier shutdown that is still open go on ending in any case.)
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// Which seats there are cannot be told. Nothing more was asked to end.
    Unknown(String),
    /// The user did not agree. Nothing more was asked to end.
    Declined,
    /// They are not the seats the user agreed to. Nothing more was asked to
    /// end: show them and ask again.
    Changed(Changes),
    /// The end could not be put on record, and nothing more was asked to end.
    /// (A host that quits ends its seats all the same, BT-005 FR-21. Here
    /// there is no need to: everything can stay as it is.)
    NotAccepted(String),
    /// Seats are ending or have ended, and these are not confirmed.
    Left { seats: Vec<(String, &'static str)>, shutdowns: Vec<Standing> },
    /// Every seat has ended, and what they left cannot be taken away: the
    /// other version would hold its restore back for ever.
    Remains { why: String, shutdowns: Vec<Standing> },
}

/// Show the seats, ask, look again, end them, and make sure of it. `agree`
/// is asked once, also where no seat is held: a rollback has other
/// consequences to agree to (BT-011 FR-18).
pub fn make_way(
    area: &Path, epoch: Uuid, holders: &mut impl Holders, limit: Duration, agree: impl FnOnce(&[Held]) -> bool,
) -> Result<Ended, Refused> {
    let unknown = |e: io::Error| Refused::Unknown(e.to_string());
    let earlier = shutdown::requests(area).map_err(unknown)?;
    if !earlier.unreadable.is_empty() {
        return Err(Refused::Unknown("a shutdown record cannot be read".into()));
    }
    let shown = holders.held().map_err(unknown)?;
    // A seat that an earlier shutdown lost sight of stands in the way all
    // the same. Better said before the others are ended.
    for lost in earlier.readable.iter().flat_map(|r| shutdown::standing(area, r).open()) {
        if !shown.iter().any(|s| s.target == lost) {
            return Err(Refused::Unknown(format!("the end of {} was never confirmed", lost.seat)));
        }
    }
    if !agree(&shown) {
        return Err(Refused::Declined);
    }
    // FR-29: right before the request. No host runs, but a holder does.
    let now = holders.held().map_err(unknown)?;
    let changes = compare(&shown, &now);
    if changes != Changes::default() {
        return Err(Refused::Changed(changes));
    }
    if !now.is_empty() {
        let targets = now.iter().map(|s| s.target.clone()).collect();
        let asked = shutdown::accept(area, epoch, targets).map_err(|e| Refused::NotAccepted(e.to_string()))?;
        // BT-005 FR-21: accepted first, then saved; the seats do not live on for it.
        let how = holders.save(&now);
        for request in &asked {
            // (An attempt before this one, of this same process: what it could
            // not save of the seats that have ended since is still not saved.)
            let failed = shutdown::standing(area, request).saved == Word::Is(Save::Failed);
            // (Not on record: the holders wait for this process, or their grace.)
            let _ = shutdown::saved(area, request, if failed { Save::Failed } else { how });
        }
        let _ = shutdown::wait(area, &asked, limit);
    }
    finish(area, holders)
}

/// What every shutdown on record has come to, this one and those before.
/// None goes off the record before all that is left of its seats is gone:
/// it is the only word there is that they have ended.
fn finish(area: &Path, holders: &mut impl Holders) -> Result<Ended, Refused> {
    let found = match shutdown::requests(area) {
        Ok(found) => found,
        Err(e) => return Err(Refused::Remains { why: e.to_string(), shutdowns: vec![] }),
    };
    let shutdowns: Vec<_> = found.readable.iter().map(|r| shutdown::standing(area, r)).collect();
    let (mut left, mut failed) = (BTreeMap::new(), None);
    for (target, state) in shutdowns.iter().flat_map(|s| &s.seats) {
        if !state.confirmed() {
            left.insert(target.seat.clone(), say(state));
        } else if let Err(e) = holders.release(target) {
            failed.get_or_insert(e.to_string());
        }
    }
    if !left.is_empty() {
        return Err(Refused::Left { seats: left.into_iter().collect(), shutdowns });
    }
    let cleared = || -> Result<(), String> {
        for request in &found.readable {
            shutdown::clear(area, request).map_err(|e| e.to_string())?;
        }
        shutdown::sweep(area).map_err(|e| e.to_string())?;
        super::check(area)
    };
    match failed.map_or_else(cleared, Err) {
        Ok(()) => Ok(shutdowns),
        Err(why) => Err(Refused::Remains { why, shutdowns }),
    }
}

fn say(state: &Seat) -> &'static str {
    match state {
        Seat::Silent => "its holder has not answered",
        Seat::Ending(_) => "its holder is still there",
        Seat::Failed(_) => "its holder could not confirm the end of its shell",
        Seat::Lost => "its holder is gone without a word: its shell may be running",
        _ => "its state cannot be read",
    }
}

/// The set, the starts and the locks (BT-004 FR-29). As many as before is
/// not the same; a new name is.
fn compare(shown: &[Held], now: &[Held]) -> Changes {
    let by_seat = |seats: &[Held]| -> BTreeMap<String, Held> { seats.iter().map(|s| (s.target.seat.clone(), s.clone())).collect() };
    let (before, after) = (by_seat(shown), by_seat(now));
    let mut changes = Changes::default();
    for (id, seat) in &after {
        match before.get(id) {
            None => changes.new.push(id.clone()),
            Some(was) if (&was.target, &was.lock) != (&seat.target, &seat.lock) => changes.other.push(id.clone()),
            Some(_) => {}
        }
    }
    changes.ended = before.keys().filter(|id| !after.contains_key(*id)).cloned().collect();
    changes
}

#[cfg(test)]
mod tests;
