//! History, index and recovery record in one save (BT-003 FR-87, AC-75):
//! stopped at every step that changes the disk, and read back cold.
use super::{open, past, writer, TempDir};
use crate::split::fault::{self, Stop};
use crate::split::recovery::{restore, Kept, Owner, Refused, Restored, Retained, Seat};
use crate::split::recovery_record::Record;
use crate::split::{
    index_backup_path, index_path, read_whole, FreeSpace, OpenSave, Snapshot, Valve, Whole, Writer,
    EASED_FROM, SHORT_BELOW,
};
use crate::store::read_store;
use crate::supervisor::replay::{Decoder, Point};
use crate::update::process::ProcessId;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const PREFIX: &[u8] = b"history before this PTY\n";
const ID: &str = "seat-7";

/// A host with one retained tab and an ordinary one, and what the retained
/// tab ever put out.
struct Host {
    dir: TempDir,
    writer: Writer,
    room: Arc<AtomicU64>,
    decoder: Decoder,
    seat: Seat,
    lock: Option<crate::session_lock::Lock>,
    /// The session's whole stream, and how much of it was in a save.
    stream: Vec<u8>,
    brought: usize,
    /// How much of the stream's end memory keeps.
    memory: usize,
    started: bool,
    lost_to: Option<u64>,
}

fn seat() -> Seat {
    Seat {
        area: [1; 16],
        boot: [2; 16],
        holder: ProcessId {
            pid: 42,
            created: 123,
        },
        id: ID.into(),
        birth: [3; 16],
        assignment: json!(0),
        launch_revision: None,
        lock_revision: None,
        history_start: PREFIX.len() as u64,
    }
}

fn owner(seat: &Seat) -> Owner {
    Owner {
        area: seat.area,
        boot: seat.boot,
        holder: seat.holder,
        id: seat.id.clone(),
        birth: seat.birth,
    }
}

fn records(dir: &TempDir) -> PathBuf {
    dir.0.join("records")
}

/// Lines that say where they are, so that no two stretches are alike.
fn text(from: usize, bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < bytes {
        out.extend_from_slice(format!("{:015}\n", from + out.len()).as_bytes());
    }
    out
}

fn writer_at(dir: &TempDir, room: &Arc<AtomicU64>) -> Writer {
    let room = room.clone();
    let free = FreeSpace::new(move |_| Some(room.load(Ordering::Relaxed)));
    writer(dir).0.with_valve(Arc::new(Valve::default()), free)
}

impl Host {
    /// The tab had another PTY before; that is saved.
    fn new() -> Self {
        let dir = TempDir::new();
        fs::create_dir(records(&dir)).unwrap();
        let room = Arc::new(AtomicU64::new(EASED_FROM));
        let mut host = Host {
            writer: writer_at(&dir, &room),
            dir,
            room,
            decoder: Decoder::new(seat().birth, 100),
            seat: seat(),
            lock: None,
            stream: PREFIX.to_vec(),
            brought: 0,
            memory: usize::MAX,
            started: true,
            lost_to: None,
        };
        let snapshot = host.snapshot();
        host.writer.save(&snapshot).unwrap();
        host.brought = host.stream.len();
        host
    }

    fn put_out(&mut self, bytes: usize) {
        let at = self.stream.len() as u64 - self.seat.history_start;
        let out = text(self.stream.len(), bytes);
        self.stream.extend(self.decoder.feed(at, &out).unwrap());
    }

    fn point(&self) -> Point {
        self.decoder.checkpoint().unwrap()
    }

    fn snapshot(&self) -> Snapshot {
        let start = self.stream.len().saturating_sub(self.memory);
        let tab = OpenSave {
            lock: self.lock.clone(),
            ..open(
                ID,
                start as u64,
                self.brought as u64,
                &self.stream[self.brought..],
            )
        };
        Snapshot {
            open: vec![open("other", 0, 0, b"another tab\n"), tab],
            past: vec![past("gone", b"closed\n")],
            ..Snapshot::default()
        }
    }

    fn save(&mut self) -> Kept {
        let seats = [Retained {
            seat: self.seat.clone(),
            point: self.point(),
            started: self.started,
            lost_to: self.lost_to,
        }];
        let snapshot = self.snapshot();
        let (store, records) = (self.dir.store(), records(&self.dir));
        self.writer
            .save_retained(&snapshot, &store, &records, &seats)
    }

    fn saved(&mut self) {
        let kept = self.save();
        kept.saved.unwrap();
        let point = self.point();
        let receipt = kept.seats.into_iter().next().unwrap().unwrap();
        assert_eq!(
            (receipt.birth, receipt.raw, receipt.out),
            (self.seat.birth, point.raw, point.out)
        );
        self.brought = self.stream.len();
    }

    fn restored(&self) -> Result<Restored, Refused> {
        restore(
            &read_store(&self.dir.store()),
            &records(&self.dir),
            &owner(&self.seat),
        )
    }

    /// What is read back is one of `points`, proved byte by byte, and what
    /// follows it on disk is what the PTY put out there.
    fn verified(&self, points: &[&Point]) -> Restored {
        let restored = self.restored().expect("a pair that verifies");
        let point = points
            .iter()
            .find(|p| (p.raw, p.out) == (restored.raw, restored.out))
            .expect("one of the places that were saved");
        let read = restored.point(point.witness()).unwrap();
        assert_eq!(read.tail, point.tail);
        assert_eq!(restored.history_end, PREFIX.len() as u64 + point.out);
        let reading = read_store(&self.dir.store());
        let at = reading.plan.sessions.iter().position(|s| s.id == ID);
        let at = at.expect("the tab");
        let bytes = &reading.plan.sessions[at].scrollback;
        let start = reading.on_disk[at].start as usize;
        assert_eq!(&self.stream[start..start + bytes.len()], &bytes[..]);
        assert_eq!(
            (start + bytes.len()) as u64,
            restored.history_end + restored.behind
        );
        restored
    }

    /// The host is gone. The next one goes on from what it reads…
    fn taken_over(&mut self) {
        let restored = self.restored().unwrap();
        self.writer = writer_at(&self.dir, &self.room);
        self.started = false;
        // The holder gives the output from there again.
        self.brought = restored.history_end as usize;
    }

    /// …and gets its receipt.
    fn next(mut self) -> Self {
        let point = self.point();
        self.taken_over();
        self.saved();
        let read = self.verified(&[&point]);
        assert_eq!((read.behind, read.lock_agrees), (0, true));
        self
    }

    /// All that is read of the history, its earlier pieces too, is what was
    /// put out there.
    fn true_to_the_stream(&self) -> bool {
        let history = crate::split::history_dir(&self.dir.store());
        let mut right = true;
        read_whole(
            Some(&history),
            ID,
            (self.stream.len() as u64, b""),
            |part| {
                if let Whole::Bytes(at, b) = part {
                    right &= self.stream[at as usize..].starts_with(b);
                }
                right
            },
        )
        .unwrap();
        right
    }

    fn whole(&self) -> (Vec<u8>, u64) {
        let (mut bytes, mut gap) = (Vec::new(), 0);
        let history = crate::split::history_dir(&self.dir.store());
        read_whole(
            Some(&history),
            ID,
            (self.stream.len() as u64, b""),
            |part| {
                match part {
                    Whole::Bytes(_, b) => bytes.extend_from_slice(b),
                    Whole::Gap(n) => gap += n,
                }
                true
            },
        )
        .unwrap();
        (bytes, gap)
    }
}

/// Stops the last save of `stage` at each of its steps, in each way.
fn at_every_step(stage: impl Fn() -> (Host, Option<Point>), kept_whole: bool) {
    let (mut host, _) = stage();
    let steps = fault::at(usize::MAX, Stop::Crash, || host.saved()).1;
    assert!(steps > 10, "{steps}");
    for step in 0..steps {
        for stop in [Stop::Crash, Stop::Full(1), Stop::Full(usize::MAX)] {
            let (mut host, before) = stage();
            let after = host.point();
            let kept = fault::at(step, stop, || host.save()).0;
            assert_eq!(kept.is_none(), stop == Stop::Crash);
            let receipt = kept.is_some_and(|kept| kept.seats[0].is_ok());
            match (&before, host.restored()) {
                (_, _) if receipt => {
                    host.verified(&[&after]);
                }
                (Some(before), _) => {
                    host.verified(&[before, &after]);
                }
                // The first record: there is none, or it is right.
                (None, Err(why)) => assert_eq!(why, Refused::NoRecord),
                (None, Ok(_)) => {
                    host.verified(&[&after]);
                }
            }
            let mut host = if stop == Stop::Crash && before.is_some() {
                host.next()
            } else if stop == Stop::Crash {
                continue;
            } else {
                // The coordinator brings the same again, with what is new.
                host.saved();
                host.verified(&[&after]);
                host
            };
            host.put_out(100);
            host.saved();
            let last = host.point();
            host.verified(&[&last]);
            if kept_whole {
                assert!(host.whole() == (host.stream.clone(), 0), "{step} {stop:?}");
            }
        }
    }
}

fn saved_once() -> Host {
    let mut host = Host::new();
    host.put_out(100_000);
    host.saved();
    host
}

#[test]
fn an_append_leaves_a_pair_that_verifies_at_every_step() {
    at_every_step(
        || {
            let mut host = saved_once();
            let before = host.point();
            host.put_out(5_000);
            (host, Some(before))
        },
        true,
    );
}

#[test]
fn an_append_longer_than_the_proof_leaves_a_pair_that_verifies_at_every_step() {
    at_every_step(
        || {
            let mut host = saved_once();
            let before = host.point();
            host.put_out(200_000);
            (host, Some(before))
        },
        true,
    );
}

#[test]
fn a_change_of_the_lock_alone_leaves_a_pair_that_verifies_at_every_step() {
    at_every_step(
        || {
            let mut host = saved_once();
            let before = host.point();
            let lock = crate::session_lock::Lock::issue("me".into()).0;
            host.seat.lock_revision = Some(lock.info.revision.clone());
            host.lock = Some(lock);
            (host, Some(before))
        },
        true,
    );
}

#[test]
fn a_first_save_leaves_no_record_or_one_that_verifies_at_every_step() {
    at_every_step(
        || {
            let mut host = Host::new();
            host.put_out(3_000);
            (host, None)
        },
        true,
    );
}

/// Nobody knows yet whether the PTY of a tab is still there: a disk that is
/// short of space does not take away what its record needs.
#[test]
fn a_tab_that_waits_keeps_its_whole_history() {
    for held in [true, false] {
        let mut host = saved_once();
        host.put_out(300_000);
        host.saved();
        let point = host.point();
        host.writer = writer_at(&host.dir, &host.room);
        host.memory = 1_000;
        host.room.store(SHORT_BELOW - 1, Ordering::Relaxed);
        let mut snapshot = host.snapshot();
        snapshot.held.extend(held.then(|| ID.to_owned()));
        let (store, records) = (host.dir.store(), records(&host.dir));
        let kept = host.writer.save_retained(&snapshot, &store, &records, &[]);
        kept.saved.unwrap();
        let file = fs::metadata(host.dir.history("open-seat-7.log")).unwrap();
        assert_eq!(file.len() > 300_000, held);
        match held {
            true => drop(host.verified(&[&point])),
            false => assert!(host.restored().is_err()),
        }
    }
}

/// The host could not read the history when it started: its memory has nothing
/// of it. The file is still what the PTY put out, and stays that.
#[test]
fn a_tab_that_waits_with_no_history_read_loses_nothing_on_disk() {
    for many in 0..5 {
        for between_the_renames in [false, true] {
            let mut host = saved_once();
            host.put_out(300_000);
            host.saved();
            let point = host.point();
            if between_the_renames {
                let store = host.dir.store();
                fs::rename(index_path(&store), index_backup_path(&store)).unwrap();
            }
            host.writer = writer_at(&host.dir, &host.room);
            let mut snapshot = host.snapshot();
            snapshot.open[1] = open(ID, 0, 0, b"");
            snapshot.held.push(ID.to_owned());
            let (store, records) = (host.dir.store(), records(&host.dir));
            fault::unreadable(many);
            for _ in 0..2 {
                // (The other tab may be the one that is refused.)
                let kept = host.writer.save_retained(&snapshot, &store, &records, &[]);
                fault::unreadable(0);
                assert!(kept.saved.is_ok() || many > 0);
                host.verified(&[&point]);
            }
            assert!(host.whole() == (host.stream.clone(), 0));
        }
    }
}

/// The same, and the index cannot be used at that moment either: then the
/// file says it, and where nothing does, nothing is written.
#[test]
fn a_tab_that_waits_loses_nothing_without_an_index_either() {
    let store = |host: &Host| host.dir.store();
    let spoil: [(&str, &dyn Fn(&Host)); 4] = [
        ("damaged", &|host| fs::write(index_path(&store(host)), b"{").unwrap()),
        ("unknown", &|host| {
            let text = fs::read_to_string(index_path(&store(host))).unwrap();
            let mut index: Value = serde_json::from_str(&text).unwrap();
            index["version"] = json!(99);
            fs::write(index_path(&store(host)), index.to_string()).unwrap();
        }),
        ("no entry", &|host| {
            let text = fs::read_to_string(index_path(&store(host))).unwrap();
            let mut index: Value = serde_json::from_str(&text).unwrap();
            index["sessions"].as_array_mut().unwrap().retain(|s| s["id"] != ID);
            fs::write(index_path(&store(host)), index.to_string()).unwrap();
        }),
        ("none", &|host| {
            fs::remove_file(index_path(&store(host))).unwrap();
            let _ = fs::remove_file(index_backup_path(&store(host)));
        }),
    ];
    for (how, spoil) in spoil {
        for many in 0..5 {
            let mut host = saved_once();
            host.put_out(300_000);
            host.saved();
            let point = host.point();
            spoil(&host);
            host.writer = writer_at(&host.dir, &host.room);
            let mut snapshot = host.snapshot();
            snapshot.open[1] = open(ID, 0, 0, b"");
            snapshot.held.push(ID.to_owned());
            let (store, records) = (host.dir.store(), records(&host.dir));
            fault::unreadable(many);
            let kept = host.writer.save_retained(&snapshot, &store, &records, &[]);
            fault::unreadable(0);
            if kept.saved.is_ok() {
                host.verified(&[&point]);
            }
            for _ in 0..2 {
                // (Also by the way that knows of no records.)
                host.writer.save(&snapshot).unwrap();
                host.verified(&[&point]);
            }
            assert!(host.whole() == (host.stream.clone(), 0), "{how} {many}");
        }
    }
}

/// A tab waits whose history is only in memory: it is written, and again
/// when that failed.
#[test]
fn what_only_memory_has_of_a_tab_that_waits_is_written() {
    for step in 0..20 {
        let dir = TempDir::new();
        let room = Arc::new(AtomicU64::new(EASED_FROM));
        let mut writer = writer_at(&dir, &room);
        let mut snapshot = Snapshot {
            open: vec![open(ID, 0, 0, b"only in memory\n")],
            ..Snapshot::default()
        };
        snapshot.held.push(ID.to_owned());
        let _ = fault::at(step, Stop::Full(1), || writer.save(&snapshot));
        writer.save(&snapshot).unwrap();
        let read = read_store(&dir.store());
        assert_eq!(read.plan.sessions[0].scrollback, b"only in memory\n", "{step}");
    }
}

/// The shell of a tab has ended after a save whose bytes did not get to the
/// disk, and the disk is short: no piece is made of them.
#[test]
fn a_tab_that_ends_leaves_no_piece_that_is_not_right() {
    let failed = |step| {
        let mut host = saved_once();
        host.put_out(300_000);
        host.saved();
        host.put_out(200_000);
        let kept = fault::at(step, Stop::Full(1), || host.save()).0.unwrap();
        (kept.seats[0].is_err() && !host.writer.suspect.is_empty()).then_some(host)
    };
    let mut stages = 0;
    for first in 0..30 {
        for step in 0..20 {
            let Some(mut host) = failed(first) else {
                break;
            };
            stages += 1;
            let file = host.dir.history("open-seat-7.log");
            let mut bytes = fs::read(&file).unwrap();
            for byte in bytes.iter_mut().skip(16 + host.brought + 1_000).take(500) {
                *byte ^= 1;
            }
            fs::write(&file, &bytes).unwrap();
            host.room.store(SHORT_BELOW - 1, Ordering::Relaxed);
            host.memory = 1_000;
            let snapshot = host.snapshot();
            let done = fault::at(step, Stop::Full(1), || {
                host.writer.mend(ID, 0);
                host.writer.save(&snapshot)
            });
            if done.0.unwrap().is_err() {
                host.writer.save(&snapshot).unwrap();
            }
            assert!(host.true_to_the_stream(), "{first} {step}");
        }
    }
    assert!(stages > 20, "{stages}");
}

/// Nor is an ordinary history that cannot be read, at however many saves.
#[test]
fn an_ordinary_history_is_not_taken_for_none_either() {
    for many in 0..8 {
        let mut host = saved_once();
        host.writer = writer_at(&host.dir, &host.room);
        host.memory = 10_000;
        host.put_out(1_000);
        fault::unreadable(many);
        for _ in 0..4 {
            host.brought = host.stream.len() - host.memory;
            let _ = host.writer.save(&host.snapshot());
        }
        fault::unreadable(0);
        host.writer.save(&host.snapshot()).unwrap();
        assert!(host.whole() == (host.stream.clone(), 0), "{many}");
    }
}

/// One that is never readable again is put aside, whole, and its tab and the
/// others are saved.
#[test]
fn a_history_that_stays_unreadable_is_kept_and_ends_nothing() {
    let mut host = saved_once();
    host.writer = writer_at(&host.dir, &host.room);
    let there = fs::read(host.dir.history("open-seat-7.log")).unwrap();
    host.memory = 10_000;
    host.brought = host.stream.len() - host.memory;
    let mut snapshot = host.snapshot();
    snapshot.open.remove(0);
    let mut refused = 0;
    host.writer.patience = std::time::Duration::from_millis(30);
    fault::unreadable(usize::MAX);
    while host.writer.save(&snapshot).is_err() {
        refused += 1;
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    fault::unreadable(0);
    assert!(refused > 1);
    let read = read_store(&host.dir.store());
    assert_eq!(read.plan.sessions[0].scrollback, host.stream[host.brought..]);
    let dir = crate::split::history_dir(&host.dir.store());
    for _ in 0..3 {
        host.writer.save(&snapshot).unwrap();
    }
    let mut files = fs::read_dir(dir).unwrap().map(|f| f.unwrap().path());
    assert!(files.any(|f| fs::read(f).unwrap() == there));
}

/// A tab is closed while its history cannot be read: that waits for it.
#[test]
fn a_history_that_cannot_be_read_outlasts_its_tab() {
    for many in 0..14 {
        for start in [0, 90_000] {
            let mut host = saved_once();
            host.writer = writer_at(&host.dir, &host.room);
            let end = host.stream.len();
            let last = open(ID, start as u64, end as u64, b"");
            let mut record = past(ID, &host.stream[start..]);
            Arc::make_mut(&mut record).closed = Some(crate::split::Closed {
                last,
                disk_from: 0,
            });
            let snapshot = Snapshot {
                past: vec![record],
                ..Snapshot::default()
            };
            fault::unreadable(many);
            for _ in 0..3 {
                let _ = host.writer.save(&snapshot);
            }
            fault::unreadable(0);
            for _ in 0..3 {
                host.writer.save(&snapshot).unwrap();
            }
            let dir = crate::split::history_dir(&host.dir.store());
            let files = fs::read_dir(dir).unwrap().map(|f| f.unwrap().path());
            let whole = files.filter(|f| fs::read(f).unwrap().ends_with(&host.stream));
            assert_eq!(whole.count(), 1, "{many} {start}");
        }
    }
}

/// The save that closes a tab is refused, and what comes next is another host
/// (`ends`), the tab opened again (`opens`, refused `many` times), or both.
#[test]
fn a_history_whose_tab_was_closed_unread_is_found_again() {
    for (ends, opens) in [(true, false), (false, true), (true, true)] {
        for many in 0..5 {
            let mut host = saved_once();
            let end = host.stream.len();
            let start = 90_000;
            let last = open(ID, start as u64, end as u64, b"");
            let mut record = past(ID, &host.stream[start..]);
            Arc::make_mut(&mut record).closed = Some(crate::split::Closed {
                last,
                disk_from: 0,
            });
            let mut snapshot = Snapshot {
                past: vec![record.clone()],
                ..Snapshot::default()
            };
            host.writer = writer_at(&host.dir, &host.room);
            fault::unreadable(9);
            host.writer.save(&snapshot).unwrap_err();
            fault::unreadable(0);
            let mut closed = record.closed.clone();
            if ends {
                host.writer = writer_at(&host.dir, &host.room);
                closed = None;
                let read = read_store(&host.dir.store()).plan.past.remove(0);
                let disk = read.on_disk.clone().unwrap();
                assert_eq!((disk.from, disk.start), (0, start as u64));
                let past = Arc::make_mut(&mut snapshot.past[0]);
                (past.closed, past.on_disk) = (None, read.on_disk);
                past.scrollback.clear();
                assert_eq!(past.history().unwrap(), &host.stream[start..]);
            }
            if opens {
                let mut tab = open("again", start as u64, start as u64, &host.stream[start..]);
                let past_id = ID.to_owned();
                tab.adopt = Some(Arc::new(crate::split::Adopt { past_id, closed }));
                (snapshot.past, snapshot.open) = (Vec::new(), vec![tab]);
            }
            for n in 0..6 {
                fault::unreadable(if n < 3 { many } else { 0 });
                let _ = host.writer.save(&snapshot);
                fault::unreadable(0);
                if let Some(tab) = snapshot.open.first_mut() {
                    // (The first save takes the last one of the closed tab.)
                    let past_id = ID.to_owned();
                    tab.adopt = Some(Arc::new(crate::split::Adopt { past_id, closed: None }));
                }
            }
            host.writer.save(&snapshot).unwrap();
            let index = fs::read(index_path(&host.dir.store())).unwrap();
            let index: Value = serde_json::from_slice(&index).unwrap();
            let kind = if opens { "sessions" } else { "past_sessions" };
            let file = index[kind][0]["history"]["file"].as_str().unwrap();
            let bytes = fs::read(host.dir.history(file)).unwrap();
            assert!(bytes[16..] == host.stream, "{ends} {opens} {many} {file}");
        }
    }
}

/// All of `stream` is in the files that the index names for its first entry
/// of `kind`.
fn all_there(host: &Host, kind: &str) -> bool {
    all_but(host, kind, 0..0)
}

/// [`all_there`], but for `never`, which no save brought.
fn all_but(host: &Host, kind: &str, never: std::ops::Range<usize>) -> bool {
    let index = fs::read(index_path(&host.dir.store())).unwrap();
    let index: Value = serde_json::from_slice(&index).unwrap();
    let history = &index[kind][0]["history"];
    let earlier = history["earlier"].as_array().into_iter().flatten();
    let mut have = vec![false; host.stream.len()];
    for file in earlier.chain([history]) {
        let bytes = fs::read(host.dir.history(file["file"].as_str().unwrap())).unwrap();
        let from = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
        let bytes = &bytes[16..];
        if !host.stream[from..].starts_with(bytes) {
            return false;
        }
        have[from..from + bytes.len()].fill(true);
    }
    have[never].fill(true);
    have.iter().all(|&there| there)
}

/// The tab `ID` was closed, and opened again as `again`.
fn opened_again(from: usize, start: usize, stream: &[u8], closed: Option<crate::split::Closed>) -> Snapshot {
    let mut tab = open("again", start as u64, from as u64, &stream[from..]);
    let past_id = ID.to_owned();
    tab.adopt = Some(Arc::new(crate::split::Adopt { past_id, closed }));
    Snapshot {
        open: vec![tab],
        ..Snapshot::default()
    }
}

/// The disk has room for short writes only, and later for all, but is short
/// all the while: a tab that goes on from a past session keeps all of it.
#[test]
fn a_past_session_opened_again_on_a_nearly_full_disk_keeps_its_history() {
    for stays in [false, true] {
        let mut host = saved_once();
        host.put_out(200_000);
        host.saved();
        let end = host.stream.len();
        let first = Snapshot {
            past: vec![{
                let mut record = past(ID, &host.stream);
                let last = open(ID, 0, end as u64, b"");
                Arc::make_mut(&mut record).closed = Some(crate::split::Closed { last, disk_from: 0 });
                record
            }],
            ..Snapshot::default()
        };
        host.writer.save(&first).unwrap();
        host.room.store(SHORT_BELOW - 1, Ordering::Relaxed);
        fault::room(8_000);
        host.stream.extend(vec![b'n'; 300_000]);
        let start = host.stream.len() - 70_000;
        // (What it put out is more than memory keeps by the second one.)
        for from in [end, start, start] {
            let save = opened_again(from, start.min(from), &host.stream, None);
            assert!(host.writer.save(&save).is_err());
        }
        fault::room(usize::MAX);
        let mut snapshot = opened_again(start, start, &host.stream, None);
        if !stays {
            let mut record = past("again", &host.stream[start..]);
            let last = snapshot.open.remove(0);
            Arc::make_mut(&mut record).closed = Some(crate::split::Closed { last, disk_from: 0 });
            snapshot.past.push(record);
        }
        for _ in 0..4 {
            host.writer.save(&snapshot).unwrap();
        }
        let kind = ["past_sessions", "sessions"][usize::from(stays)];
        assert!(all_but(&host, kind, end..start), "{stays}");
    }
}

/// A close and a reopening come in one save, and that one is refused: the next
/// one, which does not tell of the close, still finds the history. Where there
/// never was one, the tab is saved all the same.
#[test]
fn a_tab_closed_and_opened_again_in_a_refused_save_keeps_its_history() {
    for written in [false, true] {
        for step in 0..8 {
            let mut host = saved_once();
            let saved = host.stream.len();
            host.stream.extend(b"its last words");
            let end = host.stream.len();
            if !written {
                fs::remove_file(host.dir.history(&crate::split::file_name("open", ID))).unwrap();
                host.writer = writer_at(&host.dir, &host.room);
            }
            let start = end - 1_000;
            let last = open(ID, start as u64, saved as u64, &host.stream[saved..]);
            let closed = Some(crate::split::Closed { last, disk_from: 0 });
            let first = opened_again(end, start, &host.stream, closed);
            let _ = fault::at(step, Stop::Full(2), || host.writer.save(&first));
            for _ in 0..4 {
                // (Brought whole, as after any save that was refused.)
                let next = opened_again(start, start, &host.stream, None);
                host.writer.save(&next).unwrap();
            }
            assert!(!written || all_there(&host, "sessions"), "{step}");
        }
    }
}

/// The same disk, and the tab of a long history is closed on it, whose file is
/// a piece by then: the next host finds all of it.
#[test]
fn a_tab_closed_on_a_nearly_full_disk_is_whole_for_the_next_host() {
    let mut host = saved_once();
    host.put_out(200_000);
    host.saved();
    let end = host.stream.len();
    host.room.store(SHORT_BELOW - 1, Ordering::Relaxed);
    fault::room(8_000);
    host.stream.extend(vec![b'n'; 300_000]);
    let start = host.stream.len() - 70_000;
    let tab = || open(ID, start as u64, start as u64, &host.stream[start..]);
    let mut snapshot = Snapshot {
        open: vec![tab()],
        ..Snapshot::default()
    };
    for _ in 0..2 {
        assert!(host.writer.save(&snapshot).is_err());
    }
    let mut record = past(ID, &host.stream[start..]);
    Arc::make_mut(&mut record).closed = Some(crate::split::Closed { last: tab(), disk_from: 0 });
    snapshot.open.clear();
    snapshot.past.push(record);
    for _ in 0..2 {
        assert!(host.writer.save(&snapshot).is_err());
    }
    fault::room(usize::MAX);

    host.writer = writer_at(&host.dir, &host.room);
    let read = read_store(&host.dir.store()).plan.past.remove(0);
    let file = read.on_disk.as_ref().unwrap().file.clone();
    assert!(file.exists(), "{file:?}");
    let record = Arc::make_mut(&mut snapshot.past[0]);
    (record.closed, record.on_disk) = (None, read.on_disk);
    record.scrollback.clear();
    for _ in 0..3 {
        host.writer.save(&snapshot).unwrap();
    }
    let next = opened_again(start, start, &host.stream, None);
    for _ in 0..4 {
        host.writer.save(&next).unwrap();
    }
    assert!(all_but(&host, "sessions", end..start));
}

/// Closed and opened again twice while nothing can be taken over: what the
/// first tab had is still found.
#[test]
fn a_tab_opened_again_twice_while_nothing_can_be_read_keeps_its_history() {
    let adopt = |past_id: &str, closed| {
        let past_id = past_id.to_owned();
        Some(Arc::new(crate::split::Adopt { past_id, closed }))
    };
    for refused in [1, 2] {
        let mut host = saved_once();
        let end = host.stream.len();
        let start = end - 1_000;
        let last = open(ID, start as u64, end as u64, b"");
        let mut second = open("second", start as u64, end as u64, b"");
        second.adopt = adopt(ID, Some(crate::split::Closed { last, disk_from: 0 }));
        let mut third = open("third", start as u64, end as u64, b"");
        third.adopt = adopt("second", Some(crate::split::Closed { last: second, disk_from: 0 }));
        let mut snapshot = Snapshot {
            open: vec![third],
            ..Snapshot::default()
        };
        for _ in 0..refused {
            fault::unreadable(1_000);
            assert!(host.writer.save(&snapshot).is_err());
            fault::unreadable(0);
            snapshot.open[0] = open("third", start as u64, start as u64, &host.stream[start..]);
            snapshot.open[0].adopt = adopt("second", None);
        }
        for _ in 0..4 {
            host.writer.save(&snapshot).unwrap();
        }
        assert!(all_there(&host, "sessions"));
        let left = fs::read_dir(crate::split::history_dir(&host.dir.store())).unwrap();
        let left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
        assert!(left.iter().all(|name| name.to_string_lossy().contains("third")), "{left:?}");
    }
}

/// The past session's file can't be read for a while when its tab is opened
/// again: it is still there for the save that can.
#[test]
fn a_past_session_that_cannot_be_read_when_it_is_opened_again_stays() {
    let mut host = saved_once();
    let end = host.stream.len();
    let mut record = past(ID, &host.stream);
    let last = open(ID, 0, end as u64, b"");
    Arc::make_mut(&mut record).closed = Some(crate::split::Closed { last, disk_from: 0 });
    let first = Snapshot {
        past: vec![record],
        ..Snapshot::default()
    };
    for _ in 0..3 {
        host.writer.save(&first).unwrap();
    }
    let next = opened_again(end, end - 1_000, &host.stream, None);
    for _ in 0..3 {
        fault::unreadable(1_000);
        assert!(host.writer.save(&next).is_err());
        fault::unreadable(0);
    }
    for _ in 0..3 {
        host.writer.save(&next).unwrap();
    }
    assert!(all_there(&host, "sessions"));
}

/// One history can't be written, and another session is deleted: its files go
/// all the same.
#[test]
fn a_deleted_session_goes_while_another_cannot_be_saved() {
    let mut host = saved_once();
    let mut snapshot = Snapshot {
        past: vec![past("gone", b"secret")],
        open: vec![open("other", 0, 0, b"before")],
        ..Snapshot::default()
    };
    host.writer.save(&snapshot).unwrap();
    assert!(host.dir.history("past-gone.log").exists());
    snapshot.past.clear();
    fault::room(8_000);
    snapshot.open = vec![open("other", 0, 0, &[b'x'; 20_000])];
    for _ in 0..2 {
        assert!(host.writer.save(&snapshot).is_err());
    }
    fault::room(usize::MAX);
    assert!(!host.dir.history("past-gone.log").exists());
    assert!(host.dir.history("open-other.log").exists());
}

/// The disk is short when a tab is closed, so that its file is to begin again,
/// and that fails: at each step, at one save or two. The tab stays closed, is
/// opened again, or that and closed again.
#[test]
fn a_history_that_was_to_begin_again_when_its_tab_was_closed_is_whole() {
    let closed = |id: &str, last: OpenSave, memory: &[u8]| {
        let mut record = past(id, memory);
        let disk_from = 0;
        Arc::make_mut(&mut record).closed = Some(crate::split::Closed { last, disk_from });
        record
    };
    for then in ["stays", "opens", "opens and closes"] {
        for ends in [false, true] {
            for step in 0..14 {
                for stop in [Stop::Full(1), Stop::Full(2)] {
                    let mut host = saved_once();
                    host.put_out(300_000);
                    host.saved();
                    host.room.store(SHORT_BELOW - 1, Ordering::Relaxed);
                    let end = host.stream.len();
                    let start = end - 1_000;
                    let memory = host.stream[start..].to_vec();
                    let last = open(ID, start as u64, end as u64, b"");
                    let first = closed(ID, last, &memory);
                    let mut snapshot = Snapshot {
                        past: vec![first.clone()],
                        ..Snapshot::default()
                    };
                    let mut refused = 0;
                    for _ in 0..2 {
                        let done = fault::at(step, stop, || host.writer.save(&snapshot));
                        refused += usize::from(done.0.unwrap().is_err());
                    }
                    let what = format!("{then} {ends} {step} {stop:?} {refused}");
                    if ends {
                        host.writer = writer_at(&host.dir, &host.room);
                        let read = read_store(&host.dir.store()).plan.past;
                        let Some(read) = read.into_iter().find(|p| p.id == ID) else {
                            continue; // (no index was written)
                        };
                        let past = Arc::make_mut(&mut snapshot.past[0]);
                        (past.closed, past.on_disk) = (None, read.on_disk);
                        past.scrollback.clear();
                    }
                    if then != "stays" {
                        let adopt = Arc::new(crate::split::Adopt {
                            past_id: ID.to_owned(),
                            closed: snapshot.past[0].closed.clone(),
                        });
                        let mut tab = open("again", start as u64, start as u64, &memory);
                        tab.adopt = Some(adopt);
                        snapshot = Snapshot::default();
                        match then {
                            "opens" => snapshot.open.push(tab),
                            _ => snapshot.past.push(closed("again", tab, &memory)),
                        }
                        let _ = fault::at(step, stop, || host.writer.save(&snapshot));
                        if let Some(tab) = snapshot.open.first_mut() {
                            let past_id = ID.to_owned();
                            let closed = None;
                            tab.adopt = Some(Arc::new(crate::split::Adopt { past_id, closed }));
                        }
                    }
                    for _ in 0..4 {
                        host.writer.save(&snapshot).unwrap();
                    }
                    let kind = ["past_sessions", "sessions"][usize::from(then == "opens")];
                    assert!(all_there(&host, kind), "{what}");
                }
            }
        }
    }
}

/// The file is longer than the memory that goes on from it knows, and holds
/// something else there: what is brought is what counts.
#[test]
fn what_is_brought_is_not_mixed_with_what_a_longer_file_holds() {
    for more in [100, 60_000, 200_000] {
        let mut host = saved_once();
        let known = host.stream.len();
        host.put_out(50_000);
        host.saved();
        host.writer = writer_at(&host.dir, &host.room);
        host.stream.truncate(known);
        host.stream.extend((0..more).map(|n| b'a' + (n % 23) as u8));
        host.brought = known;
        host.writer.save(&host.snapshot()).unwrap();
        assert!(host.whole() == (host.stream.clone(), 0), "{more}");
    }
}

/// An ordinary tab goes on behind a write that failed, and its file is held
/// short all the same.
#[test]
fn a_failed_write_does_not_let_an_ordinary_history_grow_on_a_short_disk() {
    for step in 0..12 {
        let mut host = Host::new();
        host.memory = 100_000;
        host.room.store(SHORT_BELOW - 1, Ordering::Relaxed);
        let mut save = |stop: Option<usize>| {
            host.put_out(10_000);
            let snapshot = host.snapshot();
            let at = stop.unwrap_or(usize::MAX);
            let saved = fault::at(at, Stop::Full(1), || host.writer.save(&snapshot)).0;
            if saved.unwrap().is_ok() {
                host.brought = host.stream.len();
            }
            fs::metadata(host.dir.history("open-seat-7.log")).unwrap().len()
        };
        save(None);
        save(Some(step));
        let most = (0..60).map(|_| save(None)).max().unwrap();
        assert!(most < 300_000, "{step} {most}");
    }
}

/// Nobody has what is missing between the file and what is brought. What an
/// unfinished save left there is not kept as a piece either.
#[test]
fn a_history_that_goes_on_behind_a_hole_keeps_nothing_that_is_not_right() {
    for step in 0..30 {
        for many in 0..4 {
            let mut host = unfinished();
            host.taken_over();
            host.put_out(300_000);
            host.memory = 100_000;
            host.brought = host.stream.len() - 100_000;
            host.lost_to = Some(host.brought as u64);
            fault::unreadable(many);
            let kept = fault::at(step, Stop::Full(1), || host.save()).0.unwrap();
            fault::unreadable(0);
            let given = kept.seats[0].is_ok();
            assert!(!given || host.true_to_the_stream(), "{step} {many}");
            let done = (0..3).any(|_| host.save().seats[0].is_ok());
            assert!(done && host.true_to_the_stream(), "{step} {many}");
        }
    }
}

/// The disk becomes short of space: the file begins again with what memory
/// keeps, which is less than the proof of the record.
fn short(memory: usize) -> (Host, Option<Point>) {
    let mut host = saved_once();
    host.put_out(300_000);
    host.saved();
    let before = host.point();
    host.put_out(5_000);
    host.memory = memory;
    host.room.store(SHORT_BELOW - 1, Ordering::Relaxed);
    (host, Some(before))
}

#[test]
fn a_history_cut_for_want_of_space_leaves_a_pair_that_verifies_at_every_step() {
    let (mut host, _) = short(1_000);
    host.saved();
    let file = host.dir.history("open-seat-7.log");
    assert!(fs::metadata(file).unwrap().len() < 100_000);
    at_every_step(|| short(1_000), true);
}

/// Without a second name the history stays whole under its own: under the
/// piece's name alone, a write that fails next would leave no proof.
#[test]
fn a_history_that_cannot_have_two_names_keeps_its_own() {
    fault::linkless(true);
    let (mut host, _) = short(1_000);
    let marks = host.dir.history("open-seat-7.marks");
    fs::write(&marks, b"").unwrap();
    host.saved();
    let file = host.dir.history("open-seat-7.log");
    let len = fs::metadata(file).unwrap().len();
    assert_eq!(len, 16 + host.stream.len() as u64);
    // (Nor is there word of a piece, or its marks.)
    assert!(marks.exists());
    let index = fs::read(index_path(&host.dir.store())).unwrap();
    let index: Value = serde_json::from_slice(&index).unwrap();
    assert_eq!(index["sessions"][1]["id"], ID);
    assert_eq!(index["sessions"][1]["history"]["earlier"], Value::Null);
    at_every_step(|| short(1_000), true);
    fault::linkless(false);
}

#[test]
fn a_history_cut_again_leaves_a_pair_that_verifies_at_every_step() {
    at_every_step(
        || {
            let (mut host, _) = short(1_000);
            host.saved();
            host.put_out(200_000);
            host.saved();
            let before = host.point();
            host.put_out(5_000);
            (host, Some(before))
        },
        false,
    );
}

#[test]
fn a_host_that_dies_between_the_two_renames_restores_from_the_index_before() {
    let host = saved_once();
    let point = host.point();
    fs::rename(
        index_path(&host.dir.store()),
        index_backup_path(&host.dir.store()),
    )
    .unwrap();
    host.verified(&[&point]);
}

#[test]
fn what_does_not_verify_is_refused_with_the_reason_and_left_as_it_is() {
    let mut host = saved_once();
    let first = fs::read_dir(records(&host.dir)).unwrap().next().unwrap();
    let path = first.unwrap().path();
    let old = fs::read(&path).unwrap();
    let old_point = host.point();
    host.put_out(5_000);
    host.saved();
    let good = fs::read(&path).unwrap();
    let refused = |bytes: &[u8]| {
        fs::write(&path, bytes).unwrap();
        let why = host.restored().err();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        why
    };

    for cut in [0, 1, good.len() / 2, good.len() - 1] {
        assert_eq!(refused(&good[..cut]), Some(Refused::BadRecord));
    }
    let changed = |change: fn(&mut Value)| {
        let mut value: Value = serde_json::from_slice(&good).unwrap();
        change(&mut value);
        value.to_string().into_bytes()
    };
    for (change, why) in [
        (
            (|v| v["version"] = json!(2)) as fn(&mut Value),
            Refused::BadRecord,
        ),
        (|v| v["more"] = json!(1), Refused::BadRecord),
        (|v| v["history_end"] = json!(1), Refused::BadRecord),
        (
            |v| v["seat"]["boot"] = json!([9u8; 16].to_vec()),
            Refused::OtherPty,
        ),
        (
            |v| v["seat"]["area"] = json!([9u8; 16].to_vec()),
            Refused::OtherPty,
        ),
        (
            |v| v["seat"]["birth"] = json!([9u8; 16].to_vec()),
            Refused::OtherPty,
        ),
        (
            |v| v["seat"]["holder"]["created"] = json!(9),
            Refused::OtherPty,
        ),
        (|v| v["seat"]["id"] = json!("other"), Refused::OtherPty),
        (
            |v| v["tail_sha256"] = json!("0".repeat(64)),
            Refused::Unproved,
        ),
        (
            |v| {
                v["out"] = json!(v["out"].as_u64().unwrap() + 1);
                v["history_end"] = json!(v["history_end"].as_u64().unwrap() + 1);
            },
            Refused::Unproved,
        ),
    ] {
        assert_eq!(refused(&changed(change)), Some(why));
    }
    // A record of an earlier save is one of a host that died before the
    // later one: its place is given, never the end of the file. The holder
    // knows whether it still has the output from there.
    assert_eq!(refused(&old), None);
    assert_eq!(host.verified(&[&old_point]).behind, 5_008);
    fs::write(&path, &good).unwrap();

    // Another PTY in the same tab has a record of its own.
    let mut other = owner(&host.seat);
    other.birth = [4; 16];
    let reading = read_store(&host.dir.store());
    let ask = |owner: &Owner| restore(&reading, &records(&host.dir), owner).err();
    assert_eq!(ask(&other), Some(Refused::NoRecord));

    // The history: changed, shorter, or gone.
    let file = host.dir.history("open-seat-7.log");
    let history = fs::read(&file).unwrap();
    let mut bytes = history.clone();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&file, &bytes).unwrap();
    assert_eq!(host.restored().err(), Some(Refused::Unproved));
    fs::write(&file, &history[..history.len() - 1]).unwrap();
    assert_eq!(host.restored().err(), Some(Refused::Unproved));
    fs::remove_file(&file).unwrap();
    assert_eq!(host.restored().err(), Some(Refused::NoHistory));
    fs::write(&file, &history).unwrap();
    assert_eq!(host.restored().err(), None);

    // A store that a version without records wrote since is the newer one.
    fs::write(
        host.dir.store(),
        br#"{"version":1,"sessions":[{"id":"n","name":"n","alive":true,"scrollback":""}]}"#,
    )
    .unwrap();
    assert_eq!(host.restored().err(), Some(Refused::Store));
    // It is used as well where the index cannot be: that one is set aside.
    fs::write(index_path(&host.dir.store()), "{").unwrap();
    fs::remove_file(index_backup_path(&host.dir.store())).unwrap();
    assert_eq!(host.restored().err(), Some(Refused::Store));
}

#[test]
fn a_lock_or_a_launch_that_differs_is_said_and_does_not_lose_the_place() {
    let mut host = saved_once();
    let point = host.point();
    let read = host.verified(&[&point]);
    assert!(read.lock_agrees && read.launch_agrees);
    host.lock = Some(crate::session_lock::Lock::issue("me".into()).0);
    let mut snapshot = host.snapshot();
    snapshot.open[1].binding = Some(crate::profiles::runtime::Binding {
        assignment: json!("new"),
        ..Default::default()
    });
    host.writer.save(&snapshot).unwrap();
    let read = host.verified(&[&point]);
    assert!(!read.lock_agrees && !read.launch_agrees);
    // A save that says other than its snapshot gets no receipt.
    let kept = host.save();
    kept.saved.unwrap();
    assert!(kept.seats[0].is_err());
}

#[test]
fn a_record_is_never_begun_anew_or_taken_back() {
    let mut host = saved_once();
    let path = fs::read_dir(records(&host.dir)).unwrap().next().unwrap();
    let path = path.unwrap().path();
    let earlier = host.point();
    host.put_out(5_000);
    host.saved();
    let record = fs::read(&path).unwrap();

    // An earlier place, although the bytes are there.
    let store = host.dir.store();
    let mut snapshot = host.snapshot();
    snapshot.open[1].bytes.clear();
    let mut ask = |point: Point, seat: Seat, started: bool| {
        let seats = [Retained {
            seat,
            point,
            started,
            lost_to: None,
        }];
        let kept = host
            .writer
            .save_retained(&snapshot, &store, &records(&host.dir), &seats);
        kept.saved.unwrap();
        kept.seats.into_iter().next().unwrap()
    };
    assert!(ask(earlier.clone(), host.seat.clone(), true).is_err());
    assert_eq!(fs::read(&path).unwrap(), record);
    // Also where the history itself has been brought to end there: that is
    // what a host with an old copy of the session would do.
    let mut back = host.snapshot();
    back.open[1].from = 0;
    back.open[1].start = 0;
    back.open[1].bytes = host.stream[..PREFIX.len() + earlier.out as usize].to_vec();
    let seats = [Retained {
        seat: host.seat.clone(),
        point: earlier,
        started: true,
        lost_to: None,
    }];
    let kept = host
        .writer
        .save_retained(&back, &store, &records(&host.dir), &seats);
    assert!(kept.seats[0].is_err());
    assert_eq!(fs::read(&path).unwrap(), record);
    host.brought = 0;
    host.saved();
    let snapshot = host.snapshot();
    let mut ask = |point: Point, seat: Seat, started: bool| {
        let seats = [Retained {
            seat,
            point,
            started,
            lost_to: None,
        }];
        let kept = host
            .writer
            .save_retained(&snapshot, &store, &records(&host.dir), &seats);
        kept.saved.unwrap();
        kept.seats.into_iter().next().unwrap()
    };
    let now = host.decoder.checkpoint().unwrap();
    // Of a PTY that this host only took over, the record has to be there.
    fs::remove_file(&path).unwrap();
    assert!(ask(now.clone(), host.seat.clone(), false).is_err());
    assert!(!path.exists());
    ask(now, host.seat.clone(), true).unwrap();
    assert_eq!(fs::read(&path).unwrap(), record);
}

#[test]
fn another_sessions_failed_history_does_not_cost_the_receipt() {
    let mut host = saved_once();
    let other = host.dir.history("open-other.log");
    fs::remove_file(&other).unwrap();
    fs::create_dir(&other).unwrap();
    host.writer = writer_at(&host.dir, &host.room);
    host.put_out(5_000);
    let kept = host.save();
    assert!(kept.saved.is_err());
    assert!(kept.seats[0].is_ok());
    let point = host.point();
    host.verified(&[&point]);
}

#[test]
fn a_hole_gets_no_receipt_and_is_filled_from_the_holder() {
    let mut host = saved_once();
    let before = host.point();
    let last = host.brought;
    host.put_out(300_000);
    // A failed save, and memory has let go of the first of it since.
    host.memory = 100_000;
    host.brought = host.stream.len() - host.memory;
    for _ in 0..2 {
        assert!(host.save().seats[0].is_err());
        assert_eq!(host.verified(&[&before]).behind, 0);
    }
    host.brought = last;
    host.saved();
    let point = host.point();
    host.verified(&[&point]);
    assert!(host.whole() == (host.stream.clone(), 0));

    // The same when the file is gone, and memory has the end of it.
    let mut host = saved_once();
    host.put_out(300_000);
    host.memory = 100_000;
    host.brought = host.stream.len() - host.memory;
    fs::remove_file(host.dir.history("open-seat-7.log")).unwrap();
    host.writer = writer_at(&host.dir, &host.room);
    let kept = host.save();
    kept.saved.unwrap();
    assert!(kept.seats[0].is_err());

    // What is missing from before this PTY no holder has. It holds nothing up.
    let mut host = Host::new();
    host.stream.extend(text(host.stream.len(), 50_000));
    host.brought = host.stream.len() - 1_000;
    host.memory = 1_000;
    host.seat.history_start = host.stream.len() as u64;
    host.saved();
    assert_eq!(host.restored().unwrap().behind, 0);
    assert_eq!(host.whole().1, 49_000);
}

/// The system says once that what it was given did not get to the disk, and
/// forgets it: what is read is right, and after a while it is not.
#[test]
fn bytes_whose_flush_failed_are_written_again_before_there_is_a_receipt() {
    let (mut found, stage) = (0, || {
        let mut host = saved_once();
        host.put_out(5_000);
        host
    });
    let steps = fault::at(usize::MAX, Stop::Crash, || stage().saved()).1;
    for step in 0..steps {
        let mut host = stage();
        let file = host.dir.history("open-seat-7.log");
        let (kept, _) = fault::at(step, Stop::Full(1), || host.save());
        let mut bytes = fs::read(&file).unwrap();
        let good = 16 + host.brought;
        if kept.unwrap().seats[0].is_ok() || bytes.len() == good {
            continue;
        }
        if fault::at(usize::MAX, Stop::Crash, || host.writer.suspect.is_empty()).0 == Some(true) {
            continue; // (flushed, and it was another step that failed)
        }
        found += 1;
        bytes[good..].fill(b'?');
        fs::write(&file, &bytes).unwrap();
        host.saved();
        let point = host.point();
        host.verified(&[&point]);
        assert!(host.whole() == (host.stream.clone(), 0));
    }
    // Half of the bytes written, and all of them but not flushed.
    assert_eq!(found, 2);
}

/// A host died with an append done and not flushed, and not all of it came
/// to the disk.
fn unfinished() -> Host {
    unfinished_at(100_000)
}

fn unfinished_at(confirmed: usize) -> Host {
    let crash = |step| {
        let mut host = Host::new();
        host.put_out(confirmed);
        host.saved();
        host.put_out(200_000);
        let done = fault::at(step, Stop::Crash, || host.save()).0;
        (done.is_none() && host.restored().unwrap().behind == 200_000).then_some(host)
    };
    let host = (0..100).find_map(crash).expect("a complete append");
    let file = host.dir.history("open-seat-7.log");
    let mut bytes = fs::read(&file).unwrap();
    bytes[16 + host.brought + 10] ^= 1; // (far in front of the proof)
    fs::write(&file, bytes).unwrap();
    host
}

#[test]
fn what_an_unfinished_save_left_is_not_taken_for_right() {
    let mut host = unfinished();
    // A host that skips it instead of taking it again gets no receipt.
    host.taken_over();
    let at = host.brought;
    host.brought = host.stream.len();
    assert!(host.save().seats[0].is_err());
    host.brought = at;
    host.saved();
    assert!(host.whole() == (host.stream.clone(), 0));
}

#[test]
fn the_marks_of_what_is_taken_off_go_with_it() {
    use crate::scrollback::{Mark, MarkKind};
    let mut host = saved_once();
    let at = host.brought as u64;
    host.put_out(5_000);
    let mut snapshot = host.snapshot();
    snapshot.open[1].marks = vec![Mark {
        at: at + 160,
        kind: MarkKind::AltIn,
    }];
    // The size it had at the end of what is confirmed belongs to that.
    let size = Mark::size(at, 100, 30).unwrap();
    snapshot.open[1].marks.insert(0, size);
    host.writer.save(&snapshot).unwrap();
    let path = host.dir.history("open-seat-7.marks");
    let there = || {
        let marks = crate::split::read_marks(&path);
        marks.iter().any(|m| m.at == at + 160)
    };
    assert!(there());
    host.taken_over();
    host.saved();
    assert!(!there());
    let history = crate::split::history_dir(&host.dir.store());
    let sizes = crate::split::read_sizes(&history, ID);
    assert_eq!(sizes, [(at, (100, 30))]);
}

/// What an unfinished save left is not kept as an earlier piece of the
/// history either: the file's own end is put right, a piece never is.
#[test]
fn a_piece_holds_nothing_that_is_not_known_to_be_right() {
    for step in 0..30 {
        for many in 0..4 {
            let mut host = unfinished_at(400_000);
            host.taken_over();
            host.memory = 1_000;
            host.room.store(SHORT_BELOW - 1, Ordering::Relaxed);
            fault::unreadable(many);
            fault::at(step, Stop::Full(1), || host.save());
            fault::unreadable(0);
            host.saved();
            // The file's front is let go: only the pieces have it now.
            for _ in 0..3 {
                host.put_out(200_000);
                host.saved();
            }
            assert!(host.true_to_the_stream(), "{step} {many}");
        }
    }
}

/// A file that is no history, or not all of a header, is not one that
/// cannot be read just now: the seat goes on.
#[test]
fn a_history_that_is_none_does_not_hold_the_seat_up() {
    for left in [&b""[..], b"BT", b"something else entirely"] {
        let mut host = saved_once();
        host.writer = writer_at(&host.dir, &host.room);
        host.started = false;
        fs::write(host.dir.history("open-seat-7.log"), left).unwrap();
        // (The holder is asked for all that memory does not have.)
        host.brought = 0;
        let _ = host.save();
        host.saved();
        assert!(host.whole() == (host.stream.clone(), 0), "{left:?}");
    }
}

/// The history is there and cannot be opened just when it is looked at.
#[test]
fn a_history_that_cannot_be_read_for_a_moment_is_neither_right_nor_none() {
    for many in 0..6 {
        for memory in [usize::MAX, 1_000] {
            let mut host = unfinished();
            host.taken_over();
            host.memory = memory;
            fault::unreadable(many);
            let kept = host.save();
            fault::unreadable(0);
            let right = host.whole() == (host.stream.clone(), 0);
            assert!(kept.seats[0].is_err() || right, "{many} {memory}");
            assert!(host.restored().is_ok(), "{many} {memory}");
            // The coordinator brings it all from the last receipt again.
            host.saved();
            assert!(host.whole() == (host.stream.clone(), 0), "{many} {memory}");
        }
    }
}

/// The bytes that did not get to the disk are damaged, and the save that has
/// to take them off fails at each of its steps, with the disk short as well.
#[test]
fn a_copy_of_damaged_bytes_gets_no_receipt() {
    let failed = |step| {
        let mut host = saved_once();
        host.put_out(300_000);
        host.saved();
        host.put_out(200_000);
        let kept = fault::at(step, Stop::Full(1), || host.save()).0.unwrap();
        let file = host.dir.history("open-seat-7.log");
        let whole = fs::metadata(file).unwrap().len() == 16 + host.stream.len() as u64;
        (whole && kept.seats[0].is_err() && !host.writer.suspect.is_empty()).then_some(host)
    };
    let stage = || {
        let mut host = (0..30).find_map(failed).expect("a flush that failed");
        let file = host.dir.history("open-seat-7.log");
        let mut bytes = fs::read(&file).unwrap();
        bytes[16 + host.brought + 4_096..][..4_096].fill(0);
        fs::write(&file, &bytes).unwrap();
        host.room.store(SHORT_BELOW - 1, Ordering::Relaxed);
        host.memory = 1_000;
        host
    };
    let right = |host: &Host| {
        let bytes = fs::read(host.dir.history("open-seat-7.log")).unwrap();
        let from = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
        host.stream[from..] == bytes[16..]
    };
    let steps = fault::at(usize::MAX, Stop::Crash, || stage().saved()).1;
    for step in 0..steps {
        let mut host = stage();
        let kept = fault::at(step, Stop::Full(1), || host.save()).0.unwrap();
        assert!(kept.seats[0].is_err() || right(&host), "{step}");
        host.saved();
        assert!(right(&host), "{step}");
    }
}

#[test]
fn a_seat_that_puts_nothing_out_gets_its_receipt_after_any_failure() {
    for step in 0..40 {
        let crash = |step| {
            let mut host = saved_once();
            let before = host.point();
            host.put_out(5_000);
            let done = fault::at(step, Stop::Crash, || host.save()).0;
            (done.is_none() && host.restored().unwrap().behind == 5_008).then_some((host, before))
        };
        let (mut host, before) = (0..40).find_map(crash).unwrap();
        host.taken_over();
        host.stream.truncate(host.brought);
        host.decoder = Decoder::resume(host.seat.birth, &before).unwrap();
        fault::at(step, Stop::Full(1), || host.save());
        let lock = crate::session_lock::Lock::issue("me".into()).0;
        host.seat.lock_revision = Some(lock.info.revision.clone());
        host.lock = Some(lock);
        host.saved();
        let read = host.verified(&[&before]);
        assert!(read.lock_agrees && read.behind == 0);
    }
}

/// The record is there and cannot be opened just when it is needed.
#[test]
fn a_record_that_cannot_be_read_for_a_moment_is_not_none() {
    for step in 0..40 {
        let crash = |step| {
            let mut host = saved_once();
            host.put_out(200_000);
            let done = fault::at(step, Stop::Crash, || host.save()).0;
            (done.is_none() && host.restored().unwrap().behind == 200_000).then_some(host)
        };
        let mut host = (0..40).find_map(crash).unwrap();
        let file = host.dir.history("open-seat-7.log");
        let mut bytes = fs::read(&file).unwrap();
        bytes[16 + host.brought + 4_096..][..4_096].fill(0);
        fs::write(&file, &bytes).unwrap();
        host.taken_over();
        let kept = fault::at(step, Stop::Full(1), || host.save()).0.unwrap();
        let right = |host: &Host| host.whole() == (host.stream.clone(), 0);
        assert!(kept.seats[0].is_err() || right(&host), "{step}");
        host.saved();
        assert!(right(&host), "{step}");
    }
}

/// What the host before this one left behind the place that its record proves
/// is written again before there is a receipt, however often the record could
/// not be read before, and whatever else was refused meanwhile.
#[test]
fn a_tail_that_no_record_proves_is_written_again() {
    let crash = |step| {
        let mut host = saved_once();
        host.put_out(200_000);
        let done = fault::at(step, Stop::Crash, || host.save()).0;
        (done.is_none() && host.restored().unwrap().behind == 200_000).then_some(host)
    };
    let crashed = (0..40).find(|&step| crash(step).is_some()).unwrap();
    // (`blind`: the history file itself can't be read either for a while, also
    // when the record can be again.)
    for (unread, blind) in [(0, false), (1, false), (2, false), (1, true), (2, true)] {
        for refused in 0..12 {
            let mut host = crash(crashed).unwrap();
            let proven = host.brought;
            host.taken_over();
            for _ in 0..unread {
                let kept = fault::at(0, Stop::Full(1), || host.save()).0.unwrap();
                assert!(kept.saved.is_ok() && kept.seats[0].is_err());
            }
            host.put_out(5_000);
            fault::unreadable(if blind { 1_000 } else { 0 });
            let _ = fault::at(0, Stop::Full(refused), || host.save());
            let file = host.dir.history("open-seat-7.log");
            let mut bytes = fs::read(&file).unwrap();
            bytes[16 + proven + 4_096..][..4_096].fill(0);
            fs::write(&file, &bytes).unwrap();
            if blind {
                assert!(host.save().seats[0].is_err());
                fault::unreadable(0);
            }
            if host.save().seats[0].is_ok() && refused > 0 {
                let right = host.whole() == (host.stream.clone(), 0);
                assert!(right, "{unread} {blind} {refused}");
            }
        }
    }
}

#[test]
fn a_snapshot_that_ends_too_early_does_not_take_confirmed_history_back() {
    let mut host = saved_once();
    let point = host.point();
    let mut snapshot = host.snapshot();
    (snapshot.open[1].from, snapshot.open[1].start) = (0, 0);
    snapshot.open[1].bytes = host.stream[..50_000].to_vec();
    let seats = [Retained {
        seat: host.seat.clone(),
        point: point.clone(),
        started: true,
        lost_to: None,
    }];
    let (store, records) = (host.dir.store(), records(&host.dir));
    // (The place it names is saved: that may be said again.)
    host.writer
        .save_retained(&snapshot, &store, &records, &seats);
    assert_eq!(host.verified(&[&point]).behind, 0);
}

#[test]
fn a_second_crash_leaves_a_pair_that_verifies_too() {
    let after_a_crash = |step| {
        let mut host = saved_once();
        let before = host.point();
        host.put_out(5_000);
        let crashed = fault::at(step, Stop::Crash, || host.save()).0.is_none();
        let (at, now) = (host.restored().unwrap(), host.point());
        (crashed && at.behind > 0).then_some((host, before, now))
    };
    let first: Vec<usize> = (0..40).filter(|&n| after_a_crash(n).is_some()).collect();
    assert!(first.len() > 5);
    for first in first {
        for second in 0.. {
            let (mut host, before, now) = after_a_crash(first).unwrap();
            host.taken_over();
            // Its first save has nothing new yet: it ends where it began.
            let end = host.stream.split_off(host.brought);
            host.decoder = Decoder::resume(host.seat.birth, &before).unwrap();
            let done = fault::at(second, Stop::Crash, || host.save()).0.is_some();
            host.stream.extend(&end);
            host.decoder.feed(before.raw, &end).unwrap();
            host.verified(&[&before, &now]);
            host = host.next();
            assert!(host.whole() == (host.stream.clone(), 0));
            if done {
                break;
            }
        }
    }
}

#[test]
fn a_restarted_tab_has_a_record_of_its_own_behind_the_same_history() {
    let mut host = saved_once();
    let first = host.seat.clone();
    host.seat.birth = [5; 16];
    host.seat.holder.pid += 1;
    host.seat.history_start = host.stream.len() as u64;
    host.decoder = Decoder::new(host.seat.birth, 100);
    host.put_out(10);
    host.saved();
    let point = host.point();
    let read = host.restored().unwrap();
    assert_eq!((read.out, read.behind), (point.out, 0));
    read.point(point.witness()).unwrap();
    assert_eq!(fs::read_dir(records(&host.dir)).unwrap().count(), 2);
    // The one before still names its own place. Nobody holds it any more.
    let reading = read_store(&host.dir.store());
    let old = restore(&reading, &records(&host.dir), &owner(&first)).unwrap();
    assert_eq!(old.behind, point.out);
}

#[test]
fn a_record_that_no_host_could_have_written_is_none() {
    let host = saved_once();
    let path = fs::read_dir(records(&host.dir)).unwrap().next().unwrap();
    let good: Value = serde_json::from_slice(&fs::read(path.unwrap().path()).unwrap()).unwrap();
    assert!(Record::read(good.to_string().as_bytes()).is_ok());
    for change in [
        (|v| v["seat"]["area"] = json!([0u8; 16].to_vec())) as fn(&mut Value),
        |v| v["seat"]["boot"] = json!([0u8; 16].to_vec()),
        |v| v["seat"]["birth"] = json!([0u8; 16].to_vec()),
        |v| v["seat"]["holder"]["pid"] = json!(0),
        |v| v["seat"]["holder"]["created"] = json!(0),
        |v| v["seat"]["id"] = json!(""),
        |v| v["seat"]["assignment"] = json!(null),
        |v| v["seat"]["assignment"] = json!(1),
        |v| v["seat"]["assignment"] = json!(""),
        |v| v["tail_sha256"] = json!(v["tail_sha256"].as_str().unwrap().to_uppercase()),
        |v| v["tail_sha256"] = json!("ab"),
        |v| v["last_id"] = json!(1u64 << 52),
        |v| v["seat"]["launch_revision"] = json!("x".repeat(20_000)),
    ] {
        let mut value = good.clone();
        change(&mut value);
        assert!(Record::read(value.to_string().as_bytes()).is_err());
    }
}

/// Any of this in any order: output, a new lock, a short disk, little memory,
/// refused steps, a host that dies, one that asks memory for what only the
/// holder has. What did not get to the disk is damaged. A receipt is only
/// given for what is right, and there always is a way on.
#[test]
fn whatever_fails_a_receipt_is_right_and_the_seat_goes_on() {
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut any = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n) as usize
    };
    let damage = |host: &Host, from: usize| {
        let file = host.dir.history("open-seat-7.log");
        let Ok(mut bytes) = fs::read(&file) else {
            return;
        };
        let origin = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
        let at = 16 + from.saturating_sub(origin);
        if at < bytes.len() {
            let end = bytes.len().min(at + 9_000);
            bytes[at..end].fill(0);
            fs::write(&file, bytes).unwrap();
        }
    };
    for round in 0..100 {
        let mut host = saved_once();
        let mut points = vec![host.point()];
        let mut log = Vec::new();
        fault::linkless(any(3) == 0);
        for _ in 0..12 {
            match any(7) {
                0 => host.room.store(SHORT_BELOW - 1, Ordering::Relaxed),
                1 => host.room.store(EASED_FROM, Ordering::Relaxed),
                2 => {
                    let lock = crate::session_lock::Lock::issue("me".into()).0;
                    host.seat.lock_revision = Some(lock.info.revision.clone());
                    host.lock = Some(lock);
                }
                3 => host.memory = [1_000, 70_000, 300_000][any(3)],
                _ => {}
            }
            let more = [0, 16, 3_200, 70_400, 249_600][any(5)];
            if more > 0 {
                host.put_out(more);
            }
            points.push(host.point());
            let (step, stop) = (
                any(35),
                [
                    Stop::Crash,
                    Stop::Full(1),
                    Stop::Full(3),
                    Stop::Full(usize::MAX),
                ][any(4)],
            );
            let last = host.brought;
            if any(5) == 0 {
                host.brought = last.max(host.stream.len().saturating_sub(host.memory));
            }
            let unread = any(8).saturating_sub(4);
            log.push((more, host.memory, last, host.brought, step, stop, unread));
            fault::unreadable(unread);
            let kept = fault::at(step, stop, || host.save()).0;
            fault::unreadable(0);
            host.brought = last;
            if kept.as_ref().is_some_and(|kept| kept.seats[0].is_ok()) {
                points.drain(..points.len() - 1);
                host.brought = host.stream.len();
            } else if kept.is_some() && !host.writer.suspect.is_empty() && any(2) == 0 {
                let good = host.writer.suspect["open-seat-7.log"] as usize;
                damage(&host, good.max(host.brought));
            }
            let read = host.restored();
            let read = read.unwrap_or_else(|why| panic!("{round} {why} {log:?}"));
            let known = points
                .iter()
                .any(|p| (p.raw, p.out) == (read.raw, read.out));
            assert!(known, "{round} {log:?}");
            if stop == Stop::Crash {
                if any(2) == 0 {
                    damage(&host, read.history_end as usize);
                }
                host.taken_over();
                points.retain(|p| p.raw >= read.raw);
            }
            // Up to the last receipt it is as it was put out.
            let file = host.dir.history("open-seat-7.log");
            let bytes = fs::read(file).unwrap();
            let origin = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
            // (It begins behind that receipt when the record of one that
            // was not given had come to the disk.)
            let there = host.stream.get(origin..host.brought).unwrap_or_default();
            assert!(bytes[16..].starts_with(there), "{round} {log:?}");
        }
        let kept = host.save();
        assert!(kept.seats[0].is_ok(), "{round} {log:?}");
        let point = host.point();
        host.verified(&[&point]);
        assert!(host.true_to_the_stream(), "{round} {log:?}");
    }
    fault::linkless(false);
}

/// The tab `ID`, whose PTY a holder kept, is closed with nothing new.
fn closes(host: &mut Host, unwritten: &mut crate::split::Unwritten, done: impl FnOnce(&mut Writer, &Snapshot)) -> Snapshot {
    let (start, end) = (host.stream.len() - host.memory, host.stream.len());
    let mut record = past(ID, &host.stream[start..]);
    let last = open(ID, start as u64, end as u64, b"");
    Arc::make_mut(&mut record).closed = Some(crate::split::Closed { last, disk_from: 0 });
    let mut snapshot = Snapshot { past: vec![record], ..Snapshot::default() };
    unwritten.join(&mut host.writer, &mut snapshot, &mut []);
    done(&mut host.writer, &snapshot);
    snapshot
}

fn seats_of(host: &Host) -> Vec<Retained> {
    vec![Retained { seat: host.seat.clone(), point: host.point(), started: host.started, lost_to: None }]
}

/// The record can't be read once, at the first save of the next host, and the
/// tab is closed before another save: all of it had its receipt.
#[test]
fn a_record_that_cannot_be_read_once_does_not_cost_a_closed_tab_its_history() {
    let mut host = saved_once();
    host.put_out(300_000);
    host.saved();
    host.taken_over();
    host.memory = 70_000;
    let retained = std::collections::HashSet::from([ID.to_owned()]);
    let mut unwritten = crate::split::Unwritten::default();
    let (store, records, mut seats) = (host.dir.store(), records(&host.dir), seats_of(&host));
    let mut snapshot = host.snapshot();
    unwritten.join(&mut host.writer, &mut snapshot, &mut seats);
    let kept = fault::at(0, Stop::Full(1), || host.writer.save_retained(&snapshot, &store, &records, &seats)).0.unwrap();
    assert!(kept.saved.is_ok() && kept.seats[0].is_err());
    let left_out = host.writer.left_out(&snapshot, &retained);
    unwritten.keep(&mut snapshot, &left_out, &retained, &Default::default());
    closes(&mut host, &mut unwritten, |writer, snapshot| {
        writer.save(snapshot).unwrap();
        writer.save(snapshot).unwrap();
    });
    assert!(all_there(&host, "past_sessions"));
}

/// The flush of an append fails, the tab is closed, and the file can't be cut
/// back at that save: the next save takes the output off all the same.
#[test]
fn a_closed_tab_keeps_what_a_flush_failed_for() {
    let mut lost = Vec::new();
    for step in 0..20 {
        let mut host = saved_once();
        host.put_out(300_000);
        host.memory = 1_000;
        let retained = std::collections::HashSet::from([ID.to_owned()]);
        let mut unwritten = crate::split::Unwritten::default();
        let (store, records, mut seats) = (host.dir.store(), records(&host.dir), seats_of(&host));
        let mut snapshot = host.snapshot();
        unwritten.join(&mut host.writer, &mut snapshot, &mut seats);
        let kept = fault::at(step, Stop::Full(1), || host.writer.save_retained(&snapshot, &store, &records, &seats)).0.unwrap();
        if kept.seats[0].is_ok() {
            continue;
        }
        let settled = Default::default();
        let left_out = host.writer.left_out(&snapshot, &retained);
        unwritten.keep(&mut snapshot, &left_out, &retained, &settled);
        let stage = |host: &mut Host, unwritten: &mut crate::split::Unwritten, stop: usize| {
            let (start, end) = (host.stream.len() - host.memory, host.stream.len());
            let mut record = past(ID, &host.stream[start..]);
            let last = open(ID, start as u64, end as u64, b"");
            Arc::make_mut(&mut record).closed = Some(crate::split::Closed { last, disk_from: 0 });
            let mut snapshot = Snapshot { past: vec![record], ..Snapshot::default() };
            let done = fault::at(stop, Stop::Full(1), || {
                unwritten.join(&mut host.writer, &mut snapshot, &mut []);
                host.writer.save(&snapshot)
            });
            let left_out = host.writer.left_out(&snapshot, &retained);
            unwritten.keep(&mut snapshot, &left_out, &retained, &settled);
            done.0.unwrap().is_ok()
        };
        let first = stage(&mut host, &mut unwritten, 0);
        let whole = all_there(&host, "past_sessions");
        stage(&mut host, &mut unwritten, usize::MAX);
        if !all_there(&host, "past_sessions") {
            lost.push((step, first, whole));
        }
    }
    assert!(lost.is_empty(), "(step, the closing save was ok, it was all there then): {lost:?}");
}

/// The store's directory can't be reached at the one save that says which
/// session a tab was opened again from: its history is still taken over.
#[test]
fn a_directory_that_is_away_for_a_while_does_not_cost_the_history() {
    let mut host = saved_once();
    let end = host.stream.len();
    let start = end - 1_000;
    let last = open(ID, start as u64, end as u64, b"");
    let closed = Some(crate::split::Closed { last, disk_from: 0 });
    let dir = crate::split::history_dir(&host.dir.store());
    let away = host.dir.0.join("away");
    fs::rename(&dir, &away).unwrap();
    fs::write(&dir, b"").unwrap();
    let first = opened_again(end, start, &host.stream, closed);
    assert!(host.writer.save(&first).is_err());
    fs::remove_file(&dir).unwrap();
    fs::rename(&away, &dir).unwrap();
    for _ in 0..4 {
        host.writer.save(&opened_again(start, start, &host.stream, None)).unwrap();
    }
    assert!(all_there(&host, "sessions"));
}
