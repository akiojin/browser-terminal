//! What a host types into a seat. One connection for as long as the host
//! owns the seat, not one per key; the program takes it in the order in which
//! it was sent. The holder writes on this thread, so a program that does not
//! read keeps only its own typing waiting, as on a terminal without a holder.
//! Its end goes by the other channel.
use super::*;

/// How often a host that types nothing is checked.
const IDLE: Duration = Duration::from_millis(500);
const WRITE: u8 = 1;
const RESIZE: u8 = 2;
const DONE: u8 = 1;
const FAILED: u8 = 2;

pub(super) fn serve(
    gate: Arc<Gate>,
    listener: transport::Listener,
    kept: Arc<Kept>,
    mut pty: Box<dyn pty::Pty>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("holder-typing".into())
        .spawn(move || {
            listener.serve(|link, peer| {
                let _ = take(link, peer, &gate, &kept, &mut *pty);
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
    pty: &mut dyn pty::Pty,
) -> io::Result<()> {
    let request: Request = receive(link)?;
    gate.admit(&request, peer)?;
    require(matches!(request.action, Action::Type), "wrong channel")?;
    gate.current(&request.generation)?;
    // Under the lock that a handoff takes, as the output does.
    let attached = || {
        let _output = kept.output.lock().unwrap();
        gate.attached(&request.generation)
    };
    let time = attached()?;
    link.write_all(&[DONE])?;
    loop {
        let Some(kind) = transport::first_byte(link, Some(IDLE))? else {
            gate.current(&request.generation)?;
            continue;
        };
        let mut head = [0; 4];
        link.read_exact(&mut head)?;
        let data = payload(link, u32::from_le_bytes(head), INPUT)?;
        require(attached()? == time, "stale writer")?;
        let done = match (kind, &data[..]) {
            (WRITE, data) => pty.write(data).is_ok(),
            (RESIZE, &[a, b, c, d]) => {
                let (cols, rows) = (u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d]));
                cols > 0 && rows > 0 && pty.resize(cols, rows).is_ok()
            }
            _ => return Err(io::Error::other("invalid holder message")),
        };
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
        // The program may not have read what the host before this one typed:
        // a handoff does not wait for it. (The holder checks the writer.)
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
        // As long as the program takes.
        let done = transport::first_byte(&mut self.link, None)?;
        require(done == Some(DONE), "the terminal has ended")
    }

    /// Returns when the terminal has taken it.
    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        data.chunks(INPUT)
            .try_for_each(|part| self.send(WRITE, part))
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        let ([a, b], [c, d]) = (cols.to_le_bytes(), rows.to_le_bytes());
        self.send(RESIZE, &[a, b, c, d])
    }
}
