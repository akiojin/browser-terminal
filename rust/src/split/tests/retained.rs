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

    /// The host is gone. The next one goes on from what it reads.
    fn next(mut self) -> Self {
        let point = self.point();
        let restored = self.restored().unwrap();
        self.writer = writer_at(&self.dir, &self.room);
        self.started = false;
        // The holder offers the output from there again, of which the file
        // has the first part.
        self.brought = (restored.history_end + restored.behind) as usize;
        self.saved();
        let read = self.verified(&[&point]);
        assert_eq!((read.behind, read.lock_agrees), (0, true));
        self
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
    assert_eq!(host.restored().err(), Some(Refused::NoHistory));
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
        }];
        let kept = host
            .writer
            .save_retained(&snapshot, &store, &records(&host.dir), &seats);
        kept.saved.unwrap();
        kept.seats.into_iter().next().unwrap()
    };
    assert!(ask(earlier, host.seat.clone(), true).is_err());
    assert_eq!(fs::read(&path).unwrap(), record);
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
fn a_hole_in_the_history_holds_until_the_proof_lies_behind_it() {
    let mut host = saved_once();
    host.put_out(300_000);
    // Memory let go of what no save had brought.
    host.memory = 10_000;
    host.brought = host.stream.len() - host.memory;
    let kept = host.save();
    kept.saved.unwrap();
    assert!(kept.seats[0].is_err());
    assert!(host.restored().is_err());
    host.brought = host.stream.len();
    host.put_out(60_000);
    host.saved();
    let point = host.point();
    host.verified(&[&point]);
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
