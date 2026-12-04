//! `browser-terminal [--config <path>] [--ui <path>] [--dev-restore-from <path>]`
//!
//! * `--config` — the config file (default: the Node server's location).
//! * `--ui` — serve this file as the page instead of the build's default
//!   (debug: the repo's `src/ui.html` from disk; release: the embedded copy).
//! * `--dev-restore-from` — DEVELOPMENT ONLY. Read a store in the
//!   `sessions.json` format once at start and recreate its sessions. It
//!   exists so the conformance harness can check `hello.restored` and
//!   `replay_end` on the wire. Nothing is ever written back: persistence is
//!   not part of this slice, and a normal start does not read any store.
//! * `--dev-trim-scrollback <cap>` — DEVELOPMENT ONLY. Trim stdin to stdout
//!   with the scrollback algorithm and exit (Node/Rust parity check,
//!   BT-003 NFR-1).

use browser_terminal::coordinator::{Coordinator, CoreConfig};
use browser_terminal::server::{router, AppState, UiSource};
use browser_terminal::{config, pty, restore, scrollback, VERSION};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

struct Args {
    config: Option<PathBuf>,
    ui: Option<PathBuf>,
    dev_restore_from: Option<PathBuf>,
    dev_trim_scrollback: Option<usize>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args { config: None, ui: None, dev_restore_from: None, dev_trim_scrollback: None };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--config" => args.config = Some(value()?.into()),
            "--ui" => args.ui = Some(value()?.into()),
            "--dev-restore-from" => args.dev_restore_from = Some(value()?.into()),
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

/// A future that resolves on Ctrl+C. The listener is REGISTERED when this
/// function returns (not when the future is first polled, as with
/// `tokio::signal::ctrl_c()`), and a registration failure is returned
/// instead of being mistaken for an interrupt. Call inside the runtime.
fn interrupt_listener() -> std::io::Result<impl std::future::Future<Output = ()>> {
    #[cfg(windows)]
    let mut signal = tokio::signal::windows::ctrl_c()?;
    #[cfg(unix)]
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    Ok(async move {
        signal.recv().await;
    })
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

    let coordinator = Coordinator::start(
        CoreConfig {
            shell: pty::shell_command(cfg.shell.as_deref()),
            scrollback_cap: cfg.scrollback_bytes,
            machine: config::resolve_machine_label(&cfg),
            home: config::home_dir(),
        },
        pty::native_backend(),
    );

    // Everything that can refuse the start happens BEFORE any shell exists:
    // read and plan the restore (pure), then bind. Only then are shells
    // started — an exit from here on goes through `shutdown`.
    let plan = args.dev_restore_from.as_ref().map(|path| {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| fail(format!("--dev-restore-from {}: {e}", path.display())));
        restore::plan_restore(&text)
            .unwrap_or_else(|| fail(format!("--dev-restore-from {}: not valid session data", path.display())))
    });

    let addr = format!("{}:{}", cfg.bind, cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| fail(format!("failed to bind {addr}: {e}")));

    // Ctrl+C is taken over before the first shell exists as well: from the
    // moment a shell runs, an interrupt must lead to `shutdown`, never to
    // the default handler ending the process with the shells left behind.
    // A listener that cannot be registered refuses the start (no shell
    // exists yet), with the reason.
    let interrupt = interrupt_listener().unwrap_or_else(|e| fail(format!("failed to listen for Ctrl+C: {e}")));
    tokio::pin!(interrupt);

    if let (Some(plan), Some(path)) = (plan, &args.dev_restore_from) {
        // The executing half of BT-003 FR-7. The listener is bound but not
        // served yet, so no client can attach before the restore is done.
        tokio::select! {
            restored = coordinator.execute_restore(plan) => {
                println!("dev restore: restored {restored} session(s) from {} (read-only, nothing is saved)", path.display());
            }
            _ = &mut interrupt => {
                // The coordinator handles its commands one at a time: the
                // shutdown runs after the restore in progress and ends
                // every shell that one started.
                coordinator.shutdown().await;
                std::process::exit(0);
            }
        }
    }
    println!("browser-terminal v{VERSION} listening on http://{addr}/?token=<redacted>");
    println!("config: {}", cfg_path.display());

    let state = Arc::new(AppState {
        cfg,
        coordinator: coordinator.clone(),
        ui: args.ui.map(UiSource::File).unwrap_or_else(UiSource::default_for_build),
        version: VERSION,
    });
    let serve = axum::serve(listener, router(state));
    let served = tokio::select! {
        result = serve => result,
        _ = &mut interrupt => Ok(()),
    };
    // Stop the shells before the process goes, on every path: a session
    // must not outlive the server that owns it. `shutdown` answers only
    // after the shells have been killed.
    coordinator.shutdown().await;
    if let Err(e) = served {
        fail(format!("server error: {e}"));
    }
    std::process::exit(0);
}
