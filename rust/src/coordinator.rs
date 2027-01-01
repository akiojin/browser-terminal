//! The coordinator: a single-owner actor that owns all session state.
//!
//! HTTP and WebSocket handlers never touch a session. They send a
//! [`Command`] and, where they need an answer, wait for the reply. PTY
//! reader threads report through the same queue. The actor handles one
//! command at a time, so every state change is serial, and the order of
//! what a client receives is decided in exactly one place:
//!
//! * an attach queues `hello`, then the replay as ONE binary message, then
//!   (first attach of a restored session only) `replay_end`, and registers
//!   the client for live output — all inside one command. No output can
//!   slip between the replay snapshot and the registration, and nothing can
//!   be delivered twice (BT-006 FR-6, BT-009 FR-4).
//! * creating a session and attaching to it is one command too, so the
//!   first attach of a fresh session carries no replay, as with the Node
//!   server.
//!
//! The state machine itself is [`Core`], a plain synchronous struct, so its
//! behaviour is unit-tested without a runtime or a real PTY.
//!
//! Multiple sessions: supported. Sessions are a keyed collection and every
//! command names its session; nothing here assumes there is only one.

use crate::audit::{AuditLog, LineAudit};
use crate::disk::DiskQueue;
use crate::guard::{FinalSave, Guard, Proceed, State as GuardState, Ticket, TicketSession, Token};
use crate::commands::CommandView;
use crate::image::{Image, Images};
use crate::readers::Readers;
use crate::supervisor::output::CLOSED;
use crate::pty::{Profile, PtyBackend, PtyEvent, PtyOp, PtyWorker, ShellCommand, SpawnSpec};
use crate::supervisor::{replay::{Loss, Point}, shutdown::Save};
use crate::restore::{
    cap_persist_scrollback, no_shell_suffix, past_expired, reopen_suffix, restore_suffix, sanitize_user_name, RestorePlan, StoredPast,
    StoredSession, PAST_RETENTION_DAYS, PERSIST_SCROLLBACK_BYTES,
};
use crate::scrollback::History;
use crate::stages;
use crate::split::{self, OnDisk, OpenSave, Snapshot};
use crate::store::{self, PastRecord, StoreReading};
use crate::tabs::{self, Group, Layout};
use crate::transcript::{strip_ansi, Transcript, TranscriptView};
use serde::Serialize;
use crate::session_lock::{Action, Close, Denied, Lock, Outcome};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use crate::profiles::{Catalog, runtime::{self, Binding, Choice, Launch}};
use serde_json::Value as Json;
pub mod group_close;
mod profile_actions;
mod restart;
mod recovery;
mod created;
pub(crate) mod follow;
mod kept;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};

/// Appended to the stream when the shell exits.
pub const EXIT_NOTE: &[u8] = b"\r\n\x1b[33m[process exited]\x1b[0m\r\n";

/// Sent to a session's clients when the server closes it at shutdown.
pub const SERVER_STOPPED_NOTE: &[u8] = b"\r\n\x1b[33m[session closed: server stopped]\x1b[0m\r\n";

/// Sent to every attached page when an update handover begins (the guard
/// turned to Quiescing), and again right before the old host closes the
/// connection (BT-002 FR-32). A page that does not know it ignores it.
pub const UPDATING_MSG: &str = r#"{"type":"updating"}"#;

/// Sent to every attached page when a tab was moved (BT-003 FR-61): the
/// page asks for the list again, and its tabs follow.
pub const TABS_MOVED_MSG: &str = r#"{"type":"tabs_moved"}"#;
/// How the refusal of a profile the config does not have begins: the
/// asker made the mistake, not the server (`POST /api/sessions`: 400).
pub const NO_SUCH_PROFILE: &str = "no such profile: ";
/// … named a group that is not there (Issue #258).
pub const NO_SUCH_GROUP: &str = "no such group: ";
/// How the refusal of a new session begins when it was asked to start
/// where a session is that is not there (BT-003 FR-73).
pub const NO_SUCH_SESSION: &str = "no such session: ";
/// Sent to every attached page when a tab nobody is looking at got its
/// mark — output, a bell — or lost it by being shown (BT-003 FR-68): the
/// page asks for the list again.
pub const TAB_MARKS_MSG: &str = r#"{"type":"tab_marks"}"#;

/// The handover did not happen after all: service is back.
pub const RESUMED_MSG: &str = r#"{"type":"resumed"}"#;
/// To the pages of a tab whose hello said that its shell outlives the server:
/// the tab gets another one, now or (after a quit) with the next server. They
/// go back to it by themselves, though it is not the one they know (BT-009
/// FR-50).
pub const RENEWED_MSG: &str = r#"{"type":"renewed"}"#;

/// The environment variable a session's shell is started with: the
/// session's id.
pub const SESSION_ID_ENV: &str = "BROWSER_TERMINAL_SESSION";

/// The refusal of a creation or a reopen while a handover is under way.
pub const UPDATING_REFUSAL: &str = "the server is updating";

/// Output and cwd changes are saved at most this long after they happen
/// (structural changes — create, rename, kill, close, exit — are saved at
/// once).
pub const PERSIST_DELAY: Duration = Duration::from_secs(1);
/// How long a quit waits for output that the holders have and the tabs do not:
/// right after a start or a restart, or in an update. (Windows leaves about
/// 5 s for all of it where a window is closed or a person signs out.)
const CATCHES_UP: Duration = Duration::from_secs(1);

/// The session store, as the coordinator uses it: where it is, and the
/// thread that writes it (the split layout: [`crate::split`]).
#[derive(Debug, Clone)]
pub struct StoreTarget {
    pub path: PathBuf,
    pub disk: DiskQueue,
    /// The snapshot waiting to be written, if any. A newer snapshot takes
    /// one the disk thread has not got to yet into itself, so a slow disk
    /// holds back at most one — they do not pile up. With the number of
    /// the write that is queued for it: another one leaves it alone.
    pending: Arc<Mutex<Option<(u64, Snapshot)>>>,
    /// The number the next write is queued under.
    next_write: Arc<AtomicU64>,
    /// What is on disk: the disk thread's.
    writer: Arc<Mutex<split::Writer>>,
    /// Counted up when what a save brought did not fit what is on disk:
    /// the next save brings every history whole.
    resync: Arc<AtomicU64>,
    /// Whether histories are kept whole, as the last save found the
    /// disk ([`split::Valve`]).
    valve: Arc<split::Valve>,
    /// PTYs to let go with the next save that is written: the disk
    /// thread's.
    over: Arc<Mutex<Vec<split::Link>>>,
    /// Whether the last save put all of it on disk.
    whole: Arc<AtomicBool>,
    /// What could not be written of the tabs whose PTY a holder keeps.
    unwritten: Arc<Mutex<split::Unwritten>>,
    /// How many bytes had to be given up, by the tabs' ids: to be said.
    lost: Arc<Mutex<Vec<(String, u64)>>>,
    /// The terminals end with this process: no save waits for their state.
    quits: Arc<AtomicBool>,
}

/// What a save has on disk.
struct Wrote {
    all: bool,
    index: bool,
    /// Whose history is not there.
    left_out: HashSet<String>,
}

impl StoreTarget {
    pub fn new(path: PathBuf, disk: DiskQueue) -> Self {
        Self::with_free_space(path, disk, split::FreeSpace::new(split::free_space))
    }

    /// [`StoreTarget::new`], with the free space of the store's volume
    /// asked of `free`.
    pub fn with_free_space(path: PathBuf, disk: DiskQueue, free: split::FreeSpace) -> Self {
        let resync = Arc::new(AtomicU64::new(0));
        let valve = Arc::new(split::Valve::default());
        let writer = Arc::new(Mutex::new(split::Writer::new(&path, None, resync.clone()).with_valve(valve.clone(), free)));
        StoreTarget { path, disk, pending: Arc::new(Mutex::new(None)), next_write: Arc::new(AtomicU64::new(0)), writer, resync, valve, over: Arc::default(), unwritten: Arc::default(), lost: Arc::default(), whole: Arc::default(), quits: Arc::default() }
    }

    /// What the index is to say about `sessions.json` (format 1) from now
    /// on, and — `set_aside` — an index and its histories that are not
    /// what was restored, moved out of the way first. Queued behind the
    /// writes that are.
    fn begin(&self, one: Option<split::V1Stamp>, set_aside: bool) {
        let (path, writer) = (self.path.clone(), self.writer.clone());
        self.disk.run(move || {
            let mut writer = writer.lock().unwrap();
            if set_aside {
                split::set_aside(&path, &chrono::Utc::now().format("%Y-%m-%dT%H-%M-%S-%3fZ").to_string());
                *writer = writer.fresh();
            }
            writer.set_migrated_from(one);
        });
    }

    fn write(&self, snapshot: &mut Snapshot) -> Wrote {
        let mut over = self.over.lock().unwrap();
        over.append(&mut snapshot.over);
        // (An older snapshot: a place of theirs has nobody any more.)
        snapshot.kept.retain(|kept| !kept.link.0.released());
        let (mut links, mut places, mut states) = (Vec::new(), Vec::new(), Vec::new());
        for kept in std::mem::take(&mut snapshot.kept) {
            links.push(kept.link.0);
            places.push(kept.place);
            states.push(kept.terminal);
        }
        let retained = links.iter().chain(over.iter().map(|over| &over.0)).map(|link| link.id().to_owned()).collect();
        let mut unwritten = self.unwritten.lock().unwrap();
        let from = Instant::now();
        let ((saved, settled, index, left_out), write_ms) = stages::timed(|| {
            let mut writer = self.writer.lock().unwrap();
            unwritten.join(&mut writer, snapshot, &mut places);
            let (saved, settled) = if links.is_empty() && snapshot.held.is_empty() { (writer.save(snapshot), Default::default()) } else { Self::write_kept(&self.path, &mut writer, snapshot, &links, &places, states, &self.quits) };
            let left_out = writer.left_out(snapshot, &retained);
            (saved, settled, writer.indexed(), left_out)
        });
        self.lost.lock().unwrap().extend(unwritten.keep(snapshot, &left_out, &retained, &settled));
        // One goes when the last of its own tab is on disk. (Those that stay
        // are tried again with the next save.)
        over.retain(|over| {
            let stays = !index || left_out.contains(over.0.id());
            if !stays {
                over.0.release();
            }
            stays
        });
        drop((over, unwritten));
        let saved = match saved {
            Ok(saved) => saved,
            Err(e) => {
                crate::log_warn!("session persistence: save failed: {e}");
                self.whole.store(false, Ordering::Release);
                return Wrote { all: false, index, left_out };
            }
        };
        crate::log_debug!(
            "store: saved {} open and {} past sessions in {} ms ({} bytes added, {} rewritten)",
            snapshot.open.len(),
            snapshot.past.len(),
            from.elapsed().as_millis(),
            saved.appended_bytes,
            saved.rewritten_bytes
        );
        if let Some(write_ms) = write_ms {
            stages::line(
                "bt-save",
                crate::stage_fields![
                    ("sessions", snapshot.open.len()),
                    ("past_sessions", snapshot.past.len()),
                    ("brought_bytes", snapshot.open.iter().map(|o| o.bytes.len()).sum::<usize>()),
                    ("appended", saved.appended),
                    ("appended_bytes", saved.appended_bytes),
                    ("rewritten", saved.rewritten),
                    ("rewritten_bytes", saved.rewritten_bytes),
                    ("index_bytes", saved.index_bytes),
                    ("write_ms", write_ms),
                ],
            );
        }
        self.whole.store(index && left_out.is_empty(), Ordering::Release);
        Wrote { all: true, index, left_out }
    }

    /// The save of tabs whose PTYs a holder keeps: their places go with it,
    /// and only what is on disk with its place is given up by the holder
    /// (BT-003 FR-87).
    /// Answers too which tabs have their receipt.
    fn write_kept(path: &Path, writer: &mut split::Writer, snapshot: &Snapshot, links: &[Arc<dyn crate::pty::Retained>], places: &[split::recovery::Retained], states: Vec<Option<follow::Recorded>>, quits: &AtomicBool) -> (std::io::Result<split::Saved>, HashSet<String>) {
        // (One data directory has one place for them.)
        let records = links.first().map(|link| link.records()).unwrap_or_default();
        if let Err(e) = (!links.is_empty()).then(|| split::recovery::create_records(&records)).transpose() {
            // The histories do not wait for it. Without a record the holders
            // are told nothing, and go on keeping what they have.
            crate::log_warn!("session persistence: no place for the recovery records: {e}");
            return (writer.save(snapshot), Default::default());
        }
        // (Each is there before the record that it belongs to.)
        follow::write(&records, places, states, snapshot.last, quits);
        let kept = writer.save_retained(snapshot, path, &records, places);
        let mut settled = HashSet::new();
        for ((link, place), done) in links.iter().zip(places).zip(kept.seats) {
            match done {
                Ok(receipt) => {
                    // (Nothing came yet: there is nothing to give up.)
                    if (receipt.raw, receipt.out) != (0, 0) {
                        link.saved(receipt.raw, receipt.out);
                    }
                    follow::written(&records, place);
                    settled.insert(place.seat.id.clone());
                }
                Err(e) => crate::log_warn!("session persistence: the place of {} was not saved: {e}", place.seat.id),
            }
        }
        (kept.saved, settled)
    }

    /// Hand a snapshot to the disk thread. One that is still waiting is
    /// older: what it brought goes into this one.
    fn save(&self, mut snapshot: Snapshot) {
        let number = {
            let mut pending = self.pending.lock().unwrap();
            if let Some((number, earlier)) = pending.take() {
                if snapshot.take_over(&earlier) > 0 {
                    self.resync.fetch_add(1, Ordering::AcqRel);
                }
                follow::take_over(&mut snapshot, earlier);
                *pending = Some((number, snapshot));
                return; // a write is already queued: it will take this one
            }
            let number = self.next_write.fetch_add(1, Ordering::AcqRel);
            *pending = Some((number, snapshot));
            number
        };
        let target = self.clone();
        self.disk.run(move || {
            // Its own only: what is waiting now may have been handed over
            // after a snapshot that is queued behind this write
            // ([`StoreTarget::save_and_report`]) and be newer than it.
            let Some((_, mut snapshot)) = target.pending.lock().unwrap().take_if(|(waiting, _)| *waiting == number) else { return };
            target.write(&mut snapshot);
        });
    }

    /// PTYs of which nothing more is to be saved go behind the saves that are
    /// queued: one of those can still name them.
    fn release(&self, over: Vec<split::Link>) {
        if !over.is_empty() {
            self.disk.run(move || over.iter().for_each(|link| link.0.release()));
        }
    }

    /// The final save of a handover (BT-004 FR-11, FR-12): this snapshot,
    /// written by itself, and `done` is told whether it is on disk. `tab`:
    /// whether that tab is, whatever became of the others.
    fn save_and_report(&self, mut snapshot: Snapshot, tab: Option<String>, done: impl FnOnce(bool) + Send + 'static) {
        // A snapshot still waiting is older than this one: the write
        // queued for it finds nothing and this one is written after it,
        // with what that one brought.
        if let Some((_, earlier)) = self.pending.lock().unwrap().take() {
            if snapshot.take_over(&earlier) > 0 {
                self.resync.fetch_add(1, Ordering::AcqRel);
            }
            follow::take_over(&mut snapshot, earlier);
        }
        let target = self.clone();
        let before = self.resync.load(Ordering::Acquire);
        self.disk.run(move || {
            let wrote = target.write(&mut snapshot);
            // (A history that did not fit what is on disk was not
            // written: that is not a save of what was confirmed.)
            done(match tab {
                Some(tab) => wrote.index && !wrote.left_out.contains(&tab),
                None => wrote.all && target.resync.load(Ordering::Acquire) == before,
            });
        });
    }
}

const INITIAL_COLS: u16 = 80;
const INITIAL_ROWS: u16 = 24;

pub use crate::outbox::{
    client_channel, client_channel_in, client_channel_with_limit, BacklogDir, ClientRx, ClientTx, ClosingSignal, Outbound,
    OverflowSignal, MAX_CLIENT_BACKLOG_BYTES,
};

/// Labels `shell-N` are adopted into the label counter only up to this N
/// (2^53, where the Node server's counter stops counting exactly). A name
/// is client-supplied; a huge N must not be able to exhaust the counter.
const MAX_ADOPTED_LABEL_NUMBER: u64 = 1 << 53;

#[derive(Debug, Clone, PartialEq)]
pub enum AttachTarget {
    /// `?session=new` (or no session parameter): create, then attach.
    /// (`cwd_of`: the id of a session; the new one starts in the directory
    /// that one is in now. BT-003 FR-73.)
    /// (`group`: the group its tab is to be in — Issue #258; `None`, or a
    /// group that is not there: the default group.)
    New { name: Option<String>, profile: Option<Choice>, cwd_of: Option<String>, group: Option<String> },
    Existing(String),
}

/// A successful attach.
#[derive(Debug, Clone, PartialEq)]
pub struct Attached {
    pub session: String,
    /// The session's label (what the audit log calls it).
    pub name: String,
    pub client: u64,
}

/// What `/api/exec` did.
#[derive(Debug, Clone, PartialEq)]
pub enum ExecOutcome {
    NoSuchSession,
    TargetMismatch,
    Locked,
    /// The session's shell has exited: there is nothing to type into.
    Exited,
    /// Typed. `seq` is the transcript position at that moment: what the
    /// command prints is what the transcript holds after it.
    Sent { session: String, seq: u64 },
    /// An update handover is under way: no input is taken (BT-004 FR-9).
    Updating,
    /// The state of its terminal is not certain: why (BT-009 FR-52).
    Held(&'static str),
}

/// A tab as a handover to another version sees it.
pub struct HandedTab {
    pub id: String,
    /// For a person.
    pub name: String,
    /// What was typed into a shell that goes on, and has not reached its
    /// holder.
    pub unwritten: Option<Arc<crate::pty::Unwritten>>,
    /// What was typed for a shell that never started, and that the next one
    /// is to get (BT-001 FR-16).
    pub early: bool,
}
impl HandedTab {
    /// Why the tab cannot be left to the next version yet, `until` when it may
    /// still change.
    pub fn keeps_back(&self, until: Instant) -> Option<String> {
        let why = match &self.unwritten {
            _ if self.early => "what was typed into it before its shell had started has not reached one yet",
            Some(input) if !input.none_by(until) => "its program has not read what was typed into it yet",
            _ => return None,
        };
        Some(format!("terminal {}: {why}", self.id))
    }
}

/// How going on with a ticket ended (BT-004 FR-9 – FR-13).
#[derive(Debug, Clone, PartialEq)]
pub enum HandoverStep {
    /// The set of sessions is not the one the ticket was for. Nothing was
    /// changed; this is the ticket to confirm again.
    Reconfirm(Ticket),
    /// A handover is already under way.
    AlreadyUnderWay,
    /// "failed: final save". Service is back to normal and no session was
    /// ended.
    FinalSaveFailed,
    /// The sessions are saved and their shells have ended. The tabs are
    /// still open tabs. Next: give up the port and start the candidate —
    /// or [`Coordinator::update_resume`].
    Saved,
}

/// A session as `/sessions` lists it (field order is the wire order).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub name: String,
    pub user_name: Option<String>,
    pub subtitle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock: Option<crate::session_lock::Info>,
    pub created_at: String,
    pub alive: bool,
    /// The tab is not over, though no shell is there: why it waits
    /// (BT-003 FR-86).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    /// Why nothing may be typed into it: the state of its terminal is not
    /// certain (BT-009 FR-52).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_held: Option<&'static str>,
    /// Only in the answer to who opened the tab: `false`, it is not in the
    /// store yet (BT-003 FR-91).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<bool>,
    pub cwd: String,
    /// There was output since the tab was last looked at, while nobody
    /// was looking (BT-003 FR-68).
    pub unseen: bool,
    /// …and the bell rang in it.
    pub bell: bool,
    /// The profile the tab was opened with (BT-003 FR-70); `null`: the
    /// shell of `+`.
    pub profile: Option<String>,
    /// The title the program in it gave its terminal (OSC 0 / 2; BT-003
    /// FR-72); empty: none.
    pub title: String,
    /// The tab is pinned: it stands first in its group (BT-003 FR-77).
    pub pinned: bool,
    /// The colour of its own the tab was given (FR-78); `null`: none.
    pub color: Option<String>,
    /// The id of the group its tab is in (BT-003 FR-83; Issue #258).
    pub group: String,
    #[serde(flatten)]
    pub binding: Binding,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub restarting: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cast_revision: Option<String>,
    /// Which start of the tab's shell this is ([`run_mark`]; BT-006 FR-31).
    pub run: String,
    /// That shell goes on when the server's own process ends.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub kept: bool,
}

/// What tells a page one start of a tab's shell from another (BT-006
/// FR-31): the same id can come back with another shell. Made of the
/// start's own number, which stays inside the server (BT-011 FR-11). That
/// number is random and never given out twice, in this data directory or in
/// another: marks that agree also mean the same data directory.
fn run_mark(generation: uuid::Uuid) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::new_with_prefix(b"bt-run\0").chain_update(generation.as_bytes()).finalize();
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// A past session as `/past-sessions` lists it (field order is the wire
/// order). The scrollback itself stays on the server; `bytes` is its size.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PastInfo {
    pub id: String,
    pub name: String,
    pub user_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock: Option<crate::session_lock::Info>,
    pub created_at: String,
    pub last_active_at: Option<String>,
    pub closed_at: String,
    pub cwd: String,
    pub bytes: usize,
}

/// The answer of `GET /past-sessions`: the most recently closed first.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct PastList {
    /// How many days a past session is kept after its tab was closed
    /// ([`PAST_RETENTION_DAYS`]).
    pub retention_days: i64,
    pub sessions: Vec<PastInfo>,
}

/// Why a tab was closed (the `reason` of the `closed` message).
#[derive(Debug, Clone, Copy, PartialEq)]
enum ClosedBy {
    /// The user closed the tab (`POST /sessions/:id/close`).
    Tab,
    /// The session's shell ended on its own: the user's `exit`, the
    /// program finishing, a crash (BT-003 FR-32).
    Exit,
}

/// Why a tab was not moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveError {
    /// The session to move has no tab (it was closed, or never was).
    NoSuchTab,
    /// The tab to move it in front of is not there (any more).
    NoSuchPlace,
    /// The group that was named is not there (any more).
    NoSuchGroup,
    /// The place and the group do not go together (BT-003 FR-65): the tab
    /// would stand inside a group it is not in, or apart from its own.
    Conflict,
    /// What was sent is not a name, a colour or a list of tabs.
    Invalid,
    /// An update handover is under way: nothing is changed.
    Updating,
}

impl From<crate::tabs::Refused> for MoveError {
    fn from(why: crate::tabs::Refused) -> Self {
        use crate::tabs::Refused;
        match why {
            Refused::NoSuchTab => MoveError::NoSuchTab,
            Refused::NoSuchPlace => MoveError::NoSuchPlace,
            Refused::NoSuchGroup => MoveError::NoSuchGroup,
            Refused::Conflict => MoveError::Conflict,
            Refused::Invalid => MoveError::Invalid,
        }
    }
}

/// Why a past session was not reopened.
#[derive(Debug, Clone, PartialEq)]
pub enum ReopenError {
    NoSuchSession,
    /// No shell could be started; the session stays a past session.
    Shell(String),
    /// An update handover is under way: nothing is created.
    Updating,
}

/// The first message of every attach (field order is the wire order).
#[derive(Serialize)]
struct Hello<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    name: &'a str,
    user_name: Option<&'a str>,
    machine: &'a str,
    alive: bool,
    /// As in the list of the sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    held: Option<&'a str>,
    restored: bool,
    cwd: &'a str,
    /// The size of the replay that follows this hello, in bytes; 0 when
    /// none follows. The page shows a loading display until it has read
    /// that much (Issue #119): without the number it cannot tell a replay
    /// that is still on its way from a session that has nothing to replay.
    replay_bytes: usize,
    /// The stream offset of the replay's first byte, and that of the
    /// oldest byte of the session's history that can be asked for
    /// (`GET /sessions/<id>/history`; Issue #140). The same: there is
    /// nothing older.
    replay_from: usize,
    history_from: usize,
    /// The disk is short of space, and histories are not kept whole
    /// meanwhile (Issue #140, decision 1): what leaves memory now cannot
    /// be asked for later.
    history_stopped: bool,
    /// How many ESC the tab had put out where the replay ends. A page counts
    /// on from here (and back, into the replay): it names what a program asked
    /// its terminal by the count at its end — the same in every page — and
    /// says that with the answer (BT-009 FR-53).
    /// `null`: so much came since that it is not known.
    escapes: Option<i64>,
    /// The tab's shell was started just now: what asked is taken to be
    /// waiting still, whatever was printed since.
    starting: bool,
    /// What was asked up to this count nobody waits for, or it cannot be
    /// told from something else: the page leaves it unanswered.
    answer_after: i64,
    /// Input on this connection can name other sessions that get it too
    /// (BT-006 FR-11, item 17): a page shows what needs it only to a server that
    /// says so.
    cast: bool,
    assignment: &'a Json,
    /// As in [`SessionInfo`]: the page goes back by itself only to the
    /// start it was showing (BT-009 FR-50).
    run: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    kept: bool,
    /// The experiments that are on (BT-006 FR-35). None: the field is not
    /// there, and the hello is what it was before there were any.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    experiments: &'a [&'static str],
    /// The history comes in pieces, with what happened to the terminal in
    /// between, and then the state of the terminal (BT-009 FR-51): the size
    /// (columns, rows) that the first piece was printed at.
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal: Option<(u16, u16)>,
    /// Nothing may be typed into it: why (BT-009 FR-52).
    #[serde(skip_serializing_if = "Option::is_none")]
    input_held: Option<&'static str>,
    /// Sessions that are opened now go on while bt restarts (BT-005 FR-19).
    /// Not there: they end with it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    keeps: bool,
    /// There was no bt for a while before this one, and terminals were kept
    /// (BT-005 FR-19).
    #[serde(skip_serializing_if = "Option::is_none")]
    absence: Option<&'a kept::Absence>,
}

/// To every page, when what is on of the experiments has changed.
#[derive(Serialize)]
struct ExperimentsMsg<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    experiments: &'a [&'static str],
}

/// To every page, when histories stop being kept whole and when they
/// are again (Issue #140, decision 1: never without telling).
fn retention_notice(stopped: bool, free: u64) -> String {
    format!(r#"{{"type":"history_retention","stopped":{stopped},"free_bytes":{free}}}"#)
}

/// Control messages, spelled field for field as the Node server writes them.
#[derive(Serialize)]
struct ErrorMsg<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    code: &'a str,
    message: &'a str,
}

#[derive(Serialize)]
struct CwdMsg<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    cwd: &'a str,
}

/// Sent to a session's clients right before their sockets are closed
/// because the tab was closed: the session is a past session now, and the
/// page moves to another tab instead of trying to get this one back.
#[derive(Serialize)]
struct ClosedMsg {
    #[serde(rename = "type")]
    kind: &'static str,
    reason: &'static str,
}

/// Sent to every other attached page when a shell ended on its own and
/// its tab was closed for it (BT-003 FR-69).
#[derive(Serialize)]
struct TabEndedMsg<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    name: &'a str,
}

#[derive(Serialize)]
struct RenamedMsg<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    user_name: Option<&'a str>,
}

/// How much of one shell's output the coordinator may have waiting.
const OUTPUT_WAITING_BYTES: usize = 4 * 1024 * 1024;
/// How long a piece of output is held back for that. Not for ever: the
/// coordinator may be waiting for this very shell (to end it), and a
/// reader that never comes back would hold both.
const OUTPUT_WAITING_PAUSE: Duration = Duration::from_millis(500);

/// The output of one shell that was handed to the coordinator and has not
/// been taken up by it yet, counted in bytes.
///
/// The queue to the coordinator has no bound, and a shell can write
/// faster than a busy coordinator reads: what waits then is memory
/// (Issue #124: 3.6 GB). With more than a limit waiting, the shell's
/// reader pauses before it hands over the next piece — the shell is
/// slowed down as it would be by a slow terminal — and goes on after a
/// while even so.
#[derive(Clone, Default)]
pub struct OutputWaiting(Arc<AtomicUsize>);

impl OutputWaiting {
    /// `data`, counted until what is returned is taken up or dropped.
    pub fn hold(&self, data: Vec<u8>) -> Waiting {
        self.0.fetch_add(data.len(), Ordering::AcqRel);
        Waiting { counted: data.len(), data, of: self.clone() }
    }

    pub fn bytes(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }

    /// Wait until no more than `limit` bytes wait, for `pause` at most.
    /// Whether there is room now.
    pub fn pause_for_room(&self, limit: usize, pause: Duration) -> bool {
        let until = Instant::now() + pause;
        while self.bytes() > limit {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }
}

/// A piece of output on its way to the coordinator ([`OutputWaiting`]).
pub struct Waiting {
    data: Vec<u8>,
    counted: usize,
    of: OutputWaiting,
}

impl Waiting {
    /// The bytes, taken up.
    pub fn take(mut self) -> Vec<u8> {
        std::mem::take(&mut self.data)
    }

    /// The bytes; they wait until the rest of it is dropped.
    fn opened(mut self) -> (Vec<u8>, Waiting) {
        (std::mem::take(&mut self.data), self)
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        // Taken up, or thrown away with the queue: not waiting either way.
        self.of.0.fetch_sub(self.counted, Ordering::AcqRel);
    }
}

/// What `/api/commands` answers (field order is the wire order).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CommandsView {
    pub session: String,
    pub name: String,
    pub alive: bool,
    pub integrated: bool,
    pub commands: Vec<CommandView>,
}
/// One inbound WS frame. Keys are supplied afresh for each destination.
/// The line buffer belongs to this particular socket (text frames only).
#[derive(Default)]
pub struct WsInput {
    pub data: Vec<u8>,
    pub auto: bool,
    /// What a page says on its own is the answer to the question at whose end
    /// the session had put out this many ESC (BT-009 FR-53).
    pub asked: Option<i64>,
    pub also: Vec<String>,
    pub keys: HashMap<String, String>,
    pub assignments: Option<HashMap<String, Json>>,
    pub cast_revisions: Option<HashMap<String, String>>,
    pub lines: Option<Arc<Mutex<LineAudit>>>,
}

pub enum Command {
    StillAttached { id: String, client: u64, reply: oneshot::Sender<bool> },
    Manage { op: String, body: Json, key: Option<String>, reply: oneshot::Sender<profile_actions::Result> },
    Attach { target: AttachTarget, client: ClientTx, reply: oneshot::Sender<Option<Attached>> },
    Detach { session: String, client: u64 },
    WsInput { session: String, client: u64, input: WsInput },
    Resize { session: String, cols: u16, rows: u16 },
    List { reply: oneshot::Sender<Vec<SessionInfo>> },
    PageList { reply: oneshot::Sender<Option<Vec<SessionInfo>>> },
    /// How many sessions there are, and how many of them have a shell
    /// that is alive. Unlike `List` this looks up no shell's directory
    /// and causes no save: it may be asked every few seconds.
    SessionCounts { reply: oneshot::Sender<(usize, usize)> },
    Act { id: String, key: Option<String>, action: Action, reply: oneshot::Sender<Result<Outcome, Denied>> },
    ListPast { reply: oneshot::Sender<PastList> },
    /// What the preview of a past session is made of.
    PastPreview { id: String, reply: oneshot::Sender<Option<crate::preview::Source>> },
    /// Pin a tab or unpin it; give it a colour of its own or take it away (`None`: as it is).
    MarkTab { id: String, pinned: Option<bool>, color: Option<Option<String>>, reply: oneshot::Sender<Result<SessionInfo, MoveError>> },
    /// Move a tab to in front of another one (`None`: to the end).
    MoveTab { id: String, before: Option<String>, into: crate::tabs::Into, reply: oneshot::Sender<Result<Vec<SessionInfo>, MoveError>> },
    /// The groups of tabs, in the order of the row (BT-003 FR-63).
    Groups { reply: oneshot::Sender<Vec<Group>> },
    /// Put tabs into a new group.
    GroupCreate { name: String, color: Option<String>, sessions: Vec<String>, reply: oneshot::Sender<Result<Group, MoveError>> },
    /// Change a group's name, colour or folding (`None`: as it is).
    GroupEdit { id: String, name: Option<String>, color: Option<String>, collapsed: Option<bool>, reply: oneshot::Sender<Result<Group, MoveError>> },
    /// Preview, delete an empty group, close its tabs, or ungroup them.
    GroupAction { id: String, op: group_close::Operation, reply: oneshot::Sender<Result<Json, group_close::Refusal>> },
    /// Move a group, all of it, to in front of a tab (`None`: to the end).
    GroupMove { id: String, before: Option<String>, before_group: Option<String>, reply: oneshot::Sender<Result<Vec<SessionInfo>, MoveError>> },
    /// The executing half of the restore at start. `None`: persistence is
    /// off — nothing is restored, but the start is complete all the same.
    ExecuteRestore { reading: Option<StoreReading>, reply: oneshot::Sender<usize> },
    /// `POST /api/sessions`: create without attaching.
    Create { name: Option<String>, subtitle: Option<String>, profile: Option<Choice>, cwd_of: Option<String>, group: Option<String>, reply: oneshot::Sender<Result<SessionInfo, String>> },
    /// A person chose the tab in a page: its group remembers it (Issue #258).
    Activate { id: String, reply: oneshot::Sender<Result<(), MoveError>> },
    /// `GET /profiles`: the names a tab can be opened with.
    Profiles { reply: oneshot::Sender<Vec<String>> },
    Image { session: String, image: u64, reply: oneshot::Sender<Option<Image>> },
    /// `POST /api/exec`: type a command line into a session.
    Exec { session: String, expected_session: String, expected_name: String, expected_assignment: Option<Json>, command: String, key: Option<String>, reply: oneshot::Sender<ExecOutcome> },
    /// `GET /api/transcript`.
    Transcript { session: String, since: f64, reply: oneshot::Sender<Option<TranscriptView>> },
    Commands { session: String, since: u64, reply: oneshot::Sender<Option<CommandsView>> },
    Older { session: String, before: u64, reply: oneshot::Sender<Option<OlderView>> },
    Whole { session: String, reply: oneshot::Sender<Option<WholeView>> },
    RestartSaved { generation: uuid::Uuid, saved: bool },
    /// The PTY before is gone, or was not in time.
    RestartFree { generation: uuid::Uuid, gone: bool },
    RestartOverdue { generation: uuid::Uuid },
    PtyOutput { id: String, generation: uuid::Uuid, data: Waiting },
    /// Output that a holder keeps until it was saved, where it ends, and
    /// what was lost in front of it.
    KeptOutput { id: String, generation: uuid::Uuid, data: Waiting, end: Box<Point>, loss: Option<Loss> },
    PtyExited { id: String, generation: uuid::Uuid },
    /// The state of a tab's terminal, for these pages of it. `None`: a reset
    /// was asked for, and was not possible at that place.
    TerminalNow { session: String, clients: Vec<u64>, turn: u64, now: Option<Box<follow::Now>> },
    /// It came too late for the save that wanted it.
    TerminalLate { session: String },
    /// What its holder still has did not come in time.
    TerminalBehind { session: String },
    /// The PTYs that a holder keeps, by their tabs' ids, where their output is
    /// saved.
    Kept { reply: oneshot::Sender<Vec<(String, split::Link)>> },
    /// Whether one of these tabs has not all of its output up to there.
    Behind { ends: Vec<(String, Option<u64>)>, reply: oneshot::Sender<bool> },
    /// The program made it known again.
    TerminalKnown { session: String },
    /// What the page has made of the state it was sent (BT-009 FR-52).
    TerminalAnswer { session: String, client: u64, case: u64, state: follow::Theirs },
    TerminalReset { session: String, client: u64, key: Option<String> },
    Opened { id: String, saved: bool },
    PtyNotStarted { id: String, generation: uuid::Uuid, why: String },
    /// [`PtyEvent::NotKept`].
    PtyNotKept { id: String, generation: uuid::Uuid },
    /// A client's connection broke and its place is kept, or it is back.
    Viewing { session: String, client: u64, viewing: bool },
    /// A request to apply an update: the ticket for the sessions as they
    /// are. Changes nothing (BT-004 FR-8).
    UpdateTicket { reply: oneshot::Sender<Ticket> },
    /// Going on with a ticket. The answer comes when the handover has got
    /// as far as it gets here: see [`HandoverStep`].
    UpdateProceed { token: Option<Token>, reply: oneshot::Sender<HandoverStep> },
    /// A message for every attached page (the notice of an update that
    /// is about to be applied, BT-004 FR-23). Changes nothing.
    TellPages { text: String },
    /// These experiments are on from now on (BT-006 FR-35).
    Experiments { on: Vec<&'static str> },
    /// The disk thread's report on the final save.
    FinalSaved { saved: bool },
    /// The handover did not happen: take up service again.
    UpdateResume { reply: oneshot::Sender<()> },
    /// The old host is about to give up its port: every attached page is
    /// told that this is an update, and its connection is closed.
    UpdateDisconnect { reply: oneshot::Sender<()> },
    /// Nobody is served any more, and the terminals go on. Answers whether
    /// the restore was executed; `None`: an update is being applied, and
    /// nothing has changed.
    StopServing { reply: oneshot::Sender<Option<bool>> },
    /// After that: with the config as it is now.
    ServeAgain { cfg: Box<CoreConfig>, reply: oneshot::Sender<()> },
    /// The actor ends, and touches no terminal.
    Abandon { reply: oneshot::Sender<()> },
    /// Whatever arrived before it is in this save.
    Save { reply: oneshot::Sender<Save> },
    /// The tabs, as a handover knows them.
    UpdateTabs { reply: oneshot::Sender<Vec<HandedTab>> },
    /// `ends`: up to where these tabs' holders have their output, if they said.
    Shutdown { ends: Vec<(String, Option<u64>)>, reply: oneshot::Sender<()> },
}

/// How many terminals go on without the server, and end with Quit (BT-005
/// FR-19, FR-20).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Running {
    Tabs(usize),
    /// Nobody has looked: the restore is not executed.
    Unknown,
}

#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub shell: ShellCommand,
    /// In-memory scrollback kept per session (`scrollback_bytes`).
    pub scrollback_cap: usize,
    /// The machine label sent in `hello`.
    pub machine: String,
    /// Start directory of a new session.
    pub home: PathBuf,
    /// Where the sessions are saved; `None` when persistence is off.
    pub store: Option<StoreTarget>,
    pub audit: Option<AuditLog>,
    /// The shells a tab can be opened with besides `shell` (BT-006 FR-28).
    pub profiles: Vec<Profile>,
    pub profiles_path: Option<PathBuf>,
}

/// As much of what is typed into a new tab is held for the shell that takes
/// the place of one that nothing can keep (BT-001 FR-16).
const EARLY_INPUT: usize = 256 * 1024;
const EARLY_LOST: &str = "\r\n\x1b[33m[what was typed before the shell had started was not passed on]\x1b[0m\r\n";

struct Session {
    id: String,
    name: String,
    user_name: Option<String>,
    subtitle: Option<String>,
    lock: Option<Lock>,
    created_at: String,
    alive: bool,
    pty: Option<PtyWorker>,
    /// Its PTY is kept by a holder.
    kept: Option<KeptSeat>,
    /// Its terminal, followed for the next host (BT-009 FR-51).
    terminal: Option<follow::Terminal>,
    /// What was typed before it is known whether its holder has started the
    /// shell. `None`: it was more than is held for the case that it has not.
    early: Option<Vec<u8>>,
    /// A page was told so.
    kept_said: bool,
    /// Why the tab waits: an earlier host's PTY may still be there, and it
    /// is not certain that it can be gone on with (BT-003 FR-86).
    held: Option<String>,
    /// So many bytes of its output were lost while no page showed it: the next
    /// one is told.
    lost_unsaid: u64,
    cwd: String,
    /// The title the program gave its terminal (BT-003 FR-72), read out
    /// of the output; empty: none. Not saved: a new shell has none.
    title: String,
    /// The images its programs showed, lifted out of its output (BT-003 FR-80).
    images: Images,
    /// The profile it was opened with (BT-003 FR-70): the shell it gets
    /// again when it is restored. `None`: the shell of `+`.
    profile: Option<String>,
    binding: Binding,
    generation: uuid::Uuid,
    // UI confirmation must expire even if a restart kept the same assignment.
    confirmation: String,
    // Ephemeral cast target identity. The persistent assignment can stay unchanged.
    cast_revision: Option<String>,
    restarting: bool,
    /// Its tab is pinned (BT-003 FR-77), and the colour of its own (FR-78).
    pinned: bool,
    color: Option<String>,
    /// The id of the group its tab is in, as the layout was held last
    /// ([`Core::hold`]).
    group: String,
    /// Nothing was typed into it yet, by a page or through the API: it is
    /// a new session, and what its history holds is what its shell said
    /// when it started. Closed like that, it is not kept as a past
    /// session (BT-003 FR-82). Not so for a session that was opened again
    /// from a past one.
    untouched: bool,
    /// Reads the bell, the title, the cwd and the shell's commands out of
    /// the output (BT-003 FR-68, FR-71, FR-72, FR-93).
    readers: Readers,
    /// A page has shown this tab in this run. One that was never shown
    /// is not marked: what a shell prints as it starts is not news.
    shown: bool,
    /// Since the tab was last shown, while no page was showing it: there
    /// was output; the bell rang (BT-003 FR-68). Not saved.
    unseen: bool,
    bell: bool,
    /// The history that is KEPT (BT-003 FR-37): what the store gets and
    /// what the transcript was made of. A replay is cut from it anew.
    scrollback: History,
    clients: Vec<(u64, ClientTx)>,
    /// The clients among them whose connection broke and whose place is
    /// kept (what they are sent waits for them): they are not looking
    /// (BT-003 FR-68).
    away: Vec<u64>,
    /// How many ESC the pages were sent, or would have been. (What was there
    /// when the tab was restored is not counted: it lies below 0.)
    escapes: u64,
    /// The questions to the terminal that were answered, each by the count of
    /// ESC at its end: every page that shows the tab answers everything, and
    /// the program gets the first answer. Up to `asked_before` nobody waits:
    /// whoever asked is gone, or it is too long ago to be remembered here.
    answered: BTreeSet<i64>,
    asked_before: i64,
    /// When its shell was started. `None`: its program was there before this
    /// server; what it asked then may have been answered.
    shell_started: Option<Instant>,
    /// Output that the host before had already comes once more.
    again: Option<Again>,
    /// Restored with a marker; the first attach seals it (`replay_end`).
    restored_pending_seal: bool,
    /// Created from a stored record: every replay carries a marker.
    restored_replay: bool,
    /// The output as plain text, for the agent API.
    transcript: Transcript,
    /// When this session last saw input or output in this server run.
    last_active: Option<chrono::DateTime<chrono::Local>>,
    /// The product ended this session's shell ([`Core::quiesce`]), not the
    /// shell itself and not the user. The tab stays open and is restored
    /// with a fresh shell (BT-003 FR-33). Also set while a tab has no
    /// shell because none could be started for it: the next start tries
    /// again (FR-92).
    stopped_by_product: bool,
    /// The shell has reported its working directory at least once (OSC 7).
    /// One that never does is restored where it started (BT-004 FR-15).
    cwd_tracked: bool,
    /// The store holds the history up to this offset of the session's
    /// stream — as far as the saves that were handed over go. `None`:
    /// nothing of it is known to be there, and the next save brings all.
    saved_to: Option<usize>,
    /// The stream offset at which the session's history on disk begins:
    /// what lies between it and a replay's first byte can be asked for.
    disk_from: usize,
    /// The past session this tab was opened again from, whose history
    /// file the store makes this tab's ([`split::Adopt`]).
    adopt: Option<Arc<split::Adopt>>,
    /// The terminal's size (columns, rows) as it was last set: the size
    /// the shell's console draws for.
    size: (u16, u16),
    /// The sizes it had in this run, each with the stream offset it
    /// holds from (the newest [`SIZES_KEPT`] of them): a history is read
    /// as text at the sizes it was drawn for (BT-003 FR-55). The store
    /// gets them as marks.
    sizes: Vec<(u64, (u16, u16))>,
}

/// What a tab knows of the holder that keeps its PTY.
struct KeptSeat {
    link: split::Link,
    /// Where the output of this PTY begins in the tab's stream, and the end
    /// of what the tab has of it. `None`: that is not known.
    place: Option<(u64, Point)>,
    /// How far that is in the holder's own count, which goes on over what is
    /// lost. `None`: this host has it from a record, and nothing was lost since.
    at: Option<u64>,
    /// There may be no recovery record yet: nothing of it was saved.
    started: bool,
}
/// How long after its start a shell — or the program a tab runs in place of
/// one — is taken to be waiting for the answers it asked for, while no page
/// was there yet to give them.
const SHELL_STARTING: Duration = Duration::from_secs(10);

fn escapes_in(data: &[u8]) -> u64 {
    data.iter().filter(|b| **b == 0x1b).count() as u64
}

/// Until the output is where the host before let the PTY go, the questions in
/// it cannot be told from those that it had answered (BT-009 FR-53).
struct Again {
    until: crate::pty::Answered,
    /// Some of it is lost: what was asked in front of that has no name that
    /// both hosts know.
    lost_to: i64,
    /// What the pages answer meanwhile: which question, and what.
    said: Vec<(i64, Vec<u8>)>,
}
impl Again {
    /// The holder says how far it had passed the output on to this host, whose
    /// own count of that is `out`: with that the place of the host before, which
    /// did not know it, is known in the holder's count.
    fn meets(&mut self, loss: &Loss, out: u64) {
        let more = self.until.out.saturating_sub(out);
        self.until.at.get_or_insert(loss.from.saturating_add(more));
    }
}

/// How many answered questions a tab remembers.
const ANSWERED_KEPT: usize = 1024;

/// How many changes of a session's size are remembered in memory.
const SIZES_KEPT: usize = 1024;

/// A session nothing was typed into is not kept as a past session when its
/// tab is closed — unless its shell said more than this at its start
/// (BT-003 FR-82): a banner and a prompt are well under it, and what is
/// over it is output somebody may want (a profile whose shell is a
/// program that prints on its own).
const UNTOUCHED_KEPT_FROM: usize = 16 * 1024;

impl Session {
    /// Another shell is started in the tab: whoever asked something is gone.
    fn shell_starts(&mut self) {
        self.asked_before = self.escapes as i64;
        self.answered.clear();
        self.again = None;
        self.shell_started = Some(Instant::now());
    }

    /// For the next host, as this one leaves the tab (BT-009 FR-53): input is
    /// refused from here on. `None`: it is not known how far the output is.
    fn answered(&self) -> Option<crate::pty::Answered> {
        let kept = self.kept.as_ref()?;
        let (_, end) = kept.place.as_ref()?;
        if let Some(again) = &self.again {
            let mut until = again.until.clone();
            // (The next host may have the output from this one's record, and
            // count as this one: other output can have been lost for it.)
            if let (Some(at), Some(there)) = (kept.at, until.at) {
                until.out = end.out.saturating_add(there.saturating_sub(at));
            }
            return Some(until);
        }
        let here = self.escapes as i64;
        Some(crate::pty::Answered {
            raw: end.raw,
            out: end.out,
            at: kept.at,
            before: self.asked_before - here,
            since: self.answered.iter().map(|asked| asked - here).collect(),
        })
    }

    /// What the host before said of that. `raw`: how far the output is.
    fn was_answered(&mut self, until: crate::pty::Answered, raw: u64) {
        match raw.cmp(&until.raw) {
            std::cmp::Ordering::Less => self.again = Some(Again { until, lost_to: i64::MIN, said: vec![] }),
            std::cmp::Ordering::Equal => self.answered_until(&until, self.escapes as i64),
            // (That was another time.)
            std::cmp::Ordering::Greater => {}
        }
    }
    fn answered_until(&mut self, until: &crate::pty::Answered, here: i64) {
        self.asked_before = here.saturating_add(until.before);
        self.answered = until.since.iter().map(|asked| here.saturating_add(*asked)).collect();
    }

    /// More output was passed on: `data`, which ends at `raw`. If that is all
    /// that the host before had, what was said meanwhile goes to whoever still
    /// waits. `lost`: some was, in front of `data`. `open`: input is taken.
    fn came_again(&mut self, raw: u64, data: &[u8], lost: bool, open: bool) {
        let kept = self.kept.as_ref();
        let (at, out) = (kept.and_then(|k| k.at), kept.and_then(|k| k.place.as_ref()).map(|(_, end)| end.out));
        let begins = self.escapes as i64 - escapes_in(data) as i64;
        if let Some(again) = self.again.as_mut().filter(|_| lost) {
            // (It begins with what ends a sequence that was open.)
            again.lost_to = begins + escapes_in(CLOSED) as i64;
        }
        let Some(again) = self.again.take_if(|again| raw >= again.until.raw) else { return };
        // How much of `data` is behind that. (Of two hosts that have the output
        // from a record neither knows more than what was passed on: the same
        // as long as nothing is lost, and see [`Again::meets`].)
        let (at, until) = at.zip(again.until.at).unwrap_or((out.unwrap_or(0), again.until.out));
        let new = at.saturating_sub(until);
        let new = data.len().min(new as usize);
        self.answered_until(&again.until, self.escapes as i64 - escapes_in(&data[data.len() - new..]) as i64);
        self.asked_before = self.asked_before.max(again.lost_to);
        // (Too late, or nothing may be typed: whoever waits still does.)
        let open = open && self.input_held().is_none();
        for (asked, answer) in again.said.into_iter().filter(|_| open) {
            if self.first_to_answer(asked) {
                self.write(answer);
            }
        }
    }

    /// A page answers what was asked by the time of the `asked`th ESC:
    /// whether it is the first to, and whoever asked can still be there.
    fn first_to_answer(&mut self, asked: i64) -> bool {
        // (No page has seen more than there is.)
        if asked <= self.asked_before || asked > self.escapes as i64 || !self.answered.insert(asked) {
            return false;
        }
        while self.answered.len() > ANSWERED_KEPT {
            self.asked_before = self.answered.pop_first().unwrap_or(self.asked_before);
        }
        true
    }

    /// The shell's console is `cols` × `rows` from the history's end on.
    fn sized(&mut self, cols: u16, rows: u16) {
        if self.sizes.last().is_some_and(|&(_, size)| size == (cols, rows)) {
            return;
        }
        let at = (self.scrollback.base() + self.scrollback.len()) as u64;
        self.size = (cols, rows);
        if self.sizes.len() >= SIZES_KEPT {
            self.sizes.remove(0);
        }
        self.sizes.push((at, (cols, rows)));
        self.scrollback.mark_size(cols, rows);
        if let Some(terminal) = &self.terminal {
            terminal.sized(cols, rows);
        }
    }

    /// Its shell was started. (What the tab holds up to now is not this
    /// one's: it begins with the first output.)
    fn started(&mut self, worker: PtyWorker) {
        self.kept = worker.retained().map(|link| KeptSeat::started(link.clone()));
        self.pty = Some(worker);
        self.early = Some(Vec::new());
        self.keep_lock();
    }

    /// Type into its shell. What a holder that never answers was given is
    /// gone with it, and nobody has seen that it was: the shell that takes
    /// its place gets it.
    fn write(&mut self, data: Vec<u8>) {
        let Some(pty) = &self.pty else { return };
        if self.kept.as_ref().is_some_and(|kept| kept.link.0.pid().is_none()) {
            self.early = self.early.take().filter(|held| held.len() + data.len() <= EARLY_INPUT);
            if let Some(held) = &mut self.early {
                held.extend_from_slice(&data);
            }
        } else {
            self.early = Some(Vec::new());
        }
        pty.send(PtyOp::Write(data));
    }

    /// What was typed for the shell before it, which never started.
    fn pass_on(&mut self, early: Option<Vec<u8>>, cap: usize) {
        match early {
            Some(early) if early.is_empty() => {}
            Some(early) => self.write(early),
            None => self.note(EARLY_LOST, cap),
        }
    }

    /// Whether its shell goes on without the server, as far as is known. (Of
    /// a tab on hold it is not.)
    fn outlives(&self) -> bool {
        self.kept.is_some() && self.held.is_none()
    }

    /// The end of its output in the save that is being made, if a holder
    /// keeps it.
    fn kept_save(&mut self, events: &mpsc::UnboundedSender<Command>) -> Option<split::KeptSave> {
        let kept = self.kept.as_ref()?;
        let (_, point) = kept.place.as_ref()?;
        let start = kept.starts_at((self.scrollback.base() + self.scrollback.len()) as u64);
        let who = kept.link.0.identity();
        let mut save = split::KeptSave {
            link: kept.link.clone(),
            place: split::recovery::Retained {
                seat: split::recovery::Seat {
                    area: who.area,
                    boot: who.boot,
                    holder: who.holder,
                    id: self.id.clone(),
                    birth: who.birth.into_bytes(),
                    assignment: self.binding.assignment.clone(),
                    launch_revision: self.binding.launch_revision.clone(),
                    lock_revision: self.lock.as_ref().map(|lock| lock.info.revision.clone()),
                    history_start: start,
                },
                point: point.clone(),
                started: kept.started,
                lost_to: None,
            },
            terminal: None,
        };
        save.terminal = self.recorded(&save.place, events);
        Some(save)
    }

    /// A line of bt's own in the tab.
    fn note(&mut self, note: &str, cap: usize) {
        self.scrollback.append(note.as_bytes());
        self.transcript.feed(note.as_bytes(), cap.saturating_mul(4));
        self.broadcast(&Outbound::Binary(note.as_bytes().to_vec()));
    }

    fn input_activity(&mut self) {
        self.touch();
        if let Some(lock) = &mut self.lock { lock.info.last_operation_at = now_rfc3339(); }
    }

    /// Input or output just happened.
    fn touch(&mut self) {
        self.last_active = Some(chrono::Local::now());
    }

    /// This session in a save: who it is, and what of its history the
    /// store does not hold yet. The store is taken to hold it afterwards.
    /// What this save says of the past session the tab was opened again
    /// from. That session's last save goes with the first of them only:
    /// it is taken along by whichever save is written first
    /// ([`OpenSave::take_over`]).
    fn adopt(&mut self) -> Option<Arc<split::Adopt>> {
        let adopt = self.adopt.clone()?;
        if adopt.closed.is_some() {
            self.adopt = Some(Arc::new(split::Adopt { past_id: adopt.past_id.clone(), closed: None }));
        }
        Some(adopt)
    }

    fn save(&mut self) -> OpenSave {
        let start = self.scrollback.base();
        let end = start + self.scrollback.len();
        // What memory let go since the save before, and had not been
        // saved (Issue #140): it is brought in front of what memory holds.
        let unsaved = self.scrollback.take_unsaved();
        let first = start - unsaved.len();
        let from = self.saved_to.filter(|&to| first <= to && to <= end).unwrap_or(first);
        self.saved_to = Some(end);
        self.scrollback.mark_saved(end);
        let bytes = if from < start {
            [&unsaved[from - first..], &self.scrollback[..]].concat()
        } else {
            self.scrollback[from - start..].to_vec()
        };
        OpenSave {
            id: self.id.clone(),
            name: self.name.clone(),
            user_name: self.user_name.clone(),
            subtitle: self.subtitle.clone(),
            lock: self.lock.clone(),
            cwd: self.cwd.clone(),
            created_at: self.created_at.clone(),
            // A shell the product ended is restored like a live one.
            alive: self.alive || self.stopped_by_product || self.binding.profile_pending || self.held.is_some(),
            binding: if self.restarting {
                Some(restart::interrupted(self.binding.clone(), "restart_interrupted"))
            } else {
                (self.binding != Binding::default()).then(|| self.binding.clone())
            },
            profile: self.profile.clone().filter(|_| self.binding.managed_id().is_none()),
            pinned: self.pinned,
            color: self.color.clone(),
            untouched: self.untouched,
            start: start as u64,
            from: from as u64,
            bytes,
            marks: self.scrollback.take_marks(),
            adopt: self.adopt(),
            alt_entry: self.scrollback.open_alt_entry().map(|entry| entry as u64),
            held_end: self.scrollback.held_span_end().map(|end| end as u64),
        }
    }

    /// An update does not end its shell: a holder has it (BT-004 FR-28). (One
    /// that is only being started cannot be handed over.)
    fn goes_on(&self) -> bool {
        self.alive && !self.stopped_by_product && self.kept.as_ref().is_some_and(|kept| kept.link.0.pid().is_some())
    }

    /// Its holder has not said yet that the shell runs, and something was typed
    /// for it. An update does not end it (BT-001 FR-16): the shell may come at
    /// any moment and take that, and nobody could tell how much of it was done.
    fn waits_with_input(&self) -> bool {
        self.alive
            && !self.stopped_by_product
            && self.kept.as_ref().is_some_and(|kept| kept.link.0.pid().is_none())
            && self.owes_input()
    }

    /// Something was typed that no shell has got.
    fn owes_input(&self) -> bool {
        self.early.as_ref().is_none_or(|held| !held.is_empty())
    }

    fn info(&self) -> SessionInfo {
        SessionInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            user_name: self.user_name.clone(),
            subtitle: self.subtitle.clone(),
            lock: self.lock.as_ref().map(|l| l.info.clone()),
            created_at: self.created_at.clone(),
            alive: self.alive,
            held: self.held.clone(),
            input_held: self.input_held(),
            saved: None,
            cwd: self.cwd.clone(),
            unseen: self.unseen,
            bell: self.bell,
            binding: self.binding.clone(),
            restarting: self.restarting,
            cast_revision: self.cast_revision.clone(),
            run: run_mark(self.generation),
            kept: self.outlives(),
            profile: self.profile.clone(),
            title: self.title.clone(),
            pinned: self.pinned,
            color: self.color.clone(),
            group: self.group.clone(),
        }
    }

    /// Send to every attached client, dropping the ones that are gone.
    fn broadcast(&mut self, msg: &Outbound) {
        if let Outbound::Binary(data) = msg {
            self.escapes += escapes_in(data);
        }
        let terminal = &mut self.terminal;
        self.clients.retain(|(id, tx)| terminal.as_mut().is_some_and(|t| t.keeps(*id, msg)) || tx.send(msg.clone()));
    }
}

/// The history of a restored session: `sb` is what the store held
/// (`stored` bytes) with the marker after it, cut to what is persisted
/// ([`cap_persist_scrollback`]). Second: how far the store holds it.
/// Third: whether the history had to be read to find the cut.
///
/// Where the index says how the stored history ended, the cut is known
/// without reading it: inside an alt-screen span entered at `alt_entry`
/// the marker ends that span, and a target inside it cuts at its entry;
/// so does a target inside the ended span the history begins with.
fn restored_history(sb: Vec<u8>, stored: usize, on_disk: Option<OnDisk>, cap: usize) -> (History, Option<usize>, bool) {
    let origin = on_disk.map_or(0, |on_disk| on_disk.start as usize);
    let saved_to = on_disk.map(|_| origin + stored);
    if sb.len() <= PERSIST_SCROLLBACK_BYTES {
        return (History::restored(sb, origin, None, cap), saved_to, false);
    }
    let target = sb.len() - PERSIST_SCROLLBACK_BYTES;
    // The marker leaves the alt screen: where a span that was open ends.
    let exit = b"\x1b[?1049l";
    let marker_exit = sb[stored..].windows(exit.len()).position(|w| w == exit).map(|at| stored + at + exit.len());
    if let (Some(on_disk), Some(marker_exit)) = (on_disk, marker_exit) {
        let entry = on_disk.alt_entry.map(|entry| (entry as usize).saturating_sub(origin)).filter(|&entry| entry < stored && sb[entry] == 0x1b);
        if let Some(entry) = entry.filter(|&entry| entry <= target && target < stored) {
            let mut sb = sb;
            sb.drain(..entry);
            return (History::restored(sb, origin + entry, Some(marker_exit - entry), cap), saved_to, false);
        }
        let held = on_disk.held_end.map(|end| (end as usize).saturating_sub(origin)).filter(|&end| end <= stored);
        if let Some(end) = held.filter(|&end| target < end && sb[0] == 0x1b) {
            return (History::restored(sb, origin, Some(end), cap), saved_to, false);
        }
    }
    // Read, then: the cut, and — where the history is kept from the entry
    // of a span that has ended — where that span ends. The history says
    // so from now on (and the index after the next save): it is not read
    // for this again.
    let kept = crate::scrollback::retain_cut(&sb, PERSIST_SCROLLBACK_BYTES);
    let mut sb = sb;
    sb.drain(..kept.offset);
    let span_end = kept.held_until.map(|end| end - kept.offset);
    (History::restored(sb, origin + kept.offset, span_end, cap), saved_to, true)
}

/// What reading an older part of a session's history takes
/// ([`split::read_older`]): where the histories are, and what memory
/// holds of the stream in front of the place asked for — the file may
/// not have it yet.
#[derive(Debug)]
pub struct OlderView {
    pub history: PathBuf,
    pub cap: usize,
    pub memory_from: u64,
    pub memory: Vec<u8>,
}

/// What reading a session's whole history takes ([`split::read_whole`]):
/// where the histories are (`None`: there is no store), and what memory
/// holds. `name`: the tab's name.
#[derive(Debug)]
pub struct WholeView {
    pub name: String,
    /// The terminal's size (columns, rows) now, and the sizes it had in
    /// this run with the stream offsets they hold from.
    pub size: (u16, u16),
    pub sizes: Vec<(u64, (u16, u16))>,
    pub history: Option<PathBuf>,
    pub memory_from: u64,
    pub memory: Vec<u8>,
}

/// What a restored (or reopened) session starts from.
struct Restored {
    scrollback: Vec<u8>,
    /// Where the store holds it, when it was read from the split layout.
    on_disk: Option<OnDisk>,
    was_alive: bool,
    /// What goes after the stored history ([`restore_suffix`] or
    /// [`reopen_suffix`]).
    marker: fn(&[u8]) -> Vec<u8>,
    /// Append the marker even when there is no history. A restore at start
    /// leaves an empty session unmarked, as the Node server does; a reopen
    /// always says that the shell is a new one (BT-003 FR-25).
    mark_empty: bool,
    /// The past session this one is opened again from, when the store
    /// has its history: the session's history file becomes this one's.
    adopt: Option<split::Adopt>,
}

#[derive(Default)]
struct NewSession {
    /// The profile to start it with; `None`: the shell of `+`.
    profile: Option<Choice>,
    binding: Option<Binding>,
    name: Option<String>,
    id: Option<String>,
    user_name: Option<String>,
    subtitle: Option<String>,
    lock: Option<Lock>,
    cwd: Option<String>,
    /// The id of the session whose directory it starts in (BT-003 FR-73).
    cwd_of: Option<String>,
    /// The group its tab is to be in (Issue #258); `None`, or one that is
    /// not there: the default group.
    group: Option<String>,
    created_at: Option<String>,
    restored: Option<Restored>,
    /// Its PTY was left by an earlier host.
    kept: Option<kept::KeptNow>,
}

/// Local time, RFC 3339 with milliseconds (the Node server's `nowRfc3339`).
pub fn now_rfc3339() -> String {
    rfc3339(chrono::Local::now())
}

fn rfc3339(time: chrono::DateTime<chrono::Local>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Millis, false)
}

/// N of a generated label `shell-N`, where the label counter adopts it.
fn adoptable_label_number(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("shell-").filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))?;
    // Unparsable or absurdly large numbers are just a name.
    digits.parse::<u64>().ok().filter(|n| *n <= MAX_ADOPTED_LABEL_NUMBER)
}

fn json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("serialize control message")
}

/// The session state machine. Synchronous; driven by [`run`].
pub struct Core {
    cfg: CoreConfig,
    backend: Arc<dyn PtyBackend>,
    /// Where PTY threads report; the same queue the handlers use.
    events: mpsc::UnboundedSender<Command>,
    /// Insertion-ordered, like the Node server's Map.
    sessions: Vec<Session>,
    /// The past sessions (closed tabs), oldest close first. Kept and
    /// saved; never restored on their own (BT-003 FR-21).
    past: Vec<Arc<PastRecord>>,
    confirmations: group_close::Confirmations,
    /// The transcript number of each past session closed in this run
    /// (see [`Core::transcript`]). Not saved: after a restart a past
    /// session's history is entry 1, as a restored session's is.
    past_seq: HashMap<String, u64>,
    /// Of each past session closed in this run: the stream offset its
    /// kept history begins at, and the sizes its terminal had — its
    /// preview is read at them (BT-003 FR-58). (Of the others the
    /// store's marks say the sizes.)
    past_sizes: HashMap<String, (u64, Vec<(u64, (u16, u16))>)>,
    /// The groups of tabs (BT-003 FR-63). What they hold of sessions that
    /// have no tab any more is dropped when they are next looked at
    /// ([`Core::tidy_groups`]).
    groups: Vec<Group>,
    /// While a store is restored: the profile each of its sessions was
    /// opened with, by the session's id.
    restart: Option<restart::Restart>,
    recovery: recovery::Recovery,
    catalog: Option<Catalog>,
    restored_bindings: HashMap<String, Binding>,
    restored_profiles: std::collections::HashMap<String, String>,
    session_counter: u64,
    next_client: u64,
    /// Proposes ids for new sessions (replaceable in tests).
    id_source: Box<dyn FnMut() -> String + Send>,
    /// The restore at start has been executed. Until then nothing is
    /// saved: a save before the restore would replace the stored sessions
    /// with whatever exists so far (BT-003 FR-20).
    restore_executed: bool,
    /// Between [`Command::StopServing`] and [`Command::ServeAgain`].
    stopped: bool,
    /// PTYs that a holder keeps, of tabs that are gone: the next save takes
    /// them along.
    over: Vec<split::Link>,
    /// A tab is being made: whether a save was asked for meanwhile.
    opening: Option<bool>,
    /// Kept shells that ended while a handover is under way.
    ended: Vec<String>,
    /// What the holders said of the time before this host, until the tabs are
    /// there again; and what is told of it.
    away: Vec<(String, crate::pty::Away)>,
    absence: Option<kept::Absence>,
    /// New tabs whose first save is under way.
    waiting: Vec<created::Waiting>,
    /// Those that are open and not in the store.
    unsaved: Vec<String>,
    /// The one of them whose save was asked for again, until the answer.
    asked_again: Option<String>,
    /// When the delayed save is due, while one is pending.
    persist_due: Option<Instant>,
    /// The store was unusable and could not be preserved: nothing is
    /// saved in this run, because the first save would move that file over
    /// the backup and the second would drop it (Issue #61).
    saves_blocked: bool,
    /// The tests of this module close sessions they typed nothing into
    /// and look at the past session: for them, such a session is kept
    /// (the tests of FR-82 itself switch this off).
    #[cfg(test)]
    keep_untouched: bool,
    #[cfg(test)]
    save_count: usize,
    /// [`StoreTarget::resync`], as the last snapshot saw it.
    resync_seen: u64,
    /// Histories are not kept whole (the disk is short of space), as the
    /// pages were told last.
    history_stopped: bool,
    /// The experiments that are on, as the pages were told last.
    experiments: Vec<&'static str>,
    /// The session guard (BT-004): the ticket's generation, and whether a
    /// handover is under way.
    guard: Guard,
    /// Who waits for the handover to reach Saved.
    handover_reply: Option<oneshot::Sender<HandoverStep>>,
    /// The guard is not Running. For the handlers, which answer 503
    /// without asking the actor.
    updating: Arc<AtomicBool>,
    ends: Arc<AtomicBool>,
}

/// 8 hex characters, the Node server's id format.
fn random_session_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

impl Core {
    pub fn new(cfg: CoreConfig, backend: Arc<dyn PtyBackend>, events: mpsc::UnboundedSender<Command>) -> Self {
        Core {
            cfg,
            backend,
            events,
            sessions: Vec::new(),
            past: Vec::new(),
            confirmations: group_close::Confirmations::default(),
            past_seq: HashMap::new(),
            past_sizes: HashMap::new(),
            groups: Vec::new(),
            restart: None,
            recovery: Default::default(),
            catalog: None,
            restored_bindings: Default::default(),
            restored_profiles: Default::default(),
            session_counter: 0,
            next_client: 0,
            id_source: Box::new(random_session_id),
            restore_executed: false,
            stopped: false,
            over: Vec::new(),
            ended: Vec::new(),
            away: Vec::new(),
            absence: None,
            opening: None,
            waiting: Vec::new(),
            unsaved: Vec::new(),
            asked_again: None,
            persist_due: None,
            saves_blocked: false,
            #[cfg(test)]
            keep_untouched: false,
            #[cfg(test)]
            save_count: 0,
            resync_seen: 0,
            history_stopped: false,
            experiments: Vec::new(),
            guard: Guard::new(uuid::Uuid::new_v4().simple().to_string()),
            handover_reply: None,
            updating: Arc::new(AtomicBool::new(false)),
            ends: Arc::default(),
        }
    }

    /// Whether tabs get shells.
    fn starts(&self) -> bool {
        self.backend.starts() && !self.ends.load(Ordering::Acquire)
    }

    /// Whether an update handover is under way, readable from any thread.
    pub fn updating_flag(&self) -> Arc<AtomicBool> {
        self.updating.clone()
    }

    // ------------------------------------------------ the session guard

    /// The ticket for the sessions as they are now (BT-004 FR-5, FR-8).
    pub fn ticket(&self) -> Ticket {
        let persist = self.cfg.store.is_some() && !self.saves_blocked;
        let parents = crate::update::process::Parents::now();
        let sessions = self
            .sessions
            .iter()
            .map(|s| TicketSession {
                id: s.id.clone(),
                name: s.user_name.clone().unwrap_or_else(|| s.name.clone()),
                alive: s.alive,
                cwd_tracked: s.cwd_tracked,
                kept: s.goes_on(),
                busy: s.alive && s.pty.as_ref().is_some_and(|pty| parents.has(pty.pid())),
            })
            .collect();
        self.guard.ticket(persist, sessions)
    }

    fn broadcast_all(&mut self, msg: &Outbound) {
        for session in &mut self.sessions {
            session.broadcast(msg);
        }
    }

    /// The pages that are here are told, if anything has changed; one that
    /// comes later reads it in its hello.
    fn set_experiments(&mut self, on: Vec<&'static str>) {
        if on == self.experiments {
            return;
        }
        self.broadcast_all(&Outbound::Text(json(&ExperimentsMsg { kind: "experiments", experiments: &on })));
        self.experiments = on;
    }

    /// Going on with a ticket (BT-004 FR-9, FR-10). The comparison and the
    /// turn to Quiescing are this one call; the save and the end of the
    /// shells follow from it, one event at a time.
    fn update_proceed(&mut self, token: Option<&Token>, reply: oneshot::Sender<HandoverStep>) {
        if self.restart.is_some() {
            let _ = reply.send(HandoverStep::AlreadyUnderWay);
            return;
        }
        // (There is nobody who could hand over.)
        if self.stopped {
            let _ = reply.send(HandoverStep::AlreadyUnderWay);
            return;
        }
        // Without a ticket nothing is compared (BT-004 FR-22).
        let proceed = match token {
            Some(token) => self.guard.proceed(token),
            None => self.guard.proceed_now(),
        };
        match proceed {
            Proceed::Reconfirm => {
                let _ = reply.send(HandoverStep::Reconfirm(self.ticket()));
            }
            Proceed::AlreadyUnderWay => {
                let _ = reply.send(HandoverStep::AlreadyUnderWay);
            }
            Proceed::Quiescing => {
                self.updating.store(true, Ordering::Release);
                self.handover_reply = Some(reply);
                // The pages attached to the sessions are told (PR #77).
                self.broadcast_all(&Outbound::Text(UPDATING_MSG.to_string()));
                self.audit("server", "server", "update: taking the final save");
                self.final_save();
            }
        }
    }

    /// The final save of the handover. Its result arrives as
    /// [`Command::FinalSaved`].
    fn final_save(&mut self) {
        // The delayed save is overtaken by this one.
        self.persist_due = None;
        if self.cfg.store.is_none() {
            // Saving is off: there is nothing to save, and the ticket said so.
            self.hand_over_answered();
            return self.final_saved(true);
        }
        if !self.restore_executed || self.saves_blocked {
            // Nothing may be written in this run: the history the
            // confirmation promised to restore cannot be saved.
            return self.final_saved(false);
        }
        self.expire_past(chrono::Utc::now());
        // (Also what the save before has asked for: that one may give up on it.)
        for terminal in self.sessions.iter_mut().filter_map(|s| s.terminal.as_mut()) {
            terminal.record_anew();
        }
        let snapshot = Snapshot { last: true, ..self.snapshot() };
        self.hand_over_answered();
        let events = self.events.clone();
        if let Some(target) = &self.cfg.store {
            target.save_and_report(snapshot, None, move |saved| {
                let _ = events.send(Command::FinalSaved { saved });
            });
        }
    }

    /// No input is taken any more: what the programs that go on have the
    /// answers to is what it is now.
    fn hand_over_answered(&self) {
        for session in &self.sessions {
            // (A tab on hold was not used: what the host before said holds.)
            if let Some(kept) = session.kept.as_ref().filter(|_| session.held.is_none()) {
                kept.link.0.answered(session.answered());
            }
        }
    }

    fn final_saved(&mut self, saved: bool) {
        match self.guard.final_save(saved) {
            Some(FinalSave::Saved) => {
                self.audit("server", "server", "update: final save complete, waiting for shells to exit");
                // What ended meanwhile is not in it, and no save follows.
                let over = std::mem::take(&mut self.over);
                if let Some(target) = &self.cfg.store {
                    target.release(over);
                }
                // Saved: now the shells end (FR-13). The tabs stay tabs.
                self.quiesce();
                self.handover_shells_ended();
            }
            Some(FinalSave::FailedBackToRunning) => {
                // Back to normal; no session was ended (FR-12, NFR-2).
                self.updating.store(false, Ordering::Release);
                self.broadcast_all(&Outbound::Text(RESUMED_MSG.to_string()));
                self.audit("server", "server", &format!("update: {}", crate::guard::FINAL_SAVE_FAILED));
                // What arrived meanwhile is saved as usual.
                self.schedule_persist();
                self.ended_meanwhile();
                if let Some(reply) = self.handover_reply.take() {
                    let _ = reply.send(HandoverStep::FinalSaveFailed);
                }
            }
            None => {}
        }
    }

    fn handed_tabs(&self) -> Vec<HandedTab> {
        let tab = |session: &Session| HandedTab {
            id: session.id.clone(),
            // (A name that a person gave is not written down with saving off.)
            name: session.user_name.clone().filter(|_| self.cfg.store.is_some()).unwrap_or_else(|| session.name.clone()),
            unwritten: session.pty.as_ref().filter(|_| session.goes_on()).map(PtyWorker::unwritten),
            early: session.waits_with_input() || session.stopped_by_product && session.owes_input(),
        };
        self.sessions.iter().map(tab).collect()
    }

    /// Service goes on after all: the kept shells that ended are over now.
    fn ended_meanwhile(&mut self) {
        for id in std::mem::take(&mut self.ended) {
            self.pty_exited(&id);
        }
    }

    /// After Saved: once no shell is left, the waiting caller is answered.
    fn handover_shells_ended(&mut self) {
        if self.guard.state() != GuardState::Saved || self.sessions.iter().any(|s| s.alive && !s.goes_on() && !s.waits_with_input()) {
            return;
        }
        if let Some(reply) = self.handover_reply.take() {
            self.audit("server", "server", "update: shells ended, handing over to the host");
            let _ = reply.send(HandoverStep::Saved);
        }
    }

    /// The handover did not happen (the candidate did not come up): this
    /// process stays and takes up service again. Every tab whose shell the
    /// handover ended gets a fresh one, with the restore marker, under the
    /// id it has.
    fn update_resume(&mut self) {
        if self.guard.accepts_work() {
            return;
        }
        self.guard.resume();
        self.reload_catalog();
        self.updating.store(false, Ordering::Release);
        for index in 0..self.sessions.len() {
            if !std::mem::take(&mut self.sessions[index].stopped_by_product) || self.sessions[index].alive {
                continue;
            }
            let (id, cwd) = (self.sessions[index].id.clone(), PathBuf::from(&self.sessions[index].cwd));
            let old = &self.sessions[index];
            let launch = old.binding.choice(old.profile.as_deref()).and_then(|p| self.resolve_profile(&p));
            if old.binding.managed_id().is_some() && launch.is_none() {
                let reason = self.pending_reason(&old.binding);
                self.sessions[index].binding.profile_pending = true;
                self.sessions[index].binding.profile_pending_reason = Some(reason.into());
                self.audit(&id,"server",&format!("profile: start pending ({reason})"));
                continue;
            }
            let mut generation = uuid::Uuid::new_v4();
            let mut there = true;
            let worker = self.spawn_shell(&id, generation, &cwd, launch.as_ref()).or_else(|_| {
                there = false;
                generation = uuid::Uuid::new_v4(); // (each attempt is one of its own)
                self.spawn_shell(&id, generation, &self.cfg.home, launch.as_ref())
            });
            let cap = self.cfg.scrollback_cap;
            let kept = self.cfg.store.is_some();
            let session = &mut self.sessions[index];
            match worker {
                Ok(worker) => {
                    session.generation = generation;
                    session.apply_launch(launch.as_ref());
                    let early = session.early.take().filter(|held| there || held.is_empty());
                    session.started(worker);
                    session.alive = true;
                    // What follows is a new shell's output: say so, in the
                    // history and to the pages that are attached.
                    let suffix = restore_suffix(&session.scrollback);
                    session.scrollback.append_marker(&suffix);
                    session.transcript.feed(&suffix, cap.saturating_mul(4));
                    // (The marker ends whatever the old shell left open — an
                    // escape string, say: the new shell's output is read anew.)
                    session.readers.shell_restarted();
                    session.shell_starts();
                    // (The title was the old shell's programs'.)
                    session.title.clear();
                    // (An image the old shell left unfinished is none. Those
                    // that were shown stay: the history still refers to them.)
                    session.images.restart();
                    session.restored_replay = true;
                    // The next attach is a restored session's first one:
                    // its replay is sealed before the new console draws.
                    session.restored_pending_seal = true;
                    session.broadcast(&Outbound::Binary(suffix));
                    session.pass_on(early, cap);
                    session.follow_program();
                }
                Err(e) => {
                    if session.binding.managed_id().is_some() {
                        session.binding.profile_pending = true;
                        session.binding.profile_pending_reason = Some("spawn_failed".into());
                    } else {
                        // Still a tab to start a shell for, and it says so
                        // (BT-003 FR-92).
                        session.stopped_by_product = true;
                        let note = no_shell_suffix(&session.scrollback, restore_suffix, &e.to_string(), kept);
                        if !note.is_empty() {
                            session.scrollback.append_marker(&note);
                            session.transcript.feed(&note, cap.saturating_mul(4));
                            session.restored_replay = true;
                            session.broadcast(&Outbound::Binary(note));
                        }
                    }
                    // (No later update waits for a shell that may never come.)
                    if session.owes_input() {
                        session.early = Some(Vec::new());
                        session.note(EARLY_LOST, cap);
                    }
                    let line = format!("update: could not start a shell again for {} ({}): {e}", session.name, session.id);
                    self.no_program(&id);
                    crate::log_warn!("{line}");
                    self.audit("server", "server", &line);
                }
            }
        }
        // The set of sessions is not what any earlier ticket was for.
        self.guard.creation_accepted();
        self.ended_meanwhile();
        self.broadcast_all(&Outbound::Text(RESUMED_MSG.to_string()));
        self.audit("server", "server", "update: not applied; service resumed");
        self.persist_now();
    }

    /// How much of the output up to there this tab has not.
    fn not_taken(&self, id: &str, end: u64) -> u64 {
        let kept = self.sessions.iter().find(|s| s.id == id && s.alive).and_then(|s| s.kept.as_ref());
        // (No place: nothing of it has come.)
        kept.map_or(0, |kept| end.saturating_sub(kept.place.as_ref().map_or(0, |place| place.1.raw)))
    }

    /// bt ends, and the holders with it: what no tab has by now is in no save,
    /// and is not lost in silence (BT-005 FR-21).
    fn say_what_is_missing(&self, ends: &[(String, Option<u64>)]) {
        if self.backend.has_left() {
            return; // (another host has it)
        }
        for session in &self.sessions {
            let Some((id, end)) = ends.iter().find(|(id, _)| *id == session.id) else { continue };
            // (No program that is known: there is nothing to be missing yet.)
            let runs = session.alive && session.kept.as_ref().is_some_and(|kept| kept.link.0.pid().is_some());
            let line = match end.map(|end| self.not_taken(id, end)) {
                Some(0) => continue,
                Some(lost) => format!("quit: at least the last {lost} bytes of output did not come in time and are not saved"),
                None if !runs => continue,
                None => "quit: the process that keeps the terminal did not answer; its last output may be missing".to_owned(),
            };
            crate::log_warn!("terminal {id}: {line}");
            self.audit(&session.name, "server", &line);
        }
    }

    fn audit(&self, session: &str, via: &str, line: &str) {
        if let Some(audit) = &self.cfg.audit {
            audit.record(session, via, line);
        }
    }

    /// What the disk thread found at its last save: whether histories
    /// are kept whole. A change is told to every page, written to the
    /// audit log and to the log — keeping never stops without it.
    fn watch_valve(&mut self) {
        let Some(target) = &self.cfg.store else { return };
        let (stopped, free) = (target.valve.stopped(), target.valve.free());
        if stopped == self.history_stopped {
            return;
        }
        self.history_stopped = stopped;
        let line = if stopped {
            format!("history: the disk is short of space ({free} bytes free): histories are not kept whole until there is room again; what is in the store stays")
        } else {
            format!("history: there is room again ({free} bytes free): histories are kept whole from here on")
        };
        crate::log_warn!("session persistence: {line}");
        self.audit("server", "server", &line);
        self.broadcast_all(&Outbound::Text(retention_notice(stopped, free)));
    }

    /// Save the session list now (`persistNow`). The snapshot is taken
    /// here, in order with every other state change; writing it is the
    /// disk thread's work.
    fn persist_now(&mut self) {
        match &mut self.opening {
            Some(asked) => *asked = true,
            None => drop(self.persist(None)),
        }
    }

    /// [`Core::persist_now`]; `tell`: a tab, and who hears whether it is on
    /// disk after this. `false`: nothing is saved now.
    fn persist(&mut self, tell: Option<(String, created::Saved)>) -> bool {
        #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
        if crate::supervisor::save_probe::defer() {
            return false;
        }
        if !self.restore_executed || self.saves_blocked || !self.guard.accepts_work() {
            // (During a handover the final save is the last one: what it
            // holds is what was confirmed, and what the next version
            // reads — BT-004 FR-11.)
            return false;
        }
        // Retention is evaluated when the store is saved (BT-003 FR-27).
        self.expire_past(chrono::Utc::now());
        self.prune_deleted_profiles();
        if self.cfg.store.is_none() {
            return false;
        }
        #[cfg(test)]
        { self.save_count += 1; }
        self.watch_valve();
        // The store holds each shell's directory as it is now (the Node
        // server's `sessionRecords` asks the same way).
        self.refresh_cwds();
        let (snapshot, copy_ms) = stages::timed(|| self.snapshot());
        let Some(target) = &self.cfg.store else { return false };
        if let Some(copy_ms) = copy_ms {
            // (In the coordinator's thread: nothing else moves meanwhile.)
            stages::line(
                "bt-snapshot",
                crate::stage_fields![
                    ("sessions", snapshot.open.len()),
                    ("past_sessions", snapshot.past.len()),
                    ("brought_bytes", snapshot.open.iter().map(|o| o.bytes.len()).sum::<usize>()),
                    ("copy_ms", copy_ms)
                ],
            );
        }
        match tell {
            Some((tab, done)) => target.save_and_report(snapshot, Some(tab), done),
            None => target.save(snapshot),
        }
        true
    }

    /// What a save writes: every open tab with what the store does not
    /// hold of its history yet, and the past sessions.
    fn snapshot(&mut self) -> Snapshot {
        // What a save brought did not fit what is on disk (a write that
        // failed half-way): every history is brought whole.
        let resync = self.cfg.store.as_ref().map_or(0, |target| target.resync.load(Ordering::Acquire));
        if resync != self.resync_seen {
            self.resync_seen = resync;
            for session in &mut self.sessions {
                session.saved_to = None;
            }
        }
        let open: Vec<OpenSave> = self.sessions.iter_mut().map(Session::save).collect();
        let events = &self.events;
        let kept = self.sessions.iter_mut().filter_map(|s| s.kept_save(events)).collect();
        let over = std::mem::take(&mut self.over);
        // (Output that waited for a save longer than memory can hold.)
        let mut lost: Vec<(String, u64)> = self.sessions.iter_mut().filter_map(|s| Some((s.name.clone(), s.scrollback.take_lost())).filter(|(_, lost)| *lost > 0)).collect();
        if let Some(target) = &self.cfg.store {
            for (id, bytes) in target.lost.lock().unwrap().drain(..) {
                lost.extend(self.sessions.iter().find(|s| s.id == id).map(|s| (s.name.clone(), bytes)));
            }
        }
        for (name, lost) in lost {
            self.audit(&name, "server", &format!("history: {lost} bytes of output are not in the store (no save could be written while they came)"));
            // (The pages of that tab are told too: nothing goes unsaid.)
            if let Some(session) = self.sessions.iter_mut().find(|s| s.name == name) {
                session.broadcast(&Outbound::Text(format!(r#"{{"type":"history_lost","bytes":{lost}}}"#)));
            }
        }
        self.tidy_groups();
        let held = self.sessions.iter().filter(|s| s.held.is_some()).map(|s| s.id.clone()).collect();
        Snapshot { groups: self.groups.clone(), open, past: self.past.clone(), kept, held, over, last: false }
    }

    /// Ask for a save within [`PERSIST_DELAY`] (`schedulePersist`): output
    /// arrives in bursts, and one save covers a burst.
    fn schedule_persist(&mut self) {
        if self.restore_executed
            && !self.saves_blocked
            && self.guard.accepts_work()
            && self.cfg.store.is_some()
        {
            // (A later one can be due: `created::AGAIN`.)
            let soon = Instant::now() + PERSIST_DELAY;
            self.persist_due = Some(self.persist_due.map_or(soon, |due| due.min(soon)));
        }
    }

    /// When [`Core::persist_timer_fired`] wants to be called, if at all.
    pub fn persist_due(&self) -> Option<Instant> {
        self.persist_due
    }

    /// The delayed save is due.
    pub fn persist_timer_fired(&mut self) {
        self.persist_due = None;
        self.save_again();
    }

    fn session_mut(&mut self, id: &str) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    fn label_in_use(&self, n: u64) -> bool {
        let label = format!("shell-{n}");
        // A past session keeps its label and gets it back when reopened.
        self.sessions.iter().any(|s| s.name == label) || self.past.iter().any(|p| p.name == label)
    }

    /// An id no session has, open or past. Ids are how every later command
    /// and PTY event finds its session, so a short random id must not be
    /// issued twice.
    fn unused_id(&mut self) -> String {
        loop {
            let id = (self.id_source)();
            if !self.sessions.iter().any(|s| s.id == id) && !self.past.iter().any(|p| p.id == id) {
                return id;
            }
        }
    }

    /// Bring one session's working directory up to date from the operating
    /// system (`currentCwd` in `src/server.js`), where the PTY can tell —
    /// for a shell that does not report its directory itself (OSC 7). A
    /// change is announced to the attached clients like a reported one.
    /// Returns whether the directory changed.
    fn refresh_cwd(&mut self, index: usize) -> bool {
        let session = &mut self.sessions[index];
        if !session.alive {
            return false;
        }
        let Some(cwd) = session.pty.as_ref().and_then(PtyWorker::cwd) else { return false };
        // A directory whose name is not UTF-8 cannot be told to a client
        // or written to the store as it is, and a lossy copy would name a
        // DIFFERENT directory (a restore would start there, or fail): the
        // last directory that could be told stays.
        let Some(cwd) = cwd.to_str() else { return false };
        if cwd.is_empty() || cwd == session.cwd {
            return false;
        }
        let cwd = cwd.to_owned();
        session.cwd = cwd;
        let msg = Outbound::Text(json(&CwdMsg { kind: "cwd", cwd: &session.cwd }));
        session.broadcast(&msg);
        true
    }

    /// [`Core::refresh_cwd`] for every session; whether any changed.
    fn refresh_cwds(&mut self) -> bool {
        let mut changed = false;
        for index in 0..self.sessions.len() {
            changed |= self.refresh_cwd(index);
        }
        changed
    }

    /// The names of the profiles a tab can be opened with (`GET /profiles`).
    fn profile_names(&self) -> Vec<String> {
        self.cfg.profiles.iter().map(|p| p.name.clone()).collect()
    }

    /// Start a session's shell: the one of its profile, or — with none, or
    /// with one the config does not have — the shell of `+`.
    fn spawn_shell(&self, id: &str, generation: uuid::Uuid, cwd: &Path, launch: Option<&Launch>) -> std::io::Result<PtyWorker> {
        if self.ends.load(Ordering::Acquire) {
            return Err(std::io::Error::other("bt is to end"));
        }
        let shell = launch.map_or(&self.cfg.shell, |l| &l.profile.shell);
        let spec = SpawnSpec {
            program: shell.program.clone(),
            args: shell.args.clone(),
            cwd: cwd.to_path_buf(),
            // The session's id: a command line tool run inside this shell
            // can tell that it is in a session an update would end
            // (BT-004 FR-19).
            env: launch.into_iter().flat_map(|l| l.env.iter().cloned()).chain([
                ("TERM".to_string(), "xterm-256color".to_string()), (SESSION_ID_ENV.to_string(), id.to_string()),
            ]).collect(),
            unset: launch.map(|l| l.unset.clone()).unwrap_or_default(),
            cols: INITIAL_COLS,
            rows: INITIAL_ROWS,
        };
        let sink = self.pty_sink(id, generation);
        Ok(PtyWorker::start(self.backend.spawn_seat(id, generation, &spec, sink)?))
    }

    /// Where the PTY of a tab says what happens.
    fn pty_sink(&self, id: &str, generation: uuid::Uuid) -> crate::pty::EventSink {
        let events = self.events.clone();
        let id = id.to_string();
        let waiting = OutputWaiting::default();
        Box::new(move |event: PtyEvent| {
            let cmd = match event {
                PtyEvent::Output(data) => {
                    // (On the shell's reader thread: the shell waits with it.)
                    waiting.pause_for_room(OUTPUT_WAITING_BYTES, OUTPUT_WAITING_PAUSE);
                    Command::PtyOutput { id: id.clone(), generation, data: waiting.hold(data) }
                }
                PtyEvent::Kept(chunk) => {
                    // (On a thread of this process: the holder waits with it.)
                    waiting.pause_for_room(OUTPUT_WAITING_BYTES, OUTPUT_WAITING_PAUSE);
                    let chunk = *chunk;
                    Command::KeptOutput { id: id.clone(), generation, data: waiting.hold(chunk.bytes), end: Box::new(chunk.after), loss: chunk.loss }
                }
                PtyEvent::Exited => Command::PtyExited { id: id.clone(), generation },
                PtyEvent::NotStarted(why) => Command::PtyNotStarted { id: id.clone(), generation, why },
                PtyEvent::NotKept(_) => Command::PtyNotKept { id: id.clone(), generation },
            };
            let _ = events.send(cmd);
        })
    }

    /// Create a session (`createSession` in `src/server.js`). Returns its
    /// index, or the spawn error for a non-restored session.
    fn create_session(&mut self, mut new: NewSession) -> Result<usize, String> {
        if !self.accepts_work() {
            return Err(UPDATING_REFUSAL.to_string());
        }
        if new.restored.is_none() && new.profile.is_some() { self.reload_catalog(); }
        let launch = new.profile.as_ref().and_then(|p| self.resolve_profile(p));
        let interrupted = new.binding.as_ref().is_some_and(restart::requires_resume);
        let kept = new.kept.take().map(|now| if interrupted { now.interrupted() } else { now });
        let mut starts = self.starts();
        let due = kept.is_none() && !interrupted && new.restored.as_ref().is_none_or(|r| r.was_alive);
        let mut should_start = due && starts;
        let missing = launch.is_none() && matches!(new.profile, Some(Choice::Managed(_)));
        let mut profile_gone = None;
        if let Some(wanted) = new.profile.as_ref().filter(|_| launch.is_none()) {
            let name = match wanted {
                Choice::Config(n) | Choice::Named(n) => n.as_str(),
                _ => "invalid selection",
            };
            if new.restored.is_none() || missing && new.binding.is_none() {
                return Err(format!("{NO_SUCH_PROFILE}{name}"));
            }
            if !missing && should_start { profile_gone = Some(name.to_string()); }
        }
        let profile = launch.as_ref().map(|l| &l.profile);
        // Where another session is now (BT-003 FR-73): of a session that
        // is there, or not at all.
        let beside = match new.cwd_of.as_deref() {
            None => None,
            Some(other) => match self.sessions.iter().position(|s| s.id == other) {
                Some(index) => {
                    // Asked of the operating system now: a shell that says
                    // no OSC 7 may have moved since anybody asked for the
                    // list. (What the system cannot say, and a shell that
                    // has ended: the directory known last.)
                    if self.refresh_cwd(index) {
                        self.schedule_persist();
                    }
                    Some(self.sessions[index].cwd.clone())
                }
                None => return Err(format!("{NO_SUCH_SESSION}{other}")),
            },
        };
        // Accepted: the generation moves before the shell has started
        // (BT-004 FR-6).
        self.guard.creation_accepted();
        self.session_counter = self.session_counter.saturating_add(1);
        let name = match new.name.filter(|n| !n.is_empty()) {
            Some(name) => name,
            None => {
                // The counter is already past every label it adopted. A
                // label it did not adopt (a number beyond the adoption
                // range) can still be in the way: step over those, so a
                // generated label is never one a session already has.
                while self.session_counter < u64::MAX && self.label_in_use(self.session_counter) {
                    self.session_counter += 1;
                }
                format!("shell-{}", self.session_counter)
            }
        };
        // A restored label like shell-7 must not be reissued to a later
        // session, or two tabs would share a label.
        if let Some(n) = adoptable_label_number(&name) {
            self.session_counter = self.session_counter.max(n);
        }
        let id = match new.id {
            Some(id) => id,
            None => self.unused_id(),
        };
        if let Some(gone) = profile_gone {
            self.audit(&name, "server", &format!("profile {gone:?} is not in the config: the tab got the shell of + ({id})"));
        }
        let home = self.cfg.home.clone();
        // Where it was; else where the session it was asked to start beside
        // is; else where its profile starts; else where every tab starts.
        let start_cwd = new
            .cwd
            .or(beside)
            .map(PathBuf::from)
            .or_else(|| profile.as_ref().and_then(|p| p.cwd.clone()))
            .unwrap_or_else(|| home.clone());
        let shell = launch.as_ref();

        let mut generation = uuid::Uuid::new_v4();
        let mut pty = None;
        let mut no_shell = None;
        let mut cwd = start_cwd.clone();
        if !missing && should_start {
            let spawned = if new.restored.is_some() {
                stages::startup_timed("restore_shells", || self.spawn_shell(&id, generation, &start_cwd, shell))
            } else {
                self.spawn_shell(&id, generation, &start_cwd, shell)
            };
            match spawned {
                Ok(worker) => pty = Some(worker),
                Err(e) => {
                    // A restored session whose cwd vanished gets one retry
                    // in the home dir; if that fails too it restores as an
                    // exited entry rather than sinking the whole restore.
                    let mut why = e.to_string();
                    // (Asked to end only now: it is as if it had been before.)
                    let ends = new.restored.is_some() && self.ends.load(Ordering::Acquire);
                    if start_cwd != home && !ends {
                        generation = uuid::Uuid::new_v4();
                        match self.spawn_shell(&id, generation, &home, shell) {
                            Ok(worker) => {
                                pty = Some(worker);
                                cwd = home;
                            }
                            Err(e) => why = e.to_string(),
                        }
                    }
                    if new.restored.is_none() && pty.is_none() { return Err(format!("spawn shell failed: {e}")); }
                    no_shell = (pty.is_none() && !ends).then_some(why);
                    should_start &= !ends;
                    starts &= !ends;
                }
            }
        }

        let mut binding = match new.binding {
            Some(saved) if pty.is_some() => saved.applied(shell),
            Some(saved) => saved,
            None => Binding::initial(shell),
        };
        binding.profile_pending = interrupted || (should_start && pty.is_none() && binding.managed_id().is_some());
        if binding.profile_pending && !interrupted {
            let reason = self.pending_reason(&binding);
            binding.profile_pending_reason = Some(reason.into());
            self.audit(&id,"server",&format!("profile: start pending ({reason})"));
        }
        // (One that waits for its profile is resumed, and shown, as such.)
        let no_shell = no_shell.filter(|_| !binding.profile_pending);
        if let Some(why) = &no_shell {
            self.audit(&id, "server", &format!("could not start a shell: {why}"));
        }
        let mut session = Session {
            binding,
            generation,
            confirmation: uuid::Uuid::new_v4().to_string(),
            restarting: false,
            cast_revision: None,
            id,
            name,
            user_name: new.user_name,
            subtitle: new.subtitle.as_deref().and_then(sanitize_user_name),
            lock: new.lock,
            created_at: new.created_at.unwrap_or_else(now_rfc3339),
            alive: pty.is_some(),
            pty: None,
            kept: None,
            terminal: None,
            early: Some(Vec::new()),
            kept_said: false,
            held: None,
            lost_unsaid: 0,
            cwd: cwd.to_string_lossy().into_owned(),
            title: String::new(),
            // (Numbered apart from every number an earlier run of the
            // server gave out: the history that is restored still names those.)
            images: Images::numbered_apart(),
            profile: profile.map(|p| p.name.clone()).or_else(|| match &new.profile {
                Some(Choice::Managed(id)) => self.catalog.as_ref()?.deleted_name(id).map(str::to_owned),
                // (Whoever starts its shell looks for it, and says so.)
                Some(Choice::Config(name) | Choice::Named(name)) if !starts => Some(name.clone()),
                _ => None,
            }),
            pinned: false,
            color: None,
            group: String::new(),
            // (One that was found with its terminal: that is not known.)
            untouched: new.restored.is_none() && kept.is_none(),
            readers: Readers::default(),
            shown: false,
            unseen: false,
            bell: false,
            scrollback: History::default(),
            clients: Vec::new(),
            away: Vec::new(),
            escapes: 0,
            answered: BTreeSet::new(),
            asked_before: 0,
            again: None,
            shell_started: kept.is_none().then(Instant::now),
            restored_pending_seal: false,
            restored_replay: false,
            transcript: Transcript::default(),
            last_active: None,
            stopped_by_product: no_shell.is_some() || due && !starts,
            cwd_tracked: false,
            saved_to: None,
            disk_from: 0,
            adopt: None,
            size: (INITIAL_COLS, INITIAL_ROWS),
            sizes: Vec::new(),
        };
        session.scrollback.keep_unsaved(self.cfg.store.is_some());
        if let Some(worker) = pty {
            session.started(worker);
            // (The shell that was just started draws for this size.)
            session.sized(INITIAL_COLS, INITIAL_ROWS);
        }
        let fresh = new.restored.is_none() && kept.is_none();
        if let Some(now) = kept {
            self.go_on(&mut session, now, new.restored.take());
        }
        // (Of a history that is there and could not be read: memory has none
        // of it, and what comes goes on behind it, not over it.)
        let unread = |r: &Restored| r.on_disk.is_some_and(|d| !d.saved && d.start > 0);
        if let Some(restored) = new.restored.filter(|r| r.mark_empty || no_shell.is_some() || !r.scrollback.is_empty() || unread(r)) {
            // Replay the stored history, then mark where the old shell
            // ended: what follows the marker is the fresh shell's output.
            session.adopt = restored.adopt.map(Arc::new);
            let mut sb = restored.scrollback;
            let stored = sb.len();
            let suffix = match &no_shell {
                _ if session.binding.profile_pending || !starts => Vec::new(),
                Some(why) => no_shell_suffix(&sb, restored.marker, why, self.cfg.store.is_some()),
                None => (restored.marker)(&sb),
            };
            sb.reserve_exact(suffix.len());
            sb.extend_from_slice(&suffix);
            // (The marker is its end: nothing of it has to be read to
            // know where the next output starts.)
            let cap = self.cfg.scrollback_cap;
            let (history, saved_to, read) = stages::startup_timed("restore_cut", || restored_history(sb, stored, restored.on_disk, cap));
            if read {
                // (How many histories a start had to read for their cut.)
                stages::startup("restore_cut_read", 1);
            }
            session.scrollback = history;
            session.saved_to = saved_to;
            // The history on disk begins where the file does — or, with
            // no file yet, where memory's history does.
            session.disk_from = restored.on_disk.map_or(session.scrollback.base(), |d| d.from as usize);
            if let Some(to) = saved_to {
                session.scrollback.mark_saved(to);
            }
            session.scrollback.keep_unsaved(self.cfg.store.is_some());
            // A live restored session's marker sits at the end of the
            // replay, where the fresh shell's ConPTY resize repaint would
            // overwrite it; the first attach is told to seal the replay
            // into its scrollback (Issue #53).
            session.restored_pending_seal = session.alive;
            session.restored_replay = true;
            // The agent API reads the restored history as entry 1.
            let transcript_limit = self.cfg.scrollback_cap.saturating_mul(4);
            stages::startup_timed("restore_transcript", || session.transcript.seed(&session.scrollback, transcript_limit));
        }
        if session.terminal.is_none() {
            session.follow_program();
        }
        let made = session.id.clone();
        crate::log_debug!("session {made}: {}, {}", if fresh { "new" } else { "restored" }, if session.alive { "its shell started" } else { "no shell" });
        self.sessions.push(session);
        // A new session is saved at once. Restored ones are what the store
        // already holds.
        if fresh {
            // Its tab is in a group (Issue #258): the one that was asked
            // for, or the default group. (The restored ones are put where
            // the store has them, when all of them are there.)
            if let Some(group) = new.group.as_ref().and_then(|wanted| self.groups.iter_mut().find(|g| g.id == *wanted)) {
                group.sessions.push(made.clone());
            }
            self.tidy_groups();
            self.persist_now();
        }
        // (Its place among the sessions is the one its group gives it.)
        Ok(self.sessions.iter().position(|s| s.id == made).expect("the session was made"))
    }

    /// `POST /api/sessions`: a session nobody is attached to.
    #[cfg(test)]
    fn create(&mut self, name: Option<String>, profile: Option<Choice>, cwd_of: Option<String>) -> Result<SessionInfo, String> {
        self.create_in(name, None, profile, cwd_of, None)
    }

    /// … in the group `group` (`None`: the default group). A group that is
    /// not there is said: nothing is made.
    fn create_in(&mut self, name: Option<String>, subtitle: Option<String>, profile: Option<Choice>, cwd_of: Option<String>, group: Option<String>) -> Result<SessionInfo, String> {
        if let Some(wanted) = &group {
            self.tidy_groups();
            if !self.groups.iter().any(|g| g.id == *wanted) {
                return Err(format!("{NO_SUCH_GROUP}{wanted}"));
            }
        }
        let index = self.create_session(NewSession { name, subtitle, profile, cwd_of, group, ..Default::default() })?;
        Ok(self.sessions[index].info())
    }

    /// `POST /api/exec`: type `command` and Enter into the session.
    fn exec(&mut self, id: &str, expected_session: &str, expected_name: &str, command: &str, key: Option<&str>) -> ExecOutcome {
        let Some(session) = self.sessions.iter().find(|s| s.id == id) else { return ExecOutcome::NoSuchSession };
        if !self.accepts_work() {
            return ExecOutcome::Updating;
        }
        // Check and enqueue in one actor turn. A rename cannot interleave
        // between the comparison and the PTY write (BT-010 FR-16).
        if session.restarting || id != expected_session || session.user_name.as_deref().unwrap_or(&session.name) != expected_name {
            return ExecOutcome::TargetMismatch;
        }
        if session.pty.is_none() || !session.alive { return ExecOutcome::Exited };
        if !self.allow_input(session, key, "api") { return ExecOutcome::Locked; }
        if let Some(why) = session.input_held() { return ExecOutcome::Held(why); }
        self.audit(&session.name, "api", command);
        let outcome = ExecOutcome::Sent { session: session.id.clone(), seq: session.transcript.seq() };
        if let Some(session) = self.session_mut(id) {
            session.write(format!("{command}\r").into_bytes());
            session.input_activity();
        }
        self.typed_into(id);
        outcome
    }

    fn allow_input(&self, session: &Session, key: Option<&str>, via: &str) -> bool {
        let allowed = session.lock.as_ref().map_or(key.is_none(), |lock| lock.accepts(key));
        if !allowed { self.audit(&session.id, via, "lock denied input"); }
        allowed
    }

    /// Check the entire frame before writing any bytes. Ownership can change
    /// between frames, never between validation and a write in this actor turn.
    fn ws_input(&mut self, id: &str, client: u64, input: WsInput) {
        let Some(source) = self.sessions.iter().find(|s| s.id == id) else { return };
        let Some((_, tx)) = source.clients.iter().find(|(c, _)| *c == client) else { return };
        let targets = input.also.iter().filter(|other| *other != id);
        if source.restarting || source.binding.profile_pending || targets.clone().any(|other| {
            let target = self.sessions.iter().find(|s| s.id == *other);
            let expected = input.assignments.as_ref().and_then(|a| a.get(other));
            target.is_some_and(|s| s.restarting || !s.binding.accepts(expected)
                || input.cast_revisions.as_ref().is_some_and(|versions| versions.get(other) != s.cast_revision.as_ref()))
                || input.assignments.is_some() && !target.is_some_and(|s| s.alive)
        }) {
            let _ = tx.send(Outbound::Text(r#"{"type":"input-rejected","code":"assignment_mismatch"}"#.into()));
            return;
        }
        let allowed = |s: &Session| self.allow_input(s, input.keys.get(&s.id).map(String::as_str), "ws");
        let held = |s: &Session| s.input_held().is_some();
        if !source.takes_input_of(client) || targets.clone().filter_map(|other| self.sessions.iter().find(|s| s.id == *other)).any(held) {
            // (What a page says on its own is nothing to tell about.)
            if !input.auto {
                let _ = tx.send(Outbound::Text(r#"{"type":"input-rejected","code":"terminal_state"}"#.into()));
            }
            return;
        }
        if !allowed(source) || !targets.clone().filter_map(|other| self.sessions.iter().find(|s| s.id == *other)).all(allowed) {
            let _ = tx.send(Outbound::Text(r#"{"type":"input-rejected","code":"locked"}"#.into()));
            return;
        }
        if let Some(again) = self.session_mut(id).and_then(|s| s.again.as_mut()) {
            if let Some(asked) = input.asked {
                if !again.said.iter().any(|(said, _)| *said == asked) {
                    // (The newest is the one that somebody may wait for.)
                    if again.said.len() == ANSWERED_KEPT {
                        again.said.remove(0);
                    }
                    again.said.push((asked, input.data));
                }
                return;
            }
        }
        // (While input is refused, no question is used up.)
        if self.accepts_work() && input.asked.is_some_and(|asked| !self.session_mut(id).is_some_and(|s| s.first_to_answer(asked))) {
            return; // (Another page was first, or nobody waits for it.)
        }
        let Some(source) = self.sessions.iter().find(|s| s.id == id) else { return };
        if let Some(lines) = input.lines {
            let mut lines = lines.lock().unwrap();
            for (line, cast) in lines.feed_cast(&String::from_utf8_lossy(&input.data), !input.also.is_empty()) {
                self.audit(&source.name, if cast { "ws-cast" } else { "ws" }, &line);
            }
        }
        for other in targets {
            self.input(other, input.data.clone(), true);
        }
        self.input(id, input.data, !input.auto);
    }

    /// Input from an attached client. `typed`: somebody typed it (or
    /// pasted it, or pressed a button for it); not so for what the page
    /// says on its own.
    fn input(&mut self, id: &str, data: Vec<u8>, typed: bool) {
        if !self.accepts_work() {
            return; // Quiescing: input is refused (BT-004 FR-9)
        }
        let Some(session) = self.session_mut(id) else { return };
        if session.restarting { return; }
        if session.pty.is_none() { return; }
        session.write(data);
        session.input_activity();
        if typed {
            self.typed_into(id);
        }
    }

    /// Something was typed into the session, for the first time: from
    /// now on it is kept when its tab is closed (BT-003 FR-82). Saved at
    /// once — a restart must not take it for a session nobody used.
    fn typed_into(&mut self, id: &str) {
        let Some(session) = self.session_mut(id).filter(|s| s.untouched) else { return };
        session.untouched = false;
        self.persist_now();
    }

    /// `GET /api/transcript`: the plain text after entry `since`.
    ///
    /// A past session answers too (BT-006 FR-23, Issue #82): reading is
    /// all that is left of it, and an agent that typed `exit` wants the
    /// last output. Its kept history is ONE entry. Closed in this run, the
    /// entry is numbered one above everything the session had, so whatever
    /// `seq` the agent was given while the shell ran reads the history;
    /// after a restart it is entry 1, as a restored session's history is.
    fn whole(&self, id: &str) -> Option<WholeView> {
        let session = self.sessions.iter().find(|s| s.id == id)?;
        let unsaved = session.scrollback.unsaved_bytes();
        let mut memory = Vec::with_capacity(unsaved.len() + session.scrollback.len());
        memory.extend_from_slice(unsaved);
        memory.extend_from_slice(&session.scrollback);
        Some(WholeView {
            name: session.user_name.clone().unwrap_or_else(|| session.name.clone()),
            size: session.size,
            sizes: session.sizes.clone(),
            history: self.cfg.store.as_ref().map(|store| split::history_dir(&store.path)),
            memory_from: (session.scrollback.base() - unsaved.len()) as u64,
            memory,
        })
    }

    fn older(&self, id: &str, before: u64) -> Option<OlderView> {
        let store = self.cfg.store.as_ref()?;
        let session = self.sessions.iter().find(|s| s.id == id)?;
        // What memory holds, with what it let go and has not saved yet —
        // as far as it lies in front of `before`.
        let unsaved = session.scrollback.unsaved_bytes();
        let from = session.scrollback.base() - unsaved.len();
        let upto = (before as usize).clamp(from, session.scrollback.base() + session.scrollback.len());
        let mut memory = Vec::with_capacity(upto - from);
        memory.extend_from_slice(&unsaved[..unsaved.len().min(upto - from)]);
        if upto > session.scrollback.base() {
            memory.extend_from_slice(&session.scrollback[..upto - session.scrollback.base()]);
        }
        Some(OlderView { history: split::history_dir(&store.path), cap: self.cfg.scrollback_cap, memory_from: from as u64, memory })
    }

    /// The commands of an open tab numbered above `since` (BT-003 FR-71).
    /// A past session has none to tell of.
    fn commands(&self, id: &str, since: u64) -> Option<CommandsView> {
        let session = self.sessions.iter().find(|s| s.id == id)?;
        Some(CommandsView {
            session: session.id.clone(),
            name: session.name.clone(),
            alive: session.alive,
            integrated: session.readers.commands.integrated(),
            commands: session.readers.commands.view(since),
        })
    }

    fn transcript(&self, id: &str, since: f64) -> Option<TranscriptView> {
        if let Some(session) = self.sessions.iter().find(|s| s.id == id) {
            return Some(TranscriptView {
                session: session.id.clone(),
                name: session.name.clone(),
                seq: session.transcript.seq(),
                alive: session.alive,
                text: session.transcript.text_since(since),
            });
        }
        let past = self.past.iter().find(|p| p.id == id)?;
        let text = strip_ansi(&String::from_utf8_lossy(&self.past_history(past)));
        let seq = if text.is_empty() { 0 } else { self.past_seq.get(id).copied().unwrap_or(1) };
        Some(TranscriptView {
            session: past.id.clone(),
            name: past.name.clone(),
            seq,
            alive: false,
            text: if (seq as f64) > since { text } else { String::new() },
        })
    }

    /// The tab that a page asks for, or a new one: its place. `None`: the page
    /// was told why not.
    fn for_page(&mut self, target: AttachTarget, client: &ClientTx) -> Option<usize> {
        let error = |code: &str, message: &str| {
            let _ = client.send(Outbound::Text(json(&ErrorMsg { kind: "error", code, message })));
            let _ = client.send(Outbound::Close);
        };
        if self.stopped {
            // Let in just before the end of the serving. The page tries again.
            let _ = client.send(Outbound::Close);
            return None;
        }
        if !self.accepts_work() && matches!(target, AttachTarget::New { .. }) {
            // Not a failure of the session: the page tries again when the
            // update is through.
            error("updating", UPDATING_REFUSAL);
            return None;
        }
        Some(match target {
            AttachTarget::New { name, profile, cwd_of, group } => match self.create_session(NewSession { name, profile, cwd_of, group, ..Default::default() }) {
                Ok(index) => index,
                Err(message) => {
                    error("session_create_failed", &message);
                    return None;
                }
            },
            AttachTarget::Existing(id) => match self.sessions.iter().position(|s| s.id == id) {
                Some(index) => index,
                None => {
                    // The machine-readable code lets the client drop the
                    // dead id instead of retrying it forever.
                    error("no_such_session", "no such session");
                    return None;
                }
            },
        })
    }

    fn attach(&mut self, target: AttachTarget, client: ClientTx) -> Option<Attached> {
        let index = self.for_page(target, &client)?;
        self.next_client += 1;
        let client_id = self.next_client;
        // The hello carries the directory the shell is in now.
        if self.refresh_cwd(index) {
            self.schedule_persist();
        }
        if !self.attach_terminal(index, client_id) {
            self.greet(index, &client, None);
        }
        // The tab is shown: its marks go (BT-003 FR-68), and the pages
        // that list it are told. (This page lists the tabs as it attaches.)
        let session = &mut self.sessions[index];
        session.shown = true;
        let marked = std::mem::take(&mut session.unseen) | std::mem::take(&mut session.bell);
        let attached = Attached { session: session.id.clone(), name: session.name.clone(), client: client_id };
        if marked {
            self.broadcast_all(&Outbound::Text(TAB_MARKS_MSG.to_string()));
        }
        crate::log_debug!("session {}: client {client_id} attached", attached.session);
        self.sessions[index].clients.push((client_id, client));
        Some(attached)
    }

    /// The first a page is sent of a tab. `state`: where the state of its
    /// terminal belongs, which follows, and what is known of the history up
    /// to there.
    fn greet(&mut self, index: usize, client: &ClientTx, state: Option<(u64, &follow::About)>) {
        let machine = self.cfg.machine.clone();
        let session = &mut self.sessions[index];
        // What the page is sent of the history: what is kept, cut by the
        // replay's rule (BT-003 FR-41), with the screen a marker kept
        // (FR-42).
        let ((replay_from, replay), cut_ms) = stages::timed(|| match state {
            None => session.scrollback.replay_from(self.cfg.scrollback_cap),
            Some((at, _)) => session.history_to(at, self.cfg.scrollback_cap),
        });
        let steps = state.map(|(_, about)| follow::steps(about, replay_from as u64));
        // (What came since the state follows it: a page counts that itself.)
        let escapes = state.map_or(Some(session.escapes as i64), |(at, _)| session.escapes_at(at));
        // What the store holds in front of it. (With no store: nothing.)
        let history_from = if self.cfg.store.is_some() { session.disk_from.min(replay_from) } else { replay_from };
        let history_stopped = self.history_stopped;
        session.kept_said |= session.outlives();
        let _ = client.send_on_attach(Outbound::Text(json(&Hello {
            kind: "session",
            id: &session.id,
            name: &session.name,
            user_name: session.user_name.as_deref(),
            machine: &machine,
            alive: session.alive,
            held: session.held.as_deref(),
            restored: session.restored_replay,
            cwd: &session.cwd,
            // (What is sent, not what is kept: the page counts it.)
            replay_bytes: replay.len(),
            replay_from,
            history_from,
            history_stopped,
            escapes,
            starting: session.shell_started.is_some_and(|at| at.elapsed() < SHELL_STARTING),
            // (With frames left out, a page would give what was asked in front
            // of them, and answered, the name of something else. In front of a
            // state none are left out.)
            // (While output comes again, the server sorts out what is said.)
            answer_after: if session.again.is_some() { i64::from(i32::MIN) } else { session.scrollback.after_frames_left_out(self.cfg.scrollback_cap).filter(|_| state.is_none()).map_or(session.asked_before, |after| {
                session.asked_before.max(session.escapes as i64 - escapes_in(after) as i64)
            }) },
            cast: true,
            assignment: &session.binding.assignment,
            run: run_mark(session.generation),
            kept: session.outlives(),
            experiments: &self.experiments,
            terminal: steps.as_ref().map(|(first, _)| *first),
            input_held: session.input_held(),
            keeps: self.backend.keeps(),
            absence: self.absence.as_ref().filter(|absence| absence.is_news()),
        })));
        // Replay scrollback so a reattached tab restores its screen: as
        // one binary message.
        if let Some((_, steps)) = steps {
            // (The steps say where a program began below another.)
            session.restored_pending_seal = false;
            follow::replay(client, replay_from as u64, &replay, &steps);
        } else if !replay.is_empty() {
            if let Some(cut_ms) = cut_ms {
                stages::line(
                    "bt-replay",
                    crate::stage_fields![("session", session.id.as_str()), ("kept_bytes", session.scrollback.len()), ("replay_bytes", replay.len()), ("cut_ms", cut_ms)],
                );
            }
            let _ = client.send_on_attach(Outbound::Binary(replay));
            if session.restored_pending_seal {
                // First attach since the restore: the replay is complete.
                session.restored_pending_seal = false;
                let _ = client.send_on_attach(Outbound::Text(r#"{"type":"replay_end","restored":true}"#.to_string()));
            }
        }
        let lost = std::mem::take(&mut session.lost_unsaid);
        if lost > 0 {
            let _ = client.send_on_attach(Outbound::Text(format!(r#"{{"type":"history_lost","bytes":{lost}}}"#)));
        }
    }

    /// A client's connection broke and its place is kept (`viewing`
    /// false), or it has come back to it (true). While it is away it is
    /// not looking at its tab; back, it looks at it again: the tab's marks
    /// go (BT-003 FR-68).
    fn viewing(&mut self, id: &str, client: u64, viewing: bool) {
        let Some(session) = self.session_mut(id) else { return };
        if !session.clients.iter().any(|(c, _)| *c == client) {
            return;
        }
        session.away.retain(|c| *c != client);
        if !viewing {
            session.away.push(client);
            return;
        }
        if std::mem::take(&mut session.unseen) | std::mem::take(&mut session.bell) {
            self.broadcast_all(&Outbound::Text(TAB_MARKS_MSG.to_string()));
        }
        self.terminal_page_back(id, client);
    }

    fn pty_output(&mut self, id: &str, generation: uuid::Uuid, data: Vec<u8>, kept: Option<(Point, Option<Loss>, Waiting)>) {
        // Ignore console teardown (including OSC 7) once we have committed to stopping.
        if self.restart.as_ref().is_some_and(|r| r.stopping(generation)) { return; }
        let cap = self.cfg.scrollback_cap;
        let Some(session) = self.session_mut(id).filter(|s| s.generation == generation) else { return };
        if session.stopped_by_product {
            // The handover ended this shell after the final save. What a
            // console still writes while it is torn down (ConPTY repaints
            // and clears) is not part of the history that was saved: the
            // tab is restored — here or by the next version — from exactly
            // that.
            return;
        }
        // Its shell is there: it has what was typed.
        if session.kept.as_ref().is_some_and(|kept| kept.link.0.pid().is_some()) {
            session.early = Some(Vec::new());
        }
        // The images are lifted out first (BT-003 FR-80): the history, the
        // pages and the plain text get the short reference, not the data.
        // (A holder has done so already.)
        let came = kept.as_ref().map(|(end, loss, _)| (end.raw, loss.is_some()));
        let (mut lost, mut follows, mut to) = (0, None, 0);
        let data = match kept {
            None => session.images.lift(&data),
            Some((end, loss, waiting)) => {
                follows = Some(waiting);
                to = end.raw;
                let from = (session.scrollback.base() + session.scrollback.len()) as u64;
                if let Some(kept) = &mut session.kept {
                    // (Its holder may have taken its time over the start.)
                    if kept.place.as_ref().is_some_and(|(_, before)| before.out == 0) && session.shell_started.is_some() {
                        session.shell_started = Some(Instant::now());
                    }
                    if let (Some(loss), Some(again), Some((_, before))) = (&loss, &mut session.again, &kept.place) {
                        again.meets(loss, before.out);
                    }
                    // (Of a program that had not started yet nothing was known.)
                    let begins = kept.at.or((kept.started && kept.place.is_none()).then_some(0));
                    kept.at = match &loss {
                        Some(loss) => Some(loss.resume + data.len().saturating_sub(CLOSED.len()) as u64),
                        None => begins.map(|at| at + data.len() as u64),
                    };
                    kept.place = Some((kept.starts_at(from), end));
                }
                lost = loss.map_or(0, |loss| loss.resume - loss.from);
                data
            }
        };
        if lost > 0 {
            if session.clients.is_empty() {
                session.lost_unsaid += lost;
            }
            session.broadcast(&Outbound::Text(format!(r#"{{"type":"history_lost","bytes":{lost}}}"#)));
            let name = session.name.clone();
            self.audit(&name, "server", &format!("history: {lost} bytes of output are lost (more than could be kept while nobody took them)"));
            self.terminal_lost(id);
        }
        let open = self.accepts_work();
        if data.is_empty() {
            if let Some((raw, lost)) = came {
                if let Some(session) = self.session_mut(id) {
                    session.came_again(raw, &data, lost, open);
                }
            }
            self.terminal_comes_to(id, to);
            return; // (all of it is an image that has not ended yet)
        }
        let ends = self.ends.load(Ordering::Acquire);
        let Some(session) = self.session_mut(id) else { return };
        let read = session.readers.feed(&data);
        if let Some(cwd) = read.cwd {
            session.cwd_tracked = true;
            if cwd != session.cwd {
                session.cwd = cwd;
                let msg = Outbound::Text(json(&CwdMsg { kind: "cwd", cwd: &session.cwd }));
                session.broadcast(&msg);
            }
        }
        // (The title: pages read it in the list of the sessions.)
        if let Some(title) = read.title {
            session.title = title;
        }
        // What is kept of it (BT-003 FR-37), found from the new bytes:
        // the history is not read again (Issue #124).
        let at = session.end();
        session.scrollback.push(&data, cap);
        // (Nobody will ask for its state when bt is to end, and it is slower
        // than the output: that would wait for it.)
        if let (Some(terminal), Some(waiting), false) = (&session.terminal, follows, ends) {
            terminal.output(at, data.clone(), waiting);
        }
        // Keep at most ~4x scrollback of plain text.
        session.transcript.feed(&data, cap.saturating_mul(4));
        session.touch();
        let again = came.filter(|_| session.again.is_some()).map(|came| (came, data.clone()));
        session.broadcast(&Outbound::Binary(data));
        if let Some(((raw, lost), data)) = again {
            session.came_again(raw, &data, lost, open);
        }
        // Nobody is looking at a tab that was shown before: it is marked
        // (BT-003 FR-68). (The pages that are gone were dropped just now.)
        let mut news = false;
        if session.shown && !session.clients.iter().any(|(id, _)| !session.away.contains(id)) {
            news = !session.unseen || (read.rang && !session.bell);
            session.unseen = true;
            session.bell |= read.rang;
        }
        if news {
            self.broadcast_all(&Outbound::Text(TAB_MARKS_MSG.to_string()));
        }
        self.terminal_comes_to(id, to);
        self.schedule_persist();
    }

    /// A session's shell has ended. Who ended it decides what happens to
    /// the tab (BT-003 FR-32, FR-33):
    ///
    /// * the shell itself — the user's `exit`, the program finishing, a
    ///   crash: the tab is closed and the session becomes a past session,
    ///   exactly as with the tab's ×;
    /// * the product ([`Core::quiesce`]): the tab stays an open tab and is
    ///   restored with a fresh shell.
    ///
    /// A shell killed by close, kill or shutdown reports its end too, but
    /// its session is no longer in the list by then: nothing happens.
    fn pty_exited(&mut self, id: &str) {
        let Some(index) = self.sessions.iter().position(|s| s.id == id) else { return };
        let session = &mut self.sessions[index];
        if !session.alive {
            return;
        }
        if session.goes_on() && !self.guard.accepts_work() {
            // The next version finds that, with its last words (BT-003 FR-86).
            // Or this one goes on.
            self.ended.push(id.to_owned());
            return;
        }
        session.alive = false;
        let kept = session.kept.take();
        // The stream has ended: release the worker (and its thread) now
        // instead of holding it until the session is deleted.
        session.pty = None;
        // It had what was typed; or it cannot be said whether it did.
        session.early = match kept.as_ref().is_some_and(|kept| kept.link.0.pid().is_none()) && session.owes_input() {
            true => None,
            false => Some(Vec::new()),
        };
        // A shell that ends while a handover is under way was going to be
        // ended by it: its tab stays a tab, whoever was first.
        if session.stopped_by_product || !self.guard.accepts_work() {
            session.stopped_by_product = true;
            self.release(kept);
            // Still an open tab; saved as one that gets a shell again.
            self.persist_now();
            self.handover_shells_ended();
            return;
        }
        self.guard.process_exited();
        self.release(kept);
        self.terminal_ends(index);
        let session = &mut self.sessions[index];
        session.scrollback.append(EXIT_NOTE);
        session.broadcast(&Outbound::Binary(EXIT_NOTE.to_vec()));
        self.close_tab(index, ClosedBy::Exit);
    }

    /// The shell of an open tab did not come. (Where that is known at once, no
    /// tab is made, or it is held in the same way.)
    fn pty_not_started(&mut self, id: &str, why: &str) {
        let ends = self.ends.load(Ordering::Acquire);
        let Some(session) = self.session_mut(id).filter(|s| s.alive) else { return };
        // (bt is to end, and nothing is started for that: the tab stays one,
        // and has its shell at the next start.)
        session.stopped_by_product |= ends;
        if session.stopped_by_product || !self.guard.accepts_work() {
            return self.pty_exited(id);
        }
        let why: String = why.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        let note = format!("\r\n\x1b[33m[the shell could not be started: {why}]\x1b[0m\r\n");
        let cap = self.cfg.scrollback_cap;
        let Some(session) = self.session_mut(id) else { return };
        session.alive = false;
        session.pty = None;
        session.early = Some(Vec::new()); // (the tab says that no shell came)
        session.binding = restart::interrupted(session.binding.clone(), "spawn_failed");
        session.note(&note, cap);
        let kept = session.kept.take();
        self.release(kept);
        self.no_program(id);
        self.guard.process_exited();
        self.audit(id, "server", &format!("the shell could not be started: {why}"));
        self.persist_now();
        self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.to_string()));
    }

    /// The tab was open by the time it was known that nothing keeps its
    /// terminal. No program was started: it gets its shell without (BT-001
    /// FR-16).
    fn pty_not_kept(&mut self, id: &str) {
        let Some(index) = self.sessions.iter().position(|s| s.id == id && s.alive) else { return };
        self.sessions[index].stopped_by_product |= self.ends.load(Ordering::Acquire);
        if self.sessions[index].stopped_by_product || !self.guard.accepts_work() {
            // (An update is under way. If it is not applied, the shell that
            // comes then gets what was typed.)
            let early = self.sessions[index].early.take();
            self.pty_exited(id);
            self.sessions[index].early = early;
            return;
        }
        let cap = self.cfg.scrollback_cap;
        let session = &self.sessions[index];
        let cwd = PathBuf::from(&session.cwd);
        let launch = session.binding.choice(session.profile.as_deref()).and_then(|p| self.resolve_profile(&p));
        if session.binding.managed_id().is_some() && launch.is_none() {
            return self.pty_not_started(id, "its profile has changed");
        }
        // (A page that waits for the terminal's state waits for nothing.)
        self.terminal_ends(index);
        let mut generation = uuid::Uuid::new_v4();
        let mut there = true;
        let worker = self.spawn_shell(id, generation, &cwd, launch.as_ref()).or_else(|_| {
            there = false;
            generation = uuid::Uuid::new_v4(); // (each attempt is one of its own)
            self.spawn_shell(id, generation, &self.cfg.home, launch.as_ref())
        });
        match worker {
            Err(e) => self.pty_not_started(id, &e.to_string()),
            Ok(worker) => {
                let session = &mut self.sessions[index];
                let kept = session.kept.take();
                session.generation = generation;
                // (A page that knows this tab as one that goes on without
                // the server knows it by the shell that never started.)
                let said = std::mem::take(&mut session.kept_said);
                if said {
                    session.broadcast(&Outbound::Text(RENEWED_MSG.into()));
                }
                let (cols, rows) = session.size;
                worker.send(PtyOp::Resize(cols, rows));
                // (A command meant for another directory is not typed here.)
                let early = session.early.take().filter(|held| there || held.is_empty());
                session.shell_starts();
                session.started(worker);
                session.kept_said = said && session.outlives();
                session.pass_on(early, cap);
                session.follow_program();
                self.release(kept);
                self.persist_now();
            }
        }
    }

    /// Nothing more is wanted of a PTY that a holder keeps, once what the tab
    /// has of it is on disk: the holder and what it left go then.
    fn release(&mut self, kept: Option<KeptSeat>) {
        let Some(kept) = kept else { return };
        // (Without a save to come there is nothing to wait for. A final save
        // that is under way may fail, and others follow.)
        let to_come = self.restore_executed && !self.saves_blocked && self.guard.state() != GuardState::Saved;
        match &self.cfg.store {
            Some(_) if to_come => self.over.push(kept.link),
            Some(target) => target.release(vec![kept.link]),
            None => kept.link.0.release(),
        }
    }

    // Update membership before a save or an early return (including a
    // discarded untouched tab). Other pages refresh through tabs_moved.
    fn remove_tab(&mut self, index: usize) -> Session {
        self.opened_goes(index);
        let mut layout = self.layout();
        let mut session = self.sessions.remove(index);
        self.release(session.kept.take());
        self.guard.session_destroyed();
        let count = layout.groups.len();
        layout.without(&session.id);
        let removed_group = layout.groups.len() < count;
        self.hold(layout);
        if removed_group {
            self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.to_string()));
        }
        session
    }

    // The lock decision and the mutation run in one coordinator turn.
    fn act(&mut self, id: &str, key: Option<&str>, action: Action) -> Result<Outcome, Denied> {
        // Take a process snapshot only for operations that need it.
        let parents = std::cell::LazyCell::new(crate::update::process::Parents::now);
        self.act_with_children(id, key, action, &|pid| parents.has(pid))
    }

    fn act_with_children(
        &mut self, id: &str, key: Option<&str>, action: Action, has_child: &dyn Fn(u32) -> bool,
    ) -> Result<Outcome, Denied> {
        if !self.accepts_work() {
            return Err(Denied::Updating);
        }
        let live = self.sessions.iter().position(|s| s.id == id);
        let past = if live.is_none() { self.past.iter().position(|s| s.id == id) } else { None };
        let current = if let Some(at) = live {
            if matches!(action, Action::DeletePast | Action::Reopen { .. }) { return Err(Denied::Missing); }
            self.sessions[at].lock.as_ref()
        } else if let Some(at) = past {
            if !matches!(action, Action::DeletePast | Action::Reopen { .. } | Action::Release { .. } | Action::Takeover { .. }) {
                return Err(Denied::Missing);
            }
            self.past[at].lock.as_ref()
        } else {
            return Err(Denied::Missing);
        };
        let via = match action {
            Action::Acquire { api: true, .. } | Action::Release { api: true }
            | Action::Rename { api: true, .. } | Action::Close(Close::Api { .. }) | Action::Reopen { api: true } => "api",
            Action::Acquire { .. } | Action::Release { .. } | Action::Takeover { .. } => "ui",
            _ => "http",
        };
        let allowed = match &action {
            Action::Acquire { .. } => current.is_none() && key.is_none(),
            Action::Takeover { revision, .. } => current.is_some_and(|l| l.info.revision == *revision),
            Action::Release { .. } | Action::Close(Close::Api { close_running: true }) => current.is_some_and(|l| l.accepts(key)),
            _ => current.map_or(key.is_none(), |l| l.accepts(key)),
        };
        let label = action.label();
        if !allowed {
            self.audit(id, via, &format!("lock denied {label}"));
            return Err(Denied::Locked);
        }
        let lock_change = matches!(action, Action::Acquire { .. } | Action::Takeover { .. } | Action::Release { .. });
        if lock_change {
            let old = current.map(|l| l.info.owner.as_str());
            let reason = match &action { Action::Takeover { reason, .. } => reason.as_str(), _ => "" };
            let (lock, outcome) = match &action {
                Action::Acquire { owner, .. } | Action::Takeover { owner, .. } => {
                    let (lock, key) = Lock::issue(owner.clone());
                    let revision = lock.info.revision.clone();
                    (Some(lock), Outcome::Key(key, revision))
                }
                _ => (None, Outcome::Done),
            };
            let new = lock.as_ref().map(|l| l.info.owner.as_str());
            self.audit(id, via, &format!("lock {label} old={old:?} new={new:?} reason={reason:?}"));
            if let Some(at) = live {
                self.confirmations.lock_changed(id);
                self.restart_owner_changed(id);
                self.sessions[at].lock = lock;
                self.sessions[at].keep_lock();
            } else if let Some(at) = past {
                Arc::make_mut(&mut self.past[at]).lock = lock;
            }
            self.persist_now();
            self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.to_string()));
            return Ok(outcome);
        }
        if live.is_some_and(|at| self.sessions[at].restarting) { return Err(Denied::Updating); }
        // BT-003 FR-76. Check in this actor turn, after the current owner
        // and restart state, without relying on a prior HTTP listing.
        let guarded = matches!(action, Action::Kill(true)
            | Action::Close(Close::Ui { unless_running: true } | Close::Api { close_running: false }));
        if guarded && self.running_in(id, has_child) == Some(true) {
            return Err(Denied::Running);
        }
        if let Some(lock) = live.and_then(|at| self.sessions[at].lock.as_mut()) {
            lock.info.last_operation_at = now_rfc3339();
        }
        if matches!(action, Action::Kill(_) | Action::Close(_)) {
            // What may still run could not be ended (BT-003 FR-90).
            let unsure = self.sessions.iter().find(|s| s.id == id && s.kept.is_none());
            if let Some(why) = unsure.and_then(|s| s.held.as_ref()) {
                return Err(Denied::Shell(format!("the tab stays: {why}")));
            }
        }
        match action {
            Action::Kill(_) => { self.destroy(id); }
            Action::Close(mode) => {
                if self.sessions.iter().any(|s| s.id == id && s.untouched) {
                    self.keep_if_running(id, has_child);
                }
                self.close(id);
                if let Close::Api { close_running } = mode {
                    self.audit(id, "api", &format!("close close_running={close_running}"));
                }
            }
            Action::DeletePast => { self.delete_past(id); }
            Action::Reopen { api } => {
                let info = self.reopen(id).map_err(|e| match e {
                    ReopenError::NoSuchSession => Denied::Missing,
                    ReopenError::Updating => Denied::Updating,
                    ReopenError::Shell(message) => Denied::Shell(message),
                })?;
                if api { self.audit(id, "api", &format!("reopen new_id={}", info.id)); }
                return Ok(Outcome::Info(info));
            }
            Action::Rename { name, subtitle, api } => {
                let info = self.edit_labels(id, name, subtitle).map_err(|_| Denied::Missing)?;
                if api { self.audit(id, "api", "rename"); }
                return Ok(Outcome::Info(info));
            }
            _ => unreachable!("ownership change already handled"),
        }
        Ok(Outcome::Done)
    }

    /// Remove a session, close its clients and kill its shell.
    fn destroy(&mut self, id: &str) -> bool {
        if !self.accepts_work() {
            return false; // the set that was confirmed stays as it is
        }
        let Some(index) = self.sessions.iter().position(|s| s.id == id) else { return false };
        let mut session = self.remove_tab(index);
        // A killed session must not come back at the next start.
        self.persist_now();
        // A tab left open on a destroyed session would sit silent forever;
        // closing lets the client's recovery path take over.
        session.terminal = None; // (nobody waits for it any more)
        session.broadcast(&Outbound::Close);
        if let Some(pty) = session.pty.take() {
            pty.kill();
        }
        true
    }

    /// Whether a program runs in the session (BT-003 FR-76): its shell is
    /// alive and has a child process, as `has_child` tells of a process
    /// (the judgement of BT-004 FR-21). `None`: no such session.
    fn running_in(&self, id: &str, has_child: &dyn Fn(u32) -> bool) -> Option<bool> {
        let session = self.sessions.iter().find(|s| s.id == id)?;
        Some(session.alive && session.pty.as_ref().is_some_and(|pty| has_child(pty.pid())))
    }

    /// A session nothing was typed into, in which a program runs all the
    /// same — its profile's shell started one: what that program printed
    /// is kept when the tab is closed (BT-003 FR-82), as the page says
    /// when it asks before closing such a tab (FR-76).
    fn keep_if_running(&mut self, id: &str, has_child: &dyn Fn(u32) -> bool) {
        if self.running_in(id, has_child) == Some(true) {
            if let Some(session) = self.session_mut(id) {
                session.untouched = false;
            }
        }
    }

    /// Close a tab (BT-003 FR-23): end the shell if it is alive, close the
    /// attached clients, and keep the session — name, cwd, timestamps and
    /// the scrollback tail — as a past session. Saved at once.
    fn close(&mut self, id: &str) -> bool {
        if !self.accepts_work() {
            return false;
        }
        let Some(index) = self.sessions.iter().position(|s| s.id == id) else { return false };
        self.close_tab(index, ClosedBy::Tab);
        true
    }

    /// Move the session at `index` to the past sessions — or, when
    /// nothing was typed into it and its tab is closed, nowhere.
    fn close_tab(&mut self, index: usize, by: ClosedBy) {
        let mut session = self.remove_tab(index);
        crate::log_debug!("session {}: closed, {}", session.id, if by == ClosedBy::Exit { "its shell exited" } else { "its tab was closed" });
        self.record_closed(&mut session, by);
        self.persist_now();
        self.finish_closed(session, by);
    }

    fn record_closed(&mut self, session: &mut Session, by: ClosedBy) {
        // A new session nothing was typed into, closed by its tab: what it
        // holds is what its shell said when it started, and that is not
        // kept (BT-003 FR-82, Issue #248). A shell that ended by itself is
        // kept — what it said may be why it ended — and so is a history
        // that is more than a shell says at its start. So is a tab that has
        // no shell because none could be started: closing and reopening it
        // is what it tells its user to do (FR-92). (A tab whose shell the
        // product ended for a handover cannot be closed meanwhile.)
        let no_shell = !session.alive && session.stopped_by_product;
        let said = session.scrollback.base() + session.scrollback.len();
        #[cfg(test)]
        let said = if self.keep_untouched { usize::MAX } else { said };
        if by == ClosedBy::Tab && session.lock.is_none() && session.untouched && !no_shell && said <= UNTOUCHED_KEPT_FROM {
            self.audit(&session.name, "server", &format!("tab closed: nothing was typed, not kept as a past session ({})", session.id));
            return;
        }
        if by == ClosedBy::Exit {
            // Nobody asked for this tab to go: say where it went.
            self.audit(&session.name, "server", &format!("tab closed: the shell exited ({})", session.id));
        }
        self.past_seq.insert(session.id.clone(), session.transcript.seq() + 1);
        // With a store, the past session keeps the tab's whole history
        // (Issue #140): the tab's last save, and what memory holds of
        // the history as it is. Without one, what a store would keep.
        let closed = self.cfg.store.is_some().then(|| split::Closed { last: session.save(), disk_from: session.disk_from as u64 });
        let end = (session.scrollback.base() + session.scrollback.len()) as u64;
        let scrollback = match closed {
            Some(_) => session.scrollback.take(),
            None => cap_persist_scrollback(session.scrollback.take()),
        };
        self.past_sizes.insert(session.id.clone(), (end - scrollback.len() as u64, std::mem::take(&mut session.sizes)));
        self.past.push(Arc::new(PastRecord {
            binding: (session.binding != Binding::default()).then(|| session.binding.clone()),
            profile: session.profile.clone().filter(|_| session.binding.managed_id().is_none()),
            id: session.id.clone(),
            name: session.name.clone(),
            user_name: session.user_name.clone(),
            subtitle: session.subtitle.clone(),
            lock: session.lock.clone(),
            cwd: session.cwd.clone(),
            created_at: session.created_at.clone(),
            last_active_at: session.last_active.map(rfc3339),
            closed_at: now_rfc3339(),
            scrollback,
            on_disk: None,
            closed,
        }));
    }

    fn finish_closed(&mut self, mut session: Session, by: ClosedBy) {
        let reason = match by {
            ClosedBy::Tab => "tab",
            ClosedBy::Exit => "exit",
        };
        // The page is told why its socket closes, so it moves to another
        // tab instead of trying to get this session back.
        session.terminal = None; // (also one that waits for it)
        session.broadcast(&Outbound::Text(json(&ClosedMsg { kind: "closed", reason })));
        session.broadcast(&Outbound::Close);
        if by == ClosedBy::Exit {
            // The pages that were not looking at it see a tab go that
            // nobody closed: they are told which, and why (BT-003 FR-69).
            let name = session.user_name.as_deref().unwrap_or(&session.name);
            let msg = Outbound::Text(json(&TabEndedMsg { kind: "tab_ended", id: &session.id, name }));
            self.broadcast_all(&msg);
        }
        if let Some(pty) = session.pty.take() {
            pty.kill();
        }
    }

    /// Remove the past sessions that have outlived their retention at
    /// `now` (BT-003 FR-27). This discards kept history without the user
    /// asking, so each one is named in the audit log. Returns how many.
    fn expire_past(&mut self, now: chrono::DateTime<chrono::Utc>) -> usize {
        if !self.past.iter().any(|p| p.lock.is_none() && past_expired(&p.closed_at, now)) {
            return 0;
        }
        let (expired, kept): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.past).into_iter().partition(|p| p.lock.is_none() && past_expired(&p.closed_at, now));
        self.past = kept;
        for dropped in &expired {
            self.past_seq.remove(&dropped.id);
            self.past_sizes.remove(&dropped.id);
            let line = format!(
                "past session dropped ({}, closed {}): older than {PAST_RETENTION_DAYS} days",
                dropped.id, dropped.closed_at
            );
            crate::log_info!("{}: {line}", dropped.name);
            self.audit(&dropped.name, "server", &line);
        }
        expired.len()
    }

    /// End every live shell on the product's behalf and keep the tabs
    /// (BT-003 FR-33, Issue #81): the way an update handoff quiesces the
    /// sessions (BT-002 / BT-004). The shells' ends then do not close
    /// their tabs — each session stays an open tab, is saved as one, and
    /// gets a fresh shell at the next start, with the restore marker.
    ///
    /// A server stop needs none of this: [`Core::shutdown`] saves the open
    /// tabs first and then drops the sessions, so the ends of the shells
    /// it kills find no session.
    pub fn quiesce(&mut self) {
        for session in self.sessions.iter_mut().filter(|s| !s.goes_on() && !s.waits_with_input()) {
            if let Some(pty) = session.pty.take().filter(|_| session.alive) {
                session.stopped_by_product = true;
                pty.kill();
            }
        }
        self.persist_now();
    }

    /// `GET /past-sessions`: the most recently closed first.
    fn list_past(&self) -> PastList {
        let sessions = self
            .past
            .iter()
            .rev()
            .map(|p| PastInfo {
                id: p.id.clone(),
                name: p.name.clone(),
                user_name: p.user_name.clone(),
                subtitle: p.subtitle.clone(),
                lock: p.lock.as_ref().map(|l| l.info.clone()),
                created_at: p.created_at.clone(),
                last_active_at: p.last_active_at.clone(),
                closed_at: p.closed_at.clone(),
                cwd: p.cwd.clone(),
                bytes: p.bytes(),
            })
            .collect();
        PastList { retention_days: PAST_RETENTION_DAYS, sessions }
    }

    /// What the preview of the past session `id` is made of (BT-003
    /// FR-58). Nothing is read here: the history is read, and made into
    /// text, by whoever asked.
    fn past_preview(&self, id: &str) -> Option<crate::preview::Source> {
        let record = self.past.iter().find(|p| p.id == id)?.clone();
        let history = self.cfg.store.as_ref().map(|store| split::history_dir(&store.path));
        Some(crate::preview::Source { record, known: self.past_sizes.get(id).cloned(), history })
    }

    /// A past session's history, read from its file where that is where
    /// it is (BT-003 FR-49). One that cannot be read is empty, and the
    /// audit log says so: the session can still be reopened and deleted.
    fn past_history<'a>(&self, past: &'a PastRecord) -> std::borrow::Cow<'a, [u8]> {
        past.history().unwrap_or_else(|e| {
            let file = past.on_disk.as_ref().and_then(|on_disk| on_disk.file.file_name()).map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            let line = format!("session persistence: the history of a past session could not be read and is empty ({file}: {e})");
            crate::log_warn!("{line}");
            self.audit(&past.name, "server", &line);
            std::borrow::Cow::Owned(Vec::new())
        })
    }

    /// Reopen a past session (BT-003 FR-25): its history, the reopen
    /// marker on a line of its own, and a fresh shell, as a new tab. The
    /// name, user name, cwd and creation time carry over. The id does not:
    /// events of the shell that was killed at close may still be on their
    /// way, addressed to the old id, and must find no session.
    fn reopen(&mut self, id: &str) -> Result<SessionInfo, ReopenError> {
        if !self.accepts_work() {
            return Err(ReopenError::Updating);
        }
        let position = self.past.iter().position(|p| p.id == id).ok_or(ReopenError::NoSuchSession)?;
        let record = self.past[position].clone();
        // Reopen replays saved history, but launches a new shell outside the
        // startup restore batch. Never reuse a cached managed environment.
        if record.binding.as_ref().and_then(Binding::managed_id).is_some() {
            self.reload_catalog();
        }
        let text = |s: &str| Some(s.to_string()).filter(|s| !s.is_empty());
        // Where the store has the session's whole history (Issue #140),
        // what is read is its end — what memory held when the tab was
        // closed — and the file goes on as the new tab's. (A history
        // that cannot be read is empty, and its file is not taken over.)
        let adopt = |closed: Option<split::Closed>| Some(split::Adopt { past_id: record.id.clone(), closed });
        let readable = record.on_disk.is_none() || record.history().is_ok();
        let (on_disk, adopt) = match (&record.on_disk, &record.closed) {
            (Some(disk), _) if readable => (Some(OnDisk { start: disk.start, saved: true, alt_entry: disk.alt_entry, held_end: disk.held_end, from: disk.from }), adopt(None)),
            (None, Some(closed)) => {
                let last = &closed.last;
                (Some(OnDisk { start: last.start, saved: true, alt_entry: last.alt_entry, held_end: last.held_end, from: closed.disk_from }), adopt(Some(closed.clone())))
            }
            _ => (None, None),
        };
        let mut lock = record.lock.clone();
        if let Some(lock) = &mut lock { lock.info.last_operation_at = now_rfc3339(); }
        let new = NewSession {
            profile: record.binding.clone().unwrap_or_default().choice(record.profile.as_deref()),
            binding: None,
            name: Some(record.name.clone()),
            id: None,
            user_name: record.user_name.clone(),
            subtitle: record.subtitle.clone(),
            lock,
            cwd: text(&record.cwd),
            cwd_of: None,
            group: None,
            created_at: text(&record.created_at),
            kept: None,
            restored: Some(Restored {
                scrollback: self.past_history(&record).into_owned(),
                on_disk,
                was_alive: true,
                marker: reopen_suffix,
                mark_empty: true,
                adopt,
            }),
        };
        // The session gets its own label back: no label number is used up.
        let counter = self.session_counter;
        let created = self.create_session(new);
        self.session_counter = counter;
        let index = created.map_err(ReopenError::Shell)?;
        if !self.sessions[index].alive {
            // No shell: it stays what it was, a past session.
            self.sessions.remove(index);
            return Err(ReopenError::Shell("could not start a shell".to_string()));
        }
        self.past.remove(position);
        self.past_seq.remove(id);
        self.past_sizes.remove(id);
        // A reopen uses the restore path, but is not part of a startup
        // batch. Place it now, even without a store. Its group may put
        // it before another tab, so the old index no longer identifies it.
        let reopened = self.sessions[index].id.clone();
        self.tidy_groups();
        self.persist_now();
        Ok(self.sessions.iter().find(|s| s.id == reopened).expect("reopened session").info())
    }

    /// Remove a past session for good (BT-003 FR-26) — the one operation
    /// that discards a session's history on request.
    fn delete_past(&mut self, id: &str) -> bool {
        let Some(position) = self.past.iter().position(|p| p.id == id) else { return false };
        let deleted = self.past.remove(position);
        self.past_seq.remove(id);
        self.past_sizes.remove(id);
        self.audit(&deleted.name, "server", &format!("past session deleted ({})", deleted.id));
        self.persist_now();
        true
    }

    /// Destroy every session. Every shell has been killed when this
    /// returns — the caller exits the process right after. The kill does
    /// not go through the PTY worker's queue, so a worker stuck in a write
    /// to a shell that stopped reading cannot hold it up or prevent it.
    ///
    /// The final snapshot is taken BEFORE the sessions are destroyed, so a
    /// restart restores them; the destroys themselves save nothing (they
    /// would replace it with an empty list). The caller must let the disk
    /// thread finish before the process exits.
    fn shutdown(&mut self) {
        let left = self.backend.has_left();
        self.opened_end();
        #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
        if let Some(target) = &self.cfg.store {
            crate::supervisor::save_probe::begin(&target.disk);
        }
        // The end of every program is asked for before that save, and does not
        // depend on it (BT-005 FR-21). Neither does it depend on what the tabs
        // look like in the middle of an update that was not handed over.
        let quitting = !left && self.backend.quit();
        if quitting && self.guard.state() != GuardState::Running {
            // The pages wait for no next version, and what ended on its own
            // meanwhile is over.
            self.guard.resume();
            self.ended_meanwhile();
            self.broadcast_all(&Outbound::Text(RESUMED_MSG.to_string()));
        }
        let handing_over = self.guard.state() == GuardState::Saved;
        if let Some(target) = self.cfg.store.as_ref().filter(|_| quitting) {
            // (One from before this may be waiting for some as well.)
            target.quits.store(true, Ordering::Release);
        }
        self.persist_now();
        if quitting {
            crate::update::build::die_at("quit:saving");
        }
        self.persist_due = None;
        let mut shells = Vec::new();
        // The end of a handover: the sessions are saved as open tabs and
        // the next version restores them. The pages are told that this is
        // an update, right before the close (BT-002 FR-32).
        for mut session in std::mem::take(&mut self.sessions) {
            // (Saved: a page that waits hears why at once.)
            let knows = session.kept_said | session.is_waited_for();
            session.terminal = None;
            if handing_over {
                session.broadcast(&Outbound::Text(UPDATING_MSG.to_string()));
            } else {
                // Attached clients see why the session ended, then the close.
                session.broadcast(&Outbound::Binary(SERVER_STOPPED_NOTE.to_vec()));
                if quitting && knows {
                    session.broadcast(&Outbound::Text(RENEWED_MSG.into()));
                }
                if self.backend.starts() {
                    self.audit(&session.name, "server", "session closed: server stopped");
                }
            }
            session.broadcast(&Outbound::Close);
            if let Some(pty) = session.pty.take().filter(|_| !(left && session.goes_on())) {
                pty.kill();
                shells.push(pty);
            }
        }
        // (A holder may go only when the save that names its place is over:
        // that would otherwise write a place that nobody has any more.)
        if let Some(target) = self.cfg.store.as_ref().filter(|_| shells.iter().any(|pty| pty.retained().is_some())) {
            target.disk.flush();
        }
        if quitting {
            self.backend.quit_saved(self.final_save_outcome());
        }
        // Every shell has been told to go; now wait until each IS gone.
        // The process exits right after this, and where a kill is a
        // request with a forced end after a grace period (POSIX) nothing
        // would be left to force it. The periods run side by side: all the
        // kills were made above.
        for pty in &shells {
            pty.end();
        }
        for note in self.backend.settle() {
            crate::log_warn!("{note}");
            self.audit("server", "server", &note);
        }
    }

    /// `None`: they end with the server.
    fn running(&self) -> Option<Running> {
        if !self.backend.keeps_on() {
            return None;
        }
        // (Of one that is held it is not known that it has ended.
        // One between two shells gets its new one.)
        let runs = self.sessions.iter().filter(|s| s.alive || s.held.is_some() || s.restarting);
        Some(if self.restore_executed { Running::Tabs(runs.count()) } else { Running::Unknown })
    }

    /// Whether anybody is served who could ask for something. (A request that
    /// was let in before the end of the serving can come after it.)
    fn accepts_work(&self) -> bool {
        self.guard.accepts_work() && !self.stopped
    }

    /// The tabs stay as they are, and what their programs say is taken and
    /// saved as before (BT-005 FR-19). Only the pages go.
    fn stop_serving(&mut self) -> Option<bool> {
        if !self.guard.accepts_work() {
            return None;
        }
        // (A page that waits for its new tab gets to know which one it is, or
        // it would ask for another one later.)
        self.opened_end();
        self.stopped = true;
        for session in &mut self.sessions {
            // (Also to one that waits for the terminal's state.)
            for (_, page) in session.clients.drain(..) {
                let _ = page.send(Outbound::Close);
            }
            session.away.clear();
        }
        self.audit("server", "server", "server stopped: its terminals go on");
        self.persist_now();
        Some(self.restore_executed)
    }

    fn serve_again(&mut self, cfg: CoreConfig) {
        // (Whether the sessions are saved, and where, is settled when they
        // are taken up.)
        self.cfg = CoreConfig { store: self.cfg.store.take(), ..cfg };
        self.stopped = false;
        self.reload_catalog();
        self.audit("server", "server", "server started again: its terminals went on");
    }

    /// What became of the save that was just made. Waits for it.
    fn final_save_outcome(&self) -> Save {
        let Some(target) = self.cfg.store.as_ref().filter(|_| self.restore_executed && !self.saves_blocked) else {
            return Save::NotKept;
        };
        target.disk.flush();
        if target.whole.load(Ordering::Acquire) { Save::Done } else { Save::Failed }
    }

    fn list(&mut self) -> Vec<SessionInfo> {
        // Each entry carries the directory its shell is in now.
        if self.refresh_cwds() {
            self.schedule_persist();
        }
        // In the order of the tabs (BT-003 FR-59): the order the sessions
        // are held in. A new tab is the last one; a tab is where it was
        // moved to ([`Core::move_tab`]). (A store written before tabs
        // could be moved is put in the order such a version listed it in —
        // by `created_at` — when it is restored: FR-62.)
        self.sessions.iter().map(Session::info).collect()
    }

    /// The tabs and their groups as they are: every tab in a group
    /// (one in none yet — a new one — in the default group).
    fn layout(&self) -> Layout {
        let pins = self.sessions.iter().filter(|s| s.pinned).map(|s| s.id.clone()).collect();
        Layout::with_pins(self.sessions.iter().map(|s| s.id.clone()).collect(), self.groups.clone(), pins)
    }

    /// Hold the row `layout`: the sessions in its order, and its groups.
    fn hold(&mut self, layout: Layout) {
        let place = |id: &str| layout.order.iter().position(|s| s == id).unwrap_or(usize::MAX);
        self.sessions.sort_by_key(|s| place(&s.id)); // stable
        for session in &mut self.sessions {
            session.pinned = layout.is_pinned(&session.id);
            session.group = layout.group_of(&session.id).unwrap_or(tabs::DEFAULT_GROUP).to_string();
        }
        self.groups = layout.groups;
    }

    /// The groups as the sessions that are there leave them: without the
    /// tabs that were closed, with every tab in one, and the default group
    /// among them (BT-003 FR-63, FR-83).
    fn tidy_groups(&mut self) {
        let layout = self.layout();
        self.hold(layout);
    }

    /// A person chose the tab of `id` in a page (Issue #258): its group
    /// remembers it as the one looked at last. Saved at once; no page
    /// is told (what a page shows does not change by it).
    fn activate(&mut self, id: &str) -> Result<(), MoveError> {
        if !self.accepts_work() {
            return Err(MoveError::Updating);
        }
        let mut layout = self.layout();
        if layout.activate(id)? {
            self.hold(layout);
        }
        // (Saved also when the group remembered it already: a save that
        // did not reach the disk is made again by the choice said again.)
        self.persist_now();
        Ok(())
    }

    /// Change the row with `change`, if the product takes work: saved at
    /// once, and every attached page is told (BT-003 FR-61), when it
    /// changed anything.
    fn change_row<T>(&mut self, change: impl FnOnce(&mut Layout) -> Result<T, tabs::Refused>) -> Result<T, MoveError> {
        if !self.accepts_work() {
            // (The final save of a handover is what the next version
            // reads — BT-004 FR-11: a row changed now would be lost.)
            return Err(MoveError::Updating);
        }
        let was = self.layout();
        let mut layout = was.clone();
        let answer = change(&mut layout)?;
        if layout != was {
            self.hold(layout);
            self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.to_string()));
            self.persist_now();
        }
        Ok(answer)
    }

    /// Move the tab of the session `id` to in front of the tab of
    /// `before` — `None`: to the end (BT-003 FR-60) — and into the group
    /// `into` (FR-65). Only the row changes: no session, no shell and no
    /// history is touched. Saved at once, and every attached page is told,
    /// so that the tabs of another page follow. The answer is the list as
    /// it is then.
    fn move_tab(&mut self, id: &str, before: Option<&str>, into: tabs::Into) -> Result<Vec<SessionInfo>, MoveError> {
        self.change_row(|row| row.move_tab(id, before, into))?;
        Ok(self.list())
    }

    /// The groups of tabs, in the order of the row (BT-003 FR-63).
    fn list_groups(&mut self) -> Vec<Group> {
        self.tidy_groups();
        self.groups.clone()
    }

    /// Put the tabs `sessions` into a new group (BT-003 FR-64).
    fn create_group(&mut self, name: &str, color: Option<&str>, sessions: &[String]) -> Result<Group, MoveError> {
        let mut id = random_session_id();
        while self.groups.iter().any(|g| g.id == id) {
            id = random_session_id();
        }
        self.change_row(|row| row.group(id, name, color, sessions))
    }

    fn edit_group(&mut self, id: &str, name: Option<&str>, color: Option<&str>, collapsed: Option<bool>) -> Result<Group, MoveError> {
        self.change_row(|row| row.edit(id, name, color, collapsed))
    }

    /// Move the group `id` to in front of the group `before_group` — or of
    /// the group the tab `before` is in; neither: to the end.
    fn move_group(&mut self, id: &str, before: Option<&str>, before_group: Option<&str>) -> Result<Vec<SessionInfo>, MoveError> {
        self.change_row(|row| {
            let place = match (before_group, before) {
                (Some(group), _) => Some(group.to_string()),
                (None, Some(tab)) => Some(row.group_of(tab).ok_or(tabs::Refused::NoSuchPlace)?.to_string()),
                (None, None) => None,
            };
            row.move_group(id, place.as_deref())
        })?;
        Ok(self.list())
    }

    /// Pin the tab of the session `id` or unpin it, and give it a colour
    /// of its own or take it away (BT-003 FR-77, FR-78) — `None`: as it
    /// is. Only the row changes: no session, no shell and no history is
    /// touched. Saved at once, and every attached page is told (once),
    /// when anything changed. The answer is the tab as it is then.
    fn mark_tab(&mut self, id: &str, pinned: Option<bool>, color: Option<Option<String>>) -> Result<SessionInfo, MoveError> {
        if !self.accepts_work() {
            return Err(MoveError::Updating);
        }
        if !self.sessions.iter().any(|s| s.id == id) {
            return Err(MoveError::NoSuchTab);
        }
        if let Some(Some(color)) = &color {
            if !tabs::COLORS.contains(&color.as_str()) {
                return Err(MoveError::Invalid);
            }
        }
        let was = self.layout();
        let mut layout = was.clone();
        if let Some(on) = pinned {
            layout.pin(id, on)?;
        }
        let mut changed = layout != was;
        if changed {
            self.hold(layout);
        }
        let session = self.sessions.iter_mut().find(|s| s.id == id).expect("the tab is there");
        if let Some(color) = color {
            if session.color != color {
                session.color = color;
                changed = true;
            }
        }
        let info = session.info();
        if changed {
            self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.to_string()));
            self.persist_now();
        }
        Ok(info)
    }

    #[cfg(test)]
    fn rename(&mut self, id: &str, name: Option<String>) -> Option<SessionInfo> {
        self.edit_labels(id, Some(name), None).ok()
    }

    // An omitted field stays as it was. A supplied null or blank clears it.
    fn edit_labels(&mut self, id: &str, name: Option<Option<String>>, subtitle: Option<Option<String>>) -> Result<SessionInfo, MoveError> {
        // The successor restores the final snapshot. A later edit would be lost.
        if !self.accepts_work() {
            return Err(MoveError::Updating);
        }
        let index = self.sessions.iter().position(|s| s.id == id).ok_or(MoveError::NoSuchTab)?;
        self.refresh_cwd(index);
        let session = &mut self.sessions[index];
        if let Some(name) = name {
            session.user_name = name.as_deref().and_then(sanitize_user_name);
        }
        if let Some(subtitle) = subtitle {
            session.subtitle = subtitle.as_deref().and_then(sanitize_user_name);
        }
        // Tell attached clients so their tab titles follow immediately.
        let msg = Outbound::Text(json(&RenamedMsg { kind: "renamed", user_name: session.user_name.as_deref() }));
        session.broadcast(&msg);
        let info = session.info();
        self.persist_now();
        Ok(info)
    }

    /// The restore at start, executed (BT-003 FR-7, FR-20): move an
    /// unusable store aside, recreate the planned sessions, record the
    /// outcome in the audit log (always — Issue #61: with a detached start
    /// the console is gone, and the log is the only place a failed or
    /// partial restore can be diagnosed from), and only then allow saves.
    ///
    /// Runs once: a second call does nothing. Returns how many sessions
    /// were recreated.
    pub fn execute_startup_restore(&mut self, reading: Option<StoreReading>) -> usize {
        if self.restore_executed {
            return 0;
        }
        let mut restored = 0;
        self.reload_catalog();
        let mut migrate = false;
        let mut kept = HashMap::new();
        if reading.is_none() {
            kept = self.left_by_the_former_host(None);
        }
        if let Some(reading) = reading {
            let report = |core: &Core, line: store::OutcomeLine| {
                if line.problem {
                    crate::log_warn!("{}", line.text);
                } else {
                    crate::log_info!("{}", line.text);
                }
                core.audit("server", "server", &line.text);
            };
            // The store was read before the listener was bound. A file
            // that looked unusable then is read again before it is moved
            // aside: a store another process was just replacing (a
            // previous instance finishing its last save) must not be
            // quarantined on the strength of what it was a moment ago.
            let mut reading = if reading.needs_quarantine { store::read_store(&reading.path) } else { reading };
            // Before anything can be saved over it.
            let quarantined_to =
                if reading.needs_quarantine { store::quarantine_store(&reading.unusable, chrono::Utc::now()) } else { None };
            if let Some(line) = store::load_failure_line(&reading, quarantined_to.as_deref()) {
                report(self, line);
            }
            if reading.needs_quarantine && quarantined_to.is_none() {
                self.saves_blocked = true;
                self.backend.pause_saving();
                report(self, store::saves_off_line());
            }
            for line in store::history_problem_lines(&reading) {
                report(self, line);
            }
            kept = self.left_by_the_former_host(Some(&reading));
            // (Taken, not copied: the histories are in memory once.)
            let plan = std::mem::take(&mut reading.plan);
            self.recovery = recovery::Recovery::read(&reading.path, &plan, reading.source != store::Source::None);
            if let Some(message) = self.recovery.diagnostic() {
                self.audit("server", "server", message);
            }
            let planned = plan.sessions.len();
            let on_disk = std::mem::take(&mut reading.on_disk);
            self.restored_bindings = std::mem::take(&mut reading.bindings);
            self.restored_profiles = std::mem::take(&mut reading.profiles);
            restored = stages::startup_timed("restore", || self.execute_restore_from(plan, &on_disk, reading.tab_order, &mut kept));
            self.restored_profiles.clear();
            // The groups the store names, as far as their tabs came back.
            // A store from before every tab was in a group (Issue #258)
            // is kept as it was, beside the one that is written from now on.
            if let Some(line) = store::keep_before_default_group(&reading) {
                report(self, line);
            }
            self.groups = std::mem::take(&mut reading.groups);
            // The pinned tabs, and the colours the tabs have of their own (BT-003 FR-79).
            for id in std::mem::take(&mut reading.untouched) {
                if let Some(session) = self.sessions.iter_mut().find(|s| s.id == id) {
                    session.untouched = true;
                }
            }
            for (id, (pinned, color)) in std::mem::take(&mut reading.tab_marks) {
                if let Some(session) = self.sessions.iter_mut().find(|s| s.id == id) {
                    session.pinned = pinned;
                    session.color = color.filter(|c| tabs::COLORS.contains(&c.as_str()));
                }
            }
            self.tidy_groups();
            self.tidy_groups();
            report(self, store::restored_line(&reading, planned, restored));
            if let Some(line) = store::past_kept_line(self.past.len()) {
                report(self, line);
            }
            // What was read from `sessions.json` is written in the split
            // layout at once; the file stays as it is (BT-003 FR-45).
            if !self.saves_blocked {
                if let Some(target) = &self.cfg.store {
                    target.begin(reading.one.clone(), reading.split_set_aside);
                }
                if reading.layout == store::Layout::One && reading.source != store::Source::None {
                    if let Some(line) = store::migrated_line(&reading) {
                        report(self, line);
                    }
                    migrate = true;
                }
            }
        }
        let found = self.sessions.iter().any(|s| s.kept.is_some()) || !kept.is_empty();
        self.left_over(kept);
        self.note_absence();
        self.tidy_groups();
        self.restore_executed = true;
        if !self.saves_blocked && self.cfg.store.is_some() { self.prune_deleted_profiles(); }
        stages::startup_at("restored");
        stages::startup_done();
        // Past sessions that outlived their retention while the server was
        // not running go now, and the store is saved without them.
        if self.expire_past(chrono::Utc::now()) > 0 || migrate || found {
            self.persist_now();
        }
        restored
    }

    /// Recreate the sessions of a plan — the open tabs: start the shells
    /// and append the markers — and take over its past sessions, which get
    /// no shell and no marker. Returns how many sessions were recreated.
    #[cfg(test)]
    fn execute_restore(&mut self, plan: RestorePlan) -> usize {
        // (As a store that does not say the order of its tabs.)
        self.execute_restore_from(plan, &[], false, &mut HashMap::new())
    }

    /// [`Core::execute_restore`]… `on_disk`: where the store holds each
    /// session of the plan (empty: nowhere that a save could add to).
    /// `tab_order`: the plan's sessions are in the order of the tabs.
    fn execute_restore_from(&mut self, plan: RestorePlan, on_disk: &[OnDisk], tab_order: bool, kept: &mut HashMap<String, kept::KeptNow>) -> usize {
        // The past sessions first: a label one of them holds must not be
        // generated for a new session (reopening gives it back), and its
        // id must not be issued again.
        for StoredPast { id, name, user_name, subtitle, lock, cwd, created_at, last_active_at, closed_at, scrollback, on_disk } in plan.past {
            if self.past.iter().any(|p| p.id == id) || plan.sessions.iter().any(|s| s.id == id) {
                continue;
            }
            if let Some(n) = adoptable_label_number(&name) {
                self.session_counter = self.session_counter.max(n);
            }
            self.past.push(Arc::new(PastRecord {
                binding: self.restored_bindings.remove(&id),
                profile: self.restored_profiles.remove(&id),
                id,
                name,
                user_name,
                subtitle,
                lock,
                cwd: cwd.unwrap_or_default(),
                created_at: created_at.unwrap_or_default(),
                last_active_at,
                // Retention counts from the close. A record without a
                // readable close time is counted from now, so it does not
                // stay for ever.
                closed_at: closed_at
                    .filter(|t| chrono::DateTime::parse_from_rfc3339(t).is_ok())
                    .unwrap_or_else(now_rfc3339),
                scrollback,
                on_disk,
                closed: None,
            }));
        }
        let mut restored = 0;
        for (at, StoredSession { id, name, user_name, subtitle, lock, cwd, created_at, alive, scrollback }) in plan.sessions.into_iter().enumerate() {
            if self.sessions.iter().any(|s| s.id == id) {
                continue;
            }
            let on_disk = on_disk.get(at).copied();
            let left = kept.remove(&id).and_then(|now| if alive { Some(now) } else { now.over() });
            let mut binding = self.restored_bindings.remove(&id);
            if let Some(reason) = self.recovery.reason(&id).filter(|_| alive) {
                let mut saved = binding.unwrap_or_default();
                if saved.profile_ref.is_none() {
                    saved.profile_ref = self.restored_profiles.get(&id).cloned().map(runtime::Reference::Config);
                }
                binding = Some(restart::interrupted(saved,reason));
            }
            let new = NewSession {
                profile: binding.clone().unwrap_or_default().choice(self.restored_profiles.remove(&id).as_deref()),
                binding,
                name: Some(name),
                kept: left,
                id: Some(id),
                user_name,
                subtitle,
                lock,
                cwd,
                cwd_of: None,
                group: None,
                created_at,
                restored: Some(Restored { scrollback, on_disk, was_alive: alive, marker: restore_suffix, mark_empty: false, adopt: None }),
            };
            if let Ok(index) = self.create_session(new) {
                restored += 1;
                // A session that was alive and got no shell comes back as
                // exited until the next start (BT-003 FR-92). Say so: the
                // audit log is where a partial restore is diagnosed from.
                let session = &self.sessions[index];
                if alive && !session.alive && !session.binding.profile_pending && session.held.is_none() && self.starts() {
                    let line = format!(
                        "session persistence: could not start a shell for {} ({}); restored as exited",
                        session.name, session.id
                    );
                    crate::log_warn!("{line}");
                    self.audit("server", "server", &line);
                }
            }
        }
        if !tab_order {
            // A store written before tabs could be moved (BT-003 FR-62):
            // such a version listed the sessions by the `created_at` TEXT,
            // whatever their order in the store (not chronological across
            // differing UTC offsets: it is what was shown). The tabs are
            // where they were; from here on the order is the one held.
            self.sessions.sort_by(|a, b| a.created_at.cmp(&b.created_at)); // stable
        }
        restored
    }

    /// Handle one command. Returns `false` once the actor should stop.
    pub fn handle(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::Attach { target: target @ AttachTarget::Existing(_), client, reply } => {
                let _ = reply.send(self.attach(target, client));
            }
            Command::Attach { target, client, reply } => match self.opening(|core| core.for_page(target, &client).ok_or(())) {
                Ok(index) => {
                    let id = self.sessions[index].id.clone();
                    self.opened(&id, created::Asked::Page(client, reply));
                }
                Err(()) => drop(reply.send(None)),
            },
            Command::Opened { id, saved } => self.opened_answer(&id, saved),
            Command::Detach { session, client } => {
                if let Some(s) = self.session_mut(&session) {
                    s.clients.retain(|(id, _)| *id != client);
                    s.away.retain(|id| *id != client);
                }
                self.terminal_left(&session, client);
            }
            Command::Viewing { session, client, viewing } => self.viewing(&session, client, viewing),
            Command::WsInput { session, client, input } => self.ws_input(&session, client, input),
            Command::Resize { session, cols, rows } => {
                if cols > 0 && rows > 0 {
                    let mut changed = false;
                    if let Some(s) = self.session_mut(&session) {
                        // (A session without a shell has no console to
                        // draw for: its history was drawn at the size
                        // it had.)
                        if let Some(pty) = s.pty.as_ref() {
                            pty.send(PtyOp::Resize(cols, rows));
                            changed = s.size != (cols, rows) && s.terminal.is_some();
                            s.sized(cols, rows);
                        }
                    }
                    if changed {
                        // (The next host has to know what it is printed at.)
                        self.schedule_persist();
                    }
                }
            }
            Command::PageList { reply } => {
                // Decide in the same actor turn as the snapshot. Resume may
                // already have run when the HTTP task reads this reply.
                let _ = reply.send(self.accepts_work().then(|| self.list()));
            }
            Command::SessionCounts { reply } => {
                let _ = reply.send((self.sessions.len(), self.sessions.iter().filter(|s| s.alive).count()));
            }
            Command::List { reply } => {
                let _ = reply.send(self.list());
            }
            Command::Act { id, key, action: action @ Action::Reopen { .. }, reply } => {
                match self.opening(|core| core.act(&id, key.as_deref(), action)) {
                    Ok(Outcome::Info(info)) => self.opened(&info.id, created::Asked::Reopen(reply)),
                    other => drop(reply.send(other)),
                }
            }
            Command::Act { id, key, action, reply } => {
                let _ = reply.send(self.act(&id, key.as_deref(), action));
            }
            Command::ListPast { reply } => {
                let _ = reply.send(self.list_past());
            }
            Command::PastPreview { id, reply } => {
                let _ = reply.send(self.past_preview(&id));
            }
            Command::MarkTab { id, pinned, color, reply } => {
                let _ = reply.send(self.mark_tab(&id, pinned, color));
            }
            Command::MoveTab { id, before, into, reply } => {
                let _ = reply.send(self.move_tab(&id, before.as_deref(), into));
            }
            Command::Groups { reply } => {
                let _ = reply.send(self.list_groups());
            }
            Command::GroupCreate { name, color, sessions, reply } => {
                let _ = reply.send(self.create_group(&name, color.as_deref(), &sessions));
            }
            Command::GroupEdit { id, name, color, collapsed, reply } => {
                let _ = reply.send(self.edit_group(&id, name.as_deref(), color.as_deref(), collapsed));
            }
            Command::GroupAction { id, op, reply } => {
                let _ = reply.send(self.group_action(&id, op));
            }
            Command::GroupMove { id, before, before_group, reply } => {
                let _ = reply.send(self.move_group(&id, before.as_deref(), before_group.as_deref()));
            }
            Command::Activate { id, reply } => {
                let _ = reply.send(self.activate(&id));
            }
            Command::ExecuteRestore { reading, reply } => {
                let _ = reply.send(self.execute_startup_restore(reading));
            }
            Command::Create { name, subtitle, profile, cwd_of, group, reply } => {
                match self.opening(|core| core.create_in(name, subtitle, profile, cwd_of, group)) {
                    Ok(info) => self.opened(&info.id, created::Asked::Api(reply)),
                    Err(e) => drop(reply.send(Err(e))),
                }
            }
            Command::Image { session, image, reply } => {
                let Some(session) = self.sessions.iter().find(|s| s.id == session) else {
                    let _ = reply.send(None);
                    return true;
                };
                match (session.images.get(image).cloned(), &session.kept) {
                    // (The holder has it: a request that may take its time.)
                    (None, Some(kept)) => {
                        let link = kept.link.clone();
                        std::thread::spawn(move || reply.send(link.0.image(image)));
                    }
                    (found, _) => drop(reply.send(found)),
                }
            }
            Command::Profiles { reply } => {
                let _ = reply.send(self.profile_names());
            }
            Command::Exec { session, expected_session, expected_name, expected_assignment, command, key, reply } => {
                let mismatch = self.sessions.iter().find(|s| s.id == session).is_some_and(|s| !s.binding.accepts(expected_assignment.as_ref()));
                let _ = reply.send(if mismatch { ExecOutcome::TargetMismatch } else { self.exec(&session, &expected_session, &expected_name, &command, key.as_deref()) });
            }
            Command::StillAttached { id, client, reply } => {
                let _ = reply.send(self.sessions.iter().any(|s| s.id == id && s.clients.iter().any(|(c, _)| *c == client)));
            }
            Command::Manage { op, body, key, reply } => {
                if op == "/profiles/restart" && body["preview"] != true {
                    self.begin_restart(body, key.as_deref(), reply);
                } else {
                    let _ = reply.send(self.manage(&op, body, key.as_deref()));
                }
            }
            Command::Transcript { session, since, reply } => {
                let _ = reply.send(self.transcript(&session, since));
            }
            Command::Commands { session, since, reply } => {
                let _ = reply.send(self.commands(&session, since));
            }
            Command::Older { session, before, reply } => {
                let _ = reply.send(self.older(&session, before));
            }
            Command::Whole { session, reply } => {
                let _ = reply.send(self.whole(&session));
            }
            Command::RestartSaved { generation, saved } => self.restart_saved(generation, saved),
            Command::RestartOverdue { generation } => self.restart_overdue(generation),
            Command::RestartFree { generation, gone } => self.restart_free(generation, gone),
            Command::PtyOutput { id, generation, data } => {
                self.pty_output(&id, generation, data.take(), None);
            }
            Command::KeptOutput { id, generation, data, end, loss } => {
                let (data, waiting) = data.opened();
                self.pty_output(&id, generation, data, Some((*end, loss, waiting)));
            }
            Command::TerminalNow { session, clients, turn, now } => self.terminal_now(&session, clients, turn, now.map(|now| *now)),
            Command::TerminalLate { session } => {
                if self.session_mut(&session).is_some_and(|s| s.terminal.is_some()) {
                    self.schedule_persist();
                }
            }
            Command::TerminalBehind { session } => self.terminal_comes_to(&session, u64::MAX),
            Command::Kept { reply } => {
                let kept = |s: &Session| Some((s.id.clone(), s.kept.as_ref().filter(|_| s.alive)?.link.clone()));
                let saved = self.cfg.store.is_some();
                let _ = reply.send(self.sessions.iter().filter(|_| saved).filter_map(kept).collect());
            }
            Command::Behind { ends, reply } => {
                let _ = reply.send(ends.iter().any(|(id, end)| end.is_some_and(|end| self.not_taken(id, end) > 0)));
            }
            Command::TerminalKnown { session } => self.terminal_known(&session),
            Command::TerminalAnswer { session, client, case, state } => self.terminal_answer(&session, client, case, state),
            Command::TerminalReset { session, client, key } => self.terminal_reset(&session, client, key),
            Command::PtyExited { id, generation } => {
                if self.sessions.iter().any(|s| s.id == id && s.generation == generation) && !self.restart_exited(&id) {
                    self.pty_exited(&id);
                }
            }
            Command::PtyNotStarted { id, generation, why } => {
                if self.sessions.iter().any(|s| s.id == id && s.generation == generation) && !self.restart_exited(&id) {
                    self.pty_not_started(&id, &why);
                }
            }
            Command::PtyNotKept { id, generation } => {
                if self.sessions.iter().any(|s| s.id == id && s.generation == generation) && !self.restart_exited(&id) {
                    self.pty_not_kept(&id);
                }
            }
            Command::UpdateTicket { reply } => {
                let _ = reply.send(self.ticket());
            }
            Command::UpdateProceed { token, reply } => self.update_proceed(token.as_ref(), reply),
            Command::TellPages { text } => self.broadcast_all(&Outbound::Text(text)),
            Command::Experiments { on } => self.set_experiments(on),
            Command::FinalSaved { saved } => self.final_saved(saved),
            Command::UpdateResume { reply } => {
                self.update_resume();
                let _ = reply.send(());
            }
            Command::UpdateTabs { reply } => {
                let _ = reply.send(self.handed_tabs());
            }
            Command::UpdateDisconnect { reply } => {
                for session in &mut self.sessions {
                    // (A page that waits for the terminal hears it too. What
                    // follows the output stays: the update may still fail.)
                    for (_, page) in session.clients.drain(..) {
                        page.send(Outbound::Text(UPDATING_MSG.to_string()));
                        page.send(Outbound::Close);
                    }
                }
                let _ = reply.send(());
            }
            Command::StopServing { reply } => {
                let _ = reply.send(self.stop_serving());
            }
            Command::ServeAgain { cfg, reply } => {
                self.serve_again(*cfg);
                let _ = reply.send(());
            }
            Command::Abandon { reply } => {
                let _ = reply.send(());
                return false;
            }
            Command::Save { reply } => {
                self.persist_now();
                let _ = reply.send(self.final_save_outcome());
            }
            Command::Shutdown { ends, reply } => {
                self.say_what_is_missing(&ends);
                self.shutdown();
                let _ = reply.send(());
                return false;
            }
        }
        true
    }
}

/// The handle handlers hold. Cheap to clone; every method is a message.
#[derive(Clone)]
pub struct Coordinator {
    tx: mpsc::UnboundedSender<Command>,
    updating: Arc<AtomicBool>,
    ends: Arc<AtomicBool>,
    running: watch::Receiver<Option<Running>>,
}

impl Coordinator {
    /// Start the actor on the current runtime.
    pub fn start(cfg: CoreConfig, backend: Arc<dyn PtyBackend>) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut core = Core::new(cfg, backend, tx.clone());
        let (updating, ends) = (core.updating_flag(), core.ends.clone());
        let (tell, running) = watch::channel(core.running());
        tokio::spawn(async move {
            loop {
                // Commands, and the delayed save when one is pending.
                let due = core.persist_due().map(tokio::time::Instant::from_std);
                let overdue = core.opened_due().map(tokio::time::Instant::from_std);
                let cmd = tokio::select! {
                    cmd = rx.recv() => cmd,
                    _ = async { tokio::time::sleep_until(due.unwrap()).await }, if due.is_some() => {
                        core.persist_timer_fired();
                        continue;
                    }
                    _ = async { tokio::time::sleep_until(overdue.unwrap()).await }, if overdue.is_some() => {
                        core.opened_overdue();
                        continue;
                    }
                };
                let Some(cmd) = cmd else { break };
                if !core.handle(cmd) {
                    break;
                }
                let now = core.running();
                tell.send_if_modified(|was| std::mem::replace(was, now) != now);
            }
        });
        Coordinator { tx, updating, ends, running }
    }

    /// The terminals that go on without the server, as their number changes.
    /// `None`, and that for good: they end with it.
    pub fn running(&self) -> watch::Receiver<Option<Running>> {
        self.running.clone()
    }

    /// See [`Command::StopServing`]. Only where the terminals can go on.
    pub async fn stop_serving(&self) -> Option<bool> {
        self.ask(|reply| Command::StopServing { reply }).await.flatten()
    }

    pub async fn serve_again(&self, cfg: CoreConfig) {
        self.ask(|reply| Command::ServeAgain { cfg: Box::new(cfg), reply }).await;
    }

    /// Only one that never executed the restore: it has no terminals.
    pub async fn abandon(&self) {
        self.ask(|reply| Command::Abandon { reply }).await;
    }

    /// bt is to end, and [`Coordinator::shutdown`] follows: no tab gets a
    /// shell any more, also in a restore that is under way. What is kept is
    /// still taken up, so that the last save has it (BT-002 FR-49).
    pub fn ends(&self) {
        self.ends.store(true, Ordering::Release);
    }

    /// An update handover is under way: creations and input are refused.
    pub fn updating(&self) -> bool {
        self.updating.load(Ordering::Acquire)
    }

    /// A request to apply an update: the ticket. `None`: the server is
    /// stopping.
    pub async fn update_ticket(&self) -> Option<Ticket> {
        self.ask(|reply| Command::UpdateTicket { reply }).await
    }

    /// Send `text` to every attached page.
    pub fn tell_pages(&self, text: String) {
        self.send(Command::TellPages { text });
    }

    /// These experiments are on from now on: every page is told.
    pub fn set_experiments(&self, on: Vec<&'static str>) {
        self.send(Command::Experiments { on });
    }

    /// Go on — with a ticket: only if the sessions are still the ones it
    /// lists; without: with the sessions there are. Answers when the
    /// sessions are saved and their shells have ended — or with why not.
    pub async fn update_proceed(&self, token: Option<Token>) -> HandoverStep {
        self.ask(|reply| Command::UpdateProceed { token, reply }).await.unwrap_or(HandoverStep::AlreadyUnderWay)
    }

    /// The handover did not happen: take up service again.
    pub async fn update_resume(&self) {
        self.ask(|reply| Command::UpdateResume { reply }).await;
    }

    /// Tell every attached page that this is an update, and close its
    /// connection (BT-002 FR-32).
    pub async fn update_disconnect(&self) {
        self.ask(|reply| Command::UpdateDisconnect { reply }).await;
    }

    /// See [`HandedTab`].
    pub async fn update_tabs(&self) -> Vec<HandedTab> {
        self.ask(|reply| Command::UpdateTabs { reply }).await.unwrap_or_default()
    }

    fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }

    async fn ask<T>(&self, make: impl FnOnce(oneshot::Sender<T>) -> Command) -> Option<T> {
        let (reply, rx) = oneshot::channel();
        self.send(make(reply));
        rx.await.ok()
    }

    pub async fn attach(&self, target: AttachTarget, client: ClientTx) -> Option<Attached> {
        self.ask(|reply| Command::Attach { target, client, reply }).await.flatten()
    }

    pub fn detach(&self, session: String, client: u64) {
        self.send(Command::Detach { session, client });
    }

    /// See [`Command::Viewing`].
    pub fn viewing(&self, session: String, client: u64, viewing: bool) {
        self.send(Command::Viewing { session, client, viewing });
    }

    pub fn ws_input(&self, attached: &Attached, input: WsInput) {
        self.send(Command::WsInput { session: attached.session.clone(), client: attached.client, input });
    }

    /// See [`Command::TerminalAnswer`].
    pub fn terminal_answer(&self, attached: &Attached, case: u64, state: String) {
        self.send(Command::TerminalAnswer { session: attached.session.clone(), client: attached.client, case, state: follow::theirs(&state) });
    }
    pub fn terminal_reset(&self, attached: &Attached, key: Option<String>) {
        self.send(Command::TerminalReset { session: attached.session.clone(), client: attached.client, key });
    }

    pub fn resize(&self, session: String, cols: u16, rows: u16) {
        self.send(Command::Resize { session, cols, rows });
    }

    pub async fn list(&self) -> Vec<SessionInfo> {
        self.list_if_answered().await.unwrap_or_default()
    }

    /// `None`: nobody answers — which is not the same as no sessions.
    pub async fn list_if_answered(&self) -> Option<Vec<SessionInfo>> {
        self.ask(|reply| Command::List { reply }).await
    }

    /// See [`Command::SessionCounts`]. `None`: the server is stopping.
    pub async fn session_counts(&self) -> Option<(usize, usize)> {
        self.ask(|reply| Command::SessionCounts { reply }).await
    }

    /// None keeps the page's last tab list while shells are replaced.
    pub async fn page_list(&self) -> Option<Vec<SessionInfo>> {
        self.ask(|reply| Command::PageList { reply }).await.flatten()
    }

    pub async fn act(&self, id: String, key: Option<String>, action: Action) -> Result<Outcome, Denied> {
        self.ask(|reply| Command::Act { id, key, action, reply }).await.unwrap_or(Err(Denied::Updating))
    }

    pub async fn list_past(&self) -> PastList {
        self.ask(|reply| Command::ListPast { reply }).await.unwrap_or_default()
    }

    /// What the preview of a past session is made of. `None`: no such
    /// past session.
    pub async fn past_preview(&self, id: String) -> Option<crate::preview::Source> {
        self.ask(|reply| Command::PastPreview { id, reply }).await.flatten()
    }

    /// Pin a tab or unpin it, give it a colour of its own or take it away
    /// (BT-003 FR-77, FR-78); `None`: as it is. The answer is the tab.
    pub async fn mark_tab(&self, id: String, pinned: Option<bool>, color: Option<Option<String>>) -> Result<SessionInfo, MoveError> {
        self.ask(|reply| Command::MarkTab { id, pinned, color, reply }).await.unwrap_or(Err(MoveError::Updating))
    }

    /// Move the tab of `id` to in front of the tab of `before` (`None`:
    /// to the end). The answer is the list as it is then.
    pub async fn move_tab(&self, id: String, before: Option<String>, into: crate::tabs::Into) -> Result<Vec<SessionInfo>, MoveError> {
        self.ask(|reply| Command::MoveTab { id, before, into, reply }).await.unwrap_or(Err(MoveError::Updating))
    }

    /// The groups of tabs, in the order of the row.
    pub async fn groups(&self) -> Vec<Group> {
        self.ask(|reply| Command::Groups { reply }).await.unwrap_or_default()
    }

    pub async fn create_group(&self, name: String, color: Option<String>, sessions: Vec<String>) -> Result<Group, MoveError> {
        self.ask(|reply| Command::GroupCreate { name, color, sessions, reply }).await.unwrap_or(Err(MoveError::Updating))
    }

    pub async fn edit_group(&self, id: String, name: Option<String>, color: Option<String>, collapsed: Option<bool>) -> Result<Group, MoveError> {
        self.ask(|reply| Command::GroupEdit { id, name, color, collapsed, reply }).await.unwrap_or(Err(MoveError::Updating))
    }

    pub async fn move_group(&self, id: String, before: Option<String>, before_group: Option<String>) -> Result<Vec<SessionInfo>, MoveError> {
        self.ask(|reply| Command::GroupMove { id, before, before_group, reply }).await.unwrap_or(Err(MoveError::Updating))
    }

    /// A person chose the tab of `id` in a page: its group remembers it.
    pub async fn activate(&self, id: String) -> Result<(), MoveError> {
        self.ask(|reply| Command::Activate { id, reply }).await.unwrap_or(Err(MoveError::Updating))
    }

    /// Queue the restore at start and return at once; the receiver answers
    /// when it has been executed. Queued before the server starts serving,
    /// it is ahead of every command a client can cause.
    pub fn begin_restore(&self, reading: Option<StoreReading>) -> oneshot::Receiver<usize> {
        let (reply, done) = oneshot::channel();
        self.send(Command::ExecuteRestore { reading, reply });
        done
    }

    pub async fn create(&self, name: Option<String>, subtitle: Option<String>, profile: Option<Choice>, cwd_of: Option<String>, group: Option<String>) -> Result<SessionInfo, String> {
        self.ask(|reply| Command::Create { name, subtitle, profile, cwd_of, group, reply })
            .await
            .unwrap_or_else(|| Err("the server is shutting down".to_string()))
    }

    /// Image `image` of the session (BT-003 FR-80); `None`: it is not kept.
    pub async fn image(&self, session: String, image: u64) -> Option<Image> {
        self.ask(|reply| Command::Image { session, image, reply }).await.flatten()
    }

    pub async fn still_attached(&self, id: String, client: u64) -> bool {
        self.ask(|reply| Command::StillAttached { id, client, reply }).await.unwrap_or(false)
    }

    pub async fn manage(&self, op: String, body: Json, key: Option<String>) -> profile_actions::Result {
        self.ask(|reply| Command::Manage { op, body, key, reply }).await.unwrap_or(Err(crate::profiles::Error::Unavailable))
    }

    pub async fn profiles(&self) -> Vec<String> {
        self.ask(|reply| Command::Profiles { reply }).await.unwrap_or_default()
    }

    pub async fn exec(&self, session: String, expected_session: String, expected_name: String, expected_assignment: Option<Json>, command: String, key: Option<String>) -> ExecOutcome {
        self.ask(|reply| Command::Exec { session, expected_session, expected_name, expected_assignment, command, key, reply }).await.unwrap_or(ExecOutcome::NoSuchSession)
    }

    pub async fn commands(&self, session: String, since: u64) -> Option<CommandsView> {
        self.ask(|reply| Command::Commands { session, since, reply }).await.flatten()
    }

    pub async fn transcript(&self, session: String, since: f64) -> Option<TranscriptView> {
        self.ask(|reply| Command::Transcript { session, since, reply }).await.flatten()
    }

    /// What is needed to read the part of a session's history that ends
    /// at `before` from the store. `None`: no such session, or no store.
    pub async fn older(&self, session: String, before: u64) -> Option<OlderView> {
        self.ask(|reply| Command::Older { session, before, reply }).await.flatten()
    }

    /// What is needed to read a session's whole history. `None`: no such
    /// session.
    pub async fn whole(&self, session: String) -> Option<WholeView> {
        self.ask(|reply| Command::Whole { session, reply }).await.flatten()
    }

    /// Save now, and wait for what becomes of it.
    pub async fn save(&self) -> Option<Save> {
        self.ask(|reply| Command::Save { reply }).await
    }

    /// What the holders have by now, and no tab yet: all that was put out
    /// while nobody took it, between two servers or in an update that did not
    /// happen. Nobody has it once they go (BT-005 FR-21). Returned: up to where
    /// each has it, if it said.
    async fn catch_up(&self) -> Vec<(String, Option<u64>)> {
        // (After a restore that is under way: its time does not count.)
        let kept = self.ask(|reply| Command::Kept { reply }).await.unwrap_or_default();
        let until = tokio::time::Instant::now() + CATCHES_UP;
        // Side by side: one that does not answer must not keep the others.
        let looks: Vec<_> = kept
            .into_iter()
            .map(|(id, link)| (id, tokio::task::spawn_blocking(move || link.0.reaches())))
            .collect();
        let mut ends = Vec::new();
        for (id, look) in looks {
            let end = tokio::time::timeout_at(until, look).await;
            ends.push((id, end.ok().and_then(|end| end.ok()?.ok())));
        }
        // (An answer can take long as well, behind the output of others.)
        let behind = || self.ask(|reply| Command::Behind { ends: ends.clone(), reply });
        while let Ok(Some(true)) = tokio::time::timeout_at(until, behind()).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        ends
    }

    /// Destroy every session and stop the actor.
    pub async fn shutdown(&self) {
        let ends = match self.ends.load(Ordering::Acquire) {
            true => self.catch_up().await,
            false => Vec::new(),
        };
        self.ask(|reply| Command::Shutdown { ends, reply }).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::{EventSink, Pty};
    use crate::restore::{plan_restore, reopen_suffix, REOPEN_BOUNDARY, RESTORE_BOUNDARY};
    use crate::store::Record;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// One fake PTY the backend handed out.
    struct FakeSpawn {
        spec: SpawnSpec,
        sink: EventSink,
        ops: Arc<Mutex<Vec<PtyOp>>>,
    }

    #[derive(Default)]
    struct FakeBackend {
        spawns: Mutex<Vec<FakeSpawn>>,
        /// Directories in which a spawn fails.
        bad_cwds: Mutex<Vec<PathBuf>>,
        fail_all: Mutex<bool>,
        /// What the operating system says every shell's directory is;
        /// `None`: this platform cannot tell (the default, as on Windows).
        os_cwd: Arc<Mutex<Option<PathBuf>>>,
        /// How often the operating system was asked.
        os_cwd_reads: Arc<Mutex<usize>>,
        /// The data directory, when holders keep the PTYs.
        kept_in: Mutex<Option<PathBuf>>,
        /// No tab gets a shell.
        starts_none: Mutex<bool>,
        /// bt is asked to end while a shell is started, which fails.
        ends_there: Mutex<Option<Arc<AtomicBool>>>,
        holders: Mutex<Vec<Arc<kept_tests::Holder>>>,
        /// What an earlier host left; `None`: that cannot be said.
        left: Mutex<Option<Vec<crate::pty::Left>>>,
        /// The births that were tried: a holder takes none a second time.
        births: Mutex<Vec<uuid::Uuid>>,
        saving_paused: Mutex<bool>,
        /// How the end of the server was told, in order.
        ending: Mutex<Vec<String>>,
        /// See [`PtyBackend::has_left`].
        gone: AtomicBool,
    }

    struct FakePty(Arc<Mutex<Vec<PtyOp>>>, Arc<Mutex<Option<PathBuf>>>, Arc<Mutex<usize>>, Option<Arc<kept_tests::Holder>>);

    impl Pty for FakePty {
        fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
            self.0.lock().unwrap().push(PtyOp::Write(data.to_vec()));
            Ok(())
        }
        fn resize(&mut self, cols: u16, rows: u16) -> std::io::Result<()> {
            self.0.lock().unwrap().push(PtyOp::Resize(cols, rows));
            Ok(())
        }
        fn kill(&mut self) {
            self.0.lock().unwrap().push(PtyOp::Kill);
        }
        fn kill_handle(&self) -> crate::pty::KillHandle {
            let ops = self.0.clone();
            Arc::new(move || ops.lock().unwrap().push(PtyOp::Kill))
        }
        fn cwd_reader(&self) -> Option<crate::pty::CwdReader> {
            let (cwd, reads) = (self.1.clone(), self.2.clone());
            Some(Arc::new(move || {
                *reads.lock().unwrap() += 1;
                cwd.lock().unwrap().clone()
            }))
        }
        fn pid(&self) -> u32 {
            4242
        }
        fn end_handle(&self) -> crate::pty::EndHandle {
            let holder = self.3.clone();
            Arc::new(move || if let Some(holder) = &holder { holder.told("end") })
        }
        fn retained(&self) -> Option<Arc<dyn crate::pty::Retained>> {
            Some(self.3.clone()?)
        }
    }

    impl PtyBackend for FakeBackend {
        fn leave(&self) -> std::io::Result<()> {
            self.gone.store(true, Ordering::Relaxed);
            Ok(())
        }
        fn retake(&self) {
            self.gone.store(false, Ordering::Relaxed);
        }
        fn has_left(&self) -> bool {
            self.gone.load(Ordering::Relaxed)
        }
        fn left(&self) -> std::io::Result<Vec<crate::pty::Left>> {
            if self.kept_in.lock().unwrap().is_none() { return Ok(vec![]) }
            self.left.lock().unwrap().take().ok_or_else(|| std::io::Error::other("something unknown is there"))
        }
        fn resume(&self, id: &str, from: Point, sink: EventSink) -> std::io::Result<Box<dyn Pty>> {
            let holder = self.holders.lock().unwrap().iter().find(|h| h.is(id)).cloned().unwrap();
            holder.follow(from)?;
            // (Its place among the spawns is the one among the holders.)
            let ops = self.spawns.lock().unwrap().iter().find(|s| s.spec.program == id).unwrap().ops.clone();
            self.spawns.lock().unwrap().iter_mut().find(|s| s.spec.program == id).unwrap().sink = sink;
            Ok(Box::new(FakePty(ops, self.os_cwd.clone(), self.os_cwd_reads.clone(), Some(holder))))
        }
        fn spawn_seat(&self, id: &str, birth: uuid::Uuid, spec: &SpawnSpec, sink: EventSink) -> std::io::Result<Box<dyn Pty>> {
            let Some(area) = self.kept_in.lock().unwrap().clone() else { return self.spawn(spec, sink) };
            assert!(!self.births.lock().unwrap().contains(&birth), "tried twice");
            self.births.lock().unwrap().push(birth);
            if self.holders.lock().unwrap().iter().any(|h| h.stays(id)) {
                return Err(std::io::Error::other("the terminal before it is still there"));
            }
            self.spawn(spec, sink)?;
            let holder = Arc::new(kept_tests::Holder::new(&area, id, birth));
            self.holders.lock().unwrap().push(holder.clone());
            let ops = self.spawns.lock().unwrap().last().unwrap().ops.clone();
            Ok(Box::new(FakePty(ops, self.os_cwd.clone(), self.os_cwd_reads.clone(), Some(holder))))
        }
        fn starts(&self) -> bool {
            !*self.starts_none.lock().unwrap()
        }
        fn pause_saving(&self) {
            assert!(self.spawns.lock().unwrap().is_empty());
            *self.saving_paused.lock().unwrap() = true;
        }
        fn keeps(&self) -> bool {
            self.kept_in.lock().unwrap().is_some()
        }
        fn keeps_on(&self) -> bool {
            self.keeps()
        }
        fn quit(&self) -> bool {
            let ops = self.spawns.lock().unwrap().iter().map(|s| s.ops.lock().unwrap().len()).sum::<usize>();
            self.ending.lock().unwrap().push(format!("quit after {ops}"));
            self.kept_in.lock().unwrap().is_some()
        }
        fn quit_saved(&self, how: Save) {
            self.ending.lock().unwrap().push(format!("{how:?}"));
        }
        fn settle(&self) -> Vec<String> {
            self.ending.lock().unwrap().push("settle".to_owned());
            self.kept_in.lock().unwrap().iter().map(|_| "a note".to_owned()).collect()
        }
        fn spawn(&self, spec: &SpawnSpec, sink: EventSink) -> std::io::Result<Box<dyn Pty>> {
            if let Some(ends) = &*self.ends_there.lock().unwrap() {
                ends.store(true, Ordering::Release);
                return Err(std::io::Error::other("bt is to end"));
            }
            if *self.fail_all.lock().unwrap() || self.bad_cwds.lock().unwrap().contains(&spec.cwd) {
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "File not found"));
            }
            let ops = Arc::new(Mutex::new(Vec::new()));
            self.spawns.lock().unwrap().push(FakeSpawn { spec: spec.clone(), sink, ops: ops.clone() });
            Ok(Box::new(FakePty(ops, self.os_cwd.clone(), self.os_cwd_reads.clone(), None)))
        }
    }

    struct Rig {
        core: Core,
        rx: mpsc::UnboundedReceiver<Command>,
        backend: Arc<FakeBackend>,
    }

    struct Client {
        rx: ClientRx,
        attached: Option<Attached>,
    }

    impl Client {
        fn drain(&mut self) -> Vec<Outbound> {
            std::iter::from_fn(|| self.rx.try_recv()).collect()
        }
        fn session(&self) -> String {
            self.attached.as_ref().expect("attached").session.clone()
        }
    }

    mod restart_tests { include!("coordinator/restart_tests.rs"); }
    mod kept_tests { include!("coordinator/kept_tests.rs"); }
    mod follow_tests {
        include!("coordinator/follow_tests.rs");
        mod model { use super::*; include!("coordinator/follow_model.rs"); }
        mod answered { use super::*; include!("coordinator/answered_tests.rs"); }
    }

    fn rig_with_cap(cap: usize) -> Rig {
        rig_with(cap, None, None)
    }

    fn rig_with(cap: usize, store: Option<StoreTarget>, audit: Option<AuditLog>) -> Rig {
        let (tx, rx) = mpsc::unbounded_channel();
        let backend = Arc::new(FakeBackend::default());
        let cfg = CoreConfig {
            profiles_path: None,
            shell: ShellCommand { program: "shell.exe".into(), args: vec!["-NoLogo".into()] },
            scrollback_cap: cap,
            machine: "test-machine".into(),
            home: PathBuf::from("/home/test"),
            store,
            audit,
            profiles: vec![
                Profile { name: "alt".into(), shell: ShellCommand { program: "alt.exe".into(), args: vec!["-x".into(), "two words".into()] }, cwd: Some(PathBuf::from("/alt")) },
                Profile { name: "plain".into(), shell: ShellCommand { program: "plain.exe".into(), args: vec![] }, cwd: None },
            ],
        };
        let mut core = Core::new(cfg, backend.clone(), tx);
        core.keep_untouched = true;
        Rig { core, rx, backend }
    }

    /// A config directory of its own, a rig that saves into it, and the
    /// disk thread to wait on.
    struct Persisted {
        dir: PathBuf,
        disk: DiskQueue,
    }

    impl Persisted {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("bt-core-test-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            Persisted { dir, disk: DiskQueue::start() }
        }
        fn store(&self) -> PathBuf {
            store::store_path(&self.dir)
        }
        fn index(&self) -> PathBuf {
            split::index_path(&self.store())
        }
        /// A server start on this directory: a fresh core, nothing
        /// restored yet.
        fn rig(&self) -> Rig {
            let target = StoreTarget::new(self.store(), self.disk.clone());
            let audit = AuditLog::new(self.dir.join("audit.log"), self.disk.clone());
            rig_with(1 << 20, Some(target), Some(audit))
        }
        /// A start on this directory whose store is told how much room
        /// its volume has; the restore is executed.
        fn started_with_room(&self, room: Arc<AtomicU64>) -> Rig {
            let free = split::FreeSpace::new(move |_: &std::path::Path| Some(room.load(Ordering::Acquire)));
            let target = StoreTarget::with_free_space(self.store(), self.disk.clone(), free);
            let audit = AuditLog::new(self.dir.join("audit.log"), self.disk.clone());
            let mut rig = rig_with(1 << 20, Some(target), Some(audit));
            rig.core.execute_startup_restore(Some(store::read_store(&self.store())));
            rig
        }
        /// A start that has executed its restore, as `main` does.
        fn started(&self) -> Rig {
            let mut rig = self.rig();
            let reading = store::read_store(&self.store());
            rig.core.execute_startup_restore(Some(reading));
            rig
        }
        /// Keep the next saves pending until the sender is dropped.
        fn hold_writes(&self) -> std::sync::mpsc::Sender<()> {
            self.disk.flush();
            let (release, blocked) = std::sync::mpsc::channel();
            self.disk.run(move || { let _ = blocked.recv(); });
            release
        }

        /// The sessions on disk, once every queued write is done.
        fn saved(&self) -> Vec<StoredSession> {
            self.disk.flush();
            store::read_store(&self.store()).plan.sessions
        }
        fn audit_lines(&self) -> Vec<String> {
            self.disk.flush();
            let text = std::fs::read_to_string(self.dir.join("audit.log")).unwrap_or_default();
            // Without the timestamp.
            text.lines().map(|l| l.split_once('\t').unwrap().1.to_string()).collect()
        }
        fn files(&self) -> Vec<String> {
            self.disk.flush();
            let mut names: Vec<String> = std::fs::read_dir(&self.dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Persisted {
        fn drop(&mut self) {
            self.disk.flush();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn rig() -> Rig {
        rig_with_cap(1024)
    }

    impl Rig {
        fn attach(&mut self, target: AttachTarget) -> Client {
            let (tx, rx) = client_channel();
            let attached = self.core.attach(target, tx);
            Client { rx, attached }
        }
        fn attach_new(&mut self) -> Client {
            self.attach(AttachTarget::New { name: None, profile: None, cwd_of: None, group: None })
        }
        fn attach_to(&mut self, id: &str) -> Client {
            self.attach(AttachTarget::Existing(id.to_string()))
        }
        /// Deliver what the PTY threads queued.
        fn pump(&mut self) {
            while let Ok(cmd) = self.rx.try_recv() {
                self.core.handle(cmd);
            }
        }
        /// Emit a PTY event from spawn `n`, as its reader thread would.
        fn emit(&mut self, n: usize, event: PtyEvent) {
            (self.backend.spawns.lock().unwrap()[n].sink)(event);
            self.pump();
        }
        fn output(&mut self, n: usize, bytes: &[u8]) {
            self.emit(n, PtyEvent::Output(bytes.to_vec()));
        }
        /// Output of spawn `n` that its reader hands over while the
        /// coordinator is busy with something else: not taken up yet.
        fn hand_over(&mut self, n: usize, bytes: &[u8]) {
            (self.backend.spawns.lock().unwrap()[n].sink)(PtyEvent::Output(bytes.to_vec()));
        }
        /// The operations spawn `n` has executed, once `count` have arrived
        /// (they run on the worker thread).
        fn ops(&self, n: usize, count: usize) -> Vec<PtyOp> {
            let ops = self.backend.spawns.lock().unwrap()[n].ops.clone();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let seen = ops.lock().unwrap().clone();
                if seen.len() >= count || Instant::now() > deadline {
                    return seen;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        fn list(&mut self) -> Vec<SessionInfo> {
            self.core.list()
        }
        /// The first session's directory as the coordinator holds it,
        /// without asking the operating system again.
        fn sessions_cwd(&self) -> String {
            self.core.sessions[0].cwd.clone()
        }
        /// The operating system now reports this directory for every shell.
        fn os_cwd(&self, dir: &str) {
            *self.backend.os_cwd.lock().unwrap() = Some(PathBuf::from(dir));
        }
    }

    fn text_json(msg: &Outbound) -> serde_json::Value {
        match msg {
            Outbound::Text(t) => serde_json::from_str(t).expect("json control message"),
            other => panic!("expected a text message, got {other:?}"),
        }
    }

    fn stored(id: &str, name: &str, scrollback: &[u8], alive: bool) -> StoredSession {
        StoredSession {
            id: id.into(),
            name: name.into(),
            user_name: None,
            subtitle: None,
            lock: None,
            cwd: None,
            created_at: Some("2026-12-01T09:00:00.000+09:00".into()),
            alive,
            scrollback: scrollback.to_vec(),
        }
    }

    // --- attach: message order and boundaries ------------------------------

    #[test]
    fn hello_is_the_only_message_of_a_fresh_attach() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        let msgs = c.drain();
        assert_eq!(msgs.len(), 1, "a fresh session has nothing to replay: {msgs:?}");
        let Outbound::Text(hello) = &msgs[0] else { panic!("hello must be text") };
        // The exact wire text: field order included.
        let id = c.session();
        assert_eq!(
            hello,
            &format!(
                r#"{{"type":"session","id":"{id}","name":"shell-1","user_name":null,"machine":"test-machine","alive":true,"restored":false,"cwd":"/home/test","replay_bytes":0,"replay_from":0,"history_from":0,"history_stopped":false,"escapes":0,"starting":true,"answer_after":0,"cast":true,"assignment":0,"run":"{}"}}"#,
                run_mark(rig.core.session_mut(&id).unwrap().generation)
            )
        );
        assert_eq!(id.len(), 8);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    /// BT-006 FR-31: a page can tell the start of the shell it was showing
    /// from another one under the same id, in the list and in the hello.
    #[test]
    fn a_page_is_told_which_start_of_the_shell_it_is_shown() {
        fn said(client: &mut Client) -> String {
            let msgs = client.drain();
            let Some(Outbound::Text(hello)) = msgs.first() else { panic!("no hello: {msgs:?}") };
            serde_json::from_str::<Json>(hello).unwrap()["run"].as_str().unwrap().to_string()
        }
        let mut rig = rig();
        let mut a = rig.attach_new();
        let id = a.session();
        let first = said(&mut a);
        assert_eq!(rig.list()[0].run, first);
        // The number itself stays inside (BT-011 FR-11).
        let number = rig.core.session_mut(&id).unwrap().generation;
        assert_eq!(first.len(), 32);
        assert_ne!(first, number.simple().to_string());
        // Another page, output, a new name: the same start.
        rig.output(0, b"hello");
        assert_eq!(said(&mut rig.attach(AttachTarget::Existing(id.clone()))), first);
        // Another tab: another start.
        assert_ne!(said(&mut rig.attach_new()), first);
        // A new shell under the same id (a handover that did not happen).
        let ticket = rig.core.ticket();
        let _answer = proceed(&mut rig, &ticket);
        rig.emit(0, PtyEvent::Exited);
        rig.emit(1, PtyEvent::Exited);
        rig.core.update_resume();
        let second = said(&mut rig.attach(AttachTarget::Existing(id.clone())));
        assert_ne!(second, first);
        assert_eq!(rig.list().iter().find(|s| s.id == id).unwrap().run, second);
    }

    /// BT-006 FR-35, AC-38 (Issue #225): with no experiment on, nothing a
    /// page gets differs from before (the hello byte for byte: the test
    /// above). One that is switched on or off is told to the pages that
    /// are here, and is in the hello of those that come later.
    #[test]
    fn the_pages_are_told_which_experiments_are_on() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        let id = c.session();
        let Outbound::Text(before) = c.drain().remove(0) else { panic!("hello must be text") };
        // None on, as before: nothing is said.
        rig.core.handle(Command::Experiments { on: vec![] });
        assert_eq!(c.drain(), []);
        rig.core.handle(Command::Experiments { on: vec!["sample"] });
        assert_eq!(c.drain(), [Outbound::Text(r#"{"type":"experiments","experiments":["sample"]}"#.into())]);
        // The same again: nothing has changed.
        rig.core.handle(Command::Experiments { on: vec!["sample"] });
        assert_eq!(c.drain(), []);
        // The hello of a later page: the same, with one field more.
        let Outbound::Text(hello) = rig.attach_to(&id).drain().remove(0) else { panic!("hello must be text") };
        assert_eq!(hello, format!(r#"{},"experiments":["sample"]}}"#, before.strip_suffix('}').unwrap()));
        // Off: said, and the hello is the old one again.
        rig.core.handle(Command::Experiments { on: vec![] });
        assert_eq!(c.drain(), [Outbound::Text(r#"{"type":"experiments","experiments":[]}"#.into())]);
        assert_eq!(rig.attach_to(&id).drain()[0], Outbound::Text(before));
    }

    #[test]
    fn the_shell_is_spawned_as_configured() {
        let mut rig = rig();
        let id = rig.attach_new().session();
        let spawns = rig.backend.spawns.lock().unwrap();
        assert_eq!(
            spawns[0].spec,
            SpawnSpec {
                unset: vec![],
                program: "shell.exe".into(),
                args: vec!["-NoLogo".into()],
                cwd: PathBuf::from("/home/test"),
                env: vec![("TERM".into(), "xterm-256color".into()), ("BROWSER_TERMINAL_SESSION".into(), id)],
                cols: 80,
                rows: 24,
            }
        );
    }

    #[test]
    fn live_output_is_forwarded_chunk_for_chunk() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        c.drain();
        rig.output(0, b"one");
        rig.output(0, b"two");
        assert_eq!(c.drain(), [Outbound::Binary(b"one".to_vec()), Outbound::Binary(b"two".to_vec())]);
    }

    #[test]
    fn a_reattach_replays_everything_as_one_binary_message() {
        let mut rig = rig();
        let first = rig.attach_new();
        let id = first.session();
        rig.output(0, b"PS> echo 1\r\n");
        rig.output(0, b"1\r\n");
        rig.output(0, "日本語\r\n".as_bytes());

        let mut second = rig.attach_to(&id);
        let msgs = second.drain();
        assert_eq!(msgs.len(), 2, "hello + exactly one replay message: {msgs:?}");
        let hello = text_json(&msgs[0]);
        assert_eq!(hello["type"], "session");
        assert_eq!(hello["restored"], false);
        assert_eq!(msgs[1], Outbound::Binary("PS> echo 1\r\n1\r\n日本語\r\n".as_bytes().to_vec()));
        // The hello says how many bytes of replay follow it (Issue #119).
        let Outbound::Binary(replay) = &msgs[1] else { panic!("replay must be binary") };
        assert_eq!(hello["replay_bytes"], replay.len());
        // Not a restored session: no replay_end, ever.
        rig.output(0, b"later");
        assert_eq!(second.drain(), [Outbound::Binary(b"later".to_vec())]);
    }

    /// How many ESC the hello says there were at the end of the replay, and
    /// whether the shell was started just now.
    fn counted(client: &mut Client) -> (i64, bool) {
        let hello = text_json(&client.drain()[0]);
        (hello["escapes"].as_i64().unwrap(), hello["starting"].as_bool().unwrap())
    }
    fn answer(asked: i64, data: &[u8]) -> WsInput {
        WsInput { data: data.to_vec(), auto: true, asked: Some(asked), ..Default::default() }
    }

    #[test]
    fn a_program_gets_one_answer_however_many_pages_show_the_tab() {
        let mut rig = rig();
        let a = rig.attach_new();
        let id = a.session();
        let b = rig.attach_to(&id);
        let (a, b) = (a.attached.unwrap().client, b.attached.unwrap().client);
        rig.output(0, b"\x1b[6n\x1b[c\x1b[31m\x1b[5n\x1b]11;?\x1b\\\x1b[6n");
        rig.core.ws_input(&id, a, answer(1, b"1a"));
        rig.core.ws_input(&id, b, answer(1, b"1b"));
        // The second question reaches b first; b is typed into meanwhile.
        rig.core.ws_input(&id, b, answer(2, b"2b"));
        rig.core.ws_input(&id, a, WsInput { data: b"typed".to_vec(), ..Default::default() });
        rig.core.ws_input(&id, a, answer(2, b"2a"));
        // One page goes; one whose connection was broken all the time comes
        // back and answers everything.
        rig.core.viewing(&id, b, false);
        rig.core.ws_input(&id, a, answer(4, b"4a"));
        rig.core.handle(Command::Detach { session: id.clone(), client: a });
        rig.core.viewing(&id, b, true);
        for asked in [1, 2, 4, 6] {
            rig.core.ws_input(&id, b, answer(asked, format!("{asked}b").as_bytes()));
        }
        // An earlier one nobody had answered; a page that does not say what
        // it answers; what each page says of itself (its focus).
        rig.core.ws_input(&id, b, answer(3, b"3b"));
        rig.core.ws_input(&id, b, WsInput { data: b"\x1b[I".to_vec(), auto: true, ..Default::default() });
        // More than there is, or before all there was: no page asks for that.
        for asked in [8, i64::MAX, 0, -1, i64::MIN] {
            rig.core.ws_input(&id, b, answer(asked, b"no"));
        }
        rig.core.ws_input(&id, b, answer(7, b"7b"));
        let written: Vec<PtyOp> = [&b"1a"[..], b"2b", b"typed", b"4a", b"6b", b"3b", b"\x1b[I", b"7b"].iter().map(|d| PtyOp::Write(d.to_vec())).collect();
        assert_eq!(rig.ops(0, written.len()), written);
    }

    /// Frames that were drawn over are not sent: what lies in front of them
    /// cannot be counted back to from the end.
    #[test]
    fn with_frames_left_out_a_page_is_told_from_where_on_it_can_count() {
        let mut rig = rig_with_cap(1024);
        let id = rig.attach_new().session();
        let after = |client: &mut Client| {
            let msgs = client.drain();
            let hello = text_json(&msgs[0]);
            let Outbound::Binary(replay) = &msgs[1] else { panic!("the replay") };
            let from_the_end = |what: &[u8]| {
                let at = replay.windows(what.len()).rposition(|w| w == what).unwrap();
                hello["escapes"].as_i64().unwrap() - escapes_in(&replay[at + what.len()..]) as i64
            };
            (hello["answer_after"].as_i64().unwrap(), from_the_end(b"\x1b[6n"))
        };
        rig.output(0, b"\x1b[?1049h\x1b[6n");
        assert_eq!(after(&mut rig.attach_to(&id)), (0, 2));
        for n in 0..40 {
            rig.output(0, format!("\x1b[0m\x1b[H\x1b[2Jframe {n} {}", "x".repeat(80)).as_bytes());
        }
        // What a page would take the question for is not one it answers.
        let (from, named) = after(&mut rig.attach_to(&id));
        assert!(named != 2 && named <= from, "{named} {from}");
        // One that is asked after them has its own name.
        rig.output(0, b"\x1b[6n");
        let (from, named) = after(&mut rig.attach_to(&id));
        assert_eq!(named, 2 + 40 * 3 + 1);
        assert!(named > from, "{named} {from}");
    }

    #[test]
    fn the_answered_questions_that_are_remembered_are_limited() {
        let mut rig = rig();
        let page = rig.attach_new();
        let (id, client) = (page.session(), page.attached.as_ref().unwrap().client);
        let many = ANSWERED_KEPT as i64 + 10;
        for asked in 1..=many {
            rig.output(0, b"\x1b[6n");
            rig.core.ws_input(&id, client, answer(asked, b"x"));
        }
        let session = rig.core.session_mut(&id).unwrap();
        assert_eq!((session.answered.len(), session.asked_before), (ANSWERED_KEPT, 10));
        assert!((1..=many).all(|asked| !session.first_to_answer(asked)), "each was answered");
    }

    #[test]
    fn nobody_answers_what_was_asked_before_the_shell_was_started() {
        // A restored tab: its history is not counted.
        let mut rig = rig();
        let id = "abc12345";
        rig.core.execute_restore(RestorePlan { sessions: vec![stored(id, "shell-7", b"old \x1b[6n", true)], past: vec![] });
        rig.output(0, b"PS> \x1b[c");
        let mut page = rig.attach_to(id);
        assert_eq!(counted(&mut page), (1, true), "the new shell's output only");
        let client = page.attached.as_ref().unwrap().client;
        rig.core.ws_input(id, client, answer(0, b"old"));
        rig.core.ws_input(id, client, answer(1, b"new"));
        assert_eq!(rig.ops(0, 1), [PtyOp::Write(b"new".to_vec())]);
        // Another shell in the same tab.
        rig.output(0, b"\x1b[6n");
        let session = rig.core.session_mut(id).unwrap();
        session.shell_started = Some(Instant::now() - SHELL_STARTING);
        assert_eq!(counted(&mut rig.attach_to(id)), (2, false));
        let session = rig.core.session_mut(id).unwrap();
        session.shell_starts();
        assert!(!session.first_to_answer(2));
        assert_eq!(counted(&mut rig.attach_to(id)), (2, true));
        rig.output(0, b"\x1b[6n");
        assert!(rig.core.session_mut(id).unwrap().first_to_answer(3));
    }

    #[test]
    fn output_after_the_replay_is_neither_lost_nor_repeated() {
        let mut rig = rig();
        let first = rig.attach_new();
        let id = first.session();
        rig.output(0, b"A");
        let mut second = rig.attach_to(&id);
        rig.output(0, b"B");
        let bytes: Vec<u8> = second
            .drain()
            .into_iter()
            .filter_map(|m| if let Outbound::Binary(b) = m { Some(b) } else { None })
            .flatten()
            .collect();
        assert_eq!(bytes, b"AB");
    }

    /// What spawn `n` was started as: program, arguments, directory.
    fn started(rig: &Rig, n: usize) -> (String, Vec<String>, String) {
        let spec = rig.backend.spawns.lock().unwrap()[n].spec.clone();
        (spec.program, spec.args, spec.cwd.to_string_lossy().into_owned())
    }

    #[test]
    fn an_image_in_the_output_is_kept_apart_and_the_history_gets_its_reference() {
        // BT-003 FR-80.
        let mut rig = rig();
        let mut page = rig.attach_new();
        let id = page.session();
        page.drain();
        let file = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x02\x80\0\0\x01\xe0\x08\x06\0\0\0".to_vec();
        let sequence = format!("\x1b]1337;File=inline=1:{}\x07", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &file));
        // In two pieces of output: nothing is sent for the first.
        let (head, rest) = sequence.as_bytes().split_at(30);
        rig.output(0, b"see ");
        rig.output(0, head);
        rig.output(0, rest);
        rig.output(0, b" done");
        let sent: Vec<u8> = page.drain().into_iter().filter_map(|m| if let Outbound::Binary(b) = m { Some(b) } else { None }).flatten().collect();
        let sent = String::from_utf8(sent).unwrap();
        let number: u64 = sent.strip_prefix("see \x1b]7373;bt;image;").and_then(|rest| rest.split(';').next()).unwrap().parse().unwrap();
        assert!(number > 1_600_000_000_000, "numbered past an earlier run's: {number}");
        assert_eq!(sent, format!("see \x1b]7373;bt;image;{number};640;480;auto;auto;1;0\x07 done"));
        // A page that comes later gets the same from the history.
        let mut later = rig.attach_to(&id);
        let replay: Vec<u8> = later.drain().into_iter().filter_map(|m| if let Outbound::Binary(b) = m { Some(b) } else { None }).flatten().collect();
        assert_eq!(String::from_utf8(replay).unwrap(), sent);
        // The image itself is the session's, by its number.
        let find = |core: &Core, session: &str, image: u64| core.sessions.iter().find(|s| s.id == session).and_then(|s| s.images.get(image)).cloned();
        let kept = find(&rig.core, &id, number).unwrap();
        assert_eq!((kept.kind.mime(), kept.width, kept.height, kept.bytes.as_slice() == file.as_slice()), ("image/png", 640, 480, true));
        assert!(find(&rig.core, &id, number + 1).is_none() && find(&rig.core, &id, 1).is_none() && find(&rig.core, "nope", number).is_none());
    }

    #[test]
    fn a_new_session_starts_where_the_other_one_is_now_though_nobody_asked_for_the_list() {
        // (PR #217, review.) A shell that says no OSC 7 has changed its
        // directory, and no list was asked for since: the directory is the
        // one the operating system reports now, not the one known before.
        let mut rig = rig();
        let mut first = rig.attach_new();
        let id = first.session();
        first.drain();
        rig.os_cwd("/srv/app");
        rig.core.create(None, None, Some(id.clone())).unwrap();
        assert_eq!(started(&rig, 1).2, "/srv/app");
        // The page of the other one is told where it is, as it is with the list.
        assert_eq!(first.drain(), [Outbound::Text(r#"{"type":"cwd","cwd":"/srv/app"}"#.into())]);
        assert_eq!(rig.list()[0].cwd, "/srv/app");
    }

    #[test]
    fn a_new_session_starts_where_another_one_is_when_that_is_asked_for() {
        // Issue #187 (BT-003 FR-73).
        let mut rig = rig();
        let first = rig.attach_new().session();
        rig.output(0, b"\x1b]7;file:///srv/app\x07");
        assert_eq!(rig.list()[0].cwd, "/srv/app");
        // Asked for by a page: the shell of + starts in the directory the other one is in now.
        let beside = rig.attach(AttachTarget::New { name: None, profile: None, cwd_of: Some(first.clone()), group: None });
        assert_eq!(started(&rig, 1), ("shell.exe".into(), vec!["-NoLogo".to_string()], "/srv/app".into()));
        assert_eq!(rig.list()[1].cwd, "/srv/app", "and it is listed there");
        // By the API; with a profile, the directory asked for goes before the profile's own.
        let made = rig.core.create(None, Some("alt".into()), Some(first.clone())).unwrap();
        assert_eq!(started(&rig, 2), ("alt.exe".into(), vec!["-x".to_string(), "two words".to_string()], "/srv/app".into()));
        assert_eq!(made.cwd, "/srv/app");
        // Not asked for: as before.
        rig.attach_new();
        assert_eq!(started(&rig, 3).2, "/home/test");
        // A session that is not there: nothing is made, and the counter of labels does not move.
        let mut none = rig.attach(AttachTarget::New { name: None, profile: None, cwd_of: Some("nope".into()), group: None });
        assert!(none.attached.is_none());
        assert_eq!(
            none.drain(),
            [Outbound::Text(r#"{"type":"error","code":"session_create_failed","message":"no such session: nope"}"#.into()), Outbound::Close]
        );
        assert_eq!(rig.core.create(None, None, Some(String::new())).unwrap_err(), "no such session: ");
        assert_eq!(rig.list().len(), 4);
        rig.attach_new();
        assert_eq!(rig.list()[4].name, "shell-5");
        drop(beside);
    }

    #[test]
    fn a_tab_is_opened_with_a_profile_of_the_config_and_with_no_other() {
        // BT-003 FR-70.
        let mut rig = rig();
        assert_eq!(rig.core.profile_names(), ["alt", "plain"]);
        // The shell of + is as before.
        let plus = rig.attach_new();
        assert_eq!(started(&rig, 0), ("shell.exe".into(), vec!["-NoLogo".to_string()], "/home/test".into()));
        // A profile: its program, its arguments, its directory.
        let mut alt = rig.attach(AttachTarget::New { name: None, profile: Some("alt".into()), cwd_of: None, group: None });
        assert_eq!(started(&rig, 1), ("alt.exe".into(), vec!["-x".to_string(), "two words".to_string()], "/alt".into()));
        alt.drain();
        // One without a directory starts where every tab starts; by the API as well.
        let plain = rig.core.create(Some("agent".into()), Some("plain".into()), None).unwrap();
        assert_eq!(started(&rig, 2), ("plain.exe".into(), vec![], "/home/test".into()));
        assert_eq!(plain.profile.as_deref(), Some("plain"));
        let list = rig.list();
        assert_eq!(list.iter().map(|s| s.profile.as_deref()).collect::<Vec<_>>(), [None, Some("alt"), Some("plain")]);
        assert_eq!((list[1].name.as_str(), list[1].cwd.as_str()), ("shell-2", "/alt"), "its label is a label like the others");
        // A name the config does not have: nothing is made, and the counter of labels does not move.
        let mut none = rig.attach(AttachTarget::New { name: None, profile: Some("nope".into()), cwd_of: None, group: None });
        assert!(none.attached.is_none());
        assert_eq!(
            none.drain(),
            [Outbound::Text(r#"{"type":"error","code":"session_create_failed","message":"no such profile: nope"}"#.into()), Outbound::Close]
        );
        assert_eq!(rig.core.create(None, Some("ALT".into()), None).unwrap_err(), "no such profile: ALT", "a name is the name as it is written");
        assert_eq!(rig.list().len(), 3);
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 3);
        let next = rig.attach_new();
        assert_eq!(rig.list()[3].name, "shell-4");
        drop((plus, next));
    }

    fn managed_past_fixture() -> (Persisted, Rig, SessionInfo) {
        let p = Persisted::new();
        let mut rig = p.started();
        rig.core.cfg.profiles_path = Some(p.dir.join("profiles.json"));
        let edit = serde_json::json!({"revision":0, "name":"project", "env":[
            {"name":"TEST_VALUE","mode":"private","value":"before"}
        ]});
        rig.core.manage("/profiles", edit, None).unwrap();
        let info = rig.core.create(None, Some("project".into()), None).unwrap();
        rig.output(0, b"kept\r\n");
        assert!(rig.core.close(&info.id));
        (p, rig, info)
    }

    #[test]
    fn managed_past_reopen_applies_external_edits_without_a_list_refresh() {
        let (p, mut rig, original) = managed_past_fixture();
        let path = p.dir.join("profiles.json");
        let mut data: Json = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        data["profiles"][0]["env"][0]["value"] = Json::from("after");
        std::fs::write(&path, data.to_string()).unwrap();

        let reopened = rig.core.reopen(&original.id).unwrap();
        let spawns = rig.backend.spawns.lock().unwrap();
        assert!(spawns[1].spec.env.iter().any(|(k, v)| k == "TEST_VALUE" && v == "after"));
        assert_ne!(reopened.id, original.id);
        assert_eq!(reopened.binding.assignment, 0);
        assert_ne!(reopened.binding.launch_revision, original.binding.launch_revision);
    }

    #[test]
    fn managed_past_reopen_rejects_unreadable_definitions_and_keeps_history() {
        let (p, mut rig, original) = managed_past_fixture();
        let path = p.dir.join("profiles.json");
        let saved = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"broken").unwrap();
        assert!(matches!(rig.core.reopen(&original.id), Err(ReopenError::Shell(_))));
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 1);
        assert!(rig.list().is_empty());
        assert_eq!(rig.core.past[0].id, original.id);
        assert!(rig.core.past_history(&rig.core.past[0]).starts_with(b"kept"));
        std::fs::write(path, saved).unwrap();
        assert!(rig.core.reopen(&original.id).is_ok());
    }

    #[test]
    fn the_profile_of_a_tab_is_saved_restored_and_kept_by_its_past_session() {
        // BT-003 FR-70.
        let p = Persisted::new();
        let (alt, plain) = {
            let mut rig = p.started();
            let alt = rig.attach(AttachTarget::New { name: None, profile: Some("alt".into()), cwd_of: None, group: None }).session();
            let plain = rig.attach(AttachTarget::New { name: None, profile: Some("plain".into()), cwd_of: None, group: None }).session();
            rig.attach_new();
            (alt, plain)
        };
        let index: serde_json::Value = serde_json::from_str(&std::fs::read_to_string({ p.disk.flush(); p.index() }).unwrap()).unwrap();
        assert_eq!(index["sessions"].as_array().unwrap().iter().map(|s| s["profile"].clone()).collect::<Vec<_>>(), [serde_json::json!("alt"), serde_json::json!("plain"), serde_json::json!(null)]);
        assert!(index["sessions"][2].get("profile").is_none(), "a tab of + is written as before");

        // The next start: each tab gets the shell of its profile, where it was.
        let mut rig = p.started();
        assert_eq!(rig.list().iter().map(|s| s.profile.clone()).collect::<Vec<_>>(), [Some("alt".into()), Some("plain".into()), None]);
        assert_eq!((started(&rig, 0).0, started(&rig, 0).2), ("alt.exe".into(), "/alt".into()));
        assert_eq!(started(&rig, 1).0, "plain.exe");
        assert_eq!(started(&rig, 2).0, "shell.exe");
        // Closed, it is a past session that knows its profile; opened again, it has it.
        assert!(rig.core.close(&alt));
        let index: serde_json::Value = serde_json::from_str(&std::fs::read_to_string({ p.disk.flush(); p.index() }).unwrap()).unwrap();
        assert_eq!(index["past_sessions"][0]["profile"], "alt");
        drop(rig);
        let mut rig = p.started();
        let again = rig.core.reopen(&alt).unwrap();
        assert_eq!(again.profile.as_deref(), Some("alt"));
        let spawns = rig.backend.spawns.lock().unwrap().len();
        assert_eq!(started(&rig, spawns - 1).0, "alt.exe");
        drop(rig);

        // A profile the config no longer has: the tab is there, with the shell of +, and the log says so.
        let mut rig = p.rig();
        rig.core.cfg.profiles.retain(|profile| profile.name != "plain");
        rig.core.execute_startup_restore(Some(store::read_store(&p.store())));
        let list = rig.list();
        let at = list.iter().position(|s| s.id == plain).unwrap();
        assert_eq!(list[at].profile, None);
        assert_eq!(started(&rig, at).0, "shell.exe");
        let lines = p.audit_lines();
        assert!(lines.iter().any(|l| l.contains("profile \"plain\" is not in the config")), "{lines:?}");
    }

    fn marks(rig: &mut Rig) -> Vec<(bool, bool)> {
        rig.list().iter().map(|s| (s.unseen, s.bell)).collect()
    }

    #[test]
    fn a_tab_nobody_looks_at_is_marked_for_output_and_for_a_bell_until_it_is_shown() {
        // BT-003 FR-68.
        let mut rig = rig();
        let (mut a, mut b) = (rig.attach_new(), rig.attach_new());
        let ia = a.session();
        let told = Outbound::Text(TAB_MARKS_MSG.to_string());
        // A tab that is looked at is not marked, whatever it prints.
        rig.output(0, b"x\x07");
        assert_eq!(marks(&mut rig), [(false, false), (false, false)]);
        // Its page goes to another tab.
        let attached = a.attached.clone().unwrap();
        rig.core.handle(Command::Detach { session: attached.session, client: attached.client });
        a.drain();
        b.drain();
        assert_eq!(marks(&mut rig), [(false, false), (false, false)], "nothing was printed since");
        rig.output(0, b"more");
        assert_eq!(marks(&mut rig), [(true, false), (false, false)]);
        // Every page is told, once: not for every piece of output.
        assert_eq!(b.drain(), [told.clone()]);
        rig.output(0, b"and more");
        // The BEL that ends a string is no bell.
        rig.output(0, b"\x1b]0;a title\x07");
        assert_eq!(marks(&mut rig), [(true, false), (false, false)]);
        assert_eq!(b.drain(), []);
        // A bell: told again, once.
        rig.output(0, b"done\x07");
        rig.output(0, b"\x07\x07");
        assert_eq!(marks(&mut rig), [(true, true), (false, false)]);
        assert_eq!(b.drain(), [told.clone()]);
        // Shown again — by any page: the marks go, and every page is told.
        let mut again = rig.attach_to(&ia);
        assert_eq!(marks(&mut rig), [(false, false), (false, false)]);
        assert_eq!(b.drain(), [told.clone()]);
        assert!(!again.drain().contains(&told), "the page that shows it lists the tabs anyway");
        // While it is shown nothing is marked.
        rig.output(0, b"\x07");
        assert_eq!(marks(&mut rig), [(false, false), (false, false)]);
        assert_eq!(b.drain(), []);
    }

    #[test]
    fn a_bell_alone_marks_a_tab_nobody_looks_at_and_a_page_that_is_gone_is_nobody() {
        let mut rig = rig();
        let (a, mut b) = (rig.attach_new(), rig.attach_new());
        b.drain();
        // The page is gone without a word (its connection broke).
        drop(a);
        rig.output(0, b"\x07");
        assert_eq!(marks(&mut rig), [(true, true), (false, false)]);
        assert_eq!(b.drain(), [Outbound::Text(TAB_MARKS_MSG.to_string())]);
    }

    #[test]
    fn a_page_whose_connection_broke_and_is_waited_for_is_not_looking() {
        // BT-003 FR-68: the server keeps such a page's place (it may come
        // back and go on), and what it is sent is kept for it — but nobody
        // is looking at its tab meanwhile.
        let mut rig = rig();
        let (mut a, mut b) = (rig.attach_new(), rig.attach_new());
        let attached = a.attached.clone().unwrap();
        let told = Outbound::Text(TAB_MARKS_MSG.to_string());
        rig.core.handle(Command::Viewing { session: attached.session.clone(), client: attached.client, viewing: false });
        a.drain();
        b.drain();
        rig.output(0, b"x\x07");
        assert_eq!(marks(&mut rig), [(true, true), (false, false)]);
        assert_eq!(b.drain(), [told.clone()]);
        assert_eq!(a.drain(), [told.clone(), Outbound::Binary(b"x\x07".to_vec())].into_iter().rev().collect::<Vec<_>>(), "what it missed is kept for it");
        // It is back: the tab is looked at again, and every page is told.
        rig.core.handle(Command::Viewing { session: attached.session.clone(), client: attached.client, viewing: true });
        assert_eq!(marks(&mut rig), [(false, false), (false, false)]);
        assert_eq!(b.drain(), [told.clone()]);
        rig.output(0, b"\x07");
        assert_eq!(marks(&mut rig), [(false, false), (false, false)]);
        // Away again, and then gone for good: still nobody.
        rig.core.handle(Command::Viewing { session: attached.session.clone(), client: attached.client, viewing: false });
        rig.core.handle(Command::Detach { session: attached.session, client: attached.client });
        rig.output(0, b"y");
        assert_eq!(marks(&mut rig), [(true, false), (false, false)]);
    }

    #[test]
    fn a_tab_that_was_never_shown_in_this_run_is_not_marked() {
        // A tab made by the API, or restored at the start: what its shell
        // prints as it starts is not news.
        let mut rig = rig();
        let mut a = rig.attach_new();
        let info = rig.core.create(Some("agent".into()), None, None).unwrap();
        a.drain();
        rig.output(1, b"PS> \x07");
        assert_eq!(marks(&mut rig), [(false, false), (false, false)]);
        assert_eq!(a.drain(), []);
        // Once it was shown and left, it is a tab like the others.
        let c = rig.attach_to(&info.id);
        let attached = c.attached.clone().unwrap();
        rig.core.handle(Command::Detach { session: attached.session, client: attached.client });
        rig.output(1, b"x");
        assert_eq!(marks(&mut rig), [(false, false), (true, false)]);
    }

    #[test]
    fn every_page_is_told_when_a_shell_ends_on_its_own_and_its_tab_goes() {
        // BT-003 FR-69.
        let mut rig = rig();
        let (mut a, mut b, mut c) = (rig.attach_new(), rig.attach_new(), rig.attach_new());
        let (ia, ib) = (a.session(), b.session());
        rig.core.rename(&ib, Some("build".into()));
        for client in [&mut a, &mut b, &mut c] {
            client.drain();
        }
        rig.emit(1, PtyEvent::Exited);
        let ended = |msgs: Vec<Outbound>| -> Vec<serde_json::Value> {
            msgs.iter().filter_map(|m| match m { Outbound::Text(t) => serde_json::from_str::<serde_json::Value>(t).ok(), _ => None })
                .filter(|v| v["type"] == "tab_ended").collect()
        };
        let want = serde_json::json!({ "type": "tab_ended", "id": ib, "name": "build" });
        assert_eq!(ended(a.drain()), [want.clone()]);
        assert_eq!(ended(c.drain()), [want]);
        // The page that was looking at it is told as before: its tab was closed.
        let own = b.drain();
        assert!(ended(own.clone()).is_empty(), "{own:?}");
        assert!(own.contains(&Outbound::Text(r#"{"type":"closed","reason":"exit"}"#.into())), "{own:?}");
        // A tab the user closes is not news of this kind.
        assert!(rig.core.close(&ia));
        assert!(ended(c.drain()).is_empty());
    }

    #[test]
    fn every_attached_client_gets_the_output() {
        let mut rig = rig();
        let mut a = rig.attach_new();
        let mut b = rig.attach_to(&a.session());
        a.drain();
        b.drain();
        rig.output(0, b"x");
        assert_eq!(a.drain(), [Outbound::Binary(b"x".to_vec())]);
        assert_eq!(b.drain(), [Outbound::Binary(b"x".to_vec())]);
    }

    #[test]
    fn a_detached_client_gets_nothing_more() {
        let mut rig = rig();
        let mut a = rig.attach_new();
        let attached = a.attached.clone().unwrap();
        a.drain();
        rig.core.handle(Command::Detach { session: attached.session, client: attached.client });
        rig.output(0, b"x");
        assert_eq!(a.drain(), []);
    }

    #[test]
    fn an_unknown_session_gets_the_coded_error_and_a_close() {
        let mut rig = rig();
        let mut c = rig.attach_to("deadbeef");
        assert!(c.attached.is_none());
        assert_eq!(
            c.drain(),
            [
                Outbound::Text(r#"{"type":"error","code":"no_such_session","message":"no such session"}"#.into()),
                Outbound::Close
            ]
        );
        assert!(rig.list().is_empty());
    }

    #[test]
    fn a_failed_spawn_reports_session_create_failed() {
        let mut rig = rig();
        *rig.backend.fail_all.lock().unwrap() = true;
        let mut c = rig.attach_new();
        assert!(c.attached.is_none());
        let msgs = c.drain();
        let err = text_json(&msgs[0]);
        assert_eq!(err["type"], "error");
        assert_eq!(err["code"], "session_create_failed");
        assert_eq!(err["message"], "spawn shell failed: File not found");
        assert_eq!(msgs[1], Outbound::Close);
        assert!(rig.list().is_empty());
    }

    // --- restored sessions: hello.restored and replay_end -------------------

    #[test]
    fn a_restored_session_sends_replay_end_exactly_once() {
        let mut rig = rig();
        let plan = RestorePlan { sessions: vec![stored("abc12345", "shell-7", b"old output\r\n", true)], past: vec![] };
        assert_eq!(rig.core.execute_restore(plan), 1);
        // The fresh shell prints before anybody attaches.
        rig.output(0, b"PS> ");

        let mut first = rig.attach_to("abc12345");
        let msgs = first.drain();
        assert_eq!(msgs.len(), 3, "hello, one replay, replay_end: {msgs:?}");
        let hello = text_json(&msgs[0]);
        assert_eq!(hello["restored"], true);
        assert_eq!(hello["alive"], true);
        assert_eq!(hello["name"], "shell-7");
        let Outbound::Binary(replay) = &msgs[1] else { panic!("replay must be binary") };
        let mut expected = b"old output\r\n".to_vec();
        expected.extend(restore_suffix(b"old output\r\n"));
        expected.extend(b"PS> ");
        assert_eq!(replay, &expected);
        assert_eq!(msgs[2], Outbound::Text(r#"{"type":"replay_end","restored":true}"#.into()));

        // Second attach: still flagged restored, but the seal was sent.
        let mut second = rig.attach_to("abc12345");
        let msgs = second.drain();
        assert_eq!(msgs.len(), 2, "hello and one replay, no replay_end: {msgs:?}");
        assert_eq!(text_json(&msgs[0])["restored"], true);
        assert!(matches!(msgs[1], Outbound::Binary(_)));
    }

    #[test]
    fn the_restore_marker_is_on_its_own_line_after_a_half_typed_tail() {
        let mut rig = rig();
        rig.core.execute_restore(RestorePlan { sessions: vec![stored("s1", "shell-1", b"PS> half", true)], past: vec![] });
        let mut c = rig.attach_to("s1");
        let msgs = c.drain();
        let Outbound::Binary(replay) = &msgs[1] else { panic!() };
        let text = String::from_utf8_lossy(replay);
        assert!(text.starts_with(&format!("PS> half\r\n{RESTORE_BOUNDARY}\r\n")), "{text:?}");
        assert_eq!(text.matches("--- session restored after restart").count(), 1);
    }

    #[test]
    fn a_session_restored_as_exited_starts_no_shell_and_needs_no_seal() {
        let mut rig = rig();
        rig.core.execute_restore(RestorePlan { sessions: vec![stored("s1", "shell-1", b"bye\r\n", false)], past: vec![] });
        assert!(rig.backend.spawns.lock().unwrap().is_empty());
        let mut c = rig.attach_to("s1");
        let msgs = c.drain();
        assert_eq!(msgs.len(), 2);
        let hello = text_json(&msgs[0]);
        assert_eq!((hello["alive"].clone(), hello["restored"].clone()), (false.into(), true.into()));
    }

    #[test]
    fn a_restored_session_without_history_is_not_flagged_restored() {
        let mut rig = rig();
        rig.core.execute_restore(RestorePlan { sessions: vec![stored("s1", "shell-1", b"", true)], past: vec![] });
        let mut c = rig.attach_to("s1");
        let msgs = c.drain();
        assert_eq!(msgs.len(), 1);
        assert_eq!(text_json(&msgs[0])["restored"], false);
    }

    #[test]
    fn restore_keeps_ids_names_and_does_not_reissue_a_label() {
        let mut rig = rig();
        let text = r#"{"version":1,"sessions":[
            {"id":"aaaa1111","name":"shell-7","user_name":"build","cwd":"/work","created_at":"2026-12-02T00:00:00.000+09:00","alive":true,"scrollback":"eA=="},
            {"id":"bbbb2222","name":"shell-2","user_name":null,"cwd":null,"created_at":"2026-12-01T00:00:00.000+09:00","alive":true,"scrollback":"eQ=="}
        ]}"#;
        assert_eq!(rig.core.execute_restore(plan_restore(text).unwrap()), 2);
        // Listed by creation time, not store order: a store of format 1
        // does not say the order of the tabs (FR-62), and is read so.
        let list = rig.list();
        assert_eq!(list.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["bbbb2222", "aaaa1111"]);
        assert_eq!(list[1].user_name.as_deref(), Some("build"));
        assert_eq!(list[1].cwd, "/work");
        assert_eq!(rig.backend.spawns.lock().unwrap()[0].spec.cwd, PathBuf::from("/work"));
        // shell-7 exists: the next fresh label must be past it. The counter
        // also counted the second restored session (7 -> 8), exactly as
        // the Node server's createSession does, so the next label is 9.
        let c = rig.attach_new();
        let name = rig.list().into_iter().find(|s| s.id == c.session()).unwrap().name;
        assert_eq!(name, "shell-9");
        // Restoring the same plan again recreates nothing.
        assert_eq!(rig.core.execute_restore(plan_restore(text).unwrap()), 0);
    }

    // --- persistence: what is saved, and when --------------------------------

    #[test]
    fn nothing_is_saved_before_the_restore_has_been_executed() {
        // A save before the restore would replace the stored sessions with
        // whatever exists so far.
        let p = Persisted::new();
        store::save_store(&p.store(), &[stored_record("keep0001", "shell-4", b"precious\r\n")]).unwrap();
        let before = std::fs::read(p.store()).unwrap();
        let mut rig = p.rig();
        let c = rig.attach_new();
        rig.output(0, b"output");
        rig.core.rename(&c.session(), Some("x".into()));
        assert_eq!(rig.core.persist_due(), None);
        rig.core.persist_timer_fired();
        p.disk.flush();
        assert_eq!(std::fs::read(p.store()).unwrap(), before);
        assert_eq!(p.files(), ["sessions.json"]);
    }

    #[test]
    fn a_new_session_a_rename_an_exit_and_a_kill_are_saved_at_once() {
        let p = Persisted::new();
        let mut rig = p.started();
        assert!(!p.store().exists(), "an empty start saves nothing");

        let a = rig.attach_new();
        let saved = p.saved();
        assert_eq!(saved.len(), 1);
        assert_eq!((saved[0].id.clone(), saved[0].name.as_str(), saved[0].alive), (a.session(), "shell-1", true));
        assert_eq!(saved[0].cwd.as_deref(), Some("/home/test"));
        assert_eq!(saved[0].created_at.as_deref(), Some(rig.list()[0].created_at.as_str()));

        rig.core.rename(&a.session(), Some("build".into()));
        assert_eq!(p.saved()[0].user_name.as_deref(), Some("build"));

        // An exit closes the tab: saved at once as a past session.
        let b = rig.attach_new();
        rig.emit(1, PtyEvent::Exited);
        let saved = p.saved();
        assert_eq!(saved.iter().map(|s| (s.id.clone(), s.alive)).collect::<Vec<_>>(), [(a.session(), true)]);
        let past = store::read_store(&p.store()).plan.past;
        assert_eq!(past.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [b.session()]);
        assert!(past[0].history().unwrap().ends_with(EXIT_NOTE));

        // A killed session must not come back, and is not kept either.
        assert!(rig.core.destroy(&a.session()));
        assert!(p.saved().is_empty());
        assert_eq!(store::read_store(&p.store()).plan.past.len(), 1);
    }

    #[test]
    fn output_is_saved_by_the_timer_not_chunk_by_chunk() {
        let p = Persisted::new();
        let mut rig = p.started();
        rig.attach_new();
        assert_eq!(rig.core.persist_due(), None);
        let before = Instant::now();
        rig.output(0, b"PS> echo 1\r\n");
        let due = rig.core.persist_due().expect("a save is pending");
        assert!(due >= before + PERSIST_DELAY && due <= Instant::now() + PERSIST_DELAY);
        // More output does not push the save further away.
        rig.output(0, b"1\r\n");
        assert_eq!(rig.core.persist_due(), Some(due));
        assert!(p.saved()[0].scrollback.is_empty(), "not saved yet");

        rig.core.persist_timer_fired();
        assert_eq!(rig.core.persist_due(), None);
        assert_eq!(p.saved()[0].scrollback, b"PS> echo 1\r\n1\r\n");
        // A cwd reported by the shell is saved the same way.
        rig.output(0, b"\x1b]7;file:///srv/app\x07");
        assert!(rig.core.persist_due().is_some());
        rig.core.persist_timer_fired();
        assert_eq!(p.saved()[0].cwd.as_deref(), Some("/srv/app"));
    }

    #[test]
    fn shutdown_saves_the_sessions_before_destroying_them() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        rig.attach_new();
        rig.output(0, b"unsaved tail");
        let (reply, _done) = oneshot::channel();
        rig.core.handle(Command::Shutdown { ends: Vec::new(), reply });
        // The store holds both sessions, alive, with the output the timer
        // had not saved yet — not the empty list the destroys leave.
        let saved = p.saved();
        assert_eq!(saved.len(), 2);
        assert!(saved.iter().all(|s| s.alive));
        assert_eq!((saved[0].id.clone(), saved[0].scrollback.as_slice()), (a.session(), b"unsaved tail".as_slice()));
        assert_eq!(rig.core.persist_due(), None);
        assert_eq!(
            p.audit_lines()[1..],
            [
                "session=shell-1\tvia=server\tsession closed: server stopped",
                "session=shell-2\tvia=server\tsession closed: server stopped"
            ]
        );
    }

    // --- the split store (BT-003 FR-43..FR-48; Issue #124) -------------------

    fn history_file(p: &Persisted, id: &str) -> PathBuf {
        split::history_dir(&p.store()).join(format!("open-{id}.log"))
    }

    /// FR-44, NFR-6: a save brings what a session put out since the save
    /// before — not its history.
    #[test]
    fn a_save_brings_what_was_put_out_since_the_save_before() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        rig.output(0, &b"a line of output\r\n".repeat(4096));
        rig.core.rename(&a.session(), Some("first".into()));
        p.disk.flush();
        let size = std::fs::metadata(history_file(&p, &a.session())).unwrap().len();
        assert_eq!(size, 16 + 18 * 4096);

        // The next snapshot brings the new bytes, from where the last
        // one ended.
        rig.output(0, b"PS> next\r\n");
        let snapshot = rig.core.snapshot();
        assert_eq!((snapshot.open[0].start, snapshot.open[0].from, snapshot.open[0].bytes.as_slice()), (0, 18 * 4096, b"PS> next\r\n".as_slice()));
        // With nothing new it brings nothing.
        assert!(rig.core.snapshot().open[0].bytes.is_empty());
        // And on disk: appended to the file.
        rig.output(0, b"PS> more\r\n");
        rig.core.sessions[0].saved_to = Some(18 * 4096);
        rig.core.rename(&a.session(), Some("second".into()));
        p.disk.flush();
        assert_eq!(std::fs::metadata(history_file(&p, &a.session())).unwrap().len(), size + 20);
        let saved = p.saved();
        assert!(saved[0].scrollback.ends_with(b"a line of output\r\nPS> next\r\nPS> more\r\n"));
        assert_eq!(saved[0].user_name.as_deref(), Some("second"));
    }

    /// 3 MiB of lines into session 0 of `rig` (three times what its
    /// memory keeps), saved once on the way.
    fn three_mib(rig: &mut Rig, id: &str) -> Vec<u8> {
        let mut all = Vec::new();
        for n in 0..(3u32 << 15) {
            let line = format!("history line {n:08} 0123456789\r\n"); // 32 bytes
            rig.output(0, line.as_bytes());
            all.extend_from_slice(line.as_bytes());
            if n == 1 << 15 {
                rig.core.rename(id, Some("long".into()));
            }
        }
        all
    }

    fn file_body(p: &Persisted, name: &str) -> Vec<u8> {
        p.disk.flush();
        std::fs::read(split::history_dir(&p.store()).join(name)).unwrap()[16..].to_vec()
    }

    /// Issue #140, decision 1 (A6): histories stop being kept whole only
    /// when the disk is short of space, and never without telling: every
    /// page, the hello of a page that comes later, the audit log. What
    /// the store had stays, and can still be asked for — with the
    /// stretch that was not kept named.
    #[test]
    fn a_disk_short_of_space_stops_the_keeping_and_the_pages_are_told() {
        let p = Persisted::new();
        let room = Arc::new(AtomicU64::new(split::EASED_FROM));
        let mut rig = p.started_with_room(room.clone());
        let mut c = rig.attach_new();
        let id = c.session();
        let all = three_mib(&mut rig, &id);
        let save = |rig: &mut Rig, n: u32| {
            rig.core.rename(&id, Some(format!("save-{n}")));
            p.disk.flush();
        };
        save(&mut rig, 0);
        let notices = |c: &mut Client| -> Vec<serde_json::Value> {
            c.drain().iter().filter_map(|m| if let Outbound::Text(t) = m { serde_json::from_str::<serde_json::Value>(t.as_str()).ok() } else { None }).filter(|v| v["type"] == "history_retention").collect()
        };
        assert!(notices(&mut c).is_empty());
        assert_eq!(text_json(&rig.attach_to(&id).drain()[0])["history_stopped"], false);

        // The disk gets short. The save that finds it holds the file
        // back; the one after it tells.
        room.store(split::SHORT_BELOW - 1, Ordering::Release);
        let mut more = Vec::new();
        for n in 0..4u32 {
            for i in 0..(1u32 << 15) {
                let line = format!("later line {n} {i:08} 0123456789\r\n"); // 32 bytes
                rig.output(0, line.as_bytes());
                more.extend_from_slice(line.as_bytes());
            }
            save(&mut rig, 1 + n);
        }
        let told = notices(&mut c);
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!((&told[0]["stopped"], &told[0]["free_bytes"]), (&serde_json::json!(true), &serde_json::json!(split::SHORT_BELOW - 1)));
        let hello = text_json(&rig.attach_to(&id).drain()[0]);
        assert_eq!((&hello["history_stopped"], &hello["history_from"]), (&serde_json::json!(true), &serde_json::json!(0)));
        assert!(p.audit_lines().iter().any(|l| l.contains("the disk is short of space")), "{:?}", p.audit_lines());
        // The file did not grow by what came (4 MiB); what the store had
        // (3 MiB) is all there, as a piece.
        let file = std::fs::metadata(history_file(&p, &id)).unwrap().len();
        assert!(file <= 16 + (3 << 20), "{file}");
        assert!(file_body(&p, &format!("open-{id}.0-{}.log", all.len())) == all);
        // Asked for from the replay's first byte down: what the file
        // holds, then the stretch that was not kept, then all the store had.
        let end = all.len() + more.len();
        let (mut before, mut gaps, mut got) = (hello["replay_from"].as_u64().unwrap(), Vec::new(), 0u64);
        while before > 0 {
            let view = rig.core.older(&id, before).expect("an older part");
            let part = split::read_older(&view.history, &id, before, 1 << 20, view.cap, (view.memory_from, &view.memory)).unwrap();
            match part.gap {
                Some(gap) => gaps.push(gap),
                None => {
                    let whole = if (before as usize) <= all.len() { &all[part.from as usize..before as usize] } else { &more[part.from as usize - all.len()..before as usize - all.len()] };
                    assert!(part.bytes == whole, "{}..{before}", part.from);
                    got += part.bytes.len() as u64;
                }
            }
            assert!(part.from < before);
            before = part.from;
        }
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert_eq!(gaps[0].0, all.len() as u64, "the stretch begins where the kept history ends");
        assert!(gaps[0].1 > gaps[0].0 && (gaps[0].1 as usize) < end);
        assert_eq!(got + (gaps[0].1 - gaps[0].0), hello["replay_from"].as_u64().unwrap());

        // Room again: told once more, and the hello says so.
        room.store(split::EASED_FROM, Ordering::Release);
        rig.output(0, b"PS> \r\n");
        save(&mut rig, 9);
        rig.output(0, b"PS> \r\n");
        save(&mut rig, 10);
        let told = notices(&mut c);
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0]["stopped"], false);
        assert_eq!(text_json(&rig.attach_to(&id).drain()[0])["history_stopped"], false);
        // The next start knows the whole of it: the piece is the history's beginning.
        let mut rig = p.started();
        assert_eq!(text_json(&rig.attach_to(&id).drain()[0])["history_from"], 0);
    }

    /// Issue #140 (A2): a tab that is closed keeps its whole history as a
    /// past session — not what memory held of it — and so does the tab
    /// the session is opened again as, after a restart.
    #[test]
    fn a_closed_tab_keeps_its_whole_history_and_gives_it_to_the_tab_it_is_reopened_as() {
        let p = Persisted::new();
        let (closed, all) = {
            let mut rig = p.started();
            let a = rig.attach_new();
            let release = p.hold_writes();
            let all = three_mib(&mut rig, &a.session());
            assert!(rig.core.close(&a.session()));
            drop(release);
            assert_eq!(rig.core.list_past().sessions[0].bytes, all.len());
            (a.session(), all)
        };
        let body = file_body(&p, &format!("past-{closed}.log"));
        assert!(body == all, "past history: got {} bytes, expected {}", body.len(), all.len());

        let mut rig = p.started();
        assert_eq!(rig.core.list_past().sessions[0].bytes, all.len());
        assert!(rig.core.past[0].scrollback.is_empty());
        let info = rig.core.reopen(&closed).expect("reopened");
        rig.output(0, b"PS> ");
        let mut c = rig.attach_to(&info.id);
        let msgs = c.drain();
        let hello = text_json(&msgs[0]);
        let Outbound::Binary(replay) = &msgs[1] else { panic!("replay must be binary") };
        // The replay is what memory kept, the marker, the new output…
        let from = hello["replay_from"].as_u64().unwrap() as usize;
        assert!(0 < from && all.len() - from <= 1 << 20, "{from}");
        let mut tail = all[from..].to_vec();
        tail.extend(reopen_suffix(&all[from..]));
        tail.extend(b"PS> ");
        assert!(replay == &tail);
        // …and everything in front of it can be asked for (once the
        // reopen's save is written: the file is the tab's from then on).
        assert_eq!(hello["history_from"], 0);
        p.disk.flush();
        let view = rig.core.older(&info.id, from as u64).expect("an older part");
        let part = split::read_older(&view.history, &info.id, from as u64, 1 << 20, view.cap, (view.memory_from, &view.memory)).unwrap();
        assert!(part.more && part.bytes == all[part.from as usize..from]);
        // The file goes on as the tab's: the history, then what came after.
        rig.core.rename(&info.id, Some("again".into()));
        let body = file_body(&p, &format!("open-{}.log", info.id));
        assert!(body.len() == all.len() + tail.len() - (all.len() - from) && body.starts_with(&all) && body.ends_with(b"PS> "));
        // The next start has it as a tab with that history.
        let mut rig = p.started();
        let hello = text_json(&rig.attach_to(&info.id).drain()[0]);
        assert_eq!(hello["history_from"], 0);
        assert!(hello["replay_from"].as_u64().unwrap() > 0);
    }

    /// The same without a restart between — and with nothing written
    /// between the close and the reopen: nothing of the history is lost.
    #[test]
    fn a_tab_closed_and_reopened_at_once_keeps_its_whole_history() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        let release = p.hold_writes();
        let all = three_mib(&mut rig, &a.session());
        assert!(rig.core.close(&a.session()));
        rig.core.persist_now(); // Another save also replaces the pending close.
        let info = rig.core.reopen(&a.session()).expect("reopened");
        drop(release);
        rig.output(1, b"PS> ");
        let hello = text_json(&rig.attach_to(&info.id).drain()[0]);
        assert_eq!(hello["history_from"], 0);
        let from = hello["replay_from"].as_u64().unwrap() as usize;
        rig.core.rename(&info.id, Some("again".into()));
        let body = file_body(&p, &format!("open-{}.log", info.id));
        assert!(body.starts_with(&all) && body.ends_with(b"PS> "), "{} of {}", body.len(), all.len());
        let view = rig.core.older(&info.id, from as u64).expect("an older part");
        let part = split::read_older(&view.history, &info.id, from as u64, 1 << 20, view.cap, (view.memory_from, &view.memory)).unwrap();
        assert!(part.bytes == all[part.from as usize..from]);
        // Closed again: the past session has all of it, with what the
        // reopened tab put out.
        assert!(rig.core.close(&info.id));
        let past = file_body(&p, &format!("past-{}.log", info.id));
        assert!(past.starts_with(&all) && past.ends_with(b"PS> "));
    }

    /// Issue #140: memory keeps the newest part of a history, and the
    /// file keeps all of it. What a start reads is what memory kept.
    #[test]
    fn the_file_keeps_the_whole_history_while_memory_keeps_its_end() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        let mut all = Vec::new();
        for round in 0..6u32 {
            // (Half of the rig's `scrollback_bytes` at a time.)
            for n in 0..(1u32 << 14) {
                let line = format!("round {round} line {n:08} 0123456789\r\n"); // 32 bytes
                rig.output(0, line.as_bytes());
                all.extend_from_slice(line.as_bytes());
            }
            rig.core.rename(&a.session(), Some(format!("round-{round}")));
            p.disk.flush();
            let saved = p.saved();
            let kept = rig.core.sessions[0].scrollback.to_vec();
            assert!(saved[0].scrollback == kept, "round {round}: {} bytes are read, {} kept", saved[0].scrollback.len(), kept.len());
            assert!(kept.len() <= 1 << 20);
            let file = std::fs::read(history_file(&p, &a.session())).unwrap();
            assert!(file[16..] == all[..], "round {round}: the file has {} bytes of {}", file.len() - 16, all.len());
        }
    }

    /// More output between two saves than memory keeps: what memory let
    /// go before it was saved is brought by the next save all the same.
    #[test]
    fn output_that_memory_let_go_before_a_save_is_saved() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        rig.output(0, b"PS> first\r\n");
        rig.core.rename(&a.session(), Some("first".into()));
        p.disk.flush();
        // Three times the rig's `scrollback_bytes`, and no save between.
        let mut all = b"PS> first\r\n".to_vec();
        for n in 0..(3u32 << 15) {
            let line = format!("burst line {n:08} 0123456789abc\r\n"); // 32 bytes
            rig.output(0, line.as_bytes());
            all.extend_from_slice(line.as_bytes());
        }
        let kept = rig.core.sessions[0].scrollback.len();
        assert!(kept <= 1 << 20);
        // On disk: all of it, in one file; no piece was set aside.
        rig.core.rename(&a.session(), Some("second".into()));
        p.disk.flush();
        let file = std::fs::read(history_file(&p, &a.session())).unwrap();
        assert!(file[16..] == all[..], "the file has {} bytes of {}", file.len() - 16, all.len());
        assert_eq!(p.saved()[0].scrollback.len(), kept, "a start reads what memory kept");
        // What a save brings, looked at: what came since the save before…
        let before = all.len();
        for n in 0..(3u32 << 15) {
            let line = format!("again line {n:08} 0123456789abc\r\n");
            rig.output(0, line.as_bytes());
            all.extend_from_slice(line.as_bytes());
        }
        let snapshot = rig.core.snapshot();
        let open = &snapshot.open[0];
        assert_eq!((open.from as usize, open.bytes.len()), (before, all.len() - before));
        assert_eq!(open.start as usize, all.len() - rig.core.sessions[0].scrollback.len(), "and it says what memory keeps");
        assert!(open.bytes[..] == all[before..]);
        // …and the one after it what is new, and no more.
        rig.output(0, b"PS> ");
        let snapshot = rig.core.snapshot();
        assert_eq!((snapshot.open[0].from as usize, snapshot.open[0].bytes.as_slice()), (all.len(), b"PS> ".as_slice()));
        let mut names: Vec<String> = std::fs::read_dir(split::history_dir(&p.store())).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, [format!("open-{}.log", a.session()), format!("open-{}.marks", a.session())]);
    }

    /// A new tab that puts out more than memory keeps before its first
    /// save: all of it is in the file after that save.
    #[test]
    fn a_new_tabs_first_output_is_saved_whole_however_much_it_is() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        let mut all = Vec::new();
        for n in 0..(3u32 << 15) {
            let line = format!("first line {n:08} 0123456789abc\r\n");
            rig.output(0, line.as_bytes());
            all.extend_from_slice(line.as_bytes());
        }
        rig.core.rename(&a.session(), Some("first".into()));
        p.disk.flush();
        let file = std::fs::read(history_file(&p, &a.session())).expect("the tab's history was not saved");
        assert!(file[16..] == all[..], "the file has {} bytes of {}", file.len() - 16, all.len());
        assert_eq!(p.saved()[0].scrollback.len(), rig.core.sessions[0].scrollback.len());
    }

    /// Issue #140: the hello says where in the session's stream the
    /// replay begins, and from where on the store has the history. What
    /// lies between the two is what a page can ask for — and what the
    /// store gives it, in parts that join the replay without a seam.
    #[test]
    fn the_hello_says_where_the_replay_begins_and_the_store_gives_what_lies_before() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        let mut all = Vec::new();
        for n in 0..(3u32 << 15) {
            let line = format!("line {n:08} of the output 0123456\r\n"); // 32 bytes
            rig.output(0, line.as_bytes());
            all.extend_from_slice(line.as_bytes());
        }
        rig.core.rename(&a.session(), Some("saved".into()));
        p.disk.flush();
        let mut page = rig.attach_to(&a.session());
        let msgs = page.drain();
        let hello = text_json(&msgs[0]);
        let Outbound::Binary(replay) = &msgs[1] else { panic!("the replay") };
        let from = hello["replay_from"].as_u64().unwrap();
        assert_eq!(from as usize, all.len() - replay.len());
        assert_eq!(hello["history_from"], 0);
        // What reading the older part takes, and the parts down to the
        // stream's first byte: with the replay they are the output.
        let mut before = from;
        let mut parts: Vec<Vec<u8>> = Vec::new();
        loop {
            let view = rig.core.older(&a.session(), before).expect("a session with a store");
            let part = split::read_older(&view.history, &a.session(), before, 1 << 20, view.cap, (view.memory_from, &view.memory)).unwrap();
            before = part.from;
            parts.push(part.bytes);
            if !part.more {
                break;
            }
        }
        assert!(parts.len() >= 2 && before == 0, "{} parts down to {before}", parts.len());
        parts.reverse();
        assert!([parts.concat(), replay.clone()].concat() == all);
        // Output that no save has brought yet is read from memory.
        rig.output(0, b"not saved yet\r\n");
        let end = (all.len() + 15) as u64;
        let view = rig.core.older(&a.session(), end).unwrap();
        let part = split::read_older(&view.history, &a.session(), end, 64, view.cap, (view.memory_from, &view.memory)).unwrap();
        assert!(part.bytes.ends_with(b"not saved yet\r\n"), "{:?}", String::from_utf8_lossy(&part.bytes));
        assert!(rig.core.older("nobody", 1).is_none());
    }

    /// The whole history of a session, as a download reads it: the store's
    /// file and what memory holds behind it are every byte that was put
    /// out — saved or not yet. With no store it is what memory keeps, and
    /// what was let go is said as a gap.
    #[test]
    fn a_whole_history_is_every_byte_with_a_store_and_what_memory_keeps_without() {
        fn read(view: &WholeView, id: &str) -> (Vec<u8>, u64) {
            let (mut bytes, mut gap) = (Vec::new(), 0);
            split::read_whole(view.history.as_deref(), id, (view.memory_from, &view.memory), |part| {
                match part {
                    split::Whole::Bytes(_, b) => bytes.extend_from_slice(b),
                    split::Whole::Gap(n) => gap += n,
                }
                true
            })
            .unwrap();
            (bytes, gap)
        }
        let line = b"line of the output 0123456789ab\r\n"; // 32 bytes
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        let mut all = Vec::new();
        for _ in 0..(3u32 << 15) {
            rig.output(0, line);
            all.extend_from_slice(line);
        }
        // Not saved yet: all of it is in memory, held for the save.
        let view = rig.core.whole(&a.session()).unwrap();
        assert!(read(&view, &a.session()) == (all.clone(), 0));
        rig.core.rename(&a.session(), Some("saved".into()));
        p.disk.flush();
        rig.output(0, b"after the save\r\n");
        all.extend_from_slice(b"after the save\r\n");
        let view = rig.core.whole(&a.session()).unwrap();
        assert_eq!((view.name.as_str(), view.memory_from as usize), ("saved", all.len() - view.memory.len()));
        assert!(view.memory.len() < all.len() / 2, "memory holds {} bytes", view.memory.len());
        assert!(read(&view, &a.session()) == (all.clone(), 0));
        assert!(rig.core.whole("nobody").is_none());

        let mut bare = super::tests::rig();
        let b = bare.attach_new();
        for _ in 0..(3u32 << 15) {
            bare.output(0, line);
        }
        let view = bare.core.whole(&b.session()).unwrap();
        let (bytes, gap) = read(&view, &b.session());
        assert!(view.history.is_none() && gap > 0 && gap as usize + bytes.len() == (3 << 15) * line.len(), "{gap} + {}", bytes.len());
        assert!(bytes.ends_with(line));
    }

    /// The sizes a session's terminal had are kept with the places in its
    /// stream they hold from — in memory for this run, and as marks in
    /// the store — so that its history can be read as text at the sizes
    /// it was drawn for (BT-003 FR-55). A size that is not usable, the
    /// size it has already, and a session without a shell change nothing.
    #[test]
    fn a_sessions_sizes_are_kept_with_the_places_they_hold_from() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        let id = a.session();
        rig.output(0, b"0123456789");
        rig.core.handle(Command::Resize { session: id.clone(), cols: 120, rows: 40 });
        rig.core.handle(Command::Resize { session: id.clone(), cols: 120, rows: 40 });
        rig.core.handle(Command::Resize { session: id.clone(), cols: 0, rows: 40 });
        rig.output(0, b"abcde");
        rig.core.handle(Command::Resize { session: id.clone(), cols: 100, rows: 30 });
        // (Twice at one place: both are kept, and the later one counts.)
        rig.core.handle(Command::Resize { session: id.clone(), cols: 90, rows: 20 });
        let view = rig.core.whole(&id).unwrap();
        let sizes = vec![(0, (INITIAL_COLS, INITIAL_ROWS)), (10, (120, 40)), (15, (100, 30)), (15, (90, 20))];
        assert_eq!((view.size, &view.sizes), ((90, 20), &sizes));
        // The store has them once the session is saved.
        rig.core.rename(&id, Some("saved".into()));
        p.disk.flush();
        assert_eq!(split::read_sizes(view.history.as_deref().unwrap(), &id), sizes);

        // Without a store they are in memory all the same.
        let mut bare = super::tests::rig();
        let b = bare.attach_new();
        bare.core.handle(Command::Resize { session: b.session(), cols: 100, rows: 30 });
        assert_eq!(bare.core.whole(&b.session()).unwrap().sizes, [(0, (INITIAL_COLS, INITIAL_ROWS)), (0, (100, 30))]);
    }

    /// With no store there is nothing older than the replay: the two
    /// places are the same, and nothing can be asked for.
    #[test]
    fn without_a_store_the_history_begins_where_the_replay_does() {
        let mut rig = rig();
        let a = rig.attach_new();
        for _ in 0..(3u32 << 15) {
            rig.output(0, b"line of the output 0123456789ab\r\n");
        }
        let mut page = rig.attach_to(&a.session());
        let hello = text_json(&page.drain()[0]);
        assert!(hello["replay_from"].as_u64().unwrap() > 0);
        assert_eq!(hello["history_from"], hello["replay_from"]);
        assert!(rig.core.older(&a.session(), 100).is_none());
    }

    /// With no store, nothing is held for a save that never comes.
    #[test]
    fn without_a_store_what_memory_lets_go_is_gone() {
        let mut rig = rig();
        rig.attach_new();
        for _ in 0..(3u32 << 15) {
            rig.output(0, b"burst line 00000000 0123456789abc\r\n");
        }
        assert_eq!(rig.core.sessions[0].scrollback.unsaved(), 0);
    }

    /// FR-45, AC-31: `sessions.json` is read once, into the split layout,
    /// and is never written again.
    #[test]
    fn format_1_is_read_once_and_stays_as_it_is() {
        let p = Persisted::new();
        store::save_store(&p.store(), &[stored_record("aaaa1111", "shell-1", b"PS> old\r\n")]).unwrap();
        let one = std::fs::read(p.store()).unwrap();
        {
            let mut rig = p.started();
            // Written in the split layout at once, before anything changed.
            assert_eq!(p.files(), ["audit.log", "history", "sessions.index.json", "sessions.json"]);
            assert_eq!(store::read_store(&p.store()).layout, store::Layout::Split);
            rig.output(0, b"PS> new\r\n");
            rig.core.rename("aaaa1111", Some("renamed".into()));
            let b = rig.attach_new();
            assert!(rig.core.close(&b.session()));
            p.disk.flush();
        }
        assert_eq!(std::fs::read(p.store()).unwrap(), one, "sessions.json was written");
        assert!(!store::backup_path(&p.store()).exists());

        // The next start reads the index: what happened since is there.
        let reading = store::read_store(&p.store());
        assert_eq!((reading.layout, reading.source, reading.split_set_aside), (store::Layout::Split, store::Source::Main, false));
        assert_eq!(reading.plan.sessions[0].user_name.as_deref(), Some("renamed"));
        assert!(reading.plan.sessions[0].scrollback.ends_with(b"PS> new\r\n"));
        assert_eq!(reading.plan.past.len(), 1);
        let mut rig = p.rig();
        assert_eq!(rig.core.execute_startup_restore(Some(reading)), 1);
        let lines = p.audit_lines();
        assert!(lines[lines.len() - 2].ends_with(&format!("restored 1 session(s) from {}", p.index().display())), "{lines:?}");
        assert_eq!(lines.iter().filter(|l| **l == MIGRATED_LINE).count(), 1, "said once, by the start that read it");
        assert_eq!(std::fs::read(p.store()).unwrap(), one);
    }

    /// FR-46, AC-32: a version that only knows format 1 ran in between —
    /// what it wrote is the newer store.
    #[test]
    fn a_sessions_json_written_after_the_index_is_the_newer_store() {
        let p = Persisted::new();
        store::save_store(&p.store(), &[stored_record("aaaa1111", "shell-1", b"PS> old\r\n")]).unwrap();
        {
            let mut rig = p.started();
            rig.core.rename("aaaa1111", Some("by the new version".into()));
            p.disk.flush();
        }
        // The old version starts from `sessions.json`, and saves there.
        store::save_store(&p.store(), &[stored_record("aaaa1111", "shell-1", b"PS> old\r\nPS> by the old version\r\n"), stored_record("bbbb2222", "shell-2", b"")]).unwrap();
        let one = std::fs::read(p.store()).unwrap();

        let reading = store::read_store(&p.store());
        assert_eq!((reading.layout, reading.split_set_aside), (store::Layout::One, true));
        let mut rig = p.rig();
        assert_eq!(rig.core.execute_startup_restore(Some(reading)), 2);
        p.disk.flush();
        assert_eq!(rig.list().iter().map(|s| s.user_name.clone()).collect::<Vec<_>>(), [None, None]);
        // The layout it replaces was set aside, not deleted; the new one
        // holds what `sessions.json` held.
        let files = p.files();
        assert!(files.iter().any(|f| f.starts_with("sessions.index.json.stale-")) && files.iter().any(|f| f.starts_with("history.stale-")), "{files:?}");
        let again = store::read_store(&p.store());
        assert_eq!((again.layout, again.split_set_aside, again.plan.sessions.len()), (store::Layout::Split, false, 2));
        assert!(String::from_utf8_lossy(&again.plan.sessions[0].scrollback).starts_with("PS> old\r\nPS> by the old version\r\n"));
        assert_eq!(std::fs::read(p.store()).unwrap(), one);
    }

    /// NFR-7, AC-33: the history of a full-screen program is not read to
    /// restore it — neither for its cut nor at the first output after it.
    /// A history that had to be read for its cut (nothing said how it
    /// ended: it came from `sessions.json`) and is kept from the entry of
    /// a full-screen program says where that program's span ends. The
    /// save after it puts that into the index, and the next start does
    /// not read the history again — also where no shell follows that
    /// would print something (a session that had ended).
    #[test]
    fn a_history_that_was_read_for_its_cut_says_where_its_span_ends() {
        let mut sb = b"\x1b[?1049h".to_vec();
        sb.extend(b"\x1b[3;9Hworking ".repeat(1 << 16));
        let stored = sb.len();
        sb.extend(restore_suffix(&sb));
        let (history, _, read) = restored_history(sb.clone(), stored, None, 1 << 20);
        assert!(read);
        assert_eq!((history.base(), history.len()), (0, sb.len()), "kept from the span's entry");
        let end = history.held_span_end().expect("where the span ends is not known");
        assert!(end > stored && sb[..end].ends_with(b"\x1b[?1049l"), "{end} of {}", sb.len());
        // With that in the index, the same history is not read.
        let again = [&sb[..], &restore_suffix(&sb)[..]].concat();
        let on_disk = OnDisk { start: 0, saved: true, alt_entry: None, held_end: Some(end as u64), from: 0 };
        let (known, _, read) = restored_history(again.clone(), sb.len(), Some(on_disk), 1 << 20);
        assert!(!read, "the history was read again");
        assert_eq!((known.base(), known.len()), (0, again.len()));
    }

    #[test]
    fn a_restored_history_is_not_read_to_find_its_cut() {
        let p = Persisted::new();
        let id = {
            let mut rig = p.started();
            let a = rig.attach_new();
            rig.output(0, b"PS> app\r\n\x1b[?1049h");
            for _ in 0..3 {
                rig.output(0, &b"\x1b[3;9Hworking ".repeat(1 << 16)); // 14 bytes each: 2.6 MiB in all
            }
            rig.core.rename(&a.session(), Some("app".into()));
            p.disk.flush();
            a.session()
        };
        let reading = store::read_store(&p.store());
        let entry = "PS> app\r\n".len() as u64;
        assert_eq!(reading.on_disk[0].alt_entry, Some(entry));
        let stored = reading.plan.sessions[0].scrollback.len();
        assert_eq!(stored, 8 + 3 * 14 * (1 << 16));

        let mut rig = p.rig();
        assert_eq!(rig.core.execute_startup_restore(Some(reading)), 1);
        let session = &rig.core.sessions[0];
        assert_eq!(session.scrollback.looked(), 0);
        assert_eq!(session.scrollback.base() as u64, entry, "kept from the span's entry");
        assert!(session.scrollback.starts_with(b"\x1b[?1049h\x1b[3;9Hworking ") && session.scrollback.ends_with(b"---\x1b[0m\r\n"));
        // The store holds all of it but the marker: that is what the
        // first save brings.
        assert_eq!(session.saved_to, Some(entry as usize + stored));
        // The fresh shell's first output: the span the history begins
        // with has ended, and is not read to learn that.
        rig.output(0, b"PS> ");
        assert_eq!(rig.core.sessions[0].scrollback.looked(), 0);
        let snapshot = rig.core.snapshot();
        assert_eq!(snapshot.open[0].from as usize, entry as usize + stored);
        assert!(snapshot.open[0].bytes.len() < 400, "the marker and the prompt: {} bytes", snapshot.open[0].bytes.len());
        assert_eq!(snapshot.open[0].id, id);

        // What a restore without the index's knowledge keeps is the same.
        let sb = [rig.core.sessions[0].scrollback.to_vec()].concat();
        let (plain, _, read) = restored_history(sb[..sb.len() - 4].to_vec(), stored - "PS> app
".len(), None, 1 << 20);
        assert!(read, "without the index it is read");
        assert_eq!(plain.len() + 4, sb.len());
        let (known, _, read) = restored_history(sb[..sb.len() - 4].to_vec(), stored - "PS> app
".len(), Some(OnDisk { start: entry, saved: true, alt_entry: Some(entry), held_end: None, from: 0 }), 1 << 20);
        assert!(!read, "with it, it is not");
        assert_eq!(known.to_vec(), plain.to_vec());
    }

    /// FR-47: a history file that is not what the coordinator takes it
    /// for is written whole by the save after the one that found out.
    #[test]
    fn a_history_file_that_went_away_is_written_whole_again() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        rig.output(0, b"PS> one\r\n");
        rig.core.rename(&a.session(), Some("first".into()));
        p.disk.flush();
        std::fs::remove_file(history_file(&p, &a.session())).unwrap();

        rig.output(0, b"PS> two\r\n");
        rig.core.rename(&a.session(), Some("second".into()));
        p.disk.flush();
        // (That save could not append; the index does not claim what is
        // not there.)
        assert_eq!(p.saved()[0].scrollback, b"");
        rig.output(0, b"PS> three\r\n");
        rig.core.rename(&a.session(), Some("third".into()));
        assert_eq!(p.saved()[0].scrollback, b"PS> one\r\nPS> two\r\nPS> three\r\n");
    }

    /// FR-49, AC-34: a start does not read the histories of past
    /// sessions; opening one does.
    #[test]
    fn a_past_sessions_history_is_read_when_it_is_opened_not_at_the_start() {
        let p = Persisted::new();
        let closed = {
            let mut rig = p.started();
            let a = rig.attach_new();
            rig.output(0, b"PS> echo \x1b[32mkept\x1b[0m\r\nkept\r\n");
            assert!(rig.core.close(&a.session()));
            p.disk.flush();
            a.session()
        };
        let file = split::history_dir(&p.store()).join(format!("past-{closed}.log"));
        let written = std::fs::metadata(&file).unwrap().modified().unwrap();

        let mut rig = p.started();
        let past = rig.core.past[0].clone();
        assert!(past.scrollback.is_empty(), "the history was read at the start");
        assert_eq!(past.on_disk.as_ref().map(|on_disk| (on_disk.file.clone(), on_disk.bytes)), Some((file.clone(), 30)));
        // The list knows how long it is without reading it.
        assert_eq!(rig.core.list_past().sessions[0].bytes, 30);
        // A save names it in the index and does not write it again.
        let b = rig.attach_new();
        rig.core.rename(&b.session(), Some("another".into()));
        p.disk.flush();
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), written);
        assert_eq!(store::read_store(&p.store()).plan.past[0].bytes(), 30);

        // Opened: its text for the agent API, and its history in a tab.
        assert_eq!(rig.core.transcript(&closed, 0.0).unwrap().text, "PS> echo kept\r\nkept\r\n");
        let reopened = rig.core.reopen(&closed).unwrap();
        let session = rig.core.sessions.iter().find(|s| s.id == reopened.id).unwrap();
        assert!(session.scrollback.starts_with(b"PS> echo \x1b[32mkept\x1b[0m\r\nkept\r\n"));
        assert!(String::from_utf8_lossy(&session.scrollback).contains("--- session reopened"));
        assert!(rig.core.past.is_empty());
        assert!(p.audit_lines().iter().all(|l| !l.contains("could not be read")));
    }

    /// FR-49 with FR-47: a past session whose history file cannot be read
    /// is still a past session — reopened with no history, and said.
    #[test]
    fn a_past_session_whose_history_is_gone_reopens_empty_and_says_so() {
        let p = Persisted::new();
        let closed = {
            let mut rig = p.started();
            let a = rig.attach_new();
            rig.output(0, b"PS> gone\r\n");
            assert!(rig.core.close(&a.session()));
            p.disk.flush();
            a.session()
        };
        std::fs::remove_file(split::history_dir(&p.store()).join(format!("past-{closed}.log"))).unwrap();

        let mut rig = p.started();
        assert_eq!(rig.core.list_past().sessions.len(), 1, "the start does not look at the file, and loses nothing");
        let reopened = rig.core.reopen(&closed).unwrap();
        let session = rig.core.sessions.iter().find(|s| s.id == reopened.id).unwrap();
        let text = String::from_utf8_lossy(&session.scrollback).into_owned();
        assert!(!text.contains("gone") && text.contains("--- session reopened"), "{text:?}");
        let lines = p.audit_lines();
        assert!(
            lines.iter().any(|l| l.contains("the history of a past session could not be read and is empty (past-") && l.starts_with("session=shell-1\t")),
            "{lines:?}"
        );
    }

    /// BT-003 FR-58: the preview of a past session is its last lines,
    /// read at the sizes its terminal had — in the run that closed the
    /// tab (from memory) and after a restart (from its file and the
    /// marks beside it), and the same in both.
    #[test]
    fn a_past_session_has_a_preview_in_the_run_that_closed_it_and_after_a_restart() {
        let p = Persisted::new();
        let preview = |rig: &Rig, id: &str| crate::preview::lines(&rig.core.past_preview(id).expect("a past session")).unwrap();
        // A console of five rows: six lines, and the last row written
        // again by its position (which row that is, the size says).
        let stream = b"PS> echo a\r\nb\r\nc\r\nd\r\ne\r\nf\x1b[5;1H\x1b[KF";
        let lines = ["PS> echo a", "b", "c", "d", "e", "F"].map(String::from).to_vec();
        let (closed, quiet) = {
            let mut rig = p.started();
            let a = rig.attach_new();
            let id = a.session();
            assert!(rig.core.past_preview(&id).is_none(), "an open tab is no past session");
            rig.core.handle(Command::Resize { session: id.clone(), cols: 40, rows: 5 });
            rig.output(0, stream);
            assert!(rig.core.close(&id));
            assert_eq!(preview(&rig, &id), lines);
            // A session that wrote nothing.
            let b = rig.attach_new();
            assert!(rig.core.close(&b.session()));
            assert_eq!(preview(&rig, &b.session()), [] as [String; 0]);
            p.disk.flush();
            (id, b.session())
        };

        let mut rig = p.started();
        let source = rig.core.past_preview(&closed).unwrap();
        assert!(source.record.scrollback.is_empty() && source.record.on_disk.is_some() && source.known.is_none(), "read from the store");
        assert_eq!(crate::preview::lines(&source).unwrap(), lines);
        assert_eq!(preview(&rig, &quiet), [] as [String; 0]);
        // Asking opens nothing and changes nothing.
        assert_eq!(rig.core.list_past().sessions.len(), 2);
        assert!(rig.core.sessions.is_empty());
        // A history that cannot be read: an error (the session is still
        // there — FR-47); gone from the past sessions: no preview.
        std::fs::remove_file(split::history_dir(&p.store()).join(format!("past-{closed}.log"))).unwrap();
        assert!(crate::preview::lines(&rig.core.past_preview(&closed).unwrap()).is_err());
        assert!(rig.core.delete_past(&closed));
        assert!(rig.core.past_preview(&closed).is_none());
        assert!(rig.core.past_sizes.is_empty());
    }

    /// BT-003 FR-58: a history far longer than memory keeps of it. The
    /// preview reads the end of the file — no more than
    /// [`crate::preview::READ_MOST`], however long the file is.
    #[test]
    fn the_preview_of_a_long_history_reads_its_end_only() {
        let p = Persisted::new();
        let closed = {
            let mut rig = p.started();
            let a = rig.attach_new();
            let mut n = 0;
            // (Memory keeps 1 MiB here; the file keeps all of it.)
            for _ in 0..40 {
                let mut piece = Vec::new();
                while piece.len() < 128 * 1024 {
                    piece.extend_from_slice(format!("line {n} of a long history\r\n").as_bytes());
                    n += 1;
                }
                rig.output(0, &piece);
                rig.core.persist_now();
                p.disk.flush();
            }
            rig.output(0, b"PS> echo the end\r\nthe end\r\nPS> ");
            assert!(rig.core.close(&a.session()));
            let source = rig.core.past_preview(&a.session()).unwrap();
            let read = crate::preview::tail(&source).unwrap();
            assert!(read.bytes.len() as u64 <= crate::preview::READ_MOST, "{}", read.bytes.len());
            assert_eq!(crate::preview::last_lines(&read)[3..], ["PS> echo the end", "the end", "PS>"]);
            p.disk.flush();
            a.session()
        };
        let file = split::history_dir(&p.store()).join(format!("past-{closed}.log"));
        let held = std::fs::metadata(&file).unwrap().len();
        assert!(held > 5 * 1024 * 1024, "the file holds the whole history: {held}");

        let rig = p.started();
        let source = rig.core.past_preview(&closed).unwrap();
        let read = crate::preview::tail(&source).unwrap();
        assert!(read.bytes.len() as u64 <= crate::preview::READ_MOST, "{} of {held}", read.bytes.len());
        assert_eq!(read.at + read.bytes.len() as u64, held - 16, "the end of the file");
        let lines = crate::preview::last_lines(&read);
        assert_eq!(lines.len(), 6);
        assert!(lines[0].starts_with("line ") && lines[2].starts_with("line "), "{lines:?}");
        assert_eq!(lines[3..], ["PS> echo the end", "the end", "PS>"]);
    }

    /// BT-003 FR-58: a tab that was closed while a full-screen program
    /// was on show. Its preview is what the main screen held before the
    /// program — also when the program drew more than memory keeps, and
    /// after a restart (the store says where the program began).
    #[test]
    fn the_preview_of_a_session_closed_in_a_full_screen_program_is_what_was_before_it() {
        let p = Persisted::new();
        let before = ["PS> echo before", "before", "PS> vim notes.txt"].map(String::from).to_vec();
        let closed = {
            let mut rig = p.started();
            let a = rig.attach_new();
            rig.output(0, b"PS> echo before\r\nbefore\r\nPS> vim notes.txt\r\n\x1b[?1049h\x1b[2J\x1b[H");
            for n in 0..30 {
                let mut frames = Vec::new();
                while frames.len() < 100 * 1024 {
                    frames.extend_from_slice(format!("\x1b[{};1H\x1b[Kframe {n} drawn by the program", frames.len() % 24 + 1).as_bytes());
                }
                rig.output(0, &frames);
            }
            assert!(rig.core.close(&a.session()));
            // (Memory let go of what was in front of the program: it is
            // in the file, once the close is saved.)
            p.disk.flush();
            assert_eq!(crate::preview::lines(&rig.core.past_preview(&a.session()).unwrap()).unwrap(), before);
            a.session()
        };
        let rig = p.started();
        let source = rig.core.past_preview(&closed).unwrap();
        let read = crate::preview::tail(&source).unwrap();
        assert!(read.bytes.len() < 1024, "only what was in front of the program is read: {}", read.bytes.len());
        assert_eq!(crate::preview::last_lines(&read), before);
    }

    #[test]
    fn a_slow_disk_holds_back_one_snapshot_not_all_of_them() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        p.disk.flush();
        // The disk thread is busy; meanwhile the sessions change 50 times.
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        p.disk.run(move || {
            let _ = blocked.recv();
        });
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for n in 0..50 {
            rig.core.rename(&a.session(), Some(format!("name-{n}")));
        }
        // One write is queued for all of them …
        let counter = writes.clone();
        p.disk.run(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        release.send(()).unwrap();
        // … and it writes the newest state.
        assert_eq!(p.saved()[0].user_name.as_deref(), Some("name-49"));
        assert_eq!(writes.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The generation it replaced is the one from before the burst.
        let bak = split::read_split(&split::index_backup_path(&p.store()), &split::history_dir(&p.store())).unwrap().unwrap().plan.sessions;
        assert_eq!(bak[0].user_name, None);
    }

    #[test]
    fn a_session_whose_shell_cannot_be_started_is_reported() {
        let p = Persisted::new();
        store::save_store(&p.store(), &[stored_record("aaaa1111", "shell-3", b"x\r\n")]).unwrap();
        let mut rig = p.rig();
        *rig.backend.fail_all.lock().unwrap() = true;
        assert_eq!(rig.core.execute_startup_restore(Some(store::read_store(&p.store()))), 1);
        assert!(!rig.list()[0].alive);
        assert_eq!(
            p.audit_lines(),
            [
                "session=aaaa1111\tvia=server\tcould not start a shell: File not found".to_string(),
                "session=server\tvia=server\tsession persistence: could not start a shell for shell-3 (aaaa1111); \
                 restored as exited"
                    .to_string(),
                format!("session=server\tvia=server\tsession persistence: restored 1 session(s) from {}", p.store().display()),
                MIGRATED_LINE.to_string(),
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_store_that_cannot_be_preserved_is_never_saved_over() {
        use std::os::windows::fs::OpenOptionsExt;
        let p = Persisted::new();
        store::save_store(&p.store(), &[stored_record("old00001", "shell-3", b"backup\r\n")]).unwrap();
        store::save_store(&p.store(), &[stored_record("new00001", "shell-4", b"newer\r\n")]).unwrap();
        let original = std::fs::read(p.store()).unwrap();
        let backup = std::fs::read(store::backup_path(&p.store())).unwrap();
        // Another process holds the store open and shares nothing: it can
        // be neither read, nor moved, nor copied.
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(p.store()).unwrap();

        let mut rig = p.rig();
        assert_eq!(rig.core.execute_startup_restore(Some(store::read_store(&p.store()))), 1);
        assert_eq!(rig.list()[0].id, "old00001", "restored from the backup");
        let lines = p.audit_lines();
        assert!(lines[0].contains("could not load sessions.json (read: "), "{lines:?}");
        assert!(lines[0].ends_with("; WARNING: the original file could not be preserved"), "{lines:?}");
        assert!(lines[1].contains("saving is OFF for this run"), "{lines:?}");

        // The other process lets go. Whatever happens in this run, the
        // file that could not be preserved and its backup stay as they are.
        drop(held);
        rig.attach_new();
        rig.core.rename("old00001", Some("x".into()));
        rig.output(0, b"output");
        assert_eq!(rig.core.persist_due(), None);
        let (reply, _done) = oneshot::channel();
        rig.core.handle(Command::Shutdown { ends: Vec::new(), reply });
        p.disk.flush();
        assert_eq!(std::fs::read(p.store()).unwrap(), original);
        assert_eq!(std::fs::read(store::backup_path(&p.store())).unwrap(), backup);
        assert_eq!(p.files(), ["audit.log", "sessions.json", "sessions.json.bak"]);
    }

    #[test]
    fn a_store_that_became_readable_again_is_not_moved_aside() {
        // Read while another process was replacing it: unusable then, good
        // by the time the restore is executed.
        let p = Persisted::new();
        std::fs::write(p.store(), b"{ half written").unwrap();
        let stale = store::read_store(&p.store());
        assert!(stale.needs_quarantine);
        store::save_store(&p.store(), &[stored_record("aaaa1111", "shell-3", b"x\r\n")]).unwrap();
        std::fs::remove_file(store::backup_path(&p.store())).unwrap();

        let mut rig = p.rig();
        assert_eq!(rig.core.execute_startup_restore(Some(stale)), 1);
        assert_eq!(rig.list()[0].id, "aaaa1111");
        assert_eq!(p.files(), ["audit.log", "history", "sessions.index.json", "sessions.json"]);
        assert_eq!(p.audit_lines().len(), 2, "the restored line and the line of format 1: nothing failed to load");
    }

    #[test]
    fn with_persistence_off_nothing_is_read_or_written() {
        let p = Persisted::new();
        let mut rig = rig_with(1024, None, None);
        assert_eq!(rig.core.execute_startup_restore(None), 0);
        let c = rig.attach_new();
        rig.output(0, b"x");
        assert_eq!(rig.core.persist_due(), None);
        rig.core.destroy(&c.session());
        assert!(p.files().is_empty());
    }

    // --- the restore at start -----------------------------------------------

    /// The audit line of a start that read `sessions.json` (format 1).
    const MIGRATED_LINE: &str = "session=server\tvia=server\tsession persistence: sessions.json (format 1) was read; the sessions are kept in sessions.index.json and history/ from now on, and sessions.json stays as it is";

    fn stored_record(id: &str, name: &str, scrollback: &[u8]) -> Record {
        Record {
            id: id.into(),
            name: name.into(),
            user_name: None,
            subtitle: None,
            lock: None,
            cwd: "/work".into(),
            created_at: "2026-12-01T09:00:00.000+09:00".into(),
            alive: true,
            scrollback: scrollback.to_vec(),
        }
    }

    #[test]
    fn a_restart_restores_the_sessions_with_one_marker_each() {
        let p = Persisted::new();
        // First run: two sessions; then the server stops.
        let (alive_id, exited_id) = {
            let mut rig = p.started();
            let a = rig.attach_new();
            let b = rig.attach_new();
            rig.output(0, b"PS> echo kept\r\nkept\r\nPS> half");
            rig.core.rename(&a.session(), Some("build".into()));
            rig.output(1, b"bye\r\n");
            let (reply, _done) = oneshot::channel();
            rig.core.handle(Command::Shutdown { ends: Vec::new(), reply });
            (a.session(), b.session())
        };

        // Second run on the same directory (the first one let the disk
        // thread finish before it ended, as `main` does).
        p.disk.flush();
        // The second tab is stored as exited. This server no longer leaves
        // such a tab behind (an exit closes the tab), but a store written
        // by the Node server or by an earlier version can hold one.
        let mut file: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p.index()).unwrap()).unwrap();
        file["sessions"][1]["alive"] = false.into();
        std::fs::write(p.index(), file.to_string()).unwrap();
        let mut rig = p.rig();
        let reading = store::read_store(&p.store());
        assert_eq!(rig.core.execute_startup_restore(Some(reading)), 2);
        let list = rig.list();
        assert_eq!(list.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [alive_id.clone(), exited_id.clone()]);
        assert_eq!((list[0].name.as_str(), list[0].user_name.as_deref(), list[0].alive), ("shell-1", Some("build"), true));
        assert_eq!((list[1].name.as_str(), list[1].alive), ("shell-2", false));
        // One shell started: the exited session stays exited.
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 1);

        let mut c = rig.attach_to(&alive_id);
        let msgs = c.drain();
        assert_eq!(msgs.len(), 3, "hello, replay, replay_end: {msgs:?}");
        let Outbound::Binary(replay) = &msgs[1] else { panic!("replay must be binary") };
        let text = String::from_utf8_lossy(replay);
        assert!(text.starts_with(&format!("PS> echo kept\r\nkept\r\nPS> half\r\n{RESTORE_BOUNDARY}\r\n")), "{text:?}");
        assert_eq!(text.matches("--- session restored after restart").count(), 1);

        let mut c = rig.attach_to(&exited_id);
        let msgs = c.drain();
        assert_eq!(msgs.len(), 2, "an exited session needs no seal: {msgs:?}");
        let hello = text_json(&msgs[0]);
        assert_eq!((hello["alive"].clone(), hello["restored"].clone()), (false.into(), true.into()));
        let Outbound::Binary(replay) = &msgs[1] else { panic!("replay must be binary") };
        assert_eq!(String::from_utf8_lossy(replay).matches("--- session restored after restart").count(), 1);

        // The restore itself saved nothing; the outcome is in the audit log.
        assert_eq!(
            p.audit_lines().last().unwrap(),
            &format!("session=server\tvia=server\tsession persistence: restored 2 session(s) from {}", p.index().display())
        );
        // Saves are open again: a rename lands on disk, with the marker
        // the restored history now carries.
        rig.core.rename(&alive_id, Some("after".into()));
        let saved = p.saved();
        assert_eq!(saved[0].user_name.as_deref(), Some("after"));
        assert_eq!(String::from_utf8_lossy(&saved[0].scrollback).matches("--- session restored").count(), 1);
    }

    #[test]
    fn the_restore_runs_once() {
        let p = Persisted::new();
        store::save_store(&p.store(), &[stored_record("aaaa1111", "shell-1", b"x\r\n")]).unwrap();
        let mut rig = p.rig();
        assert_eq!(rig.core.execute_startup_restore(Some(store::read_store(&p.store()))), 1);
        // The session is deleted; a second restore must not bring it back.
        rig.core.destroy("aaaa1111");
        let again = store::StoreReading {
            path: p.store(),
            plan: RestorePlan { sessions: vec![stored("aaaa1111", "shell-1", b"x\r\n", true)], past: vec![] },
            ..store::read_store(&p.store())
        };
        assert_eq!(rig.core.execute_startup_restore(Some(again)), 0);
        assert!(rig.list().is_empty());
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 1);
        assert_eq!(p.audit_lines().len(), 2, "one outcome line and the line of format 1, from the one restore");
    }

    #[test]
    fn a_corrupt_store_is_moved_aside_and_the_server_starts_empty() {
        let p = Persisted::new();
        std::fs::write(p.store(), b"{ not a store").unwrap();
        let reading = store::read_store(&p.store());
        // Planning moved nothing.
        assert_eq!(p.files(), ["sessions.json"]);

        let mut rig = p.rig();
        assert_eq!(rig.core.execute_startup_restore(Some(reading)), 0);
        assert!(rig.list().is_empty());
        let files = p.files();
        assert_eq!(files.len(), 2, "{files:?}");
        let quarantined = files.iter().find(|f| f.starts_with("sessions.json.corrupt-")).expect("quarantined file");
        assert_eq!(std::fs::read(p.dir.join(quarantined)).unwrap(), b"{ not a store");
        assert_eq!(
            p.audit_lines(),
            [
                format!(
                    "session=server\tvia=server\tsession persistence: could not load sessions.json (parse: not valid \
                     session data (corrupt JSON or unexpected shape)); original preserved at {quarantined}"
                ),
                "session=server\tvia=server\tsession persistence: restored 0 session(s)".to_string(),
            ]
        );
        // The next save writes a fresh store; the quarantined bytes stay.
        rig.attach_new();
        assert_eq!(p.saved().len(), 1);
        assert_eq!(std::fs::read(p.dir.join(quarantined)).unwrap(), b"{ not a store");
    }

    #[test]
    fn a_corrupt_store_restores_from_the_previous_generation() {
        let p = Persisted::new();
        store::save_store(&p.store(), &[stored_record("old00001", "shell-3", b"from the backup\r\n")]).unwrap();
        store::save_store(&p.store(), &[stored_record("new00001", "shell-4", b"newer\r\n")]).unwrap();
        std::fs::write(p.store(), b"\x00\x00\x00").unwrap();

        let mut rig = p.rig();
        assert_eq!(rig.core.execute_startup_restore(Some(store::read_store(&p.store()))), 1);
        assert_eq!(rig.list()[0].id, "old00001");
        let lines = p.audit_lines();
        assert!(lines[0].contains("could not load sessions.json (parse: "), "{lines:?}");
        assert!(lines[0].contains("; original preserved at sessions.json.corrupt-"), "{lines:?}");
        assert_eq!(
            lines[1],
            "session=server\tvia=server\tsession persistence: restored 1 session(s) from sessions.json.bak"
        );
    }

    #[test]
    fn a_first_start_reports_that_there_was_nothing_to_restore() {
        let p = Persisted::new();
        let mut rig = p.rig();
        assert_eq!(rig.core.execute_startup_restore(Some(store::read_store(&p.store()))), 0);
        assert_eq!(p.audit_lines(), ["session=server\tvia=server\tsession persistence: no saved sessions to restore"]);
        assert_eq!(p.files(), ["audit.log"]);
    }

    // --- agent API ----------------------------------------------------------

    #[test]
    fn the_commands_of_a_session_are_told_with_their_exit_codes() {
        // BT-003 FR-71.
        let p = Persisted::new();
        let mut rig = p.started();
        let info = rig.core.create(Some("agent".into()), None, None).unwrap();
        let view = rig.core.commands(&info.id, 0).unwrap();
        assert_eq!(view, CommandsView { session: info.id.clone(), name: "agent".into(), alive: true, integrated: false, commands: vec![] });
        rig.output(0, b"\x1b]133;A\x07$ \x1b]133;B\x07");
        rig.core.exec(&info.id, &info.id, &info.name, "make", None);
        rig.output(0, b"make\r\n\x1b]133;C\x07building\r\n");
        let view = rig.core.commands(&info.id, 0).unwrap();
        assert!(view.integrated);
        assert_eq!(view.commands, [CommandView { n: 1, state: "running", exit: None, command: "make".into(), output: "building\r\n".into(), truncated: false }]);
        rig.output(0, b"failed\r\n\x1b]133;D;2\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        let view = rig.core.commands(&info.id, 0).unwrap();
        assert_eq!(view.commands.len(), 2);
        assert_eq!((view.commands[0].state, view.commands[0].exit, view.commands[0].output.as_str()), ("done", Some(2), "building\r\nfailed\r\n"));
        assert_eq!((view.commands[1].n, view.commands[1].state), (2, "typing"));
        assert_eq!(rig.core.commands(&info.id, 1).unwrap().commands.len(), 1, "only the newer ones");
        assert_eq!(
            serde_json::to_string(&rig.core.commands(&info.id, 2).unwrap()).unwrap(),
            format!(r#"{{"session":"{}","name":"agent","alive":true,"integrated":true,"commands":[]}}"#, info.id)
        );
        assert_eq!(
            serde_json::to_string(&view.commands[0]).unwrap(),
            r#"{"n":1,"state":"done","exit":2,"command":"make","output":"building\r\nfailed\r\n","truncated":false}"#
        );
        // A session that is not there, and one that is past: none.
        assert_eq!(rig.core.commands("nope", 0), None);
        rig.core.close(&info.id);
        assert_eq!(rig.core.commands(&info.id, 0), None);
        assert!(rig.core.transcript(&info.id, 0.0).is_some(), "(its transcript is still answered)");
    }

    #[test]
    fn a_session_created_by_the_api_runs_commands_with_nobody_attached() {
        let p = Persisted::new();
        let mut rig = p.started();
        let info = rig.core.create(Some("agent".into()), None, None).unwrap();
        assert_eq!((info.name.as_str(), info.alive, info.cwd.as_str()), ("agent", true, "/home/test"));
        assert_eq!(p.saved().len(), 1, "saved like any new session");

        // The transcript position before the command is what exec answers.
        rig.output(0, b"PS> ");
        let sent = rig.core.exec(&info.id, &info.id, &info.name, "echo hi", None);
        assert_eq!(sent, ExecOutcome::Sent { session: info.id.clone(), seq: 1 });
        assert_eq!(rig.ops(0, 1), [PtyOp::Write(b"echo hi\r".to_vec())]);
        rig.output(0, b"echo hi\r\n\x1b[32mhi\x1b[0m\r\nPS> ");

        let view = rig.core.transcript(&info.id, 1.0).unwrap();
        assert_eq!(view, TranscriptView {
            session: info.id.clone(),
            name: "agent".into(),
            seq: 2,
            alive: true,
            text: "echo hi\r\nhi\r\nPS> ".into(),
        });
        assert_eq!(rig.core.transcript(&info.id, 0.0).unwrap().text, "PS> echo hi\r\nhi\r\nPS> ");
        assert_eq!(rig.core.transcript("nope", 0.0), None);
        // The command is in the audit log, by session label.
        assert_eq!(p.audit_lines().last().unwrap(), "session=agent\tvia=api\techo hi");
    }

    #[test]
    fn exec_rejects_stale_targets_before_any_pty_write() {
        let mut rig = rig();
        let a = rig.core.create(Some("work".into()), None, None).unwrap();
        let b = rig.core.create(Some("work".into()), None, None).unwrap();
        assert_eq!(rig.core.exec(&a.id, &b.id, "work", "wrong id", None), ExecOutcome::TargetMismatch);
        rig.core.rename(&a.id, Some("Build".into())).unwrap();
        rig.core.rename(&a.id, Some("Review".into())).unwrap();
        for stale in ["work", "Build", "review"] {
            assert_eq!(rig.core.exec(&a.id, &a.id, stale, "wrong name", None), ExecOutcome::TargetMismatch);
        }
        assert!(rig.core.sessions[0].untouched);
        assert!(matches!(rig.core.exec(&a.id, &a.id, "Review", "correct", None), ExecOutcome::Sent { .. }));
        assert_eq!(rig.ops(0, 1), [PtyOp::Write(b"correct\r".to_vec())]);
        assert!(rig.ops(1, 0).is_empty());
    }

    #[test]
    fn exec_refuses_a_missing_or_exited_session() {
        let mut rig = rig();
        assert_eq!(rig.core.exec("nope", "nope", "missing", "x", None), ExecOutcome::NoSuchSession);
        // An open tab without a shell: the product ended it.
        let info = rig.core.create(None, None, None).unwrap();
        rig.core.quiesce();
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(rig.core.exec(&info.id, &info.id, &info.name, "x", None), ExecOutcome::Exited);
        let view = rig.core.transcript(&info.id, 0.0).unwrap();
        assert!(!view.alive);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(rig.ops(0, 1), [PtyOp::Kill], "nothing was typed");
        // A shell that exited on its own closed its tab: no such session.
        let gone = rig.core.create(None, None, None).unwrap();
        rig.emit(1, PtyEvent::Exited);
        assert_eq!(rig.core.exec(&gone.id, &gone.id, &gone.name, "x", None), ExecOutcome::NoSuchSession);
    }

    #[test]
    fn a_past_session_still_answers_the_transcript() {
        let p = Persisted::new();
        let mut rig = p.started();
        let info = rig.core.create(None, None, None).unwrap();
        rig.output(0, b"PS> ");
        let ExecOutcome::Sent { seq, .. } = rig.core.exec(&info.id, &info.id, &info.name, "exit", None) else { panic!("not sent") };
        assert_eq!(seq, 1);
        rig.output(0, b"\x1b[33mexit\x1b[0m\r\n");
        rig.emit(0, PtyEvent::Exited);
        assert!(rig.list().is_empty());

        // The kept history, as plain text, is one entry numbered above
        // everything the session had: the seq the agent holds reads it.
        let text = format!("PS> exit\r\n{}", strip_ansi(&String::from_utf8_lossy(EXIT_NOTE)));
        let view = rig.core.transcript(&info.id, seq as f64).unwrap();
        assert_eq!(
            view,
            TranscriptView { session: info.id.clone(), name: "shell-1".into(), seq: 3, alive: false, text: text.clone() }
        );
        assert_eq!(rig.core.transcript(&info.id, 0.0).unwrap().text, text);
        assert_eq!(rig.core.transcript(&info.id, 3.0).unwrap().text, "");
        // Typing is over for good.
        assert_eq!(rig.core.exec(&info.id, &info.id, &info.name, "x", None), ExecOutcome::NoSuchSession);

        // A tab closed by its x is read the same way; one that never
        // printed has nothing, and says so with seq 0.
        let silent = rig.core.create(None, None, None).unwrap();
        assert!(rig.core.close(&silent.id));
        let view = rig.core.transcript(&silent.id, 0.0).unwrap();
        assert_eq!((view.seq, view.alive, view.text.as_str()), (0, false, ""));

        // After a restart the history is entry 1, as a restored session's.
        rig.core.shutdown();
        p.disk.flush();
        let mut rig = p.started();
        let view = rig.core.transcript(&info.id, 0.0).unwrap();
        assert_eq!((view.seq, view.alive, view.text), (1, false, text));
        assert_eq!(rig.core.transcript(&info.id, 1.0).unwrap().text, "");

        // Reopened, the id is no past session any more; deleted, neither.
        assert!(rig.core.delete_past(&silent.id));
        assert_eq!(rig.core.transcript(&silent.id, 0.0), None);
        rig.core.reopen(&info.id).unwrap();
        assert_eq!(rig.core.transcript(&info.id, 0.0), None);
    }

    #[test]
    fn a_failed_spawn_is_reported_to_the_api_caller() {
        let mut rig = rig();
        *rig.backend.fail_all.lock().unwrap() = true;
        assert_eq!(rig.core.create(None, None, None).unwrap_err(), "spawn shell failed: File not found");
        assert!(rig.list().is_empty());
    }

    #[test]
    fn a_restored_session_offers_its_history_as_transcript_entry_one() {
        let mut rig = rig();
        rig.core.execute_restore(RestorePlan { sessions: vec![stored("s1", "shell-1", b"old \x1b[1mline\x1b[0m\r\n", true)], past: vec![] });
        let view = rig.core.transcript("s1", 0.0).unwrap();
        assert_eq!(view.seq, 1);
        assert!(view.text.starts_with("old line\r\n"), "{:?}", view.text);
        assert!(view.text.contains("--- session restored after restart"));
        rig.output(0, b"PS> ");
        assert_eq!(rig.core.transcript("s1", 1.0).unwrap().text, "PS> ");
    }

    #[test]
    fn a_restored_session_whose_cwd_vanished_retries_in_home() {
        let mut rig = rig();
        rig.backend.bad_cwds.lock().unwrap().push(PathBuf::from("/gone"));
        let mut s = stored("s1", "shell-1", b"x\r\n", true);
        s.cwd = Some("/gone".into());
        assert_eq!(rig.core.execute_restore(RestorePlan { sessions: vec![s], past: vec![] }), 1);
        let list = rig.list();
        assert!(list[0].alive);
        assert_eq!(list[0].cwd, "/home/test");
    }

    #[test]
    fn a_restored_session_that_cannot_spawn_at_all_restores_as_exited() {
        let mut rig = rig();
        *rig.backend.fail_all.lock().unwrap() = true;
        assert_eq!(rig.core.execute_restore(RestorePlan { sessions: vec![stored("s1", "shell-1", b"x\r\n", true)], past: vec![] }), 1);
        assert!(!rig.list()[0].alive);
    }

    /// Issue #254, BT-003 FR-92: a tab that got no shell at one start is
    /// not without one for ever — the next start tries again.
    #[test]
    fn a_tab_that_got_no_shell_is_given_one_at_the_next_start() {
        let p = Persisted::new();
        store::save_store(&p.store(), &[stored_record("aaaa1111", "shell-1", b"kept\r\n"), stored_record("bbbb2222", "shell-2", b"")]).unwrap();
        let mut rig = p.rig();
        *rig.backend.fail_all.lock().unwrap() = true;
        assert_eq!(rig.core.execute_startup_restore(Some(store::read_store(&p.store()))), 2);
        assert_eq!(rig.list().iter().map(|s| s.alive).collect::<Vec<_>>(), [false, false]);
        // Whatever is saved in this run, they are still tabs to start.
        rig.core.rename("aaaa1111", Some("build".into()));
        assert_eq!(p.saved().iter().map(|s| s.alive).collect::<Vec<_>>(), [true, true]);
        drop(rig);

        let mut next = p.started();
        assert_eq!(next.list().iter().map(|s| (s.id.as_str().to_string(), s.alive)).collect::<Vec<_>>(), [("aaaa1111".into(), true), ("bbbb2222".into(), true)]);
        next.core.input("aaaa1111", b"claude --resume\r".to_vec(), true);
        assert_eq!(next.ops(0, 1), [PtyOp::Write(b"claude --resume\r".to_vec())]);
    }

    /// BT-002 FR-49: a tab whose shell was not started because bt was asked to
    /// end just then is as open as before, and nothing is said of it.
    #[test]
    fn an_end_while_a_shell_is_started_leaves_the_tab_as_it_was() {
        let p = Persisted::new();
        store::save_store(&p.store(), &[stored_record("aaaa1111", "shell-1", b"one\r\n"), stored_record("bbbb2222", "shell-2", b"two\r\n")]).unwrap();
        for _ in 0..2 {
            let mut rig = p.rig();
            *rig.backend.ends_there.lock().unwrap() = Some(rig.core.ends.clone());
            assert_eq!(rig.core.execute_startup_restore(Some(store::read_store(&p.store()))), 2);
            let (reply, mut told) = oneshot::channel();
            rig.core.handle(Command::Save { reply });
            assert_eq!(told.try_recv(), Ok(Save::Done));
            assert_eq!(p.saved().iter().map(|s| s.alive).collect::<Vec<_>>(), [true, true]);
        }
        let mut next = p.started();
        assert_eq!(next.list().iter().map(|s| s.alive).collect::<Vec<_>>(), [true, true]);
        let got = next.attach_to("aaaa1111").drain();
        assert!(!got.iter().any(|m| matches!(m, Outbound::Binary(b) if String::from_utf8_lossy(b).contains("could not start"))), "{got:?}");
        assert!(!p.audit_lines().iter().any(|l| l.contains("could not start a shell")));
    }

    /// Issue #254, BT-003 FR-92: the tab says that it has no shell, why,
    /// and what to do — also one without any history.
    #[test]
    fn a_tab_that_got_no_shell_says_so_and_what_to_do() {
        let mut rig = rig();
        *rig.backend.fail_all.lock().unwrap() = true;
        let plan = RestorePlan { sessions: vec![stored("s1", "shell-1", b"kept\r\n", true), stored("s2", "shell-2", b"", true), stored("s3", "shell-3", b"old\r\n", false)], past: vec![] };
        assert_eq!(rig.core.execute_restore(plan), 3);
        for (id, history) in [("s1", "kept\r\n"), ("s2", "")] {
            let got = rig.attach_to(id).drain();
            let Outbound::Binary(replay) = &got[1] else { panic!("{id}: {got:?}") };
            let text = String::from_utf8_lossy(replay);
            assert!(text.starts_with(history), "{id}: {text:?}");
            assert_eq!(text.matches("could not start a shell for this tab: File not found").count(), 1, "{id}: {text:?}");
            // (Without a store a restart would not bring the tab back.)
            assert!(text.contains("close it and reopen it from Past sessions ---"), "{id}: {text:?}");
        }
        // One that had no shell to begin with did not fail to get one.
        let got = rig.attach_to("s3").drain();
        assert!(!got.iter().any(|m| matches!(m, Outbound::Binary(b) if String::from_utf8_lossy(b).contains("could not start"))), "{got:?}");
        // What the text says to do does it.
        *rig.backend.fail_all.lock().unwrap() = false;
        assert!(rig.core.close("s1"));
        assert!(rig.core.reopen("s1").unwrap().alive);
    }

    /// Issue #254, BT-003 FR-92: the same for a tab that gets no shell
    /// back when an update was not applied.
    #[test]
    fn a_tab_that_got_no_shell_back_after_a_handover_says_so_and_is_tried_again() {
        let p = Persisted::new();
        let mut rig = p.started();
        let id = rig.attach_new().session();
        rig.output(0, b"PS> work\r\n");
        let ticket = rig.core.ticket();
        let mut answer = proceed(&mut rig, &ticket);
        deliver_final_save(&mut rig, &p);
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(answer.try_recv().unwrap(), HandoverStep::Saved);
        *rig.backend.fail_all.lock().unwrap() = true;
        let (reply, _done) = oneshot::channel();
        rig.core.handle(Command::UpdateResume { reply });
        assert!(!rig.list()[0].alive);
        let got = rig.attach_to(&id).drain();
        assert!(matches!(&got[1], Outbound::Binary(b) if String::from_utf8_lossy(b).contains("could not start a shell for this tab: File not found")), "{got:?}");
        assert!(p.saved()[0].alive);
        assert!(p.started().list()[0].alive);
    }

    /// The start after which no shell could be started for any tab, with
    /// BT-003 FR-82 in force, as in the product.
    fn started_without_shells(p: &Persisted) -> Rig {
        let mut rig = strict(p.rig());
        *rig.backend.fail_all.lock().unwrap() = true;
        rig.core.execute_startup_restore(Some(store::read_store(&p.store())));
        rig
    }

    /// BT-003 FR-92, FR-82: what the tab tells its user to do brings it
    /// back also when nothing was ever typed into it.
    #[test]
    fn a_tab_that_got_no_shell_is_closed_and_reopened_though_nothing_was_typed() {
        let p = Persisted::new();
        let id = {
            let mut rig = strict(p.started());
            let id = rig.attach_new().session();
            rig.output(0, b"PS> ");
            rig.core.rename(&id, Some("build".into()));
            p.disk.flush();
            id
        };
        let mut rig = started_without_shells(&p);
        assert!(!rig.list()[0].alive && rig.core.sessions[0].untouched);
        *rig.backend.fail_all.lock().unwrap() = false;
        assert!(rig.core.close(&id));
        assert_eq!(rig.core.list_past().sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [id.clone()]);
        let again = rig.core.reopen(&id).unwrap();
        assert!(again.alive);
        assert_eq!(again.user_name.as_deref(), Some("build"));

        // The same after an update that was not applied.
        let p = Persisted::new();
        let mut rig = strict(p.started());
        let id = rig.attach_new().session();
        rig.output(0, b"PS> ");
        let ticket = rig.core.ticket();
        let mut answer = proceed(&mut rig, &ticket);
        deliver_final_save(&mut rig, &p);
        // While the product ends the shells, no tab can be closed.
        assert!(!rig.core.close(&id));
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(answer.try_recv().unwrap(), HandoverStep::Saved);
        assert!(!rig.core.close(&id));
        *rig.backend.fail_all.lock().unwrap() = true;
        let (reply, _done) = oneshot::channel();
        rig.core.handle(Command::UpdateResume { reply });
        assert!(!rig.list()[0].alive);
        *rig.backend.fail_all.lock().unwrap() = false;
        assert!(rig.core.close(&id));
        assert!(rig.core.reopen(&id).unwrap().alive);
    }

    /// BT-003 FR-92: starts that fail one after the other for the same
    /// reason leave one note, and what is saved stays what is shown.
    #[test]
    fn a_tab_that_gets_no_shell_at_several_starts_says_so_once() {
        let p = Persisted::new();
        store::save_store(&p.store(), &[stored_record("aaaa1111", "shell-1", b"kept\r\n"), stored_record("bbbb2222", "shell-2", b"")]).unwrap();
        let mut shown = Vec::new();
        for start in 0..4 {
            let mut rig = started_without_shells(&p);
            rig.core.rename("aaaa1111", Some(format!("start {start}")));
            p.disk.flush();
            shown.push(rig.core.sessions.iter().map(|s| s.scrollback.to_vec()).collect::<Vec<_>>());
            assert_eq!(p.saved().iter().map(|s| s.scrollback.clone()).collect::<Vec<_>>(), shown[start], "start {start}");
        }
        assert!(shown.iter().all(|s| *s == shown[0]), "{:?}", shown.iter().map(|s| s.iter().map(Vec::len).collect::<Vec<_>>()).collect::<Vec<_>>());
        let text = String::from_utf8_lossy(&shown[0][0]).into_owned();
        assert!(text.starts_with("kept\r\n"), "{text:?}");
        assert_eq!(text.matches("could not start a shell for this tab: File not found").count(), 1, "{text:?}");
        assert!(text.contains("reopen it from Past sessions, or restart the server"), "{text:?}");
        // A start that succeeds goes on after it.
        let mut rig = p.started();
        rig.output(0, b"PS> ");
        let history = rig.core.sessions[0].scrollback.to_vec();
        assert!(history.starts_with(&shown[0][0]) && history.ends_with(b"PS> "), "{:?}", String::from_utf8_lossy(&history));
        assert!(rig.list().iter().all(|s| s.alive));
    }

    // --- input, resize ------------------------------------------------------

    #[test]
    fn input_and_resize_reach_the_pty_in_order() {
        let mut rig = rig();
        let c = rig.attach_new();
        let id = c.session();
        rig.core.input(&id, b"echo hi\r".to_vec(), true);
        rig.core.handle(Command::Resize { session: id.clone(), cols: 120, rows: 40 });
        rig.core.input(&id, "日本語".as_bytes().to_vec(), true);
        assert_eq!(
            rig.ops(0, 3),
            [
                PtyOp::Write(b"echo hi\r".to_vec()),
                PtyOp::Resize(120, 40),
                PtyOp::Write("日本語".as_bytes().to_vec())
            ]
        );
    }

    #[test]
    fn a_zero_sized_resize_is_ignored() {
        let mut rig = rig();
        let c = rig.attach_new();
        let id = c.session();
        rig.core.handle(Command::Resize { session: id.clone(), cols: 0, rows: 24 });
        rig.core.handle(Command::Resize { session: id.clone(), cols: 80, rows: 0 });
        rig.core.input(&id, b"x".to_vec(), true);
        assert_eq!(rig.ops(0, 1), [PtyOp::Write(b"x".to_vec())]);
    }

    #[test]
    fn input_for_an_unknown_session_is_dropped() {
        let mut rig = rig();
        rig.attach_new();
        rig.core.input("nope", b"x".to_vec(), true);
        rig.core.handle(Command::Resize { session: "nope".into(), cols: 1, rows: 1 });
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(rig.ops(0, 0), []);
    }

    // --- exit, kill, shutdown ----------------------------------------------

    #[test]
    fn kill_closes_the_clients_kills_the_shell_and_forgets_the_session() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        let id = c.session();
        c.drain();
        assert!(rig.core.destroy(&id));
        assert_eq!(c.drain(), [Outbound::Close]);
        assert_eq!(rig.ops(0, 1), [PtyOp::Kill]);
        assert!(rig.list().is_empty());
        assert!(!rig.core.destroy(&id), "a second kill finds nothing");
        // Late PTY events for the dead session are ignored.
        rig.output(0, b"late");
        rig.emit(0, PtyEvent::Exited);
        assert!(rig.attach_to(&id).attached.is_none());
    }

    // --- a session nothing was typed into (BT-003 FR-82; Issue #248) ----------

    /// A rig in which FR-82 is in force (the rig of the other tests keeps
    /// every closed session).
    fn strict(mut rig: Rig) -> Rig {
        rig.core.keep_untouched = false;
        rig
    }

    #[test]
    fn a_tab_nothing_was_typed_into_is_closed_without_a_past_session() {
        let mut rig = strict(rig());
        let mut c = rig.attach_new();
        let id = c.session();
        rig.output(0, b"Shell 7.4\r\nPS> ");
        // What the page says on its own is written to the shell, and is
        // not typing: an answer to a query, a focus report.
        rig.core.input(&id, b"\x1b[?1;2c".to_vec(), false);
        rig.core.input(&id, b"\x1b[I".to_vec(), false);
        c.drain();

        assert!(rig.core.close(&id));
        // The page is told as for any closed tab, and the shell is ended.
        let said = c.drain();
        assert_eq!(said[said.len() - 2..], [Outbound::Text(r#"{"type":"closed","reason":"tab"}"#.into()), Outbound::Close]);
        // (The kill does not wait in the queue of the writes.)
        let ops = rig.ops(0, 3);
        assert_eq!(ops.len(), 3, "{ops:?}");
        for op in [PtyOp::Write(b"\x1b[?1;2c".to_vec()), PtyOp::Write(b"\x1b[I".to_vec()), PtyOp::Kill] {
            assert!(ops.contains(&op), "{op:?} in {ops:?}");
        }
        assert!(rig.list().is_empty());
        assert!(rig.core.list_past().sessions.is_empty(), "not kept");
        assert!(matches!(rig.core.reopen(&id), Err(ReopenError::NoSuchSession)));
        // Its label is free again for nobody: the next one is shell-2.
        assert_eq!(rig.attach_new().attached.unwrap().name, "shell-2");
    }

    #[test]
    fn what_was_typed_into_is_kept_and_so_is_what_ended_by_itself_or_said_much() {
        let mut rig = strict(rig_with_cap(1 << 20));
        let kept = |rig: &Rig| rig.core.list_past().sessions.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        // Typed into by a page.
        let a = rig.attach_new().session();
        rig.core.input(&a, b"ls\r".to_vec(), true);
        assert!(rig.core.close(&a));
        assert_eq!(kept(&rig), ["shell-1"]);
        // A command through the API.
        let b = rig.attach_new().session();
        assert!(matches!(rig.core.exec(&b, &b, "shell-2", "echo hi", None), ExecOutcome::Sent { .. }));
        assert!(rig.core.close(&b));
        assert_eq!(kept(&rig), ["shell-2", "shell-1"]);
        // A shell that ended by itself: what it said may be why.
        let _c = rig.attach_new().session();
        rig.output(2, b"shell: cannot start\r\n");
        rig.emit(2, PtyEvent::Exited);
        assert!(kept(&rig).contains(&"shell-3".to_string()), "{:?}", kept(&rig));
        // More than a shell says at its start.
        let d = rig.attach_new().session();
        rig.output(3, &vec![b'x'; UNTOUCHED_KEPT_FROM + 1]);
        assert!(rig.core.close(&d));
        assert!(kept(&rig).contains(&"shell-4".to_string()), "{:?}", kept(&rig));
        // Just a prompt, up to the bound: not kept.
        let e = rig.attach_new().session();
        rig.output(4, &vec![b'x'; UNTOUCHED_KEPT_FROM]);
        assert!(rig.core.close(&e));
        assert!(!kept(&rig).contains(&"shell-5".to_string()), "{:?}", kept(&rig));
        // A program runs in it (its profile's shell started one): kept.
        let f = rig.attach_new().session();
        rig.core.keep_if_running(&f, &|_| false);
        assert!(rig.core.sessions.iter().any(|s| s.id == f && s.untouched), "a shell at its prompt");
        rig.core.keep_if_running(&f, &|_| true);
        assert!(rig.core.close(&f));
        assert!(kept(&rig).contains(&"shell-6".to_string()), "{:?}", kept(&rig));
        // A past session opened again has a history: closed untouched, it stays.
        let again = rig.core.reopen(&a).expect("reopened");
        assert!(rig.core.close(&again.id));
        assert!(kept(&rig).contains(&"shell-1".to_string()), "{:?}", kept(&rig));
    }

    #[test]
    fn whether_something_was_typed_is_saved_at_once_and_a_restart_keeps_it() {
        let p = Persisted::new();
        let (ia, ib);
        {
            let mut rig = strict(p.started());
            (ia, ib) = (rig.attach_new().session(), rig.attach_new().session());
            rig.output(0, b"PS> ");
            rig.output(1, b"PS> ");
            rig.core.input(&ib, b"ls\r".to_vec(), true);
            p.disk.flush();
            let index: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p.index()).unwrap()).unwrap();
            let saved: Vec<(String, serde_json::Value)> =
                index["sessions"].as_array().unwrap().iter().map(|s| (s["id"].as_str().unwrap().to_string(), s["untouched"].clone())).collect();
            // (Written only while nothing was typed.)
            assert_eq!(saved, [(ia.clone(), serde_json::json!(true)), (ib.clone(), serde_json::Value::Null)]);
        }
        // The next start (a restart, or the version an update starts):
        // both are restored, with the marker.
        let mut rig = strict(p.started());
        assert_eq!(rig.list().iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [ia.clone(), ib.clone()]);
        assert!(rig.core.close(&ia));
        assert!(rig.core.close(&ib));
        assert_eq!(rig.core.list_past().sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [ib.clone()]);
        p.disk.flush();
        // …and after one more start, neither is a tab and the one is past.
        let mut rig = strict(p.started());
        assert!(rig.list().is_empty());
        assert_eq!(rig.core.list_past().sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [ib]);
    }

    // --- open tabs and past sessions (BT-003 FR-21..FR-29) --------------------

    #[test]
    fn a_session_whose_shell_has_a_child_process_has_a_program_running() {
        let mut rig = rig();
        let id = rig.attach_new().session();
        // (The shell of the rig is process 4242.)
        assert_eq!(rig.core.running_in(&id, &|pid| pid == 4242), Some(true));
        assert_eq!(rig.core.running_in(&id, &|_| false), Some(false), "a shell at its prompt");
        assert_eq!(rig.core.running_in("no-such", &|_| true), None);
        // A shell that has ended: its tab is a past session, there is nothing to ask of.
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(rig.core.running_in(&id, &|_| true), None);
    }

    #[test]
    fn closing_a_tab_ends_the_shell_and_keeps_the_session_as_a_past_session() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        let id = c.session();
        rig.core.rename(&id, Some("build".into()));
        // Nothing has been typed or printed yet: no last activity to record.
        let created_at = rig.list()[0].created_at.clone();
        rig.output(0, b"PS> echo kept\r\nkept\r\n");
        c.drain();

        assert!(rig.core.close(&id));
        assert_eq!(c.drain().last(), Some(&Outbound::Close));
        assert_eq!(rig.ops(0, 1), [PtyOp::Kill]);
        assert!(rig.list().is_empty());
        assert!(!rig.core.close(&id), "a second close finds no tab");
        assert!(!rig.core.destroy(&id), "and neither does a kill");

        let past = rig.core.list_past();
        assert_eq!(past.retention_days, PAST_RETENTION_DAYS);
        assert_eq!(past.sessions.len(), 1);
        let p = &past.sessions[0];
        assert_eq!((p.id.as_str(), p.name.as_str(), p.user_name.as_deref()), (id.as_str(), "shell-1", Some("build")));
        assert_eq!((p.created_at.as_str(), p.cwd.as_str(), p.bytes), (created_at.as_str(), "/home/test", 21));
        assert!(p.last_active_at.is_some(), "it printed");
        assert!(!p.closed_at.is_empty());

        // Late PTY events of the killed shell find no session, and the old
        // id cannot be attached to: a past session is not a tab.
        rig.output(0, b"late");
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(rig.core.list_past().sessions[0].bytes, 21);
        assert!(rig.attach_to(&id).attached.is_none());
    }

    #[test]
    fn a_tab_that_saw_no_input_or_output_has_no_last_activity() {
        let mut rig = rig();
        let c = rig.attach_new();
        assert!(rig.core.close(&c.session()));
        assert_eq!(rig.core.list_past().sessions[0].last_active_at, None);

        // Input counts as activity, as output does.
        let c = rig.attach_new();
        rig.core.input(&c.session(), b"x".to_vec(), true);
        assert!(rig.core.close(&c.session()));
        assert!(rig.core.list_past().sessions[0].last_active_at.is_some());
    }

    #[test]
    fn past_sessions_are_listed_most_recently_closed_first() {
        let mut rig = rig();
        let ids: Vec<String> = (0..3).map(|_| rig.attach_new().session()).collect();
        for id in [&ids[1], &ids[0], &ids[2]] {
            assert!(rig.core.close(id));
        }
        let listed: Vec<String> = rig.core.list_past().sessions.into_iter().map(|p| p.id).collect();
        assert_eq!(listed, [ids[2].clone(), ids[0].clone(), ids[1].clone()]);
    }

    #[test]
    fn reopening_returns_the_new_default_tab_even_when_another_group_follows() {
        let p = Persisted::new();
        let mut rig = p.started();
        let first = rig.attach_new().session();
        let other = rig.attach_new().session();
        rig.core.create_group("other", None, std::slice::from_ref(&other)).unwrap();
        let Ok(Outcome::Key(key, _)) = rig.core.act(&first, None,
            Action::Acquire { owner: "line".into(), api: true }) else { panic!("acquire") };
        rig.core.act(&first, Some(&key), Action::Close(Close::Api { close_running: true })).unwrap();
        let reopen = || Action::Reopen { api: true };
        *rig.backend.fail_all.lock().unwrap() = true;
        assert!(matches!(rig.core.act(&first, Some(&key), reopen()), Err(Denied::Shell(_))));
        assert_eq!(rig.list().len(), 1);
        assert!(matches!(rig.core.act(&first, None, reopen()), Err(Denied::Locked)));
        assert!(!p.audit_lines().iter().any(|line| line.contains("reopen new_id=")));
        *rig.backend.fail_all.lock().unwrap() = false;
        let Ok(Outcome::Info(info)) = rig.core.act(&first, Some(&key), reopen()) else { panic!("reopen") };
        assert_ne!(info.id, other);
        assert_ne!(info.id, first);
        assert_eq!(info.group, tabs::DEFAULT_GROUP);
        assert_eq!(info.lock.as_ref().unwrap().owner, "line");
        let list = rig.list();
        assert_eq!(list[0], info);
        assert_eq!(list[1].id, other);
    }

    #[test]
    fn reopening_gives_the_history_a_marker_a_fresh_shell_and_a_new_id() {
        let mut rig = rig();
        let c = rig.attach_new();
        let old_id = c.session();
        rig.core.rename(&old_id, Some("build".into()));
        let before = rig.list()[0].clone();
        rig.output(0, b"PS> echo kept\r\nkept\r\nPS> half");
        assert!(rig.core.close(&old_id));

        let info = rig.core.reopen(&old_id).expect("reopened");
        assert_ne!(info.id, old_id);
        assert_eq!(
            (&info.name, &info.user_name, &info.created_at, &info.cwd, info.alive),
            (&before.name, &before.user_name, &before.created_at, &before.cwd, true)
        );
        assert_eq!(rig.list(), [info.clone()]);
        assert!(rig.core.list_past().sessions.is_empty());
        assert_eq!(rig.core.reopen(&old_id), Err(ReopenError::NoSuchSession), "reopening twice");
        // A fresh shell, in the session's directory.
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 2);
        assert_eq!(rig.backend.spawns.lock().unwrap()[1].spec.cwd, PathBuf::from("/home/test"));

        // The fresh shell prints; then the first attach: hello(restored),
        // ONE replay — the history, the marker on a line of its own, the
        // new output — and replay_end, once.
        rig.output(1, b"PS> ");
        let mut c = rig.attach_to(&info.id);
        let msgs = c.drain();
        assert_eq!(msgs.len(), 3, "hello, one replay, replay_end: {msgs:?}");
        assert_eq!(text_json(&msgs[0])["restored"], true);
        let Outbound::Binary(replay) = &msgs[1] else { panic!("replay must be binary") };
        let mut expected = b"PS> echo kept\r\nkept\r\nPS> half".to_vec();
        expected.extend(reopen_suffix(b"PS> half"));
        expected.extend(b"PS> ");
        assert_eq!(replay, &expected);
        let text = String::from_utf8_lossy(replay);
        assert!(text.contains(&format!("PS> half\r\n{REOPEN_BOUNDARY}\r\n")), "{text:?}");
        assert_eq!(text.matches("--- session reopened").count(), 1);
        assert_eq!(text.matches("--- session restored after restart").count(), 0);
        assert_eq!(msgs[2], Outbound::Text(r#"{"type":"replay_end","restored":true}"#.into()));
        assert_eq!(rig.attach_to(&info.id).drain().len(), 2, "no second replay_end");

        // The shell killed at close reports late: nothing of it reaches
        // the reopened session, which has another id.
        rig.output(0, b"late");
        rig.emit(0, PtyEvent::Exited);
        assert!(rig.list()[0].alive);
        assert_eq!(c.drain(), []);
    }

    #[test]
    fn a_past_session_whose_shell_cannot_be_started_stays_a_past_session() {
        let mut rig = rig();
        let c = rig.attach_new();
        let id = c.session();
        rig.output(0, b"kept\r\n");
        assert!(rig.core.close(&id));
        *rig.backend.fail_all.lock().unwrap() = true;
        assert!(matches!(rig.core.reopen(&id), Err(ReopenError::Shell(_))));
        assert!(rig.list().is_empty(), "no tab without a shell");
        assert_eq!(rig.core.list_past().sessions.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), [id.as_str()]);
        // Once a shell can start again, it reopens.
        *rig.backend.fail_all.lock().unwrap() = false;
        assert!(rig.core.reopen(&id).is_ok());
    }

    #[test]
    fn closing_reopening_and_deleting_are_saved_at_once_and_only_open_tabs_restore() {
        let p = Persisted::new();
        let (open_id, closed_id) = {
            let mut rig = p.started();
            let a = rig.attach_new();
            let b = rig.attach_new();
            rig.output(1, b"PS> echo closed\r\nclosed\r\n");
            assert_eq!(p.saved().len(), 2);
            // Without past sessions the index does not name any.
            assert!(!std::fs::read_to_string(p.index()).unwrap().contains("past_sessions"));

            assert!(rig.core.close(&b.session()));
            // On disk at once: the save timer has not fired, nothing shut down.
            p.disk.flush();
            let plan = store::read_store(&p.store()).plan;
            assert_eq!(plan.sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [a.session()]);
            assert_eq!(plan.past.iter().map(|s| (s.id.clone(), s.name.as_str())).collect::<Vec<_>>(), [(b.session(), "shell-2")]);
            assert_eq!(plan.past[0].history().unwrap(), b"PS> echo closed\r\nclosed\r\n");
            (a.session(), b.session())
            // The server is killed here: nothing more is saved.
        };

        // A restart: the open tab is restored; the past session is kept,
        // gets no shell and is not a tab.
        let mut rig = p.started();
        assert_eq!(rig.list().iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [open_id.clone()]);
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 1, "one shell: the open tab's");
        assert_eq!(rig.core.list_past().sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [closed_id.clone()]);
        assert!(rig.attach_to(&closed_id).attached.is_none());
        let lines = p.audit_lines();
        assert_eq!(
            lines[lines.len() - 2..],
            [
                format!("session=server\tvia=server\tsession persistence: restored 1 session(s) from {}", p.index().display()),
                "session=server\tvia=server\tsession persistence: kept 1 past session(s)".to_string(),
            ]
        );
        // The past session's label (shell-2) is taken: a new session does
        // not get it. The counter adopted it and then counted the restored
        // tab, as a restore always does: the next label is shell-4.
        let fresh = rig.attach_new();
        assert_eq!(rig.list().iter().find(|s| s.id == fresh.session()).unwrap().name, "shell-4");

        // Reopen: saved at once as an open tab, with its history and marker.
        let reopened = rig.core.reopen(&closed_id).unwrap();
        p.disk.flush();
        let plan = store::read_store(&p.store()).plan;
        assert!(plan.past.is_empty());
        let saved = plan.sessions.iter().find(|s| s.id == reopened.id).expect("the reopened tab is saved");
        let text = String::from_utf8_lossy(&saved.scrollback);
        assert!(text.starts_with("PS> echo closed\r\nclosed\r\n") && text.matches("--- session reopened").count() == 1, "{text:?}");
        assert_eq!(saved.name, "shell-2");

        // Close it again and delete it: gone from the store, at once.
        assert!(rig.core.close(&reopened.id));
        assert_eq!(p.saved().len(), 2);
        assert!(!rig.core.delete_past(&open_id), "an open tab is not a past session");
        assert!(rig.core.delete_past(&reopened.id));
        assert!(!rig.core.delete_past(&reopened.id), "deleting twice");
        p.disk.flush();
        let plan = store::read_store(&p.store()).plan;
        assert!(plan.past.is_empty());
        assert_eq!(plan.sessions.len(), 2);
        assert!(rig.core.list_past().sessions.is_empty());
        assert_eq!(
            p.audit_lines().last().unwrap(),
            &format!("session=shell-2\tvia=server\tpast session deleted ({})", reopened.id)
        );
        // No past sessions left: the key is gone from the file again.
        assert!(!std::fs::read_to_string(p.index()).unwrap().contains("past_sessions"));
    }

    #[test]
    fn a_tab_stored_as_exited_is_still_an_open_tab() {
        // The Node server, or an earlier version, leaves a tab whose shell
        // exited in the open set. It is restored as what it is — an open
        // tab without a shell — until the user closes it.
        let p = Persisted::new();
        let mut record = stored_record("aaaa1111", "shell-1", b"bye\r\n");
        record.alive = false;
        store::save_store(&p.store(), &[record]).unwrap();
        let mut rig = p.started();
        let list = rig.list();
        assert_eq!((list.len(), list[0].id.as_str(), list[0].alive), (1, "aaaa1111", false));
        assert!(rig.core.list_past().sessions.is_empty());
        assert!(rig.backend.spawns.lock().unwrap().is_empty());
        // Closing it is the tab's × as for any other tab.
        assert!(rig.core.close("aaaa1111"));
        assert_eq!(rig.core.list_past().sessions[0].id, "aaaa1111");
    }

    #[test]
    fn past_sessions_are_kept_by_age_alone_and_dropped_after_the_retention_days() {
        let p = Persisted::new();
        let mut rig = p.started();
        // Well over any count one might think of: the number is no limit.
        let ids: Vec<String> = (0..30).map(|_| rig.attach_new().session()).collect();
        for id in &ids {
            assert!(rig.core.close(id));
        }
        assert_eq!(rig.core.list_past().sessions.len(), 30);
        assert_eq!(rig.core.list_past().retention_days, 90);
        let now = chrono::Utc::now();
        assert_eq!(rig.core.expire_past(now + chrono::Duration::days(89)), 0);
        assert!(!p.audit_lines().iter().any(|l| l.contains("past session dropped")));

        assert_eq!(rig.core.expire_past(now + chrono::Duration::days(91)), 30);
        assert!(rig.core.list_past().sessions.is_empty());
        // Dropping kept history without being asked is on record, one line each.
        let dropped: Vec<String> = p.audit_lines().into_iter().filter(|l| l.contains("past session dropped")).collect();
        assert_eq!(dropped.len(), 30);
        assert!(
            dropped[0].starts_with(&format!("session=shell-1\tvia=server\tpast session dropped ({}, closed ", ids[0]))
                && dropped[0].ends_with("): older than 90 days"),
            "{}",
            dropped[0]
        );
    }

    #[test]
    fn retention_is_evaluated_when_the_store_is_saved() {
        let p = Persisted::new();
        let days_ago = |n: i64| rfc3339(chrono::Local::now() - chrono::Duration::days(n));
        let text = format!(
            r#"{{"version":1,"sessions":[],"past_sessions":[
                {{"id":"old00001","name":"shell-1","closed_at":"{}","scrollback":""}},
                {{"id":"new00001","name":"shell-2","closed_at":"{}","scrollback":""}},
                {{"id":"nodate01","name":"shell-3","closed_at":null,"scrollback":""}},
                {{"id":"baddate1","name":"shell-4","closed_at":"some day","scrollback":""}}
            ]}}"#,
            days_ago(91),
            days_ago(89)
        );
        std::fs::write(p.store(), text).unwrap();
        // The start: the expired one goes, with its line, and the store is
        // saved without it.
        let mut rig = p.started();
        let listed: Vec<String> = rig.core.list_past().sessions.into_iter().map(|s| s.id).collect();
        assert_eq!(listed, ["baddate1", "nodate01", "new00001"]);
        let dropped: Vec<String> = p.audit_lines().into_iter().filter(|l| l.contains("past session dropped")).collect();
        assert_eq!(dropped.len(), 1);
        assert!(dropped[0].contains("(old00001, closed ") && dropped[0].ends_with("): older than 90 days"), "{}", dropped[0]);
        p.disk.flush();
        let stored = store::read_store(&p.store()).plan.past;
        assert_eq!(stored.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["new00001", "nodate01", "baddate1"]);
        // A record without a readable close time is counted from this
        // start: it is kept now and has a time to expire by.
        for record in &stored[1..] {
            let closed = chrono::DateTime::parse_from_rfc3339(record.closed_at.as_deref().unwrap()).unwrap();
            assert!(chrono::Utc::now().signed_duration_since(closed) < chrono::Duration::minutes(5));
        }
        // Any later save evaluates it again: nothing more to drop today.
        let c = rig.attach_new();
        assert!(rig.core.close(&c.session()));
        assert_eq!(rig.core.list_past().sessions.len(), 4);
    }

    #[test]
    fn a_shell_that_exits_closes_its_tab_and_the_session_becomes_a_past_session() {
        let p = Persisted::new();
        let mut rig = p.started();
        let mut a = rig.attach_new();
        let id = a.session();
        let keep = rig.attach_new();
        rig.output(0, b"PS> exit");
        a.drain();
        rig.emit(0, PtyEvent::Exited);

        // The clients see the exit note, are told the tab closed, and are
        // closed.
        let got = a.drain();
        assert_eq!(got.len(), 3, "{got:?}");
        assert_eq!(got[0], Outbound::Binary(EXIT_NOTE.to_vec()));
        assert_eq!(text_json(&got[1]), serde_json::json!({"type": "closed", "reason": "exit"}));
        assert_eq!(got[2], Outbound::Close);
        // Not a tab any more; a past session, with the exit note in its
        // history. The other tab is untouched.
        assert_eq!(rig.list().into_iter().map(|s| s.id).collect::<Vec<_>>(), [keep.session()]);
        let past = rig.core.list_past().sessions;
        assert_eq!((past.len(), past[0].id.as_str(), past[0].name.as_str()), (1, id.as_str(), "shell-1"));
        assert!(past[0].last_active_at.is_some());
        p.disk.flush();
        let stored = store::read_store(&p.store()).plan;
        assert_eq!(stored.sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [keep.session()]);
        let mut history = b"PS> exit".to_vec();
        history.extend_from_slice(EXIT_NOTE);
        assert_eq!(stored.past[0].history().unwrap(), history);
        assert!(p
            .audit_lines()
            .contains(&format!("session=shell-1\tvia=server\ttab closed: the shell exited ({id})")));
        // A second exit report (or a late one) changes nothing.
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(rig.core.list_past().sessions.len(), 1);

        // After a restart it is still a past session, not a tab.
        rig.core.shutdown();
        p.disk.flush();
        let mut rig = p.started();
        assert_eq!(rig.list().into_iter().map(|s| s.id).collect::<Vec<_>>(), [keep.session()]);
        assert_eq!(rig.core.list_past().sessions[0].id, id);
    }

    #[test]
    fn closing_a_tab_tells_its_clients_why_before_closing_them() {
        let mut rig = rig();
        let mut a = rig.attach_new();
        a.drain();
        assert!(rig.core.close(&a.session()));
        let got = a.drain();
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(text_json(&got[0]), serde_json::json!({"type": "closed", "reason": "tab"}));
        assert_eq!(got[1], Outbound::Close);
    }

    #[test]
    fn a_shell_the_product_ended_keeps_its_tab_and_is_restored_with_a_fresh_shell() {
        let p = Persisted::new();
        let mut rig = p.started();
        let mut a = rig.attach_new();
        let id = a.session();
        rig.output(0, b"PS> work\r\n");
        a.drain();

        // The update handoff ends the shells (Issue #81).
        rig.core.quiesce();
        assert_eq!(rig.ops(0, 1), [PtyOp::Kill]);
        rig.emit(0, PtyEvent::Exited);
        // The tab is still an open tab; nothing was moved to the past
        // sessions and the clients were not told the tab closed.
        assert_eq!(rig.list().into_iter().map(|s| (s.id, s.alive)).collect::<Vec<_>>(), [(id.clone(), false)]);
        assert!(rig.core.list_past().sessions.is_empty());
        assert_eq!(a.drain(), []);
        // Saved as a tab that gets a shell again, without an exit note.
        let saved = p.saved();
        assert_eq!((saved.len(), saved[0].id.as_str(), saved[0].alive), (1, id.as_str(), true));
        assert_eq!(saved[0].scrollback, b"PS> work\r\n");

        let mut rig = p.started();
        assert_eq!(rig.list().into_iter().map(|s| (s.id, s.alive)).collect::<Vec<_>>(), [(id, true)]);
        assert!(rig.core.list_past().sessions.is_empty());
    }

    // --- the session guard (BT-004) ------------------------------------

    fn token_of(ticket: &Ticket) -> Token {
        Token::parse(&ticket.token()).unwrap()
    }

    /// Go on with `ticket`; the answer, if it has come already.
    fn proceed(rig: &mut Rig, ticket: &Ticket) -> oneshot::Receiver<HandoverStep> {
        let (reply, answer) = oneshot::channel();
        rig.core.handle(Command::UpdateProceed { token: Some(token_of(ticket)), reply });
        answer
    }

    /// Wait for the disk thread's report on the final save and deliver it.
    fn deliver_final_save(rig: &mut Rig, p: &Persisted) {
        p.disk.flush();
        rig.pump();
    }

    /// Issue #391: a save that is waiting for a busy disk, one that reports
    /// (a restart of another tab) and one more after it are written in the
    /// order they were asked for. The last one is of a tab that ended: its
    /// last words are kept, and it is not open again.
    #[test]
    fn a_save_after_one_that_reports_is_not_written_before_it() {
        let p = Persisted::new();
        let mut rig = p.started();
        rig.attach_new();
        rig.output(0, b"first ");
        rig.core.persist_now();
        let release = p.hold_writes();
        rig.output(0, b"second ");
        rig.core.persist_now();
        let snapshot = rig.core.snapshot();
        let (tx, reported) = std::sync::mpsc::channel();
        rig.core.cfg.store.as_ref().unwrap().save_and_report(snapshot, None, move |saved| tx.send(saved).unwrap());
        rig.output(0, b"third");
        rig.emit(0, PtyEvent::Exited);
        drop(release);
        for next in [false, true] {
            if next {
                rig.core.persist_now();
            }
            p.disk.flush();
            let plan = store::read_store(&p.store()).plan;
            assert_eq!(plan.sessions.len(), 0, "after the next save: {next}");
            let past: Vec<_> = plan.past.iter().map(|s| String::from_utf8(s.history().unwrap().to_vec()).unwrap()).collect();
            assert!(past.len() == 1 && past[0].starts_with("first second third\r\n"), "after the next save: {next}: {past:?}");
        }
        assert!(reported.recv().unwrap());
    }

    /// BT-004 AC-1, AC-4, FR-13; Issue #81: the ticket lists the sessions,
    /// going on with it saves them, ends the shells and leaves every tab an
    /// open tab — and the answer comes only when the shells are gone.
    #[test]
    fn going_on_with_the_ticket_saves_then_ends_the_shells_and_keeps_the_tabs() {
        let p = Persisted::new();
        let mut rig = p.started();
        let mut a = rig.attach_new();
        let mut b = rig.attach_new();
        rig.output(0, b"PS> work\r\n");
        rig.output(1, b"\x1b]7;file:///srv/app\x07$ ");
        (a.drain(), b.drain());

        let ticket = rig.core.ticket();
        assert!(ticket.persist);
        assert_eq!(
            ticket.sessions.iter().map(|s| (s.name.as_str(), s.alive, s.cwd_tracked)).collect::<Vec<_>>(),
            [("shell-1", true, false), ("shell-2", true, true)]
        );
        assert_eq!(ticket.confirmation().len(), 3, "{:?}", ticket.confirmation());
        // The request changed nothing.
        assert!(!rig.core.updating_flag().load(Ordering::Acquire));
        rig.core.input(&a.session(), b"still typing".to_vec(), true);
        assert_eq!(rig.ops(0, 1), [PtyOp::Write(b"still typing".to_vec())]);

        let mut answer = proceed(&mut rig, &ticket);
        // Quiescing, in that same step: the pages are told, creation and
        // input are refused, and no shell has been touched yet.
        assert!(rig.core.updating_flag().load(Ordering::Acquire));
        assert_eq!(a.drain(), [Outbound::Text(UPDATING_MSG.into())]);
        assert_eq!(b.drain(), [Outbound::Text(UPDATING_MSG.into())]);
        rig.core.input(&a.session(), b"too late".to_vec(), true);
        assert_eq!(rig.core.exec(&a.session(), &a.session(), "shell-1", "dir", None), ExecOutcome::Updating);
        assert_eq!(rig.core.create(None, None, None), Err(UPDATING_REFUSAL.to_string()));
        assert!(!rig.core.close(&a.session()) && !rig.core.destroy(&b.session()));
        let mut refused = rig.attach_new();
        assert!(refused.attached.is_none());
        assert_eq!(text_json(&refused.drain()[0])["code"], "updating");
        assert_eq!(rig.ops(0, 1).len(), 1, "a shell was touched before the save: {:?}", rig.ops(0, 1));
        assert!(answer.try_recv().is_err());

        // The save is on disk: now the shells are ended.
        deliver_final_save(&mut rig, &p);
        assert_eq!(rig.ops(0, 2)[1], PtyOp::Kill);
        assert_eq!(rig.ops(1, 1), [PtyOp::Kill]);
        assert!(answer.try_recv().is_err(), "answered while shells were still running");
        rig.emit(0, PtyEvent::Exited);
        assert!(answer.try_recv().is_err());
        rig.emit(1, PtyEvent::Exited);
        assert_eq!(answer.try_recv().unwrap(), HandoverStep::Saved);

        // Tabs, not past sessions; nobody was told a tab closed.
        assert_eq!(rig.list().iter().map(|s| s.alive).collect::<Vec<_>>(), [false, false]);
        assert!(rig.core.list_past().sessions.is_empty());
        assert_eq!((a.drain(), b.drain()), (vec![], vec![]));
        let saved = p.saved();
        assert_eq!(saved.iter().map(|s| (s.name.as_str(), s.alive)).collect::<Vec<_>>(), [("shell-1", true), ("shell-2", true)]);
        assert_eq!(saved[0].scrollback, b"PS> work\r\n");
        assert_eq!(saved[1].cwd.as_deref(), Some("/srv/app"));

        // The old host leaves: the pages get the update signal and the
        // close — not "server stopped".
        let (reply, _done) = oneshot::channel();
        rig.core.handle(Command::Shutdown { ends: Vec::new(), reply });
        assert_eq!(a.drain(), [Outbound::Text(UPDATING_MSG.into()), Outbound::Close]);
        assert!(!p.audit_lines().iter().any(|l| l.contains("server stopped")));
        // The next version restores both, each with a fresh shell.
        let mut next = p.started();
        assert_eq!(next.list().iter().map(|s| (s.name.clone(), s.alive)).collect::<Vec<_>>(), [("shell-1".into(), true), ("shell-2".into(), true)]);
        assert!(next.core.list_past().sessions.is_empty());
    }

    /// AC-2: a creation, a close, a kill or an exit while the confirmation
    /// is shown — going on asks again and changes nothing.
    #[test]
    fn a_ticket_for_another_set_of_sessions_asks_again() {
        type Change = fn(&mut Rig, &str);
        let changes: [(&str, Change); 4] = [
            ("creation", |rig, _| drop(rig.attach_new())),
            ("close", |rig, id| assert!(rig.core.close(id))),
            ("kill", |rig, id| assert!(rig.core.destroy(id))),
            ("exit", |rig, _| rig.emit(0, PtyEvent::Exited)),
        ];
        for (what, change) in changes {
            let mut rig = rig();
            let mut a = rig.attach_new();
            rig.attach_new();
            let old = rig.core.ticket();
            change(&mut rig, &a.session());
            a.drain();
            let fresh = match proceed(&mut rig, &old).try_recv().unwrap() {
                HandoverStep::Reconfirm(ticket) => ticket,
                other => panic!("{what}: {other:?}"),
            };
            assert_ne!(fresh.generation, old.generation, "{what}");
            assert_eq!(fresh, rig.core.ticket(), "{what}");
            assert!(!rig.core.updating_flag().load(Ordering::Acquire), "{what}");
            assert!(!a.drain().contains(&Outbound::Text(UPDATING_MSG.into())), "{what}");
            // Service as usual, and the fresh ticket goes through.
            assert!(rig.core.create(None, None, None).is_ok(), "{what}");
            let fresh = rig.core.ticket();
            let _answer = proceed(&mut rig, &fresh);
            assert!(rig.core.updating_flag().load(Ordering::Acquire), "{what}");
        }
        // A ticket of another run of the product never matches.
        let (mut one, other) = (rig(), rig());
        assert!(matches!(proceed(&mut one, &other.core.ticket()).try_recv().unwrap(), HandoverStep::Reconfirm(_)));
    }

    /// AC-3: a rename or output while the confirmation is shown changes
    /// nothing about what was confirmed.
    #[test]
    fn a_rename_and_output_leave_the_ticket_valid() {
        let mut rig = rig();
        let a = rig.attach_new();
        let ticket = rig.core.ticket();
        rig.core.rename(&a.session(), Some("build".into()));
        rig.output(0, b"lots of output\r\n\x1b]7;file://host/tmp\x07");
        rig.core.handle(Command::Resize { session: a.session(), cols: 100, rows: 30 });
        assert_eq!(rig.core.ticket().generation, ticket.generation);
        let _answer = proceed(&mut rig, &ticket);
        assert!(rig.core.updating_flag().load(Ordering::Acquire));
    }

    /// AC-5, NFR-2: the final save fails — back to Running, "failed: final
    /// save", and not one session was ended.
    #[test]
    fn a_failed_final_save_resumes_service_and_ends_no_session() {
        let p = Persisted::new();
        let mut rig = p.started();
        let mut a = rig.attach_new();
        p.disk.flush();
        // The store cannot be written: a directory sits where its
        // temporary file goes.
        let blocked = p.index().with_extension("json.tmp");
        std::fs::create_dir_all(&blocked).unwrap();

        let ticket = rig.core.ticket();
        rig.output(0, b"\x1b[6n");
        let mut answered = proceed(&mut rig, &ticket);
        // (An answer that comes now is refused; it can be given again.)
        rig.core.ws_input(&a.session(), a.attached.as_ref().unwrap().client, answer(1, b"no"));
        a.drain();
        deliver_final_save(&mut rig, &p);
        assert_eq!(answered.try_recv().unwrap(), HandoverStep::FinalSaveFailed);
        assert!(!rig.core.updating_flag().load(Ordering::Acquire));
        assert_eq!(a.drain(), [Outbound::Text(RESUMED_MSG.into())]);
        // The shell was never touched and takes input again.
        rig.core.input(&a.session(), b"dir\r".to_vec(), true);
        rig.core.ws_input(&a.session(), a.attached.as_ref().unwrap().client, answer(1, b"yes"));
        assert_eq!(rig.ops(0, 2), [PtyOp::Write(b"dir\r".to_vec()), PtyOp::Write(b"yes".to_vec())]);
        assert_eq!(rig.list().iter().map(|s| s.alive).collect::<Vec<_>>(), [true]);
        assert!(rig.core.create(None, None, None).is_ok());
        assert!(p.audit_lines().iter().any(|l| l.ends_with("update: failed: final save")), "{:?}", p.audit_lines());
        std::fs::remove_dir_all(blocked).unwrap();
    }

    /// AC-5 with BT-003 FR-45: the final save is the histories as well as
    /// the index. One history that cannot be written is a final save that
    /// failed — the index went through, and still no shell is ended — and
    /// once it can be written, the final save brings all of it.
    #[test]
    fn a_final_save_whose_history_cannot_be_written_is_a_failed_final_save() {
        let p = Persisted::new();
        let mut rig = p.started();
        let mut a = rig.attach_new();
        let mut b = rig.attach_new();
        p.disk.flush();
        rig.output(0, b"PS> not on disk yet\r\n");
        rig.output(1, b"PS> the other one\r\n");
        // A directory sits where the first session's history file is.
        let file = split::history_dir(&p.store()).join(format!("open-{}.log", a.session()));
        let away = file.with_extension("log.away");
        std::fs::rename(&file, &away).unwrap();
        std::fs::create_dir(&file).unwrap();

        let ticket = rig.core.ticket();
        let mut answer = proceed(&mut rig, &ticket);
        (a.drain(), b.drain());
        deliver_final_save(&mut rig, &p);
        assert_eq!(answer.try_recv().unwrap(), HandoverStep::FinalSaveFailed);
        assert!(!rig.core.updating_flag().load(Ordering::Acquire));
        assert_eq!(a.drain(), [Outbound::Text(RESUMED_MSG.into())]);
        assert!(rig.ops(0, 0).is_empty() && rig.ops(1, 0).is_empty(), "a shell was touched");
        assert_eq!(rig.list().iter().map(|s| s.alive).collect::<Vec<_>>(), [true, true]);
        assert!(p.audit_lines().iter().any(|l| l.ends_with("update: failed: final save")), "{:?}", p.audit_lines());
        // Still in the way: still a failure, however often it is tried.
        let ticket = rig.core.ticket();
        let mut answer = proceed(&mut rig, &ticket);
        deliver_final_save(&mut rig, &p);
        assert_eq!(answer.try_recv().unwrap(), HandoverStep::FinalSaveFailed);

        // Out of the way: the save goes through, with everything.
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&away, &file).unwrap();
        let ticket = rig.core.ticket();
        let mut answer = proceed(&mut rig, &ticket);
        deliver_final_save(&mut rig, &p);
        assert_eq!(rig.ops(0, 1), [PtyOp::Kill]);
        rig.emit(0, PtyEvent::Exited);
        rig.emit(1, PtyEvent::Exited);
        assert_eq!(answer.try_recv().unwrap(), HandoverStep::Saved);
        let stored = store::read_store(&p.store());
        assert!(stored.problems.is_empty(), "{:?}", stored.problems);
        let held: Vec<String> = stored.plan.sessions.iter().map(|s| String::from_utf8_lossy(&s.scrollback).into_owned()).collect();
        assert!(held[0].contains("PS> not on disk yet\r\n") && held[1].contains("PS> the other one\r\n"), "{held:?}");
    }

    /// AC-8: with nothing alive there is nothing to confirm — but the same
    /// comparison is made, so a session born in between asks.
    #[test]
    fn with_no_session_alive_the_ticket_goes_straight_through_unless_one_is_born() {
        let mut rig = rig();
        let ticket = rig.core.ticket();
        assert!(!ticket.needs_confirmation());
        rig.attach_new();
        assert!(matches!(proceed(&mut rig, &ticket).try_recv().unwrap(), HandoverStep::Reconfirm(t) if t.needs_confirmation()));

        let mut rig = rig_with_cap(1024);
        let ticket = rig.core.ticket();
        // Saving is off and no shell runs: Saved at once.
        assert_eq!(proceed(&mut rig, &ticket).try_recv().unwrap(), HandoverStep::Saved);
        assert_eq!(proceed(&mut rig, &ticket).try_recv().unwrap(), HandoverStep::AlreadyUnderWay);
    }

    /// AC-6: what the confirmation says follows the ticket.
    #[test]
    fn the_ticket_says_when_history_is_not_restored() {
        let mut rig = rig(); // saving is off
        rig.attach_new();
        let ticket = rig.core.ticket();
        assert!(!ticket.persist);
        assert!(ticket.confirmation().iter().any(|l| l.contains("History is not restored")), "{:?}", ticket.confirmation());
    }

    /// A shell that ends by itself after going on was confirmed does not
    /// turn its tab into a past session.
    #[test]
    fn a_shell_that_exits_during_the_handover_keeps_its_tab() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        let ticket = rig.core.ticket();
        let mut answer = proceed(&mut rig, &ticket);
        rig.emit(0, PtyEvent::Exited); // before the final save is reported
        deliver_final_save(&mut rig, &p);
        assert_eq!(answer.try_recv().unwrap(), HandoverStep::Saved);
        assert!(rig.core.list_past().sessions.is_empty());
        let saved = p.saved();
        assert_eq!((saved.len(), saved[0].id.clone(), saved[0].alive), (1, a.session(), true));
    }

    #[test]
    fn what_the_old_shell_left_open_is_over_when_a_handover_is_resumed() {
        let p = Persisted::new();
        let mut rig = p.started();
        let _a = rig.attach_new();
        rig.output(0, b"PS> \x1b]0;left open");
        let ticket = rig.core.ticket();
        let _answer = proceed(&mut rig, &ticket);
        deliver_final_save(&mut rig, &p);
        rig.emit(0, PtyEvent::Exited);
        let (reply, _done) = oneshot::channel();
        rig.core.handle(Command::UpdateResume { reply });
        // Were it read on, the fresh shell's bell would end that title.
        rig.output(1, b"new\x07");
        assert_eq!(rig.list()[0].title, "");
    }

    /// The candidate did not come up: the old host takes up service again
    /// and every tab gets a shell back, under its id, with the marker.
    #[test]
    fn resuming_after_a_handover_gives_every_tab_a_fresh_shell() {
        let p = Persisted::new();
        let mut rig = p.started();
        let mut a = rig.attach_new();
        let id = a.session();
        rig.output(0, b"PS> work\r\n");
        rig.core.session_mut(&id).unwrap().shell_started = Some(Instant::now() - SHELL_STARTING);
        let ticket = rig.core.ticket();
        let mut answer = proceed(&mut rig, &ticket);
        deliver_final_save(&mut rig, &p);
        a.drain();
        // What the console writes while it is torn down is not history:
        // not shown, not kept, and nothing is saved after the final save.
        rig.output(0, b"\x1b[2J\x1b[Hgone");
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(answer.try_recv().unwrap(), HandoverStep::Saved);
        assert_eq!(a.drain(), []);
        assert!(rig.core.persist_due().is_none());
        rig.core.persist_timer_fired();
        assert_eq!(p.saved()[0].scrollback, b"PS> work\r\n");

        let (reply, mut during) = oneshot::channel();
        rig.core.handle(Command::PageList { reply });
        let (reply, _done) = oneshot::channel();
        rig.core.handle(Command::UpdateResume { reply });
        assert!(during.try_recv().unwrap().is_none());
        let (reply, mut after) = oneshot::channel();
        rig.core.handle(Command::PageList { reply });
        assert!(after.try_recv().unwrap().unwrap()[0].alive);
        assert!(!rig.core.updating_flag().load(Ordering::Acquire));
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 2);
        assert_eq!(rig.list().into_iter().map(|s| (s.id, s.alive)).collect::<Vec<_>>(), [(id.clone(), true)]);
        assert_eq!(a.drain(), [Outbound::Close]);
        rig.core.ws_input(&id, a.attached.as_ref().unwrap().client, WsInput { data: b"stale".to_vec(), ..Default::default() });
        let mut a = rig.attach_to(&id);
        let got = a.drain();
        assert!(matches!(&got[0], Outbound::Text(h) if h.contains("\"assignment\":0") && h.contains("\"starting\":true")));
        assert!(matches!(&got[1], Outbound::Binary(b) if b.ends_with(&crate::restore::restore_suffix(b"PS> work\r\n"))));
        // The fresh shell serves the same tab.
        rig.core.input(&id, b"dir\r".to_vec(), true);
        assert_eq!(rig.ops(1, 1), [PtyOp::Write(b"dir\r".to_vec())]);
        rig.output(1, b"new output");
        assert_eq!(a.drain(), [Outbound::Binary(b"new output".to_vec())]);
        // The old ticket is not good any more.
        assert!(matches!(proceed(&mut rig, &ticket).try_recv().unwrap(), HandoverStep::Reconfirm(_)));
        rig.core.persist_timer_fired();
        let saved = p.saved();
        assert!(saved[0].alive && String::from_utf8_lossy(&saved[0].scrollback).ends_with("new output"));
    }

    #[test]
    fn a_session_reopened_without_history_still_gets_the_marker() {
        let mut rig = rig();
        let a = rig.attach_new();
        // Closed before the shell printed anything.
        assert!(rig.core.close(&a.session()));
        let info = rig.core.reopen(&a.session()).unwrap();
        let mut c = rig.attach_to(&info.id);
        let got = c.drain();
        assert_eq!(text_json(&got[0])["restored"], true);
        assert_eq!(got[1], Outbound::Binary(reopen_suffix(b"")));
        assert_eq!(text_json(&got[2]), serde_json::json!({"type": "replay_end", "restored": true}));
    }

    #[test]
    fn a_new_session_never_gets_the_id_of_a_past_session() {
        let mut rig = rig();
        let mut proposals = ["aaaaaaaa", "aaaaaaaa", "bbbbbbbb", "aaaaaaaa", "bbbbbbbb", "cccccccc"].into_iter();
        rig.core.id_source = Box::new(move || proposals.next().unwrap().to_string());
        let a = rig.attach_new();
        assert!(rig.core.close(&a.session()));
        assert_eq!(rig.attach_new().session(), "bbbbbbbb");
        // Reopening issues a new id as well — not the past one, not an open one.
        assert_eq!(rig.core.reopen("aaaaaaaa").unwrap().id, "cccccccc");
    }

    #[test]
    fn reopening_uses_up_no_label_number() {
        let mut rig = rig();
        let a = rig.attach_new();
        rig.attach_new();
        assert!(rig.core.close(&a.session()));
        assert_eq!(rig.core.reopen(&a.session()).unwrap().name, "shell-1");
        let c = rig.attach_new();
        assert_eq!(rig.list().into_iter().find(|s| s.id == c.session()).unwrap().name, "shell-3");
    }

    #[test]
    fn shutdown_destroys_every_session_and_stops_the_actor() {
        let mut rig = rig();
        let mut a = rig.attach_new();
        let mut b = rig.attach_new();
        a.drain();
        b.drain();
        let (reply, mut done) = oneshot::channel();
        assert!(!rig.core.handle(Command::Shutdown { ends: Vec::new(), reply }));
        assert!(done.try_recv().is_ok());
        // Each client is told why, then closed.
        let goodbye = [Outbound::Binary(SERVER_STOPPED_NOTE.to_vec()), Outbound::Close];
        assert_eq!(a.drain(), goodbye);
        assert_eq!(b.drain(), goodbye);
        assert_eq!(rig.ops(0, 1), [PtyOp::Kill]);
        assert_eq!(rig.ops(1, 1), [PtyOp::Kill]);
    }

    // --- several sessions, list, rename, cwd --------------------------------

    #[test]
    fn sessions_are_independent() {
        let mut rig = rig();
        let mut a = rig.attach_new();
        let mut b = rig.attach(AttachTarget::New { name: Some("custom".into()), profile: None, cwd_of: None, group: None });
        a.drain();
        b.drain();
        assert_ne!(a.session(), b.session());
        rig.output(1, b"for b");
        assert_eq!(a.drain(), []);
        assert_eq!(b.drain(), [Outbound::Binary(b"for b".to_vec())]);
        let names: Vec<String> = rig.list().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["shell-1", "custom"]);
        // The counter advanced for the named session too.
        let c = rig.attach_new();
        assert_eq!(rig.list().into_iter().find(|s| s.id == c.session()).unwrap().name, "shell-3");
    }

    // --- the order of the tabs (Issue #168, BT-003 FR-59..FR-62) ------------

    fn ids(list: &[SessionInfo]) -> Vec<String> {
        list.iter().map(|s| s.id.clone()).collect()
    }

    #[test]
    fn moving_a_tab_changes_the_list_tells_every_page_and_touches_no_session() {
        let mut rig = rig();
        let mut a = rig.attach_new();
        let mut b = rig.attach_new();
        let mut c = rig.attach_new();
        let (ia, ib, ic) = (a.session(), b.session(), c.session());
        for client in [&mut a, &mut b, &mut c] {
            client.drain();
        }
        assert_eq!(ids(&rig.list()), [ia.clone(), ib.clone(), ic.clone()], "a new tab is the last one");

        // The last tab to the front: the answer is the list as it is now.
        let moved = r#"{"type":"tabs_moved"}"#;
        assert_eq!(ids(&rig.core.move_tab(&ic, Some(&ia), tabs::Into::AsPlaced).unwrap()), [ic.clone(), ia.clone(), ib.clone()]);
        assert_eq!(ids(&rig.list()), [ic.clone(), ia.clone(), ib.clone()]);
        // Every page is told, whichever tab it shows.
        for client in [&mut a, &mut b, &mut c] {
            assert_eq!(client.drain(), [Outbound::Text(moved.into())]);
        }
        // Forward, to in front of a later tab; and to the end.
        assert_eq!(ids(&rig.core.move_tab(&ic, Some(&ib), tabs::Into::AsPlaced).unwrap()), [ia.clone(), ic.clone(), ib.clone()]);
        assert_eq!(ids(&rig.core.move_tab(&ia, None, tabs::Into::AsPlaced).unwrap()), [ic.clone(), ib.clone(), ia.clone()]);
        for client in [&mut a, &mut b, &mut c] {
            assert_eq!(client.drain().len(), 2);
        }

        // A move to where the tab is: nothing changes, nothing is said.
        assert_eq!(ids(&rig.core.move_tab(&ic, Some(&ic), tabs::Into::AsPlaced).unwrap()), [ic.clone(), ib.clone(), ia.clone()]);
        assert_eq!(ids(&rig.core.move_tab(&ic, Some(&ib), tabs::Into::AsPlaced).unwrap()), [ic.clone(), ib.clone(), ia.clone()]);
        assert_eq!(ids(&rig.core.move_tab(&ia, None, tabs::Into::AsPlaced).unwrap()), [ic.clone(), ib.clone(), ia.clone()]);
        // A tab that is not there (closed meanwhile), as the one to move
        // or as the place: refused, and nothing changes.
        assert_eq!(rig.core.move_tab("nope", Some(&ia), tabs::Into::AsPlaced).unwrap_err(), MoveError::NoSuchTab);
        assert_eq!(rig.core.move_tab(&ia, Some("nope"), tabs::Into::AsPlaced).unwrap_err(), MoveError::NoSuchPlace);
        assert_eq!(ids(&rig.list()), [ic.clone(), ib.clone(), ia.clone()]);
        for client in [&mut a, &mut b, &mut c] {
            assert_eq!(client.drain(), []);
        }

        // No session was touched: the three shells of the start, nothing
        // sent to any of them, every page still attached to its own.
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 3);
        for n in 0..3 {
            assert_eq!(rig.ops(n, 0), []);
        }
        rig.output(0, b"for a");
        assert_eq!(a.drain(), [Outbound::Binary(b"for a".to_vec())]);
        assert!(rig.list().iter().all(|s| s.alive));
        // A tab opened after a move is the last one.
        let d = rig.attach_new();
        assert_eq!(ids(&rig.list()), [ic, ib, ia, d.session()]);
    }

    #[test]
    fn the_order_of_the_tabs_is_saved_at_once_and_a_restart_keeps_it() {
        let p = Persisted::new();
        let (ia, ib, ic);
        {
            let mut rig = p.started();
            (ia, ib, ic) = (rig.attach_new().session(), rig.attach_new().session(), rig.attach_new().session());
            rig.core.move_tab(&ic, Some(&ia), tabs::Into::AsPlaced).unwrap();
            // At once: no timer is waited for.
            assert_eq!(p.saved().iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [ic.clone(), ia.clone(), ib.clone()]);
        }
        // The next start (a restart, or the version an update starts)
        // reads the store: the tabs are in the order they were left in,
        // though they were created in another.
        let mut rig = p.started();
        assert_eq!(ids(&rig.list()), [ic.clone(), ia.clone(), ib.clone()]);
        rig.core.move_tab(&ib, Some(&ic), tabs::Into::AsPlaced).unwrap();
        p.disk.flush();
        drop(rig);
        assert_eq!(ids(&p.started().list()), [ib, ic, ia]);
    }

    #[test]
    fn a_store_written_before_tabs_could_be_moved_is_listed_by_creation_time_as_it_was() {
        // Such a version listed the sessions by `created_at`, whatever
        // their order in the store: the tabs are where they were.
        let p = Persisted::new();
        let record = |id: &str, created_at: &str| store::Record { created_at: created_at.into(), ..stored_record(id, "shell-1", b"x\r\n") };
        store::save_store(
            &p.store(),
            &[
                record("cccc3333", "2026-12-03T00:00:00.000+09:00"),
                record("aaaa1111", "2026-12-01T00:00:00.000+09:00"),
                record("bbbb2222", "2026-12-02T00:00:00.000+09:00"),
            ],
        )
        .unwrap();
        {
            let mut rig = p.started();
            assert_eq!(ids(&rig.list()), ["aaaa1111", "bbbb2222", "cccc3333"]);
            // From here on the order is the one the tabs are given.
            rig.core.move_tab("aaaa1111", None, tabs::Into::AsPlaced).unwrap();
            p.disk.flush();
        }
        assert_eq!(ids(&p.started().list()), ["bbbb2222", "cccc3333", "aaaa1111"]);
        p.disk.flush();
        // The index says that its order is the order of the tabs. One that
        // does not (such a version wrote it since) is listed as that
        // version listed it.
        let index = std::fs::read_to_string(p.index()).unwrap();
        let said = "  \"tab_order\": true,\n";
        assert!(index.contains(said), "{index}");
        // (Such a version wrote no groups either.)
        let mut older: serde_json::Value = serde_json::from_str(&index).unwrap();
        older.as_object_mut().unwrap().remove("tab_order");
        older.as_object_mut().unwrap().remove("groups");
        std::fs::write(p.index(), serde_json::to_string_pretty(&older).unwrap()).unwrap();
        assert_eq!(ids(&p.started().list()), ["aaaa1111", "bbbb2222", "cccc3333"]);
    }

    #[test]
    fn assignment_checks_every_target_before_any_write() {
        let mut rig = rig();
        let mut a = rig.attach_new();
        let b = rig.attach_new().session();
        let id = a.session();
        let client = a.attached.as_ref().unwrap().client;
        let cast = |target: &str, n: Json| WsInput {
            data: b"ok".to_vec(), also: vec![target.to_owned()],
            assignments: Some(HashMap::from([(target.to_owned(), n)])), ..Default::default()
        };
        rig.core.session_mut(&b).unwrap().binding.assignment = Json::from("changed");
        for (target, n) in [("gone", Json::from(0)), (&b, Json::from(0)), (&b, Json::from("changed"))] {
            rig.core.session_mut(&b).unwrap().alive = n != "changed";
            rig.core.ws_input(&id, client, cast(target, n));
            assert!(a.drain().contains(&Outbound::Text(r#"{"type":"input-rejected","code":"assignment_mismatch"}"#.into())));
        }
        rig.core.session_mut(&b).unwrap().alive = true;
        rig.core.ws_input(&id, client, WsInput { also: vec![b.clone()], ..Default::default() });
        assert!(rig.list().iter().all(|s| rig.core.session_mut(&s.id).unwrap().untouched));
        rig.core.ws_input(&id, client, cast(&b, Json::from("changed")));
        for i in 0..2 { assert_eq!(rig.ops(i, 1), [PtyOp::Write(b"ok".to_vec())]); }
    }

    #[test]
    fn deleted_profile_retains_only_referenced_names_and_never_rebinds_by_name() {
        let p = Persisted::new();
        let mut rig = p.started();
        let path = p.dir.join("profiles.json");
        rig.core.cfg.profiles_path = Some(path.clone());
        let edit = |revision| serde_json::json!({"revision":revision,"name":"project",
            "env":[{"name":"TEST","mode":"private","value":"old-marker"}]});
        let id = rig.core.manage("/profiles",edit(0),None).unwrap()["id"].clone();
        let mut make = || rig.core.create(None,Some("project".into()),None).unwrap().id;
        let (live, stopped, past) = (make(), make(), make());
        rig.core.session_mut(&stopped).unwrap().alive = false;
        let acquire = Action::Acquire { owner:"agent".into(),api:true };
        let Ok(Outcome::Key(key, _)) = rig.core.act(&past, None, acquire) else { panic!("lock") };
        rig.core.act(&past,Some(&key),Action::Close(Close::Ui { unless_running: false })).unwrap();
        let delete = serde_json::json!({"id":id,"revision":1,"counts":[1,1,1]});
        rig.core.manage("/profiles/delete",delete,None).unwrap();
        assert!(rig.core.session_mut(&live).unwrap().alive);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("old-marker"));
        assert_ne!(rig.core.manage("/profiles",edit(2),None).unwrap()["id"],id);
        assert!(rig.core.reopen(&past).is_err());
        assert!(rig.core.past.iter().any(|s| s.id==past && s.lock.is_some()));
        rig.core.destroy(&live);
        rig.core.destroy(&stopped);
        let name = || Catalog::load(&path).unwrap().deleted_name(id.as_str().unwrap()).map(str::to_owned);
        assert_eq!(name().as_deref(),Some("project"));
        assert!(rig.core.delete_past(&past));
        assert_eq!(name(),None);
    }

    #[test]
    fn profile_handover_reads_committed_values_even_without_a_session_store() {
        let p = Persisted::new();
        let path = p.dir.join("profiles.json");
        let mut old = p.rig();
        old.core.cfg.profiles_path = Some(path.clone());
        old.core.execute_startup_restore(Some(store::read_store(&p.store())));
        let mut candidate = rig();
        candidate.core.cfg.profiles_path = Some(path.clone());
        let mut broken = rig();
        broken.core.cfg.profiles_path = Some(path.clone());
        let edit = |revision, id, value| serde_json::json!({"revision":revision,"id":id,"name":"project",
            "env":[{"name":"TEST","value":value,"mode":"private"}],"unset":["INHERITED"]});
        let id = old.core.manage("/profiles",edit(0,Json::Null,"first"),None).unwrap()["id"].clone();
        let session = old.core.create(None,Some("project".into()),None).unwrap().id;
        old.core.manage("/profiles",edit(1,id.clone(),"second"),None).unwrap();
        p.disk.flush();
        candidate.core.execute_startup_restore(None);
        candidate.core.create(None,Some("project".into()),None).unwrap();
        candidate.core.create(None,None,None).unwrap();
        let spawns = candidate.backend.spawns.lock().unwrap();
        assert!(spawns[0].spec.env.iter().any(|(k,v)| k=="TEST" && v=="second"));
        assert_eq!(spawns[0].spec.unset, ["INHERITED"]);
        assert!(spawns[1].spec.env.iter().all(|(k,_)| k!="TEST" && k!=runtime::MARKER));
        let good = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"broken").unwrap();
        broken.core.execute_startup_restore(None);
        assert!(broken.core.create(None,Some("project".into()),None).is_err());
        assert!(broken.core.create(None,Some("alt".into()),None).is_ok());
        let mut held = p.rig();
        held.core.cfg.profiles_path = Some(path.clone());
        held.core.execute_startup_restore(Some(store::read_store(&p.store())));
        assert!(held.list()[0].binding.profile_pending);
        assert!(held.backend.spawns.lock().unwrap().is_empty());
        std::fs::write(&path, good).unwrap();
        held.core.sessions[0].shell_started = Some(Instant::now() - SHELL_STARTING);
        held.core.manage("/profiles/start", serde_json::json!({"session":session,"profile_id":id}),None).unwrap();
        assert!(held.core.sessions[0].shell_started.unwrap().elapsed() < SHELL_STARTING, "a shell started in a tab that was there");
        assert!(held.list()[0].alive && held.list()[0].binding.assignment != 0);
    }

    #[test]
    fn held_profile_recovery_rejects_an_assignment_lost_across_restart() {
        for source in ["pending write", "backup", "blocked"] {
            let p = Persisted::new();
            let path = p.dir.join("profiles.json");
            let restore = |reading| {
                let mut rig = p.rig();
                rig.core.cfg.profiles_path = Some(path.clone());
                rig.core.execute_startup_restore(Some(reading));
                rig
            };
            let mut original = restore(store::read_store(&p.store()));
            let db = original.core.catalog.as_mut().unwrap();
            let mut create = |revision, name| db.edit(serde_json::json!({"name":name,"env":[],"revision":revision}),&[]).unwrap();
            let (a,b,c) = (create(0,"a"),create(1,"b"),create(2,"c"));
            let id = original.core.create(None,Some(Choice::Managed(a.clone())),None).unwrap().id;
            original.core.catalog.as_mut().unwrap().delete(&a,3,true).unwrap();
            p.disk.flush();
            let mut seat = restore(store::read_store(&p.store()));
            let start = |rig:&mut Rig, profile:&str| {
                assert!(rig.core.session_mut(&id).unwrap().binding.profile_pending);
                let request = serde_json::json!({"session":id,"profile_id":profile});
                rig.core.manage("/profiles/start",request,None).unwrap();
                rig.core.session_mut(&id).unwrap().binding.assignment.clone()
            };
            seat.core.saves_blocked = source == "blocked";
            let delayed = (source == "pending write").then(|| p.hold_writes());
            let stale = start(&mut seat,&b);
            assert_ne!(stale,0);
            if source == "backup" {
                p.disk.flush();
                assert!(split::index_backup_path(&p.store()).exists());
                std::fs::write(p.index(),b"broken").unwrap();
            }
            let previous = store::read_store(&p.store());
            drop(delayed);
            p.disk.flush();
            assert_eq!(previous.bindings[&id].assignment,0,"{source}");
            let mut now = restore(previous);
            let fresh = start(&mut now,&c);
            assert_ne!(stale,fresh);
            let (reply,mut result) = oneshot::channel();
            now.core.handle(Command::Exec {
                session:id.clone(),expected_session:id.clone(),expected_name:"shell-1".into(),
                expected_assignment:Some(stale.clone()),command:"stale".into(),key:None,reply
            });
            assert_eq!(result.try_recv().unwrap(),ExecOutcome::TargetMismatch);
            let mut sender = now.attach_new();
            now.core.ws_input(&sender.session(),sender.attached.as_ref().unwrap().client,WsInput {
                also:vec![id.clone()],assignments:Some(HashMap::from([(id.clone(),stale)])),
                data:b"stale".to_vec(),..Default::default()
            });
            assert!(sender.drain().contains(&Outbound::Text(r#"{"type":"input-rejected","code":"assignment_mismatch"}"#.into())));
            assert!(now.core.sessions.iter().all(|s| s.untouched));
        }
    }

    #[test]
    fn config_baseline_and_rollback_do_not_reuse_assignments() {
        let p = Persisted::new();
        let mut first = p.started();
        let id = first.core.create(None, Some("alt".into()), None).unwrap().id;
        p.disk.flush();
        let mut legacy: Json = serde_json::from_slice(&std::fs::read(p.index()).unwrap()).unwrap();
        legacy["sessions"][0].as_object_mut().unwrap().remove("binding");
        std::fs::write(p.index(), legacy.to_string()).unwrap();
        let mut base = p.started();
        assert_eq!(base.list()[0].binding.assignment, 0);
        base.core.persist_now();
        p.disk.flush();
        let saved = std::fs::read(p.index()).unwrap();
        let mut seen = vec![];
        for change in ["program", "args", "args"] {
            std::fs::write(p.index(), &saved).unwrap();
            let mut rig = p.rig();
            let shell = &mut rig.core.cfg.profiles[0].shell;
            if change == "program" { shell.program.push('2'); } else { shell.args.push("new".into()); }
            rig.core.execute_startup_restore(Some(store::read_store(&p.store())));
            let binding = rig.core.session_mut(&id).unwrap().binding.clone();
            assert!(!binding.accepts(None) && !binding.accepts(Some(&Json::from(0))));
            assert!(!seen.contains(&binding.assignment));
            seen.push(binding.assignment);
            p.disk.flush();
        }
    }

    #[test]
    fn session_lock_checks_entire_cast_before_writing() {
        let mut rig = rig();
        let mut a = rig.attach_new();
        let b = rig.attach_new().session();
        let id = a.session();
        let client = a.attached.as_ref().unwrap().client;
        let acquire = Action::Acquire { owner: "agent".into(), api: true };
        let Ok(Outcome::Key(key, _)) = rig.core.act(&b, None, acquire) else { panic!("acquire") };
        let cast = |keys| WsInput { data: b"hi".to_vec(), also: vec![b.clone()], keys, ..Default::default() };
        rig.core.ws_input(&id, client, cast(HashMap::new()));
        assert!(a.drain().contains(&Outbound::Text(r#"{"type":"input-rejected","code":"locked"}"#.into())));
        assert_eq!(rig.core.exec(&b, &b, "shell-2", "bad", Some("wrong")), ExecOutcome::Locked);
        assert!(rig.list().iter().all(|s| rig.core.session_mut(&s.id).unwrap().untouched));
        rig.core.session_mut(&b).unwrap().lock.as_mut().unwrap().info.last_operation_at.clear();
        rig.core.ws_input(&id, client, cast(HashMap::from([(b.clone(), key)])));
        assert!(!rig.core.session_mut(&b).unwrap().lock.as_ref().unwrap().info.last_operation_at.is_empty());
        for i in 0..2 {
            assert_eq!(rig.ops(i, 1), [PtyOp::Write(b"hi".to_vec())]);
        }
    }

    #[test]
    fn session_lock_keeps_untouched_past_but_kill_discards_it() {
        let mut rig = rig();
        rig.core.keep_untouched = false;
        for kill in [true, false] {
            let id = rig.attach_new().session();
            let acquire = Action::Acquire { owner: "line".into(), api: true };
            let Ok(Outcome::Key(key, revision)) = rig.core.act(&id, None, acquire) else { panic!("acquire") };
            if kill {
                rig.core.act(&id, Some(&key), Action::Kill(false)).unwrap();
            } else {
                rig.core.act(&id, Some(&key), Action::Close(Close::Ui { unless_running: false })).unwrap();
                assert_eq!(rig.core.list_past().sessions[0].lock.as_ref().unwrap().owner, "line");
                let takeover = Action::Takeover { owner: "human".into(), reason: "cleanup".into(), revision };
                let Ok(Outcome::Key(next, _)) = rig.core.act(&id, None, takeover) else { panic!("past takeover") };
                assert!(matches!(rig.core.act(&id, Some(&key), Action::DeletePast), Err(Denied::Locked)));
                rig.core.act(&id, Some(&next), Action::DeletePast).unwrap();
            }
            assert!(rig.list().is_empty() && rig.core.list_past().sessions.is_empty());
        }
    }

    #[test]
    fn session_lock_survives_restart_and_protects_past_until_release() {
        use crate::session_lock::{Action, Denied, Outcome};
        let p = Persisted::new();
        let mut rig = p.started();
        rig.core.keep_untouched = false;
        let id = rig.attach_new().session();
        let acquire = Action::Acquire { owner: "line A".into(), api: true };
        let Ok(Outcome::Key(key, _)) = rig.core.act(&id, None, acquire) else { panic!("acquire") };
        p.disk.flush();
        let index = std::fs::read_to_string(p.index()).unwrap();
        assert!(!index.contains(&key));
        assert!(index.contains("key_hash"));
        drop(rig);
        let mut rig = p.started();
        assert!(matches!(rig.core.act(&id, None, Action::Kill(false)), Err(Denied::Locked)));
        let revision = rig.list()[0].lock.as_ref().unwrap().revision.clone();
        let takeover = Action::Takeover { owner: "human".into(), reason: "handoff".into(), revision };
        let Ok(Outcome::Key(fresh, _)) = rig.core.act(&id, None, takeover) else { panic!("takeover") };
        assert!(matches!(rig.core.act(&id, Some(&key), Action::Close(Close::Ui { unless_running: false })), Err(Denied::Locked)));
        rig.core.act(&id, Some(&fresh), Action::Close(Close::Ui { unless_running: false })).unwrap();
        p.disk.flush();
        drop(rig);
        let mut rig = p.started();
        let later = chrono::Utc::now() + chrono::Duration::days(365);
        assert_eq!(rig.core.expire_past(later), 0);
        assert!(matches!(rig.core.act(&id, None, Action::DeletePast), Err(Denied::Locked)));
        rig.core.act(&id, Some(&fresh), Action::Release { api: false }).unwrap();
        assert_eq!(rig.core.expire_past(later), 1);
        p.disk.flush();
        let audit = p.audit_lines().join("\n");
        for field in ["acquire", "takeover", "line A", "human", "handoff", "via=ui", "release", "denied", &id] {
            assert!(audit.contains(field), "{field}: {audit}");
        }
        assert!(!audit.contains(&key) && !audit.contains(&fresh));
    }

    #[test]
    fn session_labels_are_frozen_during_handover() {
        let mut rig = rig();
        let id = rig.attach_new().session();
        rig.core.edit_labels(&id, Some(Some("Build".into())), Some(Some("Review".into()))).unwrap();
        let (reply, _answer) = oneshot::channel();
        rig.core.handle(Command::UpdateProceed { token: None, reply });
        let rejected = rig.core.edit_labels(&id, Some(None), Some(Some("Lost".into())));
        let info = &rig.list()[0];
        assert_eq!(info.user_name.as_deref(), Some("Build"));
        assert_eq!(info.subtitle.as_deref(), Some("Review"));
        assert!(matches!(rejected, Err(MoveError::Updating)));
    }

    #[test]
    fn agent_close_checks_the_current_owner_before_restart_and_running() {
        let mut rig = rig();
        let id = rig.attach_new().session();
        let core = &mut rig.core;
        let close = || Action::Close(Close::Api { close_running: false });
        let explicit = || Action::Close(Close::Api { close_running: true });
        let busy = |_: u32| true;
        assert!(matches!(core.act("absent", None, explicit()), Err(Denied::Missing)));
        assert!(matches!(core.act(&id, None, explicit()), Err(Denied::Locked)));
        let Ok(Outcome::Key(key, revision)) = core.act(&id, None,
            Action::Acquire { owner: "first".into(), api: true }) else { panic!("lock") };
        let take = Action::Takeover { owner: "second".into(), reason: "handoff".into(), revision };
        let Ok(Outcome::Key(current, _)) = core.act(&id, None, take) else { panic!("handoff") };
        core.session_mut(&id).unwrap().restarting = true;
        let before = core.list();
        for action in [close(), explicit()] {
            assert!(matches!(core.act_with_children(&id, Some(&key), action, &busy), Err(Denied::Locked)));
        }
        for action in [close(), explicit()] {
            assert!(matches!(core.act_with_children(&id, Some(&current), action, &busy), Err(Denied::Updating)));
        }
        assert_eq!(core.list(), before);
        core.session_mut(&id).unwrap().restarting = false;
        assert!(matches!(core.act_with_children(&id, Some(&current), close(), &busy), Err(Denied::Running)));
        assert!(core.list_past().sessions.is_empty());
        assert!(core.act_with_children(&id, Some(&current), explicit(), &busy).is_ok());
        assert_eq!(core.list_past().sessions[0].id, id);
        let (reply, _answer) = oneshot::channel();
        core.handle(Command::UpdateProceed { token: None, reply });
        assert!(matches!(core.act("absent", None, close()), Err(Denied::Updating)));
    }

    #[test]
    fn a_tab_is_not_moved_while_an_update_is_handed_over() {
        // The final save of a handover is what the next version reads
        // (BT-004 FR-11): an order changed after it would be lost.
        let mut rig = rig();
        let a = rig.attach_new().session();
        let b = rig.attach_new().session();
        let (reply, _answer) = oneshot::channel();
        rig.core.handle(Command::UpdateProceed { token: None, reply });
        assert_eq!(rig.core.move_tab(&b, Some(&a), tabs::Into::AsPlaced).unwrap_err(), MoveError::Updating);
        assert_eq!(ids(&rig.list()), [a, b]);
    }

    #[test]
    fn group_delete_is_atomic_and_checks_the_snapshot_before_keys() {
        use group_close::{Operation::*, Refusal::*};
        let p = Persisted::new();
        let mut rig = p.started();
        rig.core.keep_untouched = false;
        let a = rig.attach_new().session();
        let b = rig.attach_new().session();
        let c = rig.attach_new().session();
        let mut outside = rig.attach_new();
        let d = outside.session();
        let core = &mut rig.core;
        let g = core.create_group("work", None, &[a.clone(), b.clone(), c.clone()]).unwrap().id;
        let preview = |core: &mut Core| core.group_action(&g, Preview).unwrap()["confirmation"].as_str().unwrap().to_owned();
        let close = |ticket: String| Close { confirmation: ticket, keys: HashMap::new() };
        let before = preview(core);
        core.move_tab(&c, None, tabs::Into::Group("default".into())).unwrap();
        core.move_tab(&d, None, tabs::Into::Group(g.clone())).unwrap();
        assert_eq!(core.group_action(&g, close(before)), Err(Stale));
        core.move_tab(&d, None, tabs::Into::Group("default".into())).unwrap();
        core.move_tab(&c, None, tabs::Into::Group(g.clone())).unwrap();
        let before = preview(core);
        core.session_mut(&a).unwrap().generation = uuid::Uuid::new_v4();
        assert_eq!(core.group_action(&g, close(before)), Err(Stale));
        let acquire = || Action::Acquire { owner: "line".into(), api: true };
        let Ok(Outcome::Key(old, revision)) = core.act(&b, None, acquire()) else { panic!() };
        let Ok(Outcome::Key(kc, _)) = core.act(&c, None, acquire()) else { panic!() };
        let before = preview(core);
        let Ok(Outcome::Key(kb, _)) = core.act(&b, None, Action::Takeover { owner:"new".into(), reason:"test".into(), revision }) else { panic!() };
        core.activate(&a).unwrap();
        core.edit_group(&g, None, None, Some(true)).unwrap();
        let row = core.list_groups();
        let saves = core.save_count;
        outside.drain();
        core.session_mut(&c).unwrap().restarting = true;
        assert_eq!(core.group_action(&g, close(before)), Err(Stale));
        let ticket = preview(core);
        assert_eq!(core.group_action(&g, close(ticket.clone())), Err(Restarting(vec![c.clone()])));
        core.session_mut(&c).unwrap().restarting = false;
        assert_eq!(core.group_action(&g, close(ticket)), Err(Stale));
        let confirmation = preview(core);
        let keys = HashMap::from([(b.clone(), old.clone())]);
        assert_eq!(core.group_action(&g, Close { confirmation, keys }), Err(Locked(vec![b.clone(),c.clone()])));
        assert_eq!(core.list_groups(), row);
        assert!(core.past.is_empty() && core.sessions.len() == 4 && core.sessions.iter().all(|s| s.alive));
        assert!(outside.drain().is_empty());
        assert_eq!(core.save_count, saves);
        let audit = p.audit_lines().join("\n");
        assert!(audit.contains("lock denied group close") && audit.contains(&b) && audit.contains(&c));
        assert!(!audit.contains(&old) && !audit.contains(&kb) && !audit.contains(&kc));
        let confirmation = preview(core);
        let keys = HashMap::from([(b.clone(), kb), (c.clone(), kc)]);
        core.group_action(&g, Close { confirmation, keys }).unwrap();
        assert_eq!(core.save_count, saves + 1);
        assert_eq!(outside.drain(), [Outbound::Text(TABS_MOVED_MSG.to_string())]);
        p.disk.flush();
        drop(rig);
        let mut rig = p.started();
        assert_eq!(rig.list().iter().map(|s| &s.id).collect::<Vec<_>>(), [&d]);
        assert_eq!(rig.core.list_groups().len(), 1);
        assert_eq!(rig.core.past.len(), 2);
        assert!(rig.core.past.iter().all(|s| s.lock.is_some() && (s.id == b || s.id == c)));
    }

    #[test]
    fn group_delete_honours_pending_and_input_history_even_when_saving_is_blocked() {
        use group_close::{Operation::*, Refusal::*};
        for blocked in [false, true] {
            let p = Persisted::new();
            let mut rig = strict(p.started());
            let typed = rig.attach_new().session();
            let pending = rig.attach_new().session();
            let fresh = rig.attach_new().session();
            let g = rig.core.create_group("mixed", None, &[typed.clone(), pending.clone(), fresh.clone()]).unwrap();
            let other = rig.core.create_group("empty", None, &[]).unwrap();
            let core = &mut rig.core;
            core.input(&typed, b"ls\r".to_vec(), true);
            let held = core.session_mut(&pending).unwrap();
            held.binding.profile_pending = true;
            held.alive = false;
            held.untouched = false; // restored history
            held.pty.take();
            core.persist_now();
            p.disk.flush();
            core.saves_blocked = blocked;
            let preview = |core: &mut Core| Close {
                confirmation: core.group_action(&g.id, Preview).unwrap()["confirmation"].as_str().unwrap().into(),
                keys: HashMap::new(),
            };
            let cross = preview(core);
            assert_eq!(core.group_action(&other.id, cross), Err(Stale));
            assert!(core.session_mut(&pending).unwrap().binding.profile_pending);
            let op = preview(core);
            core.group_action(&g.id, op).unwrap();
            assert_eq!(rig.backend.spawns.lock().unwrap().len(), 3);
            assert!(core.sessions.is_empty());
            assert_eq!(core.past.len(), 2);
            assert!(core.past.iter().all(|s| s.id == typed || s.id == pending));
            if blocked {
                assert_eq!(p.saved().len(), 3);
            } else {
                p.disk.flush();
                drop(rig);
                let mut restored = p.started();
                assert!(restored.list().is_empty());
                assert_eq!(restored.core.past.len(), 2);
                assert_eq!(restored.core.reopen(&typed).unwrap().group, "default");
                assert_eq!(restored.core.list_groups()[1].id, other.id);
            }
        }
    }

    #[test]
    fn group_delete_ungroup_keeps_locks_and_default_selection() {
        use group_close::Operation::*;
        let mut rig = rig();
        let a = rig.attach_new().session();
        let b = rig.attach_new().session();
        let c = rig.attach_new().session();
        let core = &mut rig.core;
        core.activate(&a).unwrap();
        let g = core.create_group("locked", None, &[b.clone(),c.clone()]).unwrap();
        let Ok(Outcome::Key(key, _)) = core.act(&b,None,Action::Acquire { owner:"agent".into(), api:true }) else { panic!() };
        core.group_action(&g.id, Ungroup).unwrap();
        assert_eq!(core.list_groups()[0].sessions, [a.clone(), b.clone(), c]);
        assert_eq!(core.list_groups()[0].last_active.as_ref(), Some(&a));
        assert!(core.session_mut(&b).unwrap().lock.as_ref().unwrap().accepts(Some(&key)));
        assert!(core.sessions.iter().all(|s| s.alive));
    }

    #[test]
    fn tabs_are_grouped_every_page_is_told_and_no_session_is_touched() {
        // BT-003 FR-63 to FR-65.
        let mut rig = rig();
        let (mut a, mut b, mut c) = (rig.attach_new(), rig.attach_new(), rig.attach_new());
        let (ia, ib, ic) = (a.session(), b.session(), c.session());
        for client in [&mut a, &mut b, &mut c] {
            client.drain();
        }
        let told = Outbound::Text(TABS_MOVED_MSG.to_string());
        let shown = |core: &mut Core| core.list_groups().iter().map(|g| (g.id.clone(), g.sessions.clone())).collect::<Vec<_>>();
        let d = tabs::DEFAULT_GROUP.to_string();
        // Every tab is in a group (Issue #258): the default group, until it is put into another.
        assert_eq!(shown(&mut rig.core), [(d.clone(), vec![ia.clone(), ib.clone(), ic.clone()])]);
        assert!(rig.list().iter().all(|s| s.group == d));
        let g = rig.core.create_group("work", None, &[ic.clone(), ia.clone()]).unwrap();
        assert_eq!((g.name.as_str(), g.color.as_str(), g.collapsed, g.sessions.clone()), ("work", "blue", false, vec![ia.clone(), ic.clone()]));
        // (The sessions are listed group after group; each says its group.)
        assert_eq!(ids(&rig.list()), [ib.clone(), ia.clone(), ic.clone()]);
        assert_eq!(rig.list().iter().map(|s| s.group.clone()).collect::<Vec<_>>(), [d.clone(), g.id.clone(), g.id.clone()]);
        assert_eq!(shown(&mut rig.core), [(d.clone(), vec![ib.clone()]), (g.id.clone(), vec![ia.clone(), ic.clone()])]);
        rig.core.edit_group(&g.id, None, Some("red"), Some(true)).unwrap();
        rig.core.move_tab(&ib, Some(&ic), tabs::Into::Group(g.id.clone())).unwrap();
        rig.core.move_group(&g.id, None, None).unwrap(); // (where it is: nothing is said)
        for client in [&mut a, &mut b, &mut c] {
            assert_eq!(client.drain(), [told.clone(), told.clone(), told.clone()]);
        }
        // (The group its last tab left is still there.)
        assert_eq!(shown(&mut rig.core), [(d.clone(), vec![]), (g.id.clone(), vec![ia.clone(), ib.clone(), ic.clone()])]);
        // What is refused changes nothing and says nothing.
        assert_eq!(rig.core.move_tab(&ia, None, tabs::Into::Group("nope".into())).unwrap_err(), MoveError::NoSuchGroup);
        assert_eq!(rig.core.move_tab(&ia, Some(&ic), tabs::Into::None).unwrap_err(), MoveError::Conflict);
        assert_eq!(rig.core.edit_group(&g.id, None, Some("mauve"), None).unwrap_err(), MoveError::Invalid);
        assert_eq!(rig.core.create_group("", None, &["nope".to_string()]).unwrap_err(), MoveError::NoSuchTab);
        assert_eq!(rig.core.group_action(&d, group_close::Operation::DeleteEmpty).unwrap_err(), group_close::Refusal::Row(MoveError::Conflict), "the default group is not deleted");
        assert_eq!(rig.core.move_group(&g.id, Some("nope"), None).unwrap_err(), MoveError::NoSuchPlace);
        assert_eq!(rig.core.move_group(&g.id, None, Some("nope")).unwrap_err(), MoveError::NoSuchPlace);
        assert_eq!(a.drain(), []);
        // A group is moved to in front of another: named by its id (an
        // empty one has no tab to name it by), or by one of its tabs.
        rig.core.move_group(&g.id, None, Some(&d)).unwrap();
        assert_eq!(shown(&mut rig.core), [(g.id.clone(), vec![ia.clone(), ib.clone(), ic.clone()]), (d.clone(), vec![])]);
        rig.core.move_group(&d, Some(&ib), None).unwrap();
        assert_eq!(shown(&mut rig.core), [(d.clone(), vec![]), (g.id.clone(), vec![ia.clone(), ib.clone(), ic.clone()])]);
        assert_eq!(a.drain(), [told.clone(), told.clone()]);

        // A tab that is closed leaves its group; the group is deleted
        // by ungrouping and every remaining tab is in the default group.
        assert!(rig.core.close(&ib));
        assert_eq!(shown(&mut rig.core)[1].1, [ia.clone(), ic.clone()]);
        rig.core.group_action(&g.id, group_close::Operation::Ungroup).unwrap();
        assert_eq!(rig.core.group_action(&g.id, group_close::Operation::DeleteEmpty).unwrap_err(), group_close::Refusal::Row(MoveError::NoSuchGroup));
        assert_eq!(shown(&mut rig.core), [(d.clone(), vec![ia.clone(), ic.clone()])]);
        assert_eq!(ids(&rig.list()), [ia.clone(), ic.clone()]);
        // No session was touched by any of it: the shells of the start,
        // nothing sent to those that are open, each page with its own.
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 3);
        assert_eq!((rig.ops(0, 0), rig.ops(2, 0)), (vec![], vec![]));
        rig.output(2, b"for c");
        assert_eq!(c.drain().last(), Some(&Outbound::Binary(b"for c".to_vec())));
        assert!(rig.list().iter().all(|s| s.alive));

        // Closing the only tab removes its group.
        let g = rig.core.create_group("", None, &[ic.clone()]).unwrap();
        assert!(rig.core.close(&ic));
        assert_eq!(shown(&mut rig.core), [(d.clone(), vec![ia.clone()])]);
        // Not while an update is handed over.
        let (reply, _answer) = oneshot::channel();
        rig.core.handle(Command::UpdateProceed { token: None, reply });
        assert_eq!(rig.core.create_group("", None, &[ia.clone()]).unwrap_err(), MoveError::Updating);
        let op = group_close::Operation::Close { confirmation: String::new(), keys: HashMap::new() };
        assert_eq!(rig.core.group_action(&g.id, op), Err(group_close::Refusal::Row(MoveError::Updating)));
        assert_eq!(rig.core.group_action(&g.id, group_close::Operation::DeleteEmpty).unwrap_err(), group_close::Refusal::Row(MoveError::Updating));
    }

    #[test]
    fn losing_the_last_member_removes_the_group_and_its_saved_state() {
        for action in ["move", "close", "kill", "exit"] {
            let p = Persisted::new();
            let mut rig = p.started();
            let id = rig.attach_new().session();
            let mut observer = rig.attach_new();
            let group = rig.core.create_group("work", Some("red"), &[id.clone()]).unwrap();
            rig.core.activate(&id).unwrap();
            rig.core.edit_group(&group.id, None, None, Some(true)).unwrap();
            let empty = rig.core.create_group("later", None, &[]).unwrap();
            observer.drain();
            match action {
                "move" => { rig.core.move_tab(&id, None, tabs::Into::None).unwrap(); }
                "close" => assert!(rig.core.close(&id)),
                "kill" => assert!(rig.core.destroy(&id)),
                _ => rig.emit(0, PtyEvent::Exited),
            }
            assert!(observer.drain().contains(&Outbound::Text(TABS_MOVED_MSG.to_string())), "{action}");
            let groups = rig.core.list_groups();
            assert_eq!(groups.len(), 2, "{action}");
            assert_eq!(groups[0].id, "default");
            assert_eq!(groups[1], empty);
            p.disk.flush();
            drop(rig);
            assert_eq!(p.started().core.list_groups(), groups, "{action}");
        }
    }

    #[test]
    fn the_groups_are_saved_at_once_and_a_restart_keeps_them() {
        // BT-003 FR-66.
        let p = Persisted::new();
        let (ia, ib, ic, g);
        {
            let mut rig = p.started();
            (ia, ib, ic) = (rig.attach_new().session(), rig.attach_new().session(), rig.attach_new().session());
            g = rig.core.create_group("work", Some("pink"), &[ic.clone(), ib.clone()]).unwrap();
            rig.core.edit_group(&g.id, None, None, Some(true)).unwrap();
            rig.core.move_group(&g.id, Some(&ia), None).unwrap();
            p.disk.flush();
            let index: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p.index()).unwrap()).unwrap();
            assert_eq!(
                index["groups"],
                serde_json::json!([
                    { "id": g.id, "name": "work", "color": "pink", "collapsed": true, "sessions": [ib, ic], "last_active": null },
                    { "id": "default", "name": "General", "color": "grey", "collapsed": false, "sessions": [ia], "last_active": null },
                ])
            );
        }
        // The next start (a restart, or the version an update starts).
        let mut rig = p.started();
        assert_eq!(ids(&rig.list()), [ib.clone(), ic.clone(), ia.clone()]);
        let groups = rig.core.list_groups();
        assert_eq!((groups.len(), &groups[0], groups[1].id.as_str(), &groups[1].sessions), (2, &Group { collapsed: true, ..g.clone() }, "default", &vec![ia.clone()]));
        // The default group renamed; an empty group: kept too.
        rig.core.edit_group("default", Some("Inbox"), Some("red"), None).unwrap();
        let empty = rig.core.create_group("later", None, &[]).unwrap();
        // Ungrouped: its tabs are the default group's.
        rig.core.group_action(&g.id, group_close::Operation::Ungroup).unwrap();
        p.disk.flush();
        drop(rig);
        let mut rig = p.started();
        let groups = rig.core.list_groups();
        assert_eq!(groups.iter().map(|g| (g.id.as_str(), g.name.as_str(), g.color.as_str(), g.sessions.clone())).collect::<Vec<_>>(), [
            ("default", "Inbox", "red", vec![ia.clone(), ib.clone(), ic.clone()]),
            (empty.id.as_str(), "later", empty.color.as_str(), vec![]),
        ]);
        assert_eq!(ids(&rig.list()), [ia, ib, ic]);
        // (A store that has the default group is not one from before: nothing is kept beside it.)
        assert!(!store::before_default_group_path(&p.store()).exists());
    }

    #[test]
    fn a_new_tab_is_in_the_group_that_was_asked_for_or_in_the_default_group() {
        // Issue #258; BT-003 FR-83.
        let mut rig = rig();
        let ia = rig.attach_new().session();
        let g = rig.core.create_group("work", None, &[]).unwrap();
        // A page's +: in the group the page names …
        let ib = rig.attach(AttachTarget::New { name: None, profile: None, cwd_of: None, group: Some(g.id.clone()) }).session();
        // … and, when that group is not there any more, in the default group.
        let ic = rig.attach(AttachTarget::New { name: None, profile: None, cwd_of: None, group: Some("nope".into()) }).session();
        // The agent API: the group it names, or the default group. A group
        // that is not there is said, and nothing is made.
        let made = rig.core.create_in(None, None, None, None, Some(g.id.clone())).unwrap();
        let plain = rig.core.create(None, None, None).unwrap();
        assert_eq!((made.group.as_str(), plain.group.as_str()), (g.id.as_str(), tabs::DEFAULT_GROUP));
        assert_eq!(rig.core.create_in(None, None, None, None, Some("nope".into())).unwrap_err(), "no such group: nope");
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 5);
        let groups = rig.core.list_groups();
        assert_eq!(groups.iter().map(|g| g.sessions.clone()).collect::<Vec<_>>(), [vec![ia.clone(), ic.clone(), plain.id.clone()], vec![ib.clone(), made.id.clone()]]);
        assert_eq!(ids(&rig.list()), [ia, ic, plain.id, ib, made.id]);
        // No group remembers a tab nobody chose.
        assert!(groups.iter().all(|g| g.last_active.is_none()));
    }

    #[test]
    fn a_group_remembers_the_tab_a_person_chose_and_a_restart_keeps_it() {
        // Issue #258; BT-003 FR-84.
        let p = Persisted::new();
        let last = |core: &mut Core| core.list_groups().iter().map(|g| g.last_active.clone()).collect::<Vec<_>>();
        let (ia, ib, g);
        {
            let mut rig = p.started();
            let mut a = rig.attach_new();
            ia = a.session();
            ib = rig.attach_new().session();
            g = rig.core.create_group("work", None, &[ib.clone()]).unwrap();
            a.drain();
            assert_eq!(last(&mut rig.core), [None, None]);
            rig.core.activate(&ib).unwrap();
            // Said again, it is saved again (the save before may not have reached the disk).
            p.disk.flush();
            std::fs::remove_file(p.index()).unwrap();
            rig.core.activate(&ib).unwrap();
            p.disk.flush();
            assert!(std::fs::read_to_string(p.index()).unwrap().contains(&format!("\"last_active\": \"{ib}\"")));
            rig.core.activate(&ia).unwrap();
            rig.core.activate(&ia).unwrap();
            assert_eq!(last(&mut rig.core), [Some(ia.clone()), Some(ib.clone())]);
            // A tab that is not there; and no page is told of any of it.
            assert_eq!(rig.core.activate("nope").unwrap_err(), MoveError::NoSuchTab);
            assert_eq!(a.drain(), []);
            p.disk.flush();
        }
        let mut rig = p.started();
        assert_eq!(last(&mut rig.core), [Some(ia.clone()), Some(ib.clone())]);
        // Moved to another group, or closed: its group remembers none.
        rig.core.move_tab(&ia, None, tabs::Into::Group(g.id.clone())).unwrap();
        assert_eq!(last(&mut rig.core), [None, Some(ib.clone())]);
        assert!(rig.core.close(&ib));
        assert_eq!(last(&mut rig.core), [None, None]);
        // Not while an update is handed over.
        let (reply, _answer) = oneshot::channel();
        rig.core.handle(Command::UpdateProceed { token: None, reply });
        assert_eq!(rig.core.activate(&ia).unwrap_err(), MoveError::Updating);
    }

    #[test]
    fn a_store_from_before_every_tab_was_in_a_group_is_read_and_kept_as_it_was() {
        // Issue #258; BT-003 FR-85.
        let p = Persisted::new();
        let (ia, ib, ic, g);
        {
            let mut rig = p.started();
            (ia, ib, ic) = (rig.attach_new().session(), rig.attach_new().session(), rig.attach_new().session());
            g = rig.core.create_group("work", Some("pink"), &[ib.clone()]).unwrap();
            rig.core.edit_group(&g.id, None, None, Some(true)).unwrap();
            p.disk.flush();
        }
        // As a version before Issue #258 wrote it: the tabs in one order,
        // a group that is a stretch of them, and no default group.
        let mut index: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p.index()).unwrap()).unwrap();
        let place = |id: &str| [&ia, &ib, &ic].iter().position(|s| s.as_str() == id).unwrap();
        index["sessions"].as_array_mut().unwrap().sort_by_key(|s| place(s["id"].as_str().unwrap()));
        index["groups"] = serde_json::json!([{ "id": g.id, "name": "work", "color": "pink", "collapsed": true, "sessions": [ib] }]);
        let before = serde_json::to_string_pretty(&index).unwrap();
        std::fs::write(p.index(), &before).unwrap();
        let kept = store::before_default_group_path(&p.store());
        assert!(!kept.exists());
        // (What an earlier try to keep it left half-written is not taken for it.)
        let half = kept.with_file_name(format!("{}.tmp", kept.file_name().unwrap().to_string_lossy()));
        std::fs::write(&half, "{ half").unwrap();
        {
            let mut rig = p.started();
            assert!(!half.exists());
            // The group as it was — name, colour, folding, tabs — and the
            // tabs of no group in the default group; no group remembers a tab.
            let groups = rig.core.list_groups();
            assert_eq!(
                groups.iter().map(|g| (g.id.as_str(), g.name.as_str(), g.color.as_str(), g.collapsed, g.sessions.clone(), g.last_active.clone())).collect::<Vec<_>>(),
                [("default", "General", "grey", false, vec![ia.clone(), ic.clone()], None), (g.id.as_str(), "work", "pink", true, vec![ib.clone()], None)]
            );
            assert_eq!(rig.list().iter().map(|s| (s.id.clone(), s.group.clone())).collect::<Vec<_>>(), [(ia.clone(), "default".to_string()), (ic.clone(), "default".to_string()), (ib.clone(), g.id.clone())]);
            // The index as it was is kept beside the one written from now on.
            assert_eq!(std::fs::read_to_string(&kept).unwrap(), before);
            rig.core.activate(&ia).unwrap();
            p.disk.flush();
            assert!(std::fs::read_to_string(p.index()).unwrap().contains("\"default\""));
        }
        // Kept once: a later start does not write over it.
        drop(p.started());
        p.disk.flush();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), before);
        // Put back, it is the store that is read: what the tabs were like is had back.
        std::fs::copy(&kept, p.index()).unwrap();
        let reading = store::read_store(&p.store());
        assert_eq!(reading.groups.iter().map(|g| (g.id.clone(), g.sessions.clone())).collect::<Vec<_>>(), [(g.id.clone(), vec![ib.clone()])]);
        // A new store has nothing from before: nothing is kept.
        let fresh = Persisted::new();
        drop(fresh.started());
        fresh.disk.flush();
        assert!(!store::before_default_group_path(&fresh.store()).exists());
    }

    // --- pinned tabs, and a tab's own colour (BT-003 FR-77, FR-78; Issue #197) ---

    #[test]
    fn a_tab_is_pinned_and_coloured_every_page_is_told_and_no_session_is_touched() {
        let mut rig = rig();
        let (mut a, mut b, mut c) = (rig.attach_new(), rig.attach_new(), rig.attach_new());
        let (ia, ib, ic) = (a.session(), b.session(), c.session());
        for client in [&mut a, &mut b, &mut c] {
            client.drain();
        }
        let told = Outbound::Text(TABS_MOVED_MSG.to_string());
        let marks = |list: &[SessionInfo]| list.iter().map(|s| (s.id.clone(), s.pinned, s.color.clone())).collect::<Vec<_>>();
        assert_eq!(marks(&rig.list()), [(ia.clone(), false, None), (ib.clone(), false, None), (ic.clone(), false, None)]);
        // Pinned: it stands first; the answer is the tab as it is then.
        let info = rig.core.mark_tab(&ic, Some(true), None).unwrap();
        assert_eq!((info.id.as_str(), info.pinned, info.color.clone()), (ic.as_str(), true, None));
        assert_eq!(marks(&rig.list()), [(ic.clone(), true, None), (ia.clone(), false, None), (ib.clone(), false, None)]);
        // A colour of its own; and none again.
        let info = rig.core.mark_tab(&ib, None, Some(Some("red".into()))).unwrap();
        assert_eq!((info.pinned, info.color.as_deref()), (false, Some("red")));
        rig.core.mark_tab(&ic, None, Some(Some("green".into()))).unwrap();
        assert_eq!(marks(&rig.list()), [(ic.clone(), true, Some("green".into())), (ia.clone(), false, None), (ib.clone(), false, Some("red".into()))]);
        for client in [&mut a, &mut b, &mut c] {
            assert_eq!(client.drain(), [told.clone(), told.clone(), told.clone()]);
        }
        // What is so already says nothing; nor does what is refused.
        rig.core.mark_tab(&ic, Some(true), Some(Some("green".into()))).unwrap();
        rig.core.mark_tab(&ia, Some(false), Some(None)).unwrap();
        rig.core.mark_tab(&ia, None, None).unwrap();
        assert_eq!(rig.core.mark_tab(&ia, None, Some(Some("mauve".into()))).unwrap_err(), MoveError::Invalid);
        assert_eq!(rig.core.mark_tab("nope", Some(true), None).unwrap_err(), MoveError::NoSuchTab);
        assert_eq!(a.drain(), []);
        // Both at once: one change, said once.
        rig.core.mark_tab(&ib, Some(true), Some(None)).unwrap();
        assert_eq!(marks(&rig.list()), [(ic.clone(), true, Some("green".into())), (ib.clone(), true, None), (ia.clone(), false, None)]);
        assert_eq!(a.drain(), [told.clone()]);
        // The pinned stay first under a move; a tab put into another group is pinned still.
        rig.core.move_tab(&ia, Some(&ic), tabs::Into::AsPlaced).unwrap();
        assert_eq!(ids(&rig.list()), [ic.clone(), ib.clone(), ia.clone()]);
        let g = rig.core.create_group("", None, &[ia.clone(), ib.clone()]).unwrap();
        assert_eq!(g.sessions, [ib.clone(), ia.clone()]);
        assert_eq!(marks(&rig.list()), [(ic.clone(), true, Some("green".into())), (ib.clone(), true, None), (ia.clone(), false, None)]);
        // A pinned tab stands first in its group (Issue #258): behind the ones pinned before it.
        rig.core.mark_tab(&ia, Some(true), None).unwrap();
        assert_eq!(rig.core.list_groups()[1].sessions, [ib.clone(), ia.clone()]);
        rig.core.mark_tab(&ib, Some(false), None).unwrap();
        assert_eq!(rig.core.list_groups()[1].sessions, [ia.clone(), ib.clone()]);
        assert_eq!(ids(&rig.list()), [ic.clone(), ia.clone(), ib.clone()]);
        // A renamed tab keeps what it has, and says so in its answer.
        let info = rig.core.rename(&ic, Some("kept".into())).unwrap();
        assert_eq!((info.pinned, info.color.as_deref()), (true, Some("green")));
        // No session was touched by any of it.
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 3);
        assert_eq!((rig.ops(0, 0), rig.ops(2, 0)), (vec![], vec![]));
        assert!(rig.list().iter().all(|s| s.alive));
        // A pinned tab can be closed (the page only shows no × for it).
        assert!(rig.core.close(&ic));
        assert_eq!(ids(&rig.list()), [ia.clone(), ib.clone()]);
        // Not while an update is handed over.
        let (reply, _answer) = oneshot::channel();
        rig.core.handle(Command::UpdateProceed { token: None, reply });
        assert_eq!(rig.core.mark_tab(&ib, Some(true), None).unwrap_err(), MoveError::Updating);
    }

    #[test]
    fn pins_and_colours_are_saved_at_once_and_a_restart_keeps_them() {
        // BT-003 FR-79.
        let p = Persisted::new();
        let (ia, ib, ic);
        {
            let mut rig = p.started();
            (ia, ib, ic) = (rig.attach_new().session(), rig.attach_new().session(), rig.attach_new().session());
            rig.core.mark_tab(&ic, Some(true), Some(Some("pink".into()))).unwrap();
            rig.core.mark_tab(&ia, None, Some(Some("grey".into()))).unwrap();
            p.disk.flush();
            let index: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p.index()).unwrap()).unwrap();
            let saved: Vec<(String, serde_json::Value, serde_json::Value)> =
                index["sessions"].as_array().unwrap().iter().map(|s| (s["id"].as_str().unwrap().to_string(), s["pinned"].clone(), s["color"].clone())).collect();
            // (A tab without them is written as it always was: without the fields.)
            assert_eq!(
                saved,
                [
                    (ic.clone(), serde_json::json!(true), serde_json::json!("pink")),
                    (ia.clone(), serde_json::Value::Null, serde_json::json!("grey")),
                    (ib.clone(), serde_json::Value::Null, serde_json::Value::Null)
                ]
            );
        }
        // The next start (a restart, or the version an update starts).
        let mut rig = p.started();
        let marks: Vec<(String, bool, Option<String>)> = rig.list().iter().map(|s| (s.id.clone(), s.pinned, s.color.clone())).collect();
        assert_eq!(marks, [(ic.clone(), true, Some("pink".into())), (ia.clone(), false, Some("grey".into())), (ib.clone(), false, None)]);
        // Closed, and opened again from the past sessions: it has neither.
        assert!(rig.core.close(&ic));
        let again = rig.core.reopen(&ic).expect("reopened");
        assert_eq!((again.pinned, again.color), (false, None));
    }

    #[test]
    fn rename_sanitizes_notifies_and_clears() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        let id = c.session();
        c.drain();
        let info = rig.core.rename(&id, Some("  build\u{7} box ".into())).unwrap();
        assert_eq!(info.user_name.as_deref(), Some("build box"));
        assert_eq!(c.drain(), [Outbound::Text(r#"{"type":"renamed","user_name":"build box"}"#.into())]);
        assert_eq!(rig.core.rename(&id, None).unwrap().user_name, None);
        assert_eq!(c.drain(), [Outbound::Text(r#"{"type":"renamed","user_name":null}"#.into())]);
        assert!(rig.core.rename("nope", Some("x".into())).is_none());
    }

    // --- the working directory, read back from the operating system --------

    #[test]
    fn the_list_carries_the_directory_the_os_reports_and_clients_are_told_once() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        c.drain();
        // Nothing to tell while the platform cannot say (or says the same).
        assert_eq!(rig.list()[0].cwd, "/home/test");
        rig.os_cwd("/home/test");
        assert_eq!(rig.list()[0].cwd, "/home/test");
        assert!(c.drain().is_empty(), "an unchanged directory was announced");

        rig.os_cwd("/srv/app");
        assert_eq!(rig.list()[0].cwd, "/srv/app");
        assert_eq!(c.drain(), [Outbound::Text(r#"{"type":"cwd","cwd":"/srv/app"}"#.into())]);
        // Asked again, nothing changed: nothing is sent.
        assert_eq!(rig.list()[0].cwd, "/srv/app");
        assert!(c.drain().is_empty());
    }

    #[test]
    fn the_hello_carries_the_directory_the_os_reports() {
        let mut rig = rig();
        let mut first = rig.attach_new();
        let id = first.attached.as_ref().unwrap().session.clone();
        first.drain();
        rig.os_cwd("/var/log");
        let mut second = rig.attach_to(&id);
        let hello = text_json(&second.drain()[0]);
        assert_eq!(hello["cwd"], "/var/log");
        // The client that was already attached learns it as a change.
        assert_eq!(first.drain(), [Outbound::Text(r#"{"type":"cwd","cwd":"/var/log"}"#.into())]);
    }

    #[test]
    fn the_store_holds_the_directory_the_os_reports() {
        let p = Persisted::new();
        let mut rig = p.started();
        let mut c = rig.attach_new();
        c.drain();
        rig.os_cwd("/work/tree");
        // Listing notices the change and asks for a save.
        assert_eq!(rig.list()[0].cwd, "/work/tree");
        assert!(rig.core.persist_due().is_some(), "a changed directory asks for a save");
        rig.core.persist_timer_fired();
        assert_eq!(p.saved()[0].cwd.as_deref(), Some("/work/tree"));
        // And a save for any other reason asks the OS itself.
        rig.os_cwd("/work/other");
        rig.core.persist_now();
        assert_eq!(p.saved()[0].cwd.as_deref(), Some("/work/other"));
    }

    #[test]
    fn a_reported_directory_and_the_os_directory_both_count_the_latest_wins() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        c.drain();
        rig.output(0, b"]7;file:///from/osc7");
        assert_eq!(rig.sessions_cwd(), "/from/osc7");
        rig.os_cwd("/from/os");
        assert_eq!(rig.list()[0].cwd, "/from/os");
        rig.output(0, b"]7;file:///from/osc7");
        assert_eq!(rig.sessions_cwd(), "/from/osc7");
    }

    #[test]
    fn a_shell_that_has_exited_is_not_asked_for_its_directory() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        c.drain();
        rig.os_cwd("/first");
        assert_eq!(rig.list()[0].cwd, "/first");
        let reads = *rig.backend.os_cwd_reads.lock().unwrap();
        rig.emit(0, PtyEvent::Exited);
        rig.os_cwd("/after/exit");
        rig.list();
        assert_eq!(*rig.backend.os_cwd_reads.lock().unwrap(), reads, "asked about a shell that is gone");
    }

    #[test]
    fn an_osc7_report_updates_the_cwd_and_notifies_once() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        c.drain();
        rig.output(0, b"\x1b]7;file:///srv/app\x07$ ");
        let msgs = c.drain();
        assert_eq!(msgs[0], Outbound::Text(r#"{"type":"cwd","cwd":"/srv/app"}"#.into()));
        assert!(matches!(msgs[1], Outbound::Binary(_)));
        assert_eq!(rig.list()[0].cwd, "/srv/app");
        // The same directory again is not news.
        rig.output(0, b"\x1b]7;file:///srv/app\x07");
        assert_eq!(c.drain().len(), 1);
    }

    /// The title a program gives its terminal (Issue #184) is the
    /// session's, as the list shows it: the last one, until it is taken
    /// away.
    #[test]
    fn a_title_the_program_sets_is_listed_with_the_session() {
        let mut rig = rig();
        let _c = rig.attach_new();
        let _d = rig.attach_new();
        assert_eq!(rig.list().iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["", ""]);
        rig.output(0, b"\x1b]0;vim README.md\x07text");
        assert_eq!(rig.list().iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["vim README.md", ""]);
        // In pieces; by OSC 2; the other session has its own.
        rig.output(0, b"\x1b]2;me@host");
        rig.output(1, b"\x1b]0;other\x1b\\");
        rig.output(0, b": ~/src\x1b\\$ ");
        assert_eq!(rig.list().iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["me@host: ~/src", "other"]);
        // Neither the name nor the label is the title's.
        assert_eq!(rig.list()[0].name, "shell-1");
        assert_eq!(rig.list()[0].user_name, None);
        // An empty title takes it away.
        rig.output(0, b"\x1b]0;\x07");
        assert_eq!(rig.list().iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["", "other"]);
        // On the wire: a field after the others.
        let wire = serde_json::to_value(&rig.list()[1]).unwrap();
        assert_eq!(wire["title"], "other");
        // (Behind it: the pin and the colour of the tab — BT-003 FR-77, FR-78.)
        // (And behind that: which start of its shell this is — BT-006 FR-31.)
        let run = wire["run"].as_str().unwrap();
        assert!(serde_json::to_string(&rig.list()[1]).unwrap().ends_with(&format!(
            r#""profile":null,"title":"other","pinned":false,"color":null,"group":"default","profile_ref":null,"launch_revision":null,"assignment":0,"profile_pending":false,"run":"{run}"}}"#
        )));
    }

    // --- review hardening: counter, ids, worker release, backlog -------------

    #[test]
    fn a_huge_label_number_cannot_exhaust_the_counter() {
        let mut rig = rig();
        // u64::MAX as a client-supplied label: just a name.
        rig.attach(AttachTarget::New { name: Some("shell-18446744073709551615".into()), profile: None, cwd_of: None, group: None });
        rig.attach(AttachTarget::New { name: Some("shell-99999999999999999999999999".into()), profile: None, cwd_of: None, group: None });
        let c = rig.attach_new();
        let name = rig.list().into_iter().find(|s| s.id == c.session()).unwrap().name;
        assert_eq!(name, "shell-3");
        // A label inside the range is still adopted (restored shell-7 rule).
        rig.attach(AttachTarget::New { name: Some("shell-40".into()), profile: None, cwd_of: None, group: None });
        let d = rig.attach_new();
        assert_eq!(rig.list().into_iter().find(|s| s.id == d.session()).unwrap().name, "shell-41");
    }

    #[test]
    fn a_generated_label_is_never_one_in_use() {
        let mut rig = rig();
        // 2^53 + 1 is beyond the adoption range (just a name); 2^53 is
        // adopted, which puts the counter right below the first label.
        rig.attach(AttachTarget::New { name: Some("shell-9007199254740993".into()), profile: None, cwd_of: None, group: None });
        rig.attach(AttachTarget::New { name: Some("shell-9007199254740992".into()), profile: None, cwd_of: None, group: None });
        let c = rig.attach_new();
        let d = rig.attach_new();
        let name = |rig: &mut Rig, id: String| rig.list().into_iter().find(|s| s.id == id).unwrap().name;
        assert_eq!(name(&mut rig, c.session()), "shell-9007199254740994");
        assert_eq!(name(&mut rig, d.session()), "shell-9007199254740995");
        let names: Vec<String> = rig.list().into_iter().map(|s| s.name).collect();
        let unique: std::collections::HashSet<&String> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "{names:?}");
    }

    #[test]
    fn the_counter_saturates_instead_of_overflowing() {
        let mut rig = rig();
        rig.core.session_counter = u64::MAX;
        let c = rig.attach_new();
        assert!(c.attached.is_some());
        assert_eq!(rig.core.session_counter, u64::MAX);
    }

    #[test]
    fn a_new_session_never_gets_an_id_in_use() {
        let mut rig = rig();
        let mut proposals = ["aaaaaaaa", "aaaaaaaa", "aaaaaaaa", "bbbbbbbb"].into_iter();
        rig.core.id_source = Box::new(move || proposals.next().unwrap().to_string());
        let mut a = rig.attach_new();
        let mut b = rig.attach_new();
        assert_eq!((a.session().as_str(), b.session().as_str()), ("aaaaaaaa", "bbbbbbbb"));
        a.drain();
        b.drain();
        // Input and output stay with their own session.
        rig.core.input(&b.session(), b"for-b".to_vec(), true);
        assert_eq!(rig.ops(1, 1), [PtyOp::Write(b"for-b".to_vec())]);
        assert_eq!(rig.ops(0, 0), []);
        rig.output(1, b"from-b");
        assert_eq!(a.drain(), []);
        assert_eq!(b.drain(), [Outbound::Binary(b"from-b".to_vec())]);
    }

    #[test]
    fn an_exited_session_releases_its_pty_worker() {
        let mut rig = rig();
        let c = rig.attach_new();
        let id = c.session();
        rig.emit(0, PtyEvent::Exited);
        // The tab is closed; the shell had ended already, so the worker is
        // released without a kill, and input for the session goes nowhere.
        assert!(rig.core.sessions.is_empty());
        rig.core.input(&id, b"x".to_vec(), true);
        assert!(!rig.core.destroy(&id));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(rig.ops(0, 0), []);
    }

    #[test]
    fn a_replay_larger_than_the_limit_reaches_a_client_that_has_not_read_its_hello() {
        // Attach queues hello and replay back to back; the socket task
        // reads neither until attach has returned.
        let mut rig = rig_with_cap(1 << 20);
        let mut first = rig.attach_new();
        let id = first.session();
        rig.output(0, &vec![b'x'; 5000]);
        first.drain();
        let (tx, mut rx) = client_channel_with_limit(100);
        let watch = tx.clone();
        assert!(rig.core.attach(AttachTarget::Existing(id), tx).is_some());
        // Live output that arrives before the client has read anything
        // waits in memory with the replay it is owed.
        rig.output(0, b"live");
        assert_eq!(watch.on_disk(), 0);
        let got: Vec<Outbound> = std::iter::from_fn(|| rx.try_recv()).collect();
        assert!(matches!(got[0], Outbound::Text(_)));
        assert!(matches!(&got[1], Outbound::Binary(b) if b.len() >= 5000));
        assert_eq!(got[2], Outbound::Binary(b"live".to_vec()));
        // The replay has been taken: its allowance is gone with it, and
        // the plain limit (100 bytes) applies to live output again.
        rig.output(0, &[b'y'; 60]);
        assert_eq!(watch.on_disk(), 0, "60 bytes waiting is within the limit");
        rig.output(0, &[b'z'; 60]);
        assert!(watch.on_disk() > 0, "120 bytes nobody reads: the rest waits on disk");
        assert_eq!(rig.core.sessions[0].clients.len(), 2, "and the client stays");
        let got: Vec<Outbound> = std::iter::from_fn(|| rx.try_recv()).collect();
        assert_eq!(got, [Outbound::Binary(vec![b'y'; 60]), Outbound::Binary(vec![b'z'; 60])]);
    }

    #[tokio::test]
    async fn a_queued_close_is_announced_outside_the_queue() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        let closing = c.rx.closing_signal();
        // Output alone announces nothing.
        rig.output(0, b"x");
        assert!(tokio::time::timeout(Duration::from_millis(50), closing.raised()).await.is_err());
        // Deleting the session does — while the output and the Close
        // itself still wait in the queue, in order.
        assert!(rig.core.destroy(&c.session()));
        tokio::time::timeout(Duration::from_secs(5), closing.raised()).await.expect("closing signal");
        let queued = c.drain();
        assert_eq!(queued.last(), Some(&Outbound::Close));
        assert!(queued.contains(&Outbound::Binary(b"x".to_vec())));
    }

    #[test]
    fn a_client_that_stops_reading_is_kept_and_misses_nothing_once_it_reads_again() {
        let mut rig = rig_with_cap(1 << 20);
        let mut healthy = rig.attach_new();
        let id = healthy.session();
        healthy.drain();
        // A second client with a tiny allowance in memory that does not read.
        let (tx, mut stalled) = client_channel_with_limit(16);
        let watch = tx.clone();
        assert!(rig.core.attach(AttachTarget::Existing(id.clone()), tx).is_some());
        let mut expected = Vec::new();
        for n in 0..200_u32 {
            let line = format!("line {n:04}\r\n").into_bytes();
            rig.output(0, &line);
            // The client that reads is served as if the other were not there.
            assert_eq!(healthy.drain(), [Outbound::Binary(line.clone())]);
            expected.push(Outbound::Binary(line));
        }
        assert_eq!(rig.core.sessions[0].clients.len(), 2, "the stalled client is still attached");
        assert!(watch.on_disk() > 1000, "what memory does not hold waits on disk ({} bytes)", watch.on_disk());
        // A notice sent meanwhile keeps its place in the stream.
        assert!(rig.core.rename(&id, Some("renamed".into())).is_some());
        rig.output(0, b"after the rename");
        // It reads again: hello and replay, then every line, in order, the
        // notice where it was sent, and the output after it.
        let got: Vec<Outbound> = std::iter::from_fn(|| stalled.try_recv()).collect();
        let first_live = got.iter().position(|m| m == &expected[0]).expect("the first line");
        assert_eq!(&got[first_live..first_live + 200], &expected[..]);
        assert!(matches!(&got[first_live + 200], Outbound::Text(t) if t.contains("renamed")), "{:?}", got[first_live + 200]);
        assert_eq!(got[first_live + 201], Outbound::Binary(b"after the rename".to_vec()));
        assert_eq!(got.len(), first_live + 202);
        assert_eq!(watch.on_disk(), 0);
        // Caught up, it is an ordinary client again.
        rig.output(0, b"still flowing");
        assert_eq!(stalled.try_recv(), Some(Outbound::Binary(b"still flowing".to_vec())));
    }

    #[test]
    fn closing_or_stopping_a_session_reaches_a_client_whose_output_waits_on_disk_in_order() {
        let p = Persisted::new();
        let mut rig = p.started();
        let (tx, mut stalled) = client_channel_with_limit(8);
        let watch = tx.clone();
        let attached = rig.core.attach(AttachTarget::New { name: None, profile: None, cwd_of: None, group: None }, tx).unwrap();
        rig.output(0, &[b'x'; 64]);
        rig.output(0, &[b'y'; 64]);
        assert!(watch.on_disk() > 0);
        // The tab is closed while the client is behind: the session is
        // kept as a past session, and the client is told so AFTER the
        // output it had not read.
        assert!(rig.core.close(&attached.session));
        assert_eq!(rig.core.list_past().sessions.len(), 1);
        let got: Vec<Outbound> = std::iter::from_fn(|| stalled.try_recv()).collect();
        let n = got.len();
        assert_eq!(got[n - 4], Outbound::Binary(vec![b'x'; 64]));
        assert_eq!(got[n - 3], Outbound::Binary(vec![b'y'; 64]));
        assert_eq!(text_json(&got[n - 2]), serde_json::json!({"type": "closed", "reason": "tab"}));
        assert_eq!(got[n - 1], Outbound::Close);
    }

    #[test]
    fn a_client_whose_backlog_cannot_be_kept_is_dropped_without_hurting_the_others() {
        let mut rig = rig_with_cap(1 << 20);
        let mut healthy = rig.attach_new();
        let id = healthy.session();
        healthy.drain();
        // A second client that never reads, and nowhere to keep its
        // backlog: a file stands where the directory should be.
        let base = std::env::temp_dir().join(format!("bt-coordinator-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("backlog"), b"").unwrap();
        let (tx, mut stalled) = client_channel_in(&BacklogDir::new(base.join("backlog")), 16);
        assert!(rig.core.attach(AttachTarget::Existing(id), tx).is_some());
        for _ in 0..10 {
            rig.output(0, b"0123456789");
            healthy.drain();
        }
        assert_eq!(rig.core.sessions[0].clients.len(), 1, "the client that could not be kept was forgotten");
        assert_eq!(stalled.try_recv(), None, "nothing more is handed to it");
        rig.output(0, b"still flowing");
        assert_eq!(healthy.drain(), [Outbound::Binary(b"still flowing".to_vec())]);
        let _ = std::fs::remove_dir_all(&base);
    }

    // --- scrollback cap -----------------------------------------------------

    #[test]
    fn the_replay_is_trimmed_at_a_parser_ground_point_not_at_a_byte_count() {
        let mut rig = rig_with_cap(13);
        let c = rig.attach_new();
        let id = c.session();
        rig.output(0, "x".repeat(250).as_bytes());
        rig.output(0, b"\x1b[38;5;196mCOLOR");
        let mut again = rig.attach_to(&id);
        // A plain 13-byte cut would start mid-CSI ("8;5;196mCOLOR").
        assert_eq!(again.drain()[1], Outbound::Binary(b"COLOR".to_vec()));
    }

    /// BT-003 AC-25, AC-26 (Issue #110): a session that ended inside the
    /// alt screen with more history than the cap.
    #[test]
    fn a_restored_alt_screen_history_is_kept_in_the_store_and_its_last_screen_is_replayed() {
        use base64::Engine;
        let p = Persisted::new();
        let cap = 1 << 20; // the rig's `scrollback_bytes`
        let mut history = b"PS> app\r\n\x1b[?1049h".to_vec();
        history.extend(b"\x1b[3;9Hworking ".repeat(cap / 8));
        assert!(history.len() > cap);
        let text = format!(
            r#"{{"version":1,"sessions":[{{"id":"aaaa1111","name":"shell-1","user_name":null,"cwd":"/work","created_at":"2026-12-01T00:00:00.000+09:00","alive":true,"scrollback":"{}"}}]}}"#,
            base64::engine::general_purpose::STANDARD.encode(&history)
        );
        std::fs::write(p.store(), text).unwrap();
        let mut rig = p.started();

        // The page gets what it needs to show the program's last screen
        // (BT-003 FR-42): the entry of the alt screen, the last of the
        // program's output — a cap of it, not the megabytes before —
        // and the marker, which says "keep the screen" before it leaves.
        let mut c = rig.attach_to("aaaa1111");
        let msgs = c.drain();
        let Outbound::Binary(replay) = &msgs[1] else { panic!("replay must be binary") };
        let shown = String::from_utf8_lossy(replay);
        assert!(shown.starts_with("\x1b[?1049h\x1b[3;9Hworking "), "{:?}", &shown[..40]);
        assert!(shown.contains(&format!("working \r\n{RESTORE_BOUNDARY}\r\n\x1b[33m--- session restored after restart")));
        assert!(replay.len() > cap && replay.len() < cap + 1024, "{} bytes", replay.len());
        // The hello says how much that is — not how much is kept.
        let Outbound::Text(hello) = &msgs[0] else { panic!("hello must be text") };
        let hello: serde_json::Value = serde_json::from_str(hello).unwrap();
        assert_eq!(hello["replay_bytes"], replay.len());

        // The store keeps the history, from the alt screen's entry, and
        // the marker after it.
        rig.core.rename("aaaa1111", Some("kept".into()));
        let saved = p.saved();
        assert!(saved[0].scrollback.starts_with(&history["PS> app\r\n".len()..]), "{} bytes saved", saved[0].scrollback.len());
        assert_eq!(String::from_utf8_lossy(&saved[0].scrollback[history.len() - 9..]).matches("--- session restored").count(), 1);

        // Once the new shell has written a cap of its own, the closed
        // span goes as a whole.
        let line = b"PS> echo a line of the new shell\r\n";
        for _ in 0..(cap / line.len() + 2) {
            rig.output(0, line);
        }
        rig.core.rename("aaaa1111", Some("later".into()));
        let saved = p.saved();
        // (The store holds what the session keeps — `scrollback_bytes`;
        // what is persisted of it is cut when it is restored.)
        assert!(saved[0].scrollback.len() <= cap, "{} bytes saved", saved[0].scrollback.len());
        assert!(!String::from_utf8_lossy(&saved[0].scrollback).contains("working"));
    }

    /// BT-003 FR-40: the closed span goes when the output after it reaches
    /// the cap — on that byte, not on the one after it (which may never
    /// come, and the span would stay in memory and in the store).
    #[test]
    fn a_closed_span_goes_on_the_byte_that_fills_the_cap() {
        let mut rig = rig_with_cap(64);
        let _c = rig.attach_new();
        rig.output(0, b"shell$ app\r\n\x1b[?1049h");
        for _ in 0..40 {
            rig.output(0, b"\x1b[3;9Hworking ");
        }
        rig.output(0, b"\x1b[?1049l");
        rig.output(0, &[b'y'; 63]);
        let kept = &rig.core.sessions[0].scrollback;
        assert!(kept.starts_with(b"\x1b[?1049h") && kept.ends_with(&[b'y'; 63]), "one byte short: the span is kept ({} bytes)", kept.len());
        rig.output(0, b"y");
        let kept = &rig.core.sessions[0].scrollback;
        assert!(kept[..] == [b'y'; 64], "the cap is full: the span is gone ({} bytes kept)", kept.len());
    }

    /// Issue #124: while a full-screen program ran, every piece of its
    /// output had the session's whole history read again — on the thread
    /// that answers the list, the input and the attaches.
    #[test]
    fn the_output_of_a_full_screen_program_does_not_have_its_history_read_again() {
        let cap = 4096;
        let mut rig = rig_with_cap(cap);
        let _c = rig.attach_new();
        rig.output(0, b"shell$ app\r\n\x1b[?1049h\x1b[H\x1b[2J");
        let frame = b"\x1b[3;1H\x1b[2K\x1b[36m000001\x1b[0m working on a step of the program";
        let pieces = 2000;
        for _ in 0..pieces {
            rig.output(0, frame);
        }
        let kept = &rig.core.sessions[0].scrollback;
        assert!(kept.starts_with(b"\x1b[?1049h") && kept.len() > pieces * frame.len(), "kept from the entry: {} bytes", kept.len());
        assert!(kept.looked() <= 2 * cap as u64, "{} bytes were read again for {} of output", kept.looked(), pieces * frame.len());
        // The replay is still the whole span, from its entry.
        let mut second = rig.attach_to(&rig.core.sessions[0].id.clone());
        let msgs = second.drain();
        let Outbound::Binary(replay) = &msgs[1] else { panic!("replay must be binary") };
        assert_eq!(replay.len(), rig.core.sessions[0].scrollback.len());
    }

    #[test]
    fn output_that_waits_for_the_coordinator_is_counted_until_it_is_taken_up() {
        let waiting = OutputWaiting::default();
        let first = waiting.hold(vec![0; 700]);
        let second = waiting.hold(vec![0; 300]);
        assert_eq!(waiting.bytes(), 1000);
        assert_eq!(first.take().len(), 700);
        assert_eq!(waiting.bytes(), 300);
        // Thrown away with its queue: not waiting either.
        drop(second);
        assert_eq!(waiting.bytes(), 0);
    }

    #[test]
    fn a_reader_pauses_while_too_much_waits_and_not_for_ever() {
        let waiting = OutputWaiting::default();
        // Room: no pause at all.
        let small = waiting.hold(vec![0; 10]);
        let from = Instant::now();
        assert!(waiting.pause_for_room(10, Duration::from_secs(30)));
        assert!(from.elapsed() < Duration::from_secs(5));
        // Too much, and nobody takes it up: the pause ends by itself.
        let big = waiting.hold(vec![0; 100]);
        let from = Instant::now();
        assert!(!waiting.pause_for_room(10, Duration::from_millis(50)));
        assert!(from.elapsed() >= Duration::from_millis(50));
        // Taken up meanwhile: the pause ends when there is room.
        let taker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            big.take().len()
        });
        let from = Instant::now();
        assert!(waiting.pause_for_room(10, Duration::from_secs(30)));
        assert!(from.elapsed() < Duration::from_secs(10));
        assert_eq!(taker.join().unwrap(), 100);
        drop(small);
    }

    /// The shell's reader hands its output over through the session's
    /// sink: what it handed over and the coordinator has not taken up
    /// holds the next piece back.
    #[test]
    fn a_shell_that_writes_faster_than_the_coordinator_reads_is_slowed_down() {
        let mut rig = rig();
        let _c = rig.attach_new();
        // More than the limit, handed over while the coordinator does
        // nothing (the test has not let it run).
        let piece = vec![b'x'; 1024 * 1024];
        let from = Instant::now();
        for _ in 0..(OUTPUT_WAITING_BYTES / piece.len() + 1) {
            rig.hand_over(0, &piece);
        }
        assert!(from.elapsed() < OUTPUT_WAITING_PAUSE, "up to the limit nothing is held back");
        let from = Instant::now();
        rig.hand_over(0, &piece);
        assert!(from.elapsed() >= OUTPUT_WAITING_PAUSE, "over the limit the reader pauses");
        // The coordinator takes it up: the next piece is not held back.
        rig.pump();
        let from = Instant::now();
        rig.hand_over(0, &piece);
        assert!(from.elapsed() < OUTPUT_WAITING_PAUSE);
    }

    #[test]
    fn a_live_conpty_redraw_shortens_only_the_reattach_message() {
        let mut rig = rig_with_cap(64);
        let c = rig.attach_new();
        let id = c.session();
        rig.output(0, b"shell$ app\r\n\x1b[?1049h");
        rig.output(0, &[b'x'; 1024]);
        let redraw = b"\x1b[H\x1b[?25h\x1b[2J\x1b[?25l\x1b[36m000099\x1b[m";
        rig.output(0, redraw);
        let mut again = rig.attach_to(&id);
        let msgs = again.drain();
        let hello = text_json(&msgs[0]);
        let expected = [b"\x1b[?1049h".as_slice(), redraw].concat();
        assert_eq!(hello["replay_from"], b"shell$ app\r\n".len());
        assert_eq!(hello["replay_bytes"], expected.len());
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1], Outbound::Binary(expected));
        rig.output(0, b"next\x1b[?1049l");
        assert_eq!(again.drain(), [Outbound::Binary(b"next\x1b[?1049l".to_vec())]);
    }

    #[test]
    fn an_alt_screen_tail_keeps_its_entry_and_may_exceed_the_cap() {
        let mut rig = rig_with_cap(64);
        let c = rig.attach_new();
        let id = c.session();
        rig.output(0, b"shell$ app\r\n\x1b[?1049h");
        for _ in 0..40 {
            rig.output(0, b"\x1b[3;9Hworking ");
        }
        let mut again = rig.attach_to(&id);
        let Outbound::Binary(replay) = &again.drain()[1] else { panic!() };
        assert!(replay.starts_with(b"\x1b[?1049h"));
        assert!(replay.len() > 64);
    }
}
