//! The host's part of ending every terminal (BT-005 FR-21): the request
//! before the final save, the save's outcome, what became of the seats, and
//! at the next start what there is to say about it.
//!
//! The holders act on the request by themselves, whatever becomes of this
//! process. That they are told directly as well only makes it quicker.
use super::super::{
    holder::Controller,
    shutdown::{self, Outcome, Reclaim, Request, Requests, Save, Seat, Standing, Word},
    Writer, RECORDS, STATE,
};
use crate::update::build;
use std::{
    fs, io,
    path::Path,
    thread,
    time::{Duration, Instant},
};

/// How long a start waits for seats that are just ending.
const JUST_ENDING: Duration = Duration::from_secs(3);
const LOOK: Duration = Duration::from_millis(50);

/// One quit of this process.
pub(super) struct Quit {
    requests: Vec<Request>,
    /// Output is to be on disk at all.
    persist: bool,
    /// What went wrong, for the record.
    notes: Vec<String>,
}

impl Quit {
    /// No seat is started from now on. Without a request the seats are ended
    /// directly, by the one who asked.
    pub(super) fn begin(controller: &Controller, area: &Path, persist: bool) -> Self {
        let mut notes = vec![];
        let accepted = controller.held().and_then(|held| {
            for seat in held.unknown {
                notes.push(format!("quit: what runs in terminal {seat} cannot be told"));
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
            notes,
        }
    }

    /// There was nobody to ask.
    pub(super) fn refused(why: io::Error) -> Self {
        Self {
            requests: vec![],
            persist: true,
            notes: vec![format!("{NOT_ACCEPTED}: {why}")],
        }
    }

    pub(super) fn notes(self) -> Vec<String> {
        self.notes
    }

    pub(super) fn saved(&mut self, area: &Path, save: Save) {
        for request in &self.requests {
            if let Err(e) = shutdown::saved(area, request, save) {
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

/// For as long as time can still change something.
fn wait(controller: &Controller, area: &Path, requests: &[Request], until: Instant) {
    loop {
        let mut moving = false;
        for request in requests {
            see(controller, area, request);
            let seats = shutdown::standing(area, request).seats;
            moving |= seats.iter().any(|(_, seat)| seat.moving());
        }
        if !moving || Instant::now() >= until {
            return;
        }
        thread::sleep(LOOK);
    }
}

/// What this process sees for itself of the seats that nobody has confirmed.
fn see(controller: &Controller, area: &Path, request: &Request) {
    let before = request.from_before();
    for (target, seat) in shutdown::standing(area, request).seats {
        if seat.confirmed() || target.holder.is_running() {
            continue;
        }
        if controller.over(&target, before).is_ok() {
            let evidence = if before {
                "the computer was started again"
            } else {
                "its holder had ended it, and is gone"
            };
            let _ = shutdown::gone(area, target.birth, evidence);
        }
    }
}

/// Only of one of which everything is confirmed. Returned: what went wrong.
fn forget(controller: &Controller, area: &Path, standing: &Standing) -> Option<String> {
    let cleared = (|| {
        for target in &standing.request.targets {
            controller.over(target, true)?;
            let record = format!("{}.json", target.birth);
            match fs::remove_file(area.join(STATE).join(RECORDS).join(record)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        shutdown::clear(area, &standing.request).map(drop)
    })();
    cleared
        .err()
        .map(|e| format!("quit: what is left of the terminals stays: {e}"))
}

fn tidy(controller: &Controller, area: &Path) -> Option<String> {
    let _ = fs::remove_dir(area.join(STATE).join(RECORDS)); // (only if it is empty)
    let swept = shutdown::sweep(area);
    controller.tidy();
    swept.err().map(|e| format!("quit: clearing up: {e}"))
}

/// Before anything is restored: what became of quits that were not seen to
/// their end. One of which everything is confirmed is over with this.
/// Returned: what the user is to know, a line each. Only for the owner of
/// the data directory. `persist`: output is to be on disk at all.
pub fn look_back(writer: &Writer, persist: bool) -> Vec<String> {
    let Some(area) = writer.area() else {
        return vec![];
    };
    if !area.join(STATE).join(shutdown::DIR).exists() {
        return vec![];
    }
    let Requests {
        readable,
        unreadable,
    } = match shutdown::requests(area) {
        Ok(found) => found,
        Err(e) => return vec![format!("the last quit: its record cannot be read: {e}")],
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
        return lines;
    }
    let controller = match Controller::new(writer) {
        Ok(controller) => controller,
        Err(e) => {
            lines.push(format!(
                "the last quit: its terminals cannot be checked: {e}"
            ));
            return lines;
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
    for request in &readable {
        let standing = shutdown::standing(area, request);
        for line in said(&standing, persist) {
            // (Two of them can name the same seat.)
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        if standing.open().is_empty() {
            lines.extend(forget(&controller, area, &standing));
        }
    }
    lines.extend(tidy(&controller, area));
    lines
}

/// The save and the seats apart: neither says anything about the other.
fn said(standing: &Standing, persist: bool) -> Vec<String> {
    let mut lines = vec![];
    match standing.saved {
        Word::Is(Save::Done | Save::NotKept) => {}
        Word::Is(Save::Failed) => lines.push("the last quit: the tabs were not saved".into()),
        _ => lines.push("the last quit: it was cut off before the tabs were saved".into()),
    }
    // What came after a save that went well is lost with every shell that is
    // ended, held or not.
    let count = persist && standing.saved != Word::Is(Save::Done);
    for (target, seat) in &standing.seats {
        let id = &target.seat;
        match seat {
            Seat::Reclaimed(Reclaim {
                unsaved_bytes: lost @ 1..,
                ..
            }) if count => lines.push(format!(
                "the last quit: {lost} bytes of the output of terminal {id} were not saved"
            )),
            Seat::Reclaimed(_) | Seat::Gone(_) => {}
            Seat::Failed(Reclaim {
                outcome: Outcome::Unconfirmed(why),
                ..
            }) => lines.push(format!(
                "the last quit: terminal {id} is not confirmed to be over: {why}"
            )),
            _ => lines.push(format!(
                "the last quit: terminal {id} is not confirmed to be over"
            )),
        }
    }
    lines
}
