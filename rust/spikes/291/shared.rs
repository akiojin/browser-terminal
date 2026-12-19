//! Shared byte ring for the bounded, single-burst comparison.
use super::*;
use browser_terminal::supervisor::replay::Notice;
use std::sync::atomic::{
    AtomicU16, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};

const SLOTS: usize = 10;

// Only fixed-size integers live in the mapping. All zeroes is the empty
// representation. Each slot has one writer for the lifetime of this run.
#[repr(C)]
#[derive(Default)]
struct Seat {
    state: AtomicUsize,
    high: AtomicU64,
    low: AtomicU64,
    published: AtomicUsize,
}

#[repr(C)]
struct Ring<const N: usize> {
    next: AtomicUsize,
    seats: [Seat; SLOTS],
    // One physical cell per retained byte. The upper byte records the
    // generation (4 bits, starting at 1) and writer (4 bits).
    data: [AtomicU16; N],
}

struct Ticket {
    seat: usize,
    start: usize,
    len: usize,
}

#[derive(Serialize)]
struct Row {
    birth: Uuid,
    read: usize,
    pending: usize,
    digest: String,
    notice: Option<Notice>,
}

impl<const N: usize> Ring<N> {
    #[cfg(test)]
    fn empty() -> Self {
        Self {
            next: AtomicUsize::new(0),
            seats: Default::default(),
            data: [const { AtomicU16::new(0) }; N],
        }
    }

    fn register(&self, seat: usize, birth: Uuid) -> io::Result<()> {
        let s = &self.seats[seat];
        require(
            s.state.compare_exchange(0, 1, AcqRel, Acquire).is_ok(),
            "duplicate writer",
        )?;
        let (hi, lo) = birth.as_u64_pair();
        s.high.store(hi, Relaxed);
        s.low.store(lo, Relaxed);
        s.state.store(2, Release);
        Ok(())
    }

    fn reserve(&self, seat: usize, len: usize) -> io::Result<Ticket> {
        let s = &self.seats[seat];
        // A single burst per PTY. Reject an experiment outside its bounds
        // before issuing a ticket. In particular a generation never wraps.
        require(
            s.state.load(Acquire) == 2 && len <= SEAT - s.published.load(Acquire),
            "invalid shared burst",
        )?;
        let start = self
            .next
            .try_update(AcqRel, Acquire, |n| {
                n.checked_add(len).filter(|&end| end <= 15 * N)
            })
            .map_err(|_| io::Error::other("shared generation exhausted"))?;
        Ok(Ticket { seat, start, len })
    }

    fn publish(&self, ticket: Ticket, bytes: &[u8]) -> io::Result<()> {
        require(ticket.len == bytes.len(), "wrong shared range")?;
        for (pos, &byte) in (ticket.start..).zip(bytes) {
            let tag = ((pos / N + 1) << 4) | ticket.seat;
            // A writer resuming after a wrap cannot replace a newer byte.
            // The new byte, owner and generation become visible together.
            self.data[pos % N].fetch_max(((tag as u16) << 8) | byte as u16, Relaxed);
        }
        self.seats[ticket.seat]
            .published
            .fetch_add(ticket.len, Release);
        Ok(())
    }

    fn push(&self, seat: usize, bytes: &[u8]) -> io::Result<()> {
        self.publish(self.reserve(seat, bytes.len())?, bytes)
    }

    fn counts(&self) -> [usize; SLOTS] {
        std::array::from_fn(|i| self.seats[i].published.load(Acquire))
    }

    // Verification is deliberately off the PTY path. No writer waits for
    // this scan. Never count a partial publication as a confirmed loss.
    fn snapshot(&self) -> io::Result<Vec<Row>> {
        let total = self.next.load(Acquire);
        let counts = self.counts();
        if counts.iter().sum::<usize>() != total {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let mut pending = [0usize; SLOTS];
        let mut hashes: [_; SLOTS] = std::array::from_fn(|_| Sha256::new());
        let mut chunks: [_; SLOTS] = std::array::from_fn(|_| Vec::with_capacity(8192));
        for pos in total.saturating_sub(N)..total {
            let word = self.data[pos % N].load(Acquire);
            let seat = ((word >> 8) & 15) as usize;
            if (word >> 12) as usize != pos / N + 1 || seat >= SLOTS {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            pending[seat] += 1;
            let chunk = &mut chunks[seat];
            chunk.push(word as u8);
            if chunk.len() == 8192 {
                hashes[seat].update(&*chunk);
                chunk.clear();
            }
        }
        if self.next.load(Acquire) != total {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let mut rows = vec![];
        for (i, s) in self.seats.iter().enumerate() {
            if s.state.load(Acquire) != 2 {
                continue;
            }
            let read = counts[i];
            let pending = pending[i];
            require(pending <= read, "unexpected shared output")?;
            let hash = hashes[i].clone().chain_update(&chunks[i]);
            rows.push(Row {
                birth: Uuid::from_u64_pair(s.high.load(Relaxed), s.low.load(Relaxed)),
                read,
                pending,
                digest: format!("{:x}", hash.finalize()),
                notice: (read > pending).then_some(Notice {
                    from: 0,
                    evicted_to: (read - pending) as u64,
                    resume: None,
                }),
            });
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_mapping_is_private_and_outlives_its_creator() {
        let run = Uuid::new_v4();
        let survivor = {
            let name = Name::create(run).unwrap();
            assert!(Name::create(run).is_err());
            let first = Mapping::open(run).unwrap();
            let second = Mapping::open(run).unwrap();
            name.unlink().unwrap();
            assert!(Mapping::open(run).is_err());
            first.ring().register(0, Uuid::new_v4()).unwrap();
            first.ring().push(0, b"abc").unwrap();
            second
        };
        survivor.ring().register(1, Uuid::new_v4()).unwrap();
        survivor.ring().push(1, b"xyz").unwrap();
        assert_eq!(
            survivor.ring().snapshot().unwrap()[0].digest,
            format!("{:x}", Sha256::digest(b"abc"))
        );
    }

    #[test]
    fn shared_wrap_keeps_the_exact_suffix_of_each_interleaved_seat() {
        let r = Ring::<8>::empty();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        r.register(0, a).unwrap();
        r.register(1, b).unwrap();
        assert!(r.register(0, b).is_err());
        r.push(0, b"abc").unwrap();
        r.push(1, b"XYZ").unwrap();
        r.push(0, b"def").unwrap();
        let s = r.snapshot().unwrap();
        assert_eq!(s[0].birth, a);
        assert_eq!((s[0].read, s[0].pending), (6, 5));
        assert_eq!(s[0].digest, format!("{:x}", Sha256::digest(b"bcdef")));
        assert_eq!(s[0].notice.unwrap().evicted_to, 1);
        assert_eq!(s[1].birth, b);
        assert_eq!(s[1].digest, format!("{:x}", Sha256::digest(b"XYZ")));
        assert!(s[1].notice.is_none());
    }

    #[test]
    fn shared_late_publisher_cannot_overwrite_a_reused_slot() {
        let r = Ring::<8>::empty();
        r.register(0, Uuid::new_v4()).unwrap();
        r.register(1, Uuid::new_v4()).unwrap();
        let delayed = r.reserve(0, 4).unwrap();
        r.push(1, b"01234567").unwrap();
        assert_eq!(
            r.snapshot().err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        r.publish(delayed, b"late").unwrap();
        let s = r.snapshot().unwrap();
        assert_eq!(s[0].pending, 0);
        assert_eq!(s[0].notice.unwrap().evicted_to, 4);
        assert_eq!(s[1].digest, format!("{:x}", Sha256::digest(b"01234567")));
        assert_eq!(s[1].pending, 8);
    }

    #[test]
    fn shared_reader_does_not_certify_an_incomplete_generation() {
        let r = Ring::<8>::empty();
        r.register(0, Uuid::new_v4()).unwrap();
        r.push(0, b"abcdefgh").unwrap();
        r.data[4].store(0, std::sync::atomic::Ordering::Relaxed);
        assert!(r.snapshot().is_err());
    }
}
