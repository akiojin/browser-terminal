//! Tabs that are opened, closed, opened again and deleted at random, on a disk
//! that is short, full or refuses, and hosts that end or die in between: what
//! a save had written is found by every later host (BT-003 FR-51, FR-87).
//!
//! A round is told by its seed alone. `BT_MODEL_ROUNDS` runs more of them,
//! from `BT_MODEL_SEED` on; `BT_MODEL_LOG` says what each failed round did.
use super::{open, writer, TempDir};
use crate::split::fault::{self, Stop};
use crate::split::recovery::{restore, Owner, Refused, Retained, Seat};
use crate::split::{
    file_name, history_dir, index_backup_path, index_path, load_index, piece_of, Adopt, Closed,
    FreeSpace, Index, OpenSave, Snapshot, Unwritten, Valve, Writer, EASED_FROM, MAGIC, SHORT_BELOW,
};
use crate::store::{read_store, PastRecord};
use crate::supervisor::replay::Decoder;
use crate::update::process::ProcessId;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const ROUNDS: u64 = 300;
const STEPS: usize = 30;

/// Places in a stream: ranges, in order and apart.
#[derive(Clone, Debug, Default, PartialEq)]
struct Spans(Vec<(usize, usize)>);

impl Spans {
    fn add(&mut self, from: usize, end: usize) {
        if from >= end {
            return;
        }
        let (mut from, mut end) = (from, end);
        self.0.retain(|&(f, e)| {
            let apart = e < from || end < f;
            if !apart {
                (from, end) = (from.min(f), end.max(e));
            }
            apart
        });
        self.0.push((from, end));
        self.0.sort_unstable();
    }

    fn join(&mut self, other: &Spans) {
        other.0.iter().for_each(|&(from, end)| self.add(from, end));
    }

    fn without(&self, other: &Spans) -> Spans {
        let mut left = self.0.clone();
        for &(from, end) in &other.0 {
            let cut = |(f, e): (usize, usize)| [(f, e.min(from)), (f.max(end), e)];
            left = left
                .into_iter()
                .flat_map(cut)
                .filter(|(f, e)| f < e)
                .collect();
        }
        Spans(left)
    }

    fn within(&self, from: usize, end: usize) -> Spans {
        let outside = Spans(vec![(0, from), (end, usize::MAX)]);
        self.without(&outside)
    }
}

/// What a session put out, whatever is saved of it.
#[derive(Clone, Default)]
struct Truth {
    stream: Vec<u8>,
    /// A save that was written had it: it is there from then on.
    saved: Spans,
    /// Opened again, and no save had its history yet.
    unsettled: bool,
    /// The sessions it was opened again from.
    before: Vec<String>,
}

/// The PTY of a tab that a holder keeps.
struct Kept {
    seat: Seat,
    decoder: Decoder,
    started: bool,
    /// How far the holder was told to let go.
    given: Option<u64>,
}

struct Tab {
    id: String,
    /// What memory has begins here.
    base: usize,
    saved_to: Option<usize>,
    /// The last save took everything up to here.
    taken: usize,
    disk_from: usize,
    adopt: Option<Arc<Adopt>>,
    kept: Option<Kept>,
}

struct World {
    dir: TempDir,
    room: Arc<AtomicU64>,
    writer: Writer,
    resync: Arc<AtomicU64>,
    seen: u64,
    unwritten: Unwritten,
    /// Closed, and their holders have not let go of them yet: what comes after
    /// this place is still there.
    over: HashMap<String, usize>,
    waiting: Option<(Snapshot, Vec<Retained>)>,
    tabs: Vec<Tab>,
    past: Vec<Arc<PastRecord>>,
    truths: HashMap<String, Truth>,
    ids: usize,
    seed: u64,
    seats: bool,
    /// So many saves can read no history.
    unwell: usize,
    log: Vec<String>,
    /// Losses that are known, and accepted here.
    known: usize,
    receipts: usize,
}

type Checked<T = ()> = Result<T, String>;

fn ensure(right: bool, what: impl FnOnce() -> String) -> Checked {
    right.then_some(()).ok_or_else(what)
}

fn writer_at(dir: &TempDir, room: &Arc<AtomicU64>) -> (Writer, Arc<AtomicU64>) {
    let room = room.clone();
    let free = FreeSpace::new(move |_| Some(room.load(Ordering::Relaxed)));
    let (writer, resync) = writer(dir);
    (writer.with_valve(Arc::new(Valve::default()), free), resync)
}

impl World {
    fn new(seed: u64) -> Self {
        let dir = TempDir::new();
        fs::create_dir(dir.0.join("records")).unwrap();
        let room = Arc::new(AtomicU64::new(EASED_FROM));
        let (writer, resync) = writer_at(&dir, &room);
        World {
            dir,
            room,
            writer,
            resync,
            seen: 0,
            unwritten: Unwritten::default(),
            over: HashMap::new(),
            waiting: None,
            tabs: Vec::new(),
            past: Vec::new(),
            truths: HashMap::new(),
            ids: 0,
            // (Never zero, and not alike for neighbours.)
            seed: (seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
            seats: seed % 3 == 0,
            unwell: 0,
            log: Vec::new(),
            known: 0,
            receipts: 0,
        }
    }

    fn any(&mut self, n: usize) -> usize {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        ((self.seed >> 11) % n as u64) as usize
    }

    /// One of `n`, and the newest more often than any other.
    fn one_of(&mut self, n: usize) -> usize {
        match self.any(2) {
            0 => n - 1,
            _ => self.any(n),
        }
    }

    fn records(&self) -> PathBuf {
        self.dir.0.join("records")
    }

    // --- What the product does with its tabs -----------------------------

    fn open(&mut self, truth: Truth, base: usize, disk_from: usize, adopt: Option<Adopt>) {
        self.ids += 1;
        let id = format!("s{}", self.ids);
        let end = truth.stream.len();
        self.truths.insert(id.clone(), truth);
        let kept = (self.seats && self.any(2) == 0).then(|| self.seat(&id, end));
        self.tabs.push(Tab {
            id,
            base,
            saved_to: adopt.is_some().then_some(end),
            taken: end,
            disk_from,
            adopt: adopt.map(Arc::new),
            kept,
        });
        self.put_out(self.tabs.len() - 1, 32);
    }

    fn seat(&mut self, id: &str, at: usize) -> Kept {
        let birth = [self.ids as u8; 16];
        let seat = Seat {
            area: [1; 16],
            boot: [2; 16],
            holder: ProcessId {
                pid: 42,
                created: 123,
            },
            id: id.to_owned(),
            birth,
            assignment: json!(0),
            launch_revision: None,
            lock_revision: None,
            history_start: at as u64,
        };
        let decoder = Decoder::new(birth, 100);
        Kept {
            seat,
            decoder,
            started: true,
            given: None,
        }
    }

    /// Lines that say whose they are and where, so that no two are alike.
    fn put_out(&mut self, at: usize, bytes: usize) {
        let mark = self.any(1_000_000);
        let tab = &mut self.tabs[at];
        let stream = &mut self.truths.get_mut(&tab.id).unwrap().stream;
        let mut out = Vec::with_capacity(bytes + 32);
        while out.len() < bytes {
            let line = format!("{:>5}{mark:06}{:020}\n", tab.id, stream.len() + out.len());
            out.extend_from_slice(line.as_bytes());
        }
        if let Some(kept) = &mut tab.kept {
            let at = stream.len() as u64 - kept.seat.history_start;
            out = kept.decoder.feed(at, &out).unwrap();
        }
        stream.extend(out);
    }

    fn save_of(&mut self, at: usize) -> OpenSave {
        let tab = &mut self.tabs[at];
        let stream = &self.truths[&tab.id].stream;
        let first = tab.base.min(tab.taken);
        let from = tab.saved_to.unwrap_or(first).max(first);
        (tab.saved_to, tab.taken) = (Some(stream.len()), stream.len());
        let adopt = tab.adopt.clone();
        if let Some(adopt) = &adopt {
            let past_id = adopt.past_id.clone();
            tab.adopt = Some(Arc::new(Adopt {
                past_id,
                closed: None,
            }));
        }
        let bytes = &stream[from..];
        OpenSave {
            adopt,
            ..open(&tab.id, tab.base as u64, from as u64, bytes)
        }
    }

    fn close(&mut self, at: usize) {
        let last = self.save_of(at);
        let tab = self.tabs.remove(at);
        if let Some(kept) = &tab.kept {
            let given = kept.seat.history_start + kept.given.unwrap_or(0);
            self.over.insert(tab.id.clone(), given as usize);
        }
        let memory = &self.truths[&tab.id].stream[tab.base..];
        let mut record = super::past(&tab.id, memory);
        let closed = Closed {
            last,
            disk_from: tab.disk_from as u64,
        };
        Arc::make_mut(&mut record).closed = Some(closed);
        self.past.push(record);
    }

    fn reopen(&mut self, at: usize) {
        let record = self.past[at].clone();
        let Ok(memory) = record.history() else {
            return; // (the tab would begin without its history, and say so)
        };
        let (start, from, closed) = match (&record.on_disk, &record.closed) {
            (Some(disk), _) => (disk.start, disk.from, None),
            (_, Some(closed)) => (closed.last.start, closed.disk_from, Some(closed.clone())),
            _ => unreachable!(),
        };
        self.past.remove(at);
        let truth = self.truths.get_mut(&record.id).unwrap();
        // (What was never saved ended with its host.)
        truth.stream.resize(start as usize + memory.len(), 0);
        let mut truth = Truth {
            unsettled: true,
            ..truth.clone()
        };
        truth.before.push(record.id.clone());
        let adopt = Adopt {
            past_id: record.id.clone(),
            closed,
        };
        self.open(truth, start as usize, from as usize, Some(adopt));
    }

    fn snapshot(&mut self) -> (Snapshot, Vec<Retained>) {
        let resync = self.resync.load(Ordering::Acquire);
        if resync != std::mem::replace(&mut self.seen, resync) {
            self.tabs.iter_mut().for_each(|tab| tab.saved_to = None);
        }
        let open = (0..self.tabs.len()).map(|at| self.save_of(at)).collect();
        let place = |kept: &Kept| Retained {
            seat: kept.seat.clone(),
            point: kept.decoder.checkpoint().unwrap(),
            started: kept.started,
            lost_to: None,
        };
        let places = self
            .tabs
            .iter()
            .filter_map(|tab| tab.kept.as_ref().map(place));
        let places = places.collect();
        let past = self.past.clone();
        (
            Snapshot {
                open,
                past,
                ..Snapshot::default()
            },
            places,
        )
    }

    // --- Saves -----------------------------------------------------------

    /// As the coordinator and its disk thread do it. `written`: the disk
    /// thread gets to it before the next one comes.
    fn save(&mut self, written: bool, step: usize, stop: Stop) -> Checked<Option<bool>> {
        let (mut snapshot, mut places) = self.snapshot();
        if let Some((earlier, _)) = self.waiting.take() {
            if snapshot.take_over(&earlier) > 0 {
                self.resync.fetch_add(1, Ordering::AcqRel);
            }
        }
        if !written {
            self.waiting = Some((snapshot, places));
            return Ok(Some(true));
        }
        let mut retained: HashSet<String> = places.iter().map(|p| p.seat.id.clone()).collect();
        retained.extend(self.over.keys().cloned());
        let ends: Vec<_> = self
            .writer
            .ends
            .iter()
            .map(|name| (name.clone(), self.begins(name)))
            .collect();
        let (store, records) = (self.dir.store(), self.records());
        let (writer, unwritten) = (&mut self.writer, &mut self.unwritten);
        let done = fault::at(step, stop, || {
            unwritten.join(writer, &mut snapshot, &mut places);
            writer.save_retained(&snapshot, &store, &records, &places)
        });
        self.let_go(ends);
        let Some(done) = done.0 else { return Ok(None) };
        let settled: HashSet<String> = places
            .iter()
            .zip(&done.seats)
            .filter(|(_, seat)| seat.is_ok())
            .map(|(place, _)| place.seat.id.clone())
            .collect();
        let left_out = self.writer.left_out(&snapshot, &retained);
        self.unwritten
            .keep(&mut snapshot, &left_out, &retained, &settled);
        let indexed = self.writer.indexed();
        self.over.retain(|id, _| !indexed || left_out.contains(id));
        let bad = self.writer.suspect.clone();
        for (place, receipt) in places.iter().zip(done.seats) {
            if let Ok(receipt) = receipt {
                self.received(place, receipt.raw)?;
            }
        }
        if indexed {
            for (id, file, past) in self.named() {
                let there = self.there(&id, &file, past)?;
                let good = bad.get(&file).map_or(usize::MAX, |&good| good as usize);
                let truth = self.truths.get_mut(&id).unwrap();
                let there = there.within(0, truth.stream.len());
                truth.unsettled &= truth.saved.without(&there) != Spans::default();
                truth.saved.join(&there.within(0, good));
            }
        }
        Ok(Some(done.saved.is_ok()))
    }

    /// The holder lets go of its output: it is all in the history, and a host
    /// that starts now finds the place.
    fn received(&mut self, place: &Retained, raw: u64) -> Checked {
        let id = &place.seat.id;
        let there = self.there(id, &file_name("open", id), false)?;
        let end = place.seat.history_start + place.point.out;
        let kept = self
            .tabs
            .iter_mut()
            .find_map(|t| t.kept.as_mut().filter(|k| k.seat.id == *id));
        let kept = kept.unwrap();
        let from = place.seat.history_start + kept.given.unwrap_or(0);
        let all = Spans(vec![(from as usize, end as usize)]);
        let lost = all.within(from as usize, end as usize).without(&there);
        ensure(lost == Spans::default(), || {
            format!("{id}: a receipt for {lost:?}, which is not there")
        })?;
        kept.given = Some(raw);
        kept.started = false;
        self.receipts += 1;
        self.restored(id).map(drop)
    }

    fn restored(&self, id: &str) -> Checked<Option<u64>> {
        let kept = self
            .tabs
            .iter()
            .find(|t| t.id == *id)
            .and_then(|t| t.kept.as_ref())
            .unwrap();
        let seat = kept.seat.clone();
        let owner = Owner {
            area: seat.area,
            boot: seat.boot,
            holder: seat.holder,
            id: seat.id,
            birth: seat.birth,
        };
        match restore(&read_store(&self.dir.store()), &self.records(), &owner) {
            Ok(read) => {
                ensure(kept.given.is_none_or(|given| given <= read.raw), || {
                    format!("{id}: restored in front of its receipt")
                })?;
                Ok(Some(read.history_end))
            }
            Err(Refused::NoRecord) if kept.given.is_none() => Ok(None),
            Err(why) => Err(format!("{id}: held back: {why}")),
        }
    }

    // --- What is on disk -------------------------------------------------

    /// For the log.
    fn files(&self) -> String {
        let size = |name: &str| fs::metadata(self.dir.history(name)).map_or(0, |file| file.len());
        let files = self
            .dir
            .names()
            .into_iter()
            .filter(|name| !name.ends_with(".marks"));
        files
            .map(|name| format!("{name} {}, ", size(&name)))
            .collect()
    }

    fn index(&self) -> Option<Index> {
        let store = self.dir.store();
        let index = load_index(&index_path(&store)).unwrap();
        index.or_else(|| load_index(&index_backup_path(&store)).unwrap())
    }

    fn ranged(&self) -> bool {
        self.index()
            .is_some_and(|index| index.sessions.iter().all(|s| s.history.from.is_some()))
    }

    /// The sessions the index names, with their files; `true`: a past one.
    fn named(&self) -> Vec<(String, String, bool)> {
        let Some(index) = self.index() else {
            return Vec::new();
        };
        let open = index
            .sessions
            .into_iter()
            .map(|s| (s.id, s.history.file, false));
        let past = index
            .past_sessions
            .into_iter()
            .map(|p| (p.id, p.history.file, true));
        open.chain(past).collect()
    }

    fn begins(&self, name: &str) -> Option<usize> {
        let bytes = fs::read(self.dir.history(name)).ok()?;
        Some(u64::from_le_bytes(bytes.get(8..16)?.try_into().unwrap()) as usize)
    }

    /// On a short disk, a file that was begun again lets go of its front.
    fn let_go(&mut self, ends: Vec<(String, Option<usize>)>) {
        for (name, before) in ends {
            let id = name
                .strip_prefix("open-")
                .and_then(|id| id.strip_suffix(".log"))
                .unwrap();
            let (Some(before), Some(now)) = (before, self.begins(&name)) else {
                continue;
            };
            if before < now {
                // (Also of a tab that was about to go on from it.)
                let goes_on = |truth: &Truth| {
                    truth.unsettled && truth.before.iter().any(|before| before == id)
                };
                let of = self
                    .truths
                    .iter_mut()
                    .filter(|(of, truth)| *of == id || goes_on(truth));
                of.for_each(|(_, truth)| {
                    truth.saved = truth.saved.without(&Spans(vec![(before, now)]))
                });
            }
        }
    }

    /// What the next host finds of a session, which has to be what it put out.
    fn there(&self, id: &str, file: &str, past: bool) -> Checked<Spans> {
        let stream = &self.truths[id].stream;
        let mut there = Spans::default();
        let main = self.dir.history(file);
        // (Without its file, a past session is taken for one with no history.)
        if past && !main.exists() {
            return Ok(there);
        }
        let entries = fs::read_dir(history_dir(&self.dir.store())).unwrap();
        let pieces = entries.map(|entry| entry.unwrap()).filter(|entry| {
            piece_of(&entry.file_name().to_string_lossy()).is_some_and(|(of, _)| of == file)
        });
        for path in pieces
            .map(|entry| entry.path())
            .chain(main.exists().then_some(main))
        {
            let bytes = fs::read(&path).unwrap();
            ensure(bytes.len() >= 16 && &bytes[..8] == MAGIC, || {
                format!("{path:?} is no history")
            })?;
            let from = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
            let bytes = &bytes[16..];
            let known = bytes.len().min(stream.len().saturating_sub(from));
            let right = known == 0 || bytes[..known] == stream[from..from + known];
            ensure(right, || {
                format!("{id}: {path:?} has other bytes than were put out")
            })?;
            there.add(from, from + bytes.len());
        }
        Ok(there)
    }

    /// Nothing that was saved is missing now. `ended`: how a host did, if that
    /// is why it is asked.
    fn nothing_lost(
        &mut self,
        id: &str,
        file: &str,
        past: bool,
        ended: Option<Stop>,
    ) -> Checked<Spans> {
        let there = self.there(id, file, past)?;
        let truth = self.truths.get_mut(id).unwrap();
        let lost = truth.saved.without(&there);
        if lost != Spans::default() {
            // (Known: the index does not say what a tab goes on from. And a
            // host that died between the two renames of `begin_again`.)
            let pieces_only = ended == Some(Stop::Crash) && !self.dir.history(file).exists();
            let known = pieces_only || ended.is_some() && truth.unsettled;
            ensure(known, || {
                format!("{id} ({file}) has lost {lost:?} of {:?}", truth.saved)
            })?;
            self.known += 1;
            truth.saved = truth.saved.without(&lost);
        }
        Ok(there)
    }

    /// What a tab that went on from this session wrote, before a host died that
    /// had not said so: it went to the same file, and is this session's now.
    fn learn(&mut self, id: &str, file: &str) {
        let Ok(bytes) = fs::read(self.dir.history(file)) else {
            return;
        };
        let from = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
        let stream = &mut self.truths.get_mut(id).unwrap().stream;
        if let Some(more) = stream
            .len()
            .checked_sub(from)
            .and_then(|at| bytes.get(16 + at..))
        {
            stream.extend_from_slice(more);
        }
    }

    // --- Hosts -----------------------------------------------------------

    /// The host is gone, and the next one goes on from what it reads.
    fn next_host(&mut self, ended: Stop) -> Checked {
        let named = self.named();
        let mut found = HashMap::new();
        for (id, file, past) in &named {
            let seat = self
                .tabs
                .iter()
                .find(|t| t.id == *id)
                .is_some_and(|t| t.kept.is_some());
            let end = match seat {
                true => self.restored(id)?,
                false => None,
            };
            if let Some(end) = end {
                // (The holder has what comes after.)
                let truth = self.truths.get_mut(id).unwrap();
                truth.saved = truth.saved.within(0, end as usize);
                found.insert(id.clone(), end as usize);
            } else if let Some(&end) = self.over.get(id) {
                let truth = self.truths.get_mut(id).unwrap();
                truth.saved = truth.saved.within(0, end);
            }
            self.nothing_lost(id, file, *past, Some(ended))?;
            self.learn(id, file);
        }
        let ids: Vec<String> = self
            .tabs
            .iter()
            .map(|t| t.id.clone())
            .chain(self.past.iter().map(|p| p.id.clone()))
            .collect();
        for id in ids {
            let truth = &self.truths[&id];
            let there = truth.unsettled
                || truth.saved == Spans::default()
                || named.iter().any(|(n, ..)| *n == id);
            ensure(there, || format!("{id} is not in the index"))?;
        }
        // (Known: with no range in the index, one that cannot be read when the
        // host starts is taken for none.)
        let unread = if self.seats || !self.ranged() || self.any(4) > 0 {
            0
        } else {
            self.any(4)
        };
        fault::unreadable(unread);
        let read = read_store(&self.dir.store());
        fault::unreadable(0);
        (self.writer, self.resync) = writer_at(&self.dir, &self.room);
        (self.seen, self.waiting, self.unwritten) = (0, None, Unwritten::default());
        self.over.clear();
        let mut before = std::mem::take(&mut self.tabs);
        self.past.clear();
        for (session, disk) in read.plan.sessions.into_iter().zip(&read.on_disk) {
            let truth = self.truths.get_mut(&session.id).unwrap();
            truth.unsettled = false;
            let start = disk.start as usize;
            let end = start + session.scrollback.len();
            let kept = found.get(&session.id).and_then(|&end| {
                Some((
                    end,
                    before
                        .iter_mut()
                        .find(|t| t.id == session.id)?
                        .kept
                        .take()?,
                ))
            });
            let (saved_to, base) = match &kept {
                Some((end, _)) => (*end, start.min(*end)),
                None => {
                    let lost = truth.saved.within(end, usize::MAX);
                    ensure(lost == Spans::default(), || {
                        format!("{} goes on in front of {lost:?}", session.id)
                    })?;
                    truth.stream.resize(end, 0);
                    (end, start)
                }
            };
            let kept = kept.map(|(_, kept)| Kept {
                started: false,
                ..kept
            });
            self.tabs.push(Tab {
                id: session.id,
                base,
                saved_to: Some(saved_to),
                taken: saved_to,
                disk_from: disk.from as usize,
                adopt: None,
                kept,
            });
            if self.tabs.last().unwrap().kept.is_none() {
                self.put_out(self.tabs.len() - 1, 32);
            }
        }
        for past in read.plan.past {
            let disk = past.on_disk.clone().unwrap();
            let file = disk
                .file
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            // (Known: no range in the index, of a file that has one.)
            if (disk.from, disk.start) == (0, 0) && self.begins(&file).is_some_and(|from| from > 0)
            {
                self.known += 1;
                continue;
            }
            self.truths.get_mut(&past.id).unwrap().unsettled = false;
            let mut record = super::past(&past.id, b"");
            Arc::make_mut(&mut record).on_disk = Some(disk);
            self.past.push(record);
        }
        Ok(())
    }

    // --- A round ---------------------------------------------------------

    fn step(&mut self) -> Checked {
        let (tabs, past) = (self.tabs.len(), self.past.len());
        let what = self.any(20);
        let mut say = format!("{what}:");
        match what {
            0..=2 if tabs < 3 => {
                let truth = Truth::default();
                self.open(truth, 0, 0, None);
            }
            3..=7 if tabs > 0 => {
                let (at, bytes) = (
                    self.one_of(tabs),
                    [100, 3_000, 70_000, 150_000][self.any(4)],
                );
                say += &format!(" {} +{bytes}", self.tabs[at].id);
                self.put_out(at, bytes);
            }
            8..=10 if tabs > 0 => {
                let at = self.one_of(tabs);
                say += &format!(" close {}", self.tabs[at].id);
                self.close(at);
            }
            11 | 12 if tabs > 0 => {
                // Closed, and taken back before that is written.
                let at = self.one_of(tabs);
                say += &format!(" close and reopen {}", self.tabs[at].id);
                self.close(at);
                self.save(false, usize::MAX, Stop::Crash)?;
                self.reopen(self.past.len() - 1);
            }
            13 | 14 if past > 0 => {
                let at = self.one_of(past);
                say += &format!(" reopen {}", self.past[at].id);
                self.reopen(at);
            }
            15 if past > 0 => {
                let at = self.one_of(past);
                say += &format!(" delete {}", self.past[at].id);
                self.past.remove(at);
            }
            16 => fault::room([8_000, 8_000, usize::MAX][self.any(3)]),
            17 => {
                let free = [SHORT_BELOW - 1, SHORT_BELOW - 1, EASED_FROM][self.any(3)];
                self.room.store(free, Ordering::Relaxed);
                say += &format!(" free {}", free == EASED_FROM);
            }
            18 if tabs > 0 => {
                // Memory lets go of the front.
                let (at, keep) = (self.one_of(tabs), [1_000, 70_000][self.any(2)]);
                let tab = &mut self.tabs[at];
                tab.base = tab
                    .base
                    .max(self.truths[&tab.id].stream.len().saturating_sub(keep));
                say += &format!(" {} keeps {keep}", tab.id);
            }
            19 => {
                self.log.push("next host".into());
                return self.next_host(Stop::Full(0));
            }
            _ => {}
        }
        let (mut step, mut stop) = (usize::MAX, Stop::Crash);
        let mut unread = 0;
        match self.any(12) {
            0 | 1 => (step, stop) = (self.any(30), Stop::Full(1)),
            2 => (step, stop) = (self.any(30), Stop::Full(3)),
            3 => (step, stop) = (0, Stop::Full(usize::MAX)),
            4 => (step, stop) = (self.any(45), Stop::Crash),
            5 | 6 => unread = [1, 2, 5, 1_000][self.any(4)],
            7 => self.unwell = self.any(5),
            _ => {}
        }
        if self.unwell > 0 {
            (self.unwell, unread) = (self.unwell - 1, 1_000);
        }
        let written = self.any(5) > 0;
        fault::unreadable(unread);
        let done = self.save(written, step, stop);
        fault::unreadable(0);
        self.log.push(format!(
            "{say} written {written} {step} {stop:?} unread {unread} -> {done:?} {}",
            self.files()
        ));
        match done? {
            Some(_) => Ok(()),
            None => self.next_host(Stop::Crash),
        }
    }

    /// Nothing is refused any more: everything is there, and nothing else.
    fn healed(&mut self) -> Checked {
        fault::room(usize::MAX);
        self.room.store(EASED_FROM, Ordering::Relaxed);
        for n in 0..5 {
            let done = self.save(true, usize::MAX, Stop::Crash)?;
            ensure(n < 2 || done == Some(true), || {
                format!("save {n} is still refused")
            })?;
        }
        let named = self.named();
        ensure(named.len() == self.tabs.len() + self.past.len(), || {
            "the index names others".into()
        })?;
        for (id, file, past) in &named {
            let there = self.nothing_lost(id, file, *past, None)?;
            if let Some(tab) = self.tabs.iter().find(|t| t.id == *id) {
                let end = self.truths[id].stream.len();
                let lost = Spans(vec![(tab.base, end)]).without(&there);
                ensure(lost == Spans::default(), || {
                    format!("{id}: {lost:?} was in memory and is not saved")
                })?;
            }
        }
        for name in self.dir.names() {
            let of = name.replace(".marks", ".log");
            let of = piece_of(&of).map_or(of, |(of, _)| of);
            let wanted = of.ends_with(".tmp") || named.iter().any(|(_, file, _)| *file == of);
            ensure(wanted, || format!("{name} stays, and nothing names it"))?;
        }
        Ok(())
    }
}

fn round(seed: u64) -> (World, Checked) {
    let mut world = World::new(seed);
    let done = (0..STEPS).try_for_each(|_| world.step()).and_then(|()| {
        world.log.push("healed".into());
        world.healed()?;
        world.next_host(Stop::Full(0))?;
        world.healed()
    });
    fault::room(usize::MAX);
    fault::unreadable(0);
    (world, done)
}

#[test]
fn whatever_is_opened_closed_or_refused_saved_history_stays() {
    let var = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
    let rounds = var("BT_MODEL_ROUNDS").unwrap_or(ROUNDS);
    let first = var("BT_MODEL_SEED").unwrap_or(0);
    let (mut failed, mut known, mut receipts) = (Vec::new(), 0, 0);
    for seed in first..first + rounds {
        let (world, done) = round(seed);
        (known, receipts) = (known + world.known, receipts + world.receipts);
        if let Err(why) = done {
            if var("BT_MODEL_LOG").is_some() {
                world.log.iter().for_each(|line| eprintln!("  {line}"));
            }
            failed.push(format!("seed {seed}: {why}"));
        }
    }
    eprintln!(
        "{rounds} rounds, {known} known losses, {receipts} receipts, {} failed",
        failed.len()
    );
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    assert!(rounds < 50 || receipts > 50, "{receipts}");
}
