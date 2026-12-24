//! What a host types into a seat. One connection for as long as the host
//! owns the seat, not one per key; the program takes it in the order in which
//! it was sent.
//!
//! What was taken belongs to the seat: a thread of its own writes it, so it
//! waits here for a program that does not read yet, and not in a host that may
//! be gone before that (BT-004 FR-28). Its end goes by the other channel.
use super::*;
use std::collections::VecDeque;

/// How often a host that types nothing is checked.
const IDLE: Duration = Duration::from_millis(500);
const WRITE: u8 = 1;
const RESIZE: u8 = 2;
const DONE: u8 = 1;
const FAILED: u8 = 2;
/// How much waits for the program. The rest stays with the host.
pub(super) const UNREAD: usize = 8 * 1024 * 1024;

enum Typed {
    Input(Vec<u8>),
    Size(u16, u16),
}

#[derive(Default)]
struct Waiting {
    typed: VecDeque<Typed>,
    bytes: usize,
    /// Something was not taken by the terminal, and nobody was told yet.
    failed: bool,
}

#[derive(Default)]
struct Unread {
    waiting: Mutex<Waiting>,
    changed: Condvar,
}
impl Unread {
    fn write_to(&self, pty: &mut dyn pty::Pty) {
        loop {
            let none = |waiting: &mut Waiting| waiting.typed.is_empty();
            let waiting = self.waiting.lock().unwrap();
            let mut waiting = self.changed.wait_while(waiting, none).unwrap();
            let Some(next) = waiting.typed.pop_front() else {
                continue;
            };
            drop(waiting);
            let (done, bytes) = match next {
                Typed::Input(data) => (pty.write(&data), data.len()),
                Typed::Size(cols, rows) => (pty.resize(cols, rows), 0),
            };
            // (Until then it takes up room: the program has not read it.)
            let mut waiting = self.waiting.lock().unwrap();
            waiting.bytes -= bytes;
            waiting.failed |= done.is_err();
            drop(waiting);
            self.changed.notify_all();
        }
    }

    /// Returns after a while also without room.
    fn wait_for_room(&self, bytes: usize) -> bool {
        let full = |waiting: &mut Waiting| waiting.bytes > 0 && waiting.bytes + bytes > UNREAD;
        let waiting = self.waiting.lock().unwrap();
        let waited = self.changed.wait_timeout_while(waiting, IDLE, full);
        !waited.unwrap().1.timed_out()
    }

    /// `false`: the terminal did not take what came before.
    fn push(&self, typed: Typed) -> bool {
        let mut waiting = self.waiting.lock().unwrap();
        if let Typed::Input(data) = &typed {
            waiting.bytes += data.len();
        }
        waiting.typed.push_back(typed);
        self.changed.notify_all();
        !std::mem::take(&mut waiting.failed)
    }
}

pub(super) fn serve(
    gate: Arc<Gate>,
    listener: transport::Listener,
    kept: Arc<Kept>,
    mut pty: Box<dyn pty::Pty>,
) -> io::Result<()> {
    let unread = Arc::new(Unread::default());
    let to_write = unread.clone();
    thread::Builder::new()
        .name("holder-writing".into())
        .spawn(move || to_write.write_to(&mut *pty))?;
    thread::Builder::new()
        .name("holder-typing".into())
        .spawn(move || {
            listener.serve(|link, peer| {
                let _ = take(link, peer, &gate, &kept, &unread);
                false
            });
        })
        .map(drop)
}

fn take(
    link: &mut transport::Link,
    peer: u32,
    gate: &Gate,
    kept: &Kept,
    unread: &Unread,
) -> io::Result<()> {
    let request: Request = receive(link)?;
    gate.admit(&request, peer)?;
    require(matches!(request.action, Action::Type), "wrong channel")?;
    gate.current(&request.generation)?;
    // Under the lock that a handoff takes, as the output does.
    let time = {
        let _output = kept.output.lock().unwrap();
        gate.attached(&request.generation)?
    };
    link.write_all(&[DONE])?;
    loop {
        let Some(kind) = transport::first_byte(link, Some(IDLE))? else {
            gate.current(&request.generation)?;
            continue;
        };
        let mut head = [0; 4];
        link.read_exact(&mut head)?;
        let data = payload(link, u32::from_le_bytes(head), INPUT)?;
        let typed = match (kind, &data[..]) {
            (WRITE, _) => Typed::Input(data),
            (RESIZE, &[a, b, c, d]) => {
                let (cols, rows) = (u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d]));
                require(cols > 0 && rows > 0, "invalid size")?;
                Typed::Size(cols, rows)
            }
            _ => return Err(io::Error::other("invalid holder message")),
        };
        if let Typed::Input(data) = &typed {
            while !unread.wait_for_room(data.len()) {
                gate.current(&request.generation)?;
            }
        }
        // Still under the lock: nothing of a host comes after its handoff.
        let output = kept.output.lock().unwrap();
        require(gate.attached(&request.generation)? == time, "stale writer")?;
        let done = unread.push(typed);
        drop(output);
        link.write_all(&[if done { DONE } else { FAILED }])?;
    }
}

/// The host's end. After an error it is not known whether the program got
/// what was sent, so it must not be sent again.
pub struct Typing {
    link: transport::Link,
}
impl Typing {
    pub(super) fn open(host: &Controller<'_>, seat: &str) -> io::Result<Self> {
        let owner = host.active()?;
        let dir = seat_dir(host.area, seat)?;
        let intent: Intent = load(&dir.join("intent"))?;
        let birth = Uuid::parse_str(&intent.birth).map_err(io::Error::other)?;
        let (mut link, _) = host.open(&dir, &intent, Endpoint::Typing(birth), Action::Type)?;
        // (Another host may still be waiting for room there. The holder checks
        // the writer.)
        drop(owner);
        let ready = transport::first_byte(&mut link, None)?;
        require(ready == Some(DONE), "not admitted")?;
        Ok(Self { link })
    }

    fn send(&mut self, kind: u8, data: &[u8]) -> io::Result<()> {
        let mut message = Vec::with_capacity(5 + data.len());
        message.push(kind);
        message.extend((data.len() as u32).to_le_bytes());
        message.extend(data);
        self.link.write_all(&message)?;
        // (Without room for it, as long as the program takes.)
        let done = transport::first_byte(&mut self.link, None)?;
        require(done == Some(DONE), "the terminal has ended")
    }

    /// Returns when the holder has taken it.
    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        data.chunks(INPUT)
            .try_for_each(|part| self.send(WRITE, part))
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        let ([a, b], [c, d]) = (cols.to_le_bytes(), rows.to_le_bytes());
        self.send(RESIZE, &[a, b, c, d])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that reads one piece whenever it is told to.
    struct Reads(mpsc::Receiver<bool>, mpsc::Sender<Vec<u8>>);
    impl pty::Pty for Reads {
        fn write(&mut self, data: &[u8]) -> io::Result<()> {
            let takes = self.0.recv().unwrap();
            self.1.send(data.to_vec()).unwrap();
            require(takes, "ended")
        }
        fn resize(&mut self, cols: u16, _: u16) -> io::Result<()> {
            self.1.send(vec![b'0' + cols as u8]).unwrap();
            Ok(())
        }
        fn kill(&mut self) {}
        fn kill_handle(&self) -> pty::KillHandle {
            Arc::new(|| {})
        }
        fn pid(&self) -> u32 {
            0
        }
    }

    /// BT-004 FR-28: what was taken waits here, in its order and not without
    /// a limit.
    #[test]
    fn what_was_typed_waits_for_the_program() {
        let unread = Arc::new(Unread::default());
        let (reads, takes) = mpsc::channel();
        let (tx, read) = mpsc::channel();
        let to_write = unread.clone();
        thread::spawn(move || to_write.write_to(&mut Reads(takes, tx)));
        let input = |byte: u8, n: usize| Typed::Input(vec![byte; n]);
        assert!(unread.push(input(b'a', 3)));
        assert!(unread.push(Typed::Size(7, 1)));
        assert!(unread.push(input(b'b', UNREAD - 3)));
        // Full; what is being written counts until it was read.
        assert!(!unread.wait_for_room(1));
        reads.send(true).unwrap();
        assert_eq!(read.recv().unwrap(), b"aaa");
        assert_eq!(read.recv().unwrap(), b"7");
        assert!(unread.wait_for_room(3));
        assert!(!unread.wait_for_room(4));
        // The terminal takes no more: the next one hears of it, once.
        reads.send(false).unwrap();
        assert_eq!(read.recv().unwrap().len(), UNREAD - 3);
        assert!(unread.wait_for_room(UNREAD));
        assert!(!unread.push(input(b'c', 1)));
        reads.send(true).unwrap();
        assert_eq!(read.recv().unwrap(), b"c");
        assert!(unread.push(input(b'd', 1)));
        reads.send(true).unwrap();
        assert_eq!(read.recv().unwrap(), b"d");
    }
}
