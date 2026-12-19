//! Marked output from real PTYs. The reservations probe also runs across
//! separate holders, with the same load as its single-holder control.
use super::*;
use browser_terminal::supervisor::replay::{Birth, Decoder, Memory};
use std::sync::{Arc, Mutex};

#[path = "broker.rs"]
pub(super) mod broker;
#[path = "reservations.rs"]
pub(super) mod reservations;
#[path = "shared.rs"]
pub(super) mod shared;

const SEAT: usize = 8 * 1024 * 1024;

// Only the bytes between '~' and '|' count. Neither marker occurs in the
// shell banner, the counter records or the fixed printable payload.
pub fn emit(out: &mut impl Write, seat: usize, step: usize, blocks: bool) -> io::Result<()> {
    if Path::new("probe-broker").is_file() {
        return broker::emit(out, seat, step);
    }
    if blocks && Path::new("probe-shared").is_file() {
        return shared::emit(out, seat, step);
    }
    let size = match (blocks, step, seat) {
        (true, i, j) if i == j => SEAT,
        (false, 0, 0) => SEAT - 1,
        (false, 1 | 2, 0) | (false, 4, 7) | (false, 5 | 6, 8) => 1,
        (false, 3, 1..=6) => SEAT,
        (false, 3, 7) => SEAT - 1,
        (false, 7, 8) => SEAT - 2,
        _ => return Ok(()),
    };
    let mut bytes = vec![b'x'; size];
    if step == 0 {
        bytes[..4].copy_from_slice(b"ABCD");
        if blocks {
            // No next byte in the measured stream: report the loss before
            // a resume position can be certified.
            bytes[SEAT - 7..].copy_from_slice(b"\x1b[38;5;");
        }
    }
    out.write_all(b"~")?;
    out.write_all(&bytes)?;
    out.write_all(b"|")?;
    out.flush()
}

#[derive(Default)]
pub struct Area {
    broker: Option<broker::Address>,
    shared: Option<Arc<shared::Mapping>>,
    memory: Memory,
    seats: Vec<Birth>,
    received: Vec<u64>,
    credit: Option<bool>,
    read: u64,
    reported: u64,
}
impl Area {
    pub fn sample(&mut self) -> Option<Value> {
        if self.read == self.reported {
            return None;
        }
        self.reported = self.read;
        let m = &self.memory;
        let first = self.seats[0];
        let seats: Vec<_> = self.seats.iter().map(|id| m.pending(*id)).collect();
        let lost: u64 = self.seats.iter().map(|id| m.lost(*id)).sum();
        let gap = m.read(first, 0, 0).err().map(|g| [g.from, g.to]);
        let notice = m
            .loss(first, 0)
            .ok()
            .flatten()
            .map(|loss| [loss.from, loss.resume]);
        // Once the first queue is empty there is no marker to check.
        let correct = (seats[0] != 0).then(|| {
            let oldest = m.read(first, lost, 1).ok();
            b"ABCD"
                .get(lost as usize)
                .is_some_and(|b| oldest.as_deref() == Some(&[*b]))
        });
        Some(
            json!({"read":self.read,"pending":seats.iter().sum::<usize>(),"seats":seats,
            "lost":lost,"gap":gap,"notice":notice,"oldest_correct":correct}),
        )
    }
}

pub struct Meter {
    broker: Option<broker::Sender>,
    shared: Option<(Arc<shared::Mapping>, usize)>,
    birth: Birth,
    slot: usize,
    area: Arc<Mutex<Area>>,
    inside: bool,
    raw: u64,
    decoder: Option<Decoder>,
}
impl Meter {
    pub fn new(
        area: &Arc<Mutex<Area>>,
        index: usize,
        birth: Birth,
        on_holder: bool,
    ) -> io::Result<Self> {
        let mut state = area.lock().unwrap();
        let slot = state.seats.len();
        state.seats.push(birth);
        state.received.push(0);
        if let Some(mapping) = &state.shared {
            mapping.register(index, birth)?;
        }
        Ok(Self {
            broker: state
                .broker
                .clone()
                .map(|addr| broker::Sender::new(addr, index, birth)),
            shared: state.shared.clone().map(|m| (m, index)),
            birth,
            slot,
            area: area.clone(),
            inside: false,
            raw: 0,
            decoder: on_holder.then(|| Decoder::new(birth, 1 << 42)),
        })
    }
    pub fn bytes(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let delimiter = if self.inside { b'|' } else { b'~' };
            let end = bytes
                .iter()
                .position(|b| *b == delimiter)
                .unwrap_or(bytes.len());
            if self.inside && end > 0 {
                let raw = &bytes[..end];
                let cooked;
                let payload = if let Some(decoder) = &mut self.decoder {
                    cooked = decoder
                        .feed(self.raw, raw)
                        .expect("contiguous pressure sample");
                    &cooked[..]
                } else {
                    raw
                };
                if let Some(b) = &mut self.broker {
                    b.send(payload);
                } else if let Some((mapping, index)) = &self.shared {
                    mapping
                        .push(*index, payload)
                        .expect("bounded shared workload");
                } else {
                    let mut area = self.area.lock().unwrap();
                    if area.credit == Some(false) {
                        area.memory
                            .discard(self.birth, payload)
                            .expect("no retained prefix without credit");
                    } else {
                        area.memory.push(self.birth, payload);
                    }
                    area.received[self.slot] += raw.len() as u64;
                    area.read += raw.len() as u64;
                }
                self.raw += raw.len() as u64;
            }
            if end == bytes.len() {
                break;
            }
            self.inside = !self.inside;
            bytes = &bytes[end + 1..];
        }
    }
}
