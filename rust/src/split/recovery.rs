//! BT-003 FR-87, history portion of recovery v1. The data writer serializes
//! these checks with the ordinary split-store save. Both PTY layouts and
//! both image extractors can supply a converted interval with two points.
//! This does not attest process liveness, grant input or replace the
//! terminal-state record. Only the lab and tests compile this module.
//!
//! A host that retains seats saves with [`Writer::save_retained`]: the
//! histories, then the index, then a record per seat, each of them durable
//! before the next. The record names a place in the history and proves it
//! with the bytes in front of that place. Whatever step the host dies at,
//! the last record that was written still names bytes that are there: a
//! history is appended to, and where it has to be cut short the bytes of
//! the proof stay. The next host reads the pair back with [`restore`], and
//! gets the place or the reason why there is none. It never guesses.
//!
//! The history goes on from that place. What a save that was not finished
//! left behind it is taken off, and comes from the holder again: nobody can
//! say of those bytes whether they are right, or on the disk at all. In the
//! same way a seat without a receipt has to bring everything from its last
//! one, which the holder still has. A hole gets no receipt.

pub use super::recovery_record::Seat;
use super::recovery_record::{Record, MAX_RECORD};
use super::{
    fault, file_name, history_dir, index_path, load_index, open_history, sha256_hex, Index,
    IndexSession, Proof, Saved, Snapshot, Writer, FORMAT, HEADER,
};
use crate::scrollback::MarkKind;
use crate::store::{Layout, StoreReading};
use crate::supervisor::replay::{Birth, Point, TAIL};
use crate::update::process::ProcessId;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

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

fn current_index(store: &Path) -> io::Result<Index> {
    let path = index_path(store);
    check(fs::symlink_metadata(&path)?.is_file())?;
    load_index(&path)
        .map_err(|_| invalid())?
        .ok_or_else(invalid)
}

fn same_launch(session: &IndexSession, seat: &Seat) -> bool {
    let binding = session.binding.clone().unwrap_or_default();
    binding.assignment == seat.assignment && binding.launch_revision == seat.launch_revision
}

fn same_lock(session: &IndexSession, seat: &Seat) -> bool {
    session.lock.as_ref().map(|lock| &lock.info.revision) == seat.lock_revision.as_ref()
}

/// A rename is durable with its directory. (Windows has nothing to call.)
fn sync_strictly(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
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
    /// The open tab `id` as `index` names it, and the file of its history.
    fn open<'a>(store: &Path, index: &'a Index, id: &str) -> io::Result<(Self, &'a IndexSession)> {
        check(index.version == FORMAT)?;
        let mut matches = index.sessions.iter().filter(|s| s.id == id);
        let session = matches.next().ok_or_else(invalid)?;
        check(matches.next().is_none() && session.alive)?;
        let h = &session.history;
        let dir = history_dir(store);
        let name = file_name("open", id);
        let path = dir.join(&name);
        check(
            h.file == name
                && fs::symlink_metadata(dir)?.is_dir()
                && fs::symlink_metadata(&path)?.is_file(),
        )?;
        let (file, origin, len) = open_history(&path)?;
        let end = origin.checked_add(len).ok_or_else(invalid)?;
        // (The file need not begin and end where the index says: it was cut
        // short for want of space, or back to the last record, or begun
        // again with more of what is in front, and the index was not written
        // after that. Its own header says where its bytes belong.)
        check(h.from.is_some_and(|from| from <= h.start) && h.start <= h.end && origin <= h.end)?;
        let evidence = Evidence {
            file,
            origin,
            indexed: h.end.min(end),
            end,
        };
        Ok((evidence, session))
    }

    /// The end of the history up to `end`, if it is what `record` proves.
    fn tail(&mut self, record: &Record) -> io::Result<Vec<u8>> {
        check(record.history_end <= self.indexed)?;
        let len = record.out.min(TAIL as u64);
        self.seek(record.history_end.checked_sub(len).ok_or_else(invalid)?)?;
        let mut tail = vec![0; len as usize];
        self.file.read_exact(&mut tail)?;
        check(sha256_hex(&tail) == record.tail_sha256)?;
        Ok(tail)
    }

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

/// The directory of the records, for the writer that is about to save the
/// first. Its owner's alone, like what is in it.
pub fn create_records(records: &Path) -> io::Result<()> {
    super::create_private_dir(records)?;
    check(fs::symlink_metadata(records)?.is_dir())
}

fn record_path(records: &Path, birth: Birth) -> PathBuf {
    records.join(format!("{}.json", uuid::Uuid::from_bytes(birth)))
}

fn read_record(path: &Path) -> io::Result<Record> {
    fault::step()?;
    check(fs::symlink_metadata(path)?.is_file())?;
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_RECORD + 1)
        .read_to_end(&mut bytes)?;
    Record::read(&bytes).map_err(|_| invalid())
}

impl History {
    fn path(&self) -> PathBuf {
        record_path(&self.records, self.live.birth)
    }

    fn evidence(&self) -> io::Result<Evidence> {
        self.evidence_in(&current_index(&self.store)?)
    }

    fn evidence_in(&self, index: &Index) -> io::Result<Evidence> {
        let seat = &self.live;
        check(
            self.saving == Saving::Enabled
                && seat.known()
                && fs::symlink_metadata(&self.records)?.is_dir(),
        )?;
        let (evidence, session) = Evidence::open(&self.store, index, &seat.id)?;
        check(same_launch(session, seat) && same_lock(session, seat))?;
        Ok(evidence)
    }

    fn read(&self) -> io::Result<Record> {
        read_record(&self.path())
    }

    fn publish(&self, record: &Record, first: bool) -> io::Result<()> {
        let path = self.path();
        let bytes = serde_json::to_vec(record)?;
        check(bytes.len() as u64 <= MAX_RECORD)?;
        // One name per PTY, so that a host that died here leaves no more than
        // one.
        let tmp = path.with_extension("tmp");
        match fs::remove_file(&tmp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        fault::step()?;
        let mut file = options.open(&tmp)?;
        let result = (|| {
            fault::put(&mut file, &bytes)?;
            fault::step()?;
            file.sync_all()?;
            drop(file);
            fault::step()?;
            if first {
                // An unknown prior record is never an empty history. (There
                // is one writer: nobody puts one here meanwhile.)
                check(!path.exists() && fs::symlink_metadata(&path).is_err())?;
            }
            fs::rename(&tmp, &path)?;
            fault::step()?;
            self.sync_records()
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }

    fn sync_records(&self) -> io::Result<()> {
        sync_strictly(&self.records)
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
        check(saved.seat == self.live)?;
        let tail = disk.tail(&saved)?;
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

/// A seat of a save whose PTY a holder keeps.
#[derive(Debug)]
pub struct Retained {
    /// As it is now: also the lock and the launch that the snapshot has.
    pub seat: Seat,
    /// The end of what the snapshot brings of the seat's history.
    pub point: Point,
    /// This host started the PTY itself. Of any other there must be a
    /// record: one that is gone is not begun anew.
    pub started: bool,
    /// Nobody has what is missing of the history in front of this place any
    /// more, the holder included as far as this host can ask it: the history
    /// goes on behind the hole. Otherwise a hole gets no receipt.
    pub lost_to: Option<u64>,
}

/// What came of [`Writer::save_retained`].
pub struct Kept {
    /// As [`Writer::save`] answers. A seat can be done although another
    /// session's history was not written.
    pub saved: io::Result<Saved>,
    /// Per seat, in the order given: only a receipt may be passed on to the
    /// holder. Without one the output stays there. Where the writer asked
    /// for everything as well, take it again from the last receipt: memory
    /// may not have all of it any more.
    pub seats: Vec<io::Result<Receipt>>,
}

impl Writer {
    /// [`Writer::save`], and the recovery record of each of `seats` with it
    /// (FR-87). `store` is what the writer was made for, `records` an
    /// existing private directory. Not to be called while saving is off or
    /// stopped (FR-35), like any save.
    ///
    /// Every seat that has a record belongs in `seats`. Of one that is only
    /// in the snapshot nothing is protected: a save while the disk is short
    /// can let go of what its record needs. A seat that is held back, or
    /// that no holder has answered for yet, must not be saved at all: the
    /// snapshot names it in `held`.
    pub fn save_retained(
        &mut self,
        snapshot: &Snapshot,
        store: &Path,
        records: &Path,
        seats: &[Retained],
    ) -> Kept {
        self.proofs.clear();
        for id in &snapshot.held {
            let all = Proof {
                from: 0,
                reached: 0,
                recorded: true,
            };
            self.proofs.insert(file_name("open", id), all);
        }
        for kept in seats {
            self.prepare(kept, records);
        }
        let saved = self.save(snapshot);
        self.proofs.clear();
        if seats.is_empty() {
            return Kept {
                saved,
                seats: Vec::new(),
            };
        }
        // Go by the files, not by how the save went: it may have failed for
        // another session, or behind the last step that counts.
        let index = current_index(store).and_then(|index| {
            sync_strictly(&history_dir(store))?;
            sync_strictly(store.parent().ok_or_else(invalid)?)?;
            Ok(index)
        });
        let seats = seats
            .iter()
            .map(|kept| {
                let index = index
                    .as_ref()
                    .map_err(|e| io::Error::new(e.kind(), e.to_string()))?;
                self.flush(store, &kept.seat.id)?;
                let history = History {
                    store: store.to_path_buf(),
                    records: records.to_path_buf(),
                    live: kept.seat.clone(),
                    saving: Saving::Enabled,
                };
                history.settle(index, kept)
            })
            .collect();
        Kept { saved, seats }
    }

    /// What has to stay of a seat's history until there is a new record, and
    /// what must not: see the head of this module.
    fn prepare(&mut self, kept: &Retained, records: &Path) {
        let name = file_name("open", &kept.seat.id);
        let start = kept.seat.history_start;
        let begins = |end: u64, out: u64| end.saturating_sub(out.min(TAIL as u64));
        let from = begins(start.saturating_add(kept.point.out), kept.point.out);
        let before = match read_record(&record_path(records, kept.seat.birth)) {
            Ok(before) => Some(before),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => {
                // There is one, and what it proves is not known now: let go
                // of nothing, and trust nothing that this host did not write.
                let all = Proof {
                    from: 0,
                    reached: start,
                    recorded: true,
                };
                self.proofs.insert(name.clone(), all);
                // (Not known to be bad either: nothing is taken off for it.)
                if !self.flushed.contains(&name) && !self.suspect.contains_key(&name) {
                    self.unread.insert(name);
                }
                return;
            }
        };
        let was_unread = self.unread.remove(&name);
        let proof = before.as_ref().map_or(
            Proof {
                from,
                reached: start,
                recorded: false,
            },
            |before| Proof {
                from: from.min(begins(before.history_end, before.out)),
                reached: before.history_end,
                recorded: true,
            },
        );
        let proof = Proof {
            reached: proof.reached.max(kept.lost_to.unwrap_or(0)),
            ..proof
        };
        self.proofs.insert(name.clone(), proof);
        let good = match (self.suspect.get(&name), before) {
            // (While it was not read, a write that failed could not tell how
            // much of what was there before is good.)
            (Some(_), Some(before)) if was_unread => before.history_end,
            (Some(&good), Some(before)) => good.max(before.history_end),
            (Some(&good), None) => good,
            // What the host before this one left.
            (None, Some(before)) if !self.flushed.contains(&name) => before.history_end,
            _ => return,
        };
        // (If this fails the history stays suspect, and gets no receipt.)
        let _ = self.cut_back(&name, good);
    }

    /// Takes off what the history file `name` holds behind `good`.
    pub(super) fn cut_back(&mut self, name: &str, good: u64) -> io::Result<()> {
        let Some(state) = self.state(name) else {
            // (Either there is none, and what this save writes is all there
            // is. Or it cannot be read just now: when it can be, what it
            // holds behind `good` is no better known than it is now.)
            let known = self.suspect.entry(name.to_string());
            known.and_modify(|g| *g = good.min(*g)).or_insert(good);
            return Ok(());
        };
        let end = state.origin + state.len;
        if state.origin <= good && (good < end || good == end && self.suspect.contains_key(name)) {
            // (Without its marks a history is read all the same. Those of
            // what is taken off would speak of other bytes. At the place
            // itself only an entry does.)
            let marks = self.dir.join(super::marks_name(name));
            let mut kept = super::read_marks(&marks);
            let all = kept.len();
            kept.retain(|mark| {
                mark.offset() < good || mark.offset() == good && mark.kind != MarkKind::AltIn
            });
            if kept.len() < all {
                self.write_marks(name, &kept, true);
                self.marks_joined.remove(name);
            }
            self.suspect.insert(name.to_string(), good);
            self.append(name, state, good - state.origin, &[])?;
        }
        Ok(())
    }

    /// For the history of a tab that has no seat in this save any more: what
    /// a write that failed left of it is taken off, to be written again. Only
    /// what this save brings again (it does `from..`), and unless it was put
    /// right and has the past session's name by now.
    pub(super) fn mend(&mut self, id: &str, from: u64) {
        let name = file_name("open", id);
        let good = self.suspect.get(&name).filter(|&&good| from <= good);
        if let Some(&good) = good.filter(|_| !self.past.contains(&file_name("past", id))) {
            let _ = self.cut_back(&name, good);
        }
    }

    fn flush(&mut self, store: &Path, id: &str) -> io::Result<()> {
        let name = file_name("open", id);
        // (What this save itself could not write.)
        check(!self.suspect.contains_key(&name) && !self.unread.contains(&name))?;
        if !self.flushed.contains(&name) {
            fault::step()?;
            OpenOptions::new()
                .write(true)
                .open(history_dir(store).join(&name))?
                .sync_all()?;
            self.flushed.insert(name);
        }
        Ok(())
    }
}

impl History {
    /// The record for `point`, once the history and `index` end there.
    fn settle(&self, index: &Index, kept: &Retained) -> io::Result<Receipt> {
        let point = &kept.point;
        let mut disk = self.evidence_in(index)?;
        let to = Record::at(&self.live, point)?;
        check(disk.indexed == to.history_end && disk.end == to.history_end)?;
        disk.compare(to.history_end - point.tail.len() as u64, &point.tail)?;
        let before = match self.read() {
            Ok(before) => Some(before),
            Err(e) if e.kind() == io::ErrorKind::NotFound && kept.started => None,
            Err(e) => return Err(e),
        };
        if let Some(before) = &before {
            check(before.leads_to(&to))?;
        }
        // The end alone does not show a hole further up.
        let reached = before
            .as_ref()
            .map_or(self.live.history_start, |before| before.history_end);
        check(disk.origin <= reached.max(kept.lost_to.unwrap_or(0)))?;
        if before.as_ref() == Some(&to) {
            self.sync_records()?;
        } else {
            self.publish(&to, before.is_none())?;
        }
        Ok(Receipt {
            birth: self.live.birth,
            raw: to.raw,
            out: to.out,
        })
    }
}

impl Record {
    /// The same PTY, and not an earlier place of it. The lock and the launch
    /// may have changed since: the index says what they are.
    fn leads_to(&self, to: &Self) -> bool {
        let place = |r: &Self| (r.raw, r.out, r.last_id, r.tail_sha256.clone());
        let (from, seat) = (&self.seat, &to.seat);
        (from.area, from.boot, from.holder, from.birth)
            == (seat.area, seat.boot, seat.holder, seat.birth)
            && from.id == seat.id
            // (Nothing of it had come: it had not begun anywhere yet.)
            && (from.history_start == seat.history_start || (self.raw, self.out) == (0, 0))
            && self.raw <= to.raw
            && self.out <= to.out
            && self.last_id <= to.last_id
            && (self.raw != to.raw || place(self) == place(to))
    }
}

/// The PTY that a holder says it has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub area: [u8; 16],
    pub boot: [u8; 16],
    pub holder: ProcessId,
    pub id: String,
    pub birth: Birth,
}

/// Why a seat cannot be gone on with. It is held back (FR-86): nothing is
/// started in its place, and nothing on disk is changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The store that is restored is not the one the records belong to, or
    /// cannot be read.
    Store,
    NoRecord,
    /// There is a record, and it is not a whole record of a known version.
    BadRecord,
    /// The record is of another PTY, holder, start of the computer or area.
    OtherPty,
    /// The index has no such open tab, or the history is not there.
    NoHistory,
    /// The history does not have the bytes that the record proves.
    Unproved,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refused::Store => "the session store and the recovery records do not belong together",
            Refused::NoRecord => "there is no recovery record",
            Refused::BadRecord => "the recovery record is damaged or of an unknown version",
            Refused::OtherPty => "the recovery record is of another terminal process",
            Refused::NoHistory => "the saved history is missing",
            Refused::Unproved => "the saved history does not match the recovery record",
        })
    }
}

/// A place in the output of a PTY that the history, the index and the record
/// agree on. The holder has the last word: ask it for its proof of
/// (`raw`, `out`), and make the point with it.
#[derive(Debug, PartialEq, Eq)]
pub struct Restored {
    /// As the record has it.
    pub seat: Seat,
    pub raw: u64,
    pub out: u64,
    /// Where that is in the session's history.
    pub history_end: u64,
    /// So many bytes follow it in the file, and in what the store reads of
    /// the session. They were written by a save that did not get to its
    /// record. Leave them out: the holder gives them again, and the next
    /// save takes them off the file.
    pub behind: u64,
    /// The index has the lock that the record names. Otherwise treat the
    /// seat as locked (BT-010 FR-18).
    pub lock_agrees: bool,
    /// The same of the profile it was launched with (BT-011 FR-23).
    pub launch_agrees: bool,
    last_id: u64,
    tail: Vec<u8>,
}

impl Restored {
    pub fn point(&self, witness: [u8; 32]) -> io::Result<Point> {
        Point::from_saved(
            self.seat.birth,
            self.raw,
            self.out,
            self.last_id,
            self.tail.clone(),
            witness,
        )
    }
}

/// Reads back what [`Writer::save_retained`] wrote of the PTY that `owner`
/// has, from the store as `reading` found it. Reads only.
pub fn restore(reading: &StoreReading, records: &Path, owner: &Owner) -> Result<Restored, Refused> {
    // (A store in format 1 is one that a version without records wrote, or
    // what there is when no index can be used.)
    if reading.layout != Layout::Split {
        return Err(Refused::Store);
    }
    // The index that the tabs are restored from: also the generation before,
    // when the host died between the two renames of a save.
    let index = match load_index(&reading.read_from) {
        Ok(Some(index)) => index,
        _ => return Err(Refused::Store),
    };
    let record = match read_record(&record_path(records, owner.birth)) {
        Ok(record) => record,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Refused::NoRecord),
        Err(_) => return Err(Refused::BadRecord),
    };
    let seat = &record.seat;
    if (seat.area, seat.boot, seat.holder, seat.birth)
        != (owner.area, owner.boot, owner.holder, owner.birth)
        || seat.id != owner.id
    {
        return Err(Refused::OtherPty);
    }
    let (mut disk, session) =
        Evidence::open(&reading.path, &index, &owner.id).map_err(|_| Refused::NoHistory)?;
    let tail = disk.tail(&record).map_err(|_| Refused::Unproved)?;
    Ok(Restored {
        raw: record.raw,
        out: record.out,
        history_end: record.history_end,
        behind: disk.end - record.history_end,
        lock_agrees: same_lock(session, seat),
        launch_agrees: same_launch(session, seat),
        last_id: record.last_id,
        tail,
        seat: record.seat,
    })
}
