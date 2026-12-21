//! Isolated pre-measurement control, on one holder for ten complete pairs.
use super::*;

pub(super) fn checkpoint(
    dir: &Path,
    run: Uuid,
    phase: &str,
    seats: &[Seat],
    elapsed: &[u64],
) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mode = fs::read_to_string(dir.join("cycle-mode"))?;
    let before = phase.ends_with("-P");
    let mut progress = vec![];
    let rows = loop {
        require(
            Instant::now() < deadline && !dir.join("abort").exists(),
            "cycle timeout",
        )?;
        let rows: Vec<_> = seats.iter().map(Seat::snapshot).collect();
        if rows
            .iter()
            .all(|s| s["seq"].as_u64().unwrap_or(0) >= 3 && !s["counter"].is_null())
            && (!before || mode != "blocked" || rows[0]["writing_ms"].as_u64().unwrap_or(0) >= 250)
        {
            if before || phase.ends_with("-A") {
                progress.push(rows[1]["seq"].clone());
                if progress.len() < 3 {
                    thread::sleep(Duration::from_millis(200));
                    continue;
                }
            }
            break rows;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let owner = seats.first().map(|s| {
        let h = &s.handles;
        json!({"birth":s.birth,"shell":s.shell,"roles":{"input":h.input,"output":h.output,
            "shell":h.shell,"job":h.job}})
    });
    record(
        &dir.join(format!("waiting-{phase}")),
        &json!({"run":run,"holder":ProcessId::current(),"phase":phase,"mode":mode,
          "seats":rows,"owner":owner,"progress":progress,"closedMs":elapsed}),
    )?;
    while !dir.join(format!("continue-{phase}")).is_file() {
        require(
            Instant::now() < deadline && !dir.join("abort").exists(),
            "control sampler timeout",
        )?;
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn close(seat: &Seat) -> io::Result<u64> {
    let start = Instant::now();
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
    )?;
    let row = seat.snapshot();
    require(
        row["tail"] == true && row["eof"] == true && row["writing_ms"] == 0 && row["gaps"] == 0,
        "incomplete drain",
    )?;
    let ms = start.elapsed().as_millis() as u64;
    thread::sleep(Duration::from_secs(1));
    Ok(ms)
}

fn finish(dir: &Path, run: Uuid, n: usize, pair: &[Seat]) -> io::Result<()> {
    let until = Instant::now() + Duration::from_secs(15);
    while pair
        .iter()
        .any(|seat| seat.snapshot()["seq"].as_u64().unwrap_or(0) < 3)
    {
        require(
            Instant::now() < until && !dir.join("abort").exists(),
            "counter startup",
        )?;
        thread::sleep(Duration::from_millis(20));
    }
    if fs::read_to_string(dir.join("cycle-mode"))? == "blocked" {
        pair[0]
            .worker
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(pty::PtyOp::Write(vec![b'x'; 8 * 1024 * 1024]));
    }
    checkpoint(dir, run, &format!("cycle-{n}-P"), pair, &[])?;
    let first = close(&pair[0])?;
    checkpoint(dir, run, &format!("cycle-{n}-A"), pair, &[first])?;
    let second = close(&pair[1])?;
    checkpoint(dir, run, &format!("cycle-{n}-E"), pair, &[first, second])
}

pub(super) fn run(dir: &Path, run: Uuid, warm: &[Seat], start: Instant) -> io::Result<()> {
    finish(dir, run, 1, warm)?;
    for n in 2..=10 {
        require(
            start.elapsed() < Duration::from_secs(300),
            "control lifetime",
        )?;
        checkpoint(dir, run, &format!("cycle-{n}-B"), &[], &[])?;
        let mut pair = vec![];
        let result = (|| -> io::Result<()> {
            pair.push(Seat::start(dir, false, true)?);
            checkpoint(dir, run, &format!("cycle-{n}-F"), &pair, &[])?;
            pair.push(Seat::start(dir, false, false)?);
            finish(dir, run, n, &pair)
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
    require(
        start.elapsed() < Duration::from_secs(300),
        "control lifetime",
    )
}
