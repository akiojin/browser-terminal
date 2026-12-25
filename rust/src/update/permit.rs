//! The handover permit and the commit (BT-002 FR-25 – FR-29).
//!
//! Only the candidate confirms itself. Before the predecessor leaves, it
//! puts a permit on disk: this run, this candidate process (slot, binary,
//! pid and creation time), this predecessor, valid until then, and the
//! selection record it expects. The candidate takes the permit — once —
//! and commits by replacing the selection record, but only if the record
//! is still the expected one (a compare-and-swap).
//!
//! If the candidate dies anywhere before the swap, the record names the
//! earlier version as before and the next start runs it (FR-30).

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bt_install::selection::{self, Selection, Slot};
use serde::{Deserialize, Serialize};

use super::journal::write_atomically;
use super::process::ProcessId;
use super::stage::UPDATE_DIR;

pub const FILE_NAME: &str = "permit.json";
pub const FORMAT: u64 = 1;
/// Whoever replaces the selection record holds this lock while comparing
/// and writing.
pub const SELECTION_LOCK: &str = "selection.lock";
/// The candidate was asked to end before it had a permit, and takes none any
/// more: the run it was tried in.
const DECLINED: &str = "declined";
/// The predecessor was asked to end when it had handed over already: the run.
const QUIT: &str = "quit";
/// How long a permit is good for. The candidate uses it within seconds;
/// this bounds how long a forgotten one could be picked up.
pub const PERMIT_TTL: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permit {
    pub format: u64,
    pub run_id: String,
    pub candidate_slot: String,
    /// The SHA-256 of the candidate's binary.
    pub candidate_sha256: String,
    pub candidate: ProcessId,
    pub predecessor_slot: String,
    pub predecessor: ProcessId,
    /// Unix milliseconds.
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    /// The selection record's text as the predecessor read it.
    pub expected_selection: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PermitError {
    /// There is no permit (none was issued, or it was used).
    None,
    Unreadable(String),
    OtherRun { permit: String },
    /// The permit is for another process — also another process of the
    /// very same binary.
    OtherCandidate,
    OtherBinary,
    Expired { by_ms: u64 },
    Io(String),
}

impl fmt::Display for PermitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PermitError::None => f.write_str("there is no handover permit"),
            PermitError::Unreadable(why) => write!(f, "the handover permit cannot be read: {why}"),
            PermitError::OtherRun { permit } => write!(f, "the handover permit is for another update ({permit})"),
            PermitError::OtherCandidate => f.write_str("the handover permit is for another process"),
            PermitError::OtherBinary => f.write_str("the handover permit is for another binary"),
            PermitError::Expired { by_ms } => write!(f, "the handover permit expired {by_ms} ms ago"),
            PermitError::Io(why) => write!(f, "the handover permit: {why}"),
        }
    }
}

fn permit_path(install: &Path) -> PathBuf {
    install.join(UPDATE_DIR).join(FILE_NAME)
}

/// The predecessor's last act before it leaves: the permit, on disk.
/// `Err`: there is no permit, and the predecessor does not leave.
pub fn issue(install: &Path, permit: &Permit) -> io::Result<()> {
    let _settled = lock(install)?;
    if noted(install, DECLINED, &permit.run_id) {
        return Err(io::Error::other("the next version was asked to end"));
    }
    write_atomically(&permit_path(install), &serde_json::to_vec_pretty(permit).expect("a permit is plain data"))
}

/// Withdraw a permit that was issued (the predecessor stays after all).
pub fn withdraw(install: &Path) {
    let _ = fs::remove_file(permit_path(install));
    for note in [DECLINED, QUIT] {
        let _ = fs::remove_file(install.join(UPDATE_DIR).join(note));
    }
}

fn lock(install: &Path) -> io::Result<fs::File> {
    let dir = install.join(UPDATE_DIR);
    fs::create_dir_all(&dir)?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(SELECTION_LOCK))?;
    // (Whoever else has it needs it for a moment only.)
    let until = Instant::now() + LOCK_WAIT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(e.into()),
        }
    }
}
const LOCK_WAIT: Duration = Duration::from_secs(5);

fn noted(install: &Path, note: &str, run_id: &str) -> bool {
    fs::read(install.join(UPDATE_DIR).join(note)).is_ok_and(|run| run == run_id.as_bytes())
}

/// The candidate was asked to end (FR-49). `Ok(None)`: it can, and its
/// predecessor stays, because there is no permit and none comes any more.
/// `Ok(Some)`: the predecessor has left or is about to, and what it has
/// handed over is this process's to end.
pub fn decline(install: &Path, claim: &Claim) -> Result<Option<Permit>, PermitError> {
    let io = |e: io::Error| PermitError::Io(e.to_string());
    let _settled = lock(install).map_err(io)?;
    match take(install, claim) {
        Ok(permit) => Ok(Some(permit)),
        Err(PermitError::None) => {
            write_atomically(&install.join(UPDATE_DIR).join(DECLINED), claim.run_id.as_bytes()).map_err(io)?;
            Ok(None)
        }
        Err(other) => Err(other),
    }
}

/// The predecessor was asked to end while it was handing over: for the
/// candidate, which sees it once this process is gone.
pub fn leave_quit(install: &Path, run_id: &str) -> io::Result<()> {
    write_atomically(&install.join(UPDATE_DIR).join(QUIT), run_id.as_bytes())
}

pub fn take_quit(install: &Path, run_id: &str) -> bool {
    let asked = noted(install, QUIT, run_id);
    if asked {
        // (It is for this run alone: one that cannot be removed does no harm.)
        let _ = fs::remove_file(install.join(UPDATE_DIR).join(QUIT));
    }
    asked
}

/// Who asks for the permit.
#[derive(Debug, Clone)]
pub struct Claim<'a> {
    pub run_id: &'a str,
    pub slot: Slot,
    pub sha256: &'a str,
    pub process: ProcessId,
    pub now_ms: u64,
}

/// Take the permit: check that it is for exactly this candidate, and use
/// it up. It can be taken once; a permit that is for someone else stays
/// where it is (it is not this process's to destroy).
pub fn take(install: &Path, claim: &Claim) -> Result<Permit, PermitError> {
    let path = permit_path(install);
    let text = match fs::read(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(PermitError::None),
        Err(e) => return Err(PermitError::Io(e.to_string())),
    };
    let permit = check(&text, claim)?;
    // Using it up is one rename: of two takers, one gets NotFound.
    let used = path.with_file_name(format!("{FILE_NAME}.used.{}", claim.process.pid));
    match fs::rename(&path, &used) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(PermitError::None),
        Err(e) => return Err(PermitError::Io(e.to_string())),
    }
    // What was taken must be what was checked (the file could have been
    // replaced between the read and the rename).
    let taken = fs::read(&used).map_err(|e| PermitError::Io(e.to_string()));
    let _ = fs::remove_file(&used);
    if taken? != text {
        return Err(PermitError::Unreadable("it changed while it was being taken".into()));
    }
    Ok(permit)
}

fn check(text: &[u8], claim: &Claim) -> Result<Permit, PermitError> {
    let permit: Permit = serde_json::from_slice(text).map_err(|e| PermitError::Unreadable(e.to_string()))?;
    if permit.format != FORMAT {
        return Err(PermitError::Unreadable(format!("unknown format {}", permit.format)));
    }
    if permit.run_id != claim.run_id {
        return Err(PermitError::OtherRun { permit: permit.run_id });
    }
    if permit.candidate != claim.process || permit.candidate_slot != claim.slot.name() {
        return Err(PermitError::OtherCandidate);
    }
    if permit.candidate_sha256 != claim.sha256 {
        return Err(PermitError::OtherBinary);
    }
    if claim.now_ms >= permit.expires_at_ms {
        return Err(PermitError::Expired { by_ms: claim.now_ms - permit.expires_at_ms });
    }
    // The expected record must be one, and must not already name the
    // candidate's slot.
    let expected = selection::parse(permit.expected_selection.as_bytes()).map_err(|e| PermitError::Unreadable(format!("expected selection: {e}")))?;
    if expected.committed(claim.slot).is_none() {
        return Err(PermitError::Unreadable("the expected selection already names the candidate's slot".into()));
    }
    Ok(permit)
}

// ------------------------------------------------------------------ commit

#[derive(Debug)]
pub enum CommitError {
    /// Someone else is replacing the record right now.
    Busy,
    /// The record is not the expected one (FR-28): nothing was written.
    Changed { expected: String, found: String },
    Read(selection::ReadError),
    /// The record could not be replaced; the old record is intact.
    Write(selection::WriteError),
    /// The record was replaced, but reading it back from disk did not
    /// give what was written. Service is not opened on this.
    NotReadBack { found: String },
    Io(io::Error),
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommitError::Busy => f.write_str("the selection record is being replaced by someone else"),
            CommitError::Changed { expected, found } => write!(f, "the selection record is {found:?}, not the expected {expected:?}; nothing was committed"),
            CommitError::Read(e) => write!(f, "the selection record cannot be read: {e}"),
            CommitError::Write(e) => write!(f, "the selection record could not be replaced: {e}"),
            CommitError::NotReadBack { found } => write!(f, "the selection record reads back as {found:?}"),
            CommitError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// What a commit did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    pub selection: Selection,
    /// Whether the replacement is known to be on disk (see
    /// `bt_install::selection::Written::durable`).
    pub durable: bool,
}

/// Replace the record by `{confirmed = candidate, previous = the confirmed
/// before}` if — and only if — it still reads `expected`; then read it
/// back from disk. This is the first step after a commit decision, and
/// nothing is opened before it returns `Ok` (FR-29).
pub fn commit(install: &Path, expected: &Selection, candidate: Slot) -> Result<Committed, CommitError> {
    let new = expected.committed(candidate).ok_or_else(|| CommitError::Changed { expected: expected.encode(), found: expected.encode() })?;
    swap(install, expected, &new)
}

/// BT-011 FR-18. Earlier builds do not advertise profile support, so never
/// infer compatibility from the release number. Compare again inside swap.
pub(super) fn manual_rollback(
    install: &Path, expected: &Selection, affected: usize, consent: impl FnOnce(&str) -> bool,
) -> Result<Option<Committed>, CommitError> {
    let Some(new) = expected.rolled_back() else { return Ok(None) };
    let warning = format!(
        "{affected} affected sessions (including Past). A version without profile support may start the default shell. \
         Saving there may lose profile assignments and their numbers. Even after upgrading again, \
         assignment may reset to 0 and stale requests with the number omitted may succeed."
    );
    if !consent(&warning) { return Ok(None); }
    swap(install, expected, &new).map(Some)
}

/// Automatic installation recovery only. The record's two entries change places,
/// once. `Ok(None)`: there is no previous version to go back to.
pub(crate) fn roll_back(install: &Path) -> Result<Option<Committed>, CommitError> {
    let current = selection::read(install).map_err(CommitError::Read)?;
    match current.rolled_back() {
        Some(new) => swap(install, &current, &new).map(Some),
        None => Ok(None),
    }
}

/// Put the record back to `former` — what it was before a commit that is
/// taken back — if it still reads `expected`, what that commit wrote.
/// Unlike [`roll_back`], which leaves the version gone back from as the
/// previous one, nothing of the commit is left (the installer, when the
/// version it placed beside another cannot be started: BT-007 FR-23).
pub fn restore(install: &Path, expected: &Selection, former: &Selection) -> Result<Committed, CommitError> {
    swap(install, expected, former)
}

fn swap(install: &Path, expected: &Selection, new: &Selection) -> Result<Committed, CommitError> {
    let dir = install.join(UPDATE_DIR);
    fs::create_dir_all(&dir).map_err(CommitError::Io)?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(SELECTION_LOCK)).map_err(CommitError::Io)?;
    if lock.try_lock().is_err() {
        return Err(CommitError::Busy);
    }
    let found = selection::read(install).map_err(CommitError::Read)?;
    if found != *expected {
        return Err(CommitError::Changed { expected: expected.encode(), found: found.encode() });
    }
    let written = selection::write(install, new).map_err(CommitError::Write)?;
    let back = selection::read(install).map_err(CommitError::Read)?;
    if back != *new {
        return Err(CommitError::NotReadBack { found: back.encode() });
    }
    Ok(Committed { selection: *new, durable: written.durable })
}

#[cfg(test)]
mod tests {
    use super::super::stage::testing::Install;
    use super::*;

    const NOW: u64 = 1_800_000_000_000;
    const SHA: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

    fn me() -> ProcessId {
        ProcessId { pid: 4242, created: 133_000_000_000_000_000 }
    }

    fn permit() -> Permit {
        Permit {
            format: FORMAT,
            run_id: "run-1".into(),
            candidate_slot: "c".into(),
            candidate_sha256: SHA.into(),
            candidate: me(),
            predecessor_slot: "a".into(),
            predecessor: ProcessId { pid: 1111, created: 132_000_000_000_000_000 },
            issued_at_ms: NOW,
            expires_at_ms: NOW + PERMIT_TTL.as_millis() as u64,
            expected_selection: "a\nb\n".into(),
        }
    }

    fn claim() -> Claim<'static> {
        Claim { run_id: "run-1", slot: Slot::C, sha256: SHA, process: me(), now_ms: NOW + 3000 }
    }

    fn sel(confirmed: Slot, previous: Option<Slot>) -> Selection {
        Selection::new(confirmed, previous).unwrap()
    }

    fn update_files(install: &Install) -> Vec<String> {
        install.names().into_iter().filter(|n| n.starts_with("update/") && !n.ends_with(SELECTION_LOCK)).collect()
    }

    /// FR-27: the permit is used once.
    #[test]
    fn the_candidate_takes_its_permit_once() {
        let install = Install::new();
        assert_eq!(take(&install.0, &claim()), Err(PermitError::None));
        issue(&install.0, &permit()).unwrap();
        assert_eq!(update_files(&install), ["update/permit.json"]);
        assert_eq!(take(&install.0, &claim()), Ok(permit()));
        assert!(update_files(&install).is_empty());
        assert_eq!(take(&install.0, &claim()), Err(PermitError::None));
    }

    /// FR-49: either the candidate goes and its predecessor stays, or the
    /// other way round.
    #[test]
    fn a_candidate_that_declines_gets_no_permit_any_more() {
        let install = Install::new();
        assert_eq!(decline(&install.0, &claim()), Ok(None));
        assert!(issue(&install.0, &permit()).is_err());
        assert_eq!(take(&install.0, &claim()), Err(PermitError::None));
        // That was for this run.
        let next = Permit { run_id: "run-2".into(), ..permit() };
        issue(&install.0, &next).unwrap();
        assert_eq!(decline(&install.0, &claim()), Err(PermitError::OtherRun { permit: "run-2".into() }));
        assert_eq!(decline(&install.0, &Claim { run_id: "run-2", ..claim() }), Ok(Some(next)));
        withdraw(&install.0);
        issue(&install.0, &permit()).unwrap();
        withdraw(&install.0);
        assert!(update_files(&install).is_empty());
    }

    /// FR-49: what the predecessor leaves is for its own candidate, once.
    #[test]
    fn a_quit_is_left_for_one_run_and_taken_once() {
        let install = Install::new();
        assert!(!take_quit(&install.0, "run-1"));
        leave_quit(&install.0, "run-1").unwrap();
        assert!(!take_quit(&install.0, "run-2"));
        assert!(take_quit(&install.0, "run-1"));
        assert!(!take_quit(&install.0, "run-1"));
        leave_quit(&install.0, "run-1").unwrap();
        withdraw(&install.0);
        assert!(!take_quit(&install.0, "run-1"));
    }

    /// FR-27: another run, another process (another pid, or the same pid
    /// created at another time — a second process of the same binary),
    /// another slot, another binary: none of them gets the permit, and
    /// none of them uses it up.
    #[test]
    fn a_permit_is_for_exactly_one_candidate_process() {
        let install = Install::new();
        issue(&install.0, &permit()).unwrap();
        let others = [
            (Claim { run_id: "run-2", ..claim() }, PermitError::OtherRun { permit: "run-1".into() }),
            (Claim { process: ProcessId { pid: 4243, ..me() }, ..claim() }, PermitError::OtherCandidate),
            (Claim { process: ProcessId { created: me().created + 1, ..me() }, ..claim() }, PermitError::OtherCandidate),
            (Claim { slot: Slot::B, ..claim() }, PermitError::OtherCandidate),
            (Claim { sha256: "0000", ..claim() }, PermitError::OtherBinary),
        ];
        for (other, refused) in others {
            assert_eq!(take(&install.0, &other), Err(refused));
            assert_eq!(update_files(&install), ["update/permit.json"]);
        }
        assert_eq!(take(&install.0, &claim()), Ok(permit()));
    }

    #[test]
    fn a_permit_has_an_end() {
        let install = Install::new();
        issue(&install.0, &permit()).unwrap();
        let at_the_end = Claim { now_ms: permit().expires_at_ms, ..claim() };
        assert_eq!(take(&install.0, &at_the_end), Err(PermitError::Expired { by_ms: 0 }));
        let late = Claim { now_ms: permit().expires_at_ms + 5000, ..claim() };
        assert_eq!(take(&install.0, &late), Err(PermitError::Expired { by_ms: 5000 }));
        let in_time = Claim { now_ms: permit().expires_at_ms - 1, ..claim() };
        assert_eq!(take(&install.0, &in_time), Ok(permit()));
    }

    #[test]
    fn a_permit_that_is_not_one_is_refused() {
        let good = serde_json::to_value(permit()).unwrap();
        let mut cases: Vec<String> = vec![String::new(), "not json".into(), "{}".into(), "[]".into()];
        for field in ["format", "run_id", "candidate", "predecessor", "expires_at_ms", "expected_selection"] {
            let mut p = good.clone();
            p.as_object_mut().unwrap().remove(field);
            cases.push(p.to_string());
        }
        for (pointer, value) in [
            ("/format", serde_json::json!(2)),
            ("/expected_selection", serde_json::json!("a\na\n")),
            ("/expected_selection", serde_json::json!("a")),
            // The record already names the candidate's slot.
            ("/expected_selection", serde_json::json!("c\na\n")),
            ("/expected_selection", serde_json::json!("a\nc\n")),
            ("/candidate/pid", serde_json::json!("4242")),
        ] {
            let mut p = good.clone();
            *p.pointer_mut(pointer).unwrap() = value;
            cases.push(p.to_string());
        }
        let mut extra = good.clone();
        extra["note"] = serde_json::json!("x");
        cases.push(extra.to_string());
        for text in cases {
            let install = Install::new();
            fs::create_dir_all(install.0.join(UPDATE_DIR)).unwrap();
            fs::write(permit_path(&install.0), &text).unwrap();
            assert!(matches!(take(&install.0, &claim()), Err(PermitError::Unreadable(_))), "{text}");
        }
    }

    #[test]
    fn a_withdrawn_permit_is_gone() {
        let install = Install::new();
        issue(&install.0, &permit()).unwrap();
        withdraw(&install.0);
        withdraw(&install.0);
        assert_eq!(take(&install.0, &claim()), Err(PermitError::None));
    }

    /// FR-28: the commit is one replacement, to {confirmed = candidate,
    /// previous = what was confirmed}.
    #[test]
    fn a_commit_makes_the_candidate_confirmed_and_the_confirmed_previous() {
        let install = Install::new();
        let committed = commit(&install.0, &sel(Slot::A, Some(Slot::B)), Slot::C).unwrap();
        assert_eq!(committed.selection, sel(Slot::C, Some(Slot::A)));
        assert_eq!(selection::read(&install.0).unwrap(), sel(Slot::C, Some(Slot::A)));
        assert_eq!(fs::read(install.0.join("selection")).unwrap(), b"c\na\n");
    }

    /// AC-6: the record is not the expected one — nothing is committed.
    #[test]
    fn a_record_that_is_not_the_expected_one_is_not_replaced() {
        for found in [sel(Slot::B, Some(Slot::A)), sel(Slot::A, None), sel(Slot::B, Some(Slot::C))] {
            let install = Install::new();
            selection::write(&install.0, &found).unwrap();
            let before = fs::read(install.0.join("selection")).unwrap();
            let error = commit(&install.0, &sel(Slot::A, Some(Slot::B)), Slot::C).unwrap_err();
            assert!(matches!(&error, CommitError::Changed { expected, found: f } if expected == "a\nb\n" && *f == found.encode()), "{error}");
            assert_eq!(fs::read(install.0.join("selection")).unwrap(), before);
        }
        // A candidate slot the expected record already names is no commit.
        let install = Install::new();
        assert!(matches!(commit(&install.0, &sel(Slot::A, Some(Slot::B)), Slot::B), Err(CommitError::Changed { .. })));
        assert_eq!(fs::read(install.0.join("selection")).unwrap(), b"a\nb\n");
    }

    #[test]
    fn a_record_that_cannot_be_read_is_not_replaced() {
        let install = Install::new();
        fs::write(install.0.join("selection"), "garbage").unwrap();
        assert!(matches!(commit(&install.0, &sel(Slot::A, Some(Slot::B)), Slot::C), Err(CommitError::Read(_))));
        assert_eq!(fs::read(install.0.join("selection")).unwrap(), b"garbage");
    }

    /// Two candidates with the same expectation: one commit happens.
    #[test]
    fn of_two_commits_on_the_same_expectation_one_happens() {
        let install = Install::new();
        let expected = sel(Slot::A, None);
        selection::write(&install.0, &expected).unwrap();
        let dir = &install.0;
        let results: Vec<Result<Committed, CommitError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = [Slot::B, Slot::C].into_iter().map(|slot| scope.spawn(move || commit(dir, &sel(Slot::A, None), slot))).collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let won: Vec<&Committed> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
        assert_eq!(won.len(), 1, "{results:?}");
        assert!(results.iter().any(|r| matches!(r, Err(CommitError::Changed { .. } | CommitError::Busy))), "{results:?}");
        assert_eq!(selection::read(&install.0).unwrap(), won[0].selection);
    }

    #[test]
    fn manual_profile_rollback_requires_consent_before_swap() {
        let install = Install::new();
        let before = selection::read(&install.0).unwrap();
        let dir = &install.0;
        for answer in [false, true] {
            let result = manual_rollback(dir, &before, 3, |warning| {
                assert!(warning.contains("3 affected") && warning.contains("default shell"));
                assert!(warning.contains("assignment") && warning.contains("0") && warning.contains("omitted"));
                assert_eq!(selection::read(dir).unwrap(), before);
                answer
            }).unwrap();
            assert_eq!(result.is_some(), answer);
            assert_eq!(selection::read(dir).unwrap(), if answer { before.rolled_back().unwrap() } else { before.clone() });
        }
    }

    /// FR-42.
    #[test]
    fn a_manual_rollback_swaps_the_two_entries_once() {
        let install = Install::new();
        let back = roll_back(&install.0).unwrap().unwrap();
        assert_eq!(back.selection, sel(Slot::B, Some(Slot::A)));
        assert_eq!(fs::read(install.0.join("selection")).unwrap(), b"b\na\n");
        selection::write(&install.0, &sel(Slot::A, None)).unwrap();
        assert!(roll_back(&install.0).unwrap().is_none());
        assert_eq!(fs::read(install.0.join("selection")).unwrap(), b"a\n\n");
    }

    /// BT-007 FR-23: a commit that is taken back leaves the record as it
    /// was before — not the version gone back from as the previous one —
    /// and only if the record is still what that commit wrote.
    #[test]
    fn a_commit_that_is_taken_back_leaves_the_record_as_it_was_before() {
        let install = Install::new();
        let former = sel(Slot::A, None);
        selection::write(&install.0, &former).unwrap();
        let committed = commit(&install.0, &former, Slot::B).unwrap().selection;
        assert_eq!(committed, sel(Slot::B, Some(Slot::A)));
        assert_eq!(restore(&install.0, &committed, &former).unwrap().selection, former);
        assert_eq!(fs::read(install.0.join("selection")).unwrap(), b"a\n\n");
        // The record has moved on meanwhile: nothing is written.
        selection::write(&install.0, &sel(Slot::C, Some(Slot::B))).unwrap();
        assert!(matches!(restore(&install.0, &committed, &former), Err(CommitError::Changed { .. })));
        assert_eq!(fs::read(install.0.join("selection")).unwrap(), b"c\nb\n");
    }
}
