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
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    time::Duration,
};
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
    /// Its shell has ended. It may still have output to save, and something
    /// that the shell had started may still run: it is over only when its
    /// holder says so.
    pub ended: bool,
    /// Its holder was lost, and nothing of it runs any more: what it still had
    /// is lost with it.
    pub lost: bool,
}

/// The way to the holders. Everything is asked of them anew each time.
pub trait Holders {
    /// Every seat of which anything is there in this area, one that has
    /// ended too. `Err`: that cannot be told completely — one that does not
    /// answer and has left no record, a directory that cannot be read.
    fn seats(&mut self) -> io::Result<Vec<Held>>;
    /// Take in what the holders of these seats have and save it, before any
    /// end is on record. Returned: those whose output cannot be saved. `Err`:
    /// nothing can. Asked again, it does the same again.
    fn prepare(&mut self, seats: &[Held]) -> io::Result<Vec<Held>>;
    /// The final save of these seats, history and what the holders still
    /// have or have left behind, and the starts (`birth`) whose output is in it.
    /// (One of which nothing more is to be had is no failure of the save.)
    fn save(&mut self, seats: &[Held]) -> (Save, BTreeSet<Uuid>);
    /// Take away what is left of a start that is confirmed to have ended:
    /// the seat's directory and the copy of the holder. Asked again, also for
    /// one of which nothing is left, it goes on where it was cut off; until
    /// it is through, `seats` can still tell that the start has ended. Never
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
    /// What the holders have could not be saved. Nothing more was asked to end.
    NotSaved(String),
    /// The end could not be put on record, and nothing more was asked to end.
    /// (A host that quits ends its seats all the same, BT-005 FR-21. Here
    /// there is no need to: everything can stay as it is.)
    NotAccepted(String),
    /// Seats are ending or have ended, and these are not confirmed. `why`:
    /// what else went wrong, if anything did.
    Left { seats: Vec<(String, &'static str)>, why: Option<String>, shutdowns: Vec<Standing> },
    /// Every seat has ended, and what they left cannot be taken away: the
    /// other version would hold its restore back for ever.
    Remains { why: String, shutdowns: Vec<Standing> },
}

/// Show the seats, ask, take their output in, look again, end them, and make
/// sure of it. `agree` is asked once, also where no seat is held: a rollback
/// has other consequences to agree to (BT-011 FR-18). `lose`: only where the
/// output of some cannot be saved, about those. Every attempt has an `epoch` of
/// its own, and with it its own word on its save.
pub fn make_way(
    area: &Path, epoch: Uuid, holders: &mut impl Holders, limit: Duration, agree: impl FnOnce(&[Held]) -> bool,
    lose: impl FnOnce(&[Held]) -> bool,
) -> Result<Ended, Refused> {
    let unknown = |e: io::Error| Refused::Unknown(e.to_string());
    shutdown::share(area).map_err(unknown)?;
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
    let still = |holders: &mut _| {
        let now = look(holders).map_err(unknown)?;
        let changes = compare(&shown, &now);
        if changes == Changes::default() { Ok(now) } else { Err(Refused::Changed(changes)) }
    };
    let now = still(holders)?;
    let unsaved = holders.prepare(&now).map_err(|e| Refused::NotSaved(e.to_string()))?;
    if !unsaved.is_empty() && !lose(&unsaved) {
        return Err(Refused::Declined);
    }
    // FR-29: right before the request. No host runs, but a holder does.
    let now = still(holders)?;
    let mut way = Way { area, asked: vec![], told: BTreeMap::new(), saved: now.iter().filter(|s| s.ended).cloned().collect() };
    if !now.is_empty() {
        let targets = now.iter().map(|s| s.target.clone()).collect();
        way.asked = shutdown::accept(area, epoch, targets).map_err(|e| Refused::NotAccepted(e.to_string()))?;
        // BT-005 FR-21: accepted first, then saved; the seats do not live on for it.
        // (Not on record: the holders wait for this process, or their grace.)
        let (how, of) = holders.save(&now);
        let _ = way.record(how, &of);
        let _ = shutdown::wait(area, &way.asked, limit);
    }
    way.finish(holders)
}

/// The seats, one start of each.
fn look(holders: &mut impl Holders) -> io::Result<Vec<Held>> {
    let seats = holders.seats()?;
    if by_seat(&seats).len() != seats.len() {
        return Err(io::Error::other("a seat is there twice"));
    }
    Ok(seats)
}

struct Way<'a> {
    area: &'a Path,
    /// The requests of this attempt.
    asked: Vec<Request>,
    /// How the final save went, where the newest word could not be put on record.
    told: BTreeMap<Uuid, (Save, BTreeSet<Uuid>)>,
    /// The seats that had ended before the final save: all of their output is in it.
    saved: Vec<Held>,
}
impl Way<'_> {
    /// Whether it is on record.
    fn record(&mut self, how: Save, of: &BTreeSet<Uuid>) -> io::Result<()> {
        let mut result = Ok(());
        for request in &self.asked {
            self.told.insert(request.id, (how, of.clone()));
            match shutdown::saved(self.area, request, how, of) {
                Ok(()) => drop(self.told.remove(&request.id)),
                other => result = result.and(other),
            }
        }
        result
    }

    fn standings(&self, requests: &[Request]) -> Vec<Standing> {
        let mut all: Vec<_> = requests.iter().map(|r| shutdown::standing(self.area, r)).collect();
        for shutdown in &mut all {
            if let Some((how, of)) = self.told.get(&shutdown.request.id) {
                shutdown.saved = Word::Is(*how);
                shutdown.covered = of.iter().map(Uuid::to_string).collect();
            }
        }
        all
    }

    /// The seats that ended without a word to the requests: before their
    /// holder saw one, or because that could not be written. It has said so
    /// in the directory of the seat. What came after the final save is saved
    /// now, before anything of them goes.
    fn confirm(&mut self, holders: &mut impl Holders, open: &[Target]) -> io::Result<()> {
        // (Not while its holder is there: it is not confirmed then.)
        let mut ended = look(holders)?;
        ended.retain(|s| s.ended && open.contains(&s.target) && !s.target.holder.is_running());
        let late: Vec<_> = ended.iter().filter(|s| !self.saved.iter().any(|b| b.target == s.target)).cloned().collect();
        let mut missing = vec![];
        if !late.is_empty() {
            let (how, of) = holders.save(&late);
            missing = late.iter().map(|s| s.target.birth).filter(|birth| !of.contains(birth)).collect();
            if how == Save::Failed {
                // (Not on record: the next attempt would take the first word for
                // the last. It finds these seats as they are now.)
                self.record(how, &of)?;
            }
        }
        let mut result = Ok(());
        for seat in &ended {
            let evidence = if seat.lost || missing.contains(&seat.target.birth) { shutdown::LOST } else { "on record in the directory of the seat" };
            result = result.and(shutdown::gone(self.area, seat.target.birth, evidence));
        }
        result
    }

    /// What every shutdown on record has come to, this one and those before.
    /// None goes off the record before all that is left of its seats is gone:
    /// it is the only word there is that they have ended.
    fn finish(mut self, holders: &mut impl Holders) -> Result<Ended, Refused> {
        let mut trouble: Result<(), String> = Ok(());
        let mut note = |result: io::Result<()>| {
            if let (Ok(()), Err(e)) = (&trouble, result) {
                trouble = Err(e.to_string());
            }
        };
        note(shutdown::share(self.area));
        let mut requests = self.asked.clone();
        // One that cannot be read just now may take any seat for open.
        let mut blind = true;
        match shutdown::requests(self.area) {
            Ok(found) => {
                blind = !found.unreadable.is_empty() || self.asked.iter().any(|r| !found.readable.contains(r));
                requests.extend(found.readable.into_iter().filter(|r| !self.asked.contains(r)));
            }
            Err(e) => note(Err(e)),
        }
        if blind {
            note(Err(io::Error::other("a shutdown record cannot be read")));
        }
        let open: Vec<_> = self.standings(&requests).iter().flat_map(Standing::open).collect();
        if !open.is_empty() {
            note(self.confirm(holders, &open));
        }
        let shutdowns = self.standings(&requests);
        let (mut left, mut ended) = (BTreeMap::new(), Vec::new());
        for (target, state) in shutdowns.iter().flat_map(|s| &s.seats) {
            if !state.confirmed() {
                left.insert(target.seat.clone(), say(state));
            } else if !ended.contains(target) {
                ended.push(target.clone());
            }
        }
        // (Not one that some request still takes for open: its directory is
        // what the next attempt can tell its end by.)
        for target in ended.iter().filter(|t| !blind && !shutdowns.iter().any(|s| s.open().contains(t))) {
            note(holders.release(target));
        }
        if !left.is_empty() {
            return Err(Refused::Left { seats: left.into_iter().collect(), why: trouble.err(), shutdowns });
        }
        let cleared = |()| -> Result<(), String> {
            for request in &requests {
                shutdown::clear(self.area, request).map_err(|e| e.to_string())?;
            }
            shutdown::sweep(self.area).map_err(|e| e.to_string())?;
            super::check(self.area)
        };
        match trouble.and_then(cleared) {
            Ok(()) => Ok(shutdowns),
            Err(why) => Err(Refused::Remains { why, shutdowns }),
        }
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
            Some(was) if (&was.target, &was.lock, was.lost) != (&seat.target, &seat.lock, seat.lost) => changes.other.push(id.to_string()),
            Some(_) => {}
        }
    }
    changes.ended = before.keys().filter(|id| !after.contains_key(*id)).map(|id| id.to_string()).collect();
    changes
}

#[cfg(test)]
mod tests;
