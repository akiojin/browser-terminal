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
    let (install, _) = placement::confirmed()?;
    require(
        install == area.join("install")
            && area.starts_with(env::temp_dir().canonicalize()?)
            && area.join("holder-test").is_file()
            && args.len() >= 2,
        "not a disposable install",
    )?;
    let writer = Writer::default();
    writer.acquire(&area).map_err(io::Error::other)?;
    let host = Controller::new(&writer)?;
    let seat = args[1]
        .to_str()
        .ok_or_else(|| io::Error::other("invalid seat id"))?;
    let status = match args[0].to_str() {
        Some("start") => {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            #[cfg(unix)]
            let (program, args) = (
                "/bin/sh",
                vec![
                    "-c",
                    "i=0; while [ $i -lt 120 ]; do echo tick; sleep 1; i=$((i+1)); done",
                ],
            );
            #[cfg(windows)]
            let (program, args) = (
                "powershell.exe",
                vec![
                    "-NoProfile",
                    "-Command",
                    "1..600 | ForEach-Object { Write-Output tick; Start-Sleep 1 }",
                ],
            );
            let status = host.start(
                seat,
                Uuid::new_v4(),
                SpawnSpec {
                    program: program.into(),
                    args: args.into_iter().map(str::to_owned).collect(),
                    cwd: area.clone(),
                    env: vec![],
                    unset: vec![],
                    cols: 80,
                    rows: 24,
                },
            )?;
            save(&area.join("listener"), &listener.local_addr()?)?;
            status
        }
        Some("inspect") => host.reconnect(seat)?,
        Some("stop") if args.len() == 3 => host.stop(seat, &args[2].to_string_lossy())?,
        _ => return Err(io::Error::other("bad fixture action")),
    };
    println!("{}", serde_json::to_string(&status)?);
    Ok(())
}
