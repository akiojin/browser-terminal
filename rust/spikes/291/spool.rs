//! BT-003 FR-88. File budget and stopped-saving controls, test build only.
use super::replay::{Birth, Decoder, Memory};
use crate::split::recovery::Saving;
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;
const M: usize = 1 << 20;
const SEAT: usize = 64 * M;
const AREA: usize = 256 * M;

#[path = "spool_test.rs"]
mod tests;

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};

struct Part {
    id: Birth,
    start: usize,
    len: usize,
    path: PathBuf,
    digest: [u8; 32],
}
fn ensure(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::other("spool hold"))
    }
}
impl Part {
    fn bytes(&self) -> io::Result<Vec<u8>> {
        let m = fs::symlink_metadata(&self.path)?;
        ensure(
            m.is_file()
                && m.nlink() == 1
                && m.mode() & 0o777 == 0o600
                && m.len() == self.len as u64,
        )?;
        let mut f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)?;
        let mut b = vec![0; self.len];
        f.read_exact(&mut b)?;
        ensure(Sha256::digest(&b)[..] == self.digest[..])?;
        Ok(b)
    }
}

#[derive(PartialEq, Debug)]
struct Offer {
    id: Birth,
    start: usize,
    end: usize,
    digest: [u8; 32],
}
struct Source {
    decoder: Decoder,
    raw: u64,
    end: usize,
}
struct Spool {
    dir: PathBuf,
    policy: Saving,
    parts: VecDeque<Part>,
    sources: BTreeMap<Birth, Source>,
    lost: Vec<(Birth, usize, usize)>,
    memory: Memory,
    memory_base: BTreeMap<Birth, usize>,
}
impl Spool {
    fn new(root: &Path, policy: Saving) -> io::Result<Self> {
        let dir = root.join("unsaved");
        if policy == Saving::Enabled {
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
        }
        Ok(Self {
            dir,
            policy,
            parts: VecDeque::new(),
            sources: BTreeMap::new(),
            lost: vec![],
            memory: Memory::default(),
            memory_base: BTreeMap::new(),
        })
    }
    fn feed(&mut self, id: Birth, raw: &[u8]) -> io::Result<()> {
        let s = self.sources.entry(id).or_insert_with(|| Source {
            decoder: Decoder::new(id, 0),
            raw: 0,
            end: 0,
        });
        let cooked = s.decoder.feed(s.raw, raw)?;
        s.raw += raw.len() as u64;
        let mut start = s.end;
        s.end += cooked.len();
        for bytes in cooked.chunks(M) {
            if self.policy == Saving::Enabled && self.append(id, start, bytes).is_err() {
                // Protect already published files. Never acknowledge the old
                // generation after a failed write, even on a later retry.
                self.policy = Saving::Stopped;
            }
            if self.policy != Saving::Enabled {
                self.memory_base.entry(id).or_insert(start);
                self.memory.push(id, bytes);
            }
            start += bytes.len();
        }
        Ok(())
    }
    fn losses(&self) -> Vec<(Birth, usize, usize)> {
        let mut all = self.lost.clone();
        for (&id, &from) in &self.memory_base {
            let n = self.memory.lost(id) as usize;
            if n > 0 {
                all.push((id, from, from + n));
            }
        }
        all
    }
    fn check_dir(&self) -> io::Result<()> {
        let m = fs::symlink_metadata(&self.dir)?;
        // SAFETY: geteuid takes no arguments or caller-owned memory.
        ensure(m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o777 == 0o700)
    }
    fn trim(&mut self, id: Option<Birth>, limit: usize) -> io::Result<()> {
        let fits = |p: &&Part| id.is_none_or(|key| p.id == key);
        let mut extra = self
            .parts
            .iter()
            .filter(fits)
            .map(|p| p.len)
            .sum::<usize>()
            .saturating_sub(limit);
        while extra > 0 {
            let i = self.parts.iter().position(|p| fits(&p)).unwrap();
            let p = &mut self.parts[i];
            let n = extra.min(p.len);
            let (key, at) = (p.id, p.start);
            if n == p.len {
                fs::remove_file(&p.path)?;
                self.parts.remove(i);
            } else {
                // Never create a second on-disk copy of the retained suffix.
                let bytes = p.bytes()?;
                let suffix = &bytes[n..];
                let mut f = fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&p.path)?;
                f.write_all(suffix)?;
                f.set_len(suffix.len() as u64)?;
                p.start += n;
                p.len -= n;
                p.digest = Sha256::digest(suffix).into();
            }
            extra -= n;
            if let Some(last) = self.lost.iter_mut().rev().find(|r| r.0 == key && r.2 == at) {
                last.2 += n;
            } else {
                self.lost.push((key, at, at + n));
            }
        }
        Ok(())
    }
    fn append(&mut self, id: Birth, start: usize, bytes: &[u8]) -> io::Result<()> {
        self.check_dir()?;
        self.trim(Some(id), SEAT - bytes.len())?;
        self.trim(None, AREA - bytes.len())?;
        let path = self.dir.join(Uuid::new_v4().to_string());
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        if let Err(e) = file.write_all(bytes) {
            let _ = fs::remove_file(path);
            return Err(e);
        }
        self.parts.push_back(Part {
            id,
            start,
            len: bytes.len(),
            path,
            digest: Sha256::digest(bytes).into(),
        });
        Ok(())
    }
    fn offer(&self, id: Birth) -> io::Result<Offer> {
        ensure(self.policy == Saving::Enabled)?;
        ensure(
            self.sources
                .get(&id)
                .and_then(|s| s.decoder.checkpoint())
                .is_some(),
        )?;
        self.check_dir()?;
        let mut parts = self.parts.iter().filter(|p| p.id == id).peekable();
        let start = parts
            .peek()
            .ok_or_else(|| io::Error::other("no pending output"))?
            .start;
        let mut end = start;
        let mut hasher = Sha256::new();
        for p in parts {
            ensure(p.start == end)?;
            hasher.update(p.digest);
            end += p.len;
        }
        Ok(Offer {
            id,
            start,
            end,
            digest: hasher.finalize().into(),
        })
    }
    fn first(&self, t: &Offer) -> io::Result<Vec<u8>> {
        ensure(&self.offer(t.id)? == t)?;
        self.parts.iter().find(|p| p.id == t.id).unwrap().bytes()
    }
    fn read(&self, t: &Offer) -> io::Result<Vec<u8>> {
        ensure(&self.offer(t.id)? == t)?;
        let mut buf = Vec::with_capacity(t.end - t.start);
        for p in self.parts.iter().filter(|p| p.id == t.id) {
            buf.extend(p.bytes()?);
        }
        Ok(buf)
    }
    fn confirm(&mut self, t: &Offer) -> io::Result<()> {
        ensure(&self.offer(t.id)? == t)?;
        for p in self.parts.iter().filter(|p| p.id == t.id) {
            p.bytes()?;
        }
        while let Some(i) = self.parts.iter().position(|p| p.id == t.id) {
            fs::remove_file(&self.parts[i].path)?;
            self.parts.remove(i);
        }
        Ok(())
    }
}
