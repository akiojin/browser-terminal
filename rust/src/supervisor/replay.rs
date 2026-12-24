//! Volatile output and image-safe splice points (BT-003 FR-87..89).
//! The caller owns a single data area. No persistence or input authority
//! is implied by acknowledging a transfer between two memory buffers.
use crate::image::Images;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::io;

pub type Birth = [u8; 16];
pub(crate) const TAIL: usize = 64 * 1024;
const VERSION: u8 = 1;

#[derive(Debug, Eq, PartialEq)]
pub struct Gap {
    pub from: u64,
    pub to: u64,
}

/// A loss can be reported immediately. A missing resume position forbids
/// replay and acknowledgement, even if the entire queue is already empty.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    pub from: u64,
    pub evicted_to: u64,
    pub resume: Option<u64>,
}

/// [from, evicted_to) was dropped by the budget. [evicted_to, resume)
/// belongs to the same broken sequence. Neither range can be replayed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Loss {
    pub from: u64,
    pub evicted_to: u64,
    pub resume: u64,
}

#[derive(Default)]
struct Stream {
    head: crate::scrollback::cut::Head,
    bytes: VecDeque<u8>,
    confirmed: u64,
    start: u64,
    lost: u64,
}

/// An append is charged in wire bytes, so raw OSC payloads also consume
/// the budget until a receiver can resume without them. Adjacent writes
/// to the same seat share an age record.
pub struct Memory {
    per_seat: usize,
    per_area: usize,
    used: usize,
    seats: HashMap<Birth, Stream>,
    order: VecDeque<(Birth, usize)>,
}
impl Default for Memory {
    fn default() -> Self {
        Self::with_limits(8 * 1024 * 1024, 64 * 1024 * 1024)
    }
}
impl Memory {
    fn with_limits(per_seat: usize, per_area: usize) -> Self {
        assert!(per_seat > 0 && per_seat <= per_area);
        Self {
            per_seat,
            per_area,
            used: 0,
            seats: HashMap::new(),
            order: VecDeque::new(),
        }
    }
    fn remove(&mut self, seat: Birth, mut n: usize, loss: bool) {
        if n == 0 {
            return;
        }
        let s = self.seats.get_mut(&seat).unwrap();
        s.head.consume(s.bytes.drain(..n));
        s.start += n as u64;
        if loss {
            s.lost += n as u64;
        }
        self.used -= n;
        // Retire the same bytes from the area-wide FIFO.
        let mut i = 0;
        while n > 0 {
            let (id, count) = &mut self.order[i];
            if *id != seat {
                i += 1;
                continue;
            }
            let take = n.min(*count);
            *count -= take;
            n -= take;
            if *count == 0 {
                self.order.remove(i);
            }
        }
    }
    pub fn push(&mut self, seat: Birth, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let old = self.seats.entry(seat).or_default().bytes.len();
        let discard = bytes.len().saturating_sub(self.per_seat);
        let (dropped, bytes) = bytes.split_at(discard);
        self.remove(
            seat,
            (old + bytes.len()).saturating_sub(self.per_seat),
            true,
        );
        while self.used + bytes.len() > self.per_area {
            let (oldest, count) = self.order[0];
            self.remove(
                oldest,
                count.min(self.used + bytes.len() - self.per_area),
                true,
            );
        }
        let s = self.seats.get_mut(&seat).unwrap();
        s.head.consume(dropped.iter().copied());
        s.start += discard as u64;
        s.lost += discard as u64;
        s.bytes.extend(bytes);
        self.used += bytes.len();
        match self.order.back_mut() {
            Some((id, n)) if *id == seat => *n += bytes.len(),
            _ => self.order.push_back((seat, bytes.len())),
        }
    }
    pub fn lost(&self, seat: Birth) -> u64 {
        self.seats.get(&seat).map_or(0, |s| s.lost)
    }
    pub fn pending(&self, seat: Birth) -> usize {
        self.seats.get(&seat).map_or(0, |s| s.bytes.len())
    }
    /// No grant for this stream. A hole after retained output cannot be
    /// represented by a prefix, so never silently skip across such a hole.
    pub fn discard(&mut self, seat: Birth, bytes: &[u8]) -> io::Result<()> {
        let s = self.seats.entry(seat).or_default();
        if !s.bytes.is_empty() {
            return Err(invalid());
        }
        s.head.consume(bytes.iter().copied());
        s.start += bytes.len() as u64;
        s.lost += bytes.len() as u64;
        Ok(())
    }

    /// A new owner asks from its published position, not cumulative loss.
    pub fn notice(&self, seat: Birth, from: u64) -> Option<Notice> {
        let s = self.seats.get(&seat)?;
        if from >= s.start {
            return None;
        }
        Some(Notice {
            from,
            evicted_to: s.start,
            resume: s
                .head
                .safe_offset(s.bytes.iter().copied())
                .map(|n| s.start + n as u64),
        })
    }

    /// Wait if the damaged sequence hasn't ended in the retained data yet.
    pub fn loss(&self, seat: Birth, from: u64) -> io::Result<Option<Loss>> {
        let Some(n) = self.notice(seat, from) else {
            return Ok(None);
        };
        Ok(Some(Loss {
            from,
            evicted_to: n.evicted_to,
            resume: n.resume.ok_or(io::ErrorKind::WouldBlock)?,
        }))
    }

    /// An in-flight receipt must never retire an intervening loss.
    pub fn accept(&mut self, seat: Birth, loss: Option<Loss>, through: u64) -> bool {
        let Some(s) = self.seats.get(&seat) else {
            return false;
        };
        if self.loss(seat, s.confirmed).ok() != Some(loss)
            || loss.is_some_and(|gap| through < gap.resume)
        {
            return false;
        }
        self.release(seat, through)
    }

    /// Fault injection in the comparison: drop from the oldest side
    /// using exactly the same path as area pressure.
    pub fn evict_prefix(&mut self, seat: Birth, count: usize) -> io::Result<()> {
        if count == 0 || count > self.pending(seat) {
            return Err(invalid());
        }
        self.remove(seat, count, true);
        Ok(())
    }
    pub fn read(&self, seat: Birth, from: u64, limit: usize) -> Result<Vec<u8>, Gap> {
        let Some(s) = self.seats.get(&seat) else {
            return if from == 0 {
                Ok(vec![])
            } else {
                Err(Gap { from: 0, to: from })
            };
        };
        let end = s.start + s.bytes.len() as u64;
        if from < s.start {
            return Err(Gap { from, to: s.start });
        }
        if from > end {
            return Err(Gap {
                from: end,
                to: from,
            });
        }
        Ok(s.bytes
            .range((from - s.start) as usize..)
            .take(limit)
            .copied()
            .collect())
    }
    /// Release only bytes covered by this seat's verified transfer.
    pub fn release(&mut self, seat: Birth, through: u64) -> bool {
        let Some(s) = self.seats.get(&seat) else {
            return false;
        };
        if through < s.start || through - s.start > s.bytes.len() as u64 {
            return false;
        }
        self.remove(seat, (through - s.start) as usize, false);
        self.seats.get_mut(&seat).unwrap().confirmed = through;
        true
    }
}

/// The image part of a v1 recovery record. Only the tail of converted
/// history crosses IPC here. No raw file, decoder or cache is serialized.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    version: u8,
    birth: Birth,
    pub raw: u64,
    pub out: u64,
    pub last_id: u64,
    #[serde(with = "tail_bytes")]
    pub tail: Vec<u8>,
    digest: [u8; 32],
}

// One point must fit the lab's 128 KiB control frame for arbitrary
// terminal bytes. Never serialize the backlog into the control frame.
mod tail_bytes {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(tail: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(tail))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(d)?)
            .map_err(D::Error::custom)
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unverifiable PTY output position",
    )
}
impl std::fmt::Debug for Point {
    /// Not what the terminal showed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Point(raw {}, out {})", self.raw, self.out)
    }
}
impl Point {
    /// Kept with this checkpoint by the holder. Obtain it over the
    /// authenticated link, independently of the saved history record.
    pub fn witness(&self) -> [u8; 32] {
        self.digest
    }

    /// For the connecting host (the next unit of #291).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn from_saved(
        birth: Birth,
        raw: u64,
        out: u64,
        last_id: u64,
        tail: Vec<u8>,
        witness: [u8; 32],
    ) -> io::Result<Self> {
        let point = Self {
            version: VERSION,
            birth,
            raw,
            out,
            last_id,
            tail,
            digest: witness,
        };
        point.verify(birth)?;
        Ok(point)
    }

    /// Before the first byte of this PTY.
    pub fn origin(birth: Birth, last_id: u64) -> Self {
        let mut point = Self {
            version: VERSION,
            birth,
            raw: 0,
            out: 0,
            last_id,
            tail: vec![],
            digest: [0; 32],
        };
        point.digest = point.hash();
        point
    }

    /// The next boundary, once `bytes` follow this one in the history.
    /// The raw position can move further than they do: past an image, or
    /// past what was lost.
    pub fn append(&self, raw: u64, last_id: u64, bytes: &[u8]) -> Self {
        let keep = bytes.len().min(TAIL);
        let old = (TAIL - keep).min(self.tail.len());
        let mut point = Self {
            version: VERSION,
            birth: self.birth,
            raw,
            out: self.out + bytes.len() as u64,
            last_id,
            tail: [
                &self.tail[self.tail.len() - old..],
                &bytes[bytes.len() - keep..],
            ]
            .concat(),
            digest: [0; 32],
        };
        point.digest = point.hash();
        point
    }

    pub fn birth(&self) -> Birth {
        self.birth
    }

    fn hash(&self) -> [u8; 32] {
        Sha256::new()
            .chain_update([self.version])
            .chain_update(self.birth)
            .chain_update(self.raw.to_le_bytes())
            .chain_update(self.out.to_le_bytes())
            .chain_update(self.last_id.to_le_bytes())
            .chain_update(&self.tail)
            .finalize()
            .into()
    }
    pub fn verify(&self, birth: Birth) -> io::Result<()> {
        if self.version != VERSION
            || self.birth != birth
            || self.last_id >= 1 << 52
            || self.tail.len() as u64 != self.out.min(TAIL as u64)
            || self.hash() != self.digest
        {
            return Err(invalid());
        }
        Ok(())
    }
    /// Check a decoder receipt. This alone does not prove the contents
    /// of a transfer larger than the verification tail.
    pub fn advance(&self, previous: &Self) -> io::Result<u64> {
        previous.verify(self.birth)?;
        self.verify(previous.birth)?;
        let delta = self.out.checked_sub(previous.out).ok_or_else(invalid)?;
        if self.raw < previous.raw
            || self.last_id < previous.last_id
            || (self.raw == previous.raw && self.digest != previous.digest)
        {
            return Err(invalid());
        }
        let overlap = (self.tail.len() as u64).saturating_sub(delta) as usize;
        if !previous.tail.ends_with(&self.tail[..overlap]) {
            return Err(invalid());
        }
        Ok(delta)
    }
    /// Only a proved overlap can be spliced. Do not guess across a hole.
    pub fn suffix(&self, previous: &Self) -> io::Result<&[u8]> {
        let delta = self.advance(previous)?;
        if delta > self.tail.len() as u64 || (delta == self.tail.len() as u64 && previous.out != 0)
        {
            return Err(invalid());
        }
        Ok(&self.tail[self.tail.len() - delta as usize..])
    }
    /// Bind the entire binary payload to the published checkpoint and
    /// its offset. Authentication is supplied by the enclosing IPC link.
    pub fn proof(&self, offset: u64, bytes: &[u8]) -> [u8; 32] {
        Sha256::new()
            .chain_update(self.digest)
            .chain_update(offset.to_le_bytes())
            .chain_update(bytes)
            .finalize()
            .into()
    }
    pub fn loss_proof(&self, loss: Loss, bytes: &[u8]) -> [u8; 32] {
        Sha256::new()
            .chain_update(b"loss")
            .chain_update(loss.from.to_le_bytes())
            .chain_update(loss.evicted_to.to_le_bytes())
            .chain_update(self.proof(loss.resume, bytes))
            .finalize()
            .into()
    }
    /// A converted payload may span many tails. Require every byte from
    /// the previous committed position, even when no old tail survives.
    pub fn verify_append(&self, previous: &Self, bytes: &[u8], proof: &[u8; 32]) -> io::Result<()> {
        let keep = bytes.len().min(TAIL);
        if self.advance(previous)? != bytes.len() as u64
            || !self.tail.ends_with(&bytes[bytes.len() - keep..])
            || previous.proof(previous.out, bytes) != *proof
        {
            return Err(invalid());
        }
        Ok(())
    }
}

pub struct Decoder {
    birth: Birth,
    raw: u64,
    out: u64,
    images: Images,
    tail: VecDeque<u8>,
}
impl Decoder {
    /// The evicted OSC never produced a reference in this extractor.
    /// Continue numbering after the last actually published image.
    pub fn after_loss(birth: Birth, point: &Point, loss: Loss) -> io::Result<Self> {
        if point.raw != loss.from || loss.from >= loss.evicted_to || loss.resume < loss.evicted_to {
            return Err(invalid());
        }
        let mut decoder = Self::resume(birth, point)?;
        decoder.raw = loss.resume;
        Ok(decoder)
    }
    pub fn new(birth: Birth, after: u64) -> Self {
        Self {
            birth,
            raw: 0,
            out: 0,
            images: Images::numbered_after(after),
            tail: VecDeque::new(),
        }
    }
    pub fn resume(birth: Birth, point: &Point) -> io::Result<Self> {
        point.verify(birth)?;
        Ok(Self {
            birth,
            raw: point.raw,
            out: point.out,
            images: Images::numbered_after(point.last_id),
            tail: point.tail.clone().into(),
        })
    }
    pub fn feed(&mut self, offset: u64, bytes: &[u8]) -> io::Result<Vec<u8>> {
        if offset != self.raw {
            return Err(invalid());
        }
        self.raw = self
            .raw
            .checked_add(bytes.len() as u64)
            .ok_or_else(invalid)?;
        let cooked = self.images.lift(bytes);
        self.out = self
            .out
            .checked_add(cooked.len() as u64)
            .ok_or_else(invalid)?;
        let keep = cooked.len().min(TAIL);
        self.tail
            .drain(..(self.tail.len() + keep).saturating_sub(TAIL));
        self.tail.extend(&cooked[cooked.len() - keep..]);
        Ok(cooked)
    }
    pub fn checkpoint(&self) -> Option<Point> {
        let mut p = Point {
            version: VERSION,
            birth: self.birth,
            raw: self.raw,
            out: self.out,
            last_id: self.images.boundary()?,
            tail: self.tail.iter().copied().collect(),
            digest: [0; 32],
        };
        p.digest = p.hash();
        Some(p)
    }
    pub fn image(&self, id: u64) -> Option<&[u8]> {
        self.images.get(id).map(|i| i.bytes.as_slice())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seat_and_area_limits_drop_only_the_oldest_unsaved_bytes() {
        let mut m = Memory::with_limits(6, 8);
        let (a, b) = ([1; 16], [2; 16]);
        m.push(a, b"abcd");
        m.push(b, b"ABC");
        m.push(a, b"efg");
        assert_eq!(m.lost(a), 2);
        assert_eq!(m.read(a, 0, 100), Err(Gap { from: 0, to: 2 }));
        assert_eq!(m.read(a, 2, 100).unwrap(), b"cdefg");
        assert_eq!(m.read(b, 0, 2).unwrap(), b"AB");
        assert!(!m.release(b, 4));
        assert!(m.release(b, 2));
        m.push(b, b"DE");
        assert_eq!(m.lost(b), 0);
        assert_eq!(m.read(b, 2, 100).unwrap(), b"CDE");
        m.push(a, b"0123456789");
        assert_eq!(m.read(a, 11, 100).unwrap(), b"456789");
        assert_eq!(m.lost(a), 11);
        assert_eq!(m.lost(b), 1);
        assert_eq!(m.read(b, 3, 100).unwrap(), b"DE");
        assert!(!m.release(a, 1));
        assert!(!m.release([3; 16], 0));
    }

    #[test]
    fn restart_after_half_an_image_does_not_reissue_the_previous_reference() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let png = include_bytes!("../../../assets/tray-icon.png");
        let osc = format!("\x1b]1337;File=inline=1:{}\x07", STANDARD.encode(png));
        let id = [7; 16];
        let mut reader = Decoder::new(id, 1 << 42);
        reader.feed(0, osc.as_bytes()).unwrap();
        let before = reader.checkpoint().unwrap();
        let bytes = format!("{osc}end");
        reader.feed(before.raw, &bytes.as_bytes()[..40]).unwrap();
        assert!(reader.checkpoint().is_none());
        let mut after = Decoder::resume(id, &before).unwrap();
        assert!(after.feed(0, bytes.as_bytes()).is_err());
        after.feed(before.raw, bytes.as_bytes()).unwrap();
        let end = after.checkpoint().unwrap();
        assert_eq!(end.last_id, before.last_id + 1);
        assert_eq!(end.raw, before.raw + bytes.len() as u64);
        assert_eq!(end.out, 2 * before.out + 3);
        assert!(end.tail.ends_with(b"end"));
        assert!(end.tail.starts_with(&before.tail));
        assert!(after.image(before.last_id).is_none());
        assert_eq!(after.image(end.last_id).unwrap(), png);
    }

    #[test]
    fn checkpoints_reject_unknown_versions_wrong_birth_and_unverifiable_history() {
        let birth = [5; 16];
        let mut d = Decoder::new(birth, 1 << 42);
        d.feed(0, &vec![b'a'; 70000]).unwrap();
        let p = d.checkpoint().unwrap();
        assert_eq!(p.tail.len(), 65536);
        assert!(Decoder::resume([6; 16], &p).is_err());
        for tamper in 0..5 {
            let mut bad = p.clone();
            match tamper {
                0 => bad.version += 1,
                1 => bad.tail[0] ^= 1,
                2 => bad.out += 1,
                3 => bad.raw += 1,
                _ => bad.last_id += 1,
            }
            assert!(Decoder::resume(birth, &bad).is_err());
        }
        let mut next = Decoder::resume(birth, &p).unwrap();
        next.feed(p.raw, b"abc").unwrap();
        let q = next.checkpoint().unwrap();
        assert_eq!(q.suffix(&p).unwrap(), b"abc");
        assert!(p.suffix(&q).is_err());
        assert_eq!(q.suffix(&q).unwrap(), b"");
        let mut other = Decoder::new(birth, 1 << 42);
        other.feed(0, &vec![b'b'; 70001]).unwrap();
        assert!(other.checkpoint().unwrap().suffix(&p).is_err());
    }

    #[test]
    fn comparison_budgets_admit_the_exact_limit_and_report_the_first_missing_byte() {
        const SEAT: usize = 8 * 1024 * 1024;
        let chunk = vec![0; SEAT - 1];
        let mut area = Memory::default();
        for n in 0..8 {
            let seat = [n; 16];
            area.push(seat, &chunk);
            assert_eq!(area.lost(seat), 0);
            area.push(seat, &[n]);
            assert_eq!(area.lost(seat), 0);
            assert_eq!(area.read(seat, (SEAT - 1) as u64, 1).unwrap(), [n]);
        }
        assert_eq!(area.used, 64 * 1024 * 1024);
        area.push([8; 16], b"x");
        assert_eq!(area.read([0; 16], 0, 1), Err(Gap { from: 0, to: 1 }));
        area.push([2; 16], b"y");
        assert_eq!(area.lost([2; 16]), 1);
        assert_eq!(area.lost([1; 16]), 0);
        assert_eq!(area.used, 64 * 1024 * 1024);
        assert!(area.release([2; 16], SEAT as u64 + 1));
        assert_eq!(area.used, 56 * 1024 * 1024);
        assert_eq!(area.read([2; 16], SEAT as u64 + 1, 10).unwrap(), b"");
    }

    #[test]
    fn verified_transfer_covers_the_bytes_before_the_verification_tail() {
        let birth = [8; 16];
        for size in [TAIL - 1, TAIL, TAIL + 1, 3 * TAIL] {
            let mut decoder = Decoder::new(birth, 1 << 42);
            decoder.feed(0, b"anchor").unwrap();
            let before = decoder.checkpoint().unwrap();
            let mut bytes = vec![0xff; size];
            decoder.feed(before.raw, &bytes).unwrap();
            let after = decoder.checkpoint().unwrap();
            let proof = before.proof(before.out, &bytes);
            after.verify_append(&before, &bytes, &proof).unwrap();
            assert!(after.verify_append(&before, &bytes[1..], &proof).is_err());
            let wrong = before.proof(before.out + 1, &bytes);
            assert!(after.verify_append(&before, &bytes, &wrong).is_err());
            bytes[0] ^= 1;
            assert!(after.verify_append(&before, &bytes, &proof).is_err());
            bytes[size - 1] ^= 1;
            let bad_tail = before.proof(before.out, &bytes);
            assert!(after.verify_append(&before, &bytes, &bad_tail).is_err());
            let frame = serde_json::to_vec(&after).unwrap();
            assert!(frame.len() < 128 * 1024);
            let copy: Point = serde_json::from_slice(&frame).unwrap();
            assert!(copy.suffix(&after).unwrap().is_empty());
        }
    }

    #[test]
    fn loss_reports_evicted_and_unusable_bytes_once_even_across_reads() {
        let id = [7; 16];
        for (prefix, fragment) in [
            (&b"\x1b]1337;File=inline=1:abc"[..], &b"DEF\x1b\\"[..]),
            (b"\x1b]7373;bt;image;2", b"2;256;256\x07"),
            (b"\x1b[38;5;", b"45m"),
            (&"彩".as_bytes()[..1], &"彩".as_bytes()[1..]),
            (b"hello ", b""),
        ] {
            let mut m = Memory::with_limits(fragment.len() + 4, 128);
            let data = [prefix, fragment, b"safe"].concat();
            m.push(id, &data);
            let loss = m.loss(id, 0).unwrap().unwrap();
            assert_eq!(loss.evicted_to, prefix.len() as u64);
            assert_eq!(loss.resume, (prefix.len() + fragment.len()) as u64);
            assert_eq!(m.read(id, loss.resume, 100).unwrap(), b"safe");
            m.push(id, b"x");
            assert!(!m.accept(id, Some(loss), data.len() as u64));
            let fresh = m.loss(id, 0).unwrap().unwrap();
            assert!(m.accept(id, Some(fresh), data.len() as u64));
            assert_eq!(m.read(id, data.len() as u64, 10).unwrap(), b"x");
            assert_eq!(m.loss(id, data.len() as u64).unwrap(), None);
        }
    }

    #[test]
    fn quiet_seat_can_report_total_eviction_before_another_byte_arrives() {
        let (quiet, busy) = ([1; 16], [2; 16]);
        let mut m = Memory::with_limits(8, 8);
        m.push(quiet, b"old");
        assert!(m.release(quiet, 3));
        m.push(quiet, "A彩".as_bytes());
        m.push(busy, b"12345678");
        assert_eq!(m.pending(quiet), 0);
        let loss = Loss {
            from: 3,
            evicted_to: 7,
            resume: 7,
        };
        assert_eq!(m.loss(quiet, 3).unwrap(), Some(loss));
        assert!(m.read(quiet, loss.resume, 8).unwrap().is_empty());
        assert!(m.accept(quiet, Some(loss), 7));
        assert_eq!(m.loss(quiet, 7).unwrap(), None);
        m.push(quiet, b"live");
        assert_eq!(m.read(quiet, 7, 8).unwrap(), b"live");
        assert_eq!(m.read(busy, 4, 8).unwrap(), b"5678");
    }

    #[test]
    fn loss_is_visible_while_the_resume_point_is_unknown() {
        let (quiet, busy) = ([1; 16], [2; 16]);
        let mut m = Memory::with_limits(8, 8);
        m.push(quiet, b"old");
        assert!(m.release(quiet, 3));
        m.push(quiet, b"\x1b[38;5;");
        m.push(busy, b"12345678");
        let early = Notice {
            from: 3,
            evicted_to: 10,
            resume: None,
        };
        assert_eq!(m.notice(quiet, 3), Some(early));
        assert_eq!(
            m.loss(quiet, 3).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(!m.accept(quiet, None, 10));
        m.push(quiet, b"45mok");
        assert_eq!(
            m.notice(quiet, 3),
            Some(Notice {
                resume: Some(13),
                ..early
            })
        );
        assert_eq!(m.read(quiet, 13, 4).unwrap(), b"ok");
        let loss = m.loss(quiet, 3).unwrap();
        assert!(m.accept(quiet, loss, 15));
        assert_eq!(m.notice(quiet, 15), None);
    }

    #[test]
    fn a_clean_receipt_cannot_hide_a_new_eviction() {
        let id = [1; 16];
        let mut m = Memory::with_limits(4, 4);
        m.push(id, b"abcd");
        assert_eq!(m.read(id, 0, 4).unwrap(), b"abcd");
        m.push(id, b"ef");
        assert!(!m.accept(id, None, 4));
        assert_eq!(m.pending(id), 4);
        let loss = m.loss(id, 0).unwrap();
        assert!(m.accept(id, loss, 4));
        assert!(!m.accept(id, loss, 6));
        assert_eq!(m.read(id, 4, 2).unwrap(), b"ef");
        assert!(m.accept(id, None, 6));
    }

    #[test]
    fn no_credit_discards_without_claiming_space_or_losing_scanner_state() {
        let id = [2; 16];
        let mut m = Memory::with_limits(4, 4);
        m.discard(id, b"\x1b[3").unwrap();
        m.discard(id, b"1").unwrap();
        assert_eq!((m.pending(id), m.used, m.lost(id)), (0, 0, 4));
        assert_eq!(m.notice(id, 0).unwrap().resume, None);
        m.push(id, b"mOK");
        assert!(m.discard(id, b"x").is_err());
        assert_eq!(m.notice(id, 0).unwrap().resume, Some(5));
        assert_eq!(m.read(id, 5, 3).unwrap(), b"OK");
    }

    #[test]
    fn quiet_seat_does_not_certify_incomplete_utf8_or_escapes() {
        let (quiet, busy) = ([1; 16], [2; 16]);
        for (head, rest) in [
            (&"彩".as_bytes()[..1], &"彩".as_bytes()[1..]),
            (&"🍵".as_bytes()[..3], &"🍵".as_bytes()[3..]),
            (b"\x1b[38;5;", b"45m"),
            (b"\x1b]0;abc", b"\x1b\\"),
        ] {
            let mut m = Memory::with_limits(8, 8);
            m.push(quiet, head);
            m.push(busy, b"12345678");
            assert_eq!(m.pending(quiet), 0);
            assert_eq!(
                m.loss(quiet, 0).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            m.push(quiet, rest);
            let through = (head.len() + rest.len()) as u64;
            let loss = m.loss(quiet, 0).unwrap().unwrap();
            assert_eq!(loss.evicted_to, head.len() as u64);
            assert_eq!(loss.resume, through);
            assert!(m.accept(quiet, Some(loss), through));
            assert_eq!(m.pending(quiet), 0);
        }
    }

    #[test]
    fn incomplete_control_waits_for_a_proven_boundary_without_dropping_new_output() {
        let mut m = Memory::with_limits(8, 8);
        let seat = [1; 16];
        m.push(seat, b"\x1b]0;a");
        m.push(seat, b"bcdefgh\x1b");
        assert!(m.loss(seat, 0).is_err());
        m.push(seat, b"\\ok");
        let loss = m.loss(seat, 0).unwrap().unwrap();
        assert_eq!(m.read(seat, loss.resume, 10).unwrap(), b"ok");
    }

    #[test]
    fn a_missing_overlap_or_partial_escape_cannot_be_a_resume_point() {
        let mut d = Decoder::new([9; 16], 1 << 42);
        d.feed(0, b"x").unwrap();
        let p = d.checkpoint().unwrap();
        d.feed(1, b"\x1b").unwrap();
        assert!(d.checkpoint().is_none());
        d.feed(2, b"]1337;File=inline=1:").unwrap();
        assert!(d.checkpoint().is_none());
        let mut other = Decoder::resume([9; 16], &p).unwrap();
        other.feed(1, &vec![b'y'; 65536]).unwrap();
        assert!(other.checkpoint().unwrap().suffix(&p).is_err());
    }
}
