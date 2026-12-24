//! The end of a holder by a request to end every terminal (BT-005 FR-21).
//! The request is looked for on disk, with or without a host: whatever
//! becomes of the one that asked, the terminal does not outlive it.
use super::{
    super::shutdown::{self, Outcome, Reason, Reclaim, Watch},
    *,
};

/// Between two looks.
const EVERY: Duration = Duration::from_millis(500);
/// How often the last word is tried again, where the disk refuses it.
const TRIES: u32 = 20;

/// Starts with the program of the seat, and ends with this process.
pub(super) fn watch(gate: Arc<Gate>, birth: Uuid, seat: Arc<Mutex<Option<Seat>>>) -> io::Result<()> {
    thread::Builder::new()
        .name("holder-reclaim".into())
        .spawn(move || {
            let mut watch = Watch::new(&gate.intent.area, birth);
            let reason = loop {
                // (What cannot be read now is asked again: nothing ends for it.)
                if let Ok(Some(reason)) = watch.poll() {
                    break reason;
                }
                thread::sleep(EVERY);
            };
            // Nobody is answered after this: a host that asks for the same
            // finds it done.
            let mut seat = seat.lock().unwrap_or_else(|e| e.into_inner());
            let Some(live) = seat.take() else {
                return; // (it is ending already, by a direct request)
            };
            reclaim(&gate, birth, live, reason);
            leave(birth);
            std::process::exit(0);
        })
        .map(drop)
}

fn reclaim(gate: &Gate, birth: Uuid, mut live: Seat, reason: Reason) {
    let ended = live.end();
    let status = live.status(&gate.intent.birth);
    let unsaved_bytes = {
        let output = live.kept.output.lock().unwrap();
        output.kept() as u64 + output.lost()
    };
    drop(live);
    let recorded = ended.and_then(|()| save(&gate.dir.join("finished"), &status));
    let word = Reclaim {
        reason,
        outcome: match recorded {
            Ok(()) => Outcome::Reclaimed,
            Err(e) => Outcome::Unconfirmed(e.to_string()),
        },
        unsaved_bytes,
    };
    for _ in 0..TRIES {
        if shutdown::reclaimed(&gate.intent.area, birth, &word).is_ok() {
            return;
        }
        thread::sleep(EVERY);
    }
}

/// The names under which this holder was asked.
pub(super) fn leave(birth: Uuid) {
    #[cfg(unix)]
    for endpoint in [Endpoint::Seat(birth), Endpoint::Output(birth), Endpoint::Typing(birth)] {
        transport::cleanup(endpoint);
    }
    #[cfg(windows)]
    let _ = birth;
}
