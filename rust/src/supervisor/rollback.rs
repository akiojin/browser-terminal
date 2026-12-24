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
use super::shutdown::{self, Request, Save, Seat, Standing, Target, Word};
use std::{collections::BTreeMap, io, path::Path, time::Duration};
use uuid::Uuid;

/// A seat that is there, as its holder, its directory and the store tell of
/// it just now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub target: Target,
    /// The revision of its lock; `None`: not locked (BT-010 FR-18).
    pub lock: Option<String>,
    /// For the user only.
    pub name: Option<String>,
    /// Its shell and all descendants are gone: its holder has left that on
    /// record in the seat's directory. It may still have output to save.
    pub ended: bool,
}

/// The way to the holders. Everything is asked of them anew each time.
pub trait Holders {
    /// Every seat of which anything is there in this area, one that has
    /// ended too. `Err`: that cannot be told completely — one that does not
    /// answer and has left no record, a directory that cannot be read.
    fn seats(&mut self) -> io::Result<Vec<Held>>;
    /// The final save of these seats, history and what the holders still
    /// have or have left behind.
    fn save(&mut self, seats: &[Held]) -> Save;
    /// Take away what is left of a start that is confirmed to have ended:
    /// the seat's directory and the copy of the holder. Asked again, also for
    /// one of which nothing is left, it goes on where it was cut off. Never
    /// touches another start of the same seat.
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

/// Every seat has ended and nothing of it is left. In it: the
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
    let shown = look(holders).map_err(unknown)?;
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
    let now = look(holders).map_err(unknown)?;
    let changes = compare(&shown, &now);
    if changes != Changes::default() {
        return Err(Refused::Changed(changes));
    }
    let (mut asked, mut told) = (Vec::new(), BTreeMap::new());
    if !now.is_empty() {
        let targets = now.iter().map(|s| s.target.clone()).collect();
        asked = shutdown::accept(area, epoch, targets).map_err(|e| Refused::NotAccepted(e.to_string()))?;
        // BT-005 FR-21: accepted first, then saved; the seats do not live on for it.
        let how = holders.save(&now);
        for request in &asked {
            // An attempt before this one, of this same process: what it could
            // not save, or did not say, of the seats that have ended since is
            // not made good by saving the others.
            let before = shutdown::standing(area, request).saved;
            let good = !earlier.readable.contains(request) || matches!(before, Word::Is(Save::Done | Save::NotKept));
            let how = if good { how } else { Save::Failed };
            if shutdown::saved(area, request, how).is_err() {
                // (The holders wait for this process, or their grace.)
                told.insert(request.id, how);
            }
        }
        let _ = shutdown::wait(area, &asked, limit);
    }
    finish(area, holders, &asked, &told)
}

/// The seats, one start of each.
fn look(holders: &mut impl Holders) -> io::Result<Vec<Held>> {
    let seats = holders.seats()?;
    if by_seat(&seats).len() != seats.len() {
        return Err(io::Error::other("a seat is there twice"));
    }
    Ok(seats)
}

/// What every shutdown on record has come to, this one (`asked`) and those
/// before. None goes off the record before all that is left of its seats is
/// gone: it is the only word there is that they have ended. `told`: how the
/// final save went, where that could not be put on record.
fn finish(area: &Path, holders: &mut impl Holders, asked: &[Request], told: &BTreeMap<Uuid, Save>) -> Result<Ended, Refused> {
    let mut trouble = Ok(());
    let mut note = |e: io::Error| {
        if trouble.is_ok() {
            trouble = Err(e.to_string());
        }
    };
    let mut requests = asked.to_vec();
    match shutdown::requests(area) {
        Ok(found) => requests.extend(found.readable.into_iter().filter(|r| !asked.contains(r))),
        Err(e) => note(e),
    }
    let standings = || -> Vec<Standing> {
        let mut all: Vec<_> = requests.iter().map(|r| shutdown::standing(area, r)).collect();
        for shutdown in &mut all {
            if let Some(how) = told.get(&shutdown.request.id) {
                shutdown.saved = Word::Is(*how);
            }
        }
        all
    };
    // One that ended before its holder saw the request has said so in its
    // directory only.
    let open: Vec<_> = standings().iter().flat_map(Standing::open).collect();
    if !open.is_empty() {
        match look(holders) {
            Ok(seats) => {
                for seat in seats.iter().filter(|s| s.ended && open.contains(&s.target)) {
                    // (Not while its holder is there: it is not confirmed then.)
                    let _ = shutdown::gone(area, seat.target.birth, "on record in the directory of the seat");
                }
            }
            Err(e) => note(e),
        }
    }
    let shutdowns = standings();
    let mut left = BTreeMap::new();
    for (target, state) in shutdowns.iter().flat_map(|s| &s.seats) {
        if !state.confirmed() {
            left.insert(target.seat.clone(), say(state));
        } else if let Err(e) = holders.release(target) {
            note(e);
        }
    }
    if !left.is_empty() {
        return Err(Refused::Left { seats: left.into_iter().collect(), shutdowns });
    }
    let cleared = |()| -> Result<(), String> {
        for request in &requests {
            shutdown::clear(area, request).map_err(|e| e.to_string())?;
        }
        shutdown::sweep(area).map_err(|e| e.to_string())?;
        super::check(area)
    };
    match trouble.and_then(cleared) {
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

fn by_seat(seats: &[Held]) -> BTreeMap<&str, &Held> {
    seats.iter().map(|s| (s.target.seat.as_str(), s)).collect()
}

/// The set, the starts and the locks (BT-004 FR-29). As many as before is
/// not the same; a new name is.
fn compare(shown: &[Held], now: &[Held]) -> Changes {
    let (before, after) = (by_seat(shown), by_seat(now));
    let mut changes = Changes::default();
    for (id, seat) in &after {
        match before.get(id) {
            None => changes.new.push(id.to_string()),
            Some(was) if (&was.target, &was.lock) != (&seat.target, &seat.lock) => changes.other.push(id.to_string()),
            Some(_) => {}
        }
    }
    changes.ended = before.keys().filter(|id| !after.contains_key(*id)).map(|id| id.to_string()).collect();
    changes
}

#[cfg(test)]
mod tests;
