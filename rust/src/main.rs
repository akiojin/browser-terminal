//! `browser-terminal [--config <path>] [--ui <path>]`
//!
//! * `--config` — the config file (default: the Node server's location).
//!   Its directory is the config directory: `sessions.json` (the session
//!   store) and `audit.log` live there.
//! * `--ui` — serve this file as the page instead of the build's default
//!   (debug: the repo's `src/ui.html` from disk; release: the embedded copy).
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
use browser_terminal::coordinator::{Coordinator, CoreConfig, StoreTarget};
use browser_terminal::disk::DiskQueue;
use browser_terminal::perf::PerfLog;
use browser_terminal::server::{router, AppState, UiSource};
use browser_terminal::{config, idle, pty, scrollback, store, VERSION};
use std::future::IntoFuture;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

struct Args {
    config: Option<PathBuf>,
    ui: Option<PathBuf>,
    dev_trim_scrollback: Option<usize>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args { config: None, ui: None, dev_trim_scrollback: None };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--config" => args.config = Some(value()?.into()),
            "--ui" => args.ui = Some(value()?.into()),
            "--dev-trim-scrollback" => {
                args.dev_trim_scrollback = Some(value()?.parse().map_err(|_| "--dev-trim-scrollback needs a byte count")?)
            }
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

#[tokio::main]
async fn main() {
    let args = parse_args().unwrap_or_else(|e| fail(e));
    if let Some(cap) = args.dev_trim_scrollback {
        trim_stdin(cap);
    }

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

    // Ctrl+C is taken over before the first shell exists as well: from the
    // moment a shell runs, an interrupt must lead to `shutdown`, never to
    // the default handler ending the process with the shells left behind.
    // A listener that cannot be registered refuses the start (no shell
    // exists yet), with the reason.
    let interrupt =
        interrupt_listener().unwrap_or_else(|e| fail(format!("failed to listen for Ctrl+C and stop requests: {e}")));
    tokio::pin!(interrupt);

    let idle_timeout = idle::timeout(cfg.idle_timeout_minutes);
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
            idle_timeout,
        },
        pty::native_backend(),
    );

    println!("browser-terminal v{VERSION} listening on http://{addr}/?token=<redacted>");
    println!("config: {}", cfg_path.display());
    if cfg.api_enabled {
        println!("agent API: enabled");
    }
    if idle_timeout.is_some() {
        println!("session idle timeout: {} minute(s)", cfg.idle_timeout_minutes);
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

    let state = Arc::new(AppState {
        cfg,
        coordinator: coordinator.clone(),
        ui: args.ui.map(UiSource::File).unwrap_or_else(UiSource::default_for_build),
        version: VERSION,
        ready,
        audit: Some(audit),
        perf: Some(PerfLog::in_dir(&config_dir, disk.clone())),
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
    // The snapshot and the last audit lines are on the disk thread's
    // queue: let it finish before the process ends.
    let _ = tokio::task::spawn_blocking(move || disk.flush()).await;
    // Only now is the port given up: a successor that could bind before
    // the snapshot is on disk would restore the store as it was before it,
    // and its first save would then replace the snapshot.
    drop(port_hold);
    if let Err(e) = served {
        fail(format!("server error: {e}"));
    }
    std::process::exit(0);
}
