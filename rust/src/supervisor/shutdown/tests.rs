use super::*;
use std::process::{Child, Command, Stdio};

struct Area(PathBuf);
impl Area {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("bt-quit-{}", Uuid::new_v4()));
        fs::create_dir_all(path.join(super::super::STATE)).unwrap();
        Self(path)
    }
    fn files(&self, request: &Request) -> Vec<String> {
        names(&dir(&self.0, request.id))
    }
    fn state(&self) -> PathBuf {
        self.0.join(super::super::STATE)
    }
}
impl Drop for Area {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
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
fn ended() -> ProcessId {
    Process::new().end()
}
/// Seats whose holders have exited already.
fn seats(n: usize) -> Vec<Target> {
    let holder = ended();
    (0..n).map(|i| Target { seat: format!("{i:08x}"), birth: Uuid::new_v4(), holder }).collect()
}
fn accepted(area: &Area, targets: &[Target]) -> Request {
    let mut asked = accept(&area.0, Uuid::new_v4(), targets.to_vec()).unwrap();
    assert_eq!(asked.len(), 1);
    asked.remove(0)
}
/// As if another process had asked.
fn asked_by(area: &Area, request: Request, writer: ProcessId) -> Request {
    let request = Request { writer, ..request };
    save(&dir(&area.0, request.id).join(REQUEST), &request).unwrap();
    request
}
fn done(reason: Reason) -> Reclaim {
    Reclaim { reason, outcome: Outcome::Reclaimed, unsaved_bytes: 0 }
}
fn reclaim(area: &Area, request: &Request, target: &Target) -> io::Result<()> {
    reclaimed(&area.0, request, target.birth, &done(Reason::Saved))
}
fn open(area: &Area, request: &Request) -> Vec<Target> {
    standing(&area.0, request).open()
}
fn only(request: &Request) -> Requests {
    Requests { readable: vec![request.clone()], unreadable: vec![] }
}

#[test]
fn a_shutdown_is_accepted_once_and_before_any_save() {
    let area = Area::new();
    let targets = seats(3);
    let first = accepted(&area, &targets);
    assert_eq!((&first.targets, first.writer), (&targets, ProcessId::current()));
    assert_eq!(area.files(&first), [REQUEST]);
    // The tray's Quit after Ctrl+C: nothing new. Nor for some of them.
    assert_eq!(accept(&area.0, Uuid::new_v4(), targets.clone()).unwrap(), std::slice::from_ref(&first));
    assert_eq!(accept(&area.0, Uuid::new_v4(), targets[..1].to_vec()).unwrap(), std::slice::from_ref(&first));
    assert_eq!(requests(&area.0).unwrap(), only(&first));
    #[cfg(unix)]
    for private in [quit(&area.0), dir(&area.0, first.id)] {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(private).unwrap().permissions().mode() & 0o777, 0o700);
    }
}

/// FR-20: all seats, those too that were started while an older shutdown
/// was still open. The older one stays as it is.
#[test]
fn seats_started_later_are_asked_for_by_a_request_of_their_own() {
    let area = Area::new();
    let old = seats(2);
    let mut writer = Process::new();
    let first = asked_by(&area, accepted(&area, &old), writer.1);
    writer.end();
    reclaim(&area, &first, &old[0]).unwrap();
    let holder = Process::new();
    // One of them on the seat of an old one.
    let new: Vec<_> = old.iter().map(|t| Target { birth: Uuid::new_v4(), holder: holder.1, ..t.clone() }).collect();
    for target in &new {
        assert!(Watch::new(&area.0, target.birth).poll().unwrap().is_none(), "the old request is not about it");
    }
    let held: Vec<_> = old[1..].iter().chain(&new).cloned().collect();
    let asked = accept(&area.0, Uuid::new_v4(), held.clone()).unwrap();
    let [again, second] = &asked[..] else { panic!("{asked:?}") };
    assert_eq!((again, &second.targets), (&first, &new));
    assert_eq!(accept(&area.0, Uuid::new_v4(), held).unwrap().len(), 2);
    // Each has its own save, and nobody speaks for the writer before.
    assert!(saved(&area.0, &first, Save::Done).is_err());
    saved(&area.0, second, Save::Done).unwrap();
    assert_eq!(standing(&area.0, &first).saved, Word::None);
    let why = |birth| Watch::new(&area.0, birth).poll().unwrap().map(|(r, reason)| (r.id, reason));
    assert_eq!(why(old[1].birth), Some((first.id, Reason::WriterGone)));
    assert_eq!(why(new[0].birth), Some((second.id, Reason::Saved)));
    // Each goes when its own seats are confirmed.
    reclaim(&area, &first, &old[1]).unwrap();
    assert!(clear(&area.0, &first).unwrap() && !clear(&area.0, second).unwrap());
    assert_eq!(requests(&area.0).unwrap(), only(second));
}

#[test]
fn nothing_is_written_when_nothing_is_held() {
    let area = Area::new();
    assert_eq!(accept(&area.0, Uuid::new_v4(), vec![]).unwrap(), []);
    assert_eq!(names(&area.state()), [""; 0]);
    fs::remove_dir(area.state()).unwrap();
    assert_eq!(accept(&area.0, Uuid::new_v4(), vec![]).unwrap(), []);
    // Targets without the state of any holder: an error, and nothing made up.
    assert!(accept(&area.0, Uuid::new_v4(), seats(1)).is_err());
    assert!(!area.state().exists());
}

/// FR-21 step 1: what could not be written is not accepted, and no holder
/// can take what is there for a request.
#[test]
fn a_request_that_cannot_be_written_is_no_request() {
    // A file where the directory belongs.
    let area = Area::new();
    fs::write(quit(&area.0), "x").unwrap();
    assert!(accept(&area.0, Uuid::new_v4(), seats(1)).is_err());
    assert!(requests(&area.0).is_err() && sweep(&area.0).is_err());
    assert!(Watch::new(&area.0, Uuid::new_v4()).poll().is_err());
    assert_eq!(fs::read(quit(&area.0)).unwrap(), b"x");
    // Cut off before the rename: never accepted, and no matter to the next.
    let area = Area::new();
    let litter = quit(&area.0).join(Uuid::new_v4().to_string());
    fs::create_dir_all(&litter).unwrap();
    fs::write(litter.join("request.tmp.12"), "{").unwrap();
    assert_eq!(requests(&area.0).unwrap(), Requests::default());
    let request = accepted(&area, &seats(1));
    assert_eq!(requests(&area.0).unwrap(), only(&request));
    sweep(&area.0).unwrap();
    assert!(!litter.exists() && dir(&area.0, request.id).join(REQUEST).exists());
    // A holder, or a writer, whose end could not be told from its life.
    let area = Area::new();
    let mut unknown = seats(2);
    unknown[1].holder.created = 0;
    assert!(accept(&area.0, Uuid::new_v4(), unknown).is_err());
    assert_eq!(names(&area.state()), [""; 0]);
}

#[test]
fn what_cannot_be_relied_on_is_neither_a_request_nor_none() {
    type Spoil = fn(&Request) -> Vec<u8>;
    for (name, spoil) in [
        ("not JSON", (|_| b"{".to_vec()) as Spoil),
        ("another version", |r| serde_json::to_vec(&Request { version: 2, ..r.clone() }).unwrap()),
        ("another's", |r| serde_json::to_vec(&Request { id: Uuid::new_v4(), ..r.clone() }).unwrap()),
        ("no targets", |r| serde_json::to_vec(&Request { targets: vec![], ..r.clone() }).unwrap()),
        ("too long", |_| vec![b' '; MAX_FILE as usize + 1]),
    ] {
        let area = Area::new();
        let me = seats(1);
        let request = accepted(&area, &me);
        let file = dir(&area.0, request.id).join(REQUEST);
        fs::write(&file, spoil(&request)).unwrap();
        let bad = Requests { readable: vec![], unreadable: vec![request.id] };
        assert_eq!(requests(&area.0).unwrap(), bad, "{name}");
        assert!(Watch::new(&area.0, me[0].birth).poll().is_err(), "{name}: not taken for none");
        assert!(reclaim(&area, &request, &me[0]).is_err(), "{name}");
        sweep(&area.0).unwrap();
        assert!(file.exists(), "{name}: it stays, for the restore to be held");
        // It does not keep the user from quitting: the seats are asked for anew.
        let again = accepted(&area, &me);
        assert_eq!(Watch::new(&area.0, me[0].birth).poll().unwrap(), None, "{name}");
        saved(&area.0, &again, Save::Done).unwrap();
        assert_eq!(Watch::new(&area.0, me[0].birth).poll().unwrap(), Some((again, Reason::Saved)), "{name}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        // No link is followed: of the file, of its directory, of all of it.
        let me = seats(1);
        let elsewhere = Area::new();
        let request = accepted(&elsewhere, &me);
        let real = dir(&elsewhere.0, request.id);
        let area = Area::new();
        fs::create_dir_all(dir(&area.0, request.id)).unwrap();
        symlink(real.join(REQUEST), dir(&area.0, request.id).join(REQUEST)).unwrap();
        assert_eq!(requests(&area.0).unwrap().unreadable, [request.id]);
        assert!(reclaim(&area, &request, &me[0]).is_err());
        let area = Area::new();
        fs::create_dir(quit(&area.0)).unwrap();
        symlink(&real, dir(&area.0, request.id)).unwrap();
        assert_eq!(requests(&area.0).unwrap().unreadable, [request.id]);
        assert!(sweep(&area.0).is_err());
        let area = Area::new();
        symlink(quit(&elsewhere.0), quit(&area.0)).unwrap();
        assert!(requests(&area.0).is_err() && accept(&area.0, Uuid::new_v4(), me).is_err());
        assert_eq!(names(&real), [REQUEST]);
    }
}

/// A newer host may say more than an old holder knows of.
#[test]
fn a_field_more_is_read_past() {
    let area = Area::new();
    let me = seats(1);
    let request = accepted(&area, &me);
    let mut more = serde_json::to_value(&request).unwrap();
    more["why"] = "logoff".into();
    more["targets"][0]["profile"] = "x".into();
    save(&dir(&area.0, request.id).join(REQUEST), &more).unwrap();
    assert_eq!(requests(&area.0).unwrap(), only(&request));
    // What version 1 looks like. Holders of older versions read it: a change
    // here ends their shutdown.
    let wrote = serde_json::to_value(&request).unwrap();
    let (writer, holder) = (ProcessId::current(), me[0].holder);
    assert_eq!(
        wrote,
        serde_json::json!({
            "version": 1, "id": request.id.to_string(), "epoch": request.epoch.to_string(),
            "writer": { "pid": writer.pid, "created": writer.created },
            "targets": [{ "seat": "00000000", "birth": me[0].birth.to_string(), "holder": { "pid": holder.pid, "created": holder.created } }],
        })
    );
    let words = [Save::Done, Save::Failed, Save::NotKept].map(|s| serde_json::to_value(s).unwrap());
    assert_eq!(words, ["done", "failed", "not_kept"]);
}

#[test]
fn the_watch_goes_by_the_save_the_writers_end_or_the_grace() {
    let area = Area::new();
    let targets = seats(1);
    let me = targets[0].birth;
    let start = Instant::now();
    // As a holder does it: once a second.
    let ask = |watch: &mut Watch, from: u64, to: u64| {
        let mut last = None;
        for at in from..=to {
            last = watch.poll_at(start + Duration::from_secs(at)).unwrap().map(|(_, reason)| (at, reason));
            if last.is_some() {
                break;
            }
        }
        last
    };
    let mut watch = Watch::new(&area.0, me);
    assert_eq!(ask(&mut watch, 0, 200), None);
    let request = accepted(&area, &targets);
    // The grace runs from when the request was first seen.
    let grace = SAVE_GRACE.as_secs();
    assert_eq!(grace, 60);
    assert_eq!(ask(&mut watch, 200, 1000), Some((200 + grace, Reason::GraceOver)));
    // The machine slept: that is not time the writer had.
    let mut watch = Watch::new(&area.0, me);
    assert_eq!(ask(&mut watch, 0, 10), None);
    assert_eq!(ask(&mut watch, 9000, 9010), None);
    assert_eq!(ask(&mut watch, 9011, 9999), Some((9000 + grace - 12, Reason::GraceOver)));
    // Every outcome of the save has it go ahead, a failed one too.
    for how in [Save::Done, Save::Failed, Save::NotKept] {
        saved(&area.0, &request, how).unwrap();
        assert_eq!(standing(&area.0, &request).saved, Word::Is(how));
        assert_eq!(ask(&mut Watch::new(&area.0, me), 0, 0), Some((0, Reason::Saved)));
    }
    // One that cannot be read keeps nobody alive for good.
    fs::write(dir(&area.0, request.id).join(SAVED), "{").unwrap();
    assert_eq!(standing(&area.0, &request).saved, Word::Unreadable);
    let mut watch = Watch::new(&area.0, me);
    assert_eq!(ask(&mut watch, 0, 5), None);
    asked_by(&area, request.clone(), ended());
    assert_eq!(ask(&mut watch, 6, 6), Some((6, Reason::WriterGone)));
    // The same seat started later: never.
    assert_eq!(ask(&mut Watch::new(&area.0, Uuid::new_v4()), 0, 200), None);
    // Another request about it (the first is gone): a grace of its own.
    let mut watch = Watch::new(&area.0, me);
    fs::remove_dir_all(quit(&area.0)).unwrap();
    accepted(&area, &targets);
    assert_eq!(ask(&mut watch, 0, 50), None);
    fs::remove_dir_all(quit(&area.0)).unwrap();
    accepted(&area, &targets);
    assert_eq!(ask(&mut watch, 51, 1000), Some((51 + grace, Reason::GraceOver)));
}

/// AC-14: the writer is killed right after the request, during the final
/// save, or when some of the seats are gone. The others end all the same.
#[test]
fn the_seats_end_whenever_the_writer_is_lost() {
    for lost_after in ["request", "some seats"] {
        let area = Area::new();
        let targets = seats(3);
        let mut writer = Process::new();
        let mut request = accepted(&area, &targets);
        let mut left = &targets[..];
        if lost_after == "some seats" {
            saved(&area.0, &request, Save::Done).unwrap();
            reclaim(&area, &request, &targets[0]).unwrap();
            left = &targets[1..];
        }
        request = asked_by(&area, request, writer.1);
        let mut watches: Vec<_> = left.iter().map(|t| Watch::new(&area.0, t.birth)).collect();
        assert_eq!(watches.iter_mut().all(|w| w.poll().unwrap().is_none()), lost_after == "request", "{lost_after}");
        writer.end();
        for (target, watch) in left.iter().zip(&mut watches) {
            let (seen, reason) = watch.poll().unwrap().expect(lost_after);
            assert_eq!((&seen, reason), (&request, if lost_after == "some seats" { Reason::Saved } else { Reason::WriterGone }));
            reclaimed(&area.0, &seen, target.birth, &done(reason)).unwrap();
        }
        // The next start tells the save from the seats.
        let now = standing(&area.0, &request);
        assert_eq!(now.saved, if lost_after == "some seats" { Word::Is(Save::Done) } else { Word::None });
        assert_eq!((now.open(), now.left), (vec![], Word::None));
        assert!(clear(&area.0, &request).unwrap());
        assert!(!area.state().exists());
    }
}

#[test]
fn the_request_stays_until_every_seat_is_confirmed() {
    let area = Area::new();
    let mut holder = Process::new();
    let mut targets = seats(7);
    targets[1].holder = holder.1;
    targets[3].holder = holder.1;
    let request = accepted(&area, &targets);
    saved(&area.0, &request, Save::Failed).unwrap();
    let failed = Reclaim { outcome: Outcome::Unconfirmed("a child is left".into()), unsaved_bytes: 7, ..done(Reason::Saved) };
    reclaim(&area, &request, &targets[0]).unwrap();
    reclaim(&area, &request, &targets[1]).unwrap();
    reclaimed(&area.0, &request, targets[2].birth, &failed).unwrap();
    fs::write(dir(&area.0, request.id).join(targets[5].birth.to_string()), "{").unwrap();
    gone(&area.0, &request, targets[6].birth, "after a restart of the system").unwrap();
    assert!(gone(&area.0, &request, targets[3].birth, "x").is_err(), "its holder is there");
    let kinds: Vec<_> = standing(&area.0, &request).seats.into_iter().map(|(_, seat)| seat).collect();
    let said = done(Reason::Saved);
    let seen = Gone { by: ProcessId::current(), evidence: "after a restart of the system".into() };
    assert_eq!(kinds, [Seat::Reclaimed(said.clone()), Seat::Ending(said), Seat::Failed(failed), Seat::Silent, Seat::Lost, Seat::Unreadable, Seat::Gone(seen)]);
    // The writer says what it could not confirm, and exits. What cannot be
    // read is one of them, and cuts nothing short.
    let started = Instant::now();
    let (now, recorded) = wait(&area.0, std::slice::from_ref(&request), Duration::from_millis(200));
    assert!(recorded.is_ok() && started.elapsed() >= Duration::from_millis(200));
    assert_eq!(now[0].open(), targets[1..6]);
    let left = targets[1..6].iter().map(|t| t.birth.to_string()).collect();
    assert_eq!(standing(&area.0, &request).left, Word::Is(left));
    // One after the other is confirmed later, by its holder or a writer.
    holder.end();
    assert_eq!(open(&area, &request), targets[2..6]);
    for (target, by_holder) in [(2, true), (3, false), (4, false), (5, false)] {
        assert!(!clear(&area.0, &request).unwrap());
        assert_eq!(requests(&area.0).unwrap(), only(&request));
        if by_holder {
            reclaim(&area, &request, &targets[target]).unwrap();
        } else {
            gone(&area.0, &request, targets[target].birth, "looked").unwrap();
        }
    }
    // What the save came to is lost, and is no reason to stay for good.
    fs::write(dir(&area.0, request.id).join(SAVED), "{").unwrap();
    assert!(clear(&area.0, &request).unwrap());
    assert!(!area.state().exists());
}

#[test]
fn the_wait_ends_with_the_last_seat() {
    assert_eq!(RECLAIM_WAIT, Duration::from_secs(15), "the owner's decision of 2026-12-24");
    let area = Area::new();
    let targets = seats(2);
    let request = accepted(&area, &targets);
    let (path, asked) = (area.0.clone(), request.clone());
    let holders = std::thread::spawn(move || {
        for target in &asked.targets {
            std::thread::sleep(Duration::from_millis(80));
            reclaimed(&path, &asked, target.birth, &done(Reason::Saved)).unwrap();
        }
    });
    let started = Instant::now();
    let (now, recorded) = wait(&area.0, std::slice::from_ref(&request), RECLAIM_WAIT);
    assert!(now[0].open().is_empty() && recorded.is_ok());
    assert!(started.elapsed() < RECLAIM_WAIT / 2);
    holders.join().unwrap();
    assert_eq!(standing(&area.0, &request).left, Word::Is(BTreeSet::new()));
    // The record cannot be written: how the seats stand is told all the same.
    fs::remove_file(dir(&area.0, request.id).join(LEFT)).unwrap();
    fs::create_dir_all(dir(&area.0, request.id).join(LEFT).join("x")).unwrap();
    let (now, recorded) = wait(&area.0, std::slice::from_ref(&request), Duration::ZERO);
    assert!(now[0].open().is_empty() && recorded.is_err());
    // An earlier writer's request gets no word of this one.
    let area = Area::new();
    let request = asked_by(&area, accepted(&area, &targets), ended());
    assert!(wait(&area.0, &[request.clone()], Duration::ZERO).1.is_ok());
    assert_eq!(standing(&area.0, &request).left, Word::None);
}

/// A request that is over asks nothing of anybody, whatever a crash left.
#[test]
fn a_cleared_request_has_no_effect_on_later_starts() {
    let area = Area::new();
    let targets = seats(2);
    let request = accepted(&area, &targets);
    saved(&area.0, &request, Save::Done).unwrap();
    for target in &targets {
        reclaim(&area, &request, target).unwrap();
    }
    // Cut off right after the request was removed.
    fs::remove_file(dir(&area.0, request.id).join(REQUEST)).unwrap();
    assert_eq!(area.files(&request).len(), 3);
    assert_eq!(requests(&area.0).unwrap(), Requests::default());
    assert!(Watch::new(&area.0, targets[0].birth).poll().unwrap().is_none());
    // A late word brings nothing back.
    assert!(reclaim(&area, &request, &targets[0]).is_err());
    assert!(saved(&area.0, &request, Save::Done).is_err());
    assert!(gone(&area.0, &request, targets[0].birth, "x").is_err());
    // The next shutdown starts from nothing: no save, no seat done.
    let again = accepted(&area, &targets);
    let now = standing(&area.0, &again);
    assert_eq!((now.saved.clone(), now.open()), (Word::None, targets.clone()));
    assert!(reclaim(&area, &request, &targets[0]).is_err(), "about the old request");
    assert_eq!(open(&area, &again), targets);
    let stranger = Uuid::new_v4();
    assert!(reclaimed(&area.0, &again, stranger, &done(Reason::Saved)).is_err());
    assert!(gone(&area.0, &again, stranger, "x").is_err());
    assert_eq!(area.files(&again), [REQUEST]);
    sweep(&area.0).unwrap();
    assert_eq!(names(&quit(&area.0)), [again.id.to_string()]);
}

/// Cut off while it is taken away: never a request whose results are gone,
/// which would read as seats that were not confirmed.
#[cfg(unix)]
#[test]
fn the_request_is_the_first_to_go() {
    let area = Area::new();
    let targets = seats(1);
    let request = accepted(&area, &targets);
    reclaim(&area, &request, &targets[0]).unwrap();
    // (What stops the rest here stands in for the crash.)
    let stop = quit(&area.0).join(Uuid::nil().to_string());
    std::os::unix::fs::symlink(&area.0, &stop).unwrap();
    assert!(clear(&area.0, &request).is_err());
    assert_eq!(area.files(&request), [targets[0].birth.to_string()]);
    fs::remove_file(stop).unwrap();
    sweep(&area.0).unwrap();
    assert!(!area.state().exists());
}

#[test]
fn what_is_not_known_is_never_removed() {
    let area = Area::new();
    let targets = seats(1);
    fs::create_dir(quit(&area.0)).unwrap();
    fs::write(quit(&area.0).join(".DS_Store"), "mine").unwrap();
    let request = accepted(&area, &targets);
    let own = dir(&area.0, request.id);
    fs::write(own.join("notes.txt"), "mine").unwrap();
    fs::create_dir(own.join(SAVED)).unwrap();
    reclaim(&area, &request, &targets[0]).unwrap();
    assert!(clear(&area.0, &request).unwrap());
    assert_eq!(names(&own), ["notes.txt", SAVED]);
    assert_eq!(names(&quit(&area.0)).len(), 2);
    assert_eq!(requests(&area.0).unwrap(), Requests::default());
}

/// As long as a request is there, no version restores. Then nothing of it
/// is in the way, and what others keep in the state stays.
#[test]
fn the_restore_is_held_as_long_as_the_request_is_there() {
    let area = Area::new();
    let targets = seats(1);
    let other = area.state().join("seat");
    fs::create_dir(&other).unwrap();
    let request = accepted(&area, &targets);
    reclaim(&area, &request, &targets[0]).unwrap();
    assert!(super::super::check(&area.0).is_err());
    assert!(clear(&area.0, &request).unwrap());
    assert_eq!(names(&area.state()), ["seat"]);
    assert!(super::super::check(&area.0).is_err());
    fs::remove_dir(other).unwrap();
    let request = accepted(&area, &targets);
    reclaim(&area, &request, &targets[0]).unwrap();
    assert!(clear(&area.0, &request).unwrap());
    assert!(super::super::check(&area.0).is_ok());
}
