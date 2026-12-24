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
const EPOCH: Uuid = Uuid::from_u128(1);
fn accepted(area: &Area, targets: &[Target]) -> Request {
    accepted_in(EPOCH, area, targets)
}
fn accepted_in(epoch: Uuid, area: &Area, targets: &[Target]) -> Request {
    let mut asked = accept(&area.0, epoch, targets.to_vec()).unwrap();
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
fn word_of(area: &Area, target: &Target, said: &Reclaim) -> io::Result<()> {
    reclaimed_by(target.holder, &area.0, target.birth, said)
}
fn reclaim(area: &Area, target: &Target) -> io::Result<()> {
    word_of(area, target, &done(Reason::Saved))
}
/// The end of a shutdown, as the next start does it.
fn cleared(area: &Area, request: &Request) -> bool {
    let done = clear(&area.0, request).unwrap();
    sweep(&area.0).unwrap();
    done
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
    assert_eq!(accept(&area.0, EPOCH, targets.clone()).unwrap(), std::slice::from_ref(&first));
    assert_eq!(accept(&area.0, EPOCH, targets[..1].to_vec()).unwrap(), std::slice::from_ref(&first));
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
fn an_older_shutdown_does_not_stand_in_for_this_one() {
    let area = Area::new();
    let mut old = seats(3);
    let mut holder = Process::new();
    old[2].holder = holder.1;
    let mut writer = Process::new();
    let first = asked_by(&area, accepted(&area, &old), writer.1);
    writer.end();
    reclaim(&area, &old[0]).unwrap();
    // One of the new ones is on the seat of an old one.
    let new: Vec<_> = old[..2].iter().map(|t| Target { birth: Uuid::new_v4(), holder: holder.1, ..t.clone() }).collect();
    for target in &new {
        assert!(Watch::new(&area.0, target.birth).poll().unwrap().is_none(), "the old request is not about it");
    }
    let held: Vec<_> = old[2..].iter().chain(&new).cloned().collect();
    let second = accepted(&area, &held);
    assert_eq!(second.targets, held);
    assert_eq!(accepted(&area, &held), second);
    // Each has its own save, and nobody speaks for the writer before.
    assert!(saved(&area.0, &first, Save::Done).is_err());
    saved(&area.0, &second, Save::Failed).unwrap();
    assert_eq!((standing(&area.0, &first).saved, standing(&area.0, &second).saved), (Word::None, Word::Is(Save::Failed)));
    let why = |birth| Watch::new(&area.0, birth).poll().unwrap();
    assert_eq!([why(old[1].birth), why(new[0].birth)], [Some(Reason::WriterGone), Some(Reason::Saved)]);
    // What is said of a seat is said to both.
    reclaim(&area, &old[2]).unwrap();
    holder.end();
    assert_eq!((open(&area, &first), open(&area, &second)), (old[1..2].to_vec(), new.clone()));
    gone(&area.0, old[1].birth, "looked").unwrap();
    // Each goes when its own seats are confirmed.
    assert!(cleared(&area, &first) && !cleared(&area, &second));
    assert_eq!(requests(&area.0).unwrap(), only(&second));
    assert!(clear(&area.0, &first).unwrap(), "it is gone, and that is no 'not yet'");
}

/// A holder that has said its word looks no more: the next writer asks
/// before its process is gone, or a moment after.
#[test]
fn a_word_said_before_is_not_lost_to_a_later_request() {
    let area = Area::new();
    let mut holder = Process::new();
    let mut targets = seats(3);
    targets[0].holder = holder.1;
    let first = asked_by(&area, accepted(&area, &targets), ended());
    reclaim(&area, &targets[0]).unwrap();
    gone(&area.0, targets[1].birth, "looked").unwrap();
    // (Not final: it stays with the older one.)
    word_of(&area, &targets[2], &Reclaim { outcome: Outcome::Unconfirmed("a child is left".into()), ..done(Reason::Saved) }).unwrap();
    let second = accepted(&area, &targets);
    assert_eq!(standing(&area.0, &second).seats[2].1, Seat::Lost);
    assert!(matches!(standing(&area.0, &second).seats[0].1, Seat::Ending(_)));
    holder.end();
    assert_eq!((open(&area, &first), open(&area, &second)), (targets[2..].to_vec(), targets[2..].to_vec()));
    // The words of another start are not carried over.
    let other = Target { birth: Uuid::new_v4(), ..targets[0].clone() };
    let third = accepted(&area, std::slice::from_ref(&other));
    assert_eq!(open(&area, &third), [other]);
}

/// The next shutdown of the same process has its own save, as that of any
/// other has. A word that reached one of the two only is shared.
#[test]
fn each_shutdown_has_its_own_results_and_shares_the_seats() {
    let area = Area::new();
    let targets = seats(2);
    let first = accepted(&area, &targets);
    saved(&area.0, &first, Save::Failed).unwrap();
    let second = accepted_in(Uuid::from_u128(2), &area, &targets);
    assert_ne!(first.id, second.id);
    saved(&area.0, &second, Save::Done).unwrap();
    assert_eq!([&first, &second].map(|r| standing(&area.0, r).saved), [Word::Is(Save::Failed), Word::Is(Save::Done)]);
    reclaim(&area, &targets[0]).unwrap();
    word_of(&area, &targets[1], &Reclaim { outcome: Outcome::Unconfirmed("x".into()), ..done(Reason::Saved) }).unwrap();
    for request in [&first, &second] {
        fs::remove_file(dir(&area.0, request.id).join(targets[0].birth.to_string())).unwrap();
        assert_eq!(open(&area, request).len(), 2);
        share(&area.0).unwrap();
        assert_eq!(open(&area, request), targets[1..]);
    }
}

/// …and one that comes while the word is being said hears it too.
#[test]
fn a_word_reaches_a_request_that_comes_meanwhile() {
    for _ in 0..30 {
        let area = Area::new();
        let targets = seats(1);
        let first = asked_by(&area, accepted(&area, &targets), ended());
        let second = std::thread::scope(|s| {
            let asked = s.spawn(|| accepted(&area, &targets));
            // (Whoever is refused, as on Windows, tries again: so does a holder.)
            while reclaim(&area, &targets[0]).is_err() {}
            asked.join()
        });
        // (`accepted` wants one answer of its own: the older one is another's.)
        assert_eq!((open(&area, &first), open(&area, &second.unwrap())), (vec![], vec![]));
    }
}

/// Two ways to quit at once: both write the same files.
#[test]
fn two_quits_at_once_do_not_spoil_each_others_records() {
    let area = Area::new();
    let request = accepted(&area, &seats(1));
    std::thread::scope(|s| {
        for how in [Save::Done, Save::NotKept] {
            let (area, request) = (&area, &request);
            s.spawn(move || {
                for _ in 0..50 {
                    saved(&area.0, request, how).unwrap();
                    assert!(wait(&area.0, std::slice::from_ref(request), Duration::ZERO).1.is_ok());
                }
            });
        }
    });
    let now = standing(&area.0, &request);
    assert!(matches!((now.saved, now.left), (Word::Is(_), Word::Is(_))));
}

#[test]
fn nothing_is_written_when_nothing_is_held() {
    let area = Area::new();
    assert_eq!(accept(&area.0, EPOCH, vec![]).unwrap(), []);
    assert_eq!(names(&area.state()), [""; 0]);
    fs::remove_dir(area.state()).unwrap();
    assert_eq!(accept(&area.0, EPOCH, vec![]).unwrap(), []);
    // Targets without the state of any holder: an error, and nothing made up.
    assert!(accept(&area.0, EPOCH, seats(1)).is_err());
    assert!(!area.state().exists());
}

/// FR-21 step 1: what could not be written is not accepted, and no holder
/// can take what is there for a request.
#[test]
fn a_request_that_cannot_be_written_is_no_request() {
    // A file where the directory belongs.
    let area = Area::new();
    fs::write(quit(&area.0), "x").unwrap();
    assert!(accept(&area.0, EPOCH, seats(1)).is_err());
    assert!(requests(&area.0).is_err() && sweep(&area.0).is_err());
    assert!(reclaim(&area, &seats(1)[0]).is_err());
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
    assert!(accept(&area.0, EPOCH, unknown).is_err());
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
        assert!(reclaim(&area, &me[0]).is_err(), "{name}");
        sweep(&area.0).unwrap();
        assert!(file.exists(), "{name}: it stays, for the restore to be held");
        assert!(clear(&area.0, &request).is_err() && file.exists(), "{name}");
        // It does not keep the user from quitting: the seats are asked for anew.
        let again = accepted(&area, &me);
        assert_eq!(Watch::new(&area.0, me[0].birth).poll().unwrap(), None, "{name}");
        saved(&area.0, &again, Save::Done).unwrap();
        assert_eq!(Watch::new(&area.0, me[0].birth).poll().unwrap(), Some(Reason::Saved), "{name}");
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
        assert!(reclaim(&area, &me[0]).is_err());
        let area = Area::new();
        fs::create_dir(quit(&area.0)).unwrap();
        symlink(&real, dir(&area.0, request.id)).unwrap();
        assert_eq!(requests(&area.0).unwrap().unreadable, [request.id]);
        assert!(sweep(&area.0).is_err());
        let area = Area::new();
        symlink(quit(&elsewhere.0), quit(&area.0)).unwrap();
        assert!(requests(&area.0).is_err() && accept(&area.0, EPOCH, me.clone()).is_err());
        let area = Area::new();
        fs::remove_dir(area.state()).unwrap();
        symlink(elsewhere.state(), area.state()).unwrap();
        assert!(requests(&area.0).is_err() && sweep(&area.0).is_err() && accept(&area.0, EPOCH, me).is_err());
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
            "boot": super::super::identity::boot().unwrap(),
            "writer": { "pid": writer.pid, "created": writer.created },
            "targets": [{ "seat": "00000000", "birth": me[0].birth.to_string(), "holder": { "pid": holder.pid, "created": holder.created } }],
        })
    );
    let file = dir(&area.0, request.id).join(SAVED);
    for (how, said) in [(Save::Done, "done"), (Save::Failed, "failed"), (Save::NotKept, "not_kept")] {
        asked_by(&area, request.clone(), request.writer);
        saved(&area.0, &request, how).unwrap();
        assert_eq!(load::<serde_json::Value>(&file).unwrap(), Some(serde_json::json!({ "how": said })));
        save(&file, &serde_json::json!({ "how": said, "tabs": 3 })).unwrap();
        assert_eq!(standing(&area.0, &request).saved, Word::Is(how));
    }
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
            last = watch.poll_at(start + Duration::from_secs(at)).unwrap().map(|reason| (at, reason));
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
/// save (on disk the same thing), or when some of the seats are gone. The others end all the same.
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
            reclaim(&area, &targets[0]).unwrap();
            left = &targets[1..];
        }
        request = asked_by(&area, request, writer.1);
        let mut watches: Vec<_> = left.iter().map(|t| Watch::new(&area.0, t.birth)).collect();
        assert_eq!(watches.iter_mut().all(|w| w.poll().unwrap().is_none()), lost_after == "request", "{lost_after}");
        writer.end();
        for (target, watch) in left.iter().zip(&mut watches) {
            let reason = watch.poll().unwrap().expect(lost_after);
            assert_eq!(reason, if lost_after == "some seats" { Reason::Saved } else { Reason::WriterGone });
            word_of(&area, target, &done(reason)).unwrap();
        }
        // The next start tells the save from the seats.
        let now = standing(&area.0, &request);
        assert_eq!(now.saved, if lost_after == "some seats" { Word::Is(Save::Done) } else { Word::None });
        assert_eq!((now.open(), now.left), (vec![], Word::None));
        assert!(cleared(&area, &request));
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
    reclaim(&area, &targets[0]).unwrap();
    reclaim(&area, &targets[1]).unwrap();
    word_of(&area, &targets[2], &failed).unwrap();
    fs::write(dir(&area.0, request.id).join(targets[5].birth.to_string()), "{").unwrap();
    gone(&area.0, targets[6].birth, "after a restart of the system").unwrap();
    assert!(gone(&area.0, targets[3].birth, "x").is_err(), "its holder is there");
    assert!(gone(&area.0, targets[4].birth, "").is_err(), "no evidence");
    assert!(reclaimed(&area.0, targets[4].birth, &done(Reason::Saved)).is_err(), "this is not its holder");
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
            reclaim(&area, &targets[target]).unwrap();
        } else {
            gone(&area.0, targets[target].birth, "looked").unwrap();
        }
    }
    // What the save came to is lost, and is no reason to stay for good.
    fs::write(dir(&area.0, request.id).join(SAVED), "{").unwrap();
    assert!(cleared(&area, &request));
    assert!(!area.state().exists());
}

#[test]
fn the_wait_ends_with_the_last_seat() {
    assert_eq!(RECLAIM_WAIT, Duration::from_secs(15), "the owner's decision of 2026-12-24");
    let area = Area::new();
    let mut holder = Process::new();
    let mut targets = seats(2);
    targets.iter_mut().for_each(|t| t.holder = holder.1);
    let request = accepted(&area, &targets);
    let (path, asked) = (Area(area.0.clone()), request.clone());
    let holders = std::thread::spawn(move || {
        for target in &asked.targets {
            std::thread::sleep(Duration::from_millis(80));
            reclaim(&path, target).unwrap();
        }
        holder.end();
        std::mem::forget(path); // (not this one's to remove)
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
    // A holder that is gone and has said nothing will say nothing.
    let area = Area::new();
    let request = accepted(&area, &seats(1));
    let started = Instant::now();
    let (now, _) = wait(&area.0, std::slice::from_ref(&request), RECLAIM_WAIT);
    assert_eq!((&now[0].seats[0].1, now[0].open().len()), (&Seat::Lost, 1));
    assert!(started.elapsed() < RECLAIM_WAIT / 2);
    // An earlier writer's request gets no word of this one.
    let request = asked_by(&area, request, ended());
    fs::remove_file(dir(&area.0, request.id).join(LEFT)).unwrap();
    assert!(wait(&area.0, std::slice::from_ref(&request), Duration::ZERO).1.is_err());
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
        reclaim(&area, target).unwrap();
    }
    // Cut off right after the request was removed.
    fs::remove_file(dir(&area.0, request.id).join(REQUEST)).unwrap();
    assert_eq!(area.files(&request).len(), 3);
    assert_eq!(requests(&area.0).unwrap(), Requests::default());
    assert!(Watch::new(&area.0, targets[0].birth).poll().unwrap().is_none());
    // A late word brings nothing back.
    assert!(reclaim(&area, &targets[0]).is_err());
    assert!(saved(&area.0, &request, Save::Done).is_err());
    assert!(gone(&area.0, targets[0].birth, "x").is_err());
    // The next shutdown starts from nothing: no save, no seat done.
    let again = accepted(&area, &targets);
    let now = standing(&area.0, &again);
    assert_eq!((now.saved.clone(), now.open()), (Word::None, targets.clone()));
        assert_eq!(open(&area, &again), targets);
    let stranger = Target { birth: Uuid::new_v4(), ..targets[0].clone() };
    assert!(reclaim(&area, &stranger).is_err() && gone(&area.0, stranger.birth, "x").is_err());
    assert_eq!(area.files(&again), [REQUEST]);
    sweep(&area.0).unwrap();
    assert_eq!(names(&quit(&area.0)), [again.id.to_string()]);
}

/// Ctrl+C and the tray's Quit at once, while the start is still clearing up.
#[test]
fn quitting_and_clearing_up_do_not_get_in_each_others_way() {
    let area = Area::new();
    let targets = seats(2);
    // (The state is there as long as a seat is held.)
    fs::create_dir(area.state().join("seat")).unwrap();
    let over = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !over.load(std::sync::atomic::Ordering::Relaxed) {
                sweep(&area.0).unwrap();
            }
        });
        let both: Vec<_> = (0..2).map(|_| s.spawn(|| (0..40).map(|_| accept(&area.0, EPOCH, targets.clone()).map_err(|e| e.to_string())).collect::<Vec<_>>())).collect();
        let answers: Vec<_> = both.into_iter().flat_map(|t| t.join().unwrap()).collect();
        over.store(true, std::sync::atomic::Ordering::Relaxed);
        let first = answers[0].as_ref().unwrap();
        assert!(answers.iter().all(|a| a.as_ref() == Ok(first)), "one request for all of them");
        assert_eq!(requests(&area.0).unwrap(), only(&first[0]));
    });
}

/// Cut off while it is taken away: never a request whose results are gone,
/// which would read as seats that were not confirmed.
#[cfg(unix)]
#[test]
fn the_request_is_the_first_to_go() {
    let area = Area::new();
    let targets = seats(1);
    let request = accepted(&area, &targets);
    reclaim(&area, &targets[0]).unwrap();
    // (What stops the rest here stands in for the crash.)
    let stop = quit(&area.0).join(Uuid::nil().to_string());
    std::os::unix::fs::symlink(&area.0, &stop).unwrap();
    assert!(clear(&area.0, &request).unwrap() && sweep(&area.0).is_err());
    assert_eq!(area.files(&request), [targets[0].birth.to_string()]);
    fs::remove_file(stop).unwrap();
    sweep(&area.0).unwrap();
    assert!(!area.state().exists());
}

/// What is said about an open request stays, and one that cannot be read
/// keeps nobody from saying it.
#[test]
fn clearing_up_takes_nothing_from_an_open_request() {
    let area = Area::new();
    let targets = seats(2);
    let bad = accepted(&area, &seats(1));
    fs::write(dir(&area.0, bad.id).join(REQUEST), "{").unwrap();
    let request = accepted(&area, &targets);
    saved(&area.0, &request, Save::Done).unwrap();
    assert!(reclaim(&area, &targets[0]).is_err(), "it may be asked for there too");
    sweep(&area.0).unwrap();
    let now = standing(&area.0, &request);
    assert_eq!((now.saved.clone(), now.open()), (Word::Is(Save::Done), targets[1..].to_vec()));
    assert_eq!(requests(&area.0).unwrap(), Requests { unreadable: vec![bad.id], ..only(&request) });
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
    reclaim(&area, &targets[0]).unwrap();
    assert!(cleared(&area, &request));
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
    reclaim(&area, &targets[0]).unwrap();
    assert!(super::super::check(&area.0).is_err());
    assert!(cleared(&area, &request));
    assert_eq!(names(&area.state()), ["seat"]);
    assert!(super::super::check(&area.0).is_err());
    fs::remove_dir(other).unwrap();
    let request = accepted(&area, &targets);
    reclaim(&area, &targets[0]).unwrap();
    assert!(cleared(&area, &request));
    assert!(super::super::check(&area.0).is_ok());
}

#[test]
fn a_request_from_before_a_start_of_the_computer_is_told_apart() {
    let area = Area::new();
    let request = accepted(&area, &seats(1));
    // What is read back is what was asked, with the start it was asked in.
    assert_eq!(requests(&area.0).unwrap().readable, std::slice::from_ref(&request));
    assert!(request.boot.is_some() && !request.from_before());
    assert!(Request { boot: Some([7; 16]), ..request.clone() }.from_before());
    // One that does not say so is no evidence.
    let mut old = serde_json::to_value(&request).unwrap();
    old.as_object_mut().unwrap().remove("boot");
    let old: Request = serde_json::from_value(old).unwrap();
    assert!(old.boot.is_none() && !old.from_before());
}
