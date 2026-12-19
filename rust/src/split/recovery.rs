//! BT-003 FR-87, history portion of recovery v1. The data writer serializes
//! these checks with the ordinary split-store save. Both PTY layouts and
//! both image extractors can supply a converted interval with two points.
//! This does not attest process liveness, grant input or replace the
//! terminal-state record. Only the lab and tests compile this module.

use super::{
    file_name, history_dir, index_path, load_index, open_history, sha256_hex, FORMAT, HEADER,
};
use crate::supervisor::replay::{Birth, Point, TAIL};
use crate::update::process::ProcessId;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

const MAX_RECORD: u64 = 16 * 1024;

fn check(condition: bool) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unverified PTY history; restore deferred",
    )
}

/// Independent evidence from the current owner. A seat may predate the
/// current PTY: its converted byte zero need not be history byte zero.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seat {
    pub area: [u8; 16],
    pub boot: [u8; 16],
    pub holder: ProcessId,
    pub id: String,
    pub birth: Birth,
    pub assignment: serde_json::Value,
    pub launch_revision: Option<String>,
    pub lock_revision: Option<String>,
    pub history_start: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    seat: Seat,
    history_end: u64,
    raw: u64,
    out: u64,
    last_id: u64,
    tail_sha256: String,
}

impl Record {
    fn at(seat: &Seat, point: &Point) -> io::Result<Self> {
        point.verify(seat.birth)?;
        Ok(Self {
            version: 1,
            seat: seat.clone(),
            history_end: seat
                .history_start
                .checked_add(point.out)
                .ok_or_else(invalid)?,
            raw: point.raw,
            out: point.out,
            last_id: point.last_id,
            tail_sha256: sha256_hex(&point.tail),
        })
    }
}

/// Both points and the entire converted interval are transient. A lost
/// receipt can cause the same interval to be offered again.
pub struct Batch<'a> {
    pub before: &'a Point,
    pub after: &'a Point,
    pub bytes: &'a [u8],
    pub proof: [u8; 32],
}

#[derive(Debug, PartialEq, Eq)]
pub struct Receipt {
    pub birth: Birth,
    pub raw: u64,
    pub out: u64,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Saving {
    Enabled,
    Disabled,
    Stopped,
}

pub struct History {
    pub store: PathBuf,
    /// An existing private directory, supplied by the writer. Its location
    /// is deliberately independent of the install and holder layout.
    pub records: PathBuf,
    pub live: Seat,
    pub saving: Saving,
}

struct Evidence {
    file: File,
    origin: u64,
    indexed: u64,
    end: u64,
}

impl Evidence {
    fn seek(&mut self, at: u64) -> io::Result<()> {
        let offset = at
            .checked_sub(self.origin)
            .and_then(|n| n.checked_add(HEADER as u64))
            .ok_or_else(invalid)?;
        self.file.seek(SeekFrom::Start(offset))?;
        Ok(())
    }

    /// Inspect just the checkpoint tail and previously appended part of
    /// this transfer. Never read or allocate the entire scrollback.
    fn compare(&mut self, at: u64, bytes: &[u8]) -> io::Result<()> {
        self.seek(at)?;
        let mut buf = [0; 8192];
        for chunk in bytes.chunks(buf.len()) {
            self.file.read_exact(&mut buf[..chunk.len()])?;
            check(chunk == &buf[..chunk.len()])?;
        }
        Ok(())
    }
}

impl History {
    fn path(&self) -> PathBuf {
        self.records
            .join(format!("{}.json", uuid::Uuid::from_bytes(self.live.birth)))
    }

    fn evidence(&self) -> io::Result<Evidence> {
        let seat = &self.live;
        check(
            self.saving == Saving::Enabled
                && !seat.id.is_empty()
                && seat.area != [0; 16]
                && seat.boot != [0; 16]
                && seat.birth != [0; 16]
                && seat.holder.pid != 0
                && seat.holder.created != 0
                && (seat.assignment == 0
                    || seat.assignment.as_str().is_some_and(|s| !s.is_empty()))
                && fs::symlink_metadata(&self.records)?.is_dir(),
        )?;
        let path = index_path(&self.store);
        check(fs::symlink_metadata(&path)?.is_file())?;
        let index = load_index(&path)
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        check(index.version == FORMAT)?;
        let mut matches = index.sessions.into_iter().filter(|s| s.id == seat.id);
        let session = matches.next().ok_or_else(invalid)?;
        let binding = session.binding.unwrap_or_default();
        check(
            matches.next().is_none()
                && session.alive
                && binding.assignment == seat.assignment
                && binding.launch_revision == seat.launch_revision
                && session.lock.map(|lock| lock.info.revision) == seat.lock_revision,
        )?;
        let h = session.history;
        let dir = history_dir(&self.store);
        let name = file_name("open", &seat.id);
        let path = dir.join(&name);
        check(
            h.file == name
                && fs::symlink_metadata(dir)?.is_dir()
                && fs::symlink_metadata(&path)?.is_file(),
        )?;
        let (file, origin, len) = open_history(&path)?;
        let end = origin.checked_add(len).ok_or_else(invalid)?;
        check(h.from == Some(origin) && origin <= h.start && h.start <= h.end && h.end <= end)?;
        Ok(Evidence {
            file,
            origin,
            indexed: h.end,
            end,
        })
    }

    fn read(&self) -> io::Result<Record> {
        let path = self.path();
        check(fs::symlink_metadata(&path)?.is_file())?;
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_RECORD + 1)
            .read_to_end(&mut bytes)?;
        check(bytes.len() as u64 <= MAX_RECORD)?;
        serde_json::from_slice(&bytes).map_err(|_| invalid())
    }

    fn publish(&self, record: &Record, first: bool) -> io::Result<()> {
        let path = self.path();
        let bytes = serde_json::to_vec(record)?;
        check(bytes.len() as u64 <= MAX_RECORD)?;
        let tmp = self.records.join(format!("{}.tmp", uuid::Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        let result = (|| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            if first {
                // An unknown prior record is never an empty history.
                fs::hard_link(&tmp, &path)?;
                fs::remove_file(&tmp)?;
            } else {
                fs::rename(&tmp, &path)?;
            }
            self.sync_records()
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }

    fn sync_records(&self) -> io::Result<()> {
        #[cfg(unix)]
        File::open(&self.records)?.sync_all()?;
        Ok(())
    }

    /// Only for a new, positively identified PTY. Never create a missing
    /// record on an attempted reattachment.
    pub fn initialize(&self, zero: &Point) -> io::Result<()> {
        let disk = self.evidence()?;
        let record = Record::at(&self.live, zero)?;
        check(
            zero.raw == 0
                && zero.out == 0
                && disk.indexed == disk.end
                && record.history_end == disk.end,
        )?;
        self.publish(&record, true)
    }

    /// Recover only the decoder checkpoint. The holder must still attest
    /// to this exact position, including the unconverted byte count and
    /// image counter. A newer FR-44 append is reconciled separately.
    pub fn resume(&self, witness: [u8; 32]) -> io::Result<Point> {
        let mut disk = self.evidence()?;
        let saved = self.read()?;
        check(
            saved.version == 1
                && saved.seat == self.live
                && saved.history_end <= disk.indexed
                && self.live.history_start.checked_add(saved.out) == Some(saved.history_end),
        )?;
        let len = saved.out.min(TAIL as u64);
        disk.seek(saved.history_end - len)?;
        let mut tail = vec![0; len as usize];
        disk.file.read_exact(&mut tail)?;
        check(sha256_hex(&tail) == saved.tail_sha256)?;
        Point::from_saved(
            self.live.birth,
            saved.raw,
            saved.out,
            saved.last_id,
            tail,
            witness,
        )
    }

    fn inspect(&self, batch: &Batch<'_>) -> io::Result<(usize, u64, Record, Record)> {
        let mut disk = self.evidence()?;
        let current = self.read()?;
        let from = Record::at(&self.live, batch.before)?;
        let to = Record::at(&self.live, batch.after)?;
        batch
            .after
            .verify_append(batch.before, batch.bytes, &batch.proof)?;
        check(current == from || current == to)?;
        check(current.history_end <= disk.indexed && disk.end <= to.history_end)?;
        let start = from
            .history_end
            .checked_sub(batch.before.tail.len() as u64)
            .ok_or_else(invalid)?;
        disk.compare(start, &batch.before.tail)?;
        let overlap = usize::try_from(disk.end.checked_sub(from.history_end).ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        disk.compare(
            from.history_end,
            batch.bytes.get(..overlap).ok_or_else(invalid)?,
        )?;
        Ok((overlap, disk.indexed, current, to))
    }

    /// What still has to be appended after a crash, including an interrupted
    /// FR-44 save. An empty slice alone does not authorize a receipt.
    pub fn remaining<'a>(&self, batch: &Batch<'a>) -> io::Result<&'a [u8]> {
        let (overlap, ..) = self.inspect(batch)?;
        Ok(&batch.bytes[overlap..])
    }

    /// Called after a successful store save or when retrying its receipt.
    /// Recheck the actual files; a prior plan is not evidence of a save.
    pub fn confirm(&self, batch: &Batch<'_>) -> io::Result<Receipt> {
        let (overlap, indexed, current, to) = self.inspect(batch)?;
        check(overlap == batch.bytes.len() && indexed == to.history_end)?;
        if current != to {
            self.publish(&to, false)?;
        } else {
            // A previous rename may have succeeded but directory sync
            // failed. Require it again before retrying a notification.
            self.sync_records()?;
        }
        Ok(Receipt {
            birth: self.live.birth,
            raw: to.raw,
            out: to.out,
        })
    }
}
