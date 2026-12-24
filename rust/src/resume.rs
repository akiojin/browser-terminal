//! Delivery that goes on where it stopped, across a broken connection
//! (BT-006 FR-26, Issue #91).
//!
//! A page that asks for it (`/ws?...&client=<id>`) gets a numbered stream:
//! every frame the server forwards to it counts, from 1 (the hello). The
//! page says how far it got (`{"type":"ack","seq":N}`); what was sent and
//! is not acknowledged yet is kept ([`Unacked`]), because a frame handed
//! to a connection that then breaks may never have arrived.
//!
//! When the connection breaks, the client is not detached from its
//! session: its queue ([`ClientRx`], with what waits in memory and on
//! disk) and its unacknowledged frames are *parked* here under the
//! client's id, and the session keeps filling the queue exactly as it does
//! for a client that is connected and does not read (FR-25). A new
//! connection with the same id and `since=<last frame it has>` takes the
//! parked client over and is sent what follows — no replay, nothing
//! missing, nothing twice.
//!
//! A parked client is kept for as long as its session lives: there is no
//! time limit and no limit on how much may wait for it (the owner's
//! decision of 2026-12-06 — nothing is to be lost). It is let go of only
//! when its session closes, when the server stops, and when what waits for
//! it cannot be kept on disk. Then — and after a restart of the server, or
//! a reload of the page — the page is attached anew, with the replay of
//! the scrollback, as before.

use crate::outbox::{ClientRx, ClosingSignal, Outbound, OverflowSignal};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Notify};

/// How many bytes may be sent ahead of the page's acknowledgement. Reached,
/// nothing more is taken from the queue until the page acknowledges (the
/// queue then holds it: memory, then disk — FR-25).
pub const MAX_UNACKED_BYTES: usize = 8 * 1024 * 1024;
/// A client id the page may present: 16 to 64 of `[A-Za-z0-9_-]`.
pub fn valid_client_id(id: &str) -> bool {
    (16..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The frames sent to the page and not acknowledged by it yet.
#[derive(Debug, Default)]
pub struct Unacked {
    frames: VecDeque<Outbound>,
    bytes: usize,
    /// The number of the last frame sent.
    sent: u64,
    /// The number of the last frame the page acknowledged.
    acked: u64,
}

impl Unacked {
    /// The number of the last frame sent.
    pub fn sent(&self) -> u64 {
        self.sent
    }

    pub fn acked(&self) -> u64 {
        self.acked
    }

    /// Whether another frame may be sent before the page acknowledges.
    pub fn has_room(&self) -> bool {
        self.frames.is_empty() || self.bytes < MAX_UNACKED_BYTES
    }

    /// A frame is being sent: it is number `sent()` from now on.
    pub fn push(&mut self, frame: Outbound) {
        self.bytes += frame.size();
        self.frames.push_back(frame);
        self.sent += 1;
    }

    /// The page has everything up to frame `seq`. A number that goes back,
    /// or past what was sent, changes nothing.
    pub fn ack(&mut self, seq: u64) {
        if seq <= self.acked || seq > self.sent {
            return;
        }
        for _ in self.acked..seq {
            if let Some(frame) = self.frames.pop_front() {
                self.bytes -= frame.size();
            }
        }
        self.acked = seq;
    }

    /// The page says it has everything up to frame `since`: the frames to
    /// send again, in order. `None` when that cannot be (it claims more
    /// than was sent, or less than it acknowledged before).
    pub fn resume(&mut self, since: u64) -> Option<Vec<Outbound>> {
        if since < self.acked || since > self.sent {
            return None;
        }
        self.ack(since);
        Some(self.frames.iter().cloned().collect())
    }
}

/// A client between two connections: everything its next connection needs
/// to go on.
pub struct Parked {
    /// The session it is attached to, and that session's label.
    pub session: String,
    pub name: String,
    /// Its number at the coordinator (for the detach).
    pub client: u64,
    pub outbound: ClientRx,
    pub overflow: OverflowSignal,
    pub closing: ClosingSignal,
    pub unacked: Unacked,
}

/// Asks the task that serves a client's connection to hand the client over.
type Handover = mpsc::UnboundedSender<oneshot::Sender<Parked>>;

enum Entry {
    /// A connection is serving it.
    Live { connection: u64, handover: Handover },
    /// Its connection broke; `released` ends the task that watches over it.
    Parked {
        connection: u64,
        parked: Box<Parked>,
        released: Arc<Notify>,
    },
}

/// The clients that can be resumed, by the id their page chose.
#[derive(Clone, Default)]
pub struct Resumable(Arc<Inner>);

#[derive(Default)]
struct Inner {
    entries: Mutex<HashMap<String, Entry>>,
    next_connection: std::sync::atomic::AtomicU64,
}

/// What a live connection holds for its client id.
pub struct Registration {
    registry: Resumable,
    id: String,
    connection: u64,
    /// Requests of a newer connection to hand the client over.
    pub handover: mpsc::UnboundedReceiver<oneshot::Sender<Parked>>,
}

impl Resumable {
    /// The client `id` for a new connection that says it has everything up
    /// to frame `since` of session `session`: taken from where it was
    /// parked, or handed over by the connection that still serves it (one
    /// the server has not seen break yet). `None` when there is nothing to
    /// go on from — never parked, given up on, another session, a `since`
    /// that cannot be: whatever was kept under the id is let go of, and
    /// the caller attaches anew. With the client come the frames to send
    /// again.
    pub async fn take(
        &self,
        id: &str,
        session: &str,
        since: u64,
        detach: &impl Fn(&Parked),
    ) -> Option<(Parked, Vec<Outbound>)> {
        let entry = self.0.entries.lock().unwrap().remove(id)?;
        let mut parked = match entry {
            Entry::Parked {
                parked, released, ..
            } => {
                released.notify_one();
                *parked
            }
            Entry::Live { handover, .. } => {
                let (reply, handed) = oneshot::channel();
                handover.send(reply).ok()?;
                // The old connection's task answers from its loop; one that
                // is ending anyway answers nothing.
                tokio::time::timeout(Duration::from_secs(5), handed)
                    .await
                    .ok()?
                    .ok()?
            }
        };
        if parked.session != session {
            detach(&parked);
            return None;
        }
        match parked.unacked.resume(since) {
            Some(again) => Some((parked, again)),
            None => {
                detach(&parked);
                None
            }
        }
    }

    /// A connection starts serving client `id`. Whatever was kept under
    /// the id before is let go of (`detach` is called for a parked client).
    pub fn register(&self, id: &str, detach: &impl Fn(&Parked)) -> Registration {
        let connection = self
            .0
            .next_connection
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let (handover, requests) = mpsc::unbounded_channel();
        let old = self.0.entries.lock().unwrap().insert(
            id.to_string(),
            Entry::Live {
                connection,
                handover,
            },
        );
        if let Some(Entry::Parked {
            parked, released, ..
        }) = old
        {
            released.notify_one();
            detach(&parked);
        }
        // An old live connection finds its entry replaced when it ends,
        // and detaches its client itself.
        Registration {
            registry: self.clone(),
            id: id.to_string(),
            connection,
            handover: requests,
        }
    }

    /// How many clients are parked (tests, diagnostics).
    pub fn parked(&self) -> usize {
        self.0
            .entries
            .lock()
            .unwrap()
            .values()
            .filter(|e| matches!(e, Entry::Parked { .. }))
            .count()
    }
}

impl Registration {
    /// The connection ended for good (the page closed it, its session
    /// closed): nothing is kept. Returns whether the entry was still this
    /// connection's.
    pub fn end(self) -> bool {
        let mut entries = self.registry.0.entries.lock().unwrap();
        match entries.get(&self.id) {
            Some(Entry::Live { connection, .. }) if *connection == self.connection => {
                entries.remove(&self.id);
                true
            }
            _ => false,
        }
    }

    /// The connection broke: keep the client for its next one, for as
    /// long as its session lives. `detach` is called if it is let go of
    /// before that (its session closed, the server stops, what waits for
    /// it could not be kept). Returns the client back when the id has been
    /// taken by a newer connection meanwhile (the caller detaches it).
    pub fn park(self, parked: Parked, detach: impl Fn(&Parked) + Send + 'static) -> Option<Parked> {
        let registry = self.registry.clone();
        let id = self.id.clone();
        let connection = self.connection;
        let released = Arc::new(Notify::new());
        let overflow = parked.overflow.clone();
        let closing = parked.closing.clone();
        {
            let mut entries = registry.0.entries.lock().unwrap();
            match entries.get(&id) {
                Some(Entry::Live { connection: c, .. }) if *c == connection => {}
                _ => return Some(parked),
            }
            entries.insert(
                id.clone(),
                Entry::Parked {
                    connection,
                    parked: Box::new(parked),
                    released: released.clone(),
                },
            );
        }
        // Watches over the parked client. It is let go of when its session
        // closes or the server stops (`Close` is queued) and when what
        // waits for it cannot be kept — and for no other reason: not time,
        // not size.
        tokio::spawn(async move {
            let why = tokio::select! {
                _ = released.notified() => return,
                _ = closing.raised() => "its session closed",
                _ = overflow.raised() => "what waited for it could not be kept",
            };
            let mut entries = registry.0.entries.lock().unwrap();
            if matches!(entries.get(&id), Some(Entry::Parked { connection: c, .. }) if *c == connection)
            {
                if let Some(Entry::Parked { parked, .. }) = entries.remove(&id) {
                    drop(entries);
                    if why != "its session closed" {
                        crate::log_warn!(
                            "a client whose connection broke is given up on: {why} (session {})",
                            parked.session
                        );
                    }
                    detach(&parked);
                }
            }
        });
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outbox::{client_channel_with_limit, ClientTx};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn text(s: &str) -> Outbound {
        Outbound::Text(s.to_string())
    }

    #[test]
    fn client_ids_are_what_a_page_makes_and_nothing_else() {
        assert!(valid_client_id("0123456789abcdef"));
        assert!(valid_client_id("A-b_0123456789abcdefXYZ"));
        assert!(valid_client_id(&"a".repeat(64)));
        for bad in [
            "",
            "short",
            &"a".repeat(65),
            "0123456789abcde/",
            "0123456789abcde ",
            "0123456789abcdé",
            "../../../../../../etc",
        ] {
            assert!(!valid_client_id(bad), "{bad}");
        }
    }

    #[test]
    fn acknowledged_frames_are_let_go_of_and_the_rest_is_sent_again() {
        let mut u = Unacked::default();
        assert!(u.has_room());
        for i in 1..=5 {
            u.push(text(&format!("f{i}")));
        }
        assert_eq!((u.sent(), u.acked()), (5, 0));
        u.ack(2);
        assert_eq!(u.acked(), 2);
        // Going back, or past what was sent: nothing changes.
        u.ack(1);
        u.ack(6);
        u.ack(u64::MAX);
        assert_eq!(u.acked(), 2);
        // The page has 3: 4 and 5 again.
        assert_eq!(u.resume(3), Some(vec![text("f4"), text("f5")]));
        assert_eq!(u.acked(), 3);
        // Less than it acknowledged, more than was sent: cannot be.
        assert_eq!(u.resume(2), None);
        assert_eq!(u.resume(6), None);
        // Everything: nothing again.
        assert_eq!(u.resume(5), Some(vec![]));
        assert_eq!(u.bytes, 0);
        u.push(text("f6"));
        assert_eq!(u.resume(5), Some(vec![text("f6")]));
    }

    #[test]
    fn sending_waits_for_the_page_once_enough_is_unacknowledged() {
        let mut u = Unacked::default();
        // One frame larger than the limit is still sent when nothing waits.
        u.push(Outbound::Binary(vec![0; MAX_UNACKED_BYTES + 1]));
        assert!(!u.has_room());
        u.ack(1);
        assert!(u.has_room());
        while u.has_room() {
            u.push(Outbound::Binary(vec![0; 1 << 20]));
        }
        assert_eq!(u.bytes, MAX_UNACKED_BYTES);
        u.ack(u.sent() - 7);
        assert!(u.has_room());
    }

    struct Client {
        tx: ClientTx,
        parked: Parked,
    }

    fn client(session: &str, number: u64) -> Client {
        let (tx, outbound) = client_channel_with_limit(1 << 20);
        let overflow = outbound.overflow_signal();
        let closing = outbound.closing_signal();
        let parked = Parked {
            session: session.to_string(),
            name: "tab".to_string(),
            client: number,
            outbound,
            overflow,
            closing,
            unacked: Unacked::default(),
        };
        Client { tx, parked }
    }

    const ID: &str = "0123456789abcdef";
    const NO_DETACH: fn(&Parked) = |_| panic!("detached");

    fn counter() -> (Arc<AtomicUsize>, impl Fn(&Parked) + Send + Clone + 'static) {
        let n = Arc::new(AtomicUsize::new(0));
        let m = n.clone();
        (n, move |_: &Parked| {
            m.fetch_add(1, Ordering::SeqCst);
        })
    }

    #[tokio::test]
    async fn a_parked_client_is_taken_with_what_it_is_owed_and_what_came_meanwhile() {
        let registry = Resumable::default();
        let reg = registry.register(ID, &NO_DETACH);
        let mut c = client("s1", 7);
        for i in 1..=3 {
            c.parked.unacked.push(text(&format!("f{i}")));
        }
        c.parked.unacked.ack(1);
        assert!(reg.park(c.parked, NO_DETACH).is_none());
        assert_eq!(registry.parked(), 1);
        // The session goes on printing while nobody is connected.
        assert!(c.tx.send(text("f4")));
        // The page has frame 2.
        let (mut parked, again) = registry
            .take(ID, "s1", 2, &NO_DETACH)
            .await
            .expect("parked");
        assert_eq!(again, [text("f3")]);
        assert_eq!(parked.outbound.try_recv(), Some(text("f4")));
        assert_eq!(
            (parked.client, parked.unacked.sent(), parked.unacked.acked()),
            (7, 3, 2)
        );
        assert_eq!(registry.parked(), 0);
        // Taken once.
        assert!(registry.take(ID, "s1", 2, &NO_DETACH).await.is_none());
    }

    #[tokio::test]
    async fn what_cannot_be_gone_on_from_is_let_go_of() {
        let registry = Resumable::default();
        let (n, detach) = counter();
        // Never seen.
        assert!(registry.take(ID, "s1", 1, &detach).await.is_none());
        assert_eq!(n.load(Ordering::SeqCst), 0);
        // Another session.
        let mut c = client("s1", 1);
        c.parked.unacked.push(text("f1"));
        assert!(registry
            .register(ID, &detach)
            .park(c.parked, detach.clone())
            .is_none());
        assert!(registry.take(ID, "s2", 1, &detach).await.is_none());
        assert_eq!((n.load(Ordering::SeqCst), registry.parked()), (1, 0));
        // A frame it cannot have.
        let mut c = client("s1", 2);
        c.parked.unacked.push(text("f1"));
        assert!(registry
            .register(ID, &detach)
            .park(c.parked, detach.clone())
            .is_none());
        assert!(registry.take(ID, "s1", 2, &detach).await.is_none());
        assert_eq!((n.load(Ordering::SeqCst), registry.parked()), (2, 0));
        // A new attach under the id of a parked client.
        let c = client("s1", 3);
        assert!(registry
            .register(ID, &detach)
            .park(c.parked, detach.clone())
            .is_none());
        let reg = registry.register(ID, &detach);
        assert_eq!((n.load(Ordering::SeqCst), registry.parked()), (3, 0));
        assert!(reg.end());
        assert!(registry.take(ID, "s1", 0, &detach).await.is_none());
    }

    #[tokio::test]
    async fn a_connection_that_still_serves_the_client_hands_it_over() {
        let registry = Resumable::default();
        let mut reg = registry.register(ID, &NO_DETACH);
        let mut c = client("s1", 9);
        c.parked.unacked.push(text("f1"));
        c.parked.unacked.push(text("f2"));
        // The old connection's task: answers the request from its loop.
        let old = tokio::spawn(async move {
            let reply = reg.handover.recv().await.expect("asked");
            assert!(reply.send(c.parked).is_ok());
            // Its entry is no longer its own: nothing to end.
            assert!(!reg.end());
        });
        let (parked, again) = registry
            .take(ID, "s1", 1, &NO_DETACH)
            .await
            .expect("handed over");
        assert_eq!((parked.client, again), (9, vec![text("f2")]));
        old.await.unwrap();
        // An old connection that is gone hands nothing over.
        let reg = registry.register(ID, &NO_DETACH);
        drop(reg);
        assert!(registry.take(ID, "s1", 0, &NO_DETACH).await.is_none());
    }

    #[tokio::test]
    async fn a_parked_client_is_kept_until_its_session_closes_or_it_cannot_be_kept() {
        let registry = Resumable::default();
        // Time does not end it, nor how much waits for it (BT-006 FR-26:
        // no limit of either kind).
        let (n, detach) = counter();
        let c = client("s1", 1);
        assert!(registry.register(ID, &detach).park(c.parked, detach.clone()).is_none());
        assert!(c.tx.send(Outbound::Binary(vec![1; 4 << 20])), "far more than the queue holds in memory");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!((n.load(Ordering::SeqCst), registry.parked()), (0, 1));
        assert!(c.tx.send(text("still attached")));
        // Its session closes, or the server stops (the coordinator queues
        // Close): let go of at once.
        c.tx.send(Outbound::Close);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!((n.load(Ordering::SeqCst), registry.parked()), (1, 0));
        assert!(!c.tx.send(text("late")), "its queue is gone with it");
        assert!(registry.take(ID, "s1", 0, &detach).await.is_none());

        // What waits for it cannot be kept on disk: let go of.
        let (n, detach) = counter();
        let blocker = std::env::temp_dir().join(format!("bt-resume-test-{}-{}", std::process::id(), line!()));
        std::fs::write(&blocker, b"a file where the directory should be").unwrap();
        let dir = crate::outbox::BacklogDir::new(blocker.join("backlog"));
        let (tx, outbound) = crate::outbox::client_channel_in(&dir, 10);
        let parked = Parked {
            session: "s1".to_string(),
            name: "tab".to_string(),
            client: 2,
            overflow: outbound.overflow_signal(),
            closing: outbound.closing_signal(),
            outbound,
            unacked: Unacked::default(),
        };
        assert!(registry.register(ID, &detach).park(parked, detach.clone()).is_none());
        assert!(tx.send(Outbound::Binary(vec![1; 8])));
        let _ = tx.send(Outbound::Binary(vec![2; 8])); // past the limit: to disk, which fails
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!((n.load(Ordering::SeqCst), registry.parked()), (1, 0));
        let _ = std::fs::remove_file(&blocker);

        // Taken: never detached, and nothing watches over it any more.
        let (n, detach) = counter();
        let c = client("s1", 4);
        assert!(registry.register(ID, &detach).park(c.parked, detach.clone()).is_none());
        let taken = registry.take(ID, "s1", 0, &detach).await.expect("parked");
        c.tx.send(Outbound::Close); // its connection's business now
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(n.load(Ordering::SeqCst), 0);
        drop(taken);
    }

    #[tokio::test]
    async fn a_connection_whose_id_was_taken_meanwhile_keeps_nothing() {
        let registry = Resumable::default();
        let old = registry.register(ID, &NO_DETACH);
        // The page attached anew under the same id.
        let new = registry.register(ID, &NO_DETACH);
        let c = client("s1", 1);
        let back = old
            .park(c.parked, NO_DETACH)
            .expect("not parked: the caller detaches it");
        assert_eq!(back.client, 1);
        assert_eq!(registry.parked(), 0);
        assert!(new.end());
    }
}
