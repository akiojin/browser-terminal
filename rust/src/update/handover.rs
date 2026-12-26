//! The predecessor's side of an update, from "the sessions are saved and
//! the port is free" on (BT-002 FR-16, FR-23 – FR-27): start the candidate
//! on trial, judge Ready and Stable from its answers, and — only then —
//! issue the handover permit and leave. Anything short of that ends the
//! candidate, and the predecessor takes up service again.
//!
//! Also here: what an ordinary start does about a run that was left open
//! (FR-22, NFR-3).

use std::path::{Path, PathBuf};
use std::time::Duration;

use bt_install::selection::{self, Slot};

use super::journal::{Journal, Phase, RecoveryOutcome, ServiceOutcome, UpdateOutcome};
use super::permit::{self, Permit, PERMIT_TTL};
use super::process::ProcessId;
use super::spawn::{self, Spec};
use super::stage::{still_matches, Staged, UPDATE_DIR};
use super::trial::{self, Order, ORDER_FORMAT, TRIAL_ARG};
use super::verdict::{ReadyReport, Stage, Timing, Trial};
use super::{build, local, now_ms};

/// The route a candidate answers its ready report on.
pub const TRIAL_ROUTE: &str = "/trial";

/// What the predecessor hands over.
#[derive(Debug, Clone)]
pub struct Plan {
    pub install: PathBuf,
    pub own_slot: Slot,
    pub staged: Staged,
    pub run_id: String,
    pub from_version: String,
    pub to_version: String,
    /// Where the candidate will answer (the predecessor's own address).
    pub address: String,
    pub token: String,
    /// The arguments the candidate gets after `--trial <order>`.
    pub candidate_args: Vec<String>,
    pub timing: Timing,
    /// The tabs, by id and name: for the reason why there was no update.
    pub tabs: Vec<(String, String)>,
}

pub const ASKED_TO_END: &str = "bt was asked to end while the update was being tried";

/// The predecessor may leave: the permit is on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandedOver {
    pub candidate: ProcessId,
}

fn record(journal: &mut Journal, run_id: &str, phase: Phase) -> Result<(), String> {
    // A step that cannot be recorded is not taken (FR-39).
    match journal.update(run_id, now_ms(), |run| run.phase = phase) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("the update record has no run {run_id}")),
        Err(e) => Err(format!("the update record could not be written: {e}")),
    }
}

/// Start the candidate and see it through to Stable; then the permit.
/// `Err`: no permit exists, the candidate is not running, and the reason
/// is in the record. The caller takes up service again.
///
/// `asked`: bt is to end (BT-002 FR-49). Until the permit is there that comes
/// first, and nothing is handed over; the reason is then [`ASKED_TO_END`].
pub fn hand_over(plan: &Plan, journal: &mut Journal, asked: &dyn Fn() -> bool) -> Result<HandedOver, String> {
    let mut candidate = None;
    permit::withdraw(&plan.install); // (What an earlier one has left.)
    let result = attempt(plan, journal, &mut candidate, asked);
    if let Err(why) = &result {
        // The candidate goes, with everything that was made for it.
        if let Some(process) = candidate {
            process.kill();
        }
        permit::withdraw(&plan.install);
        if asked() {
            // There may be one that this process was never told of: it is not
            // to bring bt back.
            let _ = permit::leave_quit(&plan.install, &plan.run_id);
        }
        let _ = std::fs::remove_file(trial::order_path(&plan.install));
        return Err(refused(plan, journal, why));
    }
    result
}

/// Why this version stays, as it is recorded and told: with the names of the
/// tabs in place of what they are called among processes.
pub fn refused(plan: &Plan, journal: &mut Journal, why: &str) -> String {
    let why = with_names(why, &plan.tabs);
    let _ = journal.update(&plan.run_id, now_ms(), |run| {
        run.update_outcome = UpdateOutcome::Failed;
        run.detail = Some(why.clone());
    });
    why
}

pub fn with_names(why: &str, tabs: &[(String, String)]) -> String {
    let mut told = why.to_owned();
    for (id, name) in tabs {
        told = told.replace(&format!("terminal {id}:"), &format!("tab \"{name}\":"));
    }
    if told != why {
        told.push_str(". Try again later");
        // (Where its files cannot be used it cannot be closed either.)
        let closes = ["does not answer", "has not read"];
        if closes.iter().any(|why| told.contains(why)) {
            told.push_str(", or close that tab first");
        }
    }
    told
}

fn attempt(plan: &Plan, journal: &mut Journal, candidate: &mut Option<ProcessId>, asked: &dyn Fn() -> bool) -> Result<HandedOver, String> {
    let goes_on = || if asked() { Err(ASKED_TO_END.to_string()) } else { Ok(()) };
    goes_on()?;
    // What is started is what was verified, and the record is still the
    // one the slot was chosen against.
    if !still_matches(&plan.staged.path, plan.staged.size, &plan.staged.sha256).map_err(|e| e.to_string())? {
        return Err("the staged binary is no longer the one that was verified".to_string());
    }
    let selection = selection::read(&plan.install).map_err(|e| format!("the selection record cannot be read: {e}"))?;
    if selection != plan.staged.selection {
        return Err("the selection record changed since the new version was staged".to_string());
    }

    record(journal, &plan.run_id, Phase::TrialStarting)?;
    let me = ProcessId::current();
    let order = Order {
        format: ORDER_FORMAT,
        run_id: plan.run_id.clone(),
        candidate_slot: plan.staged.slot.name().to_string(),
        candidate_sha256: plan.staged.sha256.clone(),
        predecessor: me,
        predecessor_slot: plan.own_slot.name().to_string(),
        from_version: plan.from_version.clone(),
        to_version: plan.to_version.clone(),
    };
    trial::write_order(&plan.install, &order).map_err(|e| format!("the trial order could not be written: {e}"))?;
    build::die_at("predecessor:before-start");

    // Rule C: through the mediator, neither a child nor in this Job.
    let mut args = vec![TRIAL_ARG.to_string(), trial::order_path(&plan.install).to_string_lossy().into_owned()];
    args.extend(plan.candidate_args.iter().cloned());
    let spec = Spec {
        program: plan.staged.path.to_string_lossy().into_owned(),
        args,
        env: std::env::vars().collect(),
        current_dir: std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default(),
    };
    let mediator = std::env::current_exe().map_err(|e| e.to_string())?;
    let spec_file = plan.install.join(UPDATE_DIR).join("candidate.spec.json");
    let started = spawn::start_successor_unless(&mediator, &spec, &spec_file, asked);
    let started = started.map_err(|e| if asked() { ASKED_TO_END.to_string() } else { format!("the candidate could not be started: {e}") })?;
    let process = started.started.ok_or_else(|| "the candidate could not be started".to_string())?;
    *candidate = Some(process);
    build::die_at("predecessor:after-start");

    // Ready, then Stable — judged from the candidate's own answers, each
    // judgement settled as a step of its own.
    let mut trial = Trial::start(plan.run_id.clone(), plan.timing, now_ms());
    while trial.stage() != Stage::Stable {
        std::thread::sleep(Duration::from_millis(100));
        goes_on()?;
        if !process.is_running() {
            let why = trial::last_words(&plan.install, process.pid).map(|why| format!(": {why}")).unwrap_or_default();
            return Err(format!("the candidate ended while it was on trial (at {:?}){why}", trial.stage()));
        }
        let report = ask(plan);
        if let Some(report) = &report {
            if report.process != process {
                return Err(format!("pid {} answers on the port, not the candidate (pid {})", report.process.pid, process.pid));
            }
            match trial.stage() {
                Stage::Started => {
                    let pass = trial.judge_ready(report, now_ms()).map_err(|e| format!("not ready: {e}"))?;
                    trial.settle(pass).map_err(|e| e.to_string())?;
                    record(journal, &plan.run_id, Phase::Ready)?;
                    build::die_at("predecessor:after-ready");
                }
                _ => {
                    if let Some(pass) = trial.judge_stable(report, now_ms()).map_err(|e| format!("not stable: {e}"))? {
                        trial.settle(pass).map_err(|e| e.to_string())?;
                        record(journal, &plan.run_id, Phase::Stable)?;
                    }
                }
            }
        }
        if let Some(overdue) = trial.overdue(now_ms()) {
            return Err(overdue.to_string());
        }
    }
    build::die_at("predecessor:before-permit");
    trial::wait_at_until(&plan.install, "predecessor:before-permit", asked);

    // The permit: this process's last act. It goes into the record first —
    // a permit that cannot be recorded is not issued.
    goes_on()?;
    record(journal, &plan.run_id, Phase::Permitted)?;
    let now = now_ms();
    let permit = Permit {
        format: permit::FORMAT,
        run_id: plan.run_id.clone(),
        candidate_slot: plan.staged.slot.name().to_string(),
        candidate_sha256: plan.staged.sha256.clone(),
        candidate: process,
        predecessor_slot: plan.own_slot.name().to_string(),
        predecessor: me,
        issued_at_ms: now,
        expires_at_ms: now + PERMIT_TTL.as_millis() as u64,
        expected_selection: plan.staged.selection.encode(),
    };
    permit::issue(&plan.install, &permit).map_err(|e| format!("the handover permit could not be written: {e}"))?;
    build::die_at("predecessor:after-permit");
    trial::wait_at_until(&plan.install, "predecessor:after-permit", asked);
    Ok(HandedOver { candidate: process })
}

fn ask(plan: &Plan) -> Option<ReadyReport> {
    let reply = local::request(&plan.address, "GET", TRIAL_ROUTE, &plan.token, None, Duration::from_secs(2)).ok()?;
    if reply.status != 200 {
        return None;
    }
    serde_json::from_slice(&reply.body).ok()
}

/// After a commit: the candidate, now the host, closes the run.
pub fn record_committed(install: &Path, run_id: &str, stamp: &str) -> std::io::Result<()> {
    let mut journal = Journal::open(install, stamp)?;
    journal.update(run_id, now_ms(), |run| {
        run.phase = Phase::Closed;
        run.update_outcome = UpdateOutcome::Committed;
        run.service_outcome = ServiceOutcome::Running;
    })?;
    Ok(())
}

/// After a commit, before the restore: committed, service not yet up. A
/// process that dies from here on leaves "committed" on record, not
/// "updated" (FR-36).
pub fn record_commit_reached(install: &Path, run_id: &str, stamp: &str) -> std::io::Result<()> {
    let mut journal = Journal::open(install, stamp)?;
    journal.update(run_id, now_ms(), |run| {
        run.phase = Phase::Restoring;
        run.update_outcome = UpdateOutcome::Committed;
    })?;
    Ok(())
}

/// What an ordinary start found and did about earlier runs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// The runs that were still open and are closed now, with how.
    pub closed: Vec<String>,
    /// Lines for the start's output.
    pub lines: Vec<String>,
}

/// An ordinary start, with nobody else alive (neither lock was held):
/// every run still open was abandoned. Each is closed — as committed if
/// the selection record names its candidate, as failed otherwise — and
/// what an interrupted handover left behind is cleared away.
pub fn settle_at_start(install: &Path, own_slot: Slot, stamp: &str) -> std::io::Result<Settled> {
    let mut settled = Settled::default();
    let mut journal = Journal::open(install, stamp)?;
    if let Some(aside) = &journal.set_aside {
        settled.lines.push(format!("update: the update record was not understood and was moved to {}", aside.display()));
    }
    let confirmed = selection::read(install).ok().map(|s| s.confirmed());
    let open: Vec<(String, Option<String>, Phase)> = journal.open_runs().map(|r| (r.run_id.clone(), r.candidate_slot.clone(), r.phase)).collect();
    for (run_id, candidate_slot, reached) in open {
        // A commit that happened is one, whoever got to write it down.
        let committed = confirmed.is_some() && candidate_slot.as_deref().and_then(Slot::from_name) == confirmed;
        let serving_it = committed && confirmed == Some(own_slot);
        journal.update(&run_id, now_ms(), |run| {
            run.phase = Phase::Closed;
            if committed {
                run.update_outcome = UpdateOutcome::Committed;
                // This start is the committed version coming up after it
                // went down: the service failed in between.
                if run.service_outcome == ServiceOutcome::Pending {
                    run.service_outcome = ServiceOutcome::Failed;
                    // Started as something else than what was committed
                    // (the launcher fell back): the new version is not up.
                    if !serving_it {
                        run.recovery_outcome = RecoveryOutcome::Pending;
                    }
                }
                run.detail.get_or_insert_with(|| format!("committed, but the service stopped at {reached:?}; closed at the next start"));
            } else {
                run.update_outcome = UpdateOutcome::Failed;
                if run.service_outcome == ServiceOutcome::Pending {
                    run.service_outcome = ServiceOutcome::Failed;
                    run.recovery_outcome = RecoveryOutcome::Recovered;
                }
                run.detail.get_or_insert_with(|| format!("the update stopped at {reached:?}; the earlier version was kept and is started again"));
            }
        })?;
        let run = journal.run(&run_id).expect("just updated");
        settled.lines.push(format!("update: {} -> {}: {}", run.from_version, run.to_version, run.headline(now_ms())));
        settled.closed.push(run_id);
    }
    // Leftovers of a handover nobody is carrying out any more.
    permit::withdraw(install);
    let _ = std::fs::remove_file(trial::order_path(install));
    Ok(settled)
}

#[cfg(test)]
mod tests {
    use super::super::journal::Run;
    use super::super::stage::testing::Install;
    use super::*;

    fn run(journal: &mut Journal, id: &str, slot: &str, phase: Phase) {
        let mut run = Run::new(id, "0.5.0", "0.5.1", now_ms());
        run.candidate_slot = Some(slot.to_string());
        run.phase = phase;
        journal.record(run).unwrap();
    }

    /// BT-004 FR-28: which tab, not which process.
    #[test]
    fn a_reason_names_the_tab() {
        let tabs = [("a1000001".to_string(), "work".to_string()), ("a1000002".to_string(), "logs".to_string())];
        let why = "not everything: terminal a1000002: it does not answer";
        assert_eq!(with_names(why, &tabs), "not everything: tab \"logs\": it does not answer. Try again later, or close that tab first");
        let why = "terminal a1000001: what was noted down about it cannot be read";
        assert_eq!(with_names(why, &tabs), "tab \"work\": what was noted down about it cannot be read. Try again later");
        for other in ["the port is taken", "terminal b0000001: not known here"] {
            assert_eq!(with_names(other, &tabs), other);
        }
    }

    /// NFR-3, AC-5: the update died half-way; the selection still names
    /// the old version, and its next start closes the run as failed.
    #[test]
    fn a_run_left_open_without_a_commit_is_closed_as_failed_and_cleared_away() {
        let install = Install::new();
        let mut journal = Journal::open(&install.0, "t").unwrap();
        run(&mut journal, "run-1", "c", Phase::Permitted);
        trial::write_order(&install.0, &Order { format: 1, run_id: "run-1".into(), candidate_slot: "c".into(), candidate_sha256: String::new(), predecessor: ProcessId::current(), predecessor_slot: "a".into(), from_version: "0.5.0".into(), to_version: "0.5.1".into() }).unwrap();
        std::fs::write(install.0.join(UPDATE_DIR).join(permit::FILE_NAME), b"{}").unwrap();

        let settled = settle_at_start(&install.0, Slot::A, "t").unwrap();
        assert_eq!(settled.closed, ["run-1"]);
        assert!(settled.lines[0].contains("0.5.0 -> 0.5.1"), "{:?}", settled.lines);
        let journal = Journal::open(&install.0, "t").unwrap();
        let run = journal.run("run-1").unwrap();
        assert_eq!((run.phase, run.update_outcome, run.service_outcome, run.recovery_outcome), (Phase::Closed, UpdateOutcome::Failed, ServiceOutcome::Failed, RecoveryOutcome::Recovered));
        assert!(run.detail.as_deref().unwrap().contains("Permitted"));
        // No permit and no order are left for anyone to act on.
        assert!(!install.0.join(UPDATE_DIR).join(permit::FILE_NAME).exists());
        assert!(!trial::order_path(&install.0).exists());
        // A second start finds nothing to do.
        assert_eq!(settle_at_start(&install.0, Slot::A, "t").unwrap(), Settled::default());
    }

    /// FR-36, AC-8: committed, then the service stopped — the record says
    /// committed and failed, never just "updated".
    #[test]
    fn a_run_whose_commit_happened_is_closed_as_committed_with_a_failed_service() {
        let install = Install::new();
        let mut journal = Journal::open(&install.0, "t").unwrap();
        // The candidate committed and died before it wrote anything down.
        run(&mut journal, "run-1", "c", Phase::Permitted);
        let before = selection::read(&install.0).unwrap();
        permit::commit(&install.0, &before, Slot::C).unwrap();

        let settled = settle_at_start(&install.0, Slot::C, "t").unwrap();
        let journal = Journal::open(&install.0, "t").unwrap();
        let run = journal.run("run-1").unwrap();
        assert_eq!((run.update_outcome, run.service_outcome, run.recovery_outcome), (UpdateOutcome::Committed, ServiceOutcome::Failed, RecoveryOutcome::NotNeeded));
        let headline = run.headline(now_ms()).to_string();
        assert!(!headline.to_lowercase().starts_with("updated"), "{headline}");
        assert!(settled.lines[0].contains(&headline));
    }

    #[test]
    fn a_closed_run_is_left_as_it_is() {
        let install = Install::new();
        let mut journal = Journal::open(&install.0, "t").unwrap();
        run(&mut journal, "run-1", "c", Phase::Permitted);
        record_commit_reached(&install.0, "run-1", "t").unwrap();
        record_committed(&install.0, "run-1", "t").unwrap();
        let before = std::fs::read(Journal::path_in(&install.0)).unwrap();
        assert_eq!(settle_at_start(&install.0, Slot::C, "t").unwrap(), Settled::default());
        assert_eq!(std::fs::read(Journal::path_in(&install.0)).unwrap(), before);
        let journal = Journal::open(&install.0, "t").unwrap();
        let run = journal.run("run-1").unwrap();
        assert_eq!((run.phase, run.update_outcome, run.service_outcome), (Phase::Closed, UpdateOutcome::Committed, ServiceOutcome::Running));
    }

    /// FR-41: a record this version does not understand is moved aside,
    /// and the start says so.
    #[test]
    fn an_update_record_that_is_not_understood_is_moved_aside_and_reported() {
        let install = Install::new();
        std::fs::create_dir_all(install.0.join(UPDATE_DIR)).unwrap();
        std::fs::write(Journal::path_in(&install.0), br#"{"format":99,"runs":"?"}"#).unwrap();
        let settled = settle_at_start(&install.0, Slot::A, "stamp").unwrap();
        assert!(settled.lines[0].contains("journal.json.unreadable-stamp"), "{:?}", settled.lines);
        assert_eq!(std::fs::read(install.0.join(UPDATE_DIR).join("journal.json.unreadable-stamp")).unwrap(), br#"{"format":99,"runs":"?"}"#);
    }
}
