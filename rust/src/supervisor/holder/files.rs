//! The files of the output that is not in memory (BT-003 FR-88). They are
//! of use only as long as this process lives: when it is gone, so is the
//! PTY. So nothing here is forced to the disk, and the proof of what was
//! written stays in memory. Never an image, and never one that is being read
//! (FR-89): both are lifted out before.
use super::*;
use crate::split::{free_space, EASED_FROM, SHORT_BELOW};
use crate::supervisor::output::{File as Part, Keep, Work};
use std::collections::HashMap;

pub(super) const DIR: &str = "output";
/// After a failure. Memory has to do until then.
const AGAIN: Duration = Duration::from_secs(5);
/// The reader of the PTY waits this long for a slow disk before anything is
/// given up, and then not again until the disk has answered.
const PATIENCE: Duration = Duration::from_secs(2);
/// So often a file is tried, within that time.
const READS: u32 = 10;

pub(super) struct Files {
    dir: PathBuf,
    proofs: Mutex<HashMap<Part, [u8; 32]>>,
    /// What the disk does instead, or before.
    #[cfg(test)]
    fault: Mutex<Option<tests::Fault>>,
}
impl Files {
    pub(super) fn new(seat: &Path) -> Self {
        Self {
            dir: seat.join(DIR),
            proofs: Mutex::default(),
            #[cfg(test)]
            fault: Mutex::default(),
        }
    }
    #[cfg(test)]
    fn fault(&self, act: &str) -> io::Result<()> {
        let fault = self.fault.lock().unwrap().clone();
        fault.map_or(Ok(()), |fault| fault(act))
    }
    fn path(&self, part: Part) -> PathBuf {
        self.dir.join(format!("{:016x}-{}", part.at, part.attempt))
    }
    fn write(&self, part: Part, bytes: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        self.fault("write")?;
        placement::directory(&self.dir)?;
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(self.path(part))?.write_all(bytes)?;
        let proof = Sha256::digest(bytes).into();
        self.proofs.lock().unwrap().insert(part, proof);
        Ok(())
    }
    /// What was written there, or nothing. A file that is there but cannot
    /// be read for the moment is tried again.
    pub(super) fn read(&self, part: Part) -> Option<Vec<u8>> {
        let proof = self.proofs.lock().unwrap().get(&part).copied()?;
        let mut tries = 1;
        let bytes = loop {
            match self.read_once(part) {
                Ok(bytes) => break bytes,
                Err(e) if e.kind() == io::ErrorKind::NotFound || tries == READS => return None,
                Err(_) => thread::sleep(PATIENCE / READS),
            }
            tries += 1;
        };
        (<[u8; 32]>::from(Sha256::digest(&bytes)) == proof).then_some(bytes)
    }
    fn read_once(&self, part: Part) -> io::Result<Vec<u8>> {
        #[cfg(test)]
        self.fault("read")?;
        let mut bytes = vec![];
        File::open(self.path(part))?
            .take(LIMITS.part as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }
    /// Whether it is gone.
    fn remove(&self, part: Part) -> bool {
        self.proofs.lock().unwrap().remove(&part);
        #[cfg(test)]
        if self.fault("remove").is_err() {
            return false;
        }
        match fs::remove_file(self.path(part)) {
            Ok(()) => true,
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        }
    }
}

/// One thread does all the writing, without the lock of the output.
pub(super) fn serve(kept: Arc<Kept>) -> io::Result<()> {
    thread::Builder::new()
        .name("holder-files".into())
        .spawn(move || {
            // Too little room on the volume, as for the histories (FR-57).
            let mut short = false;
            // When files that could not be removed are tried again: something
            // else holds them open, perhaps.
            let mut again: Option<Instant> = None;
            loop {
                let mut output = kept.output.lock().unwrap();
                let work = loop {
                    if again.is_some_and(|again| again <= Instant::now()) {
                        output.again();
                        again = None;
                    }
                    if again.is_none() && output.stuck() {
                        again = Some(Instant::now() + AGAIN);
                    }
                    if let Some(work) = output.work() {
                        break work;
                    }
                    output = match again {
                        None => kept.grown.wait(output).unwrap(),
                        Some(again) => {
                            let rest = again.saturating_duration_since(Instant::now());
                            kept.grown.wait_timeout(output, rest).unwrap().0
                        }
                    };
                };
                drop(output);
                match work {
                    Work::Remove(part) => {
                        let done = kept.files.remove(part);
                        kept.output.lock().unwrap().cleared(part, done);
                    }
                    Work::Write(part, bytes) => {
                        let least = if short { EASED_FROM } else { SHORT_BELOW };
                        let area = kept.files.dir.parent().unwrap();
                        short = free_space(area).is_some_and(|free| free < least);
                        let done = !short && kept.files.write(part, &bytes).is_ok();
                        drop(bytes);
                        kept.output.lock().unwrap().wrote(part, done);
                        kept.grown.notify_all();
                        if !done {
                            thread::sleep(AGAIN);
                        }
                    }
                }
            }
        })
        .map(drop)
}

impl Kept {
    /// What was read from the PTY. The reader goes on whatever the files do.
    pub(super) fn push(&self, read: &[u8]) {
        let until = Instant::now() + PATIENCE;
        let mut output = self.output.lock().unwrap();
        while output.crowded() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                output.stall();
                break;
            }
            output = self.grown.wait_timeout(output, left).unwrap().0;
        }
        output.push(read);
        drop(output);
        self.grown.notify_all();
    }
    pub(super) fn keep(&self, keep: Keep) {
        self.output.lock().unwrap().keep(keep);
        self.grown.notify_all();
    }
    pub(super) fn saved(&self, raw: u64, out: u64) -> bool {
        let done = self.output.lock().unwrap().saved(raw, out);
        self.grown.notify_all();
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::output::{Limits, Next};

    pub(super) type Fault = Arc<dyn Fn(&str) -> io::Result<()> + Send + Sync>;

    const SMALL: Limits = Limits {
        memory: 1000,
        disk: 5000,
        part: 100,
        spacing: 0,
    };

    struct Rig(Arc<Kept>, PathBuf);
    impl Rig {
        fn new() -> Self {
            let seat = std::env::temp_dir().join(format!("bt-files-{}", Uuid::new_v4()));
            fs::create_dir(&seat).unwrap();
            let kept = Arc::new(Kept {
                output: Mutex::new(Output::new([7; 16], 0, SMALL, Keep::Disk)),
                grown: Condvar::new(),
                files: Files::new(&seat),
                alone: Mutex::default(),
            });
            serve(kept.clone()).unwrap();
            Self(kept, seat)
        }
        fn disk(&self, fault: impl Fn(&str) -> io::Result<()> + Send + Sync + 'static) {
            *self.0.files.fault.lock().unwrap() = Some(Arc::new(fault));
        }
        fn files(&self) -> Vec<PathBuf> {
            let there = fs::read_dir(self.1.join(DIR)).into_iter().flatten();
            let mut there: Vec<_> = there.map(|e| e.unwrap().path()).collect();
            there.sort();
            there
        }
        fn push(&self, n: usize) {
            for _ in 0..n / 100 {
                self.0.push(&[b'x'; 100]);
            }
        }
        /// Until the thread has nothing more to do.
        fn wait(&self, what: &str, done: impl Fn(&Self) -> bool) {
            let until = Instant::now() + Duration::from_secs(20);
            while !done(self) {
                assert!(
                    Instant::now() < until,
                    "{what}: {:?}, {} lost",
                    self.files().len(),
                    self.lost()
                );
                thread::sleep(Duration::from_millis(5));
            }
        }
        /// A host takes everything, and saves it.
        fn take(&self) -> usize {
            let mut last = None;
            let mut taken = 0;
            loop {
                let mut output = self.0.output.lock().unwrap();
                match output.next(1000) {
                    Next::Chunk(chunk) => {
                        taken += chunk.bytes.len();
                        last = Some((chunk.after.raw, chunk.after.out));
                    }
                    Next::Fetch(at) => {
                        drop(output);
                        let bytes = self.0.files.read(at);
                        self.0.output.lock().unwrap().fetched(at, bytes);
                    }
                    Next::Nothing => break,
                }
            }
            let (raw, out) = last.unwrap();
            assert!(self.0.saved(raw, out));
            taken
        }
        fn lost(&self) -> u64 {
            self.0.output.lock().unwrap().lost()
        }
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            *self.0.files.fault.lock().unwrap() = None;
            let _ = fs::remove_dir_all(&self.1);
        }
    }

    /// The disk does not answer `act` until the sender is dropped.
    fn hang(rig: &Rig, act: &'static str) -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
        let (go, held) = mpsc::channel::<()>();
        let (tell, reached) = mpsc::channel();
        let held = Mutex::new((held, tell));
        rig.disk(move |what| {
            if what == act {
                let held = held.lock().unwrap();
                let _ = held.1.send(());
                let _ = held.0.recv();
            }
            Ok(())
        });
        (go, reached)
    }

    /// Neither a write nor a removal that takes long ends the use of files
    /// (the audit of #381).
    #[test]
    fn a_disk_that_hangs_holds_the_reader_up_once_and_is_used_again() {
        for act in ["write", "remove"] {
            let rig = Rig::new();
            let mut there = 0;
            if act == "remove" {
                rig.push(3000);
                rig.wait("no files", |r| r.files().len() >= 28);
                there = 3000;
            }
            let (go, reached) = hang(&rig, act);
            if act == "remove" {
                assert_eq!(rig.take(), there);
            }
            let start = Instant::now();
            rig.push(3000);
            let waited = start.elapsed();
            reached.try_recv().unwrap();
            assert!(
                waited >= PATIENCE && waited < PATIENCE * 2,
                "{act} {waited:?}"
            );
            let lost = rig.lost();
            assert!(lost >= 2000 && lost < 3000, "{act} {lost}");
            drop(go);
            rig.take();
            rig.wait("files stay", |r| {
                r.files().is_empty() && !r.0.output.lock().unwrap().stalled()
            });
            let lost = rig.lost();
            rig.push(3000);
            rig.wait("no files after that", |r| r.files().len() >= 28);
            assert_eq!((rig.take(), rig.lost()), (3000, lost), "{act}");
        }
    }

    #[test]
    fn only_what_was_written_is_read_and_a_passing_error_costs_nothing() {
        let rig = Rig::new();
        rig.push(3000);
        rig.wait("no files", |r| r.files().len() >= 28);
        let part = |at| {
            let attempt = at / 100;
            Part { at, attempt }
        };
        let read = |at| rig.0.files.read(part(at));
        assert_eq!(read(100), Some(vec![b'x'; 100]));
        fs::write(&rig.files()[1], [[b'x'; 99].as_slice(), b"y"].concat()).unwrap();
        assert_eq!(read(100), None);
        fs::write(&rig.files()[2], [b'x'; 101]).unwrap();
        assert_eq!(read(200), None);
        fs::remove_file(&rig.files()[3]).unwrap();
        assert_eq!(read(300), None);
        assert_eq!(read(12_345), None);
        let tries = AtomicU64::new(0);
        rig.disk(move |act| match act {
            "read" if tries.fetch_add(1, Ordering::SeqCst) < 3 => {
                Err(io::Error::other("held by something else"))
            }
            _ => Ok(()),
        });
        assert_eq!(read(400), Some(vec![b'x'; 100]));
        rig.disk(|_| Err(io::Error::other("no disk")));
        assert_eq!(read(400), None);
    }

    /// A chunk that needs many files from a slow disk: the host hears from
    /// the holder in between, and gets it.
    #[test]
    fn a_long_string_in_slow_files_arrives() {
        let rig = Rig::new();
        rig.0.push(b"\x1b]52;c;");
        rig.push(3000);
        rig.0.push(b"\x07after");
        rig.wait("no files", |r| r.files().len() >= 28);
        rig.disk(|act| {
            if act == "read" {
                thread::sleep(Duration::from_millis(50));
            }
            Ok(())
        });
        let mut silent = 0;
        let chunk = loop {
            let start = Instant::now();
            let message = rig
                .0
                .message(Duration::from_millis(200), || Ok(()))
                .unwrap();
            assert!(start.elapsed() < Duration::from_secs(1));
            match message.chunk {
                Some(chunk) => break chunk,
                None => silent += 1,
            }
            assert!(silent < 100);
        };
        assert!(silent >= 3, "{silent}");
        assert_eq!(chunk.bytes.len(), 3000 + 7 + 6);
        assert!(chunk.loss.is_none());
    }

    /// The second audit of #381: the removal is slow only when it is tried
    /// again.
    #[test]
    fn a_slow_second_removal_does_not_end_the_use_of_files() {
        let rig = Rig::new();
        rig.push(3000);
        rig.wait("no files", |r| r.files().len() >= 28);
        rig.disk(|act| match act {
            "remove" => Err(io::Error::other("held by something else")),
            _ => Ok(()),
        });
        rig.take();
        rig.wait("not tried", |r| {
            let output = r.0.output.lock().unwrap();
            output.stuck() && !output.crowded()
        });
        thread::sleep(Duration::from_millis(200));
        let (go, reached) = hang(&rig, "remove");
        reached.recv_timeout(Duration::from_secs(20)).unwrap();
        rig.push(3000);
        assert!(rig.lost() > 0);
        drop(go);
        rig.take();
        rig.wait("files stay", |r| {
            r.files().is_empty() && !r.0.output.lock().unwrap().stalled()
        });
        let lost = rig.lost();
        rig.push(3000);
        rig.wait("no files after that", |r| r.files().len() >= 28);
        assert_eq!((rig.take(), rig.lost()), (3000, lost));
    }

    /// The same audit: a write fails, then the removal of what it left, and
    /// then the part is written.
    #[test]
    fn a_removal_that_is_tried_again_hits_no_later_file() {
        let rig = Rig::new();
        let (writes, removals) = (AtomicU64::new(0), AtomicU64::new(0));
        rig.disk(move |act| match act {
            "write" if writes.fetch_add(1, Ordering::SeqCst) == 0 => Err(io::Error::other("away")),
            "remove" if removals.fetch_add(1, Ordering::SeqCst) == 0 => {
                Err(io::Error::other("away"))
            }
            _ => Ok(()),
        });
        rig.push(900);
        rig.wait("no files", |r| r.files().len() >= 7);
        rig.wait("not tried again", |r| !r.0.output.lock().unwrap().stuck());
        thread::sleep(Duration::from_millis(200));
        assert_eq!((rig.take(), rig.lost()), (900, 0));
    }

    #[test]
    fn a_file_that_cannot_be_removed_is_tried_again() {
        let rig = Rig::new();
        rig.push(3000);
        rig.wait("no files", |r| r.files().len() >= 28);
        rig.disk(|act| match act {
            "remove" => Err(io::Error::other("held by something else")),
            _ => Ok(()),
        });
        rig.take();
        thread::sleep(Duration::from_millis(200));
        assert!(rig.files().len() >= 28);
        *rig.0.files.fault.lock().unwrap() = None;
        rig.wait("files stay", |r| r.files().is_empty());
    }
}
