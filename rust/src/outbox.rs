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

/// The file name ending of a client's backlog file.
const BACKLOG_SUFFIX: &str = ".backlog";

/// Where the backlog files live: `backlog/` in the config directory. One
/// file per client that fell behind, created when it is first needed and
/// deleted when its client is gone. The directory itself is created with
/// the first file.
#[derive(Debug, Clone)]
pub struct BacklogDir(Arc<DirInner>);

#[derive(Debug)]
struct DirInner {
    path: PathBuf,
    next: AtomicU64,
}

impl BacklogDir {
    pub fn new(path: PathBuf) -> Self {
        BacklogDir(Arc::new(DirInner { path, next: AtomicU64::new(1) }))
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
        &self.0.path
    }

    /// Delete every backlog file in the directory, and the directory when
    /// that leaves it empty. For the start and the end of the server: a
    /// file found at the start belongs to a connection of a process that
    /// is gone (a crash, a kill), and nobody can ask for it any more.
    /// Other files are left alone; a directory that is not there is fine.
    pub fn clear(&self) {
        let Ok(entries) = std::fs::read_dir(&self.0.path) else { return };
        for entry in entries.flatten() {
            let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
            if is_file && entry.file_name().to_string_lossy().ends_with(BACKLOG_SUFFIX) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let _ = std::fs::remove_dir(&self.0.path); // only when empty
    }

    /// A new, empty backlog file.
    fn create(&self) -> std::io::Result<(File, PathBuf)> {
        std::fs::create_dir_all(&self.0.path)?;
        let n = self.0.next.fetch_add(1, Ordering::Relaxed);
        let path = self.0.path.join(format!("{}-{n}{BACKLOG_SUFFIX}", std::process::id()));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            // Terminal output: for the owner's eyes only.
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        Ok((options.open(&path)?, path))
    }
}

/// A queued message, and whether it is one of those sent on attach.
type Queued = (Outbound, bool);

/// What waits on disk for one client: records appended at `write_at`,
/// taken from `read_at`. When the last one has been taken the file is cut
/// back to nothing, so it holds only what is still owed.
struct Spill {
    file: File,
    path: PathBuf,
    read_at: u64,
    write_at: u64,
}

const TAG_TEXT: u8 = 0;
const TAG_BINARY: u8 = 1;
const TAG_CLOSE: u8 = 2;
/// A record: one tag byte, the payload's length (u64, little endian), the payload.
const HEADER: usize = 9;

impl Spill {
    fn unread(&self) -> u64 {
        self.write_at - self.read_at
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
        self.file.seek(SeekFrom::Start(self.write_at))?;
        if let Err(e) = self.file.write_all(&record) {
            // A piece of a record must not stay behind the last whole one.
            let _ = self.file.set_len(self.write_at);
            return Err(e);
        }
        self.write_at += record.len() as u64;
        Ok(())
    }

    /// The oldest record. Call only while something is unread.
    fn take(&mut self) -> std::io::Result<Outbound> {
        let broken = |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_string());
        self.file.seek(SeekFrom::Start(self.read_at))?;
        let mut header = [0_u8; HEADER];
        self.file.read_exact(&mut header)?;
        let len = u64::from_le_bytes(header[1..].try_into().expect("8 bytes"));
        if len > self.unread().saturating_sub(HEADER as u64) {
            return Err(broken("a backlog record is longer than what was written"));
        }
        let mut payload = vec![0_u8; len as usize];
        self.file.read_exact(&mut payload)?;
        let msg = match header[0] {
            TAG_TEXT => Outbound::Text(String::from_utf8(payload).map_err(|_| broken("a backlog text record is not UTF-8"))?),
            TAG_BINARY => Outbound::Binary(payload),
            TAG_CLOSE => Outbound::Close,
            _ => return Err(broken("an unknown backlog record")),
        };
        self.read_at += HEADER as u64 + len;
        if self.read_at == self.write_at {
            // Everything has been taken: the file holds nothing owed.
            self.file.set_len(0)?;
            self.read_at = 0;
            self.write_at = 0;
        }
        Ok(msg)
    }
}

impl Drop for Spill {
    fn drop(&mut self) {
        // The file is open with delete sharing (std's default on Windows):
        // it goes when the handle closes right after this.
        let _ = std::fs::remove_file(&self.path);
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

/// A queue that holds at most `limit` bytes of live output in memory and
/// keeps the rest in a file in `dir`.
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
            let waiting = state.live > 0 || state.on_attach > 0;
            let over = waiting && state.live.saturating_add(size) > self.shared.limit;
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
        if state.spill.is_none() {
            let (file, path) = self.shared.dir.create()?;
            state.spill = Some(Spill { file, path, read_at: 0, write_at: 0 });
        }
        state.spill.as_mut().expect("just made").append(msg)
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
                        spill.path.display()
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
        fn files(&self) -> Vec<PathBuf> {
            std::fs::read_dir(self.0.path()).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default()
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

    #[test]
    fn clearing_removes_leftover_backlog_files_and_nothing_else() {
        let dir = Dir::new();
        dir.0.clear(); // no directory: nothing to do, no error
        assert!(!dir.0.path().exists());
        // Left behind by a process that was killed.
        std::fs::create_dir_all(dir.0.path()).unwrap();
        std::fs::write(dir.0.path().join("4242-1.backlog"), b"old").unwrap();
        std::fs::write(dir.0.path().join("4242-2.backlog"), b"").unwrap();
        dir.0.clear();
        assert!(!dir.0.path().exists(), "emptied, the directory goes too");
        // Something else in there is not ours to delete, and keeps the directory.
        std::fs::create_dir_all(dir.0.path().join("x.backlog")).unwrap();
        std::fs::write(dir.0.path().join("notes.txt"), b"keep").unwrap();
        std::fs::write(dir.0.path().join("4242-3.backlog"), b"old").unwrap();
        dir.0.clear();
        let mut left: Vec<String> =
            dir.files().iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["notes.txt", "x.backlog"]);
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
