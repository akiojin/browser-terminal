//! The host's part of ending every terminal (BT-005 FR-21): the request
//! before the final save, the save's outcome, what became of the seats, and
//! at the next start what there is to say about it.
//!
//! The holders act on the request by themselves, whatever becomes of this
//! process. That they are told directly as well only makes it quicker.
use super::super::{
    holder::Controller,
    shutdown::{self, Outcome, Reclaim, Request, Requests, Save, Seat, Standing, Target, Word},
    Writer, RECORDS, STATE,
};
use crate::update::build;
use std::{
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

/// One quit of this process.
#[derive(Default)]
pub(super) struct Quit {
    requests: Vec<Request>,
    save: Option<Save>,
}

fn complain(what: &str, why: impl std::fmt::Display) {
    eprintln!("quit: {what}: {why}");
}

impl Quit {
    /// No seat is started from now on. Without a request the seats are ended
    /// directly, by the one who asked.
    pub(super) fn begin(controller: &Controller, area: &Path) -> Self {
        let accepted = controller.held().and_then(|held| {
            for seat in held.unknown {
                complain(&seat, "what runs there cannot be told");
            }
            shutdown::accept(area, controller.epoch(), held.targets)
        });
        build::die_at("quit:recorded");
        Self {
            requests: accepted.unwrap_or_else(|e| {
                complain("the request to end the terminals is not on record", e);
                vec![]
            }),
            save: None,
        }
    }

    pub(super) fn saved(&mut self, area: &Path, save: Save) {
        self.save = Some(save);
        for request in &self.requests {
            if let Err(e) = shutdown::saved(area, request, save) {
                complain("the outcome of the save is not on record", e);
            }
        }
    }

    /// Until `until` for what is not over yet; the rest goes on without us.
    pub(super) fn end(self, controller: &Controller, area: &Path, until: Instant) {
        if self.requests.is_empty() {
            return;
        }
        let mut standing = vec![];
        loop {
            for request in &self.requests {
                see(controller, area, request);
            }
            let left = until.saturating_duration_since(Instant::now());
            let (now, recorded) = shutdown::wait(area, &self.requests, left.min(ROUND));
            standing = now;
            let open = standing.iter().any(|s| !s.open().is_empty());
            if !open || left.is_zero() {
                if let Err(e) = recorded {
                    complain("what is left is not on record", e);
                }
                break;
            }
        }
        for s in &standing {
            // (One that has something to say is for the next start.)
            if s.open().is_empty() && matches!(s.saved, Word::Is(Save::Done | Save::NotKept)) {
                forget(controller, area, s);
            }
        }
        tidy(controller, area);
    }
}
/// A holder is looked at again after that long.
const ROUND: Duration = Duration::from_millis(500);

/// What this process sees for itself of the seats that nobody has confirmed.
fn see(controller: &Controller, area: &Path, request: &Request) {
    for (target, seat) in shutdown::standing(area, request).seats {
        if seat.confirmed() || target.holder.is_running() {
            continue;
        }
        if controller.over(&target).is_ok() {
            let _ = shutdown::gone(area, target.birth, "its holder had ended it, and is gone");
        }
    }
}

fn forget(controller: &Controller, area: &Path, standing: &Standing) {
    let cleared = (|| {
        for target in &standing.request.targets {
            controller.over(target)?;
            let record = format!("{}.json", target.birth);
            match fs::remove_file(area.join(STATE).join(RECORDS).join(record)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        shutdown::clear(area, &standing.request).map(drop)
    })();
    if let Err(e) = cleared {
        complain("what is left of the terminals stays", e);
    }
}

fn tidy(controller: &Controller, area: &Path) {
    let _ = fs::remove_dir(area.join(STATE).join(RECORDS)); // (only if it is empty)
    if let Err(e) = shutdown::sweep(area) {
        complain("clearing up", e);
    }
    controller.tidy();
}

/// Before anything is restored: what became of quits that were not seen to
/// their end. One of which everything is confirmed is over with this.
/// Returned: what the user is to know, a line each. Only for the owner of
/// the data directory.
pub fn look_back(writer: &Writer) -> Vec<String> {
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
        complain("the last quit", e);
    }
    for request in readable {
        see(&controller, area, &request);
        let standing = shutdown::standing(area, &request);
        lines.extend(said(&standing));
        if standing.open().is_empty() {
            forget(&controller, area, &standing);
        }
    }
    tidy(&controller, area);
    lines
}

/// The save and the seats apart: neither says anything about the other.
fn said(standing: &Standing) -> Vec<String> {
    let seat = |target: &Target| target.seat.clone();
    let mut lines = vec![];
    match standing.saved {
        Word::Is(Save::Done | Save::NotKept) => {}
        Word::Is(Save::Failed) => lines.push("the last quit: the tabs were not saved".into()),
        _ => lines.push(
            "the last quit: it was cut off before the tabs were saved; their last output may be not saved".into(),
        ),
    }
    for (target, seat_is) in &standing.seats {
        let id = seat(target);
        match seat_is {
            Seat::Reclaimed(Reclaim {
                unsaved_bytes: lost @ 1..,
                ..
            }) => lines.push(format!(
                "the last quit: {lost} bytes of the output of {id} were not saved"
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
