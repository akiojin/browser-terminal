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

use crate::audit::AuditLog;
use crate::disk::DiskQueue;
use crate::idle;
use crate::osc7::Osc7Tracker;
use crate::pty::{PtyBackend, PtyEvent, PtyOp, PtyWorker, ShellCommand, SpawnSpec};
use crate::restore::{
    cap_persist_scrollback, past_expired, reopen_suffix, restore_suffix, sanitize_user_name, RestorePlan, StoredPast,
    StoredSession, PAST_RETENTION_DAYS,
};
use crate::scrollback::trim_scrollback_in_place;
use crate::store::{self, PastRecord, Record, StoreReading};
use crate::transcript::{strip_ansi, Transcript, TranscriptView};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Notify};

/// Appended to the stream when the shell exits.
pub const EXIT_NOTE: &[u8] = b"\r\n\x1b[33m[process exited]\x1b[0m\r\n";

/// Sent to a session's clients when the server closes it at shutdown.
pub const SERVER_STOPPED_NOTE: &[u8] = b"\r\n\x1b[33m[session closed: server stopped]\x1b[0m\r\n";
/// What a session's clients (and its kept history) get when it is closed
/// for idling (`destroySession(s, 'idle timeout')` in `src/server.js`).
pub const IDLE_NOTE: &[u8] = b"\r\n\x1b[33m[session closed: idle timeout]\x1b[0m\r\n";

/// Output and cwd changes are saved at most this long after they happen
/// (structural changes — create, rename, kill, close, exit — are saved at
/// once).
pub const PERSIST_DELAY: Duration = Duration::from_secs(1);

/// The session store, as the coordinator uses it: where the file is, and
/// the thread that writes it.
#[derive(Debug, Clone)]
pub struct StoreTarget {
    pub path: PathBuf,
    pub disk: DiskQueue,
    /// The snapshot waiting to be written, if any. A newer snapshot
    /// replaces one the disk thread has not got to yet, so a slow disk
    /// holds back at most one — they do not pile up.
    pending: Arc<Mutex<Option<Snapshot>>>,
}

/// What one save writes: the open tabs and the past sessions.
#[derive(Debug)]
struct Snapshot {
    open: Vec<Record>,
    past: Vec<Arc<PastRecord>>,
}

impl StoreTarget {
    pub fn new(path: PathBuf, disk: DiskQueue) -> Self {
        StoreTarget { path, disk, pending: Arc::new(Mutex::new(None)) }
    }

    /// Hand a snapshot to the disk thread. The newest snapshot always
    /// gets written; an older one still waiting is dropped for it.
    fn save(&self, snapshot: Snapshot) {
        if self.pending.lock().unwrap().replace(snapshot).is_some() {
            return; // a write is already queued: it will take this one
        }
        let (path, pending) = (self.path.clone(), self.pending.clone());
        self.disk.run(move || {
            let Some(snapshot) = pending.lock().unwrap().take() else { return };
            if let Err(e) = store::save_snapshot(&path, &snapshot.open, &snapshot.past) {
                eprintln!("session persistence: save failed: {e}");
            }
        });
    }
}

const INITIAL_COLS: u16 = 80;
const INITIAL_ROWS: u16 = 24;

/// One WebSocket message for a client, or the instruction to close it.
#[derive(Debug, Clone, PartialEq)]
pub enum Outbound {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

impl Outbound {
    fn size(&self) -> usize {
        match self {
            Outbound::Text(t) => t.len(),
            Outbound::Binary(b) => b.len(),
            Outbound::Close => 0,
        }
    }
}

/// How many bytes may wait for one client before it is dropped. A client
/// that stops reading would otherwise make the server buffer the session's
/// whole output for it, without bound. Far above any replay (the scrollback
/// cap is 256 KiB by default), so a healthy client never gets near it.
pub const MAX_CLIENT_BACKLOG_BYTES: usize = 16 * 1024 * 1024;

/// Labels `shell-N` are adopted into the label counter only up to this N
/// (2^53, where the Node server's counter stops counting exactly). A name
/// is client-supplied; a huge N must not be able to exhaust the counter.
const MAX_ADOPTED_LABEL_NUMBER: u64 = 1 << 53;

struct ClientShared {
    /// What waits in the queue. One lock for both numbers: the sender's
    /// decision and the receiver's bookkeeping always see a consistent
    /// pair, however the two tasks interleave.
    backlog: Mutex<Backlog>,
    overflowed: AtomicBool,
    notify: Notify,
    /// Raised when `Close` is queued (see [`ClosingSignal`]).
    closing: Notify,
}

/// Bytes queued and not yet taken by the socket task.
#[derive(Default)]
struct Backlog {
    /// Live output and notices: what the limit applies to.
    live: usize,
    /// What the client was sent on attach (hello, replay). It is owed to
    /// the client whatever its size, so it does not count against the
    /// limit: a replay may be larger than the limit, and live output
    /// arriving before the client has read it must not get it dropped.
    on_attach: usize,
}

/// The coordinator's end of one client's queue. Sending never blocks; a
/// client whose backlog would pass the limit is marked overflowed, its
/// socket task is told, and every later send is refused.
#[derive(Clone)]
pub struct ClientTx {
    tx: mpsc::UnboundedSender<Queued>,
    shared: Arc<ClientShared>,
    limit: usize,
}

/// A queued message, and whether it is one of those sent on attach.
type Queued = (Outbound, bool);

/// The socket task's end.
pub struct ClientRx {
    rx: mpsc::UnboundedReceiver<Queued>,
    shared: Arc<ClientShared>,
}

pub fn client_channel() -> (ClientTx, ClientRx) {
    client_channel_with_limit(MAX_CLIENT_BACKLOG_BYTES)
}

pub fn client_channel_with_limit(limit: usize) -> (ClientTx, ClientRx) {
    let (tx, rx) = mpsc::unbounded_channel();
    let shared = Arc::new(ClientShared {
        backlog: Mutex::new(Backlog::default()),
        overflowed: AtomicBool::new(false),
        notify: Notify::new(),
        closing: Notify::new(),
    });
    (ClientTx { tx, shared: shared.clone(), limit }, ClientRx { rx, shared })
}

impl ClientTx {
    /// Queue a message. `false` means the client is gone or was dropped
    /// for its backlog, and should be forgotten.
    pub fn send(&self, msg: Outbound) -> bool {
        self.queue(msg, false)
    }

    /// Queue one of the messages a client is owed on attach (hello, the
    /// replay, `replay_end`): never refused for size. The session's
    /// scrollback bounds what this can add.
    fn send_on_attach(&self, msg: Outbound) -> bool {
        self.queue(msg, true)
    }

    fn queue(&self, msg: Outbound, on_attach: bool) -> bool {
        if self.shared.overflowed.load(Ordering::Acquire) {
            return false;
        }
        let size = msg.size();
        {
            let mut backlog = self.shared.backlog.lock().unwrap();
            if on_attach {
                backlog.on_attach += size;
            } else {
                // A single message larger than the limit still goes to a
                // client that has nothing waiting.
                let waiting = backlog.live > 0 || backlog.on_attach > 0;
                if waiting && backlog.live.saturating_add(size) > self.limit {
                    drop(backlog);
                    self.shared.overflowed.store(true, Ordering::Release);
                    self.shared.notify.notify_one();
                    return false;
                }
                backlog.live += size;
            }
        }
        // `Close` is also announced outside the queue: a socket task
        // stuck in a send to a peer that stopped reading never gets to
        // take it from the queue.
        let closing = msg == Outbound::Close;
        let queued = self.tx.send((msg, on_attach)).is_ok();
        if closing {
            self.shared.closing.notify_one();
        }
        queued
    }
}

impl ClientRx {
    fn taken(&self, (msg, on_attach): Queued) -> Outbound {
        let mut backlog = self.shared.backlog.lock().unwrap();
        if on_attach {
            backlog.on_attach -= msg.size();
        } else {
            backlog.live -= msg.size();
        }
        msg
    }

    pub async fn recv(&mut self) -> Option<Outbound> {
        let queued = self.rx.recv().await?;
        Some(self.taken(queued))
    }

    pub fn try_recv(&mut self) -> Option<Outbound> {
        let queued = self.rx.try_recv().ok()?;
        Some(self.taken(queued))
    }

    /// A handle on this client's overflow signal, usable while the queue
    /// itself is being read.
    pub fn overflow_signal(&self) -> OverflowSignal {
        OverflowSignal(self.shared.clone())
    }

    /// A handle on this client's closing signal, usable while the queue
    /// itself is being read.
    pub fn closing_signal(&self) -> ClosingSignal {
        ClosingSignal(self.shared.clone())
    }
}

/// Tells the socket task that the coordinator has queued `Close` for its
/// client (the session was deleted, the server is shutting down, the
/// attach was refused). What is queued before the `Close` is still to be
/// delivered, in order — but the task must not wait for a peer that does
/// not read: it gets a deadline from this moment on.
pub struct ClosingSignal(Arc<ClientShared>);

impl ClosingSignal {
    /// Resolves once `Close` has been queued. The signal is kept until
    /// seen, and is raised once per `Close`.
    pub async fn raised(&self) {
        self.0.closing.notified().await
    }
}

/// Tells the socket task that the coordinator dropped its client.
pub struct OverflowSignal(Arc<ClientShared>);

impl OverflowSignal {
    /// Resolves once the coordinator has dropped this client for its
    /// backlog. Safe to wait on repeatedly (the signal is kept until seen).
    pub async fn raised(&self) {
        self.0.notify.notified().await
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AttachTarget {
    /// `?session=new` (or no session parameter): create, then attach.
    New { name: Option<String> },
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
    /// The session's shell has exited: there is nothing to type into.
    Exited,
    /// Typed. `seq` is the transcript position at that moment: what the
    /// command prints is what the transcript holds after it.
    Sent { session: String, seq: u64 },
}

/// A session as `/sessions` lists it (field order is the wire order).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub name: String,
    pub user_name: Option<String>,
    pub created_at: String,
    pub alive: bool,
    pub cwd: String,
}

/// A past session as `/past-sessions` lists it (field order is the wire
/// order). The scrollback itself stays on the server; `bytes` is its size.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PastInfo {
    pub id: String,
    pub name: String,
    pub user_name: Option<String>,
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
    /// The idle timeout closed it (`idle_timeout_minutes`).
    Idle,
    /// The session's shell ended on its own: the user's `exit`, the
    /// program finishing, a crash (BT-003 FR-32).
    Exit,
}

/// Why a past session was not reopened.
#[derive(Debug, Clone, PartialEq)]
pub enum ReopenError {
    NoSuchSession,
    /// No shell could be started; the session stays a past session.
    Shell(String),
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
    restored: bool,
    cwd: &'a str,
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

#[derive(Serialize)]
struct RenamedMsg<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    user_name: Option<&'a str>,
}

pub enum Command {
    Attach { target: AttachTarget, client: ClientTx, reply: oneshot::Sender<Option<Attached>> },
    Detach { session: String, client: u64 },
    Input { session: String, data: Vec<u8> },
    Resize { session: String, cols: u16, rows: u16 },
    List { reply: oneshot::Sender<Vec<SessionInfo>> },
    Kill { id: String, reply: oneshot::Sender<bool> },
    /// Close a tab: end the shell and keep the session as a past session.
    Close { id: String, reply: oneshot::Sender<bool> },
    ListPast { reply: oneshot::Sender<PastList> },
    /// Reopen a past session as a new tab with a fresh shell.
    Reopen { id: String, reply: oneshot::Sender<Result<SessionInfo, ReopenError>> },
    /// Remove a past session for good.
    DeletePast { id: String, reply: oneshot::Sender<bool> },
    Rename { id: String, name: Option<String>, reply: oneshot::Sender<Option<SessionInfo>> },
    /// The executing half of the restore at start. `None`: persistence is
    /// off — nothing is restored, but the start is complete all the same.
    ExecuteRestore { reading: Option<StoreReading>, reply: oneshot::Sender<usize> },
    /// `POST /api/sessions`: create without attaching.
    Create { name: Option<String>, reply: oneshot::Sender<Result<SessionInfo, String>> },
    /// `POST /api/exec`: type a command line into a session.
    Exec { session: String, command: String, reply: oneshot::Sender<ExecOutcome> },
    /// `GET /api/transcript`.
    Transcript { session: String, since: f64, reply: oneshot::Sender<Option<TranscriptView>> },
    PtyOutput { id: String, data: Vec<u8> },
    PtyExited { id: String },
    Shutdown { reply: oneshot::Sender<()> },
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
    /// Close a session that saw no input and no output for this long
    /// (`idle_timeout_minutes`); `None`: never.
    pub idle_timeout: Option<Duration>,
}

struct Session {
    id: String,
    name: String,
    user_name: Option<String>,
    created_at: String,
    alive: bool,
    pty: Option<PtyWorker>,
    cwd: String,
    osc7: Osc7Tracker,
    scrollback: Vec<u8>,
    clients: Vec<(u64, ClientTx)>,
    /// Restored with a marker; the first attach seals it (`replay_end`).
    restored_pending_seal: bool,
    /// Created from a stored record: every replay carries a marker.
    restored_replay: bool,
    /// The output as plain text, for the agent API.
    transcript: Transcript,
    /// When this session last saw input or output in this server run.
    last_active: Option<chrono::DateTime<chrono::Local>>,
    /// The last input or output, or the creation: what the idle timeout
    /// counts from (`lastActivityAt` in `src/server.js`).
    last_activity: Instant,
    /// The product ended this session's shell ([`Core::quiesce`]), not the
    /// shell itself and not the user. The tab stays open and is restored
    /// with a fresh shell (BT-003 FR-33).
    stopped_by_product: bool,
}

impl Session {
    /// Input or output just happened.
    fn touch(&mut self) {
        self.last_active = Some(chrono::Local::now());
        self.last_activity = Instant::now();
    }

    fn record(&self) -> Record {
        Record {
            id: self.id.clone(),
            name: self.name.clone(),
            user_name: self.user_name.clone(),
            cwd: self.cwd.clone(),
            created_at: self.created_at.clone(),
            // A shell the product ended is restored like a live one.
            alive: self.alive || self.stopped_by_product,
            scrollback: self.scrollback.clone(),
        }
    }

    fn info(&self) -> SessionInfo {
        SessionInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            user_name: self.user_name.clone(),
            created_at: self.created_at.clone(),
            alive: self.alive,
            cwd: self.cwd.clone(),
        }
    }

    /// Send to every attached client, dropping the ones that are gone.
    fn broadcast(&mut self, msg: &Outbound) {
        self.clients.retain(|(_, tx)| tx.send(msg.clone()));
    }
}

/// What a restored (or reopened) session starts from.
struct Restored {
    scrollback: Vec<u8>,
    was_alive: bool,
    /// What goes after the stored history ([`restore_suffix`] or
    /// [`reopen_suffix`]).
    marker: fn(&[u8]) -> Vec<u8>,
    /// Append the marker even when there is no history. A restore at start
    /// leaves an empty session unmarked, as the Node server does; a reopen
    /// always says that the shell is a new one (BT-003 FR-25).
    mark_empty: bool,
}

#[derive(Default)]
struct NewSession {
    name: Option<String>,
    id: Option<String>,
    user_name: Option<String>,
    cwd: Option<String>,
    created_at: Option<String>,
    restored: Option<Restored>,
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
    /// The transcript number of each past session closed in this run
    /// (see [`Core::transcript`]). Not saved: after a restart a past
    /// session's history is entry 1, as a restored session's is.
    past_seq: HashMap<String, u64>,
    session_counter: u64,
    next_client: u64,
    /// Proposes ids for new sessions (replaceable in tests).
    id_source: Box<dyn FnMut() -> String + Send>,
    /// The restore at start has been executed. Until then nothing is
    /// saved: a save before the restore would replace the stored sessions
    /// with whatever exists so far (BT-003 FR-20).
    restore_executed: bool,
    /// When the delayed save is due, while one is pending.
    persist_due: Option<Instant>,
    /// The store was unusable and could not be preserved: nothing is
    /// saved in this run, because the first save would move that file over
    /// the backup and the second would drop it (Issue #61).
    saves_blocked: bool,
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
            past_seq: HashMap::new(),
            session_counter: 0,
            next_client: 0,
            id_source: Box::new(random_session_id),
            restore_executed: false,
            persist_due: None,
            saves_blocked: false,
        }
    }

    fn audit(&self, session: &str, via: &str, line: &str) {
        if let Some(audit) = &self.cfg.audit {
            audit.record(session, via, line);
        }
    }

    /// Save the session list now (`persistNow`). The snapshot is taken
    /// here, in order with every other state change; writing it is the
    /// disk thread's work.
    fn persist_now(&mut self) {
        if !self.restore_executed || self.saves_blocked {
            return;
        }
        // Retention is evaluated when the store is saved (BT-003 FR-27).
        self.expire_past(chrono::Utc::now());
        let Some(target) = &self.cfg.store else { return };
        target.save(Snapshot { open: self.sessions.iter().map(Session::record).collect(), past: self.past.clone() });
    }

    /// Ask for a save within [`PERSIST_DELAY`] (`schedulePersist`): output
    /// arrives in bursts, and one save covers a burst.
    fn schedule_persist(&mut self) {
        if self.restore_executed && !self.saves_blocked && self.cfg.store.is_some() && self.persist_due.is_none() {
            self.persist_due = Some(Instant::now() + PERSIST_DELAY);
        }
    }

    /// When [`Core::persist_timer_fired`] wants to be called, if at all.
    pub fn persist_due(&self) -> Option<Instant> {
        self.persist_due
    }

    /// The delayed save is due.
    pub fn persist_timer_fired(&mut self) {
        self.persist_due = None;
        self.persist_now();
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

    fn spawn_shell(&self, id: &str, cwd: &Path) -> std::io::Result<PtyWorker> {
        let spec = SpawnSpec {
            program: self.cfg.shell.program.clone(),
            args: self.cfg.shell.args.clone(),
            cwd: cwd.to_path_buf(),
            env: vec![("TERM".to_string(), "xterm-256color".to_string())],
            cols: INITIAL_COLS,
            rows: INITIAL_ROWS,
        };
        let events = self.events.clone();
        let id = id.to_string();
        let sink = Box::new(move |event: PtyEvent| {
            let cmd = match event {
                PtyEvent::Output(data) => Command::PtyOutput { id: id.clone(), data },
                PtyEvent::Exited => Command::PtyExited { id: id.clone() },
            };
            let _ = events.send(cmd);
        });
        Ok(PtyWorker::start(self.backend.spawn(&spec, sink)?))
    }

    /// Create a session (`createSession` in `src/server.js`). Returns its
    /// index, or the spawn error for a non-restored session.
    fn create_session(&mut self, new: NewSession) -> Result<usize, String> {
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
        let home = self.cfg.home.clone();
        let start_cwd = new.cwd.map(PathBuf::from).unwrap_or_else(|| home.clone());

        let mut pty = None;
        let mut cwd = start_cwd.clone();
        if new.restored.as_ref().is_none_or(|r| r.was_alive) {
            match self.spawn_shell(&id, &start_cwd) {
                Ok(worker) => pty = Some(worker),
                Err(e) => {
                    if new.restored.is_none() {
                        return Err(format!("spawn shell failed: {e}"));
                    }
                    // A restored session whose cwd vanished gets one retry
                    // in the home dir; if that fails too it restores as an
                    // exited entry rather than sinking the whole restore.
                    if start_cwd != home {
                        if let Ok(worker) = self.spawn_shell(&id, &home) {
                            pty = Some(worker);
                            cwd = home;
                        }
                    }
                }
            }
        }

        let mut session = Session {
            id,
            name,
            user_name: new.user_name,
            created_at: new.created_at.unwrap_or_else(now_rfc3339),
            alive: pty.is_some(),
            pty,
            cwd: cwd.to_string_lossy().into_owned(),
            osc7: Osc7Tracker::default(),
            scrollback: Vec::new(),
            clients: Vec::new(),
            restored_pending_seal: false,
            restored_replay: false,
            transcript: Transcript::default(),
            last_active: None,
            last_activity: Instant::now(),
            stopped_by_product: false,
        };
        let fresh = new.restored.is_none();
        if let Some(restored) = new.restored.filter(|r| r.mark_empty || !r.scrollback.is_empty()) {
            // Replay the stored history, then mark where the old shell
            // ended: what follows the marker is the fresh shell's output.
            let mut sb = restored.scrollback;
            let suffix = (restored.marker)(&sb);
            sb.extend_from_slice(&suffix);
            session.scrollback = cap_persist_scrollback(sb);
            // A live restored session's marker sits at the end of the
            // replay, where the fresh shell's ConPTY resize repaint would
            // overwrite it; the first attach is told to seal the replay
            // into its scrollback (Issue #53).
            session.restored_pending_seal = session.alive;
            session.restored_replay = true;
            // The agent API reads the restored history as entry 1.
            session.transcript.seed(&session.scrollback);
        }
        self.sessions.push(session);
        // A new session is saved at once. Restored ones are what the store
        // already holds.
        if fresh {
            self.persist_now();
        }
        Ok(self.sessions.len() - 1)
    }

    /// `POST /api/sessions`: a session nobody is attached to.
    fn create(&mut self, name: Option<String>) -> Result<SessionInfo, String> {
        let index = self.create_session(NewSession { name, ..Default::default() })?;
        Ok(self.sessions[index].info())
    }

    /// `POST /api/exec`: type `command` and Enter into the session.
    fn exec(&mut self, id: &str, command: &str) -> ExecOutcome {
        let Some(session) = self.sessions.iter().find(|s| s.id == id) else { return ExecOutcome::NoSuchSession };
        let Some(pty) = session.pty.as_ref().filter(|_| session.alive) else { return ExecOutcome::Exited };
        self.audit(&session.name, "api", command);
        pty.send(PtyOp::Write(format!("{command}\r").into_bytes()));
        let outcome = ExecOutcome::Sent { session: session.id.clone(), seq: session.transcript.seq() };
        if let Some(session) = self.session_mut(id) {
            session.touch();
        }
        outcome
    }

    /// Input from an attached client.
    fn input(&mut self, id: &str, data: Vec<u8>) {
        let Some(session) = self.session_mut(id) else { return };
        if let Some(pty) = session.pty.as_ref() {
            pty.send(PtyOp::Write(data));
            session.touch();
        }
    }

    /// `GET /api/transcript`: the plain text after entry `since`.
    ///
    /// A past session answers too (BT-006 FR-23, Issue #82): reading is
    /// all that is left of it, and an agent that typed `exit` wants the
    /// last output. Its kept history is ONE entry. Closed in this run, the
    /// entry is numbered one above everything the session had, so whatever
    /// `seq` the agent was given while the shell ran reads the history;
    /// after a restart it is entry 1, as a restored session's history is.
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
        let text = strip_ansi(&String::from_utf8_lossy(&past.scrollback));
        let seq = if text.is_empty() { 0 } else { self.past_seq.get(id).copied().unwrap_or(1) };
        Some(TranscriptView {
            session: past.id.clone(),
            name: past.name.clone(),
            seq,
            alive: false,
            text: if (seq as f64) > since { text } else { String::new() },
        })
    }

    fn attach(&mut self, target: AttachTarget, client: ClientTx) -> Option<Attached> {
        let error = |code: &str, message: &str| {
            let _ = client.send(Outbound::Text(json(&ErrorMsg { kind: "error", code, message })));
            let _ = client.send(Outbound::Close);
        };
        let index = match target {
            AttachTarget::New { name } => match self.create_session(NewSession { name, ..Default::default() }) {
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
        };
        self.next_client += 1;
        let client_id = self.next_client;
        let machine = self.cfg.machine.clone();
        let session = &mut self.sessions[index];

        let _ = client.send_on_attach(Outbound::Text(json(&Hello {
            kind: "session",
            id: &session.id,
            name: &session.name,
            user_name: session.user_name.as_deref(),
            machine: &machine,
            alive: session.alive,
            restored: session.restored_replay,
            cwd: &session.cwd,
        })));
        // Replay scrollback so a reattached tab restores its screen: the
        // whole buffer as one binary message.
        if !session.scrollback.is_empty() {
            let _ = client.send_on_attach(Outbound::Binary(session.scrollback.clone()));
            if session.restored_pending_seal {
                // First attach since the restore: the replay is complete.
                session.restored_pending_seal = false;
                let _ = client.send_on_attach(Outbound::Text(r#"{"type":"replay_end","restored":true}"#.to_string()));
            }
        }
        session.clients.push((client_id, client));
        Some(Attached { session: session.id.clone(), name: session.name.clone(), client: client_id })
    }

    fn pty_output(&mut self, id: &str, data: Vec<u8>) {
        let cap = self.cfg.scrollback_cap;
        let Some(session) = self.session_mut(id) else { return };
        if let Some(cwd) = session.osc7.feed(&data) {
            if cwd != session.cwd {
                session.cwd = cwd;
                let msg = Outbound::Text(json(&CwdMsg { kind: "cwd", cwd: &session.cwd }));
                session.broadcast(&msg);
            }
        }
        session.scrollback.extend_from_slice(&data);
        if session.scrollback.len() > cap {
            trim_scrollback_in_place(&mut session.scrollback, cap);
        }
        // Keep at most ~4x scrollback of plain text.
        session.transcript.feed(&data, cap.saturating_mul(4));
        session.touch();
        session.broadcast(&Outbound::Binary(data));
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
        session.alive = false;
        // The stream has ended: release the worker (and its thread) now
        // instead of holding it until the session is deleted.
        session.pty = None;
        if session.stopped_by_product {
            // Still an open tab; saved as one that gets a shell again.
            self.persist_now();
            return;
        }
        session.scrollback.extend_from_slice(EXIT_NOTE);
        session.broadcast(&Outbound::Binary(EXIT_NOTE.to_vec()));
        self.close_tab(index, ClosedBy::Exit);
    }

    /// Remove a session, close its clients and kill its shell.
    fn destroy(&mut self, id: &str) -> bool {
        let Some(index) = self.sessions.iter().position(|s| s.id == id) else { return false };
        let mut session = self.sessions.remove(index);
        // A killed session must not come back at the next start.
        self.persist_now();
        // A tab left open on a destroyed session would sit silent forever;
        // closing lets the client's recovery path take over.
        session.broadcast(&Outbound::Close);
        if let Some(pty) = session.pty.take() {
            pty.kill();
        }
        true
    }

    /// Close a tab (BT-003 FR-23): end the shell if it is alive, close the
    /// attached clients, and keep the session — name, cwd, timestamps and
    /// the scrollback tail — as a past session. Saved at once.
    fn close(&mut self, id: &str) -> bool {
        let Some(index) = self.sessions.iter().position(|s| s.id == id) else { return false };
        self.close_tab(index, ClosedBy::Tab);
        true
    }

    /// Move the session at `index` to the past sessions.
    fn close_tab(&mut self, index: usize, by: ClosedBy) {
        let mut session = self.sessions.remove(index);
        let reason = match by {
            ClosedBy::Tab => "tab",
            ClosedBy::Exit => "exit",
            ClosedBy::Idle => "idle",
        };
        if by == ClosedBy::Exit {
            // Nobody asked for this tab to go: say where it went.
            self.audit(&session.name, "server", &format!("tab closed: the shell exited ({})", session.id));
        }
        self.past_seq.insert(session.id.clone(), session.transcript.seq() + 1);
        self.past.push(Arc::new(PastRecord {
            id: session.id.clone(),
            name: session.name.clone(),
            user_name: session.user_name.clone(),
            cwd: session.cwd.clone(),
            created_at: session.created_at.clone(),
            last_active_at: session.last_active.map(rfc3339),
            closed_at: now_rfc3339(),
            scrollback: cap_persist_scrollback(std::mem::take(&mut session.scrollback)),
        }));
        // At once: after a restart this session must be a past session,
        // not a tab again.
        self.persist_now();
        // The page is told why its socket closes, so it moves to another
        // tab instead of trying to get this session back.
        session.broadcast(&Outbound::Text(json(&ClosedMsg { kind: "closed", reason })));
        session.broadcast(&Outbound::Close);
        if let Some(pty) = session.pty.take() {
            pty.kill();
        }
    }

    /// How often the idle sweep runs (`sweepIntervalMs`); `None` without
    /// a timeout.
    pub fn idle_sweep_interval(&self) -> Option<Duration> {
        self.cfg.idle_timeout.map(idle::sweep_interval)
    }

    /// Close every session with a shell that has seen no input and no
    /// output for the idle timeout at `now`. Returns how many.
    ///
    /// As with the Node server the clients get the note and the audit log
    /// a line. Unlike there the session is not discarded: its tab closes
    /// and it is kept as a past session (BT-003 FR-34) — nobody asked for
    /// its history to go.
    pub fn sweep_idle(&mut self, now: Instant) -> usize {
        let Some(timeout) = self.cfg.idle_timeout else { return 0 };
        let mut closed = 0;
        while let Some(index) =
            self.sessions.iter().position(|s| s.alive && idle::is_idle(s.last_activity, now, timeout))
        {
            let session = &mut self.sessions[index];
            println!("closing idle session {} ({})", session.name, session.id);
            session.scrollback.extend_from_slice(IDLE_NOTE);
            session.broadcast(&Outbound::Binary(IDLE_NOTE.to_vec()));
            let name = session.name.clone();
            self.audit(&name, "server", "session closed: idle timeout");
            self.close_tab(index, ClosedBy::Idle);
            closed += 1;
        }
        closed
    }

    /// Test hook: make the session look as if its last activity was
    /// `ago` in the past.
    #[cfg(test)]
    fn age(&mut self, id: &str, ago: Duration) {
        let session = self.session_mut(id).expect("session");
        session.last_activity = Instant::now().checked_sub(ago).expect("a clock that old");
    }

    /// Remove the past sessions that have outlived their retention at
    /// `now` (BT-003 FR-27). This discards kept history without the user
    /// asking, so each one is named in the audit log. Returns how many.
    fn expire_past(&mut self, now: chrono::DateTime<chrono::Utc>) -> usize {
        if !self.past.iter().any(|p| past_expired(&p.closed_at, now)) {
            return 0;
        }
        let (expired, kept): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.past).into_iter().partition(|p| past_expired(&p.closed_at, now));
        self.past = kept;
        for dropped in &expired {
            self.past_seq.remove(&dropped.id);
            let line = format!(
                "past session dropped ({}, closed {}): older than {PAST_RETENTION_DAYS} days",
                dropped.id, dropped.closed_at
            );
            println!("{}: {line}", dropped.name);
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
        for session in &mut self.sessions {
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
                created_at: p.created_at.clone(),
                last_active_at: p.last_active_at.clone(),
                closed_at: p.closed_at.clone(),
                cwd: p.cwd.clone(),
                bytes: p.scrollback.len(),
            })
            .collect();
        PastList { retention_days: PAST_RETENTION_DAYS, sessions }
    }

    /// Reopen a past session (BT-003 FR-25): its history, the reopen
    /// marker on a line of its own, and a fresh shell, as a new tab. The
    /// name, user name, cwd and creation time carry over. The id does not:
    /// events of the shell that was killed at close may still be on their
    /// way, addressed to the old id, and must find no session.
    fn reopen(&mut self, id: &str) -> Result<SessionInfo, ReopenError> {
        let position = self.past.iter().position(|p| p.id == id).ok_or(ReopenError::NoSuchSession)?;
        let record = self.past[position].clone();
        let text = |s: &str| Some(s.to_string()).filter(|s| !s.is_empty());
        let new = NewSession {
            name: Some(record.name.clone()),
            id: None,
            user_name: record.user_name.clone(),
            cwd: text(&record.cwd),
            created_at: text(&record.created_at),
            restored: Some(Restored {
                scrollback: record.scrollback.clone(),
                was_alive: true,
                marker: reopen_suffix,
                mark_empty: true,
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
        self.persist_now();
        Ok(self.sessions[index].info())
    }

    /// Remove a past session for good (BT-003 FR-26) — the one operation
    /// that discards a session's history on request.
    fn delete_past(&mut self, id: &str) -> bool {
        let Some(position) = self.past.iter().position(|p| p.id == id) else { return false };
        let deleted = self.past.remove(position);
        self.past_seq.remove(id);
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
        self.persist_now();
        self.persist_due = None;
        for mut session in std::mem::take(&mut self.sessions) {
            // Attached clients see why the session ended, then the close.
            session.broadcast(&Outbound::Binary(SERVER_STOPPED_NOTE.to_vec()));
            self.audit(&session.name, "server", "session closed: server stopped");
            session.broadcast(&Outbound::Close);
            if let Some(pty) = session.pty.take() {
                pty.kill();
            }
        }
    }

    fn list(&self) -> Vec<SessionInfo> {
        let mut list: Vec<SessionInfo> = self.sessions.iter().map(Session::info).collect();
        // Ordered by the created_at TEXT, as the Node server does
        // (`a.created_at < b.created_at` in listSessions). That is not
        // chronological across differing UTC offsets; it is kept on purpose
        // so both servers list the same store in the same order. Changing
        // it is a protocol change to make in both implementations at once.
        list.sort_by(|a, b| a.created_at.cmp(&b.created_at)); // stable
        list
    }

    fn rename(&mut self, id: &str, name: Option<String>) -> Option<SessionInfo> {
        let session = self.session_mut(id)?;
        session.user_name = name.as_deref().and_then(sanitize_user_name);
        // Tell attached clients so their tab titles follow immediately.
        let msg = Outbound::Text(json(&RenamedMsg { kind: "renamed", user_name: session.user_name.as_deref() }));
        session.broadcast(&msg);
        let info = session.info();
        self.persist_now();
        Some(info)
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
        if let Some(reading) = reading {
            let report = |core: &Core, line: store::OutcomeLine| {
                if line.problem {
                    eprintln!("{}", line.text);
                } else {
                    println!("{}", line.text);
                }
                core.audit("server", "server", &line.text);
            };
            // The store was read before the listener was bound. A file
            // that looked unusable then is read again before it is moved
            // aside: a store another process was just replacing (a
            // previous instance finishing its last save) must not be
            // quarantined on the strength of what it was a moment ago.
            let reading = if reading.needs_quarantine { store::read_store(&reading.path) } else { reading };
            // Before anything can be saved over it.
            let quarantined_to =
                if reading.needs_quarantine { store::quarantine_store(&reading.path, chrono::Utc::now()) } else { None };
            if let Some(line) = store::load_failure_line(&reading, quarantined_to.as_deref()) {
                report(self, line);
            }
            if reading.needs_quarantine && quarantined_to.is_none() {
                self.saves_blocked = true;
                report(self, store::saves_off_line());
            }
            restored = self.execute_restore(reading.plan.clone());
            report(self, store::restored_line(&reading, restored));
            if let Some(line) = store::past_kept_line(self.past.len()) {
                report(self, line);
            }
        }
        self.restore_executed = true;
        // Past sessions that outlived their retention while the server was
        // not running go now, and the store is saved without them.
        if self.expire_past(chrono::Utc::now()) > 0 {
            self.persist_now();
        }
        restored
    }

    /// Recreate the sessions of a plan — the open tabs: start the shells
    /// and append the markers — and take over its past sessions, which get
    /// no shell and no marker. Returns how many sessions were recreated.
    fn execute_restore(&mut self, plan: RestorePlan) -> usize {
        // The past sessions first: a label one of them holds must not be
        // generated for a new session (reopening gives it back), and its
        // id must not be issued again.
        for StoredPast { id, name, user_name, cwd, created_at, last_active_at, closed_at, scrollback } in plan.past {
            if self.past.iter().any(|p| p.id == id) || plan.sessions.iter().any(|s| s.id == id) {
                continue;
            }
            if let Some(n) = adoptable_label_number(&name) {
                self.session_counter = self.session_counter.max(n);
            }
            self.past.push(Arc::new(PastRecord {
                id,
                name,
                user_name,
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
            }));
        }
        let mut restored = 0;
        for StoredSession { id, name, user_name, cwd, created_at, alive, scrollback } in plan.sessions {
            if self.sessions.iter().any(|s| s.id == id) {
                continue;
            }
            let new = NewSession {
                name: Some(name),
                id: Some(id),
                user_name,
                cwd,
                created_at,
                restored: Some(Restored { scrollback, was_alive: alive, marker: restore_suffix, mark_empty: false }),
            };
            if let Ok(index) = self.create_session(new) {
                restored += 1;
                // A session that was alive and got no shell comes back as
                // exited — and is saved that way from now on. Say so: the
                // audit log is where a partial restore is diagnosed from.
                let session = &self.sessions[index];
                if alive && !session.alive {
                    let line = format!(
                        "session persistence: could not start a shell for {} ({}); restored as exited",
                        session.name, session.id
                    );
                    eprintln!("{line}");
                    self.audit("server", "server", &line);
                }
            }
        }
        restored
    }

    /// Handle one command. Returns `false` once the actor should stop.
    pub fn handle(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::Attach { target, client, reply } => {
                let _ = reply.send(self.attach(target, client));
            }
            Command::Detach { session, client } => {
                if let Some(s) = self.session_mut(&session) {
                    s.clients.retain(|(id, _)| *id != client);
                }
            }
            Command::Input { session, data } => self.input(&session, data),
            Command::Resize { session, cols, rows } => {
                if cols > 0 && rows > 0 {
                    if let Some(pty) = self.session_mut(&session).and_then(|s| s.pty.as_ref()) {
                        pty.send(PtyOp::Resize(cols, rows));
                    }
                }
            }
            Command::List { reply } => {
                let _ = reply.send(self.list());
            }
            Command::Kill { id, reply } => {
                let _ = reply.send(self.destroy(&id));
            }
            Command::Close { id, reply } => {
                let _ = reply.send(self.close(&id));
            }
            Command::ListPast { reply } => {
                let _ = reply.send(self.list_past());
            }
            Command::Reopen { id, reply } => {
                let _ = reply.send(self.reopen(&id));
            }
            Command::DeletePast { id, reply } => {
                let _ = reply.send(self.delete_past(&id));
            }
            Command::Rename { id, name, reply } => {
                let _ = reply.send(self.rename(&id, name));
            }
            Command::ExecuteRestore { reading, reply } => {
                let _ = reply.send(self.execute_startup_restore(reading));
            }
            Command::Create { name, reply } => {
                let _ = reply.send(self.create(name));
            }
            Command::Exec { session, command, reply } => {
                let _ = reply.send(self.exec(&session, &command));
            }
            Command::Transcript { session, since, reply } => {
                let _ = reply.send(self.transcript(&session, since));
            }
            Command::PtyOutput { id, data } => self.pty_output(&id, data),
            Command::PtyExited { id } => self.pty_exited(&id),
            Command::Shutdown { reply } => {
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
}

impl Coordinator {
    /// Start the actor on the current runtime.
    pub fn start(cfg: CoreConfig, backend: Arc<dyn PtyBackend>) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut core = Core::new(cfg, backend, tx.clone());
        tokio::spawn(async move {
            // The idle sweep, at the Node server's pace. (Without a
            // timeout the interval is never polled.)
            let sweeping = core.idle_sweep_interval();
            let mut sweep = tokio::time::interval(sweeping.unwrap_or(Duration::from_secs(3600)));
            sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                // Commands, and the delayed save when one is pending.
                let due = core.persist_due().map(tokio::time::Instant::from_std);
                let cmd = tokio::select! {
                    cmd = rx.recv() => cmd,
                    _ = async { tokio::time::sleep_until(due.unwrap()).await }, if due.is_some() => {
                        core.persist_timer_fired();
                        continue;
                    }
                    _ = sweep.tick(), if sweeping.is_some() => {
                        core.sweep_idle(Instant::now());
                        continue;
                    }
                };
                let Some(cmd) = cmd else { break };
                if !core.handle(cmd) {
                    break;
                }
            }
        });
        Coordinator { tx }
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

    pub fn input(&self, session: String, data: Vec<u8>) {
        self.send(Command::Input { session, data });
    }

    pub fn resize(&self, session: String, cols: u16, rows: u16) {
        self.send(Command::Resize { session, cols, rows });
    }

    pub async fn list(&self) -> Vec<SessionInfo> {
        self.ask(|reply| Command::List { reply }).await.unwrap_or_default()
    }

    pub async fn kill(&self, id: String) -> bool {
        self.ask(|reply| Command::Kill { id, reply }).await.unwrap_or(false)
    }

    pub async fn close(&self, id: String) -> bool {
        self.ask(|reply| Command::Close { id, reply }).await.unwrap_or(false)
    }

    pub async fn list_past(&self) -> PastList {
        self.ask(|reply| Command::ListPast { reply }).await.unwrap_or_default()
    }

    pub async fn reopen(&self, id: String) -> Result<SessionInfo, ReopenError> {
        self.ask(|reply| Command::Reopen { id, reply })
            .await
            .unwrap_or_else(|| Err(ReopenError::Shell("the server is shutting down".to_string())))
    }

    pub async fn delete_past(&self, id: String) -> bool {
        self.ask(|reply| Command::DeletePast { id, reply }).await.unwrap_or(false)
    }

    pub async fn rename(&self, id: String, name: Option<String>) -> Option<SessionInfo> {
        self.ask(|reply| Command::Rename { id, name, reply }).await.flatten()
    }

    /// Queue the restore at start and return at once; the receiver answers
    /// when it has been executed. Queued before the server starts serving,
    /// it is ahead of every command a client can cause.
    pub fn begin_restore(&self, reading: Option<StoreReading>) -> oneshot::Receiver<usize> {
        let (reply, done) = oneshot::channel();
        self.send(Command::ExecuteRestore { reading, reply });
        done
    }

    pub async fn create(&self, name: Option<String>) -> Result<SessionInfo, String> {
        self.ask(|reply| Command::Create { name, reply })
            .await
            .unwrap_or_else(|| Err("the server is shutting down".to_string()))
    }

    pub async fn exec(&self, session: String, command: String) -> ExecOutcome {
        self.ask(|reply| Command::Exec { session, command, reply }).await.unwrap_or(ExecOutcome::NoSuchSession)
    }

    pub async fn transcript(&self, session: String, since: f64) -> Option<TranscriptView> {
        self.ask(|reply| Command::Transcript { session, since, reply }).await.flatten()
    }

    /// Destroy every session and stop the actor.
    pub async fn shutdown(&self) {
        self.ask(|reply| Command::Shutdown { reply }).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::{EventSink, Pty};
    use crate::restore::{plan_restore, reopen_suffix, REOPEN_BOUNDARY, RESTORE_BOUNDARY};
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
    }

    struct FakePty(Arc<Mutex<Vec<PtyOp>>>);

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
        fn pid(&self) -> u32 {
            4242
        }
    }

    impl PtyBackend for FakeBackend {
        fn spawn(&self, spec: &SpawnSpec, sink: EventSink) -> std::io::Result<Box<dyn Pty>> {
            if *self.fail_all.lock().unwrap() || self.bad_cwds.lock().unwrap().contains(&spec.cwd) {
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "File not found"));
            }
            let ops = Arc::new(Mutex::new(Vec::new()));
            self.spawns.lock().unwrap().push(FakeSpawn { spec: spec.clone(), sink, ops: ops.clone() });
            Ok(Box::new(FakePty(ops)))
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

    fn rig_with_cap(cap: usize) -> Rig {
        rig_with(cap, None, None)
    }

    fn rig_with(cap: usize, store: Option<StoreTarget>, audit: Option<AuditLog>) -> Rig {
        let (tx, rx) = mpsc::unbounded_channel();
        let backend = Arc::new(FakeBackend::default());
        let cfg = CoreConfig {
            shell: ShellCommand { program: "shell.exe".into(), args: vec!["-NoLogo".into()] },
            scrollback_cap: cap,
            machine: "test-machine".into(),
            home: PathBuf::from("/home/test"),
            store,
            audit,
            idle_timeout: None,
        };
        Rig { core: Core::new(cfg, backend.clone(), tx), rx, backend }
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
        /// A server start on this directory: a fresh core, nothing
        /// restored yet.
        fn rig(&self) -> Rig {
            let target = StoreTarget::new(self.store(), self.disk.clone());
            let audit = AuditLog::new(self.dir.join("audit.log"), self.disk.clone());
            rig_with(1 << 20, Some(target), Some(audit))
        }
        /// A start that has executed its restore, as `main` does.
        fn started(&self) -> Rig {
            let mut rig = self.rig();
            let reading = store::read_store(&self.store());
            rig.core.execute_startup_restore(Some(reading));
            rig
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
            self.attach(AttachTarget::New { name: None })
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
        fn list(&self) -> Vec<SessionInfo> {
            self.core.list()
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
                r#"{{"type":"session","id":"{id}","name":"shell-1","user_name":null,"machine":"test-machine","alive":true,"restored":false,"cwd":"/home/test"}}"#
            )
        );
        assert_eq!(id.len(), 8);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn the_shell_is_spawned_as_configured() {
        let mut rig = rig();
        rig.attach_new();
        let spawns = rig.backend.spawns.lock().unwrap();
        assert_eq!(
            spawns[0].spec,
            SpawnSpec {
                program: "shell.exe".into(),
                args: vec!["-NoLogo".into()],
                cwd: PathBuf::from("/home/test"),
                env: vec![("TERM".into(), "xterm-256color".into())],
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
        // Not a restored session: no replay_end, ever.
        rig.output(0, b"later");
        assert_eq!(second.drain(), [Outbound::Binary(b"later".to_vec())]);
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
        // Listed by creation time, not store order.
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
        assert!(past[0].scrollback.ends_with(EXIT_NOTE));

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
        rig.core.handle(Command::Shutdown { reply });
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

    #[test]
    fn a_slow_disk_holds_back_one_snapshot_not_all_of_them() {
        let p = Persisted::new();
        let mut rig = p.started();
        let a = rig.attach_new();
        p.disk.flush();
        // The disk thread is busy; meanwhile the sessions change 50 times.
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        p.disk.run(move || drop(blocked.recv()));
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for n in 0..50 {
            rig.core.rename(&a.session(), Some(format!("name-{n}")));
        }
        // One write is queued for all of them …
        let counter = writes.clone();
        p.disk.run(move || drop(counter.fetch_add(1, Ordering::SeqCst)));
        release.send(()).unwrap();
        // … and it writes the newest state.
        assert_eq!(p.saved()[0].user_name.as_deref(), Some("name-49"));
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        // The generation it replaced is the one from before the burst.
        let bak = store::read_store(&store::backup_path(&p.store())).plan.sessions;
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
                "session=server\tvia=server\tsession persistence: could not start a shell for shell-3 (aaaa1111); \
                 restored as exited"
                    .to_string(),
                format!("session=server\tvia=server\tsession persistence: restored 1 session(s) from {}", p.store().display()),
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
        rig.core.handle(Command::Shutdown { reply });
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
        assert_eq!(p.files(), ["audit.log", "sessions.json"]);
        assert_eq!(p.audit_lines().len(), 1, "only the restored line: nothing failed to load");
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

    fn stored_record(id: &str, name: &str, scrollback: &[u8]) -> Record {
        Record {
            id: id.into(),
            name: name.into(),
            user_name: None,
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
            rig.core.handle(Command::Shutdown { reply });
            (a.session(), b.session())
        };

        // Second run on the same directory (the first one let the disk
        // thread finish before it ended, as `main` does).
        p.disk.flush();
        // The second tab is stored as exited. This server no longer leaves
        // such a tab behind (an exit closes the tab), but a store written
        // by the Node server or by an earlier version can hold one.
        let mut file: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p.store()).unwrap()).unwrap();
        file["sessions"][1]["alive"] = false.into();
        std::fs::write(p.store(), file.to_string()).unwrap();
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
            &format!("session=server\tvia=server\tsession persistence: restored 2 session(s) from {}", p.store().display())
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
            source: store::Source::Main,
            failure: None,
            needs_quarantine: false,
        };
        assert_eq!(rig.core.execute_startup_restore(Some(again)), 0);
        assert!(rig.list().is_empty());
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 1);
        assert_eq!(p.audit_lines().len(), 1, "one outcome line, from the one restore");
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
    fn a_session_created_by_the_api_runs_commands_with_nobody_attached() {
        let p = Persisted::new();
        let mut rig = p.started();
        let info = rig.core.create(Some("agent".into())).unwrap();
        assert_eq!((info.name.as_str(), info.alive, info.cwd.as_str()), ("agent", true, "/home/test"));
        assert_eq!(p.saved().len(), 1, "saved like any new session");

        // The transcript position before the command is what exec answers.
        rig.output(0, b"PS> ");
        let sent = rig.core.exec(&info.id, "echo hi");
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
    fn exec_refuses_a_missing_or_exited_session() {
        let mut rig = rig();
        assert_eq!(rig.core.exec("nope", "x"), ExecOutcome::NoSuchSession);
        // An open tab without a shell: the product ended it.
        let info = rig.core.create(None).unwrap();
        rig.core.quiesce();
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(rig.core.exec(&info.id, "x"), ExecOutcome::Exited);
        let view = rig.core.transcript(&info.id, 0.0).unwrap();
        assert!(!view.alive);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(rig.ops(0, 1), [PtyOp::Kill], "nothing was typed");
        // A shell that exited on its own closed its tab: no such session.
        let gone = rig.core.create(None).unwrap();
        rig.emit(1, PtyEvent::Exited);
        assert_eq!(rig.core.exec(&gone.id, "x"), ExecOutcome::NoSuchSession);
    }

    // --- idle timeout ---------------------------------------------------------

    const IDLE: Duration = Duration::from_secs(60);

    fn idle_rig(p: &Persisted) -> Rig {
        let mut rig = p.rig();
        rig.core.cfg.idle_timeout = Some(IDLE);
        rig.core.execute_startup_restore(Some(store::read_store(&p.store())));
        rig
    }

    #[test]
    fn an_idle_session_is_closed_at_its_deadline_and_kept_as_a_past_session() {
        let p = Persisted::new();
        let mut rig = idle_rig(&p);
        let mut a = rig.attach_new();
        let id = a.session();
        let busy = rig.attach_new();
        rig.output(0, b"PS> ");
        a.drain();

        // Just before the deadline nothing happens.
        rig.core.age(&id, IDLE - Duration::from_millis(50));
        assert_eq!(rig.core.sweep_idle(Instant::now()), 0);
        assert_eq!(rig.list().len(), 2);

        rig.core.age(&id, IDLE);
        assert_eq!(rig.core.sweep_idle(Instant::now()), 1);
        // The clients see why, are told the tab closed, and are closed.
        let got = a.drain();
        assert_eq!(got.len(), 3, "{got:?}");
        assert_eq!(got[0], Outbound::Binary(IDLE_NOTE.to_vec()));
        assert_eq!(text_json(&got[1]), serde_json::json!({"type": "closed", "reason": "idle"}));
        assert_eq!(got[2], Outbound::Close);
        assert_eq!(rig.ops(0, 1), [PtyOp::Kill]);
        // The other session is untouched; this one is a past session whose
        // history ends with the note.
        assert_eq!(rig.list().into_iter().map(|s| s.id).collect::<Vec<_>>(), [busy.session()]);
        p.disk.flush();
        let stored = store::read_store(&p.store()).plan;
        assert_eq!(stored.sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [busy.session()]);
        let mut history = b"PS> ".to_vec();
        history.extend_from_slice(IDLE_NOTE);
        assert_eq!((stored.past.len(), stored.past[0].id.as_str()), (1, id.as_str()));
        assert_eq!(stored.past[0].scrollback, history);
        assert!(p.audit_lines().contains(&"session=shell-1\tvia=server\tsession closed: idle timeout".to_string()));

        // The killed shell's end arrives later: nothing more happens, and
        // the history does not get an exit note on top.
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(rig.core.list_past().sessions.len(), 1);
        p.disk.flush();
        assert_eq!(store::read_store(&p.store()).plan.past[0].scrollback, history);
        // A second sweep finds nothing left to close.
        assert_eq!(rig.core.sweep_idle(Instant::now()), 0);
    }

    #[test]
    fn output_and_input_keep_a_session_from_idling_and_a_resize_does_not() {
        let p = Persisted::new();
        let mut rig = idle_rig(&p);
        let late = IDLE + Duration::from_secs(5);
        let a = rig.attach_new();
        let id = a.session();

        rig.core.age(&id, late);
        rig.output(0, b"still building\r\n");
        assert_eq!(rig.core.sweep_idle(Instant::now()), 0, "output is activity");

        rig.core.age(&id, late);
        rig.core.input(&id, b"x".to_vec());
        assert_eq!(rig.core.sweep_idle(Instant::now()), 0, "typing is activity");

        rig.core.age(&id, late);
        assert!(matches!(rig.core.exec(&id, "echo"), ExecOutcome::Sent { .. }));
        assert_eq!(rig.core.sweep_idle(Instant::now()), 0, "an API command is activity");

        rig.core.age(&id, late);
        rig.core.handle(Command::Resize { session: id.clone(), cols: 100, rows: 30 });
        rig.core.list();
        assert_eq!(rig.core.transcript(&id, 0.0).map(|v| v.alive), Some(true));
        assert_eq!(rig.core.sweep_idle(Instant::now()), 1, "resizing, listing and reading are not");
    }

    #[test]
    fn without_a_timeout_nothing_is_ever_closed_for_idling() {
        let mut rig = rig();
        assert_eq!(rig.core.idle_sweep_interval(), None);
        let a = rig.attach_new();
        rig.core.age(&a.session(), Duration::from_secs(365 * 24 * 3600));
        assert_eq!(rig.core.sweep_idle(Instant::now()), 0);
        assert_eq!(rig.list().len(), 1);
    }

    #[test]
    fn the_sweep_runs_as_often_as_the_node_server_sweeps() {
        let p = Persisted::new();
        let mut rig = idle_rig(&p);
        assert_eq!(rig.core.idle_sweep_interval(), Some(Duration::from_secs(30)));
        rig.core.cfg.idle_timeout = Some(Duration::from_secs(3));
        assert_eq!(rig.core.idle_sweep_interval(), Some(Duration::from_millis(1500)));
        rig.core.cfg.idle_timeout = Some(Duration::from_millis(500));
        assert_eq!(rig.core.idle_sweep_interval(), Some(Duration::from_secs(1)));
    }

    #[test]
    fn a_tab_without_a_shell_is_not_closed_for_idling() {
        let p = Persisted::new();
        let mut rig = idle_rig(&p);
        let a = rig.attach_new();
        let id = a.session();
        // The product ended the shell (update handoff): the tab waits for
        // the next start, however long that takes.
        rig.core.quiesce();
        rig.emit(0, PtyEvent::Exited);
        rig.core.age(&id, IDLE * 10);
        assert_eq!(rig.core.sweep_idle(Instant::now()), 0);
        assert_eq!(rig.list().into_iter().map(|s| (s.id, s.alive)).collect::<Vec<_>>(), [(id, false)]);
        assert!(rig.core.list_past().sessions.is_empty());
    }

    #[test]
    fn every_idle_session_is_closed_in_one_sweep_and_restored_ones_start_fresh() {
        let p = Persisted::new();
        let mut rig = idle_rig(&p);
        let ids: Vec<String> = (0..3).map(|_| rig.attach_new().session()).collect();
        rig.core.age(&ids[0], IDLE);
        rig.core.age(&ids[2], IDLE * 2);
        assert_eq!(rig.core.sweep_idle(Instant::now()), 2);
        assert_eq!(rig.list().into_iter().map(|s| s.id).collect::<Vec<_>>(), [ids[1].clone()]);
        let lines = p.audit_lines();
        assert_eq!(lines.iter().filter(|l| l.ends_with("session closed: idle timeout")).count(), 2);

        // A restart: the remaining tab comes back with a full timeout
        // ahead of it — the time the server was down does not count.
        rig.core.shutdown();
        p.disk.flush();
        let mut rig = idle_rig(&p);
        assert_eq!(rig.core.sweep_idle(Instant::now()), 0);
        assert_eq!(rig.list().len(), 1);
        assert_eq!(rig.core.list_past().sessions.len(), 2);
    }

    #[test]
    fn an_idle_close_reaches_a_client_that_stopped_reading_as_a_close() {
        let p = Persisted::new();
        let mut rig = idle_rig(&p);
        // A client with a tiny allowance that never reads.
        let (tx, mut slow) = client_channel_with_limit(8);
        let attached = rig.core.attach(AttachTarget::New { name: None }, tx).unwrap();
        rig.output(0, &[b'x'; 64]);
        rig.output(0, &[b'x'; 64]);
        assert!(rig.core.sessions[0].clients.is_empty(), "it fell behind and was dropped");
        // The session idles out all the same, and is kept.
        rig.core.age(&attached.session, IDLE);
        assert_eq!(rig.core.sweep_idle(Instant::now()), 1);
        assert_eq!(rig.core.list_past().sessions.len(), 1);
        while slow.try_recv().is_some() {}
    }

    #[test]
    fn a_past_session_still_answers_the_transcript() {
        let p = Persisted::new();
        let mut rig = p.started();
        let info = rig.core.create(None).unwrap();
        rig.output(0, b"PS> ");
        let ExecOutcome::Sent { seq, .. } = rig.core.exec(&info.id, "exit") else { panic!("not sent") };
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
        assert_eq!(rig.core.exec(&info.id, "x"), ExecOutcome::NoSuchSession);

        // A tab closed by its x is read the same way; one that never
        // printed has nothing, and says so with seq 0.
        let silent = rig.core.create(None).unwrap();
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
        assert_eq!(rig.core.create(None).unwrap_err(), "spawn shell failed: File not found");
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

    // --- input, resize ------------------------------------------------------

    #[test]
    fn input_and_resize_reach_the_pty_in_order() {
        let mut rig = rig();
        let c = rig.attach_new();
        let id = c.session();
        rig.core.handle(Command::Input { session: id.clone(), data: b"echo hi\r".to_vec() });
        rig.core.handle(Command::Resize { session: id.clone(), cols: 120, rows: 40 });
        rig.core.handle(Command::Input { session: id.clone(), data: "日本語".as_bytes().to_vec() });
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
        rig.core.handle(Command::Input { session: id, data: b"x".to_vec() });
        assert_eq!(rig.ops(0, 1), [PtyOp::Write(b"x".to_vec())]);
    }

    #[test]
    fn input_for_an_unknown_session_is_dropped() {
        let mut rig = rig();
        rig.attach_new();
        rig.core.handle(Command::Input { session: "nope".into(), data: b"x".to_vec() });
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

    // --- open tabs and past sessions (BT-003 FR-21..FR-29) --------------------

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
        rig.core.handle(Command::Input { session: c.session(), data: b"x".to_vec() });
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
            // Without past sessions the file has the Node server's keys.
            assert!(!std::fs::read_to_string(p.store()).unwrap().contains("past_sessions"));

            assert!(rig.core.close(&b.session()));
            // On disk at once: the save timer has not fired, nothing shut down.
            p.disk.flush();
            let plan = store::read_store(&p.store()).plan;
            assert_eq!(plan.sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [a.session()]);
            assert_eq!(plan.past.iter().map(|s| (s.id.clone(), s.name.as_str())).collect::<Vec<_>>(), [(b.session(), "shell-2")]);
            assert_eq!(plan.past[0].scrollback, b"PS> echo closed\r\nclosed\r\n");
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
                format!("session=server\tvia=server\tsession persistence: restored 1 session(s) from {}", p.store().display()),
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
        assert!(!std::fs::read_to_string(p.store()).unwrap().contains("past_sessions"));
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
        assert_eq!(stored.past[0].scrollback, history);
        assert!(p
            .audit_lines()
            .contains(&format!("session=shell-1\tvia=server\ttab closed: the shell exited ({id})")));
        // A second exit report (or a late one) changes nothing.
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(rig.core.list_past().sessions.len(), 1);

        // After a restart it is still a past session, not a tab.
        rig.core.shutdown();
        p.disk.flush();
        let rig = p.started();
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

        let rig = p.started();
        assert_eq!(rig.list().into_iter().map(|s| (s.id, s.alive)).collect::<Vec<_>>(), [(id, true)]);
        assert!(rig.core.list_past().sessions.is_empty());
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
        assert!(!rig.core.handle(Command::Shutdown { reply }));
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
        let mut b = rig.attach(AttachTarget::New { name: Some("custom".into()) });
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

    // --- review hardening: counter, ids, worker release, backlog -------------

    #[test]
    fn a_huge_label_number_cannot_exhaust_the_counter() {
        let mut rig = rig();
        // u64::MAX as a client-supplied label: just a name.
        rig.attach(AttachTarget::New { name: Some("shell-18446744073709551615".into()) });
        rig.attach(AttachTarget::New { name: Some("shell-99999999999999999999999999".into()) });
        let c = rig.attach_new();
        let name = rig.list().into_iter().find(|s| s.id == c.session()).unwrap().name;
        assert_eq!(name, "shell-3");
        // A label inside the range is still adopted (restored shell-7 rule).
        rig.attach(AttachTarget::New { name: Some("shell-40".into()) });
        let d = rig.attach_new();
        assert_eq!(rig.list().into_iter().find(|s| s.id == d.session()).unwrap().name, "shell-41");
    }

    #[test]
    fn a_generated_label_is_never_one_in_use() {
        let mut rig = rig();
        // 2^53 + 1 is beyond the adoption range (just a name); 2^53 is
        // adopted, which puts the counter right below the first label.
        rig.attach(AttachTarget::New { name: Some("shell-9007199254740993".into()) });
        rig.attach(AttachTarget::New { name: Some("shell-9007199254740992".into()) });
        let c = rig.attach_new();
        let d = rig.attach_new();
        let name = |rig: &Rig, id: String| rig.list().into_iter().find(|s| s.id == id).unwrap().name;
        assert_eq!(name(&rig, c.session()), "shell-9007199254740994");
        assert_eq!(name(&rig, d.session()), "shell-9007199254740995");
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
        rig.core.handle(Command::Input { session: b.session(), data: b"for-b".to_vec() });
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
        rig.core.handle(Command::Input { session: id.clone(), data: b"x".to_vec() });
        assert!(!rig.core.destroy(&id));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(rig.ops(0, 0), []);
    }

    #[test]
    fn a_client_queue_refuses_what_would_pass_its_limit() {
        let (tx, mut rx) = client_channel_with_limit(10);
        assert!(tx.send(Outbound::Binary(vec![0; 8])));
        // 8 waiting + 8 more > 10: refused, and refused from then on.
        assert!(!tx.send(Outbound::Binary(vec![0; 8])));
        assert!(!tx.send(Outbound::Text("x".into())));
        assert!(!tx.send(Outbound::Close));
        assert_eq!(rx.try_recv(), Some(Outbound::Binary(vec![0; 8])));
        assert_eq!(rx.try_recv(), None);
    }

    #[test]
    fn a_reading_client_is_never_refused_and_one_oversized_message_still_goes() {
        let (tx, mut rx) = client_channel_with_limit(10);
        for _ in 0..100 {
            assert!(tx.send(Outbound::Binary(vec![0; 8])));
            assert!(rx.try_recv().is_some());
        }
        // Nothing waiting: a replay larger than the limit is delivered.
        assert!(tx.send(Outbound::Binary(vec![0; 50])));
        assert_eq!(rx.try_recv(), Some(Outbound::Binary(vec![0; 50])));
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
        assert!(rig.core.attach(AttachTarget::Existing(id), tx).is_some());
        // Live output that arrives before the client has read anything
        // must not get it dropped for the replay it is owed either.
        rig.output(0, b"live");
        assert_eq!(rig.core.sessions[0].clients.len(), 2);
        let got: Vec<Outbound> = std::iter::from_fn(|| rx.try_recv()).collect();
        assert!(matches!(got[0], Outbound::Text(_)));
        assert!(matches!(&got[1], Outbound::Binary(b) if b.len() >= 5000));
        assert_eq!(got[2], Outbound::Binary(b"live".to_vec()));
        // The replay has been taken: its allowance is gone with it, and
        // the plain limit (100 bytes) applies to live output again.
        rig.output(0, &[b'y'; 60]);
        assert_eq!(rig.core.sessions[0].clients.len(), 2, "60 bytes waiting is within the limit");
        rig.output(0, &[b'y'; 60]);
        assert_eq!(rig.core.sessions[0].clients.len(), 1, "120 bytes nobody reads is over it");
    }

    #[test]
    fn the_attach_allowance_lasts_only_while_the_replay_waits() {
        let (tx, mut rx) = client_channel_with_limit(100);
        assert!(tx.send_on_attach(Outbound::Text("hello".into())));
        assert!(tx.send_on_attach(Outbound::Binary(vec![0; 5000])));
        // While the replay waits, live output up to the limit fits on top.
        assert!(tx.send(Outbound::Binary(vec![1; 100])));
        assert!(rx.try_recv().is_some()); // hello
        assert!(rx.try_recv().is_some()); // replay
        // 100 live bytes still wait; the replay's allowance is gone.
        assert!(!tx.send(Outbound::Binary(vec![1; 1])), "over the plain limit");
    }

    #[test]
    fn taking_the_replay_while_live_output_is_queued_never_drops_the_client() {
        // The socket task takes the replay at the very moment the
        // coordinator queues live output. Whichever way the two interleave,
        // 50 live bytes are within a limit of 100: the send must succeed.
        for round in 0..3000 {
            let (tx, mut rx) = client_channel_with_limit(100);
            assert!(tx.send_on_attach(Outbound::Binary(vec![0; 5000])));
            let start = Arc::new(std::sync::Barrier::new(2));
            let taker = {
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    assert!(rx.try_recv().is_some());
                    rx
                })
            };
            start.wait();
            let sent = tx.send(Outbound::Binary(vec![1; 50]));
            let mut rx = taker.join().unwrap();
            assert!(sent, "round {round}: dropped for a replay that was being taken");
            assert_eq!(rx.try_recv(), Some(Outbound::Binary(vec![1; 50])));
            // Both counters are back at zero: the limit is the plain one.
            assert!(tx.send(Outbound::Binary(vec![1; 100])));
            assert!(!tx.send(Outbound::Binary(vec![1; 1])));
        }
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

    #[tokio::test]
    async fn the_socket_task_is_told_about_an_overflow() {
        let (tx, rx) = client_channel_with_limit(4);
        assert!(tx.send(Outbound::Binary(vec![0; 4])));
        assert!(!tx.send(Outbound::Binary(vec![0; 4])));
        // The signal was raised before anybody waited for it; it is kept.
        let signal = rx.overflow_signal();
        tokio::time::timeout(Duration::from_secs(5), signal.raised()).await.expect("overflow signal");
    }

    #[test]
    fn a_stalled_client_is_dropped_without_hurting_the_others() {
        let mut rig = rig_with_cap(1 << 20);
        let mut healthy = rig.attach_new();
        let id = healthy.session();
        healthy.drain();
        // A second client with a tiny limit that never reads.
        let (tx, mut stalled) = client_channel_with_limit(16);
        assert!(rig.core.attach(AttachTarget::Existing(id), tx).is_some());
        for _ in 0..10 {
            rig.output(0, b"0123456789");
            healthy.drain();
        }
        assert_eq!(rig.core.sessions[0].clients.len(), 1, "the stalled client was forgotten");
        // It got its hello and what fit; nothing was queued past the limit.
        let got: usize = std::iter::from_fn(|| stalled.try_recv()).map(|m| m.size()).sum();
        assert!(got < 400, "queued {got} bytes for a client that never read");
        rig.output(0, b"still flowing");
        assert_eq!(healthy.drain(), [Outbound::Binary(b"still flowing".to_vec())]);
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
