//! Only the comparison build has a caller. Exercise the installed binary
//! with a fixed, self-terminating workload in a disposable data area.
use super::*;

pub fn answer_fixture() {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let result = match args.first().and_then(|a| a.to_str()) {
        Some(PROBE) => {
            println!("{} {PROTOCOL}", build::version());
            Ok(())
        }
        Some(RUN) => run(),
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
    let writer = Writer::default();
    writer.acquire(&area).map_err(io::Error::other)?;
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
        Some("stop") if args.len() == 3 => host.stop(seat, &args[2].to_string_lossy())?,
        _ => return Err(io::Error::other("bad fixture action")),
    };
    println!("{}", serde_json::to_string(&status)?);
    Ok(())
}

fn start(host: &Controller<'_>, seat: &str) -> io::Result<Status> {
    #[cfg(unix)]
    let (program, args) = (
        "/bin/sh",
        vec![
            "-c",
            "i=0; while [ $i -lt 600 ]; do echo tick; sleep 1; i=$((i+1)); done",
        ],
    );
    #[cfg(windows)]
    let (program, args) = (
        "powershell.exe",
        vec![
            "-NoProfile",
            "-NoLogo",
            "-NonInteractive",
            "-Command",
            // Exercise ConPTY with distinct visible changes on each tick.
            // Avoid pipeline formatting and cmdlet discovery in the relay's
            // intentionally minimal environment.
            "for ($i = 0; $i -lt 600; $i++) { [Console]::WriteLine($i); [Threading.Thread]::Sleep(1000) }",
        ],
    );
    host.start(
        seat,
        Uuid::new_v4(),
        SpawnSpec {
            program: program.into(),
            args: args.into_iter().map(str::to_owned).collect(),
            cwd: host.area.to_owned(),
            env: vec![],
            unset: vec![],
            cols: 80,
            rows: 24,
        },
    )
}

const SEAT: &str = "a1000001";

// In the update harness the host already owns the real store writer.
// Keep the test seat's state separate: a trial must still refuse unknown
// state in the real store until the later activation unit.
static UPDATE_WRITER: std::sync::OnceLock<Writer> = std::sync::OnceLock::new();

pub fn observe_update(dir: &Path) -> io::Result<()> {
    let writer = UPDATE_WRITER.get_or_init(Writer::default);
    writer.acquire(dir).map_err(io::Error::other)?;
    let host = Controller::new(writer)?;
    let status = if dir.join(super::super::STATE).try_exists()? {
        // An update may finish between two one-second ticks. Observe
        // output on the same PTY after attaching before sampling it.
        let initial = host.reconnect(SEAT)?;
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
                break next;
            }
            require(Instant::now() < deadline, "no output after reconnect")?;
        }
    } else {
        start(&host, SEAT)?
    };
    save(
        &dir.join(format!("seat-{}.json", std::process::id())),
        &status,
    )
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
        query::check(&dir, load(&dir.join("targets.json")))?;
    }
    Ok(())
}
