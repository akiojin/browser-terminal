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

    if let Some(path) = &args.dev_restore_from {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| fail(format!("--dev-restore-from {}: {e}", path.display())));
        // Plan first (pure), then execute: the two halves of BT-003 FR-7.
        let plan = restore::plan_restore(&text)
            .unwrap_or_else(|| fail(format!("--dev-restore-from {}: not valid session data", path.display())));
        let restored = coordinator.execute_restore(plan).await;
        println!("dev restore: restored {restored} session(s) from {} (read-only, nothing is saved)", path.display());
    }

    let addr = format!("{}:{}", cfg.bind, cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| fail(format!("failed to bind {addr}: {e}")));
    println!("browser-terminal v{VERSION} listening on http://{addr}/?token=<redacted>");
    println!("config: {}", cfg_path.display());

    let state = Arc::new(AppState {
        cfg,
        coordinator: coordinator.clone(),
        ui: args.ui.map(UiSource::File).unwrap_or_else(UiSource::default_for_build),
        version: VERSION,
    });
    let serve = axum::serve(listener, router(state));
    tokio::select! {
        result = serve => {
            if let Err(e) = result {
                fail(format!("server error: {e}"));
            }
        }
        _ = tokio::signal::ctrl_c() => {}
    }
    // Stop the shells before the process goes: a session must not outlive
    // the server that owns it.
    coordinator.shutdown().await;
    std::process::exit(0);
}
