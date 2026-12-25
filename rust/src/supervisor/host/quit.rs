//! The host's part of ending every terminal (BT-005 FR-21): the request
//! before the final save, the save's outcome, what became of the seats, and
//! at the next start what there is to say about it.
//!
//! The holders act on the request by themselves, whatever becomes of this
//! process. That they are told directly as well only makes it quicker.
use super::super::{
    holder::{forget_visitors, Controller, Over},
    shutdown::{self, Outcome, Reclaim, Request, Requests, Save, Seat, Standing, Target, Word, LOST},
    terminal,
    Writer, RECORDS, STATE,
};
use crate::update::build;
use std::{
    collections::BTreeSet,
    fs, io,
    path::Path,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

/// How long a start waits for seats that are just ending.
pub(super) const JUST_ENDING: Duration = Duration::from_secs(3);
const LOOK: Duration = Duration::from_millis(50);
/// How long the end of a program can come after its holder's.
const DYING: Duration = Duration::from_secs(1);

/// One quit of this process.
pub(super) struct Quit {
    requests: Vec<Request>,
    /// Output is to be on disk at all.
    persist: bool,
    /// The starts that tabs had when it began: also one that is closed before
    /// the save has its output in that.
    tabs: BTreeSet<Uuid>,
    /// What went wrong, for the record.
    notes: Vec<String>,
}

impl Quit {
    /// No program is started from now on: one that is there has a holder that
    /// can be named. Without a request the seats are ended directly, by the
    /// one who asked.
    pub(super) fn begin(controller: &Controller, area: &Path, persist: bool, tabs: BTreeSet<Uuid>) -> Self {
        let mut notes = vec![];
        let accepted = controller.held().and_then(|held| {
            for seat in held.unknown {
                notes.push(format!("quit: terminal {seat} was still being started"));
            }
            shutdown::accept(area, controller.epoch(), held.targets)
        });
        build::die_at("quit:recorded");
        let requests = accepted.unwrap_or_else(|e| {
            notes.push(format!("{NOT_ACCEPTED}: {e}"));
            vec![]
        });
        Self {
            requests,
            persist,
            tabs,
            notes,
        }
    }

    /// There was nobody to ask.
    pub(super) fn refused(why: io::Error) -> Self {
        Self {
            requests: vec![],
            persist: true,
            tabs: BTreeSet::new(),
            notes: vec![format!("{NOT_ACCEPTED}: {why}")],
        }
    }

    pub(super) fn accepted(&self) -> bool {
        !self.requests.is_empty()
    }

    pub(super) fn notes(self) -> Vec<String> {
        self.notes
    }

    pub(super) fn saved(&mut self, area: &Path, save: Save, of: &BTreeSet<Uuid>) {
        let of = &self.tabs | of;
        for request in &self.requests {
            if let Err(e) = shutdown::saved(area, request, save, &of) {
                self.notes.push(format!(
                    "quit: the outcome of the save is not on record: {e}"
                ));
            }
        }
    }

    /// Until `until` for what is not over yet; the rest goes on without us.
    pub(super) fn end(self, controller: &Controller, area: &Path, until: Instant) -> Vec<String> {
        let mut notes = self.notes;
        if self.requests.is_empty() {
            return notes;
        }
        wait(controller, area, &self.requests, until);
        let (standing, recorded) = shutdown::wait(area, &self.requests, Duration::ZERO);
        if let Err(e) = recorded {
            notes.push(format!("quit: what is left is not on record: {e}"));
        }
        for s in &standing {
            notes.extend(why_open(controller, s));
            for (target, seat) in &s.seats {
                if let Seat::Failed(Reclaim { outcome: Outcome::Unconfirmed(why), .. }) = seat {
                    notes.push(format!("quit: terminal {}: {why}", target.seat));
                }
            }
            // (One that has something to say is for the next start.)
            if s.open().is_empty() && said(s, self.persist).is_empty() {
                notes.extend(forget(controller, area, s));
            }
        }
        notes.extend(tidy(controller, area));
        notes
    }
}
/// Why the seats are only ended directly.
const NOT_ACCEPTED: &str = "quit: the request to end the terminals is not on record";

/// For as long as time can still change something: while a holder is there,
/// and a moment longer for what it had started.
pub(super) fn wait(controller: &Controller, area: &Path, requests: &[Request], until: Instant) {
    let mut last = Instant::now();
    loop {
        let open: Vec<_> = requests
            .iter()
            .flat_map(|request| shutdown::standing(area, request).seats)
            .filter(|(_, seat)| !seat.confirmed())
            .collect();
        if open.iter().any(|(target, _)| target.holder.is_running()) {
            last = Instant::now();
        }
        // (After that look: one that went meanwhile is seen here.)
        let looking = Instant::now();
        requests.iter().for_each(|r| see(controller, area, r));
        // (That can wait for the install's lock: no time to change in.)
        last += looking.elapsed();
        if open.is_empty() || last.elapsed() > DYING || Instant::now() >= until {
            return;
        }
        thread::sleep(LOOK);
    }
}

/// Of the seats whose holder is gone, and that are not over for all that.
fn why_open(controller: &Controller, standing: &Standing) -> Vec<String> {
    let lost = standing.open().into_iter();
    lost.filter(|target| !target.holder.is_running())
        .filter_map(|target| {
            let why = controller.over(&target, false).err()?;
            Some(format!("quit: terminal {}: {why}", target.seat))
        })
        .collect()
}

/// Its holder could not say so in the request any more.
pub(in crate::supervisor) const NOT_SEEN: &str = "its holder had ended it, and is gone";

/// What this process sees for itself of the seats that nobody has confirmed.
fn see(controller: &Controller, area: &Path, request: &Request) {
    for (target, seat) in shutdown::standing(area, request).seats {
        if seat.confirmed() || target.holder.is_running() {
            continue;
        }
        // (On record before it is cleared away: nobody could see it later.)
        let evidence = match controller.is_over(&target) {
            Ok(Over::Said) => NOT_SEEN,
            Ok(Over::Seen) => LOST,
            Err(_) => continue,
        };
        if shutdown::gone(area, target.birth, evidence).is_ok() {
            let _ = controller.over(&target, false);
        }
    }
}

/// Only of one of which everything is confirmed. Returned: what went wrong.
fn forget(controller: &Controller, area: &Path, standing: &Standing) -> Option<String> {
    let cleared = (|| {
        for target in &standing.request.targets {
            clear_away(controller, area, target)?;
        }
        shutdown::clear(area, &standing.request).map(drop)
    })();
    cleared
        .err()
        .map(|e| format!("quit: what is left of the terminals stays: {e}"))
}

/// What is left of a start that is confirmed to be over.
pub(super) fn clear_away(controller: &Controller, area: &Path, target: &Target) -> io::Result<()> {
    controller.over(target, true)?;
    let (records, record) = (area.join(STATE).join(RECORDS), format!("{}.json", target.birth));
    terminal::file::forget(&records, target.birth.into_bytes(), None);
    match fs::remove_file(records.join(record)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The place of the records, if none is left.
pub(super) fn tidy_records(area: &Path) {
    let records = area.join(STATE).join(RECORDS);
    forget_visitors(&records);
    let _ = fs::remove_dir(records); // (only if it is empty)
}

fn tidy(controller: &Controller, area: &Path) -> Option<String> {
    tidy_records(area);
    let swept = shutdown::sweep(area);
    controller.tidy();
    swept.err().map(|e| format!("quit: clearing up: {e}"))
}

/// Before anything is restored: what became of quits that were not seen to
/// their end. One of which everything is confirmed is over with this.
/// Returned: what the user is to know, a line each. Only for the owner of
/// the data directory. `persist`: output is to be on disk at all.
pub fn look_back(writer: &Writer, persist: bool) -> (Vec<String>, Result<(), String>) {
    let (lines, open) = look(writer, persist);
    let held = "restore deferred: a terminal of the last quit is not confirmed to be over. It is looked at again at the next start.";
    (lines, if open { Err(held.into()) } else { Ok(()) })
}
/// `true`: something of it is open.
fn look(writer: &Writer, persist: bool) -> (Vec<String>, bool) {
    let Some(area) = writer.area() else {
        return (vec![], false);
    };
    if !area.join(STATE).join(shutdown::DIR).exists() {
        return (vec![], false);
    }
    let Requests {
        readable,
        unreadable,
    } = match shutdown::requests(area) {
        Ok(found) => found,
        Err(e) => {
            let line = format!("the last quit: its record cannot be read: {e}");
            return (vec![line], true);
        }
    };
    let mut lines: Vec<_> = unreadable
        .iter()
        .map(|id| format!("the last quit: its record {id} cannot be read"))
        .collect();
    if readable.is_empty() {
        // (What a quit that was never accepted has left, or one that is over.)
        if unreadable.is_empty() {
            let _ = shutdown::sweep(area);
        }
        return (lines, !unreadable.is_empty());
    }
    let controller = match Controller::new(writer) {
        Ok(controller) => controller,
        Err(e) => {
            lines.push(format!(
                "the last quit: its terminals cannot be checked: {e}"
            ));
            return (lines, true);
        }
    };
    if let Err(e) = shutdown::share(area) {
        lines.push(format!("the last quit: {e}"));
    }
    wait(
        &controller,
        area,
        &readable,
        Instant::now() + JUST_ENDING,
    );
    let mut open = !unreadable.is_empty();
    for request in &readable {
        let standing = shutdown::standing(area, request);
        for line in said(&standing, persist) {
            let line = format!("the last quit: {line}");
            // (Two of them can name the same seat.)
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        if standing.open().is_empty() {
            lines.extend(forget(&controller, area, &standing));
        } else {
            lines.extend(why_open(&controller, &standing));
            open = true;
        }
    }
    lines.extend(tidy(&controller, area));
    (lines, open)
}

/// The save and the seats apart: neither says anything about the other.
pub(in crate::supervisor) fn said(standing: &Standing, persist: bool) -> Vec<String> {
    let mut lines = vec![];
    match standing.saved {
        Word::Is(Save::Done | Save::NotKept) => {}
        Word::Is(Save::Failed) => lines.push("the tabs were not saved".into()),
        _ => lines.push("it was cut off before the tabs were saved".into()),
    }
    // What came after a save that has the tab is lost with every shell that is
    // ended, held or not.
    let covered = |birth: &Uuid| {
        standing.saved == Word::Is(Save::Done) && standing.covered.contains(&birth.to_string())
    };
    for (target, seat) in &standing.seats {
        let id = &target.seat;
        if let Seat::Reclaimed(Reclaim {
            others: Some(others),
            ..
        }) = seat
        {
            lines.push(format!("terminal {id}: {others}"));
        }
        match seat {
            Seat::Reclaimed(Reclaim {
                unsaved_bytes: lost @ 1..,
                ..
            }) if persist && !covered(&target.birth) => lines.push(format!(
                "{lost} bytes of the output of terminal {id} were not saved"
            )),
            Seat::Gone(gone) if persist && gone.evidence == LOST => lines.push(format!(
                "the holder of terminal {id} was lost; its last output may be missing"
            )),
            Seat::Reclaimed(_) | Seat::Gone(_) => {}
            Seat::Failed(Reclaim {
                outcome: Outcome::Unconfirmed(why),
                ..
            }) => lines.push(format!(
                "terminal {id} is not confirmed to be over: {why}"
            )),
            _ => lines.push(format!(
                "terminal {id} is not confirmed to be over"
            )),
        }
    }
    lines
}
