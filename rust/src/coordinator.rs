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

use crate::osc7::Osc7Tracker;
use crate::pty::{PtyBackend, PtyEvent, PtyOp, PtyWorker, ShellCommand, SpawnSpec};
use crate::restore::{cap_persist_scrollback, restore_suffix, sanitize_user_name, RestorePlan, StoredSession};
use crate::scrollback::trim_scrollback_in_place;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot, Notify};

/// Appended to the stream when the shell exits.
pub const EXIT_NOTE: &[u8] = b"\r\n\x1b[33m[process exited]\x1b[0m\r\n";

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
    pub client: u64,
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
    Rename { id: String, name: Option<String>, reply: oneshot::Sender<Option<SessionInfo>> },
    ExecuteRestore { plan: RestorePlan, reply: oneshot::Sender<usize> },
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
}

impl Session {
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

/// What a restored session starts from.
struct Restored {
    scrollback: Vec<u8>,
    was_alive: bool,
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

fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, false)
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
    session_counter: u64,
    next_client: u64,
    /// Proposes ids for new sessions (replaceable in tests).
    id_source: Box<dyn FnMut() -> String + Send>,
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
            session_counter: 0,
            next_client: 0,
            id_source: Box::new(random_session_id),
        }
    }

    fn session_mut(&mut self, id: &str) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    fn label_in_use(&self, n: u64) -> bool {
        let label = format!("shell-{n}");
        self.sessions.iter().any(|s| s.name == label)
    }

    /// An id no session has. Ids are how every later command and PTY event
    /// finds its session, so a short random id must not be issued twice.
    fn unused_id(&mut self) -> String {
        loop {
            let id = (self.id_source)();
            if !self.sessions.iter().any(|s| s.id == id) {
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
        if let Some(n) = name.strip_prefix("shell-").filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())) {
            // Unparsable or absurdly large numbers are just a name.
            if let Some(n) = n.parse::<u64>().ok().filter(|n| *n <= MAX_ADOPTED_LABEL_NUMBER) {
                self.session_counter = self.session_counter.max(n);
            }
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
        };
        if let Some(restored) = new.restored.filter(|r| !r.scrollback.is_empty()) {
            // Replay the stored history, then mark where the old shell
            // ended: what follows the marker is the fresh shell's output.
            let mut sb = restored.scrollback;
            let suffix = restore_suffix(&sb);
            sb.extend_from_slice(&suffix);
            session.scrollback = cap_persist_scrollback(sb);
            // A live restored session's marker sits at the end of the
            // replay, where the fresh shell's ConPTY resize repaint would
            // overwrite it; the first attach is told to seal the replay
            // into its scrollback (Issue #53).
            session.restored_pending_seal = session.alive;
            session.restored_replay = true;
        }
        self.sessions.push(session);
        Ok(self.sessions.len() - 1)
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
        Some(Attached { session: session.id.clone(), client: client_id })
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
        session.broadcast(&Outbound::Binary(data));
    }

    fn pty_exited(&mut self, id: &str) {
        let Some(session) = self.session_mut(id) else { return };
        if !session.alive {
            return;
        }
        session.alive = false;
        // The stream has ended: release the worker (and its thread) now
        // instead of holding it until the session is deleted.
        session.pty = None;
        session.scrollback.extend_from_slice(EXIT_NOTE);
        session.broadcast(&Outbound::Binary(EXIT_NOTE.to_vec()));
    }

    /// Remove a session, close its clients and kill its shell.
    fn destroy(&mut self, id: &str) -> bool {
        let Some(index) = self.sessions.iter().position(|s| s.id == id) else { return false };
        let mut session = self.sessions.remove(index);
        // A tab left open on a destroyed session would sit silent forever;
        // closing lets the client's recovery path take over.
        session.broadcast(&Outbound::Close);
        if let Some(pty) = session.pty.take() {
            pty.kill();
        }
        true
    }

    /// Destroy every session. Every shell has been killed when this
    /// returns — the caller exits the process right after. The kill does
    /// not go through the PTY worker's queue, so a worker stuck in a write
    /// to a shell that stopped reading cannot hold it up or prevent it.
    fn shutdown(&mut self) {
        for mut session in self.sessions.drain(..) {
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
        Some(session.info())
    }

    /// The executing half of a restore (BT-003 FR-7): start the shells and
    /// append the markers. Returns how many sessions were recreated.
    fn execute_restore(&mut self, plan: RestorePlan) -> usize {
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
                restored: Some(Restored { scrollback, was_alive: alive }),
            };
            if self.create_session(new).is_ok() {
                restored += 1;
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
            Command::Input { session, data } => {
                if let Some(pty) = self.session_mut(&session).and_then(|s| s.pty.as_ref()) {
                    pty.send(PtyOp::Write(data));
                }
            }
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
            Command::Rename { id, name, reply } => {
                let _ = reply.send(self.rename(&id, name));
            }
            Command::ExecuteRestore { plan, reply } => {
                let _ = reply.send(self.execute_restore(plan));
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
            while let Some(cmd) = rx.recv().await {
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

    pub async fn rename(&self, id: String, name: Option<String>) -> Option<SessionInfo> {
        self.ask(|reply| Command::Rename { id, name, reply }).await.flatten()
    }

    pub async fn execute_restore(&self, plan: RestorePlan) -> usize {
        self.ask(|reply| Command::ExecuteRestore { plan, reply }).await.unwrap_or(0)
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
    use crate::restore::{plan_restore, RESTORE_BOUNDARY};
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
        let (tx, rx) = mpsc::unbounded_channel();
        let backend = Arc::new(FakeBackend::default());
        let cfg = CoreConfig {
            shell: ShellCommand { program: "shell.exe".into(), args: vec!["-NoLogo".into()] },
            scrollback_cap: cap,
            machine: "test-machine".into(),
            home: PathBuf::from("/home/test"),
        };
        Rig { core: Core::new(cfg, backend.clone(), tx), rx, backend }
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
        let plan = RestorePlan { sessions: vec![stored("abc12345", "shell-7", b"old output\r\n", true)] };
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
        rig.core.execute_restore(RestorePlan { sessions: vec![stored("s1", "shell-1", b"PS> half", true)] });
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
        rig.core.execute_restore(RestorePlan { sessions: vec![stored("s1", "shell-1", b"bye\r\n", false)] });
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
        rig.core.execute_restore(RestorePlan { sessions: vec![stored("s1", "shell-1", b"", true)] });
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

    #[test]
    fn a_restored_session_whose_cwd_vanished_retries_in_home() {
        let mut rig = rig();
        rig.backend.bad_cwds.lock().unwrap().push(PathBuf::from("/gone"));
        let mut s = stored("s1", "shell-1", b"x\r\n", true);
        s.cwd = Some("/gone".into());
        assert_eq!(rig.core.execute_restore(RestorePlan { sessions: vec![s] }), 1);
        let list = rig.list();
        assert!(list[0].alive);
        assert_eq!(list[0].cwd, "/home/test");
    }

    #[test]
    fn a_restored_session_that_cannot_spawn_at_all_restores_as_exited() {
        let mut rig = rig();
        *rig.backend.fail_all.lock().unwrap() = true;
        assert_eq!(rig.core.execute_restore(RestorePlan { sessions: vec![stored("s1", "shell-1", b"x\r\n", true)] }), 1);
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
    fn an_exit_appends_the_note_and_keeps_the_session_listed() {
        let mut rig = rig();
        let mut c = rig.attach_new();
        let id = c.session();
        c.drain();
        rig.output(0, b"tail");
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(c.drain(), [Outbound::Binary(b"tail".to_vec()), Outbound::Binary(EXIT_NOTE.to_vec())]);
        assert!(!rig.list()[0].alive);
        // A reattach shows the exited session with the note in its replay.
        let mut again = rig.attach_to(&id);
        let msgs = again.drain();
        assert_eq!(text_json(&msgs[0])["alive"], false);
        let mut expected = b"tail".to_vec();
        expected.extend(EXIT_NOTE);
        assert_eq!(msgs[1], Outbound::Binary(expected));
        // A second exit report changes nothing.
        rig.emit(0, PtyEvent::Exited);
        assert_eq!(again.drain(), []);
    }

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
        assert_eq!(a.drain(), [Outbound::Close]);
        assert_eq!(b.drain(), [Outbound::Close]);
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
        assert!(rig.core.sessions[0].pty.is_none());
        // Input for the exited session goes nowhere, and deleting it needs
        // no kill.
        rig.core.handle(Command::Input { session: id.clone(), data: b"x".to_vec() });
        assert!(rig.core.destroy(&id));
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
