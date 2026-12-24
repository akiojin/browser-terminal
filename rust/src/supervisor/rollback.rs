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
//! after `Ok` may the caller swap it.
use super::shutdown::{self, Save, Seat, Target};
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
    /// Every seat that is held in this area. `Err`: that cannot be told
    /// completely — one that does not answer, a directory that cannot be read.
    fn held(&mut self) -> io::Result<Vec<Held>>;
    /// The final save of these seats, history and what the holders still have.
    fn save(&mut self, seats: &[Held]) -> Save;
    /// What is left of a seat that is confirmed to have ended: its directory
    /// and the copy of the holder.
    fn release(&mut self, seat: &Held) -> io::Result<()>;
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

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// Which seats there are cannot be told. Nothing was asked or ended.
    Unknown(String),
    /// The user did not agree. Nothing ended.
    Declined,
    /// They are not the seats the user agreed to. Nothing ended: show and ask again.
    Changed(Changes),
    /// The end could not be put on record. Nothing ended.
    NotAccepted(String),
    /// Seats are ending or have ended, and these are not confirmed.
    /// `saved`: how the final save went.
    Left { seats: Vec<(String, &'static str)>, saved: Save },
    /// Every seat has ended, and what they left cannot be taken away: the
    /// other version would hold its restore back for ever.
    Remains { why: String, saved: Save },
}

/// Every held seat has ended and nothing of it is left. `None`: there was none.
pub type Ended = Option<Save>;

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
    let saved = if now.is_empty() { None } else { Some(end(area, epoch, holders, &now, limit)?) };
    let how = saved.unwrap_or(Save::NotKept);
    // Confirmed: earlier shutdowns too, and nothing the other version would stumble over.
    let left_over = |why: String| Refused::Remains { why, saved: how };
    for request in shutdown::requests(area).map_err(|e| left_over(e.to_string()))?.readable {
        match shutdown::clear(area, &request) {
            Ok(true) => {}
            Ok(false) => return Err(left_over("an earlier shutdown is not confirmed".into())),
            Err(e) => return Err(left_over(e.to_string())),
        }
    }
    shutdown::sweep(area).map_err(|e| left_over(e.to_string()))?;
    super::check(area).map_err(left_over)?;
    Ok(saved)
}

fn end(area: &Path, epoch: Uuid, holders: &mut impl Holders, seats: &[Held], limit: Duration) -> Result<Save, Refused> {
    let targets = seats.iter().map(|s| s.target.clone()).collect();
    let asked = shutdown::accept(area, epoch, targets).map_err(|e| Refused::NotAccepted(e.to_string()))?;
    // BT-005 FR-21: accepted first, then saved; the seats do not live on for it.
    let how = holders.save(seats);
    for request in &asked {
        // (Not on record: the holders wait for this process, or their grace.)
        let _ = shutdown::saved(area, request, how);
    }
    let (now, _) = shutdown::wait(area, &asked, limit);
    let mut left = Vec::new();
    let mut failed = None;
    for seat in seats {
        let state = now.iter().flat_map(|s| &s.seats).find(|(t, _)| *t == seat.target).map(|(_, state)| state);
        match state {
            Some(state) if state.confirmed() => {
                if let Err(e) = holders.release(seat) {
                    failed.get_or_insert(e.to_string());
                }
            }
            other => left.push((seat.target.seat.clone(), say(other))),
        }
    }
    if !left.is_empty() {
        return Err(Refused::Left { seats: left, saved: how });
    }
    match failed {
        Some(why) => Err(Refused::Remains { why, saved: how }),
        None => Ok(how),
    }
}

fn say(state: Option<&Seat>) -> &'static str {
    match state {
        Some(Seat::Silent) => "its holder has not answered",
        Some(Seat::Ending(_)) => "its holder is still there",
        Some(Seat::Failed(_)) => "its holder could not confirm the end of its shell",
        Some(Seat::Lost) => "its holder is gone without a word: its shell may be running",
        _ => "its state cannot be read",
    }
}

/// The set, the starts and the locks (BT-004 FR-29). As many as before is
/// not the same; a new name is.
pub fn compare(shown: &[Held], now: &[Held]) -> Changes {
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
