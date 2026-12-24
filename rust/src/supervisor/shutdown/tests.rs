use super::*;
use std::process::{Child, Command, Stdio};

struct Area(PathBuf);
impl Area {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("bt-quit-{}", Uuid::new_v4()));
        fs::create_dir_all(path.join(super::super::STATE)).unwrap();
        Self(path)
    }
    fn files(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir(&self.0))
            .map(|d| d.map(|e| e.unwrap().file_name().into_string().unwrap()).collect())
            .unwrap_or_default();
        names.sort();
        names
    }
}
impl Drop for Area {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A process that lives until it is ended: a writer, or a holder.
struct Process(Child, ProcessId);
impl Process {
    fn new() -> Self {
        let (program, args) = if cfg!(windows) { ("ping", vec!["-n", "120", "127.0.0.1"]) } else { ("sleep", vec!["120"]) };
        let child = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap();
        let id = ProcessId { pid: child.id(), created: crate::update::process::created_at(child.id()).unwrap() };
        Self(child, id)
    }
    fn end(&mut self) -> ProcessId {
        let _ = self.0.kill();
        let _ = self.0.wait();
        self.1
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.end();
    }
}
fn gone() -> ProcessId {
    Process::new().end()
}

fn seats(n: usize) -> BTreeSet<Target> {
    (0..n).map(|i| Target { seat: format!("{i:08x}"), birth: Uuid::new_v4() }).collect()
}
fn accepted(area: &Area, targets: &BTreeSet<Target>) -> Request {
    match accept(&area.0, Uuid::new_v4(), targets.clone()).unwrap() {
        Accepted::New(request) => request,
        other => panic!("{other:?}"),
    }
}
/// As if another process had asked.
fn asked_by(area: &Area, request: &Request, writer: ProcessId) -> Request {
    let request = Request { writer, ..request.clone() };
    save(&dir(&area.0).join(REQUEST), &request).unwrap();
    request
}
fn done(target: &Target, holder: ProcessId) -> Reclaim {
    Reclaim { target: target.clone(), holder, reason: Reason::Saved, outcome: Outcome::Reclaimed, unsaved_bytes: 0 }
}

#[test]
fn a_shutdown_is_accepted_once_and_before_any_save() {
    let area = Area::new();
    let targets = seats(3);
    let first = accepted(&area, &targets);
    assert_eq!((&first.targets, first.writer), (&targets, ProcessId::current()));
    assert_eq!(area.files(), [REQUEST]);
    // The tray's Quit after Ctrl+C, or another writer: the first one stands.
    assert_eq!(accept(&area.0, Uuid::new_v4(), seats(1)).unwrap(), Accepted::Already(first.clone()));
    assert_eq!(read(&area.0).unwrap(), Some(first));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(dir(&area.0)).unwrap().permissions().mode() & 0o777, 0o700);
    }
}

#[test]
fn nothing_is_written_when_nothing_is_held() {
    let area = Area::new();
    assert_eq!(accept(&area.0, Uuid::new_v4(), BTreeSet::new()).unwrap(), Accepted::NothingHeld);
    assert!(!dir(&area.0).exists());
    fs::remove_dir(area.0.join(super::super::STATE)).unwrap();
    assert_eq!(accept(&area.0, Uuid::new_v4(), BTreeSet::new()).unwrap(), Accepted::NothingHeld);
    // Targets without the state of any holder: an error, and nothing made up.
    assert!(accept(&area.0, Uuid::new_v4(), seats(1)).is_err());
    assert!(!area.0.join(super::super::STATE).exists());
}

/// FR-21 step 1: a request that could not be written is not accepted, and
/// no holder can take what is there for one.
#[test]
fn a_request_that_cannot_be_written_is_no_request() {
    let area = Area::new();
    // (Its own name is taken by a directory: the rename fails, on every system.)
    fs::create_dir_all(dir(&area.0).join(REQUEST).join("x")).unwrap();
    assert!(accept(&area.0, Uuid::new_v4(), seats(1)).is_err());
    assert!(read(&area.0).is_err());
    // A file where the directory belongs.
    let area = Area::new();
    fs::write(dir(&area.0), "x").unwrap();
    assert!(accept(&area.0, Uuid::new_v4(), seats(1)).is_err());
    assert_eq!(fs::read(dir(&area.0)).unwrap(), b"x");
    // Cut off before the rename: never accepted. The next one is.
    let area = Area::new();
    fs::create_dir(dir(&area.0)).unwrap();
    fs::write(dir(&area.0).join("request.tmp.12"), "{").unwrap();
    assert_eq!(read(&area.0).unwrap(), None);
    accepted(&area, &seats(1));
    assert_eq!(area.files(), [REQUEST]);
}

#[test]
fn what_cannot_be_relied_on_is_neither_a_request_nor_none() {
    let me = seats(1);
    for (name, spoil) in [
        ("not JSON", (|_| b"{".to_vec()) as fn(&Request) -> Vec<u8>),
        ("another version", |r| serde_json::to_vec(&Request { version: 2, ..r.clone() }).unwrap()),
        ("no targets", |r| serde_json::to_vec(&Request { targets: BTreeSet::new(), ..r.clone() }).unwrap()),
        ("a field more", |r| {
            let mut v = serde_json::to_value(r).unwrap();
            v["force"] = true.into();
            serde_json::to_vec(&v).unwrap()
        }),
        ("too long", |_| vec![b' '; MAX_FILE as usize + 1]),
    ] {
        let area = Area::new();
        let request = accepted(&area, &me);
        fs::write(dir(&area.0).join(REQUEST), spoil(&request)).unwrap();
        assert!(read(&area.0).is_err(), "{name}");
        assert!(Watch::new(&area.0, me.first().unwrap().clone()).poll().is_err(), "{name}");
        assert!(standing(&area.0).is_err() && clear(&area.0).is_err(), "{name}");
        assert!(accept(&area.0, Uuid::new_v4(), me.clone()).is_err(), "{name}");
        assert!(dir(&area.0).join(REQUEST).exists(), "{name}: it stays, for the restore to be held");
    }
    #[cfg(unix)]
    {
        let area = Area::new();
        let request = accepted(&area, &me);
        let file = dir(&area.0).join(REQUEST);
        let elsewhere = area.0.join("elsewhere");
        fs::rename(&file, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
        assert!(read(&area.0).is_err(), "a link is not followed");
        assert!(saved(&area.0, &request, Save::Done).is_err());
    }
}

#[test]
fn a_holder_goes_ahead_for_the_save_the_writers_end_or_the_grace() {
    let area = Area::new();
    let targets = seats(2);
    let me = targets.first().unwrap();
    let request = accepted(&area, &targets);
    let at = |saved, alive, seen| decide(&request, me, saved, alive, seen);
    let short = SAVE_GRACE - Duration::from_millis(1);
    assert_eq!(at(None, true, Duration::ZERO), Decision::Wait);
    assert_eq!(at(None, true, short), Decision::Wait);
    assert_eq!(at(None, true, SAVE_GRACE), Decision::Reclaim(Reason::GraceOver));
    assert_eq!(at(None, false, Duration::ZERO), Decision::Reclaim(Reason::WriterGone));
    // A failed save is dealt with too.
    for how in [Save::Done, Save::Failed, Save::NotKept] {
        assert_eq!(at(Some(how), true, Duration::ZERO), Decision::Reclaim(Reason::Saved));
        assert_eq!(at(Some(how), false, SAVE_GRACE), Decision::Reclaim(Reason::Saved));
    }
    // The same seat started later, and another seat: never.
    for other in [Target { birth: Uuid::new_v4(), ..me.clone() }, Target { seat: "ffffffff".into(), ..me.clone() }] {
        assert_eq!(decide(&request, &other, Some(Save::Done), false, SAVE_GRACE), Decision::NotMine);
    }
}

#[test]
fn the_watch_sees_the_request_without_being_told() {
    let area = Area::new();
    let targets = seats(1);
    let me = targets.first().unwrap().clone();
    let mut watch = Watch::new(&area.0, me.clone());
    let start = Instant::now();
    let ask = |watch: &mut Watch, after| watch.poll_at(start + after).unwrap().map(|(_, reason)| reason);
    assert_eq!(ask(&mut watch, Duration::ZERO), None);
    let request = accepted(&area, &targets);
    // The grace runs from when it was first seen, not from the holder's start.
    let late = SAVE_GRACE * 10;
    assert_eq!(ask(&mut watch, late), None);
    assert_eq!(ask(&mut watch, late + SAVE_GRACE - Duration::from_millis(1)), None);
    assert_eq!(ask(&mut watch, late + SAVE_GRACE), Some(Reason::GraceOver));

    let mut watch = Watch::new(&area.0, me.clone());
    assert_eq!(ask(&mut watch, Duration::ZERO), None);
    saved(&area.0, &request, Save::Failed).unwrap();
    assert_eq!(ask(&mut watch, Duration::ZERO), Some(Reason::Saved));

    // Another request: its own grace, and the old save is not its save.
    fs::remove_file(dir(&area.0).join(REQUEST)).unwrap();
    let next = Request { id: Uuid::new_v4(), ..request };
    save(&dir(&area.0).join(REQUEST), &next).unwrap();
    assert_eq!(ask(&mut watch, SAVE_GRACE * 2), None);
    assert_eq!(standing(&area.0).unwrap().unwrap().saved, None);
    // A save outcome that cannot be read keeps nobody alive for good.
    fs::write(dir(&area.0).join(SAVED), "{").unwrap();
    assert_eq!(ask(&mut watch, SAVE_GRACE * 3), Some(Reason::GraceOver));
}

/// AC-14: the writer is killed right after the request, during the final
/// save, or when some of the seats are gone. The others end all the same.
#[test]
fn the_seats_end_whenever_the_writer_is_lost() {
    for lost_after in ["request", "save", "some seats"] {
        let area = Area::new();
        let targets = seats(3);
        let mut writer = Process::new();
        let request = asked_by(&area, &accepted(&area, &targets), writer.1);
        let mut watches: Vec<_> = targets.iter().map(|t| Watch::new(&area.0, t.clone())).collect();
        assert!(watches.iter_mut().all(|w| w.poll().unwrap().is_none()), "{lost_after}: too early");
        let mut left: Vec<_> = targets.iter().collect();
        if lost_after == "some seats" {
            saved(&area.0, &request, Save::Done).unwrap();
            reclaimed(&area.0, &request, &done(left.remove(0), gone())).unwrap();
        }
        writer.end();
        for target in left {
            let (seen, reason) = Watch::new(&area.0, target.clone()).poll().unwrap().expect(lost_after);
            assert_eq!(reason, if lost_after == "some seats" { Reason::Saved } else { Reason::WriterGone });
            reclaimed(&area.0, &seen, &Reclaim { reason, ..done(target, gone()) }).unwrap();
        }
        // The next start tells the save from the seats.
        let standing = standing(&area.0).unwrap().unwrap();
        assert_eq!(standing.saved, (lost_after == "some seats").then_some(Save::Done), "{lost_after}");
        assert_eq!((standing.open(), &standing.left), (BTreeSet::new(), &None), "{lost_after}");
        assert!(clear(&area.0).unwrap());
        assert!(!dir(&area.0).exists());
    }
}

#[test]
fn the_request_stays_until_every_seat_is_confirmed() {
    let area = Area::new();
    let targets = seats(4);
    let request = accepted(&area, &targets);
    saved(&area.0, &request, Save::Failed).unwrap();
    let t: Vec<_> = targets.iter().collect();
    let mut holder = Process::new();
    reclaimed(&area.0, &request, &done(t[0], gone())).unwrap();
    reclaimed(&area.0, &request, &done(t[1], holder.1)).unwrap();
    let failed = Reclaim { outcome: Outcome::Unconfirmed("a child is left".into()), ..done(t[2], gone()) };
    reclaimed(&area.0, &request, &failed).unwrap();
    let now = standing(&area.0).unwrap().unwrap();
    assert_eq!(now.saved, Some(Save::Failed));
    let kinds: Vec<_> = now.seats.iter().map(|(_, s)| s.clone()).collect();
    assert_eq!(kinds, [Seat::Reclaimed(done(t[0], kinds_holder(&kinds[0]))), Seat::Ending(done(t[1], holder.1)), Seat::Failed(failed.clone()), Seat::Silent]);
    assert!(!clear(&area.0).unwrap());
    // The writer says what it could not confirm, and exits.
    let open: BTreeSet<_> = targets.iter().skip(1).cloned().collect();
    assert_eq!(wait(&area.0, &request, Duration::from_millis(120)).unwrap(), open);
    assert_eq!(standing(&area.0).unwrap().unwrap().left, Some(open));
    // One after the other is confirmed later, by its holder.
    holder.end();
    assert!(!clear(&area.0).unwrap());
    reclaimed(&area.0, &request, &done(t[2], gone())).unwrap();
    assert!(!clear(&area.0).unwrap());
    reclaimed(&area.0, &request, &done(t[3], gone())).unwrap();
    assert!(clear(&area.0).unwrap());
    assert!(!dir(&area.0).exists() && area.0.join(super::super::STATE).exists());
    assert!(clear(&area.0).unwrap(), "nothing there: nothing to do");
}
fn kinds_holder(seat: &Seat) -> ProcessId {
    match seat {
        Seat::Reclaimed(r) => r.holder,
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_wait_ends_with_the_last_seat() {
    let area = Area::new();
    let targets = seats(2);
    let request = accepted(&area, &targets);
    let (path, asked, all) = (area.0.clone(), request.clone(), targets.clone());
    let holders = std::thread::spawn(move || {
        for target in &all {
            std::thread::sleep(Duration::from_millis(80));
            reclaimed(&path, &asked, &done(target, gone())).unwrap();
        }
    });
    let started = Instant::now();
    assert_eq!(wait(&area.0, &request, RECLAIM_WAIT).unwrap(), BTreeSet::new());
    assert!(started.elapsed() < RECLAIM_WAIT / 2);
    holders.join().unwrap();
    assert_eq!(standing(&area.0).unwrap().unwrap().left, Some(BTreeSet::new()));
}

/// A request that is over asks nothing of anybody, whatever a crash left.
#[test]
fn a_cleared_request_has_no_effect_on_later_starts() {
    let area = Area::new();
    let targets = seats(2);
    let request = accepted(&area, &targets);
    saved(&area.0, &request, Save::Done).unwrap();
    for target in &targets {
        reclaimed(&area.0, &request, &done(target, gone())).unwrap();
    }
    // Cut off right after the request was removed.
    fs::remove_file(dir(&area.0).join(REQUEST)).unwrap();
    assert_eq!(area.files().len(), 3);
    assert_eq!((read(&area.0).unwrap(), standing(&area.0).unwrap()), (None, None));
    for target in &targets {
        assert!(Watch::new(&area.0, target.clone()).poll().unwrap().is_none());
    }
    // A late word of a holder brings nothing back.
    assert!(reclaimed(&area.0, &request, &done(targets.first().unwrap(), gone())).is_err());
    assert!(saved(&area.0, &request, Save::Done).is_err());
    // The next shutdown starts from nothing: no save, no seat done.
    let again = accepted(&area, &targets);
    assert_ne!(again.id, request.id);
    assert_eq!(area.files(), [REQUEST]);
    assert_eq!(standing(&area.0).unwrap().unwrap().open(), targets);
    assert!(reclaimed(&area.0, &request, &done(targets.first().unwrap(), gone())).is_err(), "about the old request");
    assert_eq!(standing(&area.0).unwrap().unwrap().open(), targets);
}

#[test]
fn a_word_about_another_seat_or_request_counts_for_nothing() {
    let area = Area::new();
    let targets = seats(2);
    let request = accepted(&area, &targets);
    let stranger = Target { seat: "ffffffff".into(), birth: Uuid::new_v4() };
    assert!(reclaimed(&area.0, &request, &done(&stranger, gone())).is_err());
    assert_eq!(area.files(), [REQUEST]);
    let t: Vec<_> = targets.iter().collect();
    // Under one start's name, about the other.
    let file = dir(&area.0).join(t[0].birth.to_string());
    save(&file, &About { request: request.id, what: done(t[1], gone()) }).unwrap();
    assert!(standing(&area.0).is_err() && clear(&area.0).is_err());
    save(&file, &About { request: Uuid::new_v4(), what: done(t[0], gone()) }).unwrap();
    assert_eq!(standing(&area.0).unwrap().unwrap().open(), targets);
}

#[test]
fn what_is_not_known_is_never_removed() {
    let area = Area::new();
    fs::create_dir(dir(&area.0)).unwrap();
    fs::write(dir(&area.0).join("notes.txt"), "mine").unwrap();
    assert!(clear(&area.0).is_err());
    assert!(accept(&area.0, Uuid::new_v4(), seats(1)).is_err());
    assert_eq!(area.files(), ["notes.txt"]);
}

/// Cut off while it is taken away: never a request whose results are gone,
/// which would read as seats that were not confirmed.
#[test]
fn the_request_is_the_first_to_go() {
    let area = Area::new();
    let request = accepted(&area, &seats(1));
    reclaimed(&area.0, &request, &done(request.targets.first().unwrap(), gone())).unwrap();
    // (Something that cannot be removed stands in for the crash.)
    fs::create_dir(dir(&area.0).join("unknown")).unwrap();
    assert!(clear(&area.0).is_err());
    assert!(!area.files().contains(&REQUEST.to_string()));
    assert_eq!(read(&area.0).unwrap(), None);
    fs::remove_dir(dir(&area.0).join("unknown")).unwrap();
    assert!(clear(&area.0).unwrap());
    assert!(!dir(&area.0).exists());
}

/// As long as anything of a shutdown is there, no version restores.
#[test]
fn the_restore_is_held_as_long_as_the_request_is_there() {
    let area = Area::new();
    let request = accepted(&area, &seats(1));
    assert!(super::super::check(&area.0).is_err());
    let target = request.targets.first().unwrap();
    reclaimed(&area.0, &request, &done(target, gone())).unwrap();
    assert!(super::super::check(&area.0).is_err());
    assert!(clear(&area.0).unwrap());
    fs::remove_dir(area.0.join(super::super::STATE)).unwrap();
    assert!(super::super::check(&area.0).is_ok());
}
