//! The end of a holder by a request to end every terminal (BT-005 FR-21).
//! The request is looked for on disk, with or without a host: whatever
//! becomes of the one that asked, the terminal does not outlive it.
use super::{
    super::shutdown::{self, Outcome, Reason, Reclaim, Watch},
    *,
};

/// Between two looks.
const EVERY: Duration = Duration::from_millis(500);
/// How long a holder without a program lives on for a disk that refuses its
/// word. Without that word nobody can tell later that its seat is over, and
/// the tabs are not restored.
const SAY: Duration = Duration::from_secs(600);
/// How long it lives on for the rest of it: a host can do without.
const MORE: Duration = Duration::from_secs(10);

/// Starts with the program of the seat, and ends with this process.
pub(super) fn watch(gate: Arc<Gate>, birth: Uuid, seat: Arc<Mutex<Option<Seat>>>) -> io::Result<()> {
    thread::Builder::new()
        .name("holder-reclaim".into())
        .spawn(move || {
            let mut watch = Watch::new(&gate.intent.area, birth);
            loop {
                // (What cannot be read now is asked again: nothing ends for it.)
                if let Ok(Some(reason)) = watch.poll() {
                    // Nobody is answered after this: a host that asks for the
                    // same finds it done.
                    let mut seat = seat.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(live) = seat.take() {
                        reclaim(&gate, birth, live, reason);
                        break;
                    }
                    // (Its program is still being started; or a direct request
                    // has ended it, and this process ends too.)
                }
                thread::sleep(EVERY);
            }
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
    let word = Reclaim {
        reason,
        outcome: match &ended {
            Ok(()) => Outcome::Reclaimed,
            Err(e) => Outcome::Unconfirmed(e.to_string()),
        },
        unsaved_bytes,
    };
    say(gate, birth, ended.is_ok().then_some(&status), Some(&word));
}

/// The last of a holder: in its folder that the end is confirmed, and its
/// word to those who asked. Each is tried for itself.
pub(super) fn say(gate: &Gate, birth: Uuid, status: Option<&Status>, word: Option<&Reclaim>) {
    let until = Instant::now() + SAY;
    while status.is_some_and(|status| save(&gate.dir.join(FINISHED), status).is_err())
        && Instant::now() < until
    {
        thread::sleep(EVERY);
    }
    let until = Instant::now() + MORE;
    while word.is_some_and(|word| shutdown::reclaimed(&gate.intent.area, birth, word).is_err())
        && Instant::now() < until
    {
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
