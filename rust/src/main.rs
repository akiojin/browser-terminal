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
//! * `--trial <order>` — start as the candidate of an update (BT-002): on
//!   trial, changing nothing, until the predecessor hands over. Only the
//!   updater starts the product this way.
//! * `update status | check | apply [--now] | cancel` — ask the
//!   running product about updates (see `browser_terminal::update::cli`).
//!   It has to be the first argument.
//! * `restart` — have the running product hand over to another process of
//!   the same version, with the sessions that are kept apart going on (see
//!   `browser_terminal::update::restart`). It has to be the first argument.
//! * `--successor <id>` — start as that other process. Only the running
//!   product starts it this way.
//! * `supervisor list | stop <id> | quit` — see and end the sessions that
//!   are kept apart from the server, also while it does not run (see
//!   `browser_terminal::supervisor::cli`). It has to be the first argument.
//! * `autostart [on|off]` — say whether the install's fixed entry is
//!   registered to start at login, or register it / remove that
//!   (BT-005 FR-10). It has to be the first argument.
//! * `--dev-trim-scrollback <cap>` — DEVELOPMENT ONLY. Trim stdin to stdout
//!   with the scrollback algorithm and exit (Node/Rust parity check,
//!   BT-003 NFR-1).
//!
//! The start, in order (BT-003 FR-7, FR-10, FR-20):
//!
//! 1. read the config and bind (a start that cannot bind leaves no lock);
//! 2. claim the data directory, check for holders, then read the store.
//!    A trial plans read-only and takes ownership only after Commit;
//! 3. serve — sessions answer 503 for now;
//! 4. execute the restore, once: move an unusable store aside, start the
//!    shells, record the outcome in the audit log;
//! 5. open up: saves are allowed and sessions are served.
//!
//! On Ctrl+C: stop serving, take the final snapshot, kill the shells, let
//! the disk thread finish — and only then release the port.
//!
//! The tray (BT-005): once the server serves, an icon with a menu is put
//! up from this same process — unless the config says `tray_enabled =
//! false` or `BT_NO_TRAY` is set. (macOS: the icon lives on the process's
//! first thread, so everything below runs on a second one — see
//! `tray::with_main_thread`.) A candidate on trial has none until it
//! is committed and serves. "Stop server" in its menu ends the serving
//! exactly as Ctrl+C does and keeps the process and the icon; "Start
//! server" then starts it again as a fresh start does (the tabs are
//! restored); "Quit" is Ctrl+C. (Where the terminals are kept by holders,
//! only the serving ends, and the tabs go on: [`KeptOn`].)

use browser_terminal::audit::{audit_log_path, AuditLog};
use browser_terminal::coordinator::{BacklogDir, Coordinator, CoreConfig, Running, StoreTarget};
use browser_terminal::disk::DiskQueue;
use browser_terminal::perf::PerfLog;
use browser_terminal::server::{router, AppState, Sockets, UiSource, SOCKET_DRAIN_TIMEOUT};
use browser_terminal::stages;
use browser_terminal::tray::model::ItemId;
use browser_terminal::tray::service::{Service, Serving};
use browser_terminal::update::journal::{Journal, Phase, RecoveryOutcome, ServiceOutcome, UpdateOutcome};
use browser_terminal::update::resident::{Handover, UpdateHost, LAUNCHER_COMPAT};
use browser_terminal::update::trial::{Candidate, Ending, TrialState};
use browser_terminal::update::{build, handover, lock, now_ms, restart, trial};
use browser_terminal::{log_debug, log_info, log_warn};
use browser_terminal::{applog, autostart, config, diagnostics, install, launcher_swap, pty, scrollback, store, supervisor, tray};
use bt_install::layout;
use std::future::IntoFuture;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
#[path = "../spikes/291/mod.rs"]
mod comparison;

/// How long a handover waits until what was typed has reached the terminals.
const INPUT_GOES: std::time::Duration = std::time::Duration::from_secs(2);

/// How long an end waits for the record of an update that was committed just
/// before it. The user's tabs are saved by then.
const RECORD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

struct Args {
    config: Option<PathBuf>,
    ui: Option<PathBuf>,
    dev_trim_scrollback: Option<usize>,
    replace_launcher: Option<PathBuf>,
    expect_launcher_version: Option<String>,
    /// `--trial <order>`: this process is the candidate of an update.
    trial: Option<PathBuf>,
    /// `--successor <id>`: this process follows one that restarts.
    successor: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut args =
        Args {
        config: None,
        ui: None,
        dev_trim_scrollback: None,
        replace_launcher: None,
        expect_launcher_version: None,
        trial: None,
        successor: None,
    };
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
            "--trial" => args.trial = Some(value()?.into()),
            restart::SUCCESSOR_ARG => args.successor = Some(value()?),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
    if std::env::args_os().len() == 1 {
        args.config = comparison::login_config()
            .map_err(|_| "invalid comparison login fixture".to_owned())?;
    }
    Ok(args)
}

/// Set in a candidate on trial: the install whose `update/trial.log`
/// takes the reason when it cannot go on (it has no console).
static ON_TRIAL_IN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// End the process with `message` on its console and in the product's log
/// (if that is written yet). A message that may quote what was read — a
/// config's line, with its token — goes through [`fail_on_trial`], which
/// is given what may be kept.
fn fail(message: impl std::fmt::Display) -> ! {
    end(&message, &message)
}

fn end(message: &dyn std::fmt::Display, kept: &dyn std::fmt::Display) -> ! {
    eprintln!("{message}");
    applog::write(applog::Level::Warn, format_args!("cannot go on: {kept}"));
    applog::flush();
    std::process::exit(1);
}

/// [`fail`], for a start that may be a candidate's: `message` goes to the
/// console, and — on trial — `kept` to `update/trial.log`, which stays on
/// disk. `kept` must hold nothing read from the user's files: a path, an
/// address, the system's error.
fn fail_on_trial(message: impl std::fmt::Display, kept: impl std::fmt::Display) -> ! {
    if let Some(install) = ON_TRIAL_IN.get() {
        trial::log_the_end(install, &kept.to_string());
    }
    end(&message, &kept)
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

/// A future that resolves when the process is asked to stop, with what
/// asked (for the audit log, BT-006 FR-9): Ctrl+C, and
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
fn interrupt_listener() -> std::io::Result<impl std::future::Future<Output = String>> {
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
            let asked = tokio::select! {
                _ = ctrl_c.recv() => "Ctrl+C",
                _ = ctrl_break.recv() => "Ctrl+Break",
                _ = close.recv() => {
                    #[cfg(all(feature = "supervisor-lab", debug_assertions))]
                    comparison::window_closed();
                    "the console window was closed"
                }
                _ = logoff.recv() => "logoff",
                _ = shutdown.recv() => "system shutdown",
            };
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
            asked.to_string()
        })
    }
    #[cfg(unix)]
    {
        use browser_terminal::stop_reason;
        use tokio::signal::unix::{signal, SignalKind};
        stop_reason::note_senders();
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        Ok(async move {
            tokio::select! {
                _ = interrupt.recv() => stop_reason::describe("SIGINT", libc::SIGINT),
                _ = terminate.recv() => stop_reason::describe("SIGTERM", libc::SIGTERM),
                _ = hangup.recv() => stop_reason::describe("SIGHUP", libc::SIGHUP),
            }
        })
    }
}

/// What the audit log calls these two in the tray (BT-006 FR-9).
const QUIT: &str = "Quit in the tray";
const STOP: &str = "Stop server in the tray";
/// Written by the next version: only the one before it knows what asked.
const MEANWHILE: &str = "Quit, or a signal, during the update";

/// Whether the process was asked to end, by whatever [`interrupt_listener`]
/// hears. One listener for as long as the process lives: a signal that comes
/// while the server is on its way from serving to stopped, or back, counts too.
#[derive(Clone)]
struct Interrupt(tokio::sync::watch::Receiver<Option<String>>);
impl Interrupt {
    fn listen() -> std::io::Result<Interrupt> {
        let asked = interrupt_listener()?;
        let (tell, heard) = tokio::sync::watch::channel(None);
        tokio::spawn(async move {
            tell.send_replace(Some(asked.await));
            // (Kept: the end of the sender would be no answer.)
            tell.closed().await;
        });
        Ok(Interrupt(heard))
    }
    fn is_asked(&self) -> bool {
        self.0.borrow().is_some()
    }
    /// What asked.
    async fn asked(mut self) -> String {
        if let Ok(asked) = self.0.wait_for(Option::is_some).await {
            return asked.clone().unwrap_or_default();
        }
        std::future::pending().await
    }
    /// The same where [`restart::asked_to_end`] says that it was: that is known
    /// a moment before it is heard here, or it came before anybody listened.
    async fn asked_early(self) -> String {
        let heard = tokio::time::timeout(std::time::Duration::from_millis(200), self.asked()).await;
        heard.unwrap_or_else(|_| "a signal (SIGINT, SIGTERM or SIGHUP)".to_string())
    }
}

type ServeFuture = std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send>>;

/// Serve on `listener`. The second value ends that: said, or dropped, no
/// connection is taken any more, and each one there is ends with the request
/// it is answering. (One that a browser keeps open would otherwise go on
/// asking the server that was, also when another one serves.) The future is
/// done when all have ended.
fn service(listener: tokio::net::TcpListener, state: &Arc<AppState>) -> (ServeFuture, tokio::sync::oneshot::Sender<()>) {
    let (end, ends) = tokio::sync::oneshot::channel::<()>();
    let ends = async move {
        let _ = ends.await;
    };
    (Box::pin(axum::serve(listener, router(state.clone())).with_graceful_shutdown(ends).into_future()), end)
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

/// `--version` as the only argument: one line, and nothing is started
/// (no host, no install, no config is looked at).
fn answer_version() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--version") && args.next().is_none() {
        println!("browser-terminal {} ({}, {})", build::version(), browser_terminal::BUILD_COMMIT, build::TARGET);
        std::process::exit(0);
    }
}

fn main() {
    browser_terminal::stages::process_started();
    #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
    comparison::internal();
    #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
    browser_terminal::supervisor::holder::answer_fixture();
    #[cfg(any(windows, target_os = "macos"))]
    browser_terminal::supervisor::holder::answer();
    answer_version();
    answer_launch_probe();
    browser_terminal::installer::probe::answer_switch_probe();
    browser_terminal::update::spawn::answer_internal_modes();
    browser_terminal::update::cli::answer_update_command();
    supervisor::cli::answer_supervisor_command();
    restart::answer_restart_command();
    autostart::answer_autostart_command();
    browser_terminal::gate::answer_copy_token_command();
    if std::env::var_os(browser_terminal::profiles::runtime::MARKER).is_some() {
        fail("Managed profile environment: run install or start the server from an unassigned session or an external terminal.");
    }
    browser_terminal::installer::run::answer_install_command();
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
    // From here on the process is the resident product. macOS has its
    // user interface on the process's first thread — this one — and
    // nowhere else: there the product runs on a second thread, and this
    // one is kept for the tray icon. Elsewhere this is a plain call.
    tray::with_main_thread(move || reside(args));
}

/// The resident product: serve, and — with the tray's Stop and Start —
/// serve again, until the process is to end. Ends the process itself.
fn reside(args: Args) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| fail(format!("failed to start the runtime: {e}")));
    let mut resident = enter(&args);
    let args = &args;
    loop {
        match runtime.block_on(serve(args, &mut resident)) {
            Served::Exit(code) => {
                // The icon goes before the process does.
                resident.tray.close();
                resident.pass_quit_on();
                log_debug!("the process ends (exit code {code})");
                applog::flush();
                std::process::exit(code);
            }
            Served::Paused => {
                if let Some(why) = runtime.block_on(while_stopped(&mut resident)) {
                    if let Some(kept) = resident.kept.take() {
                        // (That the server stopped is on record. This is what
                        // ends the terminals that went on.)
                        kept.audit.record("server", "server", &format!("server stopping: {why} (after Stop server)"));
                        runtime.block_on(kept.quit());
                    }
                    #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
                    comparison::quit();
                    resident.tray.close();
                    log_debug!("the process ends: Quit, or asked to stop, while the server was stopped");
                    applog::flush();
                    std::process::exit(0);
                }
                resident.again = true;
            }
        }
    }
}

/// What lasts as long as the process: its place in the install and the
/// locks it holds there, and the tray. The server can stop and start
/// again in between (the tray's Stop and Start).
struct Resident {
    writer: Arc<supervisor::Writer>,
    cfg_path: PathBuf,
    installed: Option<Installed>,
    /// `--trial`: the candidate this process starts as. Taken by the
    /// first serving; a later one is an ordinary start.
    candidate: Option<Candidate>,
    started_as_candidate: bool,
    /// The trial lock, for as long as this process is on trial: from its
    /// first act to the moment it serves (then the host lock takes its
    /// place), or to the moment it gives up.
    trial_lock: Arc<std::sync::Mutex<Option<lock::Held>>>,
    /// The Job this process was started in (a candidate reports it).
    ambient_job: Option<browser_terminal::update::verdict::JobReport>,
    tray: Arc<Service>,
    /// The items picked in the tray's menu.
    picks: tokio::sync::mpsc::UnboundedReceiver<ItemId>,
    /// What was picked while everything was being handed over (never Quit).
    picked: std::collections::VecDeque<ItemId>,
    /// The server has served and stopped before in this process.
    again: bool,
    /// Known before the first shell exists.
    interrupt: Option<Interrupt>,
    /// What goes on while the server is stopped (BT-005 FR-19).
    kept: Option<KeptOn>,
    /// To whom everything was handed over.
    handed_over: Option<HandedOver>,
    /// Quit was picked while that was under way.
    quit_picked: bool,
}

impl Resident {
    /// The last act of a process that has handed over: if it was asked to end
    /// meanwhile, that was meant for bt, and the next version is told (BT-002
    /// FR-49).
    fn pass_quit_on(&mut self) {
        let (Some(next), Some(installed)) = (&self.handed_over, &self.installed) else { return };
        while let Ok(pick) = self.picks.try_recv() {
            self.quit_picked |= pick == ItemId::Quit;
        }
        if self.quit_picked || self.interrupt.as_ref().is_some_and(Interrupt::is_asked) {
            log_info!("asked to end after the handover: the next process ends in its place");
            let told = match next {
                HandedOver::Update(run_id) => browser_terminal::update::permit::leave_quit(&installed.dir, run_id),
                HandedOver::Restart => restart::pass_on_quit(&installed.dir),
            };
            if let Err(e) = told {
                log_warn!("the next process could not be told to end: {e}");
            }
        }
    }
}

/// To the next version, in the run of that id, or to another process of the
/// same version.
enum HandedOver {
    Update(String),
    Restart,
}

/// The tabs whose terminals do not end with the server, and what they are
/// saved with.
struct KeptOn {
    coordinator: Coordinator,
    backend: Arc<dyn pty::PtyBackend>,
    disk: DiskQueue,
    audit: AuditLog,
    /// Whether they are saved. That is settled for as long as they go on.
    persist: bool,
    /// The coordinator has them. (Not where the restore was on hold: then
    /// they are only what Quit ends.)
    restored: bool,
}
impl KeptOn {
    async fn quit(self) {
        self.coordinator.ends();
        self.coordinator.shutdown().await;
        let _ = tokio::task::spawn_blocking(move || self.disk.flush()).await;
    }
}

/// How one serving ended.
enum Served {
    /// The process ends, with this code.
    Exit(i32),
    /// The server stopped; the process and its tray stay.
    Paused,
}

/// The process's first acts, once: a Job of its own, and its place among
/// whoever is alive in the install.
fn enter(args: &Args) -> Resident {
    let cfg_path = args.config.clone().unwrap_or_else(config::default_config_path);

    // The Job this process was started in — a candidate reports it — and
    // then a Job of its own: the shells it starts end with it, however it
    // ends. Held until the process goes.
    let ambient_job = browser_terminal::update::job::ambient();
    #[cfg(windows)]
    match browser_terminal::update::job::own_the_process() {
        Ok(own) => std::mem::forget(own),
        Err(e) => log_warn!("the product could not be put into a job of its own ({e}); shells may outlive a killed server"),
    }

    // Who is alive in this install decides first (BT-002 FR-22). A
    // candidate takes the trial lock before anything else and keeps it; an
    // ordinary start leaves at once while a trial is under way, and closes
    // the runs nobody is carrying out any more when nobody is alive.
    let mut installed = install::current_install().map(|(dir, slot)| Installed { dir, slot, lock: None });
    let mut candidate = None;
    let mut trial_lock = None;
    if let Some(id) = &args.successor {
        // Whatever would keep it from serving is found while its
        // predecessor is still there to go on.
        restart::listen_early();
        let Some(installed) = &installed else { fail("--successor works only from an installed copy") };
        let loaded = config::load_existing(&cfg_path).map_err(|e| format!("the config cannot be used: {}", e.without_content()));
        let able = loaded.as_ref().map_err(Clone::clone).and_then(|loaded| supervisor::check_successor(&supervisor::data_dir(&loaded.dir)?));
        let quit = restart::take_turn(&installed.dir, id, able).unwrap_or_else(|why| fail(why));
        if let (true, Ok(loaded)) = (quit, loaded) {
            let area = supervisor::data_dir(&loaded.dir).unwrap_or_else(|why| fail(why));
            let (lines, code) = supervisor::cli::quit_after(&loaded.cfg, &area);
            lines.iter().for_each(|line| eprintln!("quit: {line}"));
            std::process::exit(code);
        }
    }
    if let Some(order_file) = &args.trial {
        let Some(installed) = installed.as_mut() else {
            fail("--trial works only from an installed copy (<install>/slots/<a|b|c>/browser-terminal)");
        };
        match lock::begin_trial(&installed.dir) {
            Ok(Some(held)) => {
                trial_lock = Some(held);
                let _ = ON_TRIAL_IN.set(installed.dir.clone());
            }
            Ok(None) => fail("another candidate is on trial in this install"),
            Err(e) => fail(format!("cannot take the trial lock: {e}")),
        }
        // (The order is the updater's own file: versions, slots, process
        // ids, a hash.)
        let order = trial::read_order(order_file, installed.slot).unwrap_or_else(|e| fail_on_trial(&e, &e));
        candidate = Some(Candidate::new(installed.dir.clone(), installed.slot, order));
    } else if let Some(installed) = installed.as_mut() {
        // Its predecessor is gone, and its locks go with it in a moment.
        let patience = if args.successor.is_some() { 10 } else { 0 };
        match lock::start_after(&installed.dir, std::time::Duration::from_secs(patience)) {
            Ok(lock::Start::Withdraw) => {
                println!("an update is being tried in this install; this start does nothing");
                std::process::exit(0);
            }
            Ok(lock::Start::AlreadyServing) => {
                log_info!("update: another instance of this install is its host; this one applies no updates")
            }
            Ok(lock::Start::Serve { host, .. }) => {
                installed.lock = Some(host);
                match handover::settle_at_start(&installed.dir, installed.slot, &stamp()) {
                    Ok(settled) => settled.lines.iter().for_each(|line| log_info!("{line}")),
                    Err(e) => log_warn!("update: the update record could not be read: {e}"),
                }
            }
            Err(e) => log_warn!("update: the install's locks cannot be used: {e}"),
        }
    } else {
        // The menu's update items stay grey for as long as this copy runs:
        // the reason is said here, once (Issue #249).
        log_warn!("update: {}", install::why_this_is_not_installed());
    }

    // The tray's side of things — nothing is shown, and nothing changed,
    // by this: the icon comes when the server serves (a candidate: when
    // it is committed, BT-005 FR-11).
    let install_dir = installed.as_ref().map(|installed| installed.dir.clone());
    let (tray, picks) = Service::new(cfg_path.clone(), install_dir, autostart::Place::for_this_build());
    Resident {
        writer: Arc::default(),
        cfg_path,
        installed,
        started_as_candidate: candidate.is_some(),
        candidate,
        trial_lock: Arc::new(std::sync::Mutex::new(trial_lock)),
        ambient_job: Some(ambient_job),
        tray,
        picks,
        again: false,
        interrupt: None,
        kept: None,
        handed_over: None,
        quit_picked: false,
        picked: Default::default(),
    }
}

/// The server is stopped and the tray is up: wait for "Start server"
/// (`None`), or for Quit or a request to end the process (what it was). What
/// the menu offers meanwhile — the token, the settings — is carried out.
async fn while_stopped(resident: &mut Resident) -> Option<String> {
    let heard = resident.interrupt.clone().expect("it has served");
    let interrupt = heard.clone().asked();
    tokio::pin!(interrupt);
    let tray = resident.tray.clone();
    let measuring = tray.keep_measured(None);
    tokio::pin!(measuring);
    let counting = async {
        match &resident.kept {
            Some(kept) => tray.follow_running(kept.coordinator.running()).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(counting);
    loop {
        if restart::asked_to_end() {
            return Some(heard.asked_early().await);
        }
        let pick = tokio::select! {
            asked = &mut interrupt => return Some(asked),
            never = &mut measuring => match never {},
            never = &mut counting => match never {},
            pick = async { resident.picked.pop_front() }, if !resident.picked.is_empty() => pick,
            pick = resident.picks.recv(), if resident.picked.is_empty() => pick,
        };
        match pick {
            Some(ItemId::Start) => return None,
            Some(ItemId::Quit) | None => return Some(QUIT.to_string()),
            Some(ItemId::Stop) => {}
            Some(pick) => {
                if let Err(why) = resident.tray.handle(pick, None).await {
                    log_warn!("tray: {why}");
                }
            }
        }
    }
}

/// Bind `addr`, trying again for a moment: the port a candidate just gave
/// back is free a moment after its process is gone.
async fn bind_again(addr: &str) -> std::io::Result<(tokio::net::TcpListener, std::net::TcpListener)> {
    let mut last = None;
    for _ in 0..100 {
        match bind(addr) {
            Ok(bound) => return Ok(bound),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Err(last.expect("at least one attempt"))
}

/// The install this product runs from, and what this process is in it.
struct Installed {
    dir: PathBuf,
    slot: bt_install::selection::Slot,
    /// The lock this process holds: the trial lock (a candidate) or the
    /// host lock (ordinary service). `None`: another instance of the same
    /// install is the host.
    lock: Option<lock::Held>,
}

fn stamp() -> String {
    now_ms().to_string()
}

/// How the serving ended.
enum Stop {
    /// Ctrl+C, or the listener failed.
    Asked(std::io::Result<()>),
    /// The permit is issued: the next version takes over.
    HandedOver,
    /// A candidate that was not confirmed.
    GaveUp { why: String, predecessor_gone: bool },
    /// "Stop server" in the tray: the serving ends, the process stays.
    Paused,
    /// The same, and the terminals go on. In it: whether the restore was
    /// executed.
    PausedAlone(bool),
}

/// Serve, once: from reading the config to giving up the port. `resident`
/// says what this process is in its install; a serving after the first
/// (`resident.again` — the tray's "Start server") is an ordinary start
/// that, where it cannot begin, leaves the process and its tray as they
/// are instead of ending them.
async fn serve(args: &Args, resident: &mut Resident) -> Served {
    let version = build::version();
    let cfg_path = resident.cfg_path.clone();
    let again = resident.again;
    let installed = &resident.installed;
    let candidate = resident.candidate.take();
    let on_trial = candidate.is_some();
    let trial_lock = resident.trial_lock.clone();

    // A candidate neither creates nor changes the config (FR-18): without
    // one there is no trial.
    let loaded = if on_trial {
        // What is wrong with a config quotes the config: the console gets
        // it, the log only that it could not be used.
        config::load_existing(&cfg_path).unwrap_or_else(|e| {
            let failed = format!("failed to load config {}", cfg_path.display());
            fail_on_trial(format!("{failed}: {e}"), format!("{failed}: {}", e.without_content()))
        })
    } else {
        match config::load_or_create(&cfg_path) {
            Ok(loaded) => loaded,
            Err(e) if again => {
                eprintln!("not started: failed to load config {}: {e}", cfg_path.display());
                // (The reason can quote the file: for the console only.)
                applog::write(applog::Level::Warn, format_args!("not started: the config {} cannot be used", cfg_path.display()));
                return Served::Paused;
            }
            Err(e) => {
                let failed = format!("failed to load config {}", cfg_path.display());
                fail_on_trial(format!("{failed}: {e}"), failed)
            }
        }
    };
    if loaded.created {
        log_warn!("created config at {}", cfg_path.display());
    }
    let mut cfg = loaded.cfg;
    // Keep the user's spelling for logs (including Windows short names).
    // Lock and access the session data through the same resolved directory.
    let config_dir = loaded.dir;
    let area = match supervisor::data_dir(&config_dir) {
        Ok(dir) => dir,
        Err(why) if again => {
            log_warn!("not started: {why}");
            return Served::Paused;
        }
        Err(why) => fail_on_trial(&why, &why),
    };
    // (Issue #124) How long the stages of the first read take: asked for
    // by the environment, written to perf.log in the config directory.
    if stages::asked_for(std::env::var(stages::ENV).ok().as_deref()) {
        stages::enable(&config_dir);
    }
    stages::startup_at("config_loaded");

    let addr = format!("{}:{}", cfg.bind, cfg.port);
    // A candidate is started the moment its predecessor has let go of the
    // port: it asks for a moment rather than once.
    let bound = if on_trial || (args.successor.is_some() && !again) { bind_again(&addr).await } else { bind(&addr) };
    let (listener, port_hold) = match bound {
        Ok(bound) => bound,
        Err(e) if again => {
            log_warn!("not started: failed to bind {addr}: {e}");
            return Served::Paused;
        }
        Err(e) => {
            let failed = format!("failed to bind {addr}: {e}");
            fail_on_trial(&failed, &failed)
        }
    };
    let mut port_hold = Some(port_hold);

    // Bind first so a refused bind still changes nothing. A different
    // port can share this store: never use a plan read before ownership.
    let writer = resident.writer.clone();
    let checked = if on_trial { supervisor::check_trial(&area) } else { writer.acquire(&area) };
    // Nobody else serves when a successor gives up, and the one that has
    // the area can be a command that is done in a moment.
    let checked = match checked {
        Err(_) if args.successor.is_some() && !again => {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                let checked = writer.acquire(&area);
                if checked.is_ok() || std::time::Instant::now() > until {
                    break checked;
                }
            }
        }
        checked => checked,
    };
    if let Err(why) = checked {
        if again {
            log_warn!("not started: {why}");
            return Served::Paused;
        }
        fail_on_trial(&why, &why);
    }
    // The product's own log (BT-006 FR-33): from here on this process owns
    // the directory. A candidate on trial writes nothing until its commit.
    if !on_trial {
        applog::start(&config_dir, &cfg.token);
        applog::set_debug(cfg.developer_mode());
    }
    // The tabs went on while the server was stopped: nothing is read or
    // started for them. Where they were never taken up, all is looked at anew.
    let mut kept = resident.kept.take();
    if let Some(never) = kept.take_if(|kept| !kept.restored) {
        never.coordinator.abandon().await;
    }
    // Whether the sessions are saved is settled anew only where nothing went
    // on: that is a start like any other.
    if let Some(none) = kept.take_if(|kept| {
        kept.persist != cfg.persist_sessions && *kept.coordinator.running().borrow() == Some(Running::Tabs(0))
    }) {
        none.quit().await;
    }
    if let Some(kept) = kept.as_ref().filter(|kept| kept.persist != cfg.persist_sessions) {
        cfg.persist_sessions = kept.persist;
        log_warn!("persist_sessions = {} counts from the next start of bt on: terminals are running", !kept.persist);
    }
    // A trial must refuse an incompatible handover. An owner can instead
    // show the hold, without ever giving a restore plan to the coordinator.
    let pending = Arc::new(supervisor::RestoreHold::default());
    // A quit that was not seen to its end holds the restore only for as long
    // as a terminal of it is not confirmed to be over (BT-005 FR-21).
    let (last_quit, over) = if on_trial || kept.is_some() { (vec![], Ok(())) } else { last_quit(&writer, cfg.persist_sessions) };
    let deferred = if on_trial { None } else { over.and_then(|()| supervisor::left_behind(&area)).err() };
    // An ordinary start comes here after a failed takeover too: a restart
    // after the commit, or the confirmed version brought back once its
    // predecessor was gone. We own the lock but not the seats: hold
    // (BT-001 FR-17, BT-002 FR-47).
    #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
    let deferred = deferred.or_else(|| if on_trial || kept.is_some() { None } else { comparison::owned(&area).err() });
    let store_file = store::store_path(&area);
    let reading = (cfg.persist_sessions && kept.is_none()).then(|| store::read_for_restore(&store_file, &config_dir));
    if let Some(why) = deferred {
        pending.record(&why, reading.as_ref());
    }
    stages::startup_at("store_planned");

    // Where the output of a client that stopped reading waits (BT-006
    // FR-25). What a server that did not get to stop (a crash, a kill)
    // left there is removed: its connections are gone, nobody can ask for
    // it. A running older server's own backlog lock still protects its files.
    // Only after the bind — a start that is refused changes nothing. A
    // candidate on trial removes nothing: that waits for the commit.
    let backlog = BacklogDir::in_config_dir(&config_dir);
    if !on_trial && pending.sessions().is_none() {
        backlog.remove_orphans();
    }

    // Ctrl+C is taken over before the first shell exists as well: from the
    // moment a shell runs, an interrupt must lead to `shutdown`, never to
    // the default handler ending the process with the shells left behind.
    // A listener that cannot be registered refuses the start (no shell
    // exists yet), with the reason.
    let heard = resident.interrupt.get_or_insert_with(|| {
        Interrupt::listen().unwrap_or_else(|e| {
            let failed = format!("failed to listen for Ctrl+C and stop requests: {e}");
            fail_on_trial(&failed, &failed)
        })
    });
    let heard = heard.clone();
    let interrupt = heard.clone().asked();
    tokio::pin!(interrupt);

    let disk = kept.as_ref().map_or_else(DiskQueue::start, |kept| kept.disk.clone());
    let audit = AuditLog::new(audit_log_path(&config_dir, cfg.audit_log.as_deref()), disk.clone());
    let core = CoreConfig {
        profiles_path: Some(area.join("profiles.json")),
        shell: pty::shell_command(cfg.shell.as_deref()),
        scrollback_cap: cfg.scrollback_bytes,
        machine: config::resolve_machine_label(&cfg),
        home: config::home_dir(),
        store: (cfg.persist_sessions && kept.is_none()).then(|| StoreTarget::new(store_file.clone(), disk.clone())),
        audit: Some(audit.clone()),
        profiles: cfg.profiles.iter().map(|profile| pty::profile_of(profile, cfg!(windows))).collect(),
    };
    let went_on = kept.is_some();
    let (coordinator, backend) = match kept {
        Some(kept) => {
            kept.coordinator.serve_again(core).await;
            (kept.coordinator, kept.backend)
        }
        None => {
            let backend = terminals(&writer, cfg.persist_sessions);
            (Coordinator::start(core, backend.clone()), backend)
        }
    };

    for line in last_quit {
        log_warn!("{line}");
        audit.record("server", "server", &line);
    }
    // Which experiments are on (BT-006 FR-35): known before the first page
    // is here, and told to the pages whenever it changes.
    let mut experiments = resident.tray.experiments();
    coordinator.set_experiments(experiments.borrow_and_update().clone());
    let experiments_task = tokio::spawn({
        let coordinator = coordinator.clone();
        async move {
            while experiments.changed().await.is_ok() {
                coordinator.set_experiments(experiments.borrow_and_update().clone());
            }
        }
    });

    stages::startup_at("bound");
    log_info!("browser-terminal v{version} listening on http://{addr}/?token=<redacted>");
    log_info!("config: {}", cfg_path.display());
    if cfg.api_enabled {
        log_info!("agent API: enabled");
    }
    // How this process was launched (the launcher's version; a start from
    // the previous generation says so and why — BT-001 FR-8, FR-9).
    let launch = install::LaunchInfo::from_env();
    for line in launch.as_ref().map(|launch| launch.startup_lines()).unwrap_or_default() {
        log_info!("{line}");
    }
    // What the launcher leaves to the product: only after the bind (a
    // start that is refused has changed nothing), and off the serving
    // path — checking an entry starts processes. A candidate does it once
    // it is committed.
    let install_dir = installed.as_ref().map(|installed| installed.dir.clone());
    let keep_house = move || {
        if let Some(install_dir) = install_dir {
            std::thread::spawn(move || {
                for line in install::startup_housekeeping(&install_dir) {
                    log_info!("{line}");
                }
            });
        }
    };

    let ready = Arc::new(AtomicBool::new(went_on));
    let (gave_up_tx, mut gave_up) = tokio::sync::mpsc::channel::<(String, bool)>(1);
    let mut trial_state = None;
    // bt is to end, and this process is (or was) on trial.
    let mut trial_asked = Arc::new(AtomicBool::new(false));
    // What follows a commit, up to its last line on record.
    let mut settles = None;
    if let Some(candidate) = candidate.clone() {
        // On trial (BT-002 FR-16 – FR-21): the restore stays a plan, no
        // shell is started, nothing of the user's is written. What this
        // process found goes into its ready report.
        trial::log(
            &candidate.install,
            &format!(
                "on trial as v{version} in slot {} for {} -> {} (run {})",
                candidate.slot.name(),
                candidate.order.from_version,
                candidate.order.to_version,
                candidate.order.run_id
            ),
        );
        let pty_ok = tokio::task::spawn_blocking(|| {
            trial::pty_probe(pty::native_backend().as_ref(), std::time::Duration::from_secs(10))
        })
        .await
        .unwrap_or(false);
        let state = Arc::new(TrialState::new(
            &candidate.order,
            candidate.process,
            trial::store_report(reading.as_ref()),
            pty_ok,
            resident.ambient_job.take().expect("a candidate is this process's first serving"),
        ));
        trial_state = Some(state.clone());
        trial_asked = candidate.asked.clone();
        build::die_at("candidate:ready");
        build::hang_at("candidate:ready");
        // From here to the commit — or to giving up — on a thread of its
        // own; then, in this order (FR-29): the selection record is on
        // disk and read back (the commit did that), the restore is
        // executed, and only then service opens and saves are allowed.
        let (coordinator, ready, backlog) = (coordinator.clone(), ready.clone(), backlog.clone());
        let (store_file, persist) = (store_file.clone(), cfg.persist_sessions);
        let trial_lock = trial_lock.clone();
        let data_dir = area.clone();
        let display_dir = config_dir.clone();
        let writer = writer.clone();
        let pending = pending.clone();
        let (token, developer) = (cfg.token.clone(), cfg.developer_mode());
        settles = Some(tokio::spawn(async move {
            let trial_run = candidate.clone();
            let trial_dir = data_dir.clone();
            let ending = tokio::task::spawn_blocking(move || trial_run.run(&trial_dir)).await;
            match ending {
                Ok(Ending::Committed(committed)) => {
                    if candidate.asked.load(Ordering::Acquire) {
                        coordinator.ends();
                    }
                    let (install_dir, run_id) = (candidate.install.clone(), candidate.order.run_id.clone());
                    // Before anything of the user's is written: the commit
                    // as far onto the disk as it can be put.
                    let on_disk = committed.durable || trial::flush_selection(&install_dir);
                    trial::log(
                        &install_dir,
                        &format!(
                            "committed; the selection record is now {:?}{}",
                            committed.selection.encode().trim(),
                            if on_disk { "" } else { " (it could not be flushed: a power loss now may bring the old record back)" }
                        ),
                    );
                    let _ = handover::record_commit_reached(&install_dir, &run_id, &stamp());
                    // The host lock, for as long as the process lives —
                    // taken while the trial lock is still held, so that
                    // there is no moment in which the install looks empty.
                    if let Ok(Some(host)) = lock::become_host(&install_dir) {
                        std::mem::forget(host);
                    }
                    // Commit stands even when this process cannot serve.
                    // Stay closed: no orphan fallback or empty final save.
                    if !on_disk {
                        let why = "committed but the selection could not be flushed; restore deferred";
                        fail_on_trial(why, why);
                    }
                    writer.acquire(&data_dir).unwrap_or_else(|why| fail_on_trial(&why, &why));
                    applog::start(&display_dir, &token);
                    applog::set_debug(developer);
                    build::die_at("candidate:before-restore");
                    let deferred = supervisor::left_behind(&data_dir).err();
                    #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
                    if deferred.is_none() {
                        let adopted = supervisor::holder::committed_update()
                            .unwrap_or_else(|e| fail_on_trial(e, "holder takeover failed; restore deferred"));
                        if !adopted {
                            comparison::owned(&data_dir)
                                .unwrap_or_else(|e| fail_on_trial(e, "holder takeover failed; restore deferred"));
                        }
                    }
                    // The predecessor is gone: what it saved last is what
                    // is restored. Exactly once.
                    let reading = persist.then(|| store::read_for_restore(&store_file, &display_dir));
                    if let Some(why) = deferred {
                        pending.record(&why, reading.as_ref());
                        trial::log(&install_dir, &why);
                        // End trial mode so the page can explain the hold.
                        // Keep the session and update endpoints closed.
                        state.open_service();
                        drop(trial_lock.lock().unwrap().take());
                        if let Ok(mut journal) = Journal::open(&install_dir, &stamp()) {
                            let _ = journal.update(&run_id, now_ms(), |run| {
                                run.phase = Phase::Closed;
                                run.service_outcome = ServiceOutcome::Failed;
                                run.detail = Some(why);
                            });
                        }
                    } else if coordinator.begin_restore(reading).await.is_ok() {
                        backlog.remove_orphans();
                        ready.store(true, Ordering::Release);
                        state.open_service();
                        // The trial is over: the next one can begin.
                        drop(trial_lock.lock().unwrap().take());
                        let recorded = tokio::task::spawn_blocking(move || {
                            trial::wait_at(&install_dir, "candidate:before-record");
                            if let Err(e) = handover::record_committed(&install_dir, &run_id, &stamp()) {
                                trial::log(&install_dir, &format!("the update could not be put on record as done: {e}"));
                            }
                            trial::log(&install_dir, &format!("restored; now serving as v{}", build::version()));
                        });
                        let _ = recorded.await;
                        keep_house();
                    }
                }
                Ok(Ending::GaveUp { why, predecessor_gone }) => {
                    let _ = gave_up_tx.send((why, predecessor_gone)).await;
                }
                Err(e) => {
                    let _ = gave_up_tx.send((e.to_string(), false)).await;
                }
            }
        }));
    } else if went_on {
        log_info!("the terminals that went on are served again");
    } else if pending.sessions().is_none() {
        if !again {
            keep_house();
        }
        // The executing half of the restore, exactly once. It is queued
        // here, before the first request can be served, so it runs ahead
        // of anything a client can cause; `ready` turns only when it has
        // been executed, and until then sessions answer 503.
        let restored = coordinator.begin_restore(reading);
        tokio::spawn({
            let ready = ready.clone();
            async move {
                if restored.await.is_ok() {
                    ready.store(true, Ordering::Release);
                }
            }
        });
    } else {
        drop(reading);
    }

    let (handover_tx, mut handover_rx) = tokio::sync::mpsc::channel::<Handover>(1);
    let update_host = installed.as_ref().map(|installed| {
        Arc::new(UpdateHost::new(
            installed.dir.clone(),
            installed.slot,
            // A candidate is the host from its commit on.
            on_trial || resident.started_as_candidate || installed.lock.as_ref().is_some_and(|held| held.name == lock::HOST_LOCK),
            launch.as_ref().map(|_| LAUNCHER_COMPAT),
            handover_tx,
        ))
    });
    let sockets = Sockets::default();
    let state = Arc::new(AppState {
        cfg: cfg.clone(),
        coordinator: coordinator.clone(),
        ui: args.ui.clone().map(UiSource::File).unwrap_or_else(UiSource::default_for_build),
        version,
        ready,
        pending: pending.clone(),
        audit: Some(audit.clone()),
        perf: Some(PerfLog::in_dir(&config_dir, disk.clone())),
        backlog: backlog.clone(),
        sockets: sockets.clone(),
        resumable: Default::default(),
        trial: trial_state.clone(),
        update: update_host.clone(),
        // (As it is on this machine: the gate says it to who looks for the token.)
        config_path: Some(std::path::absolute(&cfg_path).unwrap_or_else(|_| cfg_path.clone())),
    });

    // The tray (BT-005). Its picks become requests to the coordinator and
    // the update host — the ones the local endpoint makes (FR-4). The icon
    // comes up when this process serves: a candidate on trial has none
    // and looks for no update (FR-11; BT-002 FR-18).
    let serving_now = Arc::new(Serving {
        cfg: cfg.clone(),
        coordinator: coordinator.clone(),
        update: update_host.filter(|host| host.is_host),
        diagnostics: diagnostics::Server {
            coordinator: coordinator.clone(),
            sockets: sockets.clone(),
            store: cfg.persist_sessions.then(|| store_file.clone()),
        },
    });
    // Measures only in Developer mode, and only once the tray says that
    // this process serves.
    let measure_task = tokio::spawn({
        let (tray, serving_now) = (resident.tray.clone(), serving_now.clone());
        async move {
            let running = serving_now.coordinator.running();
            tokio::join!(tray.keep_measured(Some(&serving_now.diagnostics)), tray.follow_running(running)).0
        }
    });
    let tray_task = tokio::spawn({
        let (tray, serving_now, ready, trial_state) = (resident.tray.clone(), serving_now.clone(), state.ready.clone(), trial_state.clone());
        let pending = pending.clone();
        let icon_wanted = cfg.tray_enabled && !tray::switched_off();
        async move {
            while trial_state.as_ref().is_some_and(|trial| trial.on_trial()) {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            let held = pending.sessions().is_some();
            let can_update = !held && serving_now.update.is_some();
            if held {
                tray.restore_pending();
            } else {
                tray.serving(can_update);
            }
            if let Some(host) = serving_now.update.as_ref().filter(|_| can_update) {
                // With or without the icon: what the item says is also
                // what a pick is answered with. An update that is
                // announced — by a pick or by the command line — is
                // shown as that, and offered again when it is taken back.
                let (tray, mut notice) = (tray.clone(), host.notice());
                tokio::spawn(async move {
                    // Ends with the host.
                    while notice.changed().await.is_ok() {
                        let now = notice.borrow_and_update().clone();
                        tray.announced(now.as_ref());
                    }
                });
            }
            if !icon_wanted {
                return;
            }
            if let Err(why) = tray.show_icon() {
                log_warn!("tray: {why}");
                return;
            }
            if !can_update {
                return;
            }
            while !ready.load(Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            // The first look for an update, after the server serves, and
            // one every ten minutes after that (BT-005 FR-18). Only with
            // the tray: its badge is what the answer is for.
            use browser_terminal::tray::model::{Asked, CHECK_AFTER_START, CHECK_EVERY};
            tokio::time::sleep(CHECK_AFTER_START).await;
            loop {
                tray.check(&serving_now, Asked::ByItself).await;
                tokio::time::sleep(CHECK_EVERY).await;
            }
        }
    });

    // What the candidate of a handover is started with, after `--trial`.
    let mut candidate_args = Vec::new();
    for (flag, value) in [("--config", &args.config), ("--ui", &args.ui)] {
        if let Some(value) = value {
            candidate_args.extend([flag.to_string(), value.to_string_lossy().into_owned()]);
        }
    }
    let address = browser_terminal::update::local::address(&cfg.bind, cfg.port);

    let (mut serving, mut end_service) = service(listener, &state);
    enum Event {
        Handover(Handover),
        Picked(ItemId),
    }
    // On trial it is not settled yet who ends what was handed over: that is
    // left to the trial, and this process ends once it serves (BT-002 FR-49).
    let ends_after_trial = async {
        while trial_state.as_ref().is_some_and(|trial| trial.on_trial()) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        if !trial_asked.load(Ordering::Acquire) {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(ends_after_trial);
    // Who asked for the end while something else is still under way.
    let mut asked_by = None;
    // Why, for the audit log. `None` where that is on record already: a
    // handover (the coordinator's `update:` lines), a candidate that gave
    // up (its trial log).
    let (stop, why) = loop {
        if restart::asked_to_end() {
            break (Stop::Asked(Ok(())), Some(heard.clone().asked_early().await));
        }
        let event = tokio::select! {
            result = &mut serving => {
                let why = result.as_ref().err().map_or("the listener ended".to_string(), |e| format!("server error: {e}"));
                break (Stop::Asked(result), Some(why));
            }
            asked = &mut interrupt, if !trial_asked.load(Ordering::Acquire) => {
                asked_by = Some(asked);
                Event::Picked(ItemId::Quit)
            }
            // (Without a name it is the version before this one that was asked.)
            _ = &mut ends_after_trial => {
                break (Stop::Asked(Ok(())), Some(asked_by.take().unwrap_or(MEANWHILE.to_string())));
            }
            Some((why, predecessor_gone)) = gave_up.recv() => break (Stop::GaveUp { why, predecessor_gone }, None),
            Some(request) = handover_rx.recv() => Event::Handover(request),
            pick = async { resident.picked.pop_front() }, if !resident.picked.is_empty() => Event::Picked(pick.expect("there is one")),
            Some(pick) = resident.picks.recv(), if resident.picked.is_empty() => Event::Picked(pick),
        };
        let request = match event {
            Event::Handover(request) => request,
            Event::Picked(ItemId::Quit) if trial_state.as_ref().is_some_and(|trial| trial.on_trial()) => {
                asked_by.get_or_insert(QUIT.to_string());
                trial_asked.store(true, Ordering::Release);
                coordinator.ends();
                continue;
            }
            Event::Picked(ItemId::Quit) => break (Stop::Asked(Ok(())), Some(asked_by.take().unwrap_or(QUIT.to_string()))),
            Event::Picked(ItemId::Stop) if coordinator.running().borrow().is_none() => {
                break (Stop::Paused, Some(STOP.to_string()));
            }
            Event::Picked(ItemId::Stop) => {
                let update = state.update.as_ref();
                if let Some(update) = update {
                    update.stopping(&coordinator, true);
                }
                match coordinator.stop_serving().await {
                    Some(restored) => break (Stop::PausedAlone(restored), Some(STOP.to_string())),
                    None => {
                        if let Some(update) = update {
                            update.stopping(&coordinator, false);
                        }
                        log_warn!("the server is not stopped: an update is being applied");
                        continue;
                    }
                }
            }
            Event::Picked(ItemId::Start) => continue,
            Event::Picked(pick) => {
                // Off this loop: an update asked for here comes back to
                // it as a handover request.
                let (tray, serving_now) = (resident.tray.clone(), serving_now.clone());
                tokio::spawn(async move {
                    if let Err(why) = tray.handle(pick, Some(&serving_now)).await {
                        log_warn!("tray: {why}");
                    }
                });
                continue;
            }
        };
        // An update handover (BT-004 FR-13): the sessions are saved and
        // their shells have ended. The pages are told, the port is given
        // up, and the candidate is started on trial.
        let installed = installed.as_ref().expect("handover requests come from an installed copy");
        match &request {
            Handover::Update(request) => {
                log_info!("update: handing over to v{} (run {})", request.to_version, request.run_id);
                resident.tray.applying(&request.to_version);
            }
            Handover::Restart => log_info!("restart: handing over to another process of v{version}"),
        }
        // The answer to the request that asked for this goes out first. (Not
        // where bt is to end: the system may leave it only seconds.)
        let pages = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            coordinator.update_disconnect().await;
            let _ = tokio::time::timeout(SOCKET_DRAIN_TIMEOUT, sockets.drained()).await;
        };
        tokio::select! {
            _ = pages => {}
            _ = heard.clone().asked() => {}
        }
        // Whatever was saved is on disk before the candidate reads it.
        let flushing = disk.clone();
        let _ = tokio::task::spawn_blocking(move || flushing.flush()).await;
        #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
        supervisor::holder::surrender_update().unwrap_or_else(|e| fail(e));
        // What is kept goes on, and is the next version's from here on.
        // What a tab was sent goes first: this host's queue ends with it.
        let tabs = coordinator.update_tabs().await;
        let names: Vec<_> = tabs.iter().map(|tab| (tab.id.clone(), tab.name.clone())).collect();
        let leaving = backend.clone();
        let waits = if heard.is_asked() { std::time::Duration::ZERO } else { INPUT_GOES };
        let left = tokio::task::spawn_blocking(move || {
            let until = std::time::Instant::now() + waits;
            match tabs.iter().find_map(|tab| tab.keeps_back(until)) {
                Some(why) => Err(std::io::Error::other(why)),
                None => leaving.leave(),
            }
        })
        .await.unwrap_or_else(|e| Err(std::io::Error::other(e)));
        serving = Box::pin(std::future::pending());
        end_service = tokio::sync::oneshot::channel().0;
        port_hold = None;
        let left = left.map_err(|e| format!("not everything that runs could be handed over: {e}"));
        // Whoever asks for the end meanwhile is heard (BT-002 FR-49). (Or had
        // asked for it already, when this process had only just been tried.)
        let quit = Arc::new(AtomicBool::new(trial_asked.load(Ordering::Acquire)));
        // The run on record, for an update.
        let (mut attempt, run_id) = match request {
            Handover::Update(request) => {
                let plan = handover::Plan {
                    install: installed.dir.clone(),
                    own_slot: installed.slot,
                    staged: request.staged,
                    run_id: request.run_id.clone(),
                    from_version: version.to_string(),
                    to_version: request.to_version,
                    address: address.clone(),
                    token: cfg.token.clone(),
                    candidate_args: candidate_args.clone(),
                    timing: browser_terminal::update::verdict::TIMING,
                    tabs: names,
                };
                let asked = quit.clone();
                let attempt = tokio::task::spawn_blocking(move || {
                    let mut journal = Journal::open(&plan.install, &stamp()).map_err(|e| format!("the update record cannot be read: {e}"))?;
                    left.map_err(|why| handover::refused(&plan, &mut journal, &why))?;
                    handover::hand_over(&plan, &mut journal, &|| asked.load(Ordering::Acquire)).map(drop)
                });
                (attempt, Some(request.run_id))
            }
            Handover::Restart => {
                let (install, slot, args) = (installed.dir.clone(), installed.slot, candidate_args.clone());
                let asked = quit.clone();
                let attempt = tokio::task::spawn_blocking(move || {
                    left.map_err(|why| handover::with_names(&why, &names))?;
                    restart::hand_over(&install, slot, &args, &|| asked.load(Ordering::Acquire))
                });
                (attempt, None)
            }
        };
        let handed = loop {
            let ends = quit.load(Ordering::Acquire);
            tokio::select! {
                handed = &mut attempt => break handed.unwrap_or_else(|e| Err(e.to_string())),
                asked = &mut interrupt, if !ends => { asked_by.get_or_insert(asked); }
                Some(pick) = resident.picks.recv() => {
                    if pick != ItemId::Quit {
                        resident.picked.push_back(pick);
                        continue;
                    }
                    asked_by.get_or_insert(QUIT.to_string());
                }
            }
            quit.store(true, Ordering::Release);
            // At once, also for a candidate that this process will not hear of
            // any more: it may not have the time to say it at its end.
            let told = match &run_id {
                Some(run) => browser_terminal::update::permit::leave_quit(&installed.dir, run),
                // (Where there is no order yet, it is told right after that.)
                None => restart::pass_on_quit(&installed.dir),
            };
            if let Err(e) = told.or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }) {
                log_warn!("the next process could not be told to end: {e}");
            }
        };
        let quit = quit.load(Ordering::Acquire);
        match handed {
            Ok(_) => {
                resident.handed_over = Some(run_id.map_or(HandedOver::Restart, HandedOver::Update));
                resident.quit_picked = quit;
                if let Some(HandedOver::Restart) = resident.handed_over {
                    // (Leaving may take long, and may be cut short.)
                    let (heard, install) = (heard.clone(), installed.dir.clone());
                    tokio::spawn(async move {
                        heard.asked().await;
                        let _ = restart::pass_on_quit(&install);
                    });
                }
                let ends_too = || {
                    let asked = asked_by.take().unwrap_or(MEANWHILE.to_string());
                    format!("{asked} (during the handover: the next process ends too)")
                };
                break (Stop::HandedOver, quit.then(ends_too));
            }
            Err(why) => {
                // Not handed over: this version stays. The port again, a
                // shell for every tab again, and the outcome on record. (If
                // it is to end, only what is needed for that.)
                let what = if run_id.is_some() { "update" } else { "restart" };
                if quit {
                    coordinator.ends();
                }
                if run_id.is_some() {
                    log_warn!("update: not applied: {why}");
                    resident.tray.not_applied();
                } else {
                    log_warn!("restart: not done: {why}");
                }
                // We kept the writer lock throughout the failed handover.
                // Recheck before update_resume can restart any shell.
                writer.acquire(&area).unwrap_or_else(|why| fail(why));
                let deferred = supervisor::left_behind(&area).err();
                if let Some(reason) = &deferred {
                    let reading = cfg.persist_sessions.then(|| store::read_for_restore(&store_file, &config_dir));
                    pending.record(reason, reading.as_ref());
                    resident.tray.restore_pending();
                }
                #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
                if deferred.is_none() {
                    supervisor::holder::resume_update().unwrap_or_else(|e| fail(e));
                }
                if !quit {
                    let (listener, hold) =
                        bind_again(&addr).await.unwrap_or_else(|e| fail(format!("failed to bind {addr} again: {e}")));
                    port_hold = Some(hold);
                    (serving, end_service) = service(listener, &state);
                }
                if deferred.is_none() {
                    backend.retake();
                    if !quit {
                        coordinator.update_resume().await;
                        log_info!("{what}: service resumed as v{version}");
                    }
                }
                let Some(run_id) = run_id else {
                    if let Some(host) = &state.update {
                        *host.restart_failed.lock().unwrap() = Some(deferred.map_or(why.clone(), |reason| format!("{why}\n{reason}")));
                    }
                    if quit {
                        break (Stop::Asked(Ok(())), Some(asked_by.take().unwrap_or(MEANWHILE.to_string())));
                    }
                    continue;
                };
                let install_dir = installed.dir.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(mut journal) = Journal::open(&install_dir, &stamp()) {
                        let _ = journal.update(&run_id, now_ms(), |run| {
                            run.phase = Phase::Closed;
                            if let Some(reason) = deferred {
                                run.service_outcome = ServiceOutcome::Failed;
                                run.recovery_outcome = RecoveryOutcome::Failed;
                                run.detail = Some(format!("{why}\n{reason}"));
                            } else if quit {
                                if why == handover::ASKED_TO_END {
                                    run.update_outcome = UpdateOutcome::Skipped;
                                }
                                run.service_outcome = ServiceOutcome::StoppedAsRequested;
                            } else {
                                run.service_outcome = ServiceOutcome::Running;
                                run.recovery_outcome = RecoveryOutcome::Recovered;
                            }
                        });
                    }
                })
                .await;
                if quit {
                    break (Stop::Asked(Ok(())), Some(asked_by.take().unwrap_or(MEANWHILE.to_string())));
                }
            }
        }
    };
    #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
    if matches!(stop, Stop::Asked(Ok(()))) { comparison::quit(); }
    log_debug!(
        "the server stops: {}",
        match &stop {
            Stop::Asked(Ok(())) => "asked to (Quit, Ctrl+C, a signal)",
            Stop::Asked(Err(_)) => "the listener failed",
            Stop::HandedOver => "handed over to the next version",
            Stop::GaveUp { .. } => "the candidate was not confirmed",
            Stop::Paused => "Stop server",
            Stop::PausedAlone(_) => "Stop server; its terminals go on",
        }
    );
    let still_on_trial = trial_state.as_ref().is_some_and(|trial| trial.on_trial());
    // An update that has just been committed is on record before the process
    // ends: the next start would take it for one whose service failed (BT-002
    // FR-36).
    let on_record = async {
        if let Some(settles) = settles.filter(|_| !still_on_trial) {
            let _ = tokio::time::timeout(RECORD_TIMEOUT, settles).await;
        }
    };
    tray_task.abort();
    experiments_task.abort();
    measure_task.abort();
    // Before the shells are ended: a stop that is itself cut short has
    // still said why. (Not on standard output as well: after a hangup the
    // terminal is gone, and `println!` would panic before the final save.)
    if let Some(why) = why.filter(|_| !still_on_trial) {
        audit.record("server", "server", &format!("server stopping: {why}"));
    }

    if let Stop::PausedAlone(restored) = stop {
        // Nothing of the tabs ends here (BT-005 FR-19): the pages go, and
        // the port.
        let _ = end_service.send(());
        tokio::select! {
            _ = async { tokio::join!(serving, sockets.drained()) } => {}
            _ = tokio::time::sleep(SOCKET_DRAIN_TIMEOUT) => {}
            // (The process ends: the terminals are what matters.)
            _ = heard.asked() => {}
        }
        let flushing = disk.clone();
        let _ = tokio::task::spawn_blocking(move || flushing.flush()).await;
        on_record.await;
        backlog.remove_own();
        drop(port_hold);
        resident.kept = Some(KeptOn { coordinator, backend, disk, audit, persist: cfg.persist_sessions, restored });
        resident.tray.stopped();
        log_info!("stopped, and the terminals go on; the tray stays (Start server serves them again)");
        return Served::Paused;
    }

    // Stop the shells before the process goes, on every path: a session
    // must not outlive the server that owns it. `shutdown` runs after a
    // restore still in progress (the coordinator handles its commands one
    // at a time), takes the final snapshot of the sessions, and answers
    // only after the shells have been killed. (On trial there are no
    // sessions and nothing is saved: the restore was never executed.)
    #[cfg(all(feature = "supervisor-lab", debug_assertions, target_os = "macos"))]
    comparison::before_final_save().await;
    if matches!(stop, Stop::Asked(_)) {
        // (Also when an update was about to be handed over.)
        coordinator.ends();
    }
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
    on_record.await;
    #[cfg(all(feature = "supervisor-lab", debug_assertions, windows))]
    comparison::witness_window_exit();
    // This server's backlog files go with it: the connections they were
    // kept for have ended, or were given their time above.
    if !still_on_trial {
        backlog.remove_own();
    }
    // Only now is the port given up: a successor that could bind before
    // the snapshot is on disk would restore the store as it was before it,
    // and its first save would then replace the snapshot.
    drop(serving);
    drop(end_service);
    drop(port_hold);
    match stop {
        Stop::Asked(Err(e)) => {
            resident.tray.close();
            fail(format!("server error: {e}"))
        }
        Stop::PausedAlone(_) => unreachable!("it has returned"),
        Stop::Asked(Ok(())) | Stop::HandedOver => Served::Exit(0),
        Stop::Paused => {
            // The sessions are saved and their shells have ended, as at
            // any stop; "Start server" restores them.
            resident.tray.stopped();
            log_info!("stopped; the tray stays (Start server starts it again)");
            Served::Paused
        }
        Stop::GaveUp { why, predecessor_gone } => {
            // Asked to end, and nothing runs on that somebody has to look
            // after: that is all (BT-002 FR-49).
            let mut picked = || std::iter::from_fn(|| resident.picks.try_recv().ok()).any(|pick| pick == ItemId::Quit);
            let asked = trial_asked.load(Ordering::Acquire) || heard.is_asked() || picked();
            let brings_back = predecessor_gone && !supervisor::login::is_ending() && !(asked && !goes_on_after_all(&area));
            if let Some(installed) = &installed {
                trial::log(&installed.dir, &format!("not confirmed: {why} (predecessor gone: {predecessor_gone})"));
                if why == trial::ASKED_TO_END {
                    trial::log_the_end(&installed.dir, &why);
                }
            }
            if let Some(installed) = installed.as_ref().filter(|_| brings_back) {
                // The orphan rule (FR-31): nobody serves. The trial is
                // over — the lock and the port are given back — and the
                // confirmed version is started and waited for.
                // Never send an unverified data directory back to an
                // older binary which might not recognize retention.
                if let Err(why) = supervisor::left_behind(&area) {
                    trial::log(&installed.dir, &format!("return deferred: {why}"));
                    return Served::Exit(1);
                }
                drop(trial_lock.lock().unwrap().take());
                let outcome = match trial::return_to_confirmed(&installed.dir, &candidate_args, &address, &cfg.token) {
                    Ok(pid) => format!("the confirmed version answers again (pid {pid})"),
                    Err(e) => e,
                };
                trial::log(&installed.dir, &outcome);
            }
            if asked && !brings_back {
                return Served::Exit(0);
            }
            Served::Exit(1)
        }
    }
}

/// Whether kept terminals go on although bt was asked to end. Those that end
/// with the login as well stay until the last host has gone, and a little.
fn goes_on_after_all(area: &std::path::Path) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while supervisor::anything_goes_on(area) {
        if std::time::Instant::now() >= until {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

/// What there is to say about it, and whether all of it is over.
fn last_quit(writer: &supervisor::Writer, persist: bool) -> (Vec<String>, Result<(), String>) {
    #[cfg(any(windows, target_os = "macos"))]
    return supervisor::host::look_back(writer, persist);
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (writer, persist);
        (vec![], Ok(()))
    }
}

/// Where the tabs' shells run: on terminals of this process, or on kept
/// ones.
fn terminals(writer: &Arc<supervisor::Writer>, persist: bool) -> Arc<dyn pty::PtyBackend> {
    #[cfg(any(windows, target_os = "macos"))]
    if supervisor::keeps() {
        use supervisor::output::Keep;
        let keep = if persist { Keep::Disk } else { Keep::Memory };
        return Arc::new(supervisor::host::Backend::new(writer.clone(), keep));
    }
    let _ = (writer, persist);
    pty::native_backend()
}
