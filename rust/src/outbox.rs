//! One client's outgoing queue: what the coordinator has for a WebSocket
//! client and the socket task has not taken yet.
//!
//! Nothing a client is owed is thrown away because the client is slow
//! (owner's decision of 2026-12-05: output must not be lost). A client that
//! reads gets its messages from memory. For one that stops reading, at most
//! [`MAX_CLIENT_BACKLOG_BYTES`] wait in memory; what comes after that is
//! appended to a file of its own ([`BacklogDir`]) and read back, in order,
//! once the client reads again. The server's memory stays bounded, the
//! client stays connected, and it misses nothing.
//!
//! The one case in which a client is still given up on: its file cannot be
//! written or read (a full disk, a directory that cannot be created). Then
//! the choice is between an unbounded queue in memory — which puts every
//! session at risk — and this one connection; the connection goes, with a
//! line on the console, and a new attach is served the replay.
//!
//! Sending never blocks on the client: it is a push to a queue or one
//! append to a file.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::Notify;

/// One WebSocket message for a client, or the instruction to close it.
#[derive(Debug, Clone, PartialEq)]
pub enum Outbound {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

impl Outbound {
    pub(crate) fn size(&self) -> usize {
        match self {
            Outbound::Text(t) => t.len(),
            Outbound::Binary(b) => b.len(),
            Outbound::Close => 0,
        }
    }
}

/// How many bytes may wait IN MEMORY for one client. A client that stops
/// reading would otherwise make the server hold the session's whole output
/// for it in memory, without bound; past this, its output waits on disk.
/// Far above any replay (the scrollback cap is 256 KiB by default), so a
/// healthy client never gets near it.
pub const MAX_CLIENT_BACKLOG_BYTES: usize = 16 * 1024 * 1024;

/// The file name ending of a backlog file.
const BACKLOG_SUFFIX: &str = ".backlog";
/// The file a server keeps locked in its own directory while it lives.
const OWNER_LOCK: &str = "owner.lock";
/// A backlog file is cut into pieces of about this size, so that what a
/// client has read can be given back to the disk piece by piece while it
/// is still behind.
const SEGMENT_BYTES: u64 = 8 * 1024 * 1024;
/// At most this many messages wait in memory, whatever their size (a
/// message may be empty).
const MAX_QUEUED_MESSAGES: usize = 1 << 16;

/// Where the backlog files live: `backlog/` in the config directory.
///
/// Each server process has a directory of its own in there,
/// `<pid>-<random>/`, made with the first file it needs, and keeps the file
/// `owner.lock` in it locked for as long as it lives. That lock is what
/// says whose the files are: a directory whose lock can be taken belongs
/// to a process that is gone (a crash, a kill) and is removed at the next
/// start ([`BacklogDir::remove_orphans`]); a directory whose lock is held
/// belongs to a running server — one started with another config file in
/// the same directory — and is left alone. Nothing else in `backlog/` is
/// ever touched.
#[derive(Debug, Clone)]
pub struct BacklogDir(Arc<DirInner>);

#[derive(Debug)]
struct DirInner {
    root: PathBuf,
    segment_bytes: u64,
    next: AtomicU64,
    own: Mutex<Option<Own>>,
}

/// This process's directory, and the handle that holds its lock.
#[derive(Debug)]
struct Own {
    dir: PathBuf,
    _lock: File,
}

/// `<pid>-<8 hex digits>`: the name of a server's own directory.
fn is_owned_dir_name(name: &str) -> bool {
    match name.split_once('-') {
        Some((pid, tag)) => {
            !pid.is_empty()
                && pid.bytes().all(|b| b.is_ascii_digit())
                && tag.len() == 8
                && tag.bytes().all(|b| b.is_ascii_hexdigit())
        }
        None => false,
    }
}

impl BacklogDir {
    pub fn new(root: PathBuf) -> Self {
        Self::with_segment_bytes(root, SEGMENT_BYTES)
    }

    /// As [`BacklogDir::new`], with the size at which a backlog file is cut.
    pub fn with_segment_bytes(root: PathBuf, segment_bytes: u64) -> Self {
        BacklogDir(Arc::new(DirInner { root, segment_bytes, next: AtomicU64::new(1), own: Mutex::new(None) }))
    }

    /// `backlog/` in the config directory `dir`.
    pub fn in_config_dir(dir: &Path) -> Self {
        Self::new(dir.join("backlog"))
    }

    /// A directory of this process's own under the system's temporary
    /// directory (tests; a server is given its config directory).
    pub fn temporary() -> Self {
        static SHARED: OnceLock<BacklogDir> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                Self::new(std::env::temp_dir().join(format!("browser-terminal-backlog-{}", std::process::id())))
            })
            .clone()
    }

    pub fn path(&self) -> &Path {
        &self.0.root
    }

    /// Remove what servers that are gone left behind: every directory in
    /// here that has a server's name and an `owner.lock` nobody holds.
    /// `backlog/` itself goes too when that leaves it empty. For the start
    /// of the server, after the bind. A directory that is not there is
    /// fine.
    pub fn remove_orphans(&self) {
        let Ok(entries) = std::fs::read_dir(&self.0.root) else { return };
        for entry in entries.flatten() {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if !is_dir || !is_owned_dir_name(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let dir = entry.path();
            // Without the lock file it is not a server's directory.
            let Ok(lock) = OpenOptions::new().read(true).write(true).open(dir.join(OWNER_LOCK)) else { continue };
            if lock.try_lock().is_err() {
                continue; // its server is running
            }
            // Ours to remove: nobody else can take the lock meanwhile.
            remove_owned_dir(&dir, lock);
        }
        let _ = std::fs::remove_dir(&self.0.root); // only when empty
    }

    /// Remove this process's own directory. For the end of the server: its
    /// connections end with it.
    pub fn remove_own(&self) {
        if let Some(own) = self.0.own.lock().unwrap().take() {
            remove_owned_dir(&own.dir, own._lock);
        }
        let _ = std::fs::remove_dir(&self.0.root); // only when empty
    }

    /// This process's directory, made (and locked) at the first call.
    fn own_dir(&self) -> std::io::Result<PathBuf> {
        let mut own = self.0.own.lock().unwrap();
        if let Some(own) = own.as_ref() {
            return Ok(own.dir.clone());
        }
        std::fs::create_dir_all(&self.0.root)?;
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let dir = self.0.root.join(format!("{}-{}", std::process::id(), &tag[..8]));
        #[allow(unused_mut)] // set on Unix only
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            // Terminal output: for the owner's eyes only.
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
        let lock = owner_only(OpenOptions::new().read(true).write(true).create_new(true)).open(dir.join(OWNER_LOCK))?;
        lock.try_lock().map_err(|e| std::io::Error::other(format!("{OWNER_LOCK}: {e}")))?;
        *own = Some(Own { dir: dir.clone(), _lock: lock });
        Ok(dir)
    }

    /// A new, empty backlog file for client `client`, its piece `piece`.
    fn create(&self, client: u64, piece: u64) -> std::io::Result<(File, PathBuf)> {
        let path = self.own_dir()?.join(format!("{client}-{piece}{BACKLOG_SUFFIX}"));
        let file = owner_only(OpenOptions::new().read(true).write(true).create_new(true)).open(&path)?;
        Ok((file, path))
    }

    fn next_client(&self) -> u64 {
        self.0.next.fetch_add(1, Ordering::Relaxed)
    }
}

/// On Unix, a file only its owner can read. (On Windows the file gets the
/// directory's access control list, as `sessions.json` — which holds the
/// same terminal output — does.)
fn owner_only(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Remove a server's directory: its backlog files, its lock file, itself.
/// Only those: anything else found in there stays, and so does the
/// directory then.
fn remove_owned_dir(dir: &Path, lock: File) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
            if is_file && entry.file_name().to_string_lossy().ends_with(BACKLOG_SUFFIX) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    drop(lock);
    let _ = std::fs::remove_file(dir.join(OWNER_LOCK));
    let _ = std::fs::remove_dir(dir); // only when empty
}

/// A queued message, and whether it is one of those sent on attach.
type Queued = (Outbound, bool);

/// One piece of a client's backlog: records appended at `write_at`, taken
/// from `read_at`.
struct Segment {
    file: File,
    path: PathBuf,
    read_at: u64,
    write_at: u64,
}

impl Drop for Segment {
    fn drop(&mut self) {
        // The file is open with delete sharing (std's default on Windows):
        // it goes when the handle closes right after this.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// What waits on disk for one client: pieces of about `segment_bytes`,
/// written at the back, read at the front. A piece that has been read to
/// its end is deleted (the last one is cut back to nothing instead), so
/// the disk holds what is still owed plus at most one piece — also for a
/// client that reads but never quite catches up.
struct Spill {
    dir: BacklogDir,
    client: u64,
    next_piece: u64,
    segments: VecDeque<Segment>,
}

const TAG_TEXT: u8 = 0;
const TAG_BINARY: u8 = 1;
const TAG_CLOSE: u8 = 2;
/// A record: one tag byte, the payload's length (u64, little endian), the payload.
const HEADER: usize = 9;

impl Spill {
    fn new(dir: &BacklogDir) -> Self {
        Spill { dir: dir.clone(), client: dir.next_client(), next_piece: 1, segments: VecDeque::new() }
    }

    fn unread(&self) -> u64 {
        self.segments.iter().map(|s| s.write_at - s.read_at).sum()
    }

    fn append(&mut self, msg: &Outbound) -> std::io::Result<()> {
        let (tag, payload): (u8, &[u8]) = match msg {
            Outbound::Text(t) => (TAG_TEXT, t.as_bytes()),
            Outbound::Binary(b) => (TAG_BINARY, b),
            Outbound::Close => (TAG_CLOSE, &[]),
        };
        let mut record = Vec::with_capacity(HEADER + payload.len());
        record.push(tag);
        record.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        record.extend_from_slice(payload);
        if self.segments.back().is_none_or(|s| s.write_at >= self.dir.0.segment_bytes) {
            let (file, path) = self.dir.create(self.client, self.next_piece)?;
            self.next_piece += 1;
            self.segments.push_back(Segment { file, path, read_at: 0, write_at: 0 });
        }
        let segment = self.segments.back_mut().expect("just made");
        segment.file.seek(SeekFrom::Start(segment.write_at))?;
        if let Err(e) = segment.file.write_all(&record) {
            // A piece of a record must not stay behind the last whole one.
            let _ = segment.file.set_len(segment.write_at);
            return Err(e);
        }
        segment.write_at += record.len() as u64;
        Ok(())
    }

    /// The oldest record. Call only while something is unread.
    fn take(&mut self) -> std::io::Result<Outbound> {
        let broken = |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_string());
        let more = self.segments.len() > 1;
        let segment = self.segments.front_mut().ok_or_else(|| broken("no backlog file"))?;
        segment.file.seek(SeekFrom::Start(segment.read_at))?;
        let mut header = [0_u8; HEADER];
        segment.file.read_exact(&mut header)?;
        let len = u64::from_le_bytes(header[1..].try_into().expect("8 bytes"));
        if len > (segment.write_at - segment.read_at).saturating_sub(HEADER as u64) {
            return Err(broken("a backlog record is longer than what was written"));
        }
        let mut payload = vec![0_u8; len as usize];
        segment.file.read_exact(&mut payload)?;
        let msg = match header[0] {
            TAG_TEXT => Outbound::Text(String::from_utf8(payload).map_err(|_| broken("a backlog text record is not UTF-8"))?),
            TAG_BINARY => Outbound::Binary(payload),
            TAG_CLOSE => Outbound::Close,
            _ => return Err(broken("an unknown backlog record")),
        };
        segment.read_at += HEADER as u64 + len;
        if segment.read_at == segment.write_at {
            if more {
                // Read to its end, and writing has moved on: delete it.
                self.segments.pop_front();
            } else {
                // Everything has been taken: the file holds nothing owed.
                segment.file.set_len(0)?;
                segment.read_at = 0;
                segment.write_at = 0;
            }
        }
        Ok(msg)
    }
}

struct State {
    /// What waits in memory, oldest first.
    queue: VecDeque<Queued>,
    /// Bytes of live output and notices in `queue`: what the limit is
    /// about.
    live: usize,
    /// Bytes in `queue` of what the client was sent on attach (hello,
    /// replay). They are owed to the client whatever their size and do
    /// not count against the limit: a replay may be larger than the
    /// limit, and live output arriving before the client has read it is
    /// still within the limit.
    on_attach: usize,
    /// What waits on disk, behind everything in `queue`.
    spill: Option<Spill>,
    /// The file could not be written or read: the client is given up on.
    failed: bool,
    /// How many `ClientTx` there are.
    senders: usize,
    /// The `ClientRx` was dropped.
    receiver_gone: bool,
}

struct Shared {
    /// One lock for the queue, the file and the counters: the sender's
    /// decision (memory or disk) and the receiver's taking always see the
    /// same state, however the two tasks interleave — which is what keeps
    /// the order.
    state: Mutex<State>,
    /// Something to take, or the last sender gone.
    wake: Notify,
    /// The client was given up on (see [`OverflowSignal`]).
    failure: Notify,
    /// `Close` was queued (see [`ClosingSignal`]).
    closing: Notify,
    limit: usize,
    dir: BacklogDir,
}

/// The coordinator's end of one client's queue.
pub struct ClientTx {
    shared: Arc<Shared>,
}

/// The socket task's end.
pub struct ClientRx {
    shared: Arc<Shared>,
}

/// A queue for a test or a tool: the usual limit, files under the system's
/// temporary directory.
pub fn client_channel() -> (ClientTx, ClientRx) {
    client_channel_in(&BacklogDir::temporary(), MAX_CLIENT_BACKLOG_BYTES)
}

pub fn client_channel_with_limit(limit: usize) -> (ClientTx, ClientRx) {
    client_channel_in(&BacklogDir::temporary(), limit)
}

/// A queue that holds about `limit` bytes of live output in memory and keeps
/// the rest in files in `dir`.
///
/// `limit` is not a hard budget. What a client is sent on attach is held in
/// memory on top of it, whatever its size; and one live message larger than
/// `limit` is held in memory when nothing else waits (it has to be in memory
/// to be sent at all). At most 65 536 messages wait in memory, however
/// small.
pub fn client_channel_in(dir: &BacklogDir, limit: usize) -> (ClientTx, ClientRx) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            queue: VecDeque::new(),
            live: 0,
            on_attach: 0,
            spill: None,
            failed: false,
            senders: 1,
            receiver_gone: false,
        }),
        wake: Notify::new(),
        failure: Notify::new(),
        closing: Notify::new(),
        limit,
        dir: dir.clone(),
    });
    (ClientTx { shared: shared.clone() }, ClientRx { shared })
}

impl Clone for ClientTx {
    fn clone(&self) -> Self {
        self.shared.state.lock().unwrap().senders += 1;
        ClientTx { shared: self.shared.clone() }
    }
}

impl Drop for ClientTx {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap();
        state.senders -= 1;
        if state.senders == 0 {
            drop(state);
            self.shared.wake.notify_one();
        }
    }
}

impl ClientTx {
    /// Queue a message. `false` means the client is gone, or was given up
    /// on because its backlog file failed, and should be forgotten.
    pub fn send(&self, msg: Outbound) -> bool {
        self.queue(msg, false)
    }

    /// Queue one of the messages a client is owed on attach (hello, the
    /// replay, `replay_end`): always in memory. The session's scrollback
    /// bounds what this can add.
    pub(crate) fn send_on_attach(&self, msg: Outbound) -> bool {
        self.queue(msg, true)
    }

    /// How many bytes wait on disk for this client.
    pub fn on_disk(&self) -> u64 {
        self.shared.state.lock().unwrap().spill.as_ref().map_or(0, Spill::unread)
    }

    fn queue(&self, msg: Outbound, on_attach: bool) -> bool {
        let closing = msg == Outbound::Close;
        {
            let mut state = self.shared.state.lock().unwrap();
            if state.failed || state.receiver_gone {
                return false;
            }
            let size = msg.size();
            let spilling = state.spill.as_ref().is_some_and(|s| s.unread() > 0);
            // A single message larger than the limit still goes to a
            // client that has nothing waiting.
            let waiting = !state.queue.is_empty();
            let over = waiting
                && (state.live.saturating_add(size) > self.shared.limit || state.queue.len() >= MAX_QUEUED_MESSAGES);
            if on_attach && !spilling {
                state.on_attach += size;
                state.queue.push_back((msg, true));
            } else if spilling || over {
                // Behind what is on disk already, whatever room memory
                // has: the order is the order of sending.
                if let Err(e) = self.to_disk(&mut state, &msg) {
                    eprintln!(
                        "a client's waiting output could not be kept on disk in {} ({e}): closing its connection",
                        self.shared.dir.path().display()
                    );
                    state.failed = true;
                    drop(state);
                    self.shared.failure.notify_one();
                    return false;
                }
            } else {
                state.live += size;
                state.queue.push_back((msg, false));
            }
        }
        self.shared.wake.notify_one();
        // `Close` is also announced outside the queue: a socket task
        // stuck in a send to a peer that stopped reading never gets to
        // take it from the queue.
        if closing {
            self.shared.closing.notify_one();
        }
        true
    }

    fn to_disk(&self, state: &mut State, msg: &Outbound) -> std::io::Result<()> {
        state.spill.get_or_insert_with(|| Spill::new(&self.shared.dir)).append(msg)
    }
}

enum Taken {
    Message(Outbound),
    /// Nothing waits; something may come.
    Nothing,
    /// Nothing waits and nothing will come.
    Ended,
}

impl ClientRx {
    fn take(&mut self) -> Taken {
        let mut state = self.shared.state.lock().unwrap();
        if state.failed {
            return Taken::Ended;
        }
        if let Some((msg, on_attach)) = state.queue.pop_front() {
            if on_attach {
                state.on_attach -= msg.size();
            } else {
                state.live -= msg.size();
            }
            return Taken::Message(msg);
        }
        if let Some(spill) = state.spill.as_mut().filter(|s| s.unread() > 0) {
            return match spill.take() {
                Ok(msg) => Taken::Message(msg),
                Err(e) => {
                    eprintln!(
                        "a client's waiting output could not be read back from {} ({e}): closing its connection",
                        self.shared.dir.path().display()
                    );
                    state.failed = true;
                    drop(state);
                    self.shared.failure.notify_one();
                    Taken::Ended
                }
            };
        }
        if state.senders == 0 {
            Taken::Ended
        } else {
            Taken::Nothing
        }
    }

    /// The next message, in the order of sending. `None`: every sender is
    /// gone and everything was taken, or the client was given up on.
    pub async fn recv(&mut self) -> Option<Outbound> {
        loop {
            match self.take() {
                Taken::Message(msg) => return Some(msg),
                Taken::Ended => return None,
                // A send between the look above and this wait leaves its
                // wake-up behind (`notify_one` keeps one): nothing is missed.
                Taken::Nothing => self.shared.wake.notified().await,
            }
        }
    }

    pub fn try_recv(&mut self) -> Option<Outbound> {
        match self.take() {
            Taken::Message(msg) => Some(msg),
            Taken::Nothing | Taken::Ended => None,
        }
    }

    /// A handle on this client's failure signal, usable while the queue
    /// itself is being read.
    pub fn overflow_signal(&self) -> OverflowSignal {
        OverflowSignal(self.shared.clone())
    }

    /// How many bytes wait for this client, in memory and on disk.
    pub fn waiting_bytes(&self) -> u64 {
        let state = self.shared.state.lock().unwrap();
        (state.live + state.on_attach) as u64 + state.spill.as_ref().map_or(0, Spill::unread)
    }

    /// A handle on this client's closing signal, usable while the queue
    /// itself is being read.
    pub fn closing_signal(&self) -> ClosingSignal {
        ClosingSignal(self.shared.clone())
    }
}

impl Drop for ClientRx {
    fn drop(&mut self) {
        // Nobody will take what waits: let go of it now, the file too —
        // not when the coordinator next tries to send.
        let mut state = self.shared.state.lock().unwrap();
        state.receiver_gone = true;
        state.queue.clear();
        state.live = 0;
        state.on_attach = 0;
        state.spill = None;
    }
}

/// Tells the socket task that the coordinator has queued `Close` for its
/// client (the session was deleted, the server is shutting down, the
/// attach was refused). What is queued before the `Close` is still to be
/// delivered, in order — but the task must not wait for a peer that does
/// not read: it gets a deadline from this moment on.
#[derive(Clone)]
pub struct ClosingSignal(Arc<Shared>);

impl ClosingSignal {
    /// Resolves once `Close` has been queued. The signal is kept until
    /// seen, and is raised once per `Close`.
    pub async fn raised(&self) {
        self.0.closing.notified().await
    }
}

/// Tells the socket task that its client was given up on: what waits for
/// it could not be kept (its backlog file failed).
#[derive(Clone)]
pub struct OverflowSignal(Arc<Shared>);

impl OverflowSignal {
    /// Resolves once the client has been given up on. Safe to wait on
    /// repeatedly (the signal is kept until seen).
    pub async fn raised(&self) {
        self.0.failure.notified().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A backlog directory of this test's own, removed afterwards.
    struct Dir(BacklogDir);

    impl Dir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("bt-outbox-test-{}", uuid::Uuid::new_v4()));
            Dir(BacklogDir::new(path.join("backlog")))
        }
        /// The backlog files, in every server's directory.
        fn files(&self) -> Vec<PathBuf> {
            let list = |dir: &Path| -> Vec<PathBuf> {
                std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default()
            };
            let mut files: Vec<PathBuf> = list(self.0.path())
                .iter()
                .filter(|p| p.is_dir())
                .flat_map(|p| list(p))
                .filter(|p| p.to_string_lossy().ends_with(BACKLOG_SUFFIX))
                .collect();
            files.sort();
            files
        }
        fn bytes(&self) -> u64 {
            self.files().iter().map(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)).sum()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.path().parent().unwrap());
        }
    }

    fn bin(n: u8, len: usize) -> Outbound {
        Outbound::Binary(vec![n; len])
    }

    fn drain(rx: &mut ClientRx) -> Vec<Outbound> {
        std::iter::from_fn(|| rx.try_recv()).collect()
    }

    #[test]
    fn what_passes_the_limit_waits_on_disk_and_comes_back_in_order() {
        let dir = Dir::new();
        let (tx, mut rx) = client_channel_in(&dir.0, 10);
        assert!(tx.send(bin(1, 8)));
        assert!(dir.files().is_empty(), "within the limit: memory only, no file, no directory");
        assert!(!dir.0.path().exists());
        // 8 waiting + 8 more > 10: kept, on disk — not refused.
        assert!(tx.send(bin(2, 8)));
        assert!(tx.send(Outbound::Text("{\"type\":\"exit\"}".into())));
        assert!(tx.send(bin(3, 0)));
        assert!(tx.send(Outbound::Text("日本語 ✓".into())));
        assert!(tx.send(Outbound::Close));
        assert_eq!(dir.files().len(), 1);
        assert!(tx.on_disk() > 0);
        assert_eq!(tx.on_disk(), dir.bytes());
        assert_eq!(
            drain(&mut rx),
            [
                bin(1, 8),
                bin(2, 8),
                Outbound::Text("{\"type\":\"exit\"}".into()),
                bin(3, 0),
                Outbound::Text("日本語 ✓".into()),
                Outbound::Close,
            ]
        );
        // Everything was taken: nothing is kept on disk for it any more.
        assert_eq!(tx.on_disk(), 0);
        assert_eq!(dir.bytes(), 0);
    }

    #[test]
    fn while_something_waits_on_disk_later_messages_go_behind_it() {
        let dir = Dir::new();
        let (tx, mut rx) = client_channel_in(&dir.0, 10);
        assert!(tx.send(bin(1, 8)));
        assert!(tx.send(bin(2, 8))); // disk
        // Memory is empty again, but 2 still waits on disk: 3 must not
        // overtake it.
        assert_eq!(rx.try_recv(), Some(bin(1, 8)));
        assert!(tx.send(bin(3, 1)));
        assert!(tx.send_on_attach(bin(4, 1)), "nor may a message owed on attach");
        assert_eq!(drain(&mut rx), [bin(2, 8), bin(3, 1), bin(4, 1)]);
        // Caught up: memory again, the file stays empty.
        assert!(tx.send(bin(5, 4)));
        assert_eq!(tx.on_disk(), 0);
        assert_eq!(drain(&mut rx), [bin(5, 4)]);
    }

    #[test]
    fn a_reading_client_never_touches_the_disk_and_one_oversized_message_still_goes() {
        let dir = Dir::new();
        let (tx, mut rx) = client_channel_in(&dir.0, 10);
        for _ in 0..100 {
            assert!(tx.send(bin(0, 8)));
            assert!(rx.try_recv().is_some());
        }
        // Nothing waiting: a message larger than the limit is held in memory.
        assert!(tx.send(bin(0, 50)));
        assert_eq!(rx.try_recv(), Some(bin(0, 50)));
        assert!(!dir.0.path().exists());
    }

    #[test]
    fn what_is_owed_on_attach_does_not_count_against_the_limit() {
        let dir = Dir::new();
        let (tx, mut rx) = client_channel_in(&dir.0, 100);
        assert!(tx.send_on_attach(Outbound::Text("hello".into())));
        assert!(tx.send_on_attach(bin(0, 5000)));
        // While the replay waits, live output up to the limit fits on top.
        assert!(tx.send(bin(1, 100)));
        assert!(!dir.0.path().exists());
        assert!(rx.try_recv().is_some()); // hello
        assert!(rx.try_recv().is_some()); // replay
        // 100 live bytes still wait; the replay's allowance is gone.
        assert!(tx.send(bin(2, 1)));
        assert!(tx.on_disk() > 0, "over the plain limit: on disk");
        assert_eq!(drain(&mut rx), [bin(1, 100), bin(2, 1)]);
    }

    #[test]
    fn taking_the_replay_while_live_output_is_queued_keeps_the_order_and_the_counters() {
        // The socket task takes the replay at the very moment the
        // coordinator queues live output, whichever way the two interleave.
        let dir = Dir::new();
        for round in 0..2000 {
            let (tx, mut rx) = client_channel_in(&dir.0, 100);
            assert!(tx.send_on_attach(bin(0, 5000)));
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
            assert!(tx.send(bin(1, 50)));
            let mut rx = taker.join().unwrap();
            assert_eq!(tx.on_disk(), 0, "round {round}: 50 live bytes are within a limit of 100");
            assert_eq!(rx.try_recv(), Some(bin(1, 50)));
            // Both counters are back at zero: the limit is the plain one.
            assert!(tx.send(bin(1, 100)));
            assert_eq!(tx.on_disk(), 0);
            assert!(tx.send(bin(1, 1)));
            assert!(tx.on_disk() > 0);
        }
    }

    #[test]
    fn a_long_run_of_sends_and_takes_loses_and_reorders_nothing() {
        let dir = Dir::new();
        let (tx, mut rx) = client_channel_in(&dir.0, 4096);
        let mut sent = Vec::new();
        let mut got = Vec::new();
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut high = 0;
        for i in 0..6000_u32 {
            let len = (next() % 700) as usize;
            let msg = if next() % 9 == 0 {
                Outbound::Text(format!("{{\"n\":{i},\"pad\":\"{}\"}}", "é".repeat(len / 2)))
            } else {
                let mut bytes = i.to_le_bytes().to_vec();
                bytes.resize(4 + len, (i % 251) as u8);
                Outbound::Binary(bytes)
            };
            assert!(tx.send(msg.clone()));
            sent.push(msg);
            high = high.max(tx.on_disk());
            // The reader comes and goes: sometimes it reads a few, rarely
            // it catches up, mostly it does nothing.
            match next() % 40 {
                0 => got.extend(drain(&mut rx)),
                1..=12 => got.extend((0..next() % 4).filter_map(|_| rx.try_recv())),
                _ => {}
            }
        }
        got.extend(drain(&mut rx));
        assert!(high > 20_000, "the run never built up a backlog on disk ({high} bytes)");
        assert_eq!(got.len(), sent.len());
        assert!(got == sent, "what was taken is not what was sent, in order");
        assert_eq!(dir.bytes(), 0);
    }

    #[test]
    fn a_directory_that_cannot_be_made_gives_the_client_up_and_says_so() {
        let dir = Dir::new();
        // A file where the directory should be.
        std::fs::create_dir_all(dir.0.path().parent().unwrap()).unwrap();
        std::fs::write(dir.0.path(), b"in the way").unwrap();
        let (tx, mut rx) = client_channel_in(&dir.0, 10);
        assert!(tx.send(bin(1, 8)), "memory needs no directory");
        assert!(!tx.send(bin(2, 8)), "nowhere to keep it");
        // Given up on: everything later is refused, nothing more is handed out.
        assert!(!tx.send(Outbound::Text("x".into())));
        assert!(!tx.send(Outbound::Close));
        assert!(!tx.send_on_attach(bin(3, 1)));
        assert_eq!(rx.try_recv(), None);
        assert_eq!(std::fs::read(dir.0.path()).unwrap(), b"in the way", "what was in the way is untouched");
    }

    #[tokio::test]
    async fn the_socket_task_is_told_when_its_client_is_given_up_on() {
        let dir = Dir::new();
        std::fs::create_dir_all(dir.0.path().parent().unwrap()).unwrap();
        std::fs::write(dir.0.path(), b"").unwrap();
        let (tx, mut rx) = client_channel_in(&dir.0, 4);
        assert!(tx.send(bin(0, 4)));
        assert!(!tx.send(bin(0, 4)));
        // The signal was raised before anybody waited for it; it is kept.
        let signal = rx.overflow_signal();
        tokio::time::timeout(Duration::from_secs(5), signal.raised()).await.expect("failure signal");
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("recv ends"), None);
    }

    #[tokio::test]
    async fn a_file_damaged_behind_the_servers_back_gives_the_client_up_instead_of_sending_garbage() {
        for damage in ["cut", "tag", "length"] {
            let dir = Dir::new();
            let (tx, mut rx) = client_channel_in(&dir.0, 10);
            assert!(tx.send(bin(1, 8)));
            assert!(tx.send(bin(2, 8)));
            assert!(tx.send(bin(3, 8)));
            let file = dir.files().pop().unwrap();
            match damage {
                "cut" => OpenOptions::new().write(true).open(&file).unwrap().set_len(5).unwrap(),
                "tag" => {
                    let mut bytes = std::fs::read(&file).unwrap();
                    bytes[0] = 77;
                    std::fs::write(&file, bytes).unwrap();
                }
                _ => {
                    let mut bytes = std::fs::read(&file).unwrap();
                    bytes[1..9].copy_from_slice(&u64::MAX.to_le_bytes());
                    std::fs::write(&file, bytes).unwrap();
                }
            }
            assert_eq!(rx.recv().await, Some(bin(1, 8)), "{damage}: what was in memory is whole");
            assert_eq!(rx.recv().await, None, "{damage}");
            assert!(!tx.send(bin(4, 1)), "{damage}: the client is given up on");
            let signal = rx.overflow_signal();
            tokio::time::timeout(Duration::from_secs(5), signal.raised()).await.expect("failure signal");
        }
    }

    #[test]
    fn a_client_that_goes_away_takes_its_file_with_it() {
        let dir = Dir::new();
        let (tx, rx) = client_channel_in(&dir.0, 10);
        assert!(tx.send(bin(1, 8)));
        assert!(tx.send(bin(2, 8)));
        assert_eq!(dir.files().len(), 1);
        drop(rx);
        assert!(dir.files().is_empty(), "the file went with the receiver");
        assert!(!tx.send(bin(3, 1)), "the client is gone");
        assert!(!tx.send_on_attach(bin(3, 1)));
        assert_eq!(tx.on_disk(), 0);
        // The other way round: the senders go first, the receiver still
        // gets everything, then the end.
        let (tx, mut rx) = client_channel_in(&dir.0, 10);
        let second = tx.clone();
        assert!(tx.send(bin(1, 8)));
        assert!(second.send(bin(2, 8)));
        drop(tx);
        assert_eq!(rx.try_recv(), Some(bin(1, 8)));
        drop(second);
        assert_eq!(rx.try_recv(), Some(bin(2, 8)));
        assert_eq!(rx.try_recv(), None);
        drop(rx);
        assert!(dir.files().is_empty());
    }

    #[tokio::test]
    async fn recv_waits_for_a_message_and_ends_when_the_last_sender_is_gone() {
        let dir = Dir::new();
        let (tx, mut rx) = client_channel_in(&dir.0, 10);
        assert!(tokio::time::timeout(Duration::from_millis(50), rx.recv()).await.is_err(), "nothing yet");
        let second = tx.clone();
        let sender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert!(tx.send(bin(1, 8)));
            assert!(tx.send(bin(2, 8))); // disk
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(tx);
        });
        assert_eq!(rx.recv().await, Some(bin(1, 8)));
        assert_eq!(rx.recv().await, Some(bin(2, 8)));
        sender.await.unwrap();
        // One sender is left: still waiting.
        assert!(tokio::time::timeout(Duration::from_millis(50), rx.recv()).await.is_err());
        drop(second);
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("ended"), None);
    }

    #[tokio::test]
    async fn a_queued_close_is_announced_outside_the_queue_also_when_it_went_to_disk() {
        let dir = Dir::new();
        let (tx, mut rx) = client_channel_in(&dir.0, 10);
        let closing = rx.closing_signal();
        assert!(tx.send(bin(1, 8)));
        assert!(tx.send(bin(2, 8)));
        assert!(tokio::time::timeout(Duration::from_millis(50), closing.raised()).await.is_err());
        assert!(tx.send(Outbound::Close));
        tokio::time::timeout(Duration::from_secs(5), closing.raised()).await.expect("closing signal");
        assert_eq!(drain(&mut rx), [bin(1, 8), bin(2, 8), Outbound::Close]);
    }

    /// What a server that was killed leaves behind: its directory, the
    /// lock file nobody holds any more, backlog files.
    fn leftover(root: &Path, name: &str, files: &[&str]) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        for file in files {
            std::fs::write(dir.join(file), b"old").unwrap();
        }
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn what_a_dead_server_left_is_removed_and_nothing_else() {
        let dir = Dir::new();
        dir.0.remove_orphans(); // no directory: nothing to do, no error
        assert!(!dir.0.path().exists());
        let root = dir.0.path();
        // Only leftovers: emptied, backlog/ itself goes too.
        leftover(root, "4242-0badc0de", &[OWNER_LOCK, "1-1.backlog", "1-2.backlog", "7-1.backlog"]);
        leftover(root, "77-00000000", &[OWNER_LOCK]);
        dir.0.remove_orphans();
        assert!(!root.exists(), "{:?}", names(root));

        // Mixed with what is not a dead server's.
        leftover(root, "4242-0badc0de", &[OWNER_LOCK, "1-1.backlog"]);
        // A user's file with the same ending, right in backlog/.
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("notes.backlog"), b"keep").unwrap();
        std::fs::write(root.join("notes.txt"), b"keep").unwrap();
        // Directories that are not a server's: another name; a server's
        // name without the lock file.
        leftover(root, "mine", &[OWNER_LOCK, "1-1.backlog"]);
        leftover(root, "4242-nothex!!", &[OWNER_LOCK, "1-1.backlog"]);
        leftover(root, "4243-0badc0de", &["1-1.backlog"]);
        // A dead server's directory with something else in it: its own
        // files go, the rest and the directory stay.
        leftover(root, "4244-0badc0de", &[OWNER_LOCK, "1-1.backlog", "diary.txt"]);
        // A file with a server's name.
        std::fs::write(root.join("4245-0badc0de"), b"keep").unwrap();
        dir.0.remove_orphans();
        assert_eq!(
            names(root),
            ["4242-nothex!!", "4243-0badc0de", "4244-0badc0de", "4245-0badc0de", "mine", "notes.backlog", "notes.txt"]
        );
        assert_eq!(names(&root.join("mine")), ["1-1.backlog", OWNER_LOCK]);
        assert_eq!(names(&root.join("4243-0badc0de")), ["1-1.backlog"]);
        assert_eq!(names(&root.join("4244-0badc0de")), ["diary.txt"]);
        assert_eq!(std::fs::read(root.join("notes.backlog")).unwrap(), b"keep");
    }

    #[test]
    fn a_running_servers_files_are_not_another_servers_to_remove() {
        // Two servers whose config files share a directory share backlog/.
        let dir = Dir::new();
        let first = dir.0.clone();
        let second = BacklogDir::new(first.path().to_path_buf());
        let (tx, mut rx) = client_channel_in(&first, 10);
        assert!(tx.send(bin(1, 8)));
        assert!(tx.send(bin(2, 8)));
        let before = dir.files();
        assert_eq!(before.len(), 1);
        // The second one starts, and later stops: the first one's client
        // still gets what waits for it.
        second.remove_orphans();
        assert_eq!(dir.files(), before, "the running server's file was removed at another server's start");
        let (tx2, _rx2) = client_channel_in(&second, 10);
        assert!(tx2.send(bin(3, 8)));
        assert!(tx2.send(bin(4, 8)));
        assert_eq!(dir.files().len(), 2);
        second.remove_own();
        assert_eq!(dir.files(), before, "stopping removes the stopping server's files only");
        assert_eq!(drain(&mut rx), [bin(1, 8), bin(2, 8)]);
        // The first one stops: nothing is left, backlog/ goes.
        drop(rx);
        first.remove_own();
        assert!(!first.path().exists(), "{:?}", names(first.path()));
        // Stopping twice, or without ever having kept anything, is fine.
        first.remove_own();
        BacklogDir::new(first.path().to_path_buf()).remove_own();
    }

    #[test]
    fn a_client_that_reads_but_stays_behind_gives_the_disk_back_piece_by_piece() {
        let dir = Dir::new();
        // Pieces of ~1 KiB.
        let small = BacklogDir::with_segment_bytes(dir.0.path().to_path_buf(), 1024);
        let (tx, mut rx) = client_channel_in(&small, 10);
        let mut sent = VecDeque::new();
        let mut n = 0_u8;
        let mut push = |sent: &mut VecDeque<Outbound>| {
            n = n.wrapping_add(1);
            let msg = bin(n, 200);
            assert!(tx.send(msg.clone()));
            sent.push_back(msg);
        };
        // Fall behind by 20 messages, then read one for each one sent:
        // never caught up, 400 KiB through the queue in all.
        for _ in 0..20 {
            push(&mut sent);
        }
        let mut high = 0;
        for _ in 0..2000 {
            push(&mut sent);
            assert_eq!(rx.try_recv(), sent.pop_front());
            assert!(tx.on_disk() > 0, "it never catches up");
            high = high.max(dir.bytes());
        }
        // What is owed (~4 KiB) plus at most one piece being read and one
        // being written — not the 400 KiB that went through.
        assert!(high < 8 * 1024, "the disk held {high} bytes for a backlog of about 4 KiB");
        assert!(dir.files().len() <= 6, "{:?}", dir.files());
        // And the rest still arrives, in order.
        assert_eq!(drain(&mut rx), Vec::from(sent));
        assert_eq!(dir.bytes(), 0);
        assert_eq!(dir.files().len(), 1, "one empty piece is kept for the next time");
    }

    #[test]
    fn empty_messages_do_not_pile_up_in_memory_without_bound() {
        let dir = Dir::new();
        let (tx, mut rx) = client_channel_in(&dir.0, 1 << 20);
        let total = MAX_QUEUED_MESSAGES + 500;
        for i in 0..total {
            assert!(tx.send(if i % 2 == 0 { bin(0, 0) } else { Outbound::Text(String::new()) }));
        }
        assert_eq!(tx.on_disk(), 500 * HEADER as u64, "what passes the count waits on disk");
        let got = drain(&mut rx);
        assert_eq!(got.len(), total);
        assert!(got.iter().enumerate().all(|(i, m)| *m == if i % 2 == 0 { bin(0, 0) } else { Outbound::Text(String::new()) }));
    }

    #[cfg(unix)]
    #[test]
    fn a_backlog_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new();
        let (tx, _rx) = client_channel_in(&dir.0, 10);
        assert!(tx.send(bin(1, 8)));
        assert!(tx.send(bin(2, 8)));
        let mode = std::fs::metadata(dir.files().pop().unwrap()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
