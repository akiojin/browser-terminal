//! Separate Windows control run. The fixed entry started this holder as usual.
//! The two ordinary seats warm it up. Keep IPC alive while measuring two
//! identical cycles with opposite close order and no live seats between them.
use super::*;

pub(super) fn checkpoint(dir: &Path, run: Uuid, phase: &str, seats: &[Seat]) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let rows: Vec<_> = seats.iter().map(Seat::snapshot).collect();
        if rows
            .iter()
            .all(|s| s["seq"].as_u64().unwrap_or(0) >= 3 && !s["counter"].is_null())
        {
            record(
                &dir.join(format!("waiting-{phase}")),
                &json!({"run":run,"holder":ProcessId::current(),"phase":phase,"seats":rows}),
            )?;
            break;
        }
        require(Instant::now() < deadline, "control seats not ready")?;
        thread::sleep(Duration::from_millis(20));
    }
    while !dir.join(format!("continue-{phase}")).is_file() {
        require(
            Instant::now() < deadline && !dir.join("abort").exists(),
            "control sampler timeout",
        )?;
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn close(seat: &Seat) -> io::Result<()> {
    seat.kill();
    let deadline = seat
        .drain()
        .ok_or_else(|| io::Error::other("control drain timeout"))?;
    require(
        wait_for_console(deadline, || {
            seat.handles
                .console_closed
                .load(std::sync::atomic::Ordering::Acquire)
        }),
        "control console timeout",
    )
}

pub(super) fn run(dir: &Path, run: Uuid, warm: &[Seat]) -> io::Result<()> {
    checkpoint(dir, run, "warm-both", warm)?;
    close(&warm[0])?;
    close(&warm[1])?;
    checkpoint(dir, run, "warm-empty", warm)?;

    for (round, first) in [(1, 0), (2, 1)] {
        let mut pair = Vec::new();
        let result = (|| -> io::Result<()> {
            for phase in ["first", "both"] {
                pair.push(Seat::start(dir, false, false)?);
                checkpoint(dir, run, &format!("cycle-{round}-{phase}"), &pair)?;
            }
            close(&pair[first])?;
            checkpoint(dir, run, &format!("cycle-{round}-left"), &pair)?;
            close(&pair[1 - first])?;
            checkpoint(dir, run, &format!("cycle-{round}-empty"), &pair)
        })();
        if let Err(e) = result {
            for seat in &pair {
                seat.kill();
            }
            for seat in &pair {
                let _ = seat.drain();
            }
            return Err(e);
        }
    }
    Ok(())
}
