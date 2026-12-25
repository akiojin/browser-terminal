//! Only the comparison build has a caller. Exercise the installed binary
//! with a fixed, self-terminating workload in a disposable data area.
use super::*;

pub fn answer_fixture() {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let result = match args.first().and_then(|a| a.to_str()) {
        Some("--fixture-seat") => driver(&args[1..]),
        _ => return,
    };
    if let Err(e) = result {
        eprintln!("holder fixture: {e}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

fn driver(args: &[std::ffi::OsString]) -> io::Result<()> {
    let area = env::current_dir()?.canonicalize()?;
    let (install, _) =
        install::current_install().ok_or_else(|| io::Error::other("not installed"))?;
    let install = install.canonicalize()?;
    require(
        install == area.join("install")
            && area.starts_with(env::temp_dir().canonicalize()?)
            && area.join("holder-test").is_file()
            && args.len() >= 2,
        "not a disposable install",
    )?;
    if args[0] == "query" {
        return query::check(&area, load(&area.join("targets.json"))).map_err(io::Error::other);
    }
    placement::confirmed()?;
    let writer = Arc::new(Writer::default());
    writer.acquire(&area).map_err(io::Error::other)?;
    if args[0] == "speed" {
        let kept = super::super::host::Backend::new(writer, Keep::Disk);
        let own = pty::native_backend();
        println!(
            "own {}\nkept {}",
            speed(&*own, &area)?,
            speed(&kept, &area)?
        );
        return Ok(());
    }
    if args[0] == "handoff" {
        return exercise_handoff(&writer, load(&area.join("targets.json"))?);
    }
    let host = Controller::new(&writer)?;
    let seat = args[1]
        .to_str()
        .ok_or_else(|| io::Error::other("invalid seat id"))?;
    let status = match args[0].to_str() {
        Some("start") => {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let status = start(&host, seat)?;
            save(&area.join("listener"), &listener.local_addr()?)?;
            status
        }
        Some("inspect") => host.reconnect(seat)?,
        Some("ticks") => {
            let mut stream = host.follow(seat, None)?.unwrap();
            while stream.next()?.chunk.is_none() {}
            host.reconnect(seat)?
        }
        Some("overlap") => {
            let dir = seat_dir(&area, seat)?;
            let intent = load(&dir.join("intent"))?;
            // Signal only after the holder has accepted the writer's
            // Inspect. Keep the connection until the driver releases it.
            host.request_with_ack(&dir, &intent, Action::Inspect, || {
                io::stdout().write_all(&[1])?;
                io::stdout().flush()?;
                io::stdin().read_exact(&mut [0])
            })?;
            host.reconnect(seat)?
        }
        Some("listen") => start_program(&host, seat, true)?,
        // Somebody else has the place of the output already.
        Some("taken") => {
            let birth = Uuid::new_v4();
            let taken = transport::Listener::bind(Endpoint::Output(birth))?;
            let started = start_as(&host, seat, birth, false);
            drop(taken);
            #[cfg(unix)]
            transport::cleanup(Endpoint::Output(birth));
            require(started.is_err(), "started without a place for its output")?;
            return Ok(());
        }
        Some("flood") => start_flood(&host, seat, Keep::Disk)?,
        Some("flood-memory") => start_flood(&host, seat, Keep::Memory)?,
        // Each step is a host of its own, and ends without a farewell.
        Some("drain" | "first" | "gone" | "second" | "stuck" | "last") => {
            exercise_output(&host, seat, args[0].to_str().unwrap())?
        }
        Some("stop") if args.len() == 3 => host.stop(seat, &args[2].to_string_lossy())?,
        _ => return Err(io::Error::other("bad fixture action")),
    };
    println!("{}", serde_json::to_string(&status)?);
    Ok(())
}

/// What a host keeps between two processes: its history, and the record.
#[derive(Serialize, Deserialize)]
struct Notes {
    history: Vec<u8>,
    point: Option<Point>,
}

/// Read into `kept` until its text contains `end`.
fn read_until(stream: &mut Stream<'_, '_>, kept: &mut Notes, end: &str) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if String::from_utf8_lossy(&kept.history).contains(end) {
            return Ok(());
        }
        require(Instant::now() < deadline, "the output did not arrive")?;
        let message = stream.next()?;
        if let Some(chunk) = message.chunk {
            require(chunk.loss.is_none(), "lost output")?;
            if let Some(before) = &kept.point {
                chunk
                    .after
                    .verify_append(before, &chunk.bytes, &chunk.proof)?;
            }
            kept.history.extend(chunk.bytes);
            kept.point = Some(chunk.after);
        }
    }
}

/// The time to a terminal, and from a key to its echo (Issue #382).
fn speed(backend: &dyn pty::PtyBackend, area: &Path) -> io::Result<serde_json::Value> {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let sink: pty::EventSink = Box::new(move |event| {
        let bytes = match event {
            PtyEvent::Output(bytes) => bytes,
            PtyEvent::Kept(chunk) => chunk.bytes,
            PtyEvent::Exited | PtyEvent::NotStarted(_) | PtyEvent::NotKept(_) => return,
        };
        let _ = tx.lock().unwrap().send((Instant::now(), bytes));
    });
    let (program, args) = if cfg!(windows) {
        ("cmd.exe", vec!["/d", "/k", "prompt $g"])
    } else {
        ("/bin/sh", vec!["-c", "echo '>'; exec cat"])
    };
    let spec = SpawnSpec {
        program: program.into(),
        args: args.into_iter().map(str::to_owned).collect(),
        cwd: area.to_owned(),
        env: vec![],
        unset: vec![],
        cols: 80,
        rows: 24,
    };
    let start = Instant::now();
    let mut terminal = backend.spawn_seat("a1000001", Uuid::new_v4(), &spec, sink)?;
    let spawned = start.elapsed();
    let wait = Duration::from_secs(20);
    let gone = |_| io::Error::other("no output");
    loop {
        let (at, bytes) = rx.recv_timeout(wait).map_err(gone)?;
        if bytes.contains(&b'>') {
            let ready = at - start;
            thread::sleep(Duration::from_millis(500));
            while rx.try_recv().is_ok() {}
            let mut echoes = vec![];
            for i in 0..300u32 {
                // (No line gets long, and no two keys in a row are the same.)
                let key = b'a' + (i % 26) as u8;
                let sent = Instant::now();
                terminal.write(&[key])?;
                let taken = sent.elapsed();
                loop {
                    let (at, bytes) = rx.recv_timeout(wait).map_err(gone)?;
                    if bytes.contains(&key) {
                        echoes.push((at.saturating_duration_since(sent), taken));
                        break;
                    }
                }
                if i % 26 == 25 {
                    terminal.write(b"\r")?;
                    thread::sleep(Duration::from_millis(50));
                    while rx.try_recv().is_ok() {}
                }
            }
            (terminal.kill_handle())();
            (terminal.end_handle())();
            let at = |mut all: Vec<Duration>, share: usize| {
                all.sort();
                all[all.len() * share / 100].as_micros() as u64
            };
            let echo: Vec<_> = echoes.iter().map(|e| e.0).collect();
            let taken: Vec<_> = echoes.iter().map(|e| e.1).collect();
            return Ok(json!({
                "spawn_ms": spawned.as_millis() as u64, "first_output_ms": ready.as_millis() as u64,
                "echo_us": {"p50": at(echo.clone(), 50), "p95": at(echo.clone(), 95), "p99": at(echo, 99)},
                "write_us": {"p50": at(taken.clone(), 50), "p95": at(taken, 95)},
            }));
        }
    }
}

fn exercise_output(host: &Controller<'_>, seat: &str, step: &str) -> io::Result<Status> {
    let path = host.area.join("kept.json");
    let mut kept: Notes = if path.try_exists()? {
        load(&path)?
    } else {
        Notes {
            history: vec![],
            point: None,
        }
    };
    let lost = || io::Error::other("the place is not known");
    if let Some(point) = &kept.point {
        let proof = host.witness(seat, point.raw, point.out)?;
        require(proof == Some(point.witness()), "another witness")?;
    }
    let mut stream = host.follow(seat, kept.point.clone())?.ok_or_else(lost)?;
    let mut typing = host.typing(seat)?;
    match step {
        "first" => {
            read_until(&mut stream, &mut kept, "ready")?;
            typing.resize(100, 30)?;
            // The console of Windows takes the new size on a thread of its
            // own, and then paints the whole screen again (BT-009 FR-9).
            // What the program writes from here on comes only once.
            read_until(&mut stream, &mut kept, "<sized>")?;
            typing.write(b"one\r")?;
            read_until(&mut stream, &mut kept, "<one>")?;
            save(&path, &kept)?;
            let point = kept.point.clone().unwrap();
            require(
                !host.saved(seat, point.raw + 1, point.out + 1)?,
                "released an unknown place",
            )?;
            require(host.saved(seat, point.raw, point.out)?, "not released")?;
            require(
                host.saved(seat, point.raw, point.out)?,
                "notice not repeatable",
            )?;
            require(
                host.follow(seat, None)?.is_none(),
                "went back to what is released",
            )?;
            typing.write(b"two\r")?;
        }
        "gone" => {
            // Gives nothing back of what it has read, and is gone.
            read_until(&mut stream, &mut kept, "<two>")?;
            typing.write(b"three\r")?;
            read_until(&mut stream, &mut kept, "<three>")?;
            std::process::exit(0);
        }
        "drain" => {
            read_until(&mut stream, &mut kept, "<done>")?;
            save(&path, &kept)?;
            let point = kept.point.clone().unwrap();
            require(host.saved(seat, point.raw, point.out)?, "not released")?;
        }
        "second" => {
            read_until(&mut stream, &mut kept, "<three>")?;
            save(&path, &kept)?;
            let point = kept.point.clone().unwrap();
            require(host.saved(seat, point.raw, point.out)?, "not released")?;
        }
        "stuck" => {
            // Nobody reads this input. The seat has to end all the same.
            // The program has ended the line mode of the terminal, which
            // would throw away what no line can hold instead of waiting.
            // (The console of Windows takes in any amount.)
            read_until(&mut stream, &mut kept, "<raw>")?;
            let typed =
                thread::spawn(move || typing.write(&vec![b'x'; typing::UNREAD + 2 * INPUT]));
            thread::sleep(Duration::from_secs(1));
            #[cfg(unix)]
            require(!typed.is_finished(), "the input was not stuck")?;
            let done = host.end(seat)?;
            require(done.exited, "not ended")?;
            let _ = typed.join();
        }
        _ => while !stream.next()?.over {},
    }
    host.reconnect(seat)
}

fn start(host: &Controller<'_>, seat: &str) -> io::Result<Status> {
    start_program(host, seat, false)
}

fn start_program(host: &Controller<'_>, seat: &str, listen: bool) -> io::Result<Status> {
    start_as(host, seat, Uuid::new_v4(), listen)
}

/// More than the holder keeps in memory while files can be written.
fn start_flood(host: &Controller<'_>, seat: &str, keep: Keep) -> io::Result<Status> {
    #[cfg(unix)]
    let program = "seq -w 1 250000; echo '<done>'; sleep 600";
    #[cfg(windows)]
    let program = "$t = [Text.StringBuilder]::new(); foreach ($i in 1..250000) { [void]$t.Append($i.ToString('d6')).Append(\"`r`n\"); if ($i % 1000 -eq 0) { [Console]::Write($t.ToString()); [void]$t.Clear() } }; [Console]::WriteLine('<done>'); [Threading.Thread]::Sleep(600000)";
    start_shell(host, seat, Uuid::new_v4(), program, keep)
}

fn start_as(host: &Controller<'_>, seat: &str, birth: Uuid, listen: bool) -> io::Result<Status> {
    #[cfg(unix)]
    let program = if listen {
        "stty -echo; echo ready; until [ \"$(stty size)\" = '30 100' ]; do sleep 0.1; done; echo '<sized>'; for i in 1 2 3; do read l; echo \"<$l>\"; done; stty raw; echo '<raw>'; sleep 600"
    } else {
        "i=0; while [ $i -lt 600 ]; do echo tick; sleep 1; i=$((i+1)); done"
    };
    // Exercise ConPTY with distinct visible changes on each tick.
    #[cfg(windows)]
    let program = if listen {
        "[Console]::WriteLine('ready'); while ([Console]::WindowWidth -ne 100 -or [Console]::WindowHeight -ne 30) { [Threading.Thread]::Sleep(100) }; [Console]::WriteLine('<sized>'); foreach ($i in 1..3) { $l = ''; while (($k = [Console]::ReadKey($true)).Key -ne 'Enter') { $l += $k.KeyChar }; [Console]::WriteLine('<' + $l + '>') }; [Console]::WriteLine('<raw>'); [Threading.Thread]::Sleep(600000)"
    } else {
        "for ($i = 0; $i -lt 600; $i++) { [Console]::WriteLine($i); [Threading.Thread]::Sleep(1000) }"
    };
    start_shell(host, seat, birth, program, Keep::Disk)
}

fn start_shell(
    host: &Controller<'_>,
    seat: &str,
    birth: Uuid,
    command: &str,
    keep: Keep,
) -> io::Result<Status> {
    #[cfg(unix)]
    let (program, args) = ("/bin/sh", ["-c", command]);
    // Avoid pipeline formatting and cmdlet discovery in the relay's
    // intentionally minimal environment.
    #[cfg(windows)]
    let (program, args) = (
        "powershell.exe",
        [
            "-NoProfile",
            "-NoLogo",
            "-NonInteractive",
            "-Command",
            command,
        ],
    );
    host.start(
        seat,
        birth,
        SpawnSpec {
            program: program.into(),
            args: args.map(str::to_owned).into(),
            cwd: host.area.to_owned(),
            env: vec![],
            unset: vec![],
            cols: 80,
            rows: 24,
        },
        keep,
    )
}

const SEAT: &str = "a1000001";

// In the update harness the host already owns the real store writer.
// Keep the test seat's state separate: a trial must still refuse unknown
// state in the real store until the later activation unit.
static UPDATE_WRITER: std::sync::OnceLock<Writer> = std::sync::OnceLock::new();

static OWNER_TARGETS: std::sync::OnceLock<Vec<query::Target>> = std::sync::OnceLock::new();
static TRIAL_TARGETS: std::sync::OnceLock<(PathBuf, Vec<query::Target>)> =
    std::sync::OnceLock::new();

pub fn fixture_target(id: &str, status: &Status) -> serde_json::Value {
    let seat = json!({
        "area": vec![1u8; 16], "boot": vec![2u8; 16],
        "holder": status.holder, "id": id,
        "birth": uuid::Uuid::parse_str(&status.birth).unwrap().into_bytes(),
        "assignment": 0, "launch_revision": null, "lock_revision": null, "history_start": 0
    });
    json!({"expected":seat, "record":{
        "version":1,"seat":seat,"history_end":0,"raw":0,"out":0,"last_id":0,
        "tail_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    }})
}

fn fixture_inventory(dir: &Path) -> io::Result<Vec<query::Target>> {
    let targets: Vec<query::Target> = load(&dir.join("targets.json"))?;
    require(
        targets.len() == 1 && targets[0].expected.id == SEAT,
        "incomplete fixture inventory",
    )?;
    Ok(targets)
}

fn record_owner(dir: &Path, status: &Status) -> io::Result<()> {
    save(
        &dir.join(format!("seat-{}.json", std::process::id())),
        status,
    )
}

fn adopt(writer: &Writer, targets: &[query::Target]) -> io::Result<()> {
    let (host, statuses) = Controller::take_over(writer, targets)?;
    let initial = &statuses[0];
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        thread::sleep(Duration::from_millis(100));
        let next = host.reconnect(SEAT)?;
        require(
            !next.exited
                && next.birth == initial.birth
                && next.holder == initial.holder
                && next.shell == initial.shell,
            "seat changed or exited while waiting for output",
        )?;
        if next.bytes > initial.bytes {
            return record_owner(host.area, &next);
        }
        require(Instant::now() < deadline, "no output after reconnect")?;
    }
}

pub fn observe_update(dir: &Path) -> io::Result<()> {
    let writer = UPDATE_WRITER.get_or_init(Writer::default);
    writer.acquire(dir).map_err(io::Error::other)?;
    if OWNER_TARGETS.get().is_some() {
        // The tray's Stop and Start: the same process still owns the seat.
        let status = Controller::new(writer)?.reconnect(SEAT)?;
        require(!status.exited, "seat no longer alive")?;
        return record_owner(dir, &status);
    }
    let targets = if dir.join(super::super::STATE).try_exists()? || TRIAL_TARGETS.get().is_some() {
        let targets = fixture_inventory(dir)?;
        if let Some((area, trial)) = TRIAL_TARGETS.get() {
            require(
                area == dir && trial == &targets,
                "inventory changed after Commit",
            )?;
        }
        adopt(writer, &targets)?;
        targets
    } else {
        let status = start(&Controller::new(writer)?, SEAT)?;
        record_owner(dir, &status)?;
        vec![serde_json::from_value(fixture_target(SEAT, &status))?]
    };
    OWNER_TARGETS
        .set(targets)
        .map_err(|_| io::Error::other("already owned"))
}

/// Whether this host has a seat to go on after it.
pub fn fixture_keeps() -> bool {
    OWNER_TARGETS.get().is_some()
}

pub fn surrender_update() -> io::Result<()> {
    if let Some(writer) = UPDATE_WRITER.get() {
        let targets = OWNER_TARGETS
            .get()
            .ok_or_else(|| io::Error::other("missing owner inventory"))?;
        let host = Controller::new(writer)?;
        host.surrender(targets)?;
        require(
            host.reconnect(SEAT).is_err(),
            "suspended writer regained access",
        )?;
        let birth = Uuid::from_bytes(targets[0].expected.birth);
        save(
            &host
                .area
                .join(format!("detached-{}.json", std::process::id())),
            &birth.to_string(),
        )?;
    }
    Ok(())
}

pub fn resume_update() -> io::Result<()> {
    if let Some(writer) = UPDATE_WRITER.get() {
        let targets = OWNER_TARGETS
            .get()
            .ok_or_else(|| io::Error::other("missing owner inventory"))?;
        adopt(writer, targets)?;
    }
    Ok(())
}

pub fn committed_update() -> io::Result<bool> {
    if let Some((dir, _)) = TRIAL_TARGETS.get() {
        observe_update(dir)?;
        return Ok(true);
    }
    Ok(false)
}

pub fn quit_update() -> io::Result<()> {
    if let Some(writer) = UPDATE_WRITER.get() {
        let host = Controller::new(writer)?;
        let status = host.reconnect(SEAT)?;
        host.stop(SEAT, &status.birth)?;
    }
    Ok(())
}

pub fn check_fixture_trial(area: &Path) -> Result<(), String> {
    if let Some((dir, previous)) = TRIAL_TARGETS.get() {
        let now = fixture_inventory(dir).map_err(|_| "update blocked: missing inventory")?;
        if &now != previous || dir.parent() != Some(area) {
            return Err("update blocked: changed inventory".into());
        }
        return query::check(dir, Ok(now));
    }
    let Ok(run) = env::var("BT_DEBUG_SUPERVISOR_RUN") else {
        return Ok(());
    };
    let Ok(run) = Uuid::parse_str(&run) else {
        return Err("invalid comparison run".into());
    };
    let dir = area.join(run.to_string());
    if !area
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .is_some_and(|name| name.starts_with("bt 更新 e2e-"))
        || !env::temp_dir()
            .canonicalize()
            .is_ok_and(|tmp| area.starts_with(tmp))
        || !dir.canonicalize().is_ok_and(|p| p == dir)
    {
        return Ok(());
    }
    let marker = dir.join("product-holder");
    if marker
        .try_exists()
        .map_err(|_| "cannot check fixture inventory")?
    {
        let targets = fixture_inventory(&dir).map_err(|_| "update blocked: missing inventory")?;
        query::check(&dir, Ok(targets.clone()))?;
        TRIAL_TARGETS
            .set((dir, targets))
            .map_err(|_| "concurrent trial")?;
    }
    Ok(())
}

// Exercise both a queued controller operation and an already-encoded
// request. The latter is sent from the very same PID as the new owner.
fn exercise_handoff(writer: &Writer, targets: Vec<query::Target>) -> io::Result<()> {
    let (old, before) = Controller::take_over(writer, &targets)?;
    let id = &targets
        .first()
        .ok_or_else(|| io::Error::other("empty inventory"))?
        .expected
        .id;
    let dir = seat_dir(old.area, id)?;
    let intent: Intent = load(&dir.join("intent"))?;
    let delayed = Request {
        generation: load(&dir.join("generation"))?,
        holder: before[0].holder,
        area: old.area.to_owned(),
        birth: before[0].birth.clone(),
        protocol: PROTOCOL,
        secret: load(&dir.join("secret"))?,
        action: Action::Stop,
        aside: false,
    };
    let mut stale = old
        .follow(id, None)?
        .ok_or_else(|| io::Error::other("no output"))?;
    old.surrender(&targets)?;
    // The holder itself must stop: ask it without the check of this side.
    // One message can have been under way.
    let mut late = 0;
    while stale.next_unchecked().is_ok() {
        late += 1;
        require(late < 2, "output for a former writer")?;
    }
    require(
        Controller::new(writer).is_err(),
        "reopened a suspended writer",
    )?;
    require(
        Controller::take_over(writer, &targets[1..]).is_err(),
        "resumed an incomplete inventory",
    )?;
    let (current, after) = Controller::take_over(writer, &targets)?;
    require(
        old.stop(id, &delayed.birth).is_err(),
        "old controller still active",
    )?;
    let mut link = query::connect_until(Instant::now() + spawn::RELAY_TIMEOUT, || {
        transport::connect(intent.endpoint()?, delayed.holder.pid)
    })?;
    send(&mut link, &delayed)?;
    require(receive::<Status>(&mut link).is_err(), "stale stop accepted")?;
    drop(link);
    for (target, prior) in targets.iter().zip(before) {
        let status = current.reconnect(&target.expected.id)?;
        require(
            status.holder == prior.holder
                && status.shell == prior.shell
                && status.birth == prior.birth
                && !status.exited,
            "lost a live seat",
        )?;
    }
    println!("{}", serde_json::to_string(&after)?);
    Ok(())
}

/// For the tests of a quit while a terminal is being started: that does not go
/// on for as long as this file is there.
pub(super) fn slow(area: &Path, what: &str) {
    while area.join(what).exists() {
        thread::sleep(Duration::from_millis(50));
    }
}

/// For the tests of a seat that cannot be ended: nothing in it is killed for as
/// long as this file is there.
#[cfg(unix)]
pub(super) fn ends(area: &Path) -> impl Fn(i32) -> bool + Send + 'static {
    let stays = area.join("stays");
    move |_| !stays.exists()
}
