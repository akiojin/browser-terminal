//! The files of the output that is not in memory (BT-003 FR-88). They are
//! of use only as long as this process lives: when it is gone, so is the
//! PTY. So nothing here is forced to the disk, and the proof of what was
//! written stays in memory. Never an image, and never one that is being read
//! (FR-89): both are lifted out before.
use super::*;
use crate::split::{free_space, EASED_FROM, SHORT_BELOW};
use crate::supervisor::output::{Keep, Work};
use std::collections::HashMap;

pub(super) const DIR: &str = "output";
/// After a failure. Memory has to do until then.
const AGAIN: Duration = Duration::from_secs(5);
/// The reader of the PTY waits this long for a slow disk before anything is
/// given up, and then not again until the disk has answered.
const PATIENCE: Duration = Duration::from_secs(2);

pub(super) struct Files {
    dir: PathBuf,
    proofs: Mutex<HashMap<u64, [u8; 32]>>,
}
impl Files {
    pub(super) fn new(seat: &Path) -> Self {
        Self {
            dir: seat.join(DIR),
            proofs: Mutex::default(),
        }
    }
    fn path(&self, at: u64) -> PathBuf {
        self.dir.join(format!("{at:016x}"))
    }
    fn write(&self, at: u64, bytes: &[u8]) -> io::Result<()> {
        placement::directory(&self.dir)?;
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(self.path(at))?.write_all(bytes)?;
        let proof = Sha256::digest(bytes).into();
        self.proofs.lock().unwrap().insert(at, proof);
        Ok(())
    }
    /// What was written there, or nothing.
    pub(super) fn read(&self, at: u64) -> Option<Vec<u8>> {
        let proof = self.proofs.lock().unwrap().get(&at).copied()?;
        let mut bytes = vec![];
        File::open(self.path(at))
            .ok()?
            .take(LIMITS.part as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (<[u8; 32]>::from(Sha256::digest(&bytes)) == proof).then_some(bytes)
    }
    fn remove(&self, at: u64) {
        self.proofs.lock().unwrap().remove(&at);
        let _ = fs::remove_file(self.path(at));
    }
}

/// One thread does all the writing, without the lock of the output.
pub(super) fn serve(kept: Arc<Kept>) -> io::Result<()> {
    thread::Builder::new()
        .name("holder-files".into())
        .spawn(move || {
            // Too little room on the volume, as for the histories (FR-57).
            let mut short = false;
            loop {
                let mut output = kept.output.lock().unwrap();
                let work = loop {
                    match output.work() {
                        Some(work) => break work,
                        None => output = kept.grown.wait(output).unwrap(),
                    }
                };
                drop(output);
                match work {
                    Work::Remove(at) => kept.files.remove(at),
                    Work::Write(at, bytes) => {
                        let least = if short { EASED_FROM } else { SHORT_BELOW };
                        let area = kept.files.dir.parent().unwrap();
                        short = free_space(area).is_some_and(|free| free < least);
                        let done = !short && kept.files.write(at, &bytes).is_ok();
                        drop(bytes);
                        kept.output.lock().unwrap().wrote(at, done);
                        kept.grown.notify_all();
                        if !done {
                            thread::sleep(AGAIN);
                            kept.output.lock().unwrap().retry();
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
