//! The four-stage verdict on a candidate (BT-002 FR-23): Ready → Stable →
//! Confirmed → Commit.
//!
//! Judging and settling are separate operations. A `judge_*` function
//! looks at an observation and says whether the next stage is reached; it
//! changes nothing. Only [`Trial::settle`] moves the stage, and only with
//! the [`Pass`] a judgement produced for exactly the stage the trial is in
//! — a stage cannot be skipped, settled twice, or settled on a judgement
//! made for an earlier state.
//!
//! This is the logic alone: who asks the candidate, over what, and what is
//! done on a failure is the caller's. Times are milliseconds on any one
//! clock.
//!
//! The observation times (FR-24) are short on purpose (NFR-1): while they
//! run, the terminals cannot be used. Spike S2 found a successor answering
//! from the first probe a second after every survivable death and never a
//! heartbeat gap over two seconds — nothing there asks for long windows.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::process::ProcessId;

/// JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
pub const JOB_KILL_ON_CLOSE: u32 = 0x2000;
/// JOB_OBJECT_LIMIT_BREAKAWAY_OK.
pub const JOB_BREAKAWAY_OK: u32 = 0x0800;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// A candidate that has not reported Ready by then has failed.
    pub ready_within_ms: u64,
    /// Stable: the same process answers again at least this long after
    /// its Ready…
    pub stable_after_ms: u64,
    /// …and no later than this after it.
    pub stable_within_ms: u64,
    /// Confirmed: the predecessor is gone and the candidate has lived
    /// this long since.
    pub confirmed_after_ms: u64,
}

pub const TIMING: Timing = Timing { ready_within_ms: 20_000, stable_after_ms: 2_000, stable_within_ms: 10_000, confirmed_after_ms: 2_000 };

/// The Job a candidate finds itself in (rule B's record).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobReport {
    pub in_job: bool,
    /// The Job's limit flags, when it could be asked.
    pub limit_flags: Option<u32>,
    /// The Job is the product's own (created and held by this process).
    pub owned: bool,
}

impl JobReport {
    pub const NONE: JobReport = JobReport { in_job: false, limit_flags: None, owned: false };

    /// In somebody else's Job that kills its processes when it closes and
    /// lets nothing out: this process dies whenever that somebody goes
    /// (Issue #68; S2 run r3). Such a candidate is not a successor. A Job
    /// whose flags cannot be read is taken for the worst.
    pub fn dies_with_a_foreign_job(&self) -> bool {
        if !self.in_job || self.owned {
            return false;
        }
        match self.limit_flags {
            Some(flags) => flags & JOB_KILL_ON_CLOSE != 0 && flags & JOB_BREAKAWAY_OK == 0,
            None => true,
        }
    }
}

/// What reading the store would mean — a plan; a trial changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum StoreReport {
    /// There is no store: a first start.
    Absent,
    /// Readable; this many sessions would be restored.
    Readable { sessions: usize },
    /// Not readable. Service would move it aside and start empty — it has
    /// NOT been moved.
    NeedsSettingAside { why: String },
    /// Saving sessions is off.
    Off,
}

/// What the candidate reports on the ready IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadyReport {
    pub run_id: String,
    pub process: ProcessId,
    /// The port is bound.
    pub bound: bool,
    pub store: StoreReport,
    /// The harmless fixed program ran in an isolated PTY (FR-21).
    pub pty_ok: bool,
    pub job: JobReport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// The candidate was started; nothing is known yet.
    Started,
    Ready,
    Stable,
    Confirmed,
    Committed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failed {
    /// The judgement is for another stage than the trial is in.
    NotAtStage { at: Stage, judged: Stage },
    OtherRun { answered: String },
    /// Not the process that reported Ready (another pid, or the pid of a
    /// process created at another time).
    OtherProcess { ready: ProcessId, answered: ProcessId },
    NotBound,
    PtyFailed,
    /// See [`JobReport::dies_with_a_foreign_job`].
    ForeignJob { limit_flags: Option<u32> },
    NotReadyInTime { waited_ms: u64 },
    NotStableInTime { waited_ms: u64 },
    /// The predecessor is still running: nothing is confirmed over it.
    PredecessorStillRunning,
}

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failed::NotAtStage { at, judged } => write!(f, "the trial is at {at:?}, not at the stage before {judged:?}"),
            Failed::OtherRun { answered } => write!(f, "the answer is for another update ({answered})"),
            Failed::OtherProcess { ready, answered } => {
                write!(f, "another process answered (pid {} created {}, not pid {} created {})", answered.pid, answered.created, ready.pid, ready.created)
            }
            Failed::NotBound => f.write_str("the candidate could not bind its port"),
            Failed::PtyFailed => f.write_str("the candidate could not run a program in a terminal"),
            Failed::ForeignJob { limit_flags: Some(flags) } => {
                write!(f, "the candidate is in a job it does not own that ends its processes when it closes (limit flags {flags:#x})")
            }
            Failed::ForeignJob { limit_flags: None } => f.write_str("the candidate is in a job it does not own, whose limits it cannot read"),
            Failed::NotReadyInTime { waited_ms } => write!(f, "the candidate was not ready after {waited_ms} ms"),
            Failed::NotStableInTime { waited_ms } => write!(f, "the candidate did not answer again within {waited_ms} ms of being ready"),
            Failed::PredecessorStillRunning => f.write_str("the predecessor is still running"),
        }
    }
}

/// A judgement that the next stage is reached. Made only by the `judge_*`
/// functions; used up by [`Trial::settle`].
#[derive(Debug, PartialEq, Eq)]
pub struct Pass {
    from: Stage,
    to: Stage,
    at_ms: u64,
    process: Option<ProcessId>,
}

impl Pass {
    pub fn stage(&self) -> Stage {
        self.to
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trial {
    run_id: String,
    timing: Timing,
    stage: Stage,
    started_at_ms: u64,
    /// The process that reported Ready, and when.
    candidate: Option<ProcessId>,
    ready_at_ms: Option<u64>,
    /// When the predecessor was first seen gone.
    predecessor_gone_at_ms: Option<u64>,
}

impl Trial {
    pub fn start(run_id: impl Into<String>, timing: Timing, now_ms: u64) -> Trial {
        Trial { run_id: run_id.into(), timing, stage: Stage::Started, started_at_ms: now_ms, candidate: None, ready_at_ms: None, predecessor_gone_at_ms: None }
    }

    /// The candidate's own continuation. It holds the predecessor's
    /// permit, and the predecessor issues that only after it judged
    /// Stable: the trial is taken up at that stage.
    pub fn resume_at_stable(run_id: impl Into<String>, timing: Timing, now_ms: u64) -> Trial {
        Trial { stage: Stage::Stable, ..Trial::start(run_id, timing, now_ms) }
    }

    pub fn stage(&self) -> Stage {
        self.stage
    }

    pub fn candidate(&self) -> Option<ProcessId> {
        self.candidate
    }

    fn at(&self, stage: Stage, judged: Stage) -> Result<(), Failed> {
        if self.stage == stage { Ok(()) } else { Err(Failed::NotAtStage { at: self.stage, judged }) }
    }

    fn same_run(&self, report: &ReadyReport) -> Result<(), Failed> {
        if report.run_id == self.run_id { Ok(()) } else { Err(Failed::OtherRun { answered: report.run_id.clone() }) }
    }

    /// 1. Ready: the candidate answered for this run — bound, the store
    /// read (whatever the result: that is reported, not judged), the PTY
    /// test passed — and it is not held in a foreign Job.
    pub fn judge_ready(&self, report: &ReadyReport, now_ms: u64) -> Result<Pass, Failed> {
        self.at(Stage::Started, Stage::Ready)?;
        self.same_run(report)?;
        if !report.bound {
            return Err(Failed::NotBound);
        }
        if !report.pty_ok {
            return Err(Failed::PtyFailed);
        }
        if report.job.dies_with_a_foreign_job() {
            return Err(Failed::ForeignJob { limit_flags: report.job.limit_flags });
        }
        Ok(Pass { from: Stage::Started, to: Stage::Ready, at_ms: now_ms, process: Some(report.process) })
    }

    /// 2. Stable: the same process instance — pid, creation time, run id —
    /// answers again, some time after its Ready. `Ok(None)`: too early to
    /// say; ask again.
    pub fn judge_stable(&self, report: &ReadyReport, now_ms: u64) -> Result<Option<Pass>, Failed> {
        self.at(Stage::Ready, Stage::Stable)?;
        self.same_run(report)?;
        let (ready, ready_at) = (self.candidate.expect("Ready has a process"), self.ready_at_ms.expect("Ready has a time"));
        if report.process != ready {
            return Err(Failed::OtherProcess { ready, answered: report.process });
        }
        if !report.bound {
            return Err(Failed::NotBound);
        }
        if now_ms.saturating_sub(ready_at) < self.timing.stable_after_ms {
            return Ok(None);
        }
        Ok(Some(Pass { from: Stage::Ready, to: Stage::Stable, at_ms: now_ms, process: None }))
    }

    /// Something that was seen, not a verdict: whether the predecessor
    /// process is running. The first time it is seen gone is kept; seeing
    /// it running again (it never should be) forgets that.
    pub fn observe_predecessor(&mut self, running: bool, now_ms: u64) {
        if running {
            self.predecessor_gone_at_ms = None;
        } else {
            self.predecessor_gone_at_ms.get_or_insert(now_ms);
        }
    }

    /// 3. Confirmed: the predecessor's end is established, and the
    /// candidate — the one judging — has lived for a while since.
    /// `Ok(None)`: not yet.
    pub fn judge_confirmed(&self, now_ms: u64) -> Result<Option<Pass>, Failed> {
        self.at(Stage::Stable, Stage::Confirmed)?;
        let Some(gone_at) = self.predecessor_gone_at_ms else { return Err(Failed::PredecessorStillRunning) };
        if now_ms.saturating_sub(gone_at) < self.timing.confirmed_after_ms {
            return Ok(None);
        }
        Ok(Some(Pass { from: Stage::Stable, to: Stage::Confirmed, at_ms: now_ms, process: None }))
    }

    /// 4. Commit: judged once the selection record was replaced and read
    /// back (`permit::commit` returned `Ok`) — `replaced` is that fact.
    pub fn judge_committed(&self, replaced: bool, now_ms: u64) -> Result<Option<Pass>, Failed> {
        self.at(Stage::Confirmed, Stage::Committed)?;
        Ok(replaced.then_some(Pass { from: Stage::Confirmed, to: Stage::Committed, at_ms: now_ms, process: None }))
    }

    /// Whether the stage the trial is waiting for is overdue.
    pub fn overdue(&self, now_ms: u64) -> Option<Failed> {
        match self.stage {
            Stage::Started => {
                let waited_ms = now_ms.saturating_sub(self.started_at_ms);
                (waited_ms > self.timing.ready_within_ms).then_some(Failed::NotReadyInTime { waited_ms })
            }
            Stage::Ready => {
                let waited_ms = now_ms.saturating_sub(self.ready_at_ms.expect("Ready has a time"));
                (waited_ms > self.timing.stable_within_ms).then_some(Failed::NotStableInTime { waited_ms })
            }
            _ => None,
        }
    }

    /// Settle a judgement: the trial moves to the stage it reached. A pass
    /// that was made for another stage than the trial is in now is refused
    /// and changes nothing.
    pub fn settle(&mut self, pass: Pass) -> Result<Stage, Failed> {
        if pass.from != self.stage {
            return Err(Failed::NotAtStage { at: self.stage, judged: pass.to });
        }
        if pass.to == Stage::Ready {
            self.candidate = pass.process;
            self.ready_at_ms = Some(pass.at_ms);
        }
        self.stage = pass.to;
        Ok(self.stage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_000_000;

    fn candidate() -> ProcessId {
        ProcessId { pid: 500, created: 77 }
    }

    fn report() -> ReadyReport {
        ReadyReport { run_id: "run-1".into(), process: candidate(), bound: true, store: StoreReport::Readable { sessions: 3 }, pty_ok: true, job: JobReport::NONE }
    }

    fn trial() -> Trial {
        Trial::start("run-1", TIMING, T0)
    }

    /// A trial settled up to `stage`, on the shortest allowed times.
    fn trial_at(stage: Stage) -> Trial {
        let mut t = trial();
        if stage >= Stage::Ready {
            let pass = t.judge_ready(&report(), T0 + 500).unwrap();
            t.settle(pass).unwrap();
        }
        if stage >= Stage::Stable {
            let pass = t.judge_stable(&report(), T0 + 2_500).unwrap().unwrap();
            t.settle(pass).unwrap();
        }
        if stage >= Stage::Confirmed {
            t.observe_predecessor(false, T0 + 3_000);
            let pass = t.judge_confirmed(T0 + 5_000).unwrap().unwrap();
            t.settle(pass).unwrap();
        }
        if stage >= Stage::Committed {
            let pass = t.judge_committed(true, T0 + 5_100).unwrap().unwrap();
            t.settle(pass).unwrap();
        }
        assert_eq!(t.stage(), stage);
        t
    }

    #[test]
    fn a_candidate_goes_through_the_four_stages_in_order() {
        let t = trial_at(Stage::Committed);
        assert_eq!(t.candidate(), Some(candidate()));
        assert!(Stage::Started < Stage::Ready && Stage::Ready < Stage::Stable && Stage::Stable < Stage::Confirmed && Stage::Confirmed < Stage::Committed);
    }

    /// Judging changes nothing: the same judgement can be made again, and
    /// the stage only moves on settling.
    #[test]
    fn a_judgement_does_not_move_the_stage() {
        let t = trial();
        let before = t.clone();
        let first = t.judge_ready(&report(), T0 + 100).unwrap();
        let second = t.judge_ready(&report(), T0 + 100).unwrap();
        assert_eq!(first, second);
        assert_eq!(t, before);
        assert_eq!(first.stage(), Stage::Ready);

        let t = trial_at(Stage::Ready);
        let before = t.clone();
        t.judge_stable(&report(), T0 + 9_000).unwrap().unwrap();
        assert_eq!(t, before);
        let t = trial_at(Stage::Confirmed);
        let before = t.clone();
        t.judge_committed(true, T0 + 9_000).unwrap().unwrap();
        assert_eq!(t, before);
    }

    /// No stage is skipped, none is settled twice, and a pass made for an
    /// earlier state is worth nothing later.
    #[test]
    fn a_stage_is_reached_only_from_the_one_before_it() {
        for stage in [Stage::Started, Stage::Ready, Stage::Stable, Stage::Confirmed, Stage::Committed] {
            let t = trial_at(stage);
            if stage != Stage::Started {
                assert_eq!(t.judge_ready(&report(), T0 + 9_000), Err(Failed::NotAtStage { at: stage, judged: Stage::Ready }));
            }
            if stage != Stage::Ready {
                assert_eq!(t.judge_stable(&report(), T0 + 9_000), Err(Failed::NotAtStage { at: stage, judged: Stage::Stable }));
            }
            if stage != Stage::Stable {
                assert_eq!(t.judge_confirmed(T0 + 9_000), Err(Failed::NotAtStage { at: stage, judged: Stage::Confirmed }));
            }
            if stage != Stage::Confirmed {
                assert_eq!(t.judge_committed(true, T0 + 9_000), Err(Failed::NotAtStage { at: stage, judged: Stage::Committed }));
            }
        }
        // The same pass, settled twice: the second is refused.
        let mut t = trial();
        let (one, two) = (t.judge_ready(&report(), T0 + 100).unwrap(), t.judge_ready(&report(), T0 + 100).unwrap());
        assert_eq!(t.settle(one), Ok(Stage::Ready));
        let before = t.clone();
        assert_eq!(t.settle(two), Err(Failed::NotAtStage { at: Stage::Ready, judged: Stage::Ready }));
        assert_eq!(t, before);
    }

    #[test]
    fn ready_needs_this_run_a_bound_port_and_a_working_terminal() {
        let t = trial();
        assert_eq!(t.judge_ready(&ReadyReport { run_id: "run-0".into(), ..report() }, T0), Err(Failed::OtherRun { answered: "run-0".into() }));
        assert_eq!(t.judge_ready(&ReadyReport { bound: false, ..report() }, T0), Err(Failed::NotBound));
        assert_eq!(t.judge_ready(&ReadyReport { pty_ok: false, ..report() }, T0), Err(Failed::PtyFailed));
        // What the store looks like is reported, not judged: a store that
        // needs setting aside is still Ready (BT-008 FR-14-4).
        for store in [StoreReport::Absent, StoreReport::Off, StoreReport::NeedsSettingAside { why: "not JSON".into() }] {
            assert!(t.judge_ready(&ReadyReport { store, ..report() }, T0).is_ok());
        }
    }

    /// The Ready condition from S2: a candidate inside somebody else's
    /// kill-on-close Job without breakaway is not confirmed as successor.
    #[test]
    fn a_candidate_held_in_a_foreign_job_is_not_ready() {
        let job = |in_job, limit_flags, owned| JobReport { in_job, limit_flags, owned };
        let cases = [
            (JobReport::NONE, false),
            (job(true, Some(0x2000), false), true),
            (job(true, Some(0x2000 | 0x0800), false), false),
            (job(true, Some(0x0800), false), false),
            (job(true, Some(0), false), false),
            (job(true, Some(0x2000), true), false),
            (job(true, None, false), true),
            (job(true, None, true), false),
            (job(false, Some(0x2000), false), false),
        ];
        for (job, dies) in cases {
            assert_eq!(job.dies_with_a_foreign_job(), dies, "{job:?}");
            let judged = trial().judge_ready(&ReadyReport { job, ..report() }, T0);
            assert_eq!(judged.is_err(), dies, "{job:?}");
            if dies {
                assert_eq!(judged, Err(Failed::ForeignJob { limit_flags: job.limit_flags }));
            }
        }
    }

    /// Stable is about the SAME process: same pid, same creation time,
    /// same run.
    #[test]
    fn stable_is_the_same_process_answering_again_later() {
        let t = trial_at(Stage::Ready);
        // (Ready was at T0 + 500.)
        assert_eq!(t.judge_stable(&report(), T0 + 500), Ok(None));
        assert_eq!(t.judge_stable(&report(), T0 + 2_499), Ok(None));
        assert!(t.judge_stable(&report(), T0 + 2_500).unwrap().is_some());

        let other_pid = ReadyReport { process: ProcessId { pid: 501, created: 77 }, ..report() };
        assert_eq!(t.judge_stable(&other_pid, T0 + 3_000), Err(Failed::OtherProcess { ready: candidate(), answered: other_pid.process }));
        // The same pid, but a process created at another time (the first
        // died, another got its number).
        let reborn = ReadyReport { process: ProcessId { pid: 500, created: 78 }, ..report() };
        assert_eq!(t.judge_stable(&reborn, T0 + 3_000), Err(Failed::OtherProcess { ready: candidate(), answered: reborn.process }));
        assert_eq!(t.judge_stable(&ReadyReport { run_id: "run-2".into(), ..report() }, T0 + 3_000), Err(Failed::OtherRun { answered: "run-2".into() }));
        assert_eq!(t.judge_stable(&ReadyReport { bound: false, ..report() }, T0 + 3_000), Err(Failed::NotBound));
    }

    #[test]
    fn a_slow_candidate_gets_its_full_stability_window_after_ready() {
        let mut t = trial();
        let ready = T0 + TIMING.ready_within_ms;
        let pass = t.judge_ready(&report(), ready).unwrap();
        assert_eq!(t.settle(pass), Ok(Stage::Ready));
        let stable = ready + TIMING.stable_after_ms;
        assert_eq!(t.overdue(stable), None);
        let pass = t.judge_stable(&report(), stable).unwrap().unwrap();
        assert_eq!(t.settle(pass), Ok(Stage::Stable));
    }

    #[test]
    fn a_candidate_that_does_not_answer_in_time_has_failed() {
        let t = trial();
        assert_eq!(t.overdue(T0 + 20_000), None);
        assert_eq!(t.overdue(T0 + 20_001), Some(Failed::NotReadyInTime { waited_ms: 20_001 }));
        let t = trial_at(Stage::Ready);
        assert_eq!(t.overdue(T0 + 500 + 10_000), None);
        assert_eq!(t.overdue(T0 + 500 + 10_001), Some(Failed::NotStableInTime { waited_ms: 10_001 }));
        // Later stages are the candidate's own; nothing is overdue here.
        for stage in [Stage::Stable, Stage::Confirmed, Stage::Committed] {
            assert_eq!(trial_at(stage).overdue(T0 + 10_000_000), None);
        }
    }

    /// Confirmed needs the predecessor's end — and time after it.
    #[test]
    fn confirmed_needs_the_predecessor_gone_and_the_candidate_alive_since() {
        let mut t = trial_at(Stage::Stable);
        assert_eq!(t.judge_confirmed(T0 + 9_000), Err(Failed::PredecessorStillRunning));
        t.observe_predecessor(true, T0 + 9_000);
        assert_eq!(t.judge_confirmed(T0 + 99_000), Err(Failed::PredecessorStillRunning));
        t.observe_predecessor(false, T0 + 10_000);
        // Seen gone again later: the first time counts.
        t.observe_predecessor(false, T0 + 11_000);
        assert_eq!(t.judge_confirmed(T0 + 11_999), Ok(None));
        assert!(t.judge_confirmed(T0 + 12_000).unwrap().is_some());
        // Seen running again: the count starts over.
        t.observe_predecessor(true, T0 + 12_500);
        assert_eq!(t.judge_confirmed(T0 + 20_000), Err(Failed::PredecessorStillRunning));
    }

    #[test]
    fn committed_is_settled_only_once_the_record_was_replaced() {
        let mut t = trial_at(Stage::Confirmed);
        assert_eq!(t.judge_committed(false, T0 + 6_000), Ok(None));
        assert_eq!(t.stage(), Stage::Confirmed);
        let pass = t.judge_committed(true, T0 + 6_000).unwrap().unwrap();
        assert_eq!(t.settle(pass), Ok(Stage::Committed));
    }

    #[test]
    fn a_report_is_plain_json_and_strict() {
        let text = serde_json::to_string(&report()).unwrap();
        assert_eq!(serde_json::from_str::<ReadyReport>(&text).unwrap(), report());
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["store"], serde_json::json!({ "readable": { "sessions": 3 } }));
        assert_eq!(serde_json::to_value(StoreReport::NeedsSettingAside { why: "x".into() }).unwrap(), serde_json::json!({ "needs_setting_aside": { "why": "x" } }));
        let mut extra = value.clone();
        extra["more"] = serde_json::json!(1);
        assert!(serde_json::from_value::<ReadyReport>(extra).is_err());
    }
}
