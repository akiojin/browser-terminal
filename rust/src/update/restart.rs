//! `browser-terminal restart` — another process of the same version takes
//! over, and the sessions that are kept apart go on (BT-004 FR-28, BT-006
//! FR-30). An explicit restart is no update: nothing is selected, tried or
//! committed, and nothing here asks the holders to end.
//!
//! The host saves as for an update, and starts its successor while it is
//! still there itself. The successor says that it can go on and waits for
//! this process to be gone: only then are the port, the writer lock and the
//! host lock free. Without that word the host takes up service again.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bt_install::{layout, selection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::process::ProcessId;
use super::resident::{Handover, UpdateHost};
use super::stage::UPDATE_DIR;
use super::{build, journal::write_atomically, local, spawn};
use crate::config::{self, Config};
use crate::coordinator::{Coordinator, HandoverStep};
use crate::guard::{Ticket, Token, FINAL_SAVE_FAILED};

pub const ROUTE: &str = "/restart";
/// `--successor <id>`: this process takes over, by the order of that id.
pub const SUCCESSOR_ARG: &str = "--successor";
const FORMAT: u32 = 1;
/// For the successor to be started and to say that it can go on.
const READY: Duration = Duration::from_secs(20);
/// For the predecessor to be gone: its clients are told, its log is written.
/// It has handed over everything. If it takes long all the same, somebody has
/// to be there when it goes: what is kept would run on without a server.
const LEAVES: Duration = super::trial::PREDECESSOR_LATE_WAIT;
/// For what looks like a held restore to be one.
const HELD: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Order {
    format: u32,
    id: String,
    version: String,
    predecessor: ProcessId,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    id: String,
    process: ProcessId,
    /// Why it cannot take over, if that is so.
    #[serde(default)]
    refused: Option<String>,
}

fn order_path(install: &Path) -> PathBuf {
    install.join(UPDATE_DIR).join("restart.json")
}

fn ready_path(install: &Path) -> PathBuf {
    install.join(UPDATE_DIR).join("restart.ready.json")
}

/// The predecessor was asked to end everything after it had handed over:
/// its successor does that (BT-005 FR-20).
fn quit_path(install: &Path) -> PathBuf {
    install.join(UPDATE_DIR).join("restart.quit.json")
}

/// Whether this host keeps its sessions apart from itself, so that the next
/// one goes on with them. Where not, a restart would end every program in
/// them, and is refused.
fn keeps_sessions() -> bool {
    #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
    if crate::supervisor::holder::fixture_keeps() {
        return true;
    }
    crate::supervisor::keeps()
}

/// The programs that would end all the same: their terminals are this
/// process's own, or are being started. (The comparison's one seat is none
/// of the tabs, and its tabs come back.)
fn would_end(ticket: &Ticket) -> Vec<String> {
    if !crate::supervisor::keeps() {
        return Vec::new();
    }
    ticket.alive().filter(|s| !s.kept).map(|s| format!("{} ({})", s.name, s.id)).collect()
}

const NOT_KEPT: &str = "sessions are not kept apart from this server: a restart would end the programs in them. Nothing was changed";

/// `GET /restart`: why the last one did not happen, if there was one.
pub fn status(host: Option<&UpdateHost>) -> Value {
    json!({ "error": host.and_then(|host| host.restart_failed.lock().unwrap().clone()) })
}

/// `POST /restart`.
pub async fn restart(host: Option<Arc<UpdateHost>>, coordinator: &Coordinator) -> (u16, Value) {
    let refused = |why: &str| (409, json!({ "state": "refused", "error": why }));
    if !keeps_sessions() {
        return refused(NOT_KEPT);
    }
    let Some(host) = host.filter(|host| host.is_host) else {
        return refused("this server is not the host of an install, and cannot start its successor");
    };
    // One at a time, and never beside an update.
    let Some(_one) = host.alone(coordinator) else {
        return refused("an update or another restart is announced or under way");
    };
    if !selection::read(&host.install).is_ok_and(|s| s.confirmed() == host.slot) {
        return refused("this server is not the confirmed version of its install any more");
    }
    *host.restart_failed.lock().unwrap() = None;
    let Some(ticket) = coordinator.update_ticket().await else {
        return (503, json!({ "state": "failed", "error": "the server is stopping" }));
    };
    let ending = would_end(&ticket);
    if !ending.is_empty() {
        return refused(&format!("the programs in {} would end with it: they are not kept apart from this server, or are being started just now. Nothing was changed; try again when they have started, or close those tabs", ending.join(", ")));
    }
    match coordinator.update_proceed(Token::parse(&ticket.token())).await {
        HandoverStep::Saved => {}
        HandoverStep::FinalSaveFailed => return (409, json!({ "state": "failed", "error": FINAL_SAVE_FAILED })),
        HandoverStep::AlreadyUnderWay => return refused("a session is being restarted, or an update is under way"),
        HandoverStep::Reconfirm(_) => return refused("the sessions changed just now. Nothing was changed; try again"),
    }
    if host.handover.send(Handover::Restart).await.is_err() {
        coordinator.update_resume().await;
        return (503, json!({ "state": "failed", "error": "the server is stopping" }));
    }
    (202, json!({ "state": "restarting", "version": build::version() }))
}

/// The host's side, with the sessions saved and the seats surrendered.
/// `Ok`: the successor waits for this process to be gone. `Err`: there is
/// none, and the caller takes up service again. `asked`: whether this process
/// is to end everything. That is on record as soon as there is an order,
/// since the system may not leave it the time for a last act.
pub fn hand_over(install: &Path, slot: selection::Slot, args: &[String], asked: &dyn Fn() -> bool) -> Result<(), String> {
    let order_file = order_path(install);
    let ready_file = ready_path(install);
    let mut successor: Option<ProcessId> = None;
    let mut told = false;
    let mut tell = || {
        if !told && asked() {
            told = pass_on_quit(install).is_ok();
        }
    };
    let mut attempt = || -> Result<(), String> {
        let order = Order { format: FORMAT, id: uuid::Uuid::new_v4().to_string(), version: build::version().into(), predecessor: ProcessId::current() };
        for old in [&ready_file, &quit_path(install)] {
            let _ = std::fs::remove_file(old);
        }
        write_atomically(&order_file, &serde_json::to_vec(&order).expect("plain data")).map_err(|e| format!("the restart could not be recorded: {e}"))?;
        tell();
        let mut all = vec![SUCCESSOR_ARG.to_string(), order.id.clone()];
        all.extend(args.iter().cloned());
        let spec = spawn::Spec {
            program: layout::product_path(install, slot).to_string_lossy().into_owned(),
            args: all,
            env: std::env::vars().collect(),
            current_dir: std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default(),
        };
        let mediator = std::env::current_exe().map_err(|e| e.to_string())?;
        let started = spawn::start_successor(&mediator, &spec, &install.join(UPDATE_DIR).join("restart.spec.json"))
            .map_err(|e| format!("the successor could not be started: {e}"))?;
        let process = started.started.ok_or("the successor could not be started")?;
        successor = Some(process);
        let deadline = Instant::now() + READY;
        loop {
            tell();
            let ready = std::fs::read(&ready_file).ok().and_then(|bytes| serde_json::from_slice::<Ready>(&bytes).ok());
            if let Some(ready) = ready.filter(|ready| ready.id == order.id && ready.process == process) {
                return ready.refused.map_or(Ok(()), |why| Err(format!("the successor cannot take over: {why}")));
            }
            if !process.is_running() {
                return Err("the successor ended before it could take over".into());
            }
            if Instant::now() > deadline {
                return Err("the successor did not say in time that it can take over".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let result = attempt();
    let _ = std::fs::remove_file(&ready_file);
    if result.is_err() {
        // Without the order it does not go on, should it outlive this.
        let _ = std::fs::remove_file(&order_file);
        let _ = std::fs::remove_file(quit_path(install));
        if let Some(process) = successor {
            process.kill();
        }
    }
    result
}

/// The predecessor was asked to end everything while it was handing over. It
/// has surrendered the seats: the successor ends them. Said when it is asked,
/// and again as its last act: there may have been no order yet.
pub fn pass_on_quit(install: &Path) -> std::io::Result<()> {
    // (The file beside it is one per process.)
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let order = std::fs::read(order_path(install))?;
    write_atomically(&quit_path(install), &order)
}

/// `Ok(None)`: positively not there. One that cannot be read just now is
/// not one that was taken back.
fn read(path: &Path) -> Result<Option<Order>, String> {
    match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("the order of the restart cannot be read: {e}")),
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|_| "the order of the restart is damaged".into()),
    }
}

/// The successor's side, before it takes any lock: wait for the turn. Then
/// it is an ordinary start. `true`: it is to end everything, as at a quit.
/// `able`: whether this process could serve.
pub fn take_turn(install: &Path, id: &str, able: Result<(), String>) -> Result<bool, String> {
    let order_file = order_path(install);
    let order = read(&order_file)?.filter(|order| order.id == id && order.format == FORMAT && order.version == build::version());
    let order = order.ok_or("this is not the order of a restart of this install")?;
    build::die_at("successor:before-ready");
    super::trial::wait_at(install, "successor:before-ready");
    let ready = Ready { id: order.id.clone(), process: ProcessId::current(), refused: able.clone().err() };
    write_atomically(&ready_path(install), &serde_json::to_vec(&ready).expect("plain data")).map_err(|e| format!("cannot answer the predecessor: {e}"))?;
    able?;
    let taken_back = || read(&order_file).is_ok_and(|now| now.as_ref() != Some(&order));
    let deadline = Instant::now() + LEAVES;
    while order.predecessor.is_running() {
        if taken_back() {
            return Err("the restart was taken back".into());
        }
        if Instant::now() > deadline {
            return Err("the predecessor did not leave".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Taken back as its last act, and seen only now.
    if taken_back() {
        return Err("the restart was taken back".into());
    }
    let quit = read(&quit_path(install)).ok().flatten().as_ref() == Some(&order);
    for done in [order_file, ready_path(install), quit_path(install)] {
        let _ = std::fs::remove_file(done);
    }
    Ok(quit || asked_to_end())
}

/// Whether this process was asked to end before it had begun to listen for
/// that as a server does. It has a duty by then: its predecessor may be gone.
pub fn asked_to_end() -> bool {
    #[cfg(unix)]
    return early::ASKED.load(std::sync::atomic::Ordering::Acquire);
    // It has no console window, and no tray yet, that could ask.
    #[cfg(not(unix))]
    false
}

/// From now on such a request is remembered. The server's own listener
/// takes over later.
pub fn listen_early() {
    #[cfg(unix)]
    early::listen();
}

#[cfg(unix)]
mod early {
    use std::sync::atomic::{AtomicBool, Ordering};
    pub static ASKED: AtomicBool = AtomicBool::new(false);
    extern "C" fn asked(_: libc::c_int) {
        ASKED.store(true, Ordering::Release);
    }
    pub fn listen() {
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            // SAFETY: the handler only sets a flag.
            unsafe { libc::signal(signal, asked as extern "C" fn(libc::c_int) as libc::sighandler_t) };
        }
    }
}

type Answer = (Vec<String>, i32);

fn run(args: &[String]) -> Answer {
    let path = match args {
        [] => config::default_config_path(),
        [flag, path] if flag == "--config" => path.into(),
        _ => return (vec!["restart takes only --config <path>".into()], super::cli::EXIT_USAGE),
    };
    let failed = |why: String| (vec![why], super::cli::EXIT_FAILED);
    let cfg = match config::load_existing(&path) {
        Ok(loaded) => loaded.cfg,
        Err(e) => return failed(format!("cannot read the config {}: {}", path.display(), e.without_content())),
    };
    ask(&cfg, Duration::from_secs(120)).unwrap_or_else(|why| failed(format!("NOT restarted: {why}")))
}

fn ask(cfg: &Config, patience: Duration) -> Result<Answer, String> {
    let address = local::address(&cfg.bind, cfg.port);
    let get = |path: &str| local::request(&address, "GET", path, &cfg.token, None, Duration::from_secs(3)).ok();
    let pid = || get("/version").filter(|r| r.status == 200)?.json()?["pid"].as_u64();
    let before = match get("/version") {
        None => return Err(format!("no server answers at {address}. (One that was stopped from its tray menu is started there.)")),
        Some(reply) if matches!(reply.status, 401 | 403) => {
            return Err(format!("the server at {address} does not accept the token of this config. If the token was changed since the server started, stop and start the server"));
        }
        Some(_) => pid().ok_or_else(|| format!("what answers at {address} is no browser-terminal that can be asked"))?,
    };
    let reply = local::request(&address, "POST", ROUTE, &cfg.token, Some(b"{}"), Duration::from_secs(120)).map_err(|e| format!("the server stopped answering: {e}"))?;
    let said = |reply: &local::Reply| reply.json().and_then(|v| v["error"].as_str().map(str::to_owned));
    match reply.status {
        202 => {}
        404 => return Err("the running version has no restart that keeps the sessions".into()),
        503 => return Err(said(&reply).unwrap_or_else(|| "the server is starting, updating or holding its restore".into())),
        code => return Err(said(&reply).unwrap_or_else(|| format!("the server refused (HTTP {code})"))),
    }
    let deadline = Instant::now() + patience;
    // Since when it answers as in a hold. For a moment one that is leaving
    // does too.
    let mut held: Option<Instant> = None;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        let Some(now) = pid() else {
            held = None;
            continue;
        };
        let serves = |path: &str| get(path).is_some_and(|r| r.status == 200);
        let mut ready = serves("/past-sessions");
        // The list answers during a hold, and not during a start. Asked
        // between the two: the start can have ended meanwhile.
        if !ready && serves("/sessions") {
            ready = serves("/past-sessions");
        }
        if now == before {
            // It took up service again, or has not left yet.
            if let Some(why) = get(ROUTE).filter(|_| ready).as_ref().and_then(said) {
                return Err(format!("{why}. The server goes on as before (PID {before})"));
            }
        } else if ready {
            return Ok((vec![format!("restarted: PID {before} has handed over to PID {now}. It ended none of the kept sessions")], 0));
        }
        if ready || !serves("/sessions") {
            held = None;
        } else if held.get_or_insert_with(Instant::now).elapsed() > HELD {
            let what = if now == before { "NOT restarted: the server is still the same" } else { "The server was replaced, but the new one holds its restore" };
            return Ok((vec![format!("{what} (PID {now}). The restart ends no kept session; `supervisor list` shows them")], super::cli::EXIT_FAILED));
        }
    }
    // Somebody can have asked for the end of all meanwhile: then this is it.
    Err("no server serves in its place yet. The restart itself ends no kept session, but a quit in the meantime does; `supervisor list` shows what is there. The next one waits up to 10 minutes for the one before it to be gone; if none comes after that, start it".into())
}

/// `restart` as the first argument: answer it and exit.
pub fn answer_restart_command() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("restart") {
        return;
    }
    let (lines, code) = run(&args[1..]);
    for line in lines {
        if code == 0 {
            println!("{line}");
        } else {
            eprintln!("{line}");
        }
    }
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::super::stage::testing::Install;
    use super::*;

    fn write(install: &Install, order: &Order) -> PathBuf {
        let path = order_path(&install.0);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_atomically(&path, &serde_json::to_vec(order).unwrap()).unwrap();
        path
    }

    #[test]
    fn a_successor_goes_on_only_when_its_predecessor_is_gone_and_did_not_take_it_back() {
        let install = Install::new();
        let me = ProcessId::current();
        let gone = ProcessId { pid: me.pid, created: me.created.wrapping_add(1) };
        let order = |id: &str, predecessor| Order { format: FORMAT, id: id.into(), version: build::version().into(), predecessor };
        let left = || [order_path(&install.0), ready_path(&install.0), quit_path(&install.0)].iter().filter(|path| path.exists()).count();
        write(&install, &order("1", gone));
        assert_eq!(take_turn(&install.0, "1", Ok(())), Ok(false));
        assert_eq!(left(), 0);
        // Used once.
        assert!(take_turn(&install.0, "1", Ok(())).is_err());

        // A quit that came too late for the predecessor, and one that was
        // meant for an earlier restart.
        write(&install, &order("2", gone));
        pass_on_quit(&install.0).unwrap();
        assert_eq!(take_turn(&install.0, "2", Ok(())), Ok(true));
        write(&install, &order("3", gone));
        pass_on_quit(&install.0).unwrap();
        write(&install, &order("4", gone));
        assert_eq!(take_turn(&install.0, "4", Ok(())), Ok(false));

        // Still there: it waits, and gives up when the order goes, or is
        // that of another restart.
        for next in [None, Some("6")] {
            let path = write(&install, &order("5", me));
            let install_dir = install.0.clone();
            let waiting = std::thread::spawn(move || take_turn(&install_dir, "5", Ok(())));
            std::thread::sleep(Duration::from_millis(300));
            assert!(!waiting.is_finished());
            match next {
                None => std::fs::remove_file(&path).unwrap(),
                Some(id) => drop(write(&install, &order(id, me))),
            }
            assert!(waiting.join().unwrap().unwrap_err().contains("taken back"));
        }

        // One that could not serve says why, and leaves the order alone.
        let path = write(&install, &order("9", me));
        assert_eq!(take_turn(&install.0, "9", Err("no config".into())), Err("no config".into()));
        let said: Ready = serde_json::from_slice(&std::fs::read(ready_path(&install.0)).unwrap()).unwrap();
        assert!(said.refused.as_deref() == Some("no config") && path.exists());

        // Another one's turn, or another version's.
        write(&install, &order("7", gone));
        assert!(take_turn(&install.0, "8", Ok(())).is_err());
        write(&install, &Order { version: "0.0.1".into(), ..order("7", gone) });
        assert!(take_turn(&install.0, "7", Ok(())).is_err());
    }

    #[test]
    fn a_command_line_that_is_not_understood_asks_nobody() {
        let args = |text: &str| text.split_whitespace().map(String::from).collect::<Vec<_>>();
        for bad in ["now", "--config", "--force", "--config a b"] {
            assert_eq!(run(&args(bad)).1, super::super::cli::EXIT_USAGE, "{bad}");
        }
    }
}
