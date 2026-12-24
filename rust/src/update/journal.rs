//! The transaction record (BT-002 FR-34 – FR-41): one run id per update
//! request, followed from the check to the commit, the rollback and the
//! service coming back — and written down when it happens, not at the next
//! start.
//!
//! A run has no single "worked / failed". It has independent axes
//! ([`UpdateOutcome`], [`ServiceOutcome`], [`RecoveryOutcome`]), and what a
//! status shows is the worst of them: an update that was committed and
//! whose service then stopped is "committed / failed", never "updated".
//!
//! The record is the truth about updates; it is neither the diagnostic log
//! nor the audit log. A change that cannot be written is an error for the
//! caller, who then does not take the next irreversible step (FR-39).
//!
//! Who writes: the predecessor, until the commit. A candidate does not
//! write here before it has committed (FR-40) — the previous version must
//! find a record it can read if the trial fails.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::stage::UPDATE_DIR;

pub const FILE_NAME: &str = "journal.json";
pub const FORMAT: u64 = 1;
/// How many finished runs are kept.
pub const KEPT_RUNS: usize = 20;
/// A pending run whose heartbeat is older than this is stalled.
pub const STALLED_AFTER_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Checking,
    Staging,
    /// Verified and in a free slot; nothing started.
    Staged,
    /// Waiting for the user to confirm the end of the sessions.
    Guarding,
    Quiescing,
    TrialStarting,
    Ready,
    Stable,
    /// The handover permit is on disk; the predecessor is leaving.
    Permitted,
    Confirmed,
    Committed,
    /// Sessions are being restored by the new version.
    Restoring,
    /// Nothing more will happen in this run.
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateOutcome {
    Pending,
    Committed,
    RolledBack,
    Failed,
    /// Nothing to do (already current, refused before anything changed).
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceOutcome {
    Pending,
    Running,
    /// The service was not running before and is not running now.
    StoppedAsRequested,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryOutcome {
    NotNeeded,
    Pending,
    /// The earlier version was brought back and answers.
    Recovered,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub run_id: String,
    pub from_version: String,
    pub to_version: String,
    /// The slot the candidate was staged in, once known.
    pub candidate_slot: Option<String>,
    pub phase: Phase,
    pub update_outcome: UpdateOutcome,
    pub service_outcome: ServiceOutcome,
    pub recovery_outcome: RecoveryOutcome,
    /// Why, in words, when something did not go as asked.
    pub detail: Option<String>,
    /// Unix milliseconds.
    pub started_at_ms: u64,
    pub heartbeat_at_ms: u64,
}

impl Run {
    pub fn new(run_id: impl Into<String>, from_version: &str, to_version: &str, now_ms: u64) -> Run {
        Run {
            run_id: run_id.into(),
            from_version: from_version.to_string(),
            to_version: to_version.to_string(),
            candidate_slot: None,
            phase: Phase::Checking,
            update_outcome: UpdateOutcome::Pending,
            service_outcome: ServiceOutcome::Pending,
            recovery_outcome: RecoveryOutcome::NotNeeded,
            detail: None,
            started_at_ms: now_ms,
            heartbeat_at_ms: now_ms,
        }
    }

    /// Still open: something may yet happen in it.
    pub fn is_open(&self) -> bool {
        self.phase != Phase::Closed
    }

    /// Open, and nobody has touched it for too long.
    pub fn is_stalled(&self, now_ms: u64) -> bool {
        self.is_open() && now_ms.saturating_sub(self.heartbeat_at_ms) > STALLED_AFTER_MS
    }

    /// The one line a status leads with: the worst axis decides (FR-36).
    pub fn headline(&self, now_ms: u64) -> Headline {
        use {RecoveryOutcome as R, ServiceOutcome as S, UpdateOutcome as U};
        let update = match self.update_outcome {
            U::Pending => "pending",
            U::Committed => "committed",
            U::RolledBack => "rolled back",
            U::Failed => "failed",
            U::Skipped => "skipped",
        };
        let service = match self.service_outcome {
            S::Pending => "pending",
            S::Running => "running",
            S::StoppedAsRequested => "stopped as before",
            S::Failed => "failed",
            S::Unknown => "unknown",
        };
        let bad = self.update_outcome == U::Failed || self.service_outcome == S::Failed || self.recovery_outcome == R::Failed;
        let unsure = self.service_outcome == S::Unknown || self.recovery_outcome == R::Pending || self.is_stalled(now_ms);
        let unfinished = self.update_outcome == U::Pending || self.service_outcome == S::Pending;
        let level = if bad {
            Level::Failed
        } else if unsure {
            Level::Unknown
        } else if self.update_outcome == U::RolledBack {
            Level::RolledBack
        } else if unfinished {
            Level::InProgress
        } else {
            Level::Ok
        };
        let mut text = match (self.update_outcome, self.service_outcome) {
            // The only combination that may be called "updated".
            (U::Committed, S::Running) => format!("updated to {}", self.to_version),
            (U::Committed, S::StoppedAsRequested) => format!("updated to {} (not running, as before)", self.to_version),
            (U::Skipped, _) => format!("no update applied; service {service}"),
            _ => format!("update to {} {update}; service {service}", self.to_version),
        };
        match self.recovery_outcome {
            R::NotNeeded => {}
            R::Pending => text.push_str("; recovery pending"),
            R::Recovered => text.push_str(&format!("; {} is back", self.from_version)),
            R::Failed => text.push_str("; recovery failed"),
        }
        if self.is_stalled(now_ms) {
            text.push_str(&format!("; stalled at {:?}", self.phase));
        } else if self.is_open() {
            text.push_str(&format!("; phase {:?}", self.phase));
        }
        if let Some(detail) = &self.detail {
            text.push_str(&format!(" — {detail}"));
        }
        Headline { level, text }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    InProgress,
    RolledBack,
    Unknown,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Headline {
    pub level: Level,
    pub text: String,
}

impl fmt::Display for Headline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OnDisk {
    format: u64,
    runs: Vec<Run>,
}

/// The record in memory. Every change goes through [`Journal::record`],
/// which is on disk when it returns `Ok`.
#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    runs: Vec<Run>,
    /// Where a record this version could not read was moved to (FR-41).
    pub set_aside: Option<PathBuf>,
}

impl Journal {
    pub fn path_in(install: &Path) -> PathBuf {
        install.join(UPDATE_DIR).join(FILE_NAME)
    }

    /// Open the install's record. A record that is missing is empty. One
    /// that cannot be understood — another format, damaged — is moved
    /// aside (never deleted, never overwritten) and the record starts
    /// empty; [`Journal::set_aside`] says so, for the status (FR-41).
    /// `stamp` makes the name it is moved to.
    pub fn open(install: &Path, stamp: &str) -> io::Result<Journal> {
        let path = Journal::path_in(install);
        let text = match fs::read(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Journal { path, runs: Vec::new(), set_aside: None }),
            Err(e) => return Err(e),
        };
        match serde_json::from_slice::<OnDisk>(&text) {
            Ok(disk) if disk.format == FORMAT => Ok(Journal { path, runs: disk.runs, set_aside: None }),
            _ => {
                let aside = path.with_file_name(format!("{FILE_NAME}.unreadable-{stamp}"));
                fs::rename(&path, &aside)?;
                Ok(Journal { path, runs: Vec::new(), set_aside: Some(aside) })
            }
        }
    }

    /// The most recent run in the record, read and nothing else: unlike
    /// [`Journal::open`] a record that is not understood stays where it is.
    pub fn last_run(install: &Path) -> Result<Option<Run>, String> {
        match fs::read(Journal::path_in(install)) {
            Ok(text) => match serde_json::from_slice::<OnDisk>(&text) {
                Ok(mut disk) if disk.format == FORMAT => Ok(disk.runs.pop()),
                _ => Err("the update record is not one this version understands".to_string()),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("the update record cannot be read: {e}")),
        }
    }

    pub fn runs(&self) -> &[Run] {
        &self.runs
    }

    pub fn run(&self, run_id: &str) -> Option<&Run> {
        self.runs.iter().find(|r| r.run_id == run_id)
    }

    /// The most recent run, for a status.
    pub fn latest(&self) -> Option<&Run> {
        self.runs.last()
    }

    /// The runs in which something may still happen.
    pub fn open_runs(&self) -> impl Iterator<Item = &Run> {
        self.runs.iter().filter(|r| r.is_open())
    }

    /// Add `run`, or replace the run of that id, and write the record.
    /// `Err`: nothing is on disk that was not before — and the caller does
    /// not go on to anything that cannot be undone (FR-39).
    pub fn record(&mut self, run: Run) -> io::Result<()> {
        let mut runs = self.runs.clone();
        match runs.iter_mut().find(|r| r.run_id == run.run_id) {
            Some(existing) => *existing = run,
            None => runs.push(run),
        }
        // Old finished runs go; an open run is never dropped.
        while runs.len() > KEPT_RUNS {
            match runs.iter().position(|r| !r.is_open()) {
                Some(oldest_closed) => drop(runs.remove(oldest_closed)),
                None => break,
            }
        }
        write_atomically(&self.path, &serde_json::to_vec_pretty(&OnDisk { format: FORMAT, runs: runs.clone() }).expect("a run is plain data"))?;
        self.runs = runs;
        Ok(())
    }

    /// Change the run of that id and write the record. `Ok(false)`: there
    /// is no such run.
    pub fn update(&mut self, run_id: &str, now_ms: u64, change: impl FnOnce(&mut Run)) -> io::Result<bool> {
        let Some(mut run) = self.run(run_id).cloned() else { return Ok(false) };
        change(&mut run);
        run.heartbeat_at_ms = now_ms;
        self.record(run).map(|()| true)
    }

    /// An update is under way and still moving: only the heartbeat.
    pub fn heartbeat(&mut self, run_id: &str, now_ms: u64) -> io::Result<bool> {
        self.update(run_id, now_ms, |_| {})
    }

    /// At a start, with neither the trial lock nor the host lock held by
    /// anyone (BT-002 FR-22): every run still open was abandoned — its
    /// processes are gone. Each is closed as failed, with the service's
    /// state as the caller found it. Returns the run ids closed.
    pub fn close_abandoned(&mut self, now_ms: u64, service: ServiceOutcome) -> io::Result<Vec<String>> {
        let abandoned: Vec<String> = self.open_runs().map(|r| r.run_id.clone()).collect();
        for run_id in &abandoned {
            self.update(run_id, now_ms, |run| {
                let reached = run.phase;
                // A commit that happened stays a commit.
                if run.update_outcome == UpdateOutcome::Pending {
                    run.update_outcome = UpdateOutcome::Failed;
                }
                if run.service_outcome == ServiceOutcome::Pending {
                    run.service_outcome = service;
                }
                run.phase = Phase::Closed;
                run.detail.get_or_insert_with(|| format!("the update stopped at {reached:?} and was closed at the next start"));
            })?;
        }
        Ok(abandoned)
    }
}

/// Write `bytes` to `path` so that the file is the old content or the new
/// one, and is on disk when this returns.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("no directory"))?;
    fs::create_dir_all(dir)?;
    let mut name = path.file_name().ok_or_else(|| io::Error::other("no file name"))?.to_owned();
    name.push(format!(".tmp.{}", std::process::id()));
    let tmp = dir.join(name);
    let written = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written?;
    if let Ok(dir) = fs::File::open(dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::stage::testing::Install;
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    fn run(id: &str) -> Run {
        Run::new(id, "0.5.0", "0.5.1", NOW)
    }

    fn with(update: UpdateOutcome, service: ServiceOutcome, recovery: RecoveryOutcome) -> Run {
        Run { update_outcome: update, service_outcome: service, recovery_outcome: recovery, phase: Phase::Closed, ..run("r") }
    }

    #[test]
    fn a_run_is_on_disk_when_it_was_recorded() {
        let install = Install::new();
        let mut journal = Journal::open(&install.0, "s").unwrap();
        assert!(journal.runs().is_empty() && journal.set_aside.is_none());
        journal.record(run("r1")).unwrap();
        journal.update("r1", NOW + 5, |r| r.phase = Phase::Staged).unwrap();
        assert!(!journal.update("no-such-run", NOW, |_| {}).unwrap());

        let again = Journal::open(&install.0, "s").unwrap();
        assert_eq!(again.runs(), journal.runs());
        let r1 = again.run("r1").unwrap();
        assert_eq!((r1.phase, r1.heartbeat_at_ms, r1.started_at_ms), (Phase::Staged, NOW + 5, NOW));
        assert_eq!(install.names().iter().filter(|n| n.starts_with("update/")).collect::<Vec<_>>(), ["update/journal.json"]);
    }

    /// AC-8 (FR-36): the headline is the worst axis.
    #[test]
    fn the_headline_is_the_worst_axis() {
        use {RecoveryOutcome as R, ServiceOutcome as S, UpdateOutcome as U};
        let cases = [
            (U::Committed, S::Running, R::NotNeeded, Level::Ok, "updated to 0.5.1"),
            (U::Committed, S::StoppedAsRequested, R::NotNeeded, Level::Ok, "updated to 0.5.1 (not running, as before)"),
            // Committed, then the service stopped (#68): not "updated".
            (U::Committed, S::Failed, R::NotNeeded, Level::Failed, "update to 0.5.1 committed; service failed"),
            (U::Committed, S::Unknown, R::NotNeeded, Level::Unknown, "update to 0.5.1 committed; service unknown"),
            (U::RolledBack, S::Running, R::Recovered, Level::RolledBack, "update to 0.5.1 rolled back; service running; 0.5.0 is back"),
            (U::Failed, S::Running, R::NotNeeded, Level::Failed, "update to 0.5.1 failed; service running"),
            (U::Failed, S::Failed, R::Failed, Level::Failed, "update to 0.5.1 failed; service failed; recovery failed"),
            (U::RolledBack, S::Pending, R::Pending, Level::Unknown, "update to 0.5.1 rolled back; service pending; recovery pending"),
            (U::Skipped, S::Running, R::NotNeeded, Level::Ok, "no update applied; service running"),
            (U::Pending, S::Pending, R::NotNeeded, Level::InProgress, "update to 0.5.1 pending; service pending"),
        ];
        for (update, service, recovery, level, text) in cases {
            let headline = with(update, service, recovery).headline(NOW);
            assert_eq!((headline.level, headline.text.as_str()), (level, text));
            if (update, service) != (U::Committed, S::Running) && (update, service) != (U::Committed, S::StoppedAsRequested) {
                assert!(!headline.text.starts_with("updated"), "{text}");
            }
        }
        let mut detailed = with(U::Failed, S::Running, R::NotNeeded);
        detailed.detail = Some("the download's SHA-256 does not match".into());
        assert_eq!(detailed.headline(NOW).text, "update to 0.5.1 failed; service running — the download's SHA-256 does not match");
        assert!(Level::Failed > Level::Unknown && Level::Unknown > Level::RolledBack && Level::RolledBack > Level::InProgress && Level::InProgress > Level::Ok);
    }

    /// FR-37: an open run that nobody touches is stalled, and says so.
    #[test]
    fn an_open_run_without_a_heartbeat_is_stalled() {
        let mut open = run("r");
        open.phase = Phase::TrialStarting;
        assert!(!open.is_stalled(NOW + STALLED_AFTER_MS));
        assert!(open.is_stalled(NOW + STALLED_AFTER_MS + 1));
        let headline = open.headline(NOW + STALLED_AFTER_MS + 1);
        assert_eq!((headline.level, headline.text.as_str()), (Level::Unknown, "update to 0.5.1 pending; service pending; stalled at TrialStarting"));
        open.phase = Phase::Closed;
        assert!(!open.is_stalled(NOW + 10 * STALLED_AFTER_MS));

        let install = Install::new();
        let mut journal = Journal::open(&install.0, "s").unwrap();
        journal.record(run("r")).unwrap();
        journal.heartbeat("r", NOW + STALLED_AFTER_MS).unwrap();
        assert!(!journal.run("r").unwrap().is_stalled(NOW + STALLED_AFTER_MS + 1));
    }

    /// FR-39: a record that cannot be written is an error, and the record
    /// in memory does not claim what is not on disk.
    #[test]
    fn a_change_that_cannot_be_written_is_an_error_and_not_remembered() {
        let install = Install::new();
        let mut journal = Journal::open(&install.0, "s").unwrap();
        journal.record(run("r1")).unwrap();
        // The record's place is taken by a directory: the rename fails.
        let path = Journal::path_in(&install.0);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("in the way"), "").unwrap();
        assert!(journal.update("r1", NOW, |r| r.phase = Phase::Permitted).is_err());
        assert_eq!(journal.run("r1").unwrap().phase, Phase::Checking);
        assert!(journal.record(run("r2")).is_err());
        assert!(journal.run("r2").is_none());
        // No temporary file stays behind.
        assert!(!install.names().iter().any(|n| n.contains(".tmp.")), "{:?}", install.names());
    }

    /// FR-41: a record of a format this version does not know (written by
    /// a newer version before a rollback) is moved aside, not read, not
    /// destroyed.
    #[test]
    fn a_record_this_version_cannot_read_is_set_aside() {
        for content in [r#"{"format":2,"runs":[],"something":"new"}"#, r#"{"format":2,"runs":[]}"#, "not json", "", r#"{"format":1,"runs":[{"run_id":"x"}]}"#, r#"{"format":1,"runs":[],"extra":1}"#] {
            let install = Install::new();
            let path = Journal::path_in(&install.0);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            let mut journal = Journal::open(&install.0, "20261205T101500").unwrap();
            assert!(journal.runs().is_empty(), "{content}");
            let aside = journal.set_aside.clone().unwrap();
            assert_eq!(aside.file_name().unwrap(), "journal.json.unreadable-20261205T101500");
            assert_eq!(fs::read_to_string(&aside).unwrap(), content);
            assert!(!path.exists());
            journal.record(run("r1")).unwrap();
            assert_eq!(Journal::open(&install.0, "later").unwrap().runs().len(), 1);
            assert_eq!(fs::read_to_string(&aside).unwrap(), content);
        }
    }

    /// FR-22, BT-008 FR-16-6: at a start with nobody holding a lock, what
    /// is still open was abandoned.
    #[test]
    fn open_runs_are_closed_as_failed_at_the_next_start() {
        let install = Install::new();
        let mut journal = Journal::open(&install.0, "s").unwrap();
        let mut done = run("done");
        done.phase = Phase::Closed;
        done.update_outcome = UpdateOutcome::Committed;
        done.service_outcome = ServiceOutcome::Running;
        journal.record(done.clone()).unwrap();
        let mut trial = run("trial");
        trial.phase = Phase::Ready;
        journal.record(trial).unwrap();
        // Committed, but the service never came up (the candidate died
        // right after its commit).
        let mut committed = run("committed");
        committed.phase = Phase::Committed;
        committed.update_outcome = UpdateOutcome::Committed;
        journal.record(committed).unwrap();

        let closed = journal.close_abandoned(NOW + 60_000, ServiceOutcome::Running).unwrap();
        assert_eq!(closed, ["trial", "committed"]);
        assert_eq!(journal.run("done"), Some(&done));
        let trial = journal.run("trial").unwrap();
        assert_eq!((trial.phase, trial.update_outcome, trial.service_outcome), (Phase::Closed, UpdateOutcome::Failed, ServiceOutcome::Running));
        assert_eq!(trial.detail.as_deref(), Some("the update stopped at Ready and was closed at the next start"));
        let committed = journal.run("committed").unwrap();
        assert_eq!((committed.update_outcome, committed.service_outcome), (UpdateOutcome::Committed, ServiceOutcome::Running));
        assert!(journal.close_abandoned(NOW + 70_000, ServiceOutcome::Running).unwrap().is_empty());
        assert_eq!(Journal::open(&install.0, "s").unwrap().runs(), journal.runs());
    }

    #[test]
    fn old_finished_runs_go_and_open_runs_never_do() {
        let install = Install::new();
        let mut journal = Journal::open(&install.0, "s").unwrap();
        let mut open = run("open");
        open.phase = Phase::Staged;
        journal.record(open).unwrap();
        for n in 0..KEPT_RUNS + 5 {
            let mut closed = run(&format!("closed-{n}"));
            closed.phase = Phase::Closed;
            journal.record(closed).unwrap();
        }
        assert_eq!(journal.runs().len(), KEPT_RUNS);
        assert!(journal.run("open").is_some());
        assert!(journal.run("closed-0").is_none());
        assert_eq!(journal.latest().unwrap().run_id, format!("closed-{}", KEPT_RUNS + 4));
    }

    #[test]
    fn the_file_is_plain_readable_json() {
        let install = Install::new();
        let mut journal = Journal::open(&install.0, "s").unwrap();
        journal.record(run("r1")).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&fs::read(Journal::path_in(&install.0)).unwrap()).unwrap();
        assert_eq!(value["format"], 1);
        assert_eq!(value["runs"][0]["phase"], "checking");
        assert_eq!(value["runs"][0]["update_outcome"], "pending");
        assert_eq!(value["runs"][0]["recovery_outcome"], "not_needed");
    }
}
