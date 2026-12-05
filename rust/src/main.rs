//! `browser-terminal [--config <path>] [--ui <path>]`
//!
//! * `--config` — the config file (default: the Node server's location).
//!   Its directory is the config directory: `sessions.json` (the session
//!   store) and `audit.log` live there.
//! * `--ui` — serve this file as the page instead of the build's default
//!   (debug: the repo's `src/ui.html` from disk; release: the embedded copy).
//! * `--launch-probe <file>` — answer "the launch works" into that file and
//!   exit, starting nothing. It has to be the first argument. The launcher
//!   interprets no arguments, so this is how an entry binary is checked
//!   (BT-001; spike S4).
//! * `--replace-launcher <dir>` — replace the install's entry binaries
//!   (`bt`, `btw.exe`) with the builds in that directory, one at a time,
//!   and exit (BT-001 FR-9). With `--expect-launcher-version <v>` the new
//!   entries must report that version. If no entry works any more (Unix
//!   has only `bt`, and a replacement killed half-way can leave it
//!   missing), run this from the slot directly:
//!   `<install>/slots/<slot>/browser-terminal --replace-launcher <dir>`.
//!   (Started from the slot without arguments, the server also puts an
//!   interrupted replacement's earlier launcher back — in the background
//!   after the bind; its `install: …` line says whether that worked.)
//! * `--dev-trim-scrollback <cap>` — DEVELOPMENT ONLY. Trim stdin to stdout
//!   with the scrollback algorithm and exit (Node/Rust parity check,
//!   BT-003 NFR-1).
//!
//! The start, in order (BT-003 FR-7, FR-10, FR-20):
//!
//! 1. read the config and the session store — reading only: the restore is
//!    planned, nothing is started, moved or written;
//! 2. bind the listener (a start that cannot bind has changed nothing);
//! 3. serve — sessions answer 503 for now;
//! 4. execute the restore, once: move an unusable store aside, start the
//!    shells, record the outcome in the audit log;
//! 5. open up: saves are allowed and sessions are served.
//!
//! On Ctrl+C: stop serving, take the final snapshot, kill the shells, let
//! the disk thread finish — and only then release the port.

use browser_terminal::audit::{audit_log_path, AuditLog};
use browser_terminal::coordinator::{BacklogDir, Coordinator, CoreConfig, StoreTarget};
use browser_terminal::disk::DiskQueue;
use browser_terminal::perf::PerfLog;
use browser_terminal::server::{router, AppState, Sockets, UiSource, SOCKET_DRAIN_TIMEOUT};
use browser_terminal::{config, install, launcher_swap, pty, scrollback, store, VERSION};
use bt_install::layout;
use std::future::IntoFuture;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

struct Args {
    config: Option<PathBuf>,
    ui: Option<PathBuf>,
    dev_trim_scrollback: Option<usize>,
    replace_launcher: Option<PathBuf>,
    expect_launcher_version: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut args =
        Args { config: None, ui: None, dev_trim_scrollback: None, replace_launcher: None, expect_launcher_version: None };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--config" => args.config = Some(value()?.into()),
            "--ui" => args.ui = Some(value()?.into()),
            "--dev-trim-scrollback" => {
                args.dev_trim_scrollback = Some(value()?.parse().map_err(|_| "--dev-trim-scrollback needs a byte count")?)
            }
            "--replace-launcher" => args.replace_launcher = Some(value()?.into()),
            "--expect-launcher-version" => args.expect_launcher_version = Some(value()?),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(args)
}

fn fail(message: impl std::fmt::Display) -> ! {
    eprintln!("{message}");
    std::process::exit(1);
}

fn trim_stdin(cap: usize) -> ! {
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).unwrap_or_else(|e| fail(e));
    std::io::stdout().write_all(scrollback::trim_scrollback(&input, cap)).unwrap_or_else(|e| fail(e));
    std::process::exit(0);
}

/// `--launch-probe <file>`, if that is how the process was started.
fn answer_launch_probe() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(layout::PROBE_ARG)) {
        return;
    }
    let (Some(file), None) = (args.next(), args.next()) else {
        fail(format!("{} needs exactly one value: the file to answer into", layout::PROBE_ARG));
    };
    match install::answer_probe(std::path::Path::new(&file)) {
        Ok(()) => std::process::exit(0),
        Err(e) => fail(format!("cannot answer the launch probe: {e}")),
    }
}

/// `--replace-launcher <dir>`: replace the entry binaries of the install
/// this product runs from, then exit — 0 when every entry is the new build.
fn replace_launcher(new_builds: &std::path::Path, expect_version: Option<&str>) -> ! {
    let Some((install_dir, _slot)) = install::current_install() else {
        fail("--replace-launcher works only from an installed copy (<install>/slots/<a|b|c>/browser-terminal)");
    };
    println!("replacing the launcher in {}", install_dir.display());
    let probe = |entry: &std::path::Path| install::probe_entry(entry, install::PROBE_TIMEOUT);
    // Debug builds only: end the process at a named stage, for the tests
    // that cut a replacement off (`BT_DEBUG_SWAP_DIE_AT=bt.exe:mid-copy`).
    let at = |entry: &str, stage: launcher_swap::Stage| {
        if cfg!(debug_assertions) && std::env::var("BT_DEBUG_SWAP_DIE_AT").ok() == Some(format!("{entry}:{}", stage.name())) {
            std::process::exit(99);
        }
        true
    };
    let swap = launcher_swap::Swap {
        install: &install_dir,
        new_builds,
        entries: layout::ENTRY_FILES,
        expect_version,
        probe: &probe,
        at: &at,
    };
    let (done, failed) = launcher_swap::replace_all(&swap);
    for (entry, outcome) in &done {
        println!("  {entry}: {outcome}");
    }
    match failed {
        None => std::process::exit(0),
        Some((entry, error)) => fail(format!("  {entry}: NOT replaced: {error}")),
    }
}

/// A future that resolves when the process is asked to stop: Ctrl+C, and
/// the other ways an operating system ends a console program — Ctrl+Break,
/// the console window closing, a logoff, a system shutdown (Windows);
/// SIGTERM and SIGHUP (Unix).
///
/// All of them must lead to `shutdown`, which saves the open tabs BEFORE
/// the shells end. A shell that ends while its session is still listed has
/// exited as far as the coordinator can tell, and an exit closes the tab
/// (BT-003 FR-32): without this, a reboot could turn every open tab into a
/// past session instead of restoring it (FR-33).
///
/// The listeners are REGISTERED when this function returns (not when the
/// future is first polled, as with `tokio::signal::ctrl_c()`), and a
/// registration failure is returned instead of being mistaken for a
/// request to stop. Call inside the runtime.
fn interrupt_listener() -> std::io::Result<impl std::future::Future<Output = ()>> {
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        // A process can be told to ignore Ctrl+C, and its children inherit
        // that (a parent started with CREATE_NEW_PROCESS_GROUP, `start /b`,
        // a script host). The handlers below are then never called for
        // Ctrl+C and the server cannot be stopped that way. Undo it for
        // this process: Ctrl+C is a request to stop here, whoever started
        // it. (Without a console the call fails; there is no Ctrl+C then.)
        // SAFETY: a plain Win32 call with no pointers to keep alive.
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0);
        }
        let mut ctrl_c = windows::ctrl_c()?;
        let mut ctrl_break = windows::ctrl_break()?;
        let mut close = windows::ctrl_close()?;
        let mut logoff = windows::ctrl_logoff()?;
        let mut shutdown = windows::ctrl_shutdown()?;
        Ok(async move {
            tokio::select! {
                _ = ctrl_c.recv() => {}
                _ = ctrl_break.recv() => {}
                _ = close.recv() => {}
                _ = logoff.recv() => {}
                _ = shutdown.recv() => {}
            }
            // The listeners stay for as long as the process lives. With
            // none left, the next Ctrl+C would go to the system's default
            // handler, which ends the process on the spot (exit code
            // 0xC000013A) — in the middle of the final snapshot, with the
            // shells still running. A second Ctrl+C while the server is
            // stopping (an impatient user, a key that repeats) is heard
            // here and changes nothing: the stop already under way goes on.
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = ctrl_c.recv() => {}
                        _ = ctrl_break.recv() => {}
                        _ = close.recv() => {}
                        _ = logoff.recv() => {}
                        _ = shutdown.recv() => {}
                    }
                }
            });
        })
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        Ok(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
                _ = hangup.recv() => {}
            }
        })
    }
}

/// Bind the listener. The second value is another handle on the same
/// socket: while it lives the port stays taken, also after the server
/// stopped accepting (see the end of `main`).
fn bind(addr: &str) -> std::io::Result<(tokio::net::TcpListener, std::net::TcpListener)> {
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    let hold = listener.try_clone()?;
    Ok((tokio::net::TcpListener::from_std(listener)?, hold))
}

fn main() {
    answer_launch_probe();
    browser_terminal::update::spawn::answer_internal_modes();
    let args = parse_args().unwrap_or_else(|e| fail(e));
    if let Some(cap) = args.dev_trim_scrollback {
        trim_stdin(cap);
    }
    if let Some(new_builds) = &args.replace_launcher {
        replace_launcher(new_builds, args.expect_launcher_version.as_deref());
    }
    if args.expect_launcher_version.is_some() {
        fail("--expect-launcher-version goes with --replace-launcher");
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| fail(format!("failed to start the runtime: {e}")));
    runtime.block_on(serve(args))
}

async fn serve(args: Args) {

    let cfg_path = args.config.unwrap_or_else(config::default_config_path);
    let loaded = config::load_or_create(&cfg_path)
        .unwrap_or_else(|e| fail(format!("failed to load config {}: {e}", cfg_path.display())));
    if loaded.created {
        eprintln!("created config at {}", cfg_path.display());
    }
    let cfg = loaded.cfg;
    let config_dir = loaded.dir;

    // Everything that can refuse the start happens BEFORE anything is
    // changed: read the store and plan the restore (reading only), then
    // bind. Only then are files moved and shells started — an exit from
    // there on goes through `shutdown`.
    let store_file = store::store_path(&config_dir);
    let reading = cfg.persist_sessions.then(|| store::read_store(&store_file));

    let addr = format!("{}:{}", cfg.bind, cfg.port);
    let (listener, port_hold) = bind(&addr).unwrap_or_else(|e| fail(format!("failed to bind {addr}: {e}")));

    // Where the output of a client that stopped reading waits (BT-006
    // FR-25). What a server that did not get to stop (a crash, a kill)
    // left there is removed: its connections are gone, nobody can ask for
    // it. A running server's files — one started with another config file
    // in this directory — are told apart by the lock it holds, and stay.
    // Only after the bind — a start that is refused changes nothing.
    let backlog = BacklogDir::in_config_dir(&config_dir);
    backlog.remove_orphans();

    // Ctrl+C is taken over before the first shell exists as well: from the
    // moment a shell runs, an interrupt must lead to `shutdown`, never to
    // the default handler ending the process with the shells left behind.
    // A listener that cannot be registered refuses the start (no shell
    // exists yet), with the reason.
    let interrupt =
        interrupt_listener().unwrap_or_else(|e| fail(format!("failed to listen for Ctrl+C and stop requests: {e}")));
    tokio::pin!(interrupt);

    let disk = DiskQueue::start();
    let audit = AuditLog::new(audit_log_path(&config_dir, cfg.audit_log.as_deref()), disk.clone());
    let coordinator = Coordinator::start(
        CoreConfig {
            shell: pty::shell_command(cfg.shell.as_deref()),
            scrollback_cap: cfg.scrollback_bytes,
            machine: config::resolve_machine_label(&cfg),
            home: config::home_dir(),
            store: cfg.persist_sessions.then(|| StoreTarget::new(store_file, disk.clone())),
            audit: Some(audit.clone()),
        },
        pty::native_backend(),
    );

    println!("browser-terminal v{VERSION} listening on http://{addr}/?token=<redacted>");
    println!("config: {}", cfg_path.display());
    if cfg.api_enabled {
        println!("agent API: enabled");
    }
    // How this process was launched (the launcher's version; a start from
    // the previous generation says so and why — BT-001 FR-8, FR-9).
    for line in install::LaunchInfo::from_env().map(|launch| launch.startup_lines()).unwrap_or_default() {
        println!("{line}");
    }
    // What the launcher leaves to the product: only now, after the bind (a
    // start that is refused has changed nothing), and off the serving
    // path — checking an entry starts processes.
    if let Some((install_dir, _slot)) = install::current_install() {
        std::thread::spawn(move || {
            for line in install::startup_housekeeping(&install_dir) {
                println!("{line}");
            }
        });
    }

    // The executing half of the restore, exactly once. It is queued here,
    // before the first request can be served, so it runs ahead of anything
    // a client can cause; `ready` turns only when it has been executed, and
    // until then sessions answer 503.
    let ready = Arc::new(AtomicBool::new(false));
    let restored = coordinator.begin_restore(reading);
    tokio::spawn({
        let ready = ready.clone();
        async move {
            if restored.await.is_ok() {
                ready.store(true, Ordering::Release);
            }
        }
    });

    let sockets = Sockets::default();
    let state = Arc::new(AppState {
        cfg,
        coordinator: coordinator.clone(),
        ui: args.ui.map(UiSource::File).unwrap_or_else(UiSource::default_for_build),
        version: VERSION,
        ready,
        audit: Some(audit),
        perf: Some(PerfLog::in_dir(&config_dir, disk.clone())),
        backlog: backlog.clone(),
        sockets: sockets.clone(),
    });
    let serve = axum::serve(listener, router(state)).into_future();
    let served = tokio::select! {
        result = serve => result,
        _ = &mut interrupt => Ok(()),
    };
    // Stop the shells before the process goes, on every path: a session
    // must not outlive the server that owns it. `shutdown` runs after a
    // restore still in progress (the coordinator handles its commands one
    // at a time), takes the final snapshot of the sessions, and answers
    // only after the shells have been killed.
    coordinator.shutdown().await;
    // The clients have been queued the note and the close. Give the socket
    // tasks the time to deliver them — and what a client had not read yet
    // before them (BT-006 FR-25): a client that reads is done at once, one
    // that does not is given up on after its grace, and nothing waits
    // longer than this.
    let _ = tokio::time::timeout(SOCKET_DRAIN_TIMEOUT, sockets.drained()).await;
    // The snapshot and the last audit lines are on the disk thread's
    // queue: let it finish before the process ends.
    let _ = tokio::task::spawn_blocking(move || disk.flush()).await;
    // This server's backlog files go with it: the connections they were
    // kept for have ended, or were given their time above.
    backlog.remove_own();
    // Only now is the port given up: a successor that could bind before
    // the snapshot is on disk would restore the store as it was before it,
    // and its first save would then replace the snapshot.
    drop(port_hold);
    if let Err(e) = served {
        fail(format!("server error: {e}"));
    }
    std::process::exit(0);
}
