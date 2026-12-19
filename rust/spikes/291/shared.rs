//! Shared byte ring for the bounded, single-burst comparison.
use super::*;
use browser_terminal::supervisor::replay::Notice;
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::ptr::NonNull;
use std::sync::atomic::{
    AtomicU16, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};

const SLOTS: usize = 10;
type Shared = Ring<{ 8 * SEAT }>;
const SIZE: usize = std::mem::size_of::<Shared>();

fn name(run: Uuid) -> CString {
    // Darwin POSIX shm names have a short, flat namespace.
    CString::new(format!("/bt291-{}", &run.simple().to_string()[..24])).unwrap()
}

fn open(name: &CString, flags: i32) -> io::Result<fs::File> {
    // SAFETY: NUL-terminated name, mode supplied even when not creating.
    let fd = unsafe { libc::shm_open(name.as_ptr(), flags, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful open returned a new, exclusively owned fd.
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}

struct Name(Option<CString>);
impl Name {
    fn create(run: Uuid) -> io::Result<Self> {
        let key = name(run);
        let file = open(&key, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL)?;
        let guard = Self(Some(key));
        file.set_len(SIZE as u64)?;
        Ok(guard)
    }

    fn unlink(mut self) -> io::Result<()> {
        self.remove()
    }

    fn remove(&mut self) -> io::Result<()> {
        if let Some(key) = &self.0 {
            // SAFETY: only the successful exclusive creator owns this name.
            if unsafe { libc::shm_unlink(key.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            self.0 = None;
        }
        Ok(())
    }
}
impl Drop for Name {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

// Local fault injection only. Neither the cut nor the observer's markers
// are available to the ring's accounting or written to shared memory.
struct Cut {
    dir: PathBuf,
    middle: bool,
}

pub(super) struct Mapping {
    region: NonNull<Shared>,
    cut: Option<Cut>,
}
// SAFETY: all mapped fields are naturally aligned atomic integers. No
// process has a mutable Rust reference or truncates a live mapping.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    fn open(run: Uuid) -> io::Result<Self> {
        let file = open(&name(run), libc::O_RDWR)?;
        let meta = file.metadata()?;
        // SAFETY: geteuid takes no arguments and has no preconditions.
        require(
            meta.uid() == unsafe { libc::geteuid() }
                && meta.mode() & 0o777 == 0o600
                && meta.len() >= SIZE as u64,
            "unexpected shared memory owner, mode or size",
        )?;
        // SAFETY: the exclusive creator sized this POSIX memory object
        // before publishing its name. The mapping outlives the descriptor.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            region: NonNull::new(p.cast()).ok_or_else(|| io::Error::other("null mapping"))?,
            cut: None,
        })
    }

    fn ring(&self) -> &Shared {
        // SAFETY: the page-aligned, zero-initialized mapping covers Shared.
        // No pointer fields, invalid bit patterns or process-local locks.
        unsafe { self.region.as_ref() }
    }

    pub(super) fn register(&self, i: usize, birth: Birth) -> io::Result<()> {
        self.ring().register(i, Uuid::from_bytes(birth))
    }

    pub(super) fn push(&self, i: usize, bytes: &[u8]) -> io::Result<()> {
        let ring = self.ring();
        if let Some(cut) = self.cut.as_ref().filter(|_| i == 8 && bytes.len() >= 2) {
            let ticket = ring.reserve(i, bytes.len())?;
            let written = if cut.middle { bytes.len() / 2 } else { 0 };
            ring.write_cells(&ticket, &bytes[..written]);
            record(
                &cut.dir.join("cut.json"),
                &json!({"holder":ProcessId::current(),
                "start":ticket.start,"len":ticket.len,"written":written}),
            )?;
            // The external driver kills this exact holder. A late driver
            // must not mistake a completed write for a mid-write death.
            let deadline = Instant::now() + Duration::from_secs(45);
            while Instant::now() < deadline && cut.dir.is_dir() && !cut.dir.join("abort").exists() {
                thread::sleep(Duration::from_millis(20));
            }
            return Err(io::Error::other("interruption not delivered"));
        }
        ring.push(i, bytes)
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the last local owner drops the mapping exactly once.
        unsafe { libc::munmap(self.region.as_ptr().cast(), SIZE) };
    }
}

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

    fn write_cells(&self, ticket: &Ticket, bytes: &[u8]) {
        for (pos, &byte) in (ticket.start..).zip(bytes) {
            let tag = ((pos / N + 1) << 4) | ticket.seat;
            // A writer resuming after a wrap cannot replace a newer byte.
            // The new byte, owner and generation become visible together.
            self.data[pos % N].fetch_max(((tag as u16) << 8) | byte as u16, Relaxed);
        }
    }

    fn publish(&self, ticket: Ticket, bytes: &[u8]) -> io::Result<()> {
        require(ticket.len == bytes.len(), "wrong shared range")?;
        self.write_cells(&ticket, bytes);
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

// The final holder sets up the region. It can disappear once peers have
// attached. No new opener (even under the same uid) needs the name after
// this rendezvous, and output starts only after unlink.
pub struct Probe {
    dir: PathBuf,
    index: usize,
    watch: bool,
    scan: Option<&'static str>,
    mapping: Arc<Mapping>,
    last: Option<[usize; SLOTS]>,
}

impl Probe {
    pub fn attach(dir: &Path, plan: &Plan, i: usize, area: &Mutex<Area>) -> io::Result<Self> {
        let manager = i == plan.count() - 1;
        let deadline = Instant::now() + Duration::from_secs(30);
        let wait = |p: &Path| -> io::Result<()> {
            while !p.is_file() {
                require(
                    Instant::now() < deadline && !dir.join("abort").exists() && dir.is_dir(),
                    "shared attachment interrupted",
                )?;
                thread::sleep(Duration::from_millis(20));
            }
            Ok(())
        };
        let open = dir.join("mapping-ready");
        let guard = if manager {
            let name = Name::create(plan.run)?;
            record(&open, &ProcessId::current())?;
            Some(name)
        } else {
            wait(&open)?;
            None
        };
        let mut mapping = Mapping::open(plan.run)?;
        let middle = dir.join("cut-writing").is_file();
        let interrupt = middle || dir.join("cut-reserved").is_file();
        mapping.cut = interrupt.then(|| Cut {
            dir: dir.to_path_buf(),
            middle,
        });
        let mapping = Arc::new(mapping);
        let attached = |n| dir.join(format!("attached-{n}"));
        record(&attached(i), &ProcessId::current())?;
        let unlinked = dir.join("unlinked");
        if let Some(name) = guard {
            for n in 0..plan.count() {
                wait(&attached(n))?;
                let path = dir.join(format!("result-{n}.json"));
                wait(&path)?;
                let peer: spawn::RelayResult = read(&path)?;
                require(
                    peer.started == Some(read(&attached(n))?),
                    "wrong shared holder",
                )?;
            }
            name.unlink()?;
            record(&unlinked, &true)?;
        } else {
            wait(&unlinked)?;
        }
        area.lock().unwrap().shared = Some(mapping.clone());
        let scan = if !plan.by_seat || i == (if interrupt { 9 } else { 8 }) {
            Some("scan")
        } else if i == 0 {
            Some("rescan")
        } else {
            None
        };
        Ok(Self {
            dir: dir.to_owned(),
            index: i,
            watch: manager || scan.is_some(),
            scan,
            mapping,
            last: None,
        })
    }

    pub fn poll(&mut self) -> io::Result<()> {
        if !self.watch {
            return Ok(());
        }
        let ring = self.mapping.ring();
        let counts = ring.counts();
        if self.last != Some(counts) {
            record(
                &self.dir.join(format!("progress-{}.json", self.index)),
                &json!({"holder":ProcessId::current(),"counts":counts}),
            )?;
            self.last = Some(counts);
        }
        if let Some(scan) = self.scan.filter(|s| self.dir.join(s).is_file()) {
            let start = Instant::now();
            let rows = match ring.snapshot() {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && self.mapping.cut.is_some() => {
                    record(
                        &self.dir.join(format!("{scan}.json")),
                        &json!({"holder":ProcessId::current(),"status":"blocked",
                                "issued":ring.next.load(Acquire),"published":counts.iter().sum::<usize>()}),
                    )?;
                    self.scan = None;
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                other => other?,
            };
            let elapsed = start.elapsed().as_micros();
            record(
                &self.dir.join(format!("{scan}.json")),
                &json!({"holder":ProcessId::current(),"mapped_bytes":SIZE,"seats":rows,"scan_us":elapsed}),
            )?;
            self.scan = None;
        }
        Ok(())
    }
}

pub(super) fn emit(out: &mut impl Write, seat: usize, step: usize) -> io::Result<()> {
    let together = (7..=8).contains(&seat) && Path::new("probe-concurrent").is_file();
    if step != (if together { 7 } else { seat }) {
        return Ok(());
    }
    let mut bytes = vec![b'a' + seat as u8; SEAT];
    if seat == 0 {
        bytes[SEAT - 7..].copy_from_slice(b"\x1b[38;5;");
    }
    out.write_all(b"~")?;
    if together {
        out.write_all(&bytes[..SEAT / 2])?;
        out.flush()?;
        let deadline = Instant::now() + Duration::from_secs(45);
        while !Path::new("load-8").is_file() {
            require(Instant::now() < deadline, "shared workload gate")?;
            thread::sleep(Duration::from_millis(5));
        }
        out.write_all(&bytes[SEAT / 2..])?;
    } else {
        out.write_all(&bytes)?;
    }
    out.write_all(b"|")?;
    out.flush()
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
    fn shared_limits_reject_the_burst_before_a_generation_or_seat_overflow() {
        let r = Ring::<1>::empty();
        r.register(0, Uuid::new_v4()).unwrap();
        assert!(r.reserve(0, SEAT + 1).is_err());
        assert_eq!(r.next.load(Acquire), 0);
        for i in 1..=15 {
            r.push(0, &[i]).unwrap();
        }
        assert!(r.push(0, &[16]).is_err());
        let row = &r.snapshot().unwrap()[0];
        assert_eq!((row.read, row.pending), (15, 1));
        assert_eq!(row.digest, format!("{:x}", Sha256::digest([15u8])));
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
