//! The output of a seat on its way to the host that owns it. The holder
//! sends, the host answers each message, and never both at once: a pipe on
//! Windows does one thing at a time.
use super::*;
use crate::supervisor::{
    output::{Chunk, Next, CHUNK, LIMITS},
    replay::Notice,
};

/// Without output, a message this often. Whoever is gone is noticed by it.
const IDLE: Duration = Duration::from_millis(500);

#[derive(Serialize, Deserialize)]
pub struct Message {
    pub chunk: Option<Chunk>,
    /// Lost, and not part of a chunk yet.
    pub notice: Option<Notice>,
    /// The program has ended, and there is nothing after this.
    pub over: bool,
    payload: u32,
}

pub(super) fn serve(
    gate: Arc<Gate>,
    listener: transport::Listener,
    kept: Arc<Kept>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("holder-output".into())
        .spawn(move || {
            listener.serve(|link, peer| {
                let _ = follow(link, peer, &gate, &kept);
                false
            });
        })
        .map(drop)
}

fn follow(link: &mut transport::Link, peer: u32, gate: &Gate, kept: &Kept) -> io::Result<()> {
    let request: Request = receive(link)?;
    gate.admit(&request, peer)?;
    let Action::Follow(from) = request.action else {
        return Err(io::Error::other("wrong channel"));
    };
    let (time, attached) = {
        gate.current(&request.generation)?;
        let mut output = kept.output.lock().unwrap();
        let time = gate.attached(&request.generation)?;
        (time, output.attach(from))
    };
    send(link, &attached)?;
    link.read_exact(&mut [0])?;
    while attached {
        // The reader of the PTY must not wait for a disk.
        gate.current(&request.generation)?;
        let deadline = Instant::now() + IDLE;
        let mut output = kept.output.lock().unwrap();
        let mut chunk;
        loop {
            chunk = None;
            // Under the lock that a handoff takes: after it, nothing.
            require(gate.attached(&request.generation)? == time, "stale writer")?;
            match output.next(CHUNK) {
                Next::Chunk(next) => chunk = Some(next),
                Next::Fetch(at) => {
                    // Slow, perhaps: nobody else has to wait for it.
                    drop(output);
                    let bytes = kept.files.read(at);
                    output = kept.output.lock().unwrap();
                    output.fetched(at, bytes);
                    continue;
                }
                Next::Nothing => {}
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if chunk.is_some() || left.is_zero() || output.over() {
                break;
            }
            output = kept.grown.wait_timeout(output, left).unwrap().0;
        }
        let message = Message {
            payload: chunk.as_ref().map_or(0, |c| c.bytes.len() as u32),
            notice: output.notice(),
            over: output.over(),
            chunk,
        };
        // The reader of the PTY needs it, and the host may be slow.
        drop(output);
        send(link, &message)?;
        if let Some(chunk) = &message.chunk {
            link.write_all(&chunk.bytes)?;
        }
        link.read_exact(&mut [0])?;
        if message.over {
            break;
        }
    }
    Ok(())
}

/// One host's hold on the output. After an error, open another one from the
/// last chunk that was received: the holder may have sent one more.
pub struct Stream<'c, 'w> {
    host: &'c Controller<'w>,
    link: transport::Link,
}
impl<'c, 'w> Stream<'c, 'w> {
    pub(super) fn open(
        host: &'c Controller<'w>,
        seat: &str,
        from: Option<Point>,
    ) -> io::Result<Option<Self>> {
        let _owner = host.active()?;
        let dir = seat_dir(host.area, seat)?;
        let intent: Intent = load(&dir.join("intent"))?;
        let birth = Uuid::parse_str(&intent.birth).map_err(io::Error::other)?;
        let (mut link, _) =
            host.open(&dir, &intent, Endpoint::Output(birth), Action::Follow(from))?;
        let attached: bool = receive(&mut link)?;
        link.write_all(&[1])?;
        Ok(attached.then_some(Self { host, link }))
    }

    /// Waits for output, but never long: without any, `chunk` is `None`.
    /// Does not keep the other requests of this host waiting.
    pub fn next(&mut self) -> io::Result<Message> {
        drop(self.host.active()?);
        let message = self.next_unchecked()?;
        // Handed over while this was on its way: it is the next host's.
        drop(self.host.active()?);
        Ok(message)
    }

    pub(super) fn next_unchecked(&mut self) -> io::Result<Message> {
        let mut message: Message = receive(&mut self.link)?;
        if let Some(chunk) = &mut message.chunk {
            chunk.bytes = payload(&mut self.link, message.payload, LIMITS.disk + CHUNK)?;
        }
        self.link.write_all(&[1])?;
        Ok(message)
    }
}
