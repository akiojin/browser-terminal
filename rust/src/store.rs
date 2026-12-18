//! The session store on disk: `sessions.json` in the config directory, in
//! the Node server's format (`src/session-store.js`; BT-003 FR-1..FR-5).
//!
//! Reading and writing are kept apart the way the restore is (BT-003 FR-7):
//!
//! * [`read_store`] only reads. It reports what a restore would do —
//!   including that an unusable file would have to be moved aside — and
//!   changes nothing, so it is safe before the server has decided to run.
//! * [`quarantine_store`] and [`save_store`] write. They belong to the
//!   executing half and to normal service.
//!
//! A failed load must never be the moment the data is lost (Issue #61): an
//! unusable store is moved to `sessions.json.corrupt-<time>` before any
//! save can replace it, and every save keeps the generation it replaces as
//! `sessions.json.bak` for the next start to fall back to.

use crate::restore::{cap_persist_scrollback, plan_restore, PastOnDisk, RestorePlan};
use crate::split::{self, IndexFailure, OnDisk, V1Stamp};
use crate::stages;
use base64::Engine;
use serde::Serialize;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where the store lives: the config dir, next to `config.toml`.
pub fn store_path(config_dir: &Path) -> PathBuf {
    config_dir.join("sessions.json")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Where [`save_store`] keeps the previous generation of the store.
pub fn backup_path(path: &Path) -> PathBuf {
    with_suffix(path, ".bak")
}

/// One session as it is saved.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub id: String,
    pub name: String,
    pub user_name: Option<String>,
    pub subtitle: Option<String>,
    pub lock: Option<crate::session_lock::Lock>,
    pub cwd: String,
    pub created_at: String,
    pub alive: bool,
    pub scrollback: Vec<u8>,
}

/// One past session as it is saved (BT-003 FR-23, FR-28): a session whose
/// tab was closed. Snapshots share it until a lock change needs a private copy.
#[derive(Debug, Clone, PartialEq)]
pub struct PastRecord {
    pub id: String,
    pub name: String,
    pub user_name: Option<String>,
    pub subtitle: Option<String>,
    pub lock: Option<crate::session_lock::Lock>,
    pub cwd: String,
    pub created_at: String,
    /// When the session last saw input or output; `None` when this server
    /// run saw none (the open tabs' records do not carry it across a
    /// restart — they keep the Node server's fields exactly).
    pub last_active_at: Option<String>,
    pub closed_at: String,
    /// The profile its tab was opened with; none: the shell of `+`.
    pub profile: Option<String>,
    pub binding: Option<crate::profiles::runtime::Binding>,
    /// The history — empty while it is `on_disk`.
    pub scrollback: Vec<u8>,
    /// The history is in a file of the split store, and is read when the
    /// session is opened (BT-003 FR-49).
    pub on_disk: Option<PastOnDisk>,
    /// The tab was closed in this run, with a store that keeps its
    /// whole history (Issue #140): `scrollback` is what memory held of
    /// it, and this is what the store needs to make the tab's history
    /// file the past session's.
    pub closed: Option<split::Closed>,
}

impl PastRecord {
    /// How long the history is.
    pub fn bytes(&self) -> usize {
        match (&self.on_disk, &self.closed) {
            (Some(on_disk), _) => on_disk.bytes as usize,
            // (The whole history, as the store has it.)
            (None, Some(closed)) => (closed.last.start + self.scrollback.len() as u64).saturating_sub(closed.disk_from) as usize,
            (None, None) => self.scrollback.len(),
        }
    }

    /// The history as memory held it when the tab was closed, read from
    /// where it is. (Of a history that a file holds whole, this is its
    /// end: what lies in front is not read.)
    pub fn history(&self) -> io::Result<std::borrow::Cow<'_, [u8]>> {
        match &self.on_disk {
            Some(on_disk) => split::read_past_tail(&on_disk.file, on_disk.start).map(std::borrow::Cow::Owned),
            None => Ok(std::borrow::Cow::Borrowed(&self.scrollback)),
        }
    }
}

/// Field order is the file's order.
#[derive(Serialize)]
struct DiskPast<'a> {
    id: &'a str,
    name: &'a str,
    user_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subtitle: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lock: Option<&'a crate::session_lock::Lock>,
    cwd: Option<&'a str>,
    created_at: Option<&'a str>,
    last_active_at: Option<&'a str>,
    closed_at: Option<&'a str>,
    scrollback: String,
}

/// Field order is the file's order.
#[derive(Serialize)]
struct DiskSession<'a> {
    id: &'a str,
    name: &'a str,
    user_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subtitle: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lock: Option<&'a crate::session_lock::Lock>,
    cwd: Option<&'a str>,
    created_at: Option<&'a str>,
    alive: bool,
    scrollback: String,
}

#[derive(Serialize)]
struct DiskStore<'a> {
    version: u32,
    sessions: Vec<DiskSession<'a>>,
    /// An addition at format version 1: readers that do not know it skip
    /// it and still restore `sessions`. Left out while empty, so a store
    /// without past sessions is the file the Node server writes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    past_sessions: Vec<DiskPast<'a>>,
}

fn non_empty(s: &str) -> Option<&str> {
    Some(s).filter(|s| !s.is_empty())
}

/// The text of a store holding `records` (`serializeSessions`): format
/// version 1, two-space indentation, a final newline; the scrollback tail
/// as base64, cut by the scrollback algorithm, never at a byte count.
pub fn serialize_sessions(records: &[Record]) -> String {
    serialize_store(records, &[])
}

/// The text of a store holding the open tabs `records` and the past
/// sessions `past` (oldest close first).
pub fn serialize_store(records: &[Record], past: &[Arc<PastRecord>]) -> String {
    let sessions = records
        .iter()
        .map(|r| DiskSession {
            id: &r.id,
            name: &r.name,
            user_name: r.user_name.as_deref().and_then(non_empty),
            subtitle: r.subtitle.as_deref().and_then(non_empty),
            lock: r.lock.as_ref(),
            cwd: non_empty(&r.cwd),
            created_at: non_empty(&r.created_at),
            alive: r.alive,
            scrollback: base64::engine::general_purpose::STANDARD.encode(cap_persist_scrollback(r.scrollback.clone())),
        })
        .collect();
    let past_sessions = past
        .iter()
        .map(|p| DiskPast {
            id: &p.id,
            name: &p.name,
            user_name: p.user_name.as_deref().and_then(non_empty),
            subtitle: p.subtitle.as_deref().and_then(non_empty),
            lock: p.lock.as_ref(),
            cwd: non_empty(&p.cwd),
            created_at: non_empty(&p.created_at),
            last_active_at: p.last_active_at.as_deref().and_then(non_empty),
            closed_at: non_empty(&p.closed_at),
            scrollback: base64::engine::general_purpose::STANDARD.encode(cap_persist_scrollback(p.history().map(|h| h.into_owned()).unwrap_or_default())),
        })
        .collect();
    let mut text =
        serde_json::to_string_pretty(&DiskStore { version: 1, sessions, past_sessions }).expect("serialize store");
    text.push('\n');
    text
}

fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    // On disk before it replaces the store: the rename is atomic, but
    // without this a power loss right after it can leave the new name
    // pointing at data that never reached the disk.
    file.sync_all()
}

/// Make a rename in `path`'s directory durable (POSIX: the directory entry
/// is separate data). Best effort; Windows has no equivalent to call.
fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        if let Ok(dir) = fs::File::open(dir) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Atomic save: write a sibling tmp file, then rename it over the target,
/// so a crash mid-write never leaves a torn `sessions.json`. The
/// generation being replaced is first rotated to `sessions.json.bak`.
/// Rotation is best-effort — a failed backup must not block the save.
pub fn save_store(path: &Path, records: &[Record]) -> io::Result<()> {
    save_snapshot(path, records, &[])
}

/// [`save_store`], with the past sessions.
pub fn save_snapshot(path: &Path, records: &[Record], past: &[Arc<PastRecord>]) -> io::Result<()> {
    let tmp = with_suffix(path, ".tmp");
    let bak = backup_path(path);
    let (text, serialize_ms) = stages::timed(|| serialize_store(records, past));
    let (written, write_ms) = stages::timed(|| write_private(&tmp, &text));
    written?;
    let (swapped, swap_ms) = stages::timed(|| {
        if path.exists() {
            let _ = fs::rename(path, &bak);
        }
        if let Err(e) = fs::rename(&tmp, path) {
            // The swap failed after the original was rotated away: put the
            // backup back so the store is not lost with this save.
            if !path.exists() && bak.exists() {
                let _ = fs::rename(&bak, path);
            }
            return Err(e);
        }
        sync_parent_dir(path);
        Ok(())
    });
    swapped?;
    if let (Some(serialize_ms), Some(write_ms), Some(swap_ms)) = (serialize_ms, write_ms, swap_ms) {
        stages::line(
            "bt-save",
            crate::stage_fields![
                ("store_bytes", text.len()),
                ("sessions", records.len()),
                ("past_sessions", past.len()),
                ("kept_bytes", records.iter().map(|r| r.scrollback.len()).sum::<usize>() + past.iter().map(|p| p.bytes()).sum::<usize>()),
                ("serialize_ms", serialize_ms),
                ("write_ms", write_ms),
                ("swap_ms", swap_ms),
            ],
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FailureKind {
    /// The file is not there.
    Missing,
    /// The file is there and could not be read.
    Read,
    /// The file was read and is not session data.
    Parse,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureKind::Missing => "missing",
            FailureKind::Read => "read",
            FailureKind::Parse => "parse",
        }
    }
}

/// Why a store file could not be loaded. "Missing", "unreadable" and
/// "corrupt" are kept apart: a caller that cannot tell them apart starts
/// empty and lets the first save overwrite whatever was there.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadFailure {
    pub kind: FailureKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Source {
    Main,
    Backup,
    None,
}

/// Which of the store's two layouts a plan was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// `sessions.json`: format 1, one file.
    One,
    /// The index and the history files ([`crate::split`]).
    Split,
}

/// What the store holds, and what a restore from it involves. Produced by
/// [`read_store`] without changing anything on disk.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreReading {
    /// The store file this was read for (`sessions.json`).
    pub path: PathBuf,
    /// The sessions to recreate (empty when nothing usable exists).
    pub plan: RestorePlan,
    pub source: Source,
    /// The load error of the file that was tried first, if it had one.
    pub failure: Option<LoadFailure>,
    /// A file exists but is unusable (`unusable`): executing the restore
    /// must first move it aside ([`quarantine_store`]).
    pub needs_quarantine: bool,
    /// The layout the plan was read from.
    pub layout: Layout,
    /// The file the plan was read from.
    pub read_from: PathBuf,
    /// Audit spelling only. Copies and migration always use `read_from`.
    pub(crate) display_from: Option<PathBuf>,
    /// The file `failure` is about.
    pub unusable: PathBuf,
    /// Where each session of the plan is on disk, in the plan's order
    /// (the split layout; empty otherwise: everything is to be written).
    pub on_disk: Vec<OnDisk>,
    /// What `sessions.json` looked like when what the plan holds was read
    /// from it — just now (`layout` is [`Layout::One`]) or when the index
    /// was first written.
    pub one: Option<V1Stamp>,
    /// There is an index, and it is not what the plan was read from: a
    /// `sessions.json` written after it is the newer store, or the index
    /// is unusable. It and its histories are set aside before the plan's
    /// sessions are written in their place.
    pub split_set_aside: bool,
    /// The plan's sessions are in the order of the tabs (BT-003 FR-62).
    /// Not so for a store written before tabs could be moved: its
    /// sessions are listed as such a version listed them, by `created_at`.
    pub tab_order: bool,
    /// The groups of tabs the store names (none in format 1).
    pub groups: Vec<crate::tabs::Group>,
    /// The profile each session was opened with, by its id (none in format 1).
    pub profiles: std::collections::HashMap<String, String>,
    pub bindings: std::collections::HashMap<String, crate::profiles::runtime::Binding>,
    /// The open sessions whose tab is pinned or has a colour of its own
    /// (BT-003 FR-79), by the session's id: (pinned, colour).
    pub tab_marks: std::collections::HashMap<String, (bool, Option<String>)>,
    /// The open sessions nothing was typed into yet (BT-003 FR-82).
    pub untouched: std::collections::HashSet<String>,
    /// History files the index names that could not be used.
    pub problems: Vec<String>,
}

fn load_detailed(path: &Path) -> Result<(RestorePlan, Option<V1Stamp>), LoadFailure> {
    let bytes = stages::startup_timed("store_read", || fs::read(path)).map_err(|e| LoadFailure {
        kind: if e.kind() == io::ErrorKind::NotFound { FailureKind::Missing } else { FailureKind::Read },
        message: e.to_string(),
    })?;
    stages::startup("store_bytes", bytes.len());
    // Like Node's readFileSync(…, 'utf8'): invalid UTF-8 does not fail the
    // read; whether the result is session data is the parser's call.
    let text = stages::startup_timed("store_utf8", || String::from_utf8_lossy(&bytes));
    let plan = plan_restore(&text).ok_or_else(|| LoadFailure {
        kind: FailureKind::Parse,
        message: "not valid session data (corrupt JSON or unexpected shape)".to_string(),
    })?;
    // What the file looked like: a later start tells by it whether a
    // version that only knows this format has written it since.
    let stamp = stages::startup_timed("store_stamp", || fs::metadata(path).ok().map(|meta| V1Stamp::of(&bytes, &meta)));
    Ok((plan, stamp))
}

/// The startup load, reading only (`loadStoreRecovered`, minus its rename).
/// When the main file cannot be used the previous generation in
/// `sessions.json.bak` is the plan — a crash between a save's rotation
/// steps can leave only the `.bak` behind, so a missing main file tries it
/// too.
///
/// The split layout comes first ([`crate::split`]): its index, or the
/// index's previous generation. `sessions.json` is the plan when there is
/// no index yet, when it was written after the index was (a version that
/// only knows format 1 ran since: it is the newer store), and when no
/// index can be used.
pub fn read_store(path: &Path) -> StoreReading {
    let index = split::index_path(path);
    let history = split::history_dir(path);
    let from_split = |read: split::SplitReading, source, failure: Option<LoadFailure>| StoreReading {
        path: path.to_path_buf(),
        plan: read.plan,
        source,
        needs_quarantine: failure.is_some(),
        failure,
        layout: Layout::Split,
        display_from: None,
        read_from: if source == Source::Backup { split::index_backup_path(path) } else { index.clone() },
        unusable: index.clone(),
        on_disk: read.on_disk,
        one: read.migrated_from,
        split_set_aside: false,
        tab_order: read.tab_order,
        groups: read.groups,
        bindings: read.bindings,
        profiles: read.profiles,
        tab_marks: read.tab_marks,
        untouched: read.untouched,
        problems: read.problems,
    };
    let index_failure = |failure: IndexFailure| match failure {
        IndexFailure::Read(message) => LoadFailure { kind: FailureKind::Read, message },
        IndexFailure::Parse(message) => LoadFailure { kind: FailureKind::Parse, message: format!("not a session index ({message})") },
    };
    // `sessions.json` was written since the index took over from it.
    let one_is_newer = |read: &split::SplitReading| match &read.migrated_from {
        Some(stamp) => path.is_file() && !stamp.still_holds(path),
        None => path.is_file(),
    };
    let split = match stages::startup_timed("store_split_read", || split::read_split(&index, &history)) {
        Ok(Some(read)) => Some((read, Source::Main, None)),
        // (A crash between a save's two renames leaves only the `.bak`.)
        Ok(None) => split::read_split(&split::index_backup_path(path), &history).ok().flatten().map(|read| (read, Source::Backup, None)),
        Err(failure) => match split::read_split(&split::index_backup_path(path), &history) {
            Ok(Some(read)) => Some((read, Source::Backup, Some(index_failure(failure)))),
            _ => {
                // No index can be used. What `sessions.json` holds is
                // older, and it is what there is.
                let mut reading = read_one(path);
                if reading.failure.as_ref().is_none_or(|f| f.kind == FailureKind::Missing) {
                    reading.failure = Some(index_failure(failure));
                    reading.unusable = index.clone();
                    reading.needs_quarantine = true;
                }
                reading.split_set_aside = true;
                return reading;
            }
        },
    };
    match split {
        Some((read, source, failure)) => {
            if one_is_newer(&read) {
                let mut reading = read_one(path);
                if reading.source != Source::None {
                    reading.split_set_aside = true;
                    return reading;
                }
                // Written since, and not usable — nor its backup: the
                // index is what there is, and the file is moved aside.
                let mut kept = from_split(read, source, failure);
                (kept.failure, kept.needs_quarantine, kept.unusable) = (reading.failure, reading.needs_quarantine, reading.unusable);
                return kept;
            }
            from_split(read, source, failure)
        }
        None => read_one(path),
    }
}

/// [`read_store`], of `sessions.json` (format 1) alone.
fn read_one(path: &Path) -> StoreReading {
    let reading = |plan, source, failure, needs_quarantine, one| StoreReading {
        path: path.to_path_buf(),
        plan,
        source,
        failure,
        needs_quarantine,
        layout: Layout::One,
        display_from: None,
        read_from: if source == Source::Backup { backup_path(path) } else { path.to_path_buf() },
        unusable: path.to_path_buf(),
        on_disk: Vec::new(),
        one,
        split_set_aside: false,
        // (A store of format 1 does not say the order of the tabs.)
        tab_order: false,
        groups: Vec::new(),
        bindings: Default::default(),
        profiles: Default::default(),
        tab_marks: Default::default(),
        untouched: Default::default(),
        problems: Vec::new(),
    };
    match load_detailed(path) {
        Ok((plan, stamp)) => reading(plan, Source::Main, None, false, stamp),
        Err(failure) => {
            let needs_quarantine = failure.kind != FailureKind::Missing;
            match load_detailed(&backup_path(path)) {
                // (The stamp is of the file a version of format 1 would
                // start from: there is none that it could read.)
                Ok((plan, _)) => reading(plan, Source::Backup, Some(failure), needs_quarantine, None),
                Err(_) => reading(RestorePlan::default(), Source::None, Some(failure), needs_quarantine, None),
            }
        }
    }
}

/// Move an unusable store file aside, to a timestamped sibling, so no
/// later save can overwrite it. Returns where it went, or `None` when the
/// bytes could not be preserved.
///
/// A file that cannot be moved (another process holds it open without
/// sharing deletes) is copied instead: the next save rotates what is left
/// at `path` over `sessions.json.bak`, and the save after that drops it,
/// so the copy is then the only place the original bytes survive.
pub fn quarantine_store(path: &Path, now: chrono::DateTime<chrono::Utc>) -> Option<PathBuf> {
    // The Node server's stamp: toISOString() with ':' and '.' as '-'.
    let dest = with_suffix(path, &format!(".corrupt-{}", now.format("%Y-%m-%dT%H-%M-%S-%3fZ")));
    if fs::rename(path, &dest).is_ok() {
        return Some(dest);
    }
    match fs::copy(path, &dest) {
        Ok(_) => Some(dest),
        Err(_) => {
            // A half-written copy is not a preserved original.
            let _ = fs::remove_file(&dest);
            None
        }
    }
}

/// A line of the restore's outcome, for the console and the audit log.
#[derive(Debug, Clone, PartialEq)]
pub struct OutcomeLine {
    /// Goes to stderr (a problem) rather than stdout.
    pub problem: bool,
    pub text: String,
}

/// The line reporting a main file that could not be loaded, if there is
/// one to report (a missing file is not a problem). `quarantined_to` is
/// what [`quarantine_store`] answered.
pub fn load_failure_line(reading: &StoreReading, quarantined_to: Option<&Path>) -> Option<OutcomeLine> {
    let failure = reading.failure.as_ref().filter(|f| f.kind != FailureKind::Missing)?;
    let file = reading.unusable.file_name().map_or_else(|| "sessions.json".into(), |name| name.to_string_lossy().into_owned());
    let reason = format!("session persistence: could not load {file} ({}: {})", failure.kind.as_str(), failure.message);
    let text = match quarantined_to.and_then(Path::file_name) {
        Some(name) => format!("{reason}; original preserved at {}", name.to_string_lossy()),
        None => format!("{reason}; WARNING: the original file could not be preserved"),
    };
    Some(OutcomeLine { problem: true, text })
}

/// The line reporting that an unusable store could be neither moved aside
/// nor copied, and what that means for this run.
pub fn saves_off_line() -> OutcomeLine {
    OutcomeLine {
        problem: true,
        text: "session persistence: saving is OFF for this run: a save would replace the sessions.json that could \
               not be preserved (and then its backup); sessions changed in this run are not saved"
            .to_string(),
    }
}

/// The line reporting the past sessions a start kept, when there are any.
/// (The Node server knows no past sessions and has no such line; with
/// none, the audit log of a start reads exactly as the Node server's.)
pub fn past_kept_line(kept: usize) -> Option<OutcomeLine> {
    (kept > 0).then(|| OutcomeLine { problem: false, text: format!("session persistence: kept {kept} past session(s)") })
}

/// Preserve the configured directory in the restore outcome (X06).
/// The file selected by the reader may be the index or the legacy store.
pub fn read_for_restore(path: &Path, display_dir: &Path) -> StoreReading {
    let mut reading = read_store(path);
    reading.display_from = reading.read_from.file_name().map(|name| display_dir.join(name));
    reading
}

/// The line reporting how many sessions were restored, and from where.
/// `planned`: how many the plan held (the plan itself may have been taken
/// out of `reading` by then).
pub fn restored_line(reading: &StoreReading, planned: usize, restored: usize) -> OutcomeLine {
    let backup = reading.read_from.file_name().map_or_else(|| "sessions.json.bak".into(), |name| name.to_string_lossy().into_owned());
    let text = if planned == 0 {
        if reading.failure.as_ref().is_some_and(|f| f.kind == FailureKind::Missing) {
            "session persistence: no saved sessions to restore".to_string()
        } else if reading.source == Source::Backup {
            format!("session persistence: restored 0 session(s) from {backup}")
        } else {
            "session persistence: restored 0 session(s)".to_string()
        }
    } else if reading.source == Source::Backup {
        format!("session persistence: restored {restored} session(s) from {backup}")
    } else {
        format!("session persistence: restored {restored} session(s) from {}", reading.display_from.as_ref().unwrap_or(&reading.read_from).display())
    };
    OutcomeLine { problem: false, text }
}

/// The lines reporting history files that could not be used.
pub fn history_problem_lines(reading: &StoreReading) -> Vec<OutcomeLine> {
    reading
        .problems
        .iter()
        .map(|problem| OutcomeLine { problem: true, text: format!("session persistence: a history could not be read and is empty ({problem})") })
        .collect()
}

/// The line reporting that format 1 was read into the split layout.
/// Where the index is kept as it was before every tab was in a group
/// (Issue #258; BT-003 FR-85).
pub fn before_default_group_path(path: &Path) -> PathBuf {
    with_suffix(&split::index_path(path), ".before-default-group")
}

/// A store that was written before every tab was in a group (its index
/// names no default group) is read as one in which the tabs of no group are
/// the default group's — and the next save writes it so. The index it was
/// read from is copied first, once, so that what the tabs were like can be
/// had back (BT-003 FR-85). `None`: there was nothing to keep.
pub fn keep_before_default_group(reading: &StoreReading) -> Option<OutcomeLine> {
    if reading.layout != Layout::Split || reading.source == Source::None || reading.groups.iter().any(|g| g.id == crate::tabs::DEFAULT_GROUP) {
        return None;
    }
    let to = before_default_group_path(&reading.path);
    if to.exists() {
        return None; // (kept once: the first one is the one from before)
    }
    let name = to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // Written beside it and given its name when all of it is there: a copy
    // that broke off half-way is not taken for the index as it was.
    let tmp = to.with_file_name(format!("{name}.tmp"));
    let copied = fs::copy(&reading.read_from, &tmp).and_then(|_| fs::rename(&tmp, &to));
    if copied.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Some(match copied {
        Ok(_) => OutcomeLine {
            problem: false,
            text: format!("session persistence: every tab is in a group from now on (the ones that were in none are in the default group); the index as it was is kept as {name}"),
        },
        Err(e) => OutcomeLine {
            problem: true,
            text: format!("session persistence: the index as it was before every tab was put into a group could not be kept as {name}: {e}"),
        },
    })
}

pub fn migrated_line(reading: &StoreReading) -> Option<OutcomeLine> {
    (reading.layout == Layout::One && reading.source != Source::None).then(|| OutcomeLine {
        problem: false,
        text: "session persistence: sessions.json (format 1) was read; the sessions are kept in sessions.index.json and history/ from now on, and sessions.json stays as it is".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(reading: &StoreReading, restored: usize) -> OutcomeLine {
        restored_line(reading, reading.plan.sessions.len(), restored)
    }
    use crate::restore::PERSIST_SCROLLBACK_BYTES;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("bt-store-test-{}", uuid::Uuid::new_v4().simple()));
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn store(&self) -> PathBuf {
            store_path(&self.0)
        }
        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> =
                fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn record(id: &str, name: &str, scrollback: &[u8]) -> Record {
        Record {
            id: id.into(),
            name: name.into(),
            user_name: None,
            subtitle: None,
            lock: None,
            cwd: "C:\\work".into(),
            created_at: "2026-12-04T10:00:00.000+09:00".into(),
            alive: true,
            scrollback: scrollback.to_vec(),
        }
    }

    #[test]
    fn the_file_is_written_as_the_node_server_writes_it() {
        let mut named = record("abc12345", "shell-3", "PS> 日本語\r\n".as_bytes());
        named.user_name = Some("build".into());
        let mut exited = record("def67890", "shell-4", b"");
        exited.alive = false;
        exited.cwd = String::new();
        // JSON.stringify({ version: 1, sessions }, null, 2) + '\n'
        assert_eq!(
            serialize_sessions(&[named, exited]),
            "{\n  \"version\": 1,\n  \"sessions\": [\n    {\n      \"id\": \"abc12345\",\n      \"name\": \"shell-3\",\n      \
             \"user_name\": \"build\",\n      \"cwd\": \"C:\\\\work\",\n      \
             \"created_at\": \"2026-12-04T10:00:00.000+09:00\",\n      \"alive\": true,\n      \
             \"scrollback\": \"UFM+IOaXpeacrOiqng0K\"\n    },\n    {\n      \"id\": \"def67890\",\n      \
             \"name\": \"shell-4\",\n      \"user_name\": null,\n      \"cwd\": null,\n      \
             \"created_at\": \"2026-12-04T10:00:00.000+09:00\",\n      \"alive\": false,\n      \
             \"scrollback\": \"\"\n    }\n  ]\n}\n"
        );
        assert_eq!(serialize_sessions(&[]), "{\n  \"version\": 1,\n  \"sessions\": []\n}\n");
    }

    fn past(id: &str, name: &str, scrollback: &[u8]) -> Arc<PastRecord> {
        Arc::new(PastRecord { binding: None, profile: None,
            id: id.into(),
            name: name.into(),
            user_name: None,
            subtitle: None,
            lock: None,
            cwd: "C:\\work".into(),
            created_at: "2026-12-04T10:00:00.000+09:00".into(),
            last_active_at: Some("2026-12-04T11:00:00.000+09:00".into()),
            closed_at: "2026-12-04T12:00:00.000+09:00".into(),
            scrollback: scrollback.to_vec(),
            on_disk: None,
            closed: None,
        })
    }

    #[test]
    fn past_sessions_are_an_addition_after_the_open_tabs() {
        let mut unknown = (*past("def67890", "shell-4", b"")).clone();
        unknown.last_active_at = None;
        unknown.user_name = Some("build".into());
        let text = serialize_store(&[record("abc12345", "shell-3", b"x")], &[past("0a0a0a0a", "shell-1", b"bye\r\n"), Arc::new(unknown)]);
        // The open tabs are written exactly as without past sessions; the
        // addition follows them.
        let plain = serialize_sessions(&[record("abc12345", "shell-3", b"x")]);
        let head = plain.strip_suffix("\n}\n").unwrap();
        assert_eq!(
            text,
            format!(
                "{head},\n  \"past_sessions\": [\n    {{\n      \"id\": \"0a0a0a0a\",\n      \"name\": \"shell-1\",\n      \
                 \"user_name\": null,\n      \"cwd\": \"C:\\\\work\",\n      \
                 \"created_at\": \"2026-12-04T10:00:00.000+09:00\",\n      \
                 \"last_active_at\": \"2026-12-04T11:00:00.000+09:00\",\n      \
                 \"closed_at\": \"2026-12-04T12:00:00.000+09:00\",\n      \"scrollback\": \"YnllDQo=\"\n    }},\n    {{\n      \
                 \"id\": \"def67890\",\n      \"name\": \"shell-4\",\n      \"user_name\": \"build\",\n      \
                 \"cwd\": \"C:\\\\work\",\n      \"created_at\": \"2026-12-04T10:00:00.000+09:00\",\n      \
                 \"last_active_at\": null,\n      \"closed_at\": \"2026-12-04T12:00:00.000+09:00\",\n      \
                 \"scrollback\": \"\"\n    }}\n  ]\n}}\n"
            )
        );
        // No past sessions: no key — the Node server's file, byte for byte.
        assert_eq!(serialize_store(&[], &[]), "{\n  \"version\": 1,\n  \"sessions\": []\n}\n");
    }

    #[test]
    fn saved_past_sessions_read_back_and_an_older_reader_still_gets_the_open_tabs() {
        let dir = TempDir::new();
        let mut kept = past("0a0a0a0a", "shell-1", "PS> 日本語\r\n".as_bytes());
        Arc::get_mut(&mut kept).unwrap().subtitle = Some("Review".into());
        save_snapshot(&dir.store(), &[record("abc12345", "shell-3", b"x")], &[kept.clone()]).unwrap();
        let plan = read_store(&dir.store()).plan;
        assert_eq!(plan.sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["abc12345"]);
        assert_eq!(plan.past.len(), 1);
        let p = &plan.past[0];
        assert_eq!((p.id.as_str(), p.name.as_str(), p.scrollback.as_slice()), ("0a0a0a0a", "shell-1", kept.scrollback.as_slice()));
        assert_eq!(p.closed_at.as_deref(), Some(kept.closed_at.as_str()));
        assert_eq!(p.last_active_at, kept.last_active_at);
        assert_eq!(p.subtitle, kept.subtitle);

        // What a reader of the slice-2 format does with this file: it takes
        // the object's `sessions` array and nothing else. That array is a
        // complete, ordinary list of the open tabs.
        let raw: serde_json::Value = serde_json::from_str(&fs::read_to_string(dir.store()).unwrap()).unwrap();
        assert_eq!(raw["version"], 1);
        let old_view = serde_json::json!({ "version": raw["version"], "sessions": raw["sessions"] });
        let old_plan = plan_restore(&old_view.to_string()).unwrap();
        assert_eq!(old_plan.sessions, plan.sessions);
        assert!(old_plan.past.is_empty());
    }

    #[test]
    fn what_is_saved_reads_back() {
        let dir = TempDir::new();
        let mut a = record("abc12345", "shell-3", "PS> 日本語\r\n".as_bytes());
        a.user_name = Some("build".into());
        a.subtitle = Some("日本語".into());
        let mut b = record("def67890", "shell-4", b"bye\r\n");
        b.alive = false;
        save_store(&dir.store(), &[a.clone(), b.clone()]).unwrap();
        let reading = read_store(&dir.store());
        assert_eq!((reading.source, reading.failure.clone(), reading.needs_quarantine), (Source::Main, None, false));
        let got = &reading.plan.sessions;
        assert_eq!(got.len(), 2);
        for (stored, saved) in got.iter().zip([&a, &b]) {
            assert_eq!(stored.id, saved.id);
            assert_eq!(stored.name, saved.name);
            assert_eq!(stored.user_name, saved.user_name);
            assert_eq!(stored.subtitle, saved.subtitle);
            assert_eq!(stored.cwd.as_deref(), Some(saved.cwd.as_str()));
            assert_eq!(stored.created_at.as_deref(), Some(saved.created_at.as_str()));
            assert_eq!(stored.alive, saved.alive);
            assert_eq!(stored.scrollback, saved.scrollback);
        }
    }

    #[test]
    fn the_saved_scrollback_is_cut_by_the_scrollback_algorithm() {
        let mut bytes = vec![b'x'; PERSIST_SCROLLBACK_BYTES + 10];
        // A CSI across the plain cut point: the cut must skip past it.
        bytes[8..14].copy_from_slice(b"\x1b[31mZ");
        let dir = TempDir::new();
        save_store(&dir.store(), &[record("i", "n", &bytes)]).unwrap();
        let saved = &read_store(&dir.store()).plan.sessions[0].scrollback;
        assert_eq!(saved.len(), PERSIST_SCROLLBACK_BYTES - 3);
        assert_eq!(saved[0], b'Z');
    }

    #[test]
    fn a_save_keeps_the_previous_generation_and_leaves_no_tmp() {
        let dir = TempDir::new();
        save_store(&dir.store(), &[record("one", "shell-1", b"1")]).unwrap();
        assert_eq!(dir.names(), ["sessions.json"]);
        let first = fs::read(dir.store()).unwrap();
        save_store(&dir.store(), &[record("two", "shell-2", b"2")]).unwrap();
        assert_eq!(dir.names(), ["sessions.json", "sessions.json.bak"]);
        assert_eq!(fs::read(backup_path(&dir.store())).unwrap(), first);
        assert_eq!(read_store(&dir.store()).plan.sessions[0].id, "two");
        // A third save rotates again: the backup is always one behind.
        save_store(&dir.store(), &[]).unwrap();
        assert_eq!(read_store(&backup_path(&dir.store())).plan.sessions[0].id, "two");
    }

    #[test]
    fn a_missing_store_is_not_a_problem() {
        let dir = TempDir::new();
        let reading = read_store(&dir.store());
        assert_eq!(reading.source, Source::None);
        assert_eq!(reading.failure.as_ref().unwrap().kind, FailureKind::Missing);
        assert!(!reading.needs_quarantine);
        assert!(reading.plan.sessions.is_empty());
        assert_eq!(load_failure_line(&reading, None), None);
        assert_eq!(line(&reading, 0).text, "session persistence: no saved sessions to restore");
        assert!(dir.names().is_empty(), "reading creates nothing");
    }

    #[test]
    fn a_missing_main_file_falls_back_to_the_backup() {
        let dir = TempDir::new();
        save_store(&backup_path(&dir.store()), &[record("old", "shell-1", b"x")]).unwrap();
        let reading = read_store(&dir.store());
        assert_eq!((reading.source, reading.needs_quarantine), (Source::Backup, false));
        assert_eq!(reading.plan.sessions[0].id, "old");
        assert_eq!(line(&reading, 1).text, "session persistence: restored 1 session(s) from sessions.json.bak");
    }

    #[test]
    fn reading_a_corrupt_store_changes_nothing_on_disk() {
        let dir = TempDir::new();
        fs::write(dir.store(), b"{ this is not json").unwrap();
        save_store(&backup_path(&dir.store()), &[record("old", "shell-1", b"x")]).unwrap();
        let before = dir.names();
        let reading = read_store(&dir.store());
        // The plan says the file has to be moved aside; nothing moved yet.
        assert!(reading.needs_quarantine);
        assert_eq!(dir.names(), before);
        assert_eq!(fs::read(dir.store()).unwrap(), b"{ this is not json");
        assert_eq!(reading.source, Source::Backup);
        assert_eq!(reading.plan.sessions[0].id, "old");
        let failure = reading.failure.as_ref().unwrap();
        assert_eq!(failure.kind, FailureKind::Parse);
        assert_eq!(failure.message, "not valid session data (corrupt JSON or unexpected shape)");
    }

    #[test]
    fn quarantine_moves_the_file_aside_with_the_node_stamp() {
        use chrono::TimeZone;
        let dir = TempDir::new();
        fs::write(dir.store(), b"garbage").unwrap();
        let now = chrono::Utc.with_ymd_and_hms(2026, 12, 5, 1, 2, 3).unwrap() + chrono::Duration::milliseconds(45);
        let dest = quarantine_store(&dir.store(), now).unwrap();
        assert_eq!(dest.file_name().unwrap().to_string_lossy(), "sessions.json.corrupt-2026-12-05T01-02-03-045Z");
        assert_eq!(fs::read(&dest).unwrap(), b"garbage");
        assert!(!dir.store().exists());
        // Nothing to move: no destination.
        assert_eq!(quarantine_store(&dir.store(), now), None);
    }

    #[test]
    fn the_outcome_lines_are_the_node_servers() {
        let dir = TempDir::new();
        fs::write(dir.store(), b"[]").unwrap();
        let reading = read_store(&dir.store());
        let dest = dir.0.join("sessions.json.corrupt-2026-12-05T01-02-03-045Z");
        assert_eq!(
            load_failure_line(&reading, Some(&dest)).unwrap(),
            OutcomeLine {
                problem: true,
                text: "session persistence: could not load sessions.json (parse: not valid session data (corrupt JSON \
                       or unexpected shape)); original preserved at sessions.json.corrupt-2026-12-05T01-02-03-045Z"
                    .into()
            }
        );
        assert!(load_failure_line(&reading, None)
            .unwrap()
            .text
            .ends_with("; WARNING: the original file could not be preserved"));
        // Corrupt main file, no backup: nothing restored, from nowhere.
        assert_eq!(line(&reading, 0).text, "session persistence: restored 0 session(s)");

        // An empty backup behind a corrupt main file.
        save_store(&backup_path(&dir.store()), &[]).unwrap();
        assert_eq!(
            line(&read_store(&dir.store()), 0).text,
            "session persistence: restored 0 session(s) from sessions.json.bak"
        );

        // A healthy store names the file it came from.
        save_store(&dir.store(), &[record("a", "shell-1", b"x"), record("b", "shell-2", b"y")]).unwrap();
        assert_eq!(
            line(&read_store(&dir.store()), 2).text,
            format!("session persistence: restored 2 session(s) from {}", dir.store().display())
        );
    }

    #[test]
    fn a_store_that_cannot_be_read_is_a_read_failure() {
        // A directory where the file should be: it exists and is unreadable.
        let dir = TempDir::new();
        fs::create_dir(dir.store()).unwrap();
        let reading = read_store(&dir.store());
        assert_eq!(reading.failure.as_ref().unwrap().kind, FailureKind::Read);
        assert!(reading.needs_quarantine);
    }
}
