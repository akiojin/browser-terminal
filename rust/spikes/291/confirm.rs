//! One finite PTY prefix, one independent store. The authenticated lab
//! link carries positions and a witness, never a path or an input command.
use super::*;
use browser_terminal::{
    split::{
        self,
        recovery::{Batch, History, Saving, Seat},
        OpenSave, Snapshot, Writer,
    },
    supervisor::replay::{Decoder, Point},
};
use std::{
    os::unix::fs::{DirBuilderExt, MetadataExt},
    sync::Arc,
};

type Ack = ([u8; 16], u64, u64);
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Offer {
    pending: Option<Point>,
    position: Ack,
    witness: [u8; 32],
}
#[derive(Default)]
pub(super) struct Queue {
    bytes: Vec<u8>,
    frozen: Option<Offer>,
}
impl Queue {
    pub(super) fn push(&mut self, b: &[u8]) {
        if self.frozen.is_none() && self.bytes.len() < 16384 {
            self.bytes
                .extend_from_slice(&b[..b.len().min(16384 - self.bytes.len())]);
        }
    }
    pub(super) fn offer(&mut self, birth: [u8; 16]) -> io::Result<Offer> {
        if self.frozen.is_none() {
            require(self.bytes.len() < 16384, "oversized probe")?;
            let mut decoder = Decoder::new(birth, 0);
            decoder.feed(0, &self.bytes)?;
            let p = decoder
                .checkpoint()
                .ok_or_else(|| io::Error::other("partial control"))?;
            self.frozen = Some(Offer {
                position: (birth, p.raw, p.out),
                witness: p.witness(),
                pending: Some(p),
            });
            self.bytes = vec![];
        }
        Ok(self.frozen.as_ref().unwrap().clone())
    }
    pub(super) fn accept(&mut self, ack: Option<Ack>) -> io::Result<bool> {
        let f = self
            .frozen
            .as_mut()
            .ok_or_else(|| io::Error::other("no offer"))?;
        if let Some(ack) = ack {
            require(f.position == ack, "wrong receipt")?;
            f.pending = None;
        }
        Ok(f.pending.is_none())
    }
}

const PREFIX: &[u8] = b"earlier history\n";
fn save(h: &History, bytes: &[u8], from: u64) -> io::Result<()> {
    let row = OpenSave {
        binding: None,
        profile: None,
        pinned: false,
        color: None,
        untouched: false,
        id: h.live.id.clone(),
        name: "probe".into(),
        user_name: None,
        subtitle: None,
        lock: None,
        cwd: "/work".into(),
        created_at: "2026-12-04T10:00:00.000+09:00".into(),
        alive: true,
        start: 0,
        from,
        bytes: bytes.to_vec(),
        alt_entry: None,
        held_end: None,
        marks: vec![],
        adopt: None,
    };
    Writer::new(&h.store, None, Arc::default()).save(&Snapshot {
        open: vec![row],
        ..Default::default()
    })?;
    Ok(())
}

fn private(path: &Path, dir: bool) -> io::Result<()> {
    let m = fs::symlink_metadata(path)?;
    require(
        m.uid() == unsafe { libc::geteuid() }
            && if dir {
                m.is_dir() && m.mode() & 0o777 == 0o700
            } else {
                m.is_file() && m.nlink() == 1 && m.mode() & 0o777 == 0o600
            },
        "unprotected recovery record",
    )
}
static RETIRED: OnceLock<(Uuid, [u8; 32])> = OnceLock::new();

fn paths(dir: &Path, id: Uuid) -> io::Result<(PathBuf, PathBuf)> {
    let root = dir.join("confirm");
    let records = root.join("records");
    private(&root, true)?;
    private(&records, true)?;
    let file = records.join(format!("{id}.json"));
    private(&file, false)?;
    Ok((root, file))
}

fn remove_matching(file: &Path, hash: &[u8; 32]) -> io::Result<()> {
    private(file, false)?;
    require(
        Sha256::digest(fs::read(file)?)[..] == hash[..],
        "record changed",
    )?;
    fs::remove_file(file)
}

pub(super) fn retire(dir: &Path) {
    // Explicit quit only, and only the exact trial record attested by
    // the current holder. Never sweep another trial's files.
    if let Some((id, hash)) = RETIRED.get() {
        if let Ok((_, file)) = paths(dir, *id) {
            if let Err(e) = remove_matching(&file, hash) {
                eprintln!("comparison: record retained: {e}");
            }
        }
    }
}
pub(super) fn receive(s: &mut os::Link, dir: &Path, hello: &Hello, row: &Value) -> io::Result<()> {
    let stage = fs::read_to_string(dir.join("probe-confirm"))?;
    let offer: Offer = frame(s)?;
    let (birth, raw, out) = offer.position;
    let id = Uuid::from_bytes(birth);
    require(json!(id) == row["seats"][0]["birth"], "wrong PTY")?;
    let root = dir.join("confirm");
    let boot = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .output()?;
    let boot =
        Uuid::parse_str(String::from_utf8_lossy(&boot.stdout).trim()).map_err(io::Error::other)?;
    let h = History {
        store: root.join("sessions.json"),
        records: root.join("records"),
        saving: Saving::Enabled,
        live: Seat {
            area: *hello.run.as_bytes(),
            boot: *boot.as_bytes(),
            holder: hello.holder,
            id: "probe".into(),
            birth,
            assignment: json!(0),
            launch_revision: None,
            lock_revision: None,
            history_start: PREFIX.len() as u64,
        },
    };
    let before = Decoder::new(birth, 0).checkpoint().unwrap();
    if stage == "append" {
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        fs::DirBuilder::new().mode(0o700).create(&h.records)?;
        save(&h, PREFIX, 0)?;
        h.initialize(&before)?;
    }
    let (_, path) = paths(dir, id)?;
    let mut ack = None;
    if let Some(after) = offer.pending {
        after.verify(birth)?;
        require(
            after.witness() == offer.witness && (after.raw, after.out) == (raw, out),
            "wrong point",
        )?;
        let bytes = after.suffix(&before)?;
        let batch = Batch {
            before: &before,
            after: &after,
            bytes,
            proof: before.proof(0, bytes),
        };
        let remaining = h.remaining(&batch)?;
        match stage.as_str() {
            "append" => {
                require(remaining == bytes, "unexpected overlap")?;
                let mut f = fs::OpenOptions::new()
                    .append(true)
                    .open(split::history_dir(&h.store).join("open-probe.log"))?;
                f.write_all(remaining)?;
                f.sync_all()?;
            }
            "index" => {
                require(
                    remaining.is_empty() && h.confirm(&batch).is_err(),
                    "premature receipt",
                )?;
                save(&h, bytes, h.live.history_start)?;
            }
            "record" | "notify" => {
                require(remaining.is_empty(), "missing append")?;
                let receipt = h.confirm(&batch)?;
                if stage == "notify" {
                    ack = Some((receipt.birth, receipt.raw, receipt.out));
                }
            }
            _ => return Err(io::Error::other("expected a released prefix")),
        }
    } else {
        require(stage == "resume", "early release")?;
        let p = h.resume(offer.witness)?;
        require((p.raw, p.out) == (raw, out), "wrong resume position")?;
        RETIRED
            .set((id, Sha256::digest(fs::read(path)?).into()))
            .map_err(|_| io::Error::other("duplicate resume"))?;
    }
    write_frame(s, &ack)?;
    let released: bool = frame(s)?;
    require(
        released == matches!(stage.as_str(), "notify" | "resume"),
        "receipt not observed",
    )?;
    record(
        &dir.join(format!("checkpoint-{}.json", hello.owner.pid)),
        &json!({"stage":stage,"out":out,"released":released}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
    #[test]
    fn wrong_receipt_keeps_the_whole_prefix() {
        let mut q = Queue::default();
        q.push(b"one");
        let offer = q.offer([7; 16]).unwrap();
        for bad in [([0; 16], 3, 3), ([7; 16], 4, 3), ([7; 16], 3, 4)] {
            assert!(q.accept(Some(bad)).is_err());
            assert_eq!(q.offer([7; 16]).unwrap().pending.unwrap().tail, b"one");
        }
        assert!(q.accept(Some(offer.position)).unwrap());
        assert!(q.offer([7; 16]).unwrap().pending.is_none());
    }
    #[test]
    fn refuse_links_other_permissions_and_modified_cleanup_targets() {
        let root = env::temp_dir().join(Uuid::new_v4().to_string());
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let p = root.join("record");
        let other = root.join("other");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&p)
            .unwrap();
        private(&p, false).unwrap();
        symlink(&p, &other).unwrap();
        assert!(private(&other, false).is_err());
        fs::remove_file(&other).unwrap();
        fs::hard_link(&p, &other).unwrap();
        assert!(private(&p, false).is_err());
        fs::remove_file(&other).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(private(&p, false).is_err());
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        let hash = Sha256::digest(b"").into();
        fs::write(&p, b"replacement").unwrap();
        assert!(remove_matching(&p, &hash).is_err());
        assert_eq!(fs::read(&p).unwrap(), b"replacement");
        fs::remove_dir_all(root).unwrap();
    }
}
