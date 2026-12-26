//! The candidate's side of an update (BT-002 FR-16 – FR-31): started on
//! trial, it changes nothing of the user's, answers only "which version"
//! and "am I ready", and waits. What it waits for is the predecessor's
//! handover permit; with it, and once the predecessor is gone, the
//! candidate confirms itself by replacing the selection record. Without
//! it, it gives up — and the selection record was never touched.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bt_install::selection::{self, Slot};
use serde::{Deserialize, Serialize};

use super::permit::{self, Claim, Committed, PermitError};
use super::process::ProcessId;
use super::stage::UPDATE_DIR;
use super::verdict::{Failed, JobReport, ReadyReport, StoreReport, Timing, Trial};
use super::{build, now_ms};
use crate::pty::{PtyBackend, PtyEvent, SpawnSpec};
use crate::store::{FailureKind, StoreReading};

/// `--trial <order file>`: start as a candidate.
pub const TRIAL_ARG: &str = "--trial";
pub const ORDER_FILE: &str = "trial.json";
pub const ORDER_FORMAT: u64 = 1;

/// How long a candidate waits for the permit before it gives up on its
/// own (the predecessor judges Ready and Stable in that time, or ends it).
pub const PERMIT_WAIT: Duration = Duration::from_secs(60);
/// How long the predecessor may take to leave once it issued the permit.
pub const PREDECESSOR_EXIT_WAIT: Duration = Duration::from_secs(30);
/// One that takes longer is not succeeded. But it has handed everything over
/// and is still about to leave: the candidate stays for so long, so that
/// somebody is there then (FR-31).
pub const PREDECESSOR_LATE_WAIT: Duration = Duration::from_secs(600);

/// After a commit whose rename is not known to be on disk (Windows: the
/// POSIX-semantics rename cannot be written through): flush the record
/// file itself once more, which on NTFS takes the pending change of its
/// directory entry along. Best effort — `false` when it could not be done.
/// What a power loss can still do is bring the *old* record back: the next
/// start is then the old version, and the run is settled as failed.
pub fn flush_selection(install: &Path) -> bool {
    let record = install.join(bt_install::selection::FILE_NAME);
    std::fs::OpenOptions::new().write(true).open(record).and_then(|file| file.sync_all()).is_ok()
}

pub const LOG_FILE: &str = "trial.log";

/// The candidate's own log (FR-40): an append-only file next to the
/// update record, which it does not write before its commit. A candidate
/// has no console; this is where its side of a trial can be read.
pub fn log(install: &Path, line: &str) {
    use std::io::Write;
    let path = install.join(UPDATE_DIR).join(LOG_FILE);
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{} pid={} {line}", now_ms(), std::process::id());
    }
}

/// Fault injection (debug builds): stay at a point named by
/// `BT_DEBUG_UPDATE_WAIT_AT` (more than one: with commas) for as long as the
/// file named by `BT_DEBUG_UPDATE_GATE` is there: a minute at most, or the
/// seconds it holds.
pub fn wait_at(install: &Path, point: &str) {
    wait_at_until(install, point, &|| false);
}

/// The same, and not longer than until it is `over`.
pub fn wait_at_until(install: &Path, point: &str, over: &dyn Fn() -> bool) {
    if !cfg!(debug_assertions) || !std::env::var("BT_DEBUG_UPDATE_WAIT_AT").is_ok_and(|at| at.split(',').any(|at| at == point)) {
        return;
    }
    let Some(gate) = std::env::var_os("BT_DEBUG_UPDATE_GATE") else { return };
    log(install, &format!("waiting at {point}"));
    let most = std::fs::read_to_string(&gate).ok().and_then(|text| text.trim().parse().ok()).unwrap_or(60);
    let until = Instant::now() + Duration::from_secs(most);
    while !over() && Path::new(&gate).exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub const ASKED_TO_END: &str = "it was asked to end";

const LAST_WORDS: &str = "cannot go on: ";

/// The candidate cannot go on: said to its predecessor too.
pub fn log_the_end(install: &Path, why: &str) {
    log(install, &format!("{LAST_WORDS}{}", why.replace(['\r', '\n'], " ")));
}

/// Why the candidate that ran as `pid` ended, if it said so.
pub fn last_words(install: &Path, pid: u32) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(install.join(UPDATE_DIR).join(LOG_FILE)).ok()?;
    // (The end is enough of a file that nobody shortens.)
    let from = file.metadata().ok()?.len().saturating_sub(16 * 1024);
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut text = Vec::new();
    file.take(16 * 1024).read_to_end(&mut text).ok()?;
    let text = String::from_utf8_lossy(&text);
    let of = format!("pid={pid} ");
    let (line, now) = (text.lines().rev().find(|line| line.contains(&of))?, now_ms());
    let (at, said) = line.split_once(&of)?;
    // (Not those of an earlier process with its number.)
    at.trim().parse::<u64>().ok().filter(|at| now.saturating_sub(*at) < 10 * 60 * 1000)?;
    let said = said.strip_prefix(LAST_WORDS)?;
    Some(said.chars().filter(|c| !c.is_control()).take(600).collect())
}

/// What the predecessor tells the candidate it starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Order {
    pub format: u64,
    pub run_id: String,
    pub candidate_slot: String,
    pub candidate_sha256: String,
    pub predecessor: ProcessId,
    pub predecessor_slot: String,
    pub from_version: String,
    pub to_version: String,
}

pub fn order_path(install: &Path) -> PathBuf {
    install.join(UPDATE_DIR).join(ORDER_FILE)
}

pub fn write_order(install: &Path, order: &Order) -> std::io::Result<()> {
    super::journal::write_atomically(&order_path(install), &serde_json::to_vec_pretty(order).expect("an order is plain data"))
}

/// Read the order a candidate was started with. `Err`: this process is
/// not a candidate anyone asked for, and does not start.
pub fn read_order(file: &Path, own_slot: Slot) -> Result<Order, String> {
    let text = std::fs::read(file).map_err(|e| format!("the trial order {} cannot be read: {e}", file.display()))?;
    let order: Order = serde_json::from_slice(&text).map_err(|e| format!("the trial order is not understood: {e}"))?;
    if order.format != ORDER_FORMAT {
        return Err(format!("the trial order has the unknown format {}", order.format));
    }
    if order.candidate_slot != own_slot.name() {
        return Err(format!("the trial order is for slot {}, this is slot {}", order.candidate_slot, own_slot.name()));
    }
    if Slot::from_name(&order.predecessor_slot).is_none() || order.run_id.is_empty() {
        return Err("the trial order names no predecessor slot or no run".to_string());
    }
    Ok(order)
}

/// What the store would mean for a start — as a plan. Nothing was moved,
/// created or written to find this out (BT-008 AT-TRIAL 4).
pub fn store_report(reading: Option<&StoreReading>) -> StoreReport {
    let Some(reading) = reading else { return StoreReport::Off };
    match &reading.failure {
        Some(failure) if reading.needs_quarantine => StoreReport::NeedsSettingAside { why: format!("{}: {}", failure.kind.as_str(), failure.message) },
        Some(failure) if failure.kind == FailureKind::Missing && reading.plan.sessions.is_empty() && reading.plan.past.is_empty() => StoreReport::Absent,
        _ => StoreReport::Readable { sessions: reading.plan.sessions.len() },
    }
}

const PTY_MARK: &str = "bt-pty-ok";

/// The smallest proof that a terminal works here (FR-21): a fixed,
/// harmless program — not the configured shell, no profile is read — in a
/// PTY of its own, printing one word.
pub fn pty_probe(backend: &dyn PtyBackend, timeout: Duration) -> bool {
    let (program, args): (String, Vec<String>) = if cfg!(windows) {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        // /d: no AutoRun commands from the registry.
        (format!(r"{root}\System32\cmd.exe"), vec!["/d".into(), "/c".into(), format!("echo {PTY_MARK}")])
    } else {
        ("/bin/sh".to_string(), vec!["-c".into(), format!("echo {PTY_MARK}")])
    };
    let spec = SpawnSpec { program, args, cwd: std::env::temp_dir(), env: Vec::new(), unset: vec![], cols: 80, rows: 24 };
    let (seen, events) = std::sync::mpsc::channel::<PtyEvent>();
    let seen = std::sync::Mutex::new(seen);
    let sink = Box::new(move |event: PtyEvent| {
        let _ = seen.lock().unwrap().send(event);
    });
    let Ok(mut pty) = backend.spawn(&spec, sink) else { return false };
    let deadline = Instant::now() + timeout;
    let mut output = Vec::new();
    let mut found = false;
    while let Ok(event) = events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        match event {
            PtyEvent::Output(bytes) => {
                output.extend_from_slice(&bytes);
                if String::from_utf8_lossy(&output).contains(PTY_MARK) {
                    found = true;
                    break;
                }
            }
            // (A probe is never kept: `PtyBackend::spawn` keeps nothing.)
            PtyEvent::Kept(_) | PtyEvent::NotStarted(_) | PtyEvent::NotKept(_) | PtyEvent::Exited => break,
        }
    }
    pty.kill();
    found
}

/// The orphan rule (FR-31): nobody serves — the predecessor is gone and
/// this candidate is not confirmed. Before it leaves, the candidate
/// starts the confirmed version through the fixed entry and waits until
/// it answers. The selection record is not touched. Returns the pid that
/// answers.
///
/// The caller has given up the port and the trial lock before this: the
/// version it starts needs both.
pub fn return_to_confirmed(install: &Path, args: &[String], address: &str, token: &str) -> Result<u32, String> {
    let entry = install.join(bt_install::layout::ENTRY_FILES[0]);
    let spec = super::spawn::Spec {
        program: entry.to_string_lossy().into_owned(),
        args: args.to_vec(),
        // The launcher says how it started the product; what this
        // process was told about its own start does not carry over.
        env: std::env::vars().filter(|(name, _)| !name.starts_with("BT_LAUNCH")).collect(),
        current_dir: std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default(),
    };
    let mediator = std::env::current_exe().map_err(|e| e.to_string())?;
    super::spawn::start_successor(&mediator, &spec, &install.join(UPDATE_DIR).join("return.spec.json"))
        .map_err(|e| format!("the confirmed version could not be started: {e}"))?;
    let me = std::process::id() as u64;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        let Ok(reply) = super::local::request(address, "GET", "/version", token, None, Duration::from_secs(2)) else { continue };
        let pid = reply.json().and_then(|v| v.get("pid").and_then(serde_json::Value::as_u64));
        if let Some(pid) = pid.filter(|pid| reply.status == 200 && *pid != me) {
            return Ok(pid as u32);
        }
    }
    Err("the confirmed version was started but did not answer within 30 s".to_string())
}

/// What the server answers with while this process is on trial.
#[derive(Debug)]
pub struct TrialState {
    /// On trial. Cleared — once — after the commit and the restore.
    pub active: AtomicBool,
    pub report: ReadyReport,
}

impl TrialState {
    pub fn new(order: &Order, process: ProcessId, store: StoreReport, pty_ok: bool, job: JobReport) -> TrialState {
        TrialState { active: AtomicBool::new(true), report: ReadyReport { run_id: order.run_id.clone(), process, bound: true, store, pty_ok, job } }
    }

    pub fn on_trial(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn open_service(&self) {
        self.active.store(false, Ordering::Release);
    }
}

/// How a trial ended.
#[derive(Debug)]
pub enum Ending {
    /// The selection record now names this candidate, and reads back so.
    /// Next, in this order (FR-29): the restore, then service.
    Committed(Committed),
    /// No commit. The selection record was not touched by this process.
    GaveUp {
        why: String,
        /// The predecessor is gone: nobody serves. The candidate brings the
        /// confirmed version back up before it leaves (FR-31).
        predecessor_gone: bool,
    },
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub install: PathBuf,
    pub slot: Slot,
    pub order: Order,
    pub process: ProcessId,
    pub timing: Timing,
    pub permit_wait: Duration,
    pub predecessor_exit_wait: Duration,
    pub predecessor_late_wait: Duration,
    /// bt is to end (FR-49): said to this process, or left by its predecessor.
    pub asked: Arc<AtomicBool>,
}

impl Candidate {
    pub fn new(install: PathBuf, slot: Slot, order: Order) -> Candidate {
        Candidate {
            install,
            slot,
            order,
            process: ProcessId::current(),
            timing: super::verdict::TIMING,
            permit_wait: PERMIT_WAIT,
            predecessor_exit_wait: PREDECESSOR_EXIT_WAIT,
            predecessor_late_wait: PREDECESSOR_LATE_WAIT,
            asked: Arc::default(),
        }
    }

    /// From serving on trial to the commit — or to giving up. Blocks; run
    /// it on a thread of its own.
    pub fn run(&self, data_dir: &Path) -> Ending {
        let pause = Duration::from_millis(50);
        // A predecessor that is gone may have been asked to end (FR-49).
        let quit_left = || {
            let left = permit::take_quit(&self.install, &self.order.run_id);
            if left {
                self.asked.store(true, Ordering::Release);
            }
            left
        };
        let gave_up = |why: String, predecessor_gone: bool| {
            let why = if predecessor_gone && quit_left() {
                log(&self.install, &why);
                ASKED_TO_END.to_string()
            } else {
                why
            };
            Ending::GaveUp { why, predecessor_gone }
        };

        // The permit (FR-26, FR-27). Only the predecessor issues it, as
        // its last act; it names exactly this process.
        let started = Instant::now();
        let mut declined = false;
        let permit = loop {
            // Looked at BEFORE the permit is: a predecessor that issued
            // the permit and left right after is not taken for one that
            // left without.
            let gone = !self.order.predecessor.is_running();
            let claim = Claim { run_id: &self.order.run_id, slot: self.slot, sha256: &self.order.candidate_sha256, process: self.process, now_ms: now_ms() };
            if self.asked.load(Ordering::Acquire) && !std::mem::replace(&mut declined, true) {
                match permit::decline(&self.install, &claim) {
                    Ok(None) => return gave_up(ASKED_TO_END.to_string(), gone),
                    Ok(Some(permit)) => break permit,
                    // Not settled with the predecessor: it may leave at any
                    // moment, so this goes on, and bt ends after that.
                    Err(e) => log(&self.install, &format!("asked to end, and goes on: {e}")),
                }
            }
            match permit::take(&self.install, &claim) {
                Ok(permit) => break permit,
                Err(PermitError::None) => {}
                Err(other) => return gave_up(other.to_string(), gone),
            }
            if gone {
                return gave_up("the predecessor ended without a handover permit".to_string(), true);
            }
            if started.elapsed() > self.permit_wait {
                return gave_up(format!("no handover permit after {} s", self.permit_wait.as_secs()), false);
            }
            std::thread::sleep(pause);
        };
        build::die_at("candidate:permit-taken");
        wait_at_until(&self.install, "candidate:permit-taken", &|| !self.order.predecessor.is_running());

        // Confirmed (FR-23.3): the predecessor's end is seen, and this
        // process has lived on for a while since.
        let mut trial = Trial::resume_at_stable(self.order.run_id.clone(), self.timing, now_ms());
        let deadline = Instant::now() + self.predecessor_exit_wait;
        loop {
            trial.observe_predecessor(self.order.predecessor.is_running(), now_ms());
            match trial.judge_confirmed(now_ms()) {
                Ok(Some(pass)) => {
                    trial.settle(pass).expect("judged for the stage the trial is at");
                    break;
                }
                Ok(None) => {}
                Err(Failed::PredecessorStillRunning) if Instant::now() < deadline => {}
                Err(why) => {
                    let until = deadline + self.predecessor_late_wait;
                    if self.order.predecessor.is_running() {
                        log(&self.install, &format!("not confirmed: {why}; waiting for it to leave all the same"));
                    }
                    while self.order.predecessor.is_running() && Instant::now() < until {
                        std::thread::sleep(pause);
                    }
                    return gave_up(format!("not confirmed: {why}"), !self.order.predecessor.is_running());
                }
            }
            std::thread::sleep(pause);
        }
        wait_at(&self.install, "candidate:before-commit");
        quit_left();
        build::die_at("candidate:before-commit");

        // Ready was a read-only snapshot. A different writer can have
        // activated retention since then. Do not commit an incompatible
        // candidate (FR-46/47), or acquire the data lock on trial.
        if let Err(why) = crate::supervisor::check_trial(data_dir) {
            return gave_up(why, true);
        }

        // Commit (FR-28): the selection record, compared and replaced.
        let expected = match selection::parse(permit.expected_selection.as_bytes()) {
            Ok(expected) => expected,
            Err(e) => return gave_up(format!("the permit's expected selection: {e}"), true),
        };
        match permit::commit(&self.install, &expected, self.slot) {
            Ok(committed) => {
                let pass = trial.judge_committed(true, now_ms()).ok().flatten().expect("the record was replaced");
                trial.settle(pass).expect("judged for the stage the trial is at");
                build::die_at("candidate:after-commit");
                // Let the E2E writer introduce a holder record after the
                // selection changed, before this candidate owns the data.
                #[cfg(debug_assertions)]
                if let Some(gate) = std::env::var_os("BT_DEBUG_UPDATE_WAIT_AFTER_COMMIT") {
                    log(&self.install, "waiting after commit");
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while Path::new(&gate).exists() && Instant::now() < deadline {
                        std::thread::sleep(pause);
                    }
                }
                Ending::Committed(committed)
            }
            Err(why) => gave_up(format!("not committed: {why}"), true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::permit::Permit;
    use super::super::stage::testing::Install;
    use super::*;
    use bt_install::selection::Selection;

    /// A process that is certainly not running: this pid, created at
    /// another time.
    fn gone() -> ProcessId {
        ProcessId { pid: std::process::id(), created: 1 }
    }

    /// BT-002 FR-47: the predecessor can say why its candidate went.
    #[test]
    fn the_last_words_of_a_candidate_are_its_own() {
        let install = Install::new();
        std::fs::create_dir_all(install.0.join(UPDATE_DIR)).unwrap();
        let me = std::process::id();
        assert_eq!(last_words(&install.0, me), None);
        log_the_end(&install.0, "terminal a1000001:\r\nit is silent");
        assert_eq!(last_words(&install.0, me).unwrap(), "terminal a1000001:  it is silent");
        assert_eq!(last_words(&install.0, me + 1), None);
        // One that said something else last did not say why.
        log(&install.0, "on trial");
        assert_eq!(last_words(&install.0, me), None);
        // An earlier process with the same number.
        let path = install.0.join(UPDATE_DIR).join(LOG_FILE);
        std::fs::write(&path, format!("1000 pid={me} cannot go on: old\n")).unwrap();
        assert_eq!(last_words(&install.0, me), None);
    }

    fn order(predecessor: ProcessId) -> Order {
        Order {
            format: ORDER_FORMAT,
            run_id: "run-1".into(),
            candidate_slot: "c".into(),
            candidate_sha256: "ab".repeat(32),
            predecessor,
            predecessor_slot: "a".into(),
            from_version: "0.5.0".into(),
            to_version: "0.5.1".into(),
        }
    }

    fn candidate(install: &Install, predecessor: ProcessId) -> Candidate {
        Candidate {
            timing: Timing { confirmed_after_ms: 150, ..super::super::verdict::TIMING },
            permit_wait: Duration::from_millis(400),
            predecessor_exit_wait: Duration::from_millis(400),
            predecessor_late_wait: Duration::from_millis(300),
            ..Candidate::new(install.0.clone(), Slot::C, order(predecessor))
        }
    }

    fn permit_for(candidate: &Candidate, expected: &Selection) -> Permit {
        Permit {
            format: permit::FORMAT,
            run_id: candidate.order.run_id.clone(),
            candidate_slot: "c".into(),
            candidate_sha256: candidate.order.candidate_sha256.clone(),
            candidate: candidate.process,
            predecessor_slot: "a".into(),
            predecessor: candidate.order.predecessor,
            issued_at_ms: now_ms(),
            expires_at_ms: now_ms() + 60_000,
            expected_selection: expected.encode(),
        }
    }

    fn selection_of(install: &Install) -> Selection {
        selection::read(&install.0).unwrap()
    }

    #[test]
    fn with_the_permit_and_the_predecessor_gone_the_candidate_commits_itself() {
        let install = Install::new();
        let before = selection_of(&install);
        let candidate = candidate(&install, gone());
        permit::issue(&install.0, &permit_for(&candidate, &before)).unwrap();
        let started = Instant::now();
        let Ending::Committed(committed) = candidate.run(&install.0) else { panic!() };
        // Not before it has lived on for the confirmation time.
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert_eq!(committed.selection, before.committed(Slot::C).unwrap());
        assert_eq!(selection_of(&install), committed.selection);
        // The permit was used up.
        assert!(matches!(candidate.run(&install.0), Ending::GaveUp { predecessor_gone: true, .. }));
    }

    /// AC-5, FR-31: no permit and the predecessor is gone — nothing is
    /// committed, and the candidate is told to bring the old version back.
    #[test]
    fn a_predecessor_that_died_without_a_permit_is_not_succeeded() {
        let install = Install::new();
        let before = selection_of(&install);
        match candidate(&install, gone()).run(&install.0) {
            Ending::GaveUp { why, predecessor_gone: true } => assert!(why.contains("without a handover permit"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(selection_of(&install), before);
    }

    #[test]
    fn a_predecessor_that_stays_is_not_succeeded() {
        let install = Install::new();
        let before = selection_of(&install);
        // Without a permit: the candidate waits, then gives up; the
        // predecessor is still there, so there is nothing to bring back.
        let alive = ProcessId::current();
        match candidate(&install, alive).run(&install.0) {
            Ending::GaveUp { why, predecessor_gone: false } => assert!(why.contains("no handover permit"), "{why}"),
            other => panic!("{other:?}"),
        }
        // With a permit, but the predecessor does not leave: not confirmed.
        let candidate = candidate(&install, alive);
        permit::issue(&install.0, &permit_for(&candidate, &before)).unwrap();
        match candidate.run(&install.0) {
            Ending::GaveUp { why, predecessor_gone: false } => assert!(why.contains("the predecessor is still running"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(selection_of(&install), before);
    }

    /// FR-31: one that needs longer than it may is not succeeded, and when it
    /// has left at last somebody has to be there.
    #[cfg(unix)]
    #[test]
    fn a_predecessor_that_leaves_late_is_waited_for() {
        let install = Install::new();
        let before = selection_of(&install);
        let mut late = std::process::Command::new("sleep").arg("1").spawn().unwrap();
        let predecessor = ProcessId { pid: late.id(), created: super::super::process::created_at(late.id()).unwrap() };
        std::thread::spawn(move || late.wait());
        let candidate = Candidate { predecessor_late_wait: Duration::from_secs(20), ..candidate(&install, predecessor) };
        permit::issue(&install.0, &permit_for(&candidate, &before)).unwrap();
        match candidate.run(&install.0) {
            Ending::GaveUp { why, predecessor_gone: true } => assert!(why.contains("the predecessor is still running"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(selection_of(&install), before);
    }

    /// FR-49: the predecessor was asked before it could hand over, and ended
    /// without being able to tell this one. Nothing is brought back for that.
    #[test]
    fn a_candidate_that_was_left_over_sees_that_bt_is_to_end() {
        let install = Install::new();
        let before = selection_of(&install);
        let candidate = candidate(&install, gone());
        // (That of another run says nothing.)
        permit::leave_quit(&install.0, "run-0").unwrap();
        assert!(matches!(candidate.run(&install.0), Ending::GaveUp { why, .. } if why != ASKED_TO_END));
        assert!(!candidate.asked.load(Ordering::Acquire));
        permit::leave_quit(&install.0, &candidate.order.run_id).unwrap();
        match candidate.run(&install.0) {
            Ending::GaveUp { why, predecessor_gone: true } => assert_eq!(why, ASKED_TO_END),
            other => panic!("{other:?}"),
        }
        assert!(candidate.asked.load(Ordering::Acquire));
        assert_eq!(selection_of(&install), before);
    }

    /// FR-49: asked to end, it goes only where its predecessor stays.
    #[test]
    fn a_candidate_that_is_asked_to_end_settles_with_its_predecessor_who_goes() {
        let install = Install::new();
        let before = selection_of(&install);
        let asked = || {
            let candidate = candidate(&install, gone());
            candidate.asked.store(true, Ordering::Release);
            candidate
        };
        let started = Instant::now();
        match asked().run(&install.0) {
            Ending::GaveUp { why, .. } => assert_eq!(why, ASKED_TO_END),
            other => panic!("{other:?}"),
        }
        assert!(started.elapsed() < Duration::from_millis(300));
        let candidate = asked();
        assert!(permit::issue(&install.0, &permit_for(&candidate, &before)).is_err());
        assert_eq!(selection_of(&install), before);
        // It has the permit: whoever is asked, there is nobody else.
        permit::withdraw(&install.0);
        permit::issue(&install.0, &permit_for(&candidate, &before)).unwrap();
        assert!(matches!(candidate.run(&install.0), Ending::Committed(_)));
    }

    /// FR-49: the predecessor was asked after it had handed over.
    #[test]
    fn a_candidate_sees_that_its_predecessor_was_asked_to_end() {
        let install = Install::new();
        let candidate = candidate(&install, gone());
        permit::issue(&install.0, &permit_for(&candidate, &selection_of(&install))).unwrap();
        permit::leave_quit(&install.0, &candidate.order.run_id).unwrap();
        assert!(matches!(candidate.run(&install.0), Ending::Committed(_)));
        assert!(candidate.asked.load(Ordering::Acquire));
    }

    /// AC-6: the selection record is not what the permit expects.
    #[test]
    fn a_selection_that_changed_since_the_permit_is_not_replaced() {
        let install = Install::new();
        let before = selection_of(&install);
        let candidate = candidate(&install, gone());
        permit::issue(&install.0, &permit_for(&candidate, &before)).unwrap();
        // Somebody rolls back in between.
        let changed = permit::roll_back(&install.0).unwrap().unwrap().selection;
        match candidate.run(&install.0) {
            Ending::GaveUp { why, .. } => assert!(why.contains("nothing was committed"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(selection_of(&install), changed);
    }

    /// A permit for another process of the same binary, or an expired
    /// one, is not this candidate's.
    #[test]
    fn a_permit_for_someone_else_or_an_expired_one_is_refused() {
        let install = Install::new();
        let before = selection_of(&install);
        let candidate = candidate(&install, gone());
        let other_process = Permit { candidate: ProcessId { created: candidate.process.created + 1, ..candidate.process }, ..permit_for(&candidate, &before) };
        let expired = Permit { expires_at_ms: now_ms() - 1, ..permit_for(&candidate, &before) };
        for (permit, text) in [(other_process, "another process"), (expired, "expired")] {
            permit::issue(&install.0, &permit).unwrap();
            match candidate.run(&install.0) {
                Ending::GaveUp { why, .. } => assert!(why.contains(text), "{why}"),
                other => panic!("{other:?}"),
            }
            assert_eq!(selection_of(&install), before);
            permit::withdraw(&install.0);
        }
    }

    #[test]
    fn an_order_is_for_one_slot_and_one_format() {
        let install = Install::new();
        let order = order(gone());
        write_order(&install.0, &order).unwrap();
        let file = order_path(&install.0);
        assert_eq!(read_order(&file, Slot::C), Ok(order.clone()));
        assert!(read_order(&file, Slot::B).unwrap_err().contains("is for slot c"));
        write_order(&install.0, &Order { format: 2, ..order.clone() }).unwrap();
        assert!(read_order(&file, Slot::C).unwrap_err().contains("unknown format"));
        std::fs::write(&file, b"{}").unwrap();
        assert!(read_order(&file, Slot::C).is_err());
        assert!(read_order(&install.0.join("none.json"), Slot::C).is_err());
    }

    #[test]
    fn the_store_is_reported_as_a_plan() {
        use crate::store::{read_store, save_store, store_path, Record};
        let dir = std::env::temp_dir().join(format!("bt-trial-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = store_path(&dir);
        assert_eq!(store_report(None), StoreReport::Off);
        assert_eq!(store_report(Some(&read_store(&path))), StoreReport::Absent);
        let record = |id: &str| Record { id: id.into(), name: id.into(), user_name: None, subtitle: None, lock: None, cwd: String::new(), created_at: String::new(), alive: true, scrollback: vec![] };
        save_store(&path, &[record("a"), record("b")]).unwrap();
        assert_eq!(store_report(Some(&read_store(&path))), StoreReport::Readable { sessions: 2 });
        // Damaged: reported, and still exactly where and what it was.
        std::fs::write(&path, b"{ not json").unwrap();
        let names = || {
            let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        };
        let before = names();
        assert!(matches!(store_report(Some(&read_store(&path))), StoreReport::NeedsSettingAside { why } if why.contains("parse")));
        assert_eq!(names(), before);
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)] // elsewhere the PTY is a stub: no terminal can be started
    #[test]
    fn the_fixed_program_runs_in_a_real_terminal() {
        assert!(pty_probe(crate::pty::native_backend().as_ref(), Duration::from_secs(20)));
    }
}
