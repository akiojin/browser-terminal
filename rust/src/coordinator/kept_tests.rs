use super::*;
use crate::pty::{Answered, Identity, Left, LeftNow, Retained};
use crate::split::{fault, recovery};
use crate::supervisor::output::{Keep, Next, Output, LIMITS};
use crate::update::process::ProcessId;

/// The holder's side of a kept PTY: its real output store, and what it was
/// told, in order.
pub(super) struct Holder {
    area: PathBuf,
    id: String,
    pub(super) birth: uuid::Uuid,
    pub(super) output: Mutex<Output>,
    told: Mutex<Vec<String>>,
    /// What it is told of a save does not arrive.
    deaf: std::sync::atomic::AtomicBool,
    awaited: Mutex<Vec<Tell>>,
    gone: Mutex<bool>,
    lock: Mutex<Option<Option<Lock>>>,
    /// Nobody can go on with it.
    pub(super) refuses: std::sync::atomic::AtomicBool,
    /// Its program is not there yet.
    pub(super) starting: std::sync::atomic::AtomicBool,
    pub(super) away: Mutex<Option<crate::pty::Away>>,
    /// The note beside its seat, and what the host now says for the next one.
    pub(super) note: Mutex<Option<Answered>>,
    pub(super) says: Mutex<Option<Option<Answered>>>,
}
type Tell = Box<dyn FnOnce(bool) + Send>;
impl Holder {
    pub(super) fn new(area: &Path, id: &str, birth: uuid::Uuid) -> Self {
        let output = Output::new(birth.into_bytes(), 0, LIMITS, Keep::Disk);
        Self {
            area: area.to_owned(),
            id: id.to_owned(),
            birth,
            output: Mutex::new(output),
            told: Mutex::default(),
            deaf: Default::default(),
            awaited: Mutex::default(),
            gone: Mutex::default(),
            lock: Mutex::default(),
            refuses: Default::default(),
            starting: Default::default(),
            away: Mutex::default(),
            note: Mutex::default(),
            says: Mutex::default(),
        }
    }
    pub(super) fn told(&self, what: &str) {
        self.told.lock().unwrap().push(what.to_owned());
    }
    pub(super) fn is(&self, id: &str) -> bool {
        self.id == id
    }
    pub(super) fn follow(&self, from: Point) -> std::io::Result<()> {
        let there = !self.refuses.load(Ordering::Relaxed)
            && self.output.lock().unwrap().attach(Some(from));
        there
            .then_some(())
            .ok_or_else(|| std::io::Error::other("no such place"))
    }
    /// Nobody was told that it is gone. (By then it is.)
    pub(super) fn stays(&self, id: &str) -> bool {
        self.id == id && !*self.gone.lock().unwrap()
    }
    pub(super) fn goes(&self, rig: &mut Rig) {
        *self.gone.lock().unwrap() = true;
        self.answers(rig, true);
    }
    fn answers(&self, rig: &mut Rig, gone: bool) {
        for tell in std::mem::take(&mut *self.awaited.lock().unwrap()) {
            tell(gone);
        }
        while let Ok(command) = rig.rx.try_recv() {
            rig.core.handle(command);
        }
    }
    fn heard(&self) -> Vec<String> {
        self.told.lock().unwrap().clone()
    }
    fn owner(&self) -> recovery::Owner {
        let who = self.identity();
        recovery::Owner {
            area: who.area,
            boot: who.boot,
            holder: who.holder,
            id: self.id.clone(),
            birth: who.birth.into_bytes(),
        }
    }
}
impl Retained for Holder {
    fn id(&self) -> &str {
        &self.id
    }
    fn pid(&self) -> Option<u32> {
        (!self.starting.load(Ordering::Relaxed)).then_some(4242)
    }
    fn identity(&self) -> Identity {
        Identity {
            area: [1; 16],
            boot: [2; 16],
            holder: ProcessId {
                pid: 77,
                created: 8,
            },
            birth: self.birth,
        }
    }
    fn records(&self) -> PathBuf {
        self.area.join("pty-supervisor/records")
    }
    fn saved(&self, raw: u64, out: u64) {
        if self.deaf.load(Ordering::Relaxed) {
            return;
        }
        assert!(self.output.lock().unwrap().saved(raw, out));
        self.told(&format!("saved {raw} {out}"));
    }
    fn image(&self, id: u64) -> Option<Image> {
        self.output.lock().unwrap().image(id)
    }
    fn release(&self) {
        self.told("release");
    }
    fn locked(&self, lock: Option<Lock>) {
        if !self.deaf.load(Ordering::Relaxed) {
            *self.lock.lock().unwrap() = Some(lock);
        }
    }
    fn lock(&self) -> std::io::Result<Option<Option<Lock>>> {
        Ok(self.lock.lock().unwrap().clone())
    }
    fn answered(&self, answered: Option<Answered>) {
        *self.says.lock().unwrap() = Some(answered);
    }
    fn was_answered(&self) -> std::io::Result<Option<Answered>> {
        Ok(self.note.lock().unwrap().take())
    }
    fn origin(&self) -> std::io::Result<Point> {
        Ok(self.output.lock().unwrap().origin().clone())
    }
    fn reaches(&self) -> std::io::Result<u64> {
        Ok(self.output.lock().unwrap().reaches())
    }
    fn witness(&self, raw: u64, out: u64) -> std::io::Result<Option<[u8; 32]>> {
        Ok(self.output.lock().unwrap().witness(raw, out))
    }
    fn released(&self) -> bool {
        self.heard().iter().any(|t| t == "release")
    }
    fn await_gone(self: Arc<Self>, _: Duration, tell: Tell) {
        self.awaited.lock().unwrap().push(tell);
    }
}

/// A start whose PTYs are kept.
pub(super) fn started(p: &Persisted) -> Rig {
    let rig = p.started();
    *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
    rig
}
/// The host is killed, and another one starts: it finds the holders, or
/// whatever `left` says of them.
pub(super) fn after(p: &Persisted, killed: Rig, left: impl Fn(Arc<Holder>) -> LeftNow) -> Rig {
    taken_up(p, killed, left, true)
}
/// `starts`: its tabs get shells.
fn taken_up(
    p: &Persisted,
    killed: Rig,
    left: impl Fn(Arc<Holder>) -> LeftNow,
    starts: bool,
) -> Rig {
    let mut rig = begun(p, killed, left, starts);
    let found = rig.backend.holders.lock().unwrap().len();
    for n in 0..found {
        comes(&mut rig, n);
    }
    rig
}
/// The same, and nothing has come from the holders yet.
pub(super) fn begins(p: &Persisted, killed: Rig, left: impl Fn(Arc<Holder>) -> LeftNow) -> Rig {
    begun(p, killed, left, true)
}
fn begun(
    p: &Persisted,
    killed: Rig,
    left: impl Fn(Arc<Holder>) -> LeftNow,
    starts: bool,
) -> Rig {
    p.disk.flush();
    let holders = std::mem::take(&mut *killed.backend.holders.lock().unwrap());
    drop(killed);
    let mut rig = p.rig();
    let sink = || Box::new(|_: PtyEvent| {});
    let spawns = holders.iter().map(|h| FakeSpawn {
        spec: SpawnSpec {
            program: h.id.clone(),
            args: vec![],
            cwd: PathBuf::new(),
            env: vec![],
            unset: vec![],
            cols: 0,
            rows: 0,
        },
        sink: sink(),
        ops: Arc::default(),
    });
    *rig.backend.spawns.lock().unwrap() = spawns.collect();
    let left = holders.iter().map(|h| {
        let (id, now) = (h.id.clone(), left(h.clone()));
        *h.gone.lock().unwrap() |= matches!(now, LeftNow::Gone);
        let away = *h.away.lock().unwrap();
        Left { id, now, away }
    });
    *rig.backend.left.lock().unwrap() = Some(left.collect());
    *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
    *rig.backend.holders.lock().unwrap() = holders;
    *rig.backend.starts_none.lock().unwrap() = !starts;
    let reading = store::read_store(&p.store());
    rig.core.execute_startup_restore(Some(reading));
    rig
}
pub(super) fn here(holder: Arc<Holder>) -> LeftNow {
    LeftNow::Here(holder)
}
/// Shells that were started for a tab, and not found.
fn new_shells(rig: &Rig) -> usize {
    let spawns = rig.backend.spawns.lock().unwrap();
    spawns
        .iter()
        .filter(|s| s.spec.program == "shell.exe")
        .count()
}
/// A page opens the tab, and has got what there is.
pub(super) fn opens(rig: &mut Rig, id: &str) -> Client {
    let page = rig.attach_to(id);
    served(rig, id);
    page
}
pub(super) fn served(rig: &mut Rig, id: &str) {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        rig.pump();
        let terminal = &rig.core.session_mut(id).unwrap().terminal;
        if terminal.as_ref().is_none_or(follow::Terminal::is_served) {
            return;
        }
        assert!(Instant::now() < until, "no state came");
        std::thread::sleep(Duration::from_millis(1));
    }
}
/// What a page that opens the tab is shown.
fn shown(rig: &mut Rig, id: &str) -> Vec<u8> {
    let sent = opens(rig, id).drain();
    let bytes = sent.iter().filter_map(|m| match m {
        Outbound::Binary(b) => Some(b.clone()),
        _ => None,
    });
    bytes.collect::<Vec<_>>().concat()
}
pub(super) fn holder(rig: &Rig, n: usize) -> Arc<Holder> {
    rig.backend.holders.lock().unwrap()[n].clone()
}
/// What the program of spawn `n` writes, by way of its holder.
pub(super) fn writes(rig: &mut Rig, n: usize, bytes: &[u8]) {
    holder(rig, n).output.lock().unwrap().push(bytes);
    comes(rig, n);
}
/// What the holder has for its host.
pub(super) fn comes(rig: &mut Rig, n: usize) {
    let holder = holder(rig, n);
    loop {
        let next = holder.output.lock().unwrap().next(usize::MAX);
        let Next::Chunk(chunk) = next else { return };
        rig.emit(n, PtyEvent::Kept(Box::new(chunk)));
    }
}
pub(super) fn save(rig: &mut Rig, p: &Persisted) {
    rig.core.persist_now();
    p.disk.flush();
}
fn restored(p: &Persisted, holder: &Holder) -> recovery::Restored {
    recovery::restore(
        &store::read_store(&p.store()),
        &holder.records(),
        &holder.owner(),
    )
    .unwrap()
}

#[test]
fn the_holder_gives_up_only_what_is_on_disk_with_its_place() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let mut client = rig.attach_new();
    let id = client.session();
    client.drain();
    writes(&mut rig, 0, b"first");
    assert_eq!(client.drain(), [Outbound::Binary(b"first".to_vec())]);
    let release = p.hold_writes();
    rig.core.persist_now();
    let seat = holder(&rig, 0);
    assert!(seat.heard().is_empty());
    drop(release);
    p.disk.flush();
    assert_eq!(seat.heard(), ["saved 5 5"]);
    writes(&mut rig, 0, b" second");
    save(&mut rig, &p);
    assert_eq!(seat.heard(), ["saved 5 5", "saved 12 12"]);
    // A host that comes after this one goes on from there.
    let found = restored(&p, &seat);
    assert_eq!(
        (found.raw, found.out, found.history_end, found.behind),
        (12, 12, 12, 0)
    );
    assert_eq!(found.seat.id, id);
    assert_eq!(p.saved()[0].scrollback, b"first second");
}

#[test]
fn a_tab_that_goes_lets_its_holder_go_once_that_is_on_disk() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"to be kept in the past");
    save(&mut rig, &p);
    let release = p.hold_writes();
    rig.emit(0, PtyEvent::Exited);
    assert_eq!(rig.core.sessions.len(), 0);
    let seat = holder(&rig, 0);
    assert_eq!(seat.heard().len(), 1, "{:?}", seat.heard());
    drop(release);
    p.disk.flush();
    assert_eq!(seat.heard().last().unwrap(), "release");
    let past = store::read_store(&p.store()).plan.past;
    assert!(past.iter().any(|r| r.id == id));
}

#[test]
fn a_save_that_fails_releases_nothing() {
    let p = Persisted::new();
    let mut rig = started(&p);
    rig.attach_new();
    rig.attach_new();
    writes(&mut rig, 0, b"one");
    writes(&mut rig, 1, b"two");
    save(&mut rig, &p);
    // The index cannot be written: the place of its new file is taken.
    let mut new = p.index().into_os_string();
    new.push(".tmp");
    let new = PathBuf::from(new);
    std::fs::create_dir_all(new.join("taken")).unwrap();
    let (gone, stays) = (holder(&rig, 0), holder(&rig, 1));
    writes(&mut rig, 1, b" more");
    rig.emit(0, PtyEvent::Exited);
    save(&mut rig, &p);
    assert_eq!(gone.heard(), ["saved 3 3"]);
    assert_eq!(stays.heard(), ["saved 3 3"]);
    // The next save that is written takes both along.
    std::fs::remove_dir_all(&new).unwrap();
    save(&mut rig, &p);
    assert_eq!(gone.heard(), ["saved 3 3", "release"]);
    assert_eq!(stays.heard(), ["saved 3 3", "saved 8 8"]);
}

#[test]
fn a_place_for_the_records_that_is_taken_does_not_keep_the_histories_out() {
    let p = Persisted::new();
    std::fs::create_dir(p.dir.join("pty-supervisor")).unwrap();
    std::fs::write(p.dir.join("pty-supervisor/records"), b"not a directory").unwrap();
    let mut rig = started(&p);
    rig.attach_new();
    writes(&mut rig, 0, b"saved all the same");
    save(&mut rig, &p);
    assert_eq!(p.saved()[0].scrollback, b"saved all the same");
    assert!(holder(&rig, 0).heard().is_empty());
}

#[test]
fn a_second_shell_in_a_tab_begins_where_the_first_one_ended() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"of the first");
    save(&mut rig, &p);
    // As a shell that is started again in its tab.
    let (birth, before) = (uuid::Uuid::new_v4(), rig.core.sessions[0].kept.take());
    rig.core.release(before);
    holder(&rig, 0).goes(&mut rig);
    let worker = rig
        .core
        .spawn_shell(&id, birth, Path::new("/home/test"), None)
        .unwrap();
    let session = rig.core.session_mut(&id).unwrap();
    session.generation = birth;
    session.started(worker);
    session.scrollback.append(b"--new--");
    writes(&mut rig, 1, b"of the second");
    save(&mut rig, &p);
    assert_eq!(holder(&rig, 0).heard(), ["saved 12 12", "release"]);
    assert_eq!(holder(&rig, 1).heard(), ["saved 13 13"]);
    let found = restored(&p, &holder(&rig, 1));
    assert_eq!(
        (found.seat.history_start, found.out, found.history_end),
        (19, 13, 32)
    );
}

#[test]
fn what_a_holder_could_not_keep_is_said() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let mut client = rig.attach_new();
    client.drain();
    let seat = holder(&rig, 0);
    let mut small = LIMITS;
    (small.memory, small.disk, small.part) = (64, 128, 16);
    *seat.output.lock().unwrap() = Output::new(seat.birth.into_bytes(), 0, small, Keep::Memory);
    writes(&mut rig, 0, &[b'x'; 1000]);
    let said = client.drain();
    let lost = text_json(&said[0]);
    assert_eq!(lost["type"], "history_lost");
    assert!(lost["bytes"].as_u64().unwrap() > 800, "{lost}");
    assert_eq!(text_json(&said[1])["why"], "output-gap");
    assert!(matches!(&said[2], Outbound::Binary(b) if b.ends_with(b"xxxx")));
    assert!(p
        .audit_lines()
        .iter()
        .any(|l| l.contains("output are lost")));
}

#[test]
fn a_stop_of_the_server_saves_before_the_holders_go() {
    let p = Persisted::new();
    let mut rig = started(&p);
    rig.attach_new();
    writes(&mut rig, 0, b"the last words");
    let (reply, _done) = oneshot::channel();
    rig.core.handle(Command::Shutdown { ends: Vec::new(), reply });
    let told = holder(&rig, 0).heard();
    assert_eq!(told, ["saved 14 14", "end"]);
    assert_eq!(rig.ops(0, 1), [PtyOp::Kill]);
    assert!(p.saved()[0].alive);
}

#[tokio::test]
async fn an_image_comes_from_the_holder() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    let png = b"\x1b]1337;File=inline=1:iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==\x07";
    writes(&mut rig, 0, png);
    for (image, there) in [(1, true), (9, false)] {
        let (reply, answer) = oneshot::channel();
        rig.core.handle(Command::Image {
            session: id.clone(),
            image,
            reply,
        });
        assert_eq!(answer.await.unwrap().is_some(), there, "{image}");
    }
}

#[test]
fn a_tab_goes_on_after_its_server_was_killed() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"saved \x1b]0;a title\x07");
    save(&mut rig, &p);
    writes(&mut rig, 0, b"shown and not saved ");
    let seat = holder(&rig, 0);
    seat.output.lock().unwrap().push(b"seen by nobody ");
    let mut rig = after(&p, rig, here);
    assert_eq!(new_shells(&rig), 0);
    writes(&mut rig, 0, b"and more");
    let all = b"saved \x1b]0;a title\x07shown and not saved seen by nobody and more";
    assert_eq!(shown(&mut rig, &id), all);
    let tab = rig.list().remove(0);
    assert!(tab.alive && tab.held.is_none());
    assert_eq!(
        (tab.id.as_str(), tab.name.as_str(), tab.title.as_str()),
        (&*id, "shell-1", "a title")
    );
    save(&mut rig, &p);
    assert_eq!(p.saved()[0].scrollback, all);
    assert_eq!(restored(&p, &seat).behind, 0);
    assert_eq!(
        p.audit_lines()
            .iter()
            .filter(|l| l.contains("lost"))
            .count(),
        0
    );
    // Typing arrives, and the end of the program is the end of the tab.
    assert!(matches!(
        rig.core.exec(&id, &id, "shell-1", "ls", None),
        ExecOutcome::Sent { .. }
    ));
    assert_eq!(rig.ops(0, 1), [PtyOp::Write(b"ls\r".to_vec())]);
    rig.emit(0, PtyEvent::Exited);
    p.disk.flush();
    assert_eq!(seat.heard().last().unwrap(), "release");
}

/// The history can be ahead of the record: the server went between the two.
/// What is ahead comes from the holder again.
#[test]
fn what_was_saved_without_its_record_is_not_repeated() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"one ");
    save(&mut rig, &p);
    let seat = holder(&rig, 0);
    let record = seat.records().join(format!("{}.json", seat.birth));
    let before = std::fs::read(&record).unwrap();
    seat.deaf.store(true, Ordering::Relaxed);
    writes(&mut rig, 0, b"two ");
    save(&mut rig, &p);
    std::fs::write(&record, before).unwrap();
    seat.deaf.store(false, Ordering::Relaxed);
    assert_eq!(restored(&p, &seat).behind, 4);
    let mut rig = after(&p, rig, here);
    writes(&mut rig, 0, b"three");
    assert_eq!(shown(&mut rig, &id), b"one two three");
    save(&mut rig, &p);
    assert_eq!(p.saved()[0].scrollback, b"one two three");
    assert_eq!(restored(&p, &seat).behind, 0);
}

#[test]
fn a_full_screen_program_goes_on_without_a_marker() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"$ vi\r\n\x1b[?1049h");
    writes(&mut rig, 0, b"text");
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    writes(&mut rig, 0, b" more\x1b[?1049l$ ");
    assert_eq!(
        shown(&mut rig, &id),
        b"$ vi\r\n\x1b[?1049htext more\x1b[?1049l$ "
    );
}

#[test]
fn a_program_that_ended_meanwhile_is_reported_once() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"working ");
    save(&mut rig, &p);
    let seat = holder(&rig, 0);
    seat.output.lock().unwrap().push(b"done");
    seat.output.lock().unwrap().finish();
    let mut rig = after(&p, rig, here);
    rig.emit(0, PtyEvent::Exited);
    p.disk.flush();
    assert!(rig.list().is_empty());
    assert_eq!(seat.heard().last().unwrap(), "release");
    let past = store::read_store(&p.store()).plan.past;
    assert_eq!(past.len(), 1);
    // The server goes again before the holder has: nothing comes twice.
    let rig = after(&p, rig, here);
    assert!(rig.core.sessions.is_empty());
    assert_eq!(rig.core.past.iter().filter(|r| r.id == id).count(), 1);
    assert_eq!(seat.heard().iter().filter(|h| *h == "release").count(), 2);
}

#[test]
fn a_tab_that_had_not_been_saved_is_found() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let release = p.hold_writes();
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"an agent at work");
    // (Its saves never came to the disk.)
    *rig.core.cfg.store.as_ref().unwrap().pending.lock().unwrap() = None;
    drop(release);
    let mut rig = after(&p, rig, here);
    assert_eq!(rig.list()[0].id, id);
    assert_eq!(shown(&mut rig, &id), b"an agent at work");
    save(&mut rig, &p);
    assert_eq!(p.saved()[0].scrollback, b"an agent at work");
}

/// BT-006 FR-31, BT-009 FR-50: a page knows the shell it showed again after
/// the host was killed, is told of another one that somebody asked for, and
/// does not take a tab on hold for one that goes on.
#[test]
fn a_page_knows_the_shell_of_a_kept_tab_again() {
    fn told(client: &mut Client, kind: &str) -> serde_json::Value {
        let texts = client.drain().into_iter().filter_map(|m| match m {
            Outbound::Text(text) => serde_json::from_str::<serde_json::Value>(&text).ok(),
            _ => None,
        });
        let mut said: Vec<_> = texts.filter(|m| m["type"] == kind).collect();
        assert_eq!(said.len(), 1, "{said:?}");
        said.remove(0)
    }
    let p = Persisted::new();
    let mut rig = restart_tests::setup(&p, true);
    *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
    let mut page = rig.attach_new();
    let id = page.session();
    let first = told(&mut page, "session");
    assert_eq!(first["kept"], true);
    let listed = &rig.list()[0];
    assert!(listed.kept && first["run"] == *listed.run);
    writes(&mut rig, 0, b"of the first");
    save(&mut rig, &p);

    // Its shell is started anew before its eyes.
    let _answer = restart_tests::restart(&mut rig, &id, None, "saved");
    p.disk.flush();
    while let Ok(command) = rig.rx.try_recv() {
        rig.core.handle(command);
    }
    rig.emit(0, PtyEvent::Exited);
    holder(&rig, 0).goes(&mut rig);
    let sent = page.drain();
    let last: Vec<_> = sent.iter().rev().take(2).rev().cloned().collect();
    assert_eq!(last, [Outbound::Text(RENEWED_MSG.into()), Outbound::Close]);
    let next = told(&mut rig.attach_to(&id), "session");
    assert_eq!(next["kept"], true);
    assert_ne!(next["run"], first["run"]);
    writes(&mut rig, 1, b"of the second");
    save(&mut rig, &p);

    drop(rig.backend.holders.lock().unwrap().remove(0)); // (its folder went with it)
    let mut rig = after(&p, rig, here);
    let again = told(&mut opens(&mut rig, &id), "session");
    assert_eq!((&again["run"], &again["kept"]), (&next["run"], &next["kept"]));

    let mut rig = after(&p, rig, |_| LeftNow::Unsure("its holder does not answer".into()));
    let held = told(&mut rig.attach_to(&id), "session");
    assert!(held["held"].is_string() && held.get("kept").is_none(), "{held}");
    assert!(!rig.list()[0].kept);
}

#[test]
fn a_tab_that_cannot_be_gone_on_with_waits_and_nothing_is_started() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let (a, b) = (rig.attach_new().session(), rig.attach_new().session());
    writes(&mut rig, 0, b"of a");
    writes(&mut rig, 1, b"of b");
    save(&mut rig, &p);
    let seat = holder(&rig, 0);
    std::fs::write(seat.records().join(format!("{}.json", seat.birth)), b"{}").unwrap();
    let index = std::fs::read(p.index()).unwrap();
    let mut rig = after(&p, rig, |h| match h.is(&b) {
        true => LeftNow::Unsure("its holder does not answer".into()),
        false => LeftNow::Here(h),
    });
    assert_eq!(new_shells(&rig), 0);
    let tabs = rig.list();
    // (Whether what they had goes on is not known, also where the holder answers.)
    assert!(tabs.iter().all(|t| !t.alive && t.held.is_some() && !t.kept));
    assert_eq!(tabs[1].held.as_deref(), Some("its holder does not answer"));
    assert_eq!(shown(&mut rig, &a), b"of a");
    assert!(matches!(
        rig.core.exec(&a, &a, "shell-1", "ls", None),
        ExecOutcome::Exited
    ));
    // Both are open tabs for the next start as well.
    p.disk.flush();
    let saved = p.saved();
    assert!(saved.iter().all(|s| s.alive) && saved.len() == 2);
    assert_eq!(std::fs::read(p.index()).unwrap(), index);
    // The one whose holder answers can be closed, the other cannot.
    assert!(matches!(
        rig.core.act(&b, None, Action::Kill(false)),
        Err(Denied::Shell(_))
    ));
    rig.core.act(&a, None, Action::Kill(false)).unwrap();
    p.disk.flush();
    assert_eq!(seat.heard().last().unwrap(), "release");
    assert_eq!(rig.list().len(), 1);
}

#[test]
fn a_terminal_that_is_gone_gives_way_to_a_new_shell() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"before");
    save(&mut rig, &p);
    let mut rig = after(&p, rig, |_| LeftNow::Gone);
    assert_eq!(new_shells(&rig), 1);
    let text = String::from_utf8(shown(&mut rig, &id)).unwrap();
    assert!(
        text.starts_with("before") && text.contains("restored"),
        "{text}"
    );
}

#[test]
fn no_shell_is_started_while_nobody_can_say_what_was_left() {
    let p = Persisted::new();
    let mut rig = started(&p);
    rig.attach_new();
    save(&mut rig, &p);
    drop(rig);
    let mut rig = p.rig();
    *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
    rig.core
        .execute_startup_restore(Some(store::read_store(&p.store())));
    assert!(rig.list()[0].held.is_some());
    assert!(rig.backend.spawns.lock().unwrap().is_empty());
}

/// BT-010 FR-18.
#[test]
fn a_lock_that_the_record_does_not_know_opens_to_no_key() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"text");
    save(&mut rig, &p);
    let seat = holder(&rig, 0);
    let record = seat.records().join(format!("{}.json", seat.birth));
    let before = std::fs::read(&record).unwrap();
    let acquire = Action::Acquire {
        owner: "line".into(),
        api: true,
    };
    let Ok(Outcome::Key(key, _)) = rig.core.act(&id, None, acquire) else {
        panic!("acquire")
    };
    p.disk.flush();
    // With the record the key goes on being good.
    let mut rig = after(&p, rig, here);
    assert!(matches!(
        rig.core.exec(&id, &id, "shell-1", "ls", Some(&key)),
        ExecOutcome::Sent { .. }
    ));
    p.disk.flush();
    // The store and the holder agree: a record from before does not count…
    std::fs::write(&record, &before).unwrap();
    let mut rig = after(&p, rig, here);
    assert!(matches!(
        rig.core.exec(&id, &id, "shell-1", "ls", Some(&key)),
        ExecOutcome::Sent { .. }
    ));
    p.disk.flush();
    // …but where the holder has none it does.
    std::fs::write(&record, before).unwrap();
    *holder(&rig, 0).lock.lock().unwrap() = None;
    let mut rig = after(&p, rig, here);
    for key in [Some(&*key), None] {
        assert!(matches!(
            rig.core.exec(&id, &id, "shell-1", "ls", key),
            ExecOutcome::Locked
        ));
    }
    let revision = rig.list()[0].lock.as_ref().unwrap().revision.clone();
    let takeover = Action::Takeover {
        owner: "me".into(),
        reason: "mine".into(),
        revision,
    };
    let Ok(Outcome::Key(key, _)) = rig.core.act(&id, None, takeover) else {
        panic!("takeover")
    };
    assert!(matches!(
        rig.core.exec(&id, &id, "shell-1", "ls", Some(&key)),
        ExecOutcome::Sent { .. }
    ));
}

/// The audit of #387, R2: the first attempt has used its name up.
#[test]
fn a_tab_whose_directory_is_gone_gets_its_shell_at_home() {
    let p = Persisted::new();
    store::save_store(
        &p.store(),
        &[stored_record("aaaa1111", "shell-3", b"x\r\n")],
    )
    .unwrap();
    let mut plan = store::read_store(&p.store());
    let gone = p.dir.join("gone");
    plan.plan.sessions[0].cwd = gone.to_str().map(str::to_owned);
    let mut rig = p.rig();
    *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
    rig.backend.bad_cwds.lock().unwrap().push(gone);
    *rig.backend.left.lock().unwrap() = Some(vec![]);
    rig.core.execute_startup_restore(Some(plan));
    assert!(rig.list()[0].alive);
    assert_eq!(rig.backend.births.lock().unwrap().len(), 2);
    // What it is called is the start that went well.
    let who = holder(&rig, 0).birth;
    assert_eq!(rig.core.sessions[0].generation, who);
}

/// R3: the final save of an update is under way. What ends then is the next
/// version's to find (BT-003 FR-86), or this one's, if it goes on.
#[test]
fn a_shell_that_ends_during_the_final_save_is_not_released_with_it() {
    for fails in [false, true] {
        let p = Persisted::new();
        let mut rig = started(&p);
        rig.attach_new();
        rig.attach_new();
        writes(&mut rig, 0, b"unsaved words");
        let mut new = p.index().into_os_string();
        new.push(".tmp");
        let new = PathBuf::from(new);
        if fails {
            p.disk.flush(); // (its file has that name for a moment)
            std::fs::create_dir_all(new.join("taken")).unwrap();
        }
        let release = p.hold_writes();
        let (reply, _step) = oneshot::channel();
        rig.core.update_proceed(None, reply);
        rig.emit(0, PtyEvent::Exited);
        let seat = holder(&rig, 0);
        assert!(seat.heard().is_empty(), "{:?}", seat.heard());
        drop(release);
        p.disk.flush();
        let saved: &[&str] = if fails { &[] } else { &["saved 13 13"] };
        assert_eq!(seat.heard(), saved);
        assert_eq!(rig.list().len(), 2);
        while let Ok(command) = rig.rx.try_recv() {
            rig.core.handle(command);
        }
        p.disk.flush();
        assert_eq!(seat.heard(), saved);
        assert_eq!(rig.list().len(), if fails { 1 } else { 2 });
        if fails {
            // Service goes on, and so does the holder until the next save.
            std::fs::remove_dir_all(&new).unwrap();
            save(&mut rig, &p);
            assert_eq!(seat.heard().last().unwrap(), "release");
        }
    }
}

/// What waits to be written goes to a disk that refuses `many` steps from
/// `step` on. Answers how many there were.
fn refused(rig: &mut Rig, p: &Persisted, step: usize, many: usize) -> usize {
    let target = rig.core.cfg.store.clone().unwrap();
    let release = p.hold_writes();
    rig.core.persist_now();
    let (_, mut waiting) = target.pending.lock().unwrap().take().unwrap();
    drop(release);
    p.disk.flush();
    fault::at(step, fault::Stop::Full(many), || target.write(&mut waiting)).1
}

/// The system forgets what it could not write: what is read is right for a
/// while, and then it is not.
fn forgotten(rig: &Rig, p: &Persisted, id: &str, good: usize) {
    let target = rig.core.cfg.store.as_ref().unwrap();
    let file = split::history_dir(&p.store()).join(format!("open-{id}.log"));
    if target.writer.lock().unwrap().doubts(id) {
        let mut bytes = std::fs::read(&file).unwrap();
        bytes[16 + good..].fill(b'?');
        std::fs::write(&file, &bytes).unwrap();
    }
}

/// Everything there is of the tab `id`, and the bytes that are missing.
fn whole(p: &Persisted, id: &str, end: usize) -> (Vec<u8>, u64) {
    let (mut bytes, mut gap) = (vec![], 0);
    let all = |part: split::Whole| {
        match part {
            split::Whole::Bytes(_, b) => bytes.extend_from_slice(b),
            split::Whole::Gap(n) => gap += n,
        }
        true
    };
    let history = split::history_dir(&p.store());
    split::read_whole(Some(&history), id, (end as u64, b""), all).unwrap();
    (bytes, gap)
}

/// The second audit of #387, N1: the disk refuses a history for a while, and
/// memory lets go of more than the holder is told of.
#[test]
fn a_tab_is_saved_again_after_its_history_could_not_be() {
    let lines = |from: usize| -> Vec<u8> {
        (from..from + 500)
            .flat_map(|n| format!("line {n}\r\n").into_bytes())
            .collect()
    };
    let mut steps = 12;
    for step in 0.. {
        if step >= steps {
            break;
        }
        for ends in [false, true] {
            let p = Persisted::new();
            let mut rig = started(&p);
            rig.core.cfg.scrollback_cap = 1_000;
            let id = rig.attach_new().session();
            rig.attach_new();
            let mut all = lines(0);
            writes(&mut rig, 0, &all);
            writes(&mut rig, 1, b"other");
            save(&mut rig, &p);
            for more in 1..4 {
                let new = lines(more * 500);
                all.extend(&new);
                writes(&mut rig, 0, &new);
                // (Of a tab that ends, only the last one: half of it is there.)
                match (ends, more) {
                    (true, 1 | 2) => save(&mut rig, &p),
                    (true, _) => drop(refused(&mut rig, &p, step, 1)),
                    _ => steps = steps.max(refused(&mut rig, &p, step, 1 + more)),
                }
            }
            let new = lines(2_000);
            all.extend(&new);
            writes(&mut rig, 0, &new);
            let (seat, total) = (holder(&rig, 0), all.len());
            // (All that is certain is what the holder was told.)
            let told = seat.heard().last().unwrap().clone();
            let good = told.rsplit(' ').next().unwrap().parse().unwrap();
            forgotten(&rig, &p, &id, good);
            if ends {
                rig.emit(0, PtyEvent::Exited);
                if refused(&mut rig, &p, step, 1) > step && !seat.released() {
                    forgotten(&rig, &p, &id, good);
                }
                save(&mut rig, &p);
                assert!(seat.released(), "{step}");
                let past = store::read_store(&p.store()).plan.past;
                let past = past.iter().find(|r| r.id == id).unwrap();
                let read = String::from_utf8(past.history().unwrap().to_vec()).unwrap();
                assert!(read.contains("line 2499") && !read.contains('?'), "{step}");
                let history = split::history_dir(&p.store());
                for file in std::fs::read_dir(history).unwrap().flatten() {
                    let bytes = std::fs::read(file.path()).unwrap();
                    let log = file.path().extension().is_some_and(|x| x == "log");
                    assert!(!log || !bytes[16..].contains(&b'?'), "{step}");
                }
                continue;
            }
            save(&mut rig, &p);
            save(&mut rig, &p);
            assert_eq!(
                seat.heard().last().unwrap(),
                &format!("saved {total} {total}"),
                "{step}"
            );
            assert!(whole(&p, &id, total) == (all, 0), "{step}");
            assert!(!p.audit_lines().iter().any(|l| l.contains("history:")));
        }
    }
    assert!(steps > 12, "{steps}");
}

/// N1: what is in nobody's memory any more is a hole, and the tab goes on.
#[test]
fn a_hole_that_nobody_can_fill_is_said_and_does_not_end_the_saving() {
    for step in 0..40 {
        a_hole(step);
    }
}
fn a_hole(step: usize) {
    let p = Persisted::new();
    let mut rig = started(&p);
    rig.core.cfg.scrollback_cap = 100_000;
    let mut client = rig.attach_new();
    let id = client.session();
    writes(&mut rig, 0, b"first ");
    save(&mut rig, &p);
    let target = rig.core.cfg.store.clone().unwrap();
    writes(&mut rig, 0, &[b'x'; 300_000]);
    rig.core.session_mut(&id).unwrap().scrollback.take_unsaved();
    rig.core.session_mut(&id).unwrap().saved_to = None;
    target.lost.lock().unwrap().push((id.clone(), 200_000));
    client.drain();
    save(&mut rig, &p);
    let said = client.drain();
    assert!(
        matches!(&said[..], [Outbound::Text(t)] if t.contains("history_lost")),
        "{said:?}"
    );
    let seat = holder(&rig, 0);
    assert_eq!(seat.heard(), ["saved 6 6"]);
    // (Whatever goes wrong with the save that accepts it.)
    refused(&mut rig, &p, step, 1);
    save(&mut rig, &p);
    assert_eq!(seat.heard().last().unwrap(), "saved 300006 300006");
    writes(&mut rig, 0, b" last");
    save(&mut rig, &p);
    assert_eq!(seat.heard().last().unwrap(), "saved 300011 300011");
    let (bytes, gap) = whole(&p, &id, 300_011);
    assert_eq!(bytes.len() as u64 + gap, 300_011);
    assert!(gap > 0 && bytes.starts_with(b"first ") && bytes.ends_with(b"xx last"));
    let found = restored(&p, &seat);
    assert_eq!((found.out, found.history_end), (300_011, 300_011));
}

/// N1: a tab whose history is not written keeps its own holder, and no other.
#[test]
fn a_history_that_was_left_out_holds_back_only_its_own_tab() {
    let p = Persisted::new();
    let mut rig = started(&p);
    rig.attach_new();
    rig.attach_new();
    writes(&mut rig, 0, b"first ");
    writes(&mut rig, 1, b"other ");
    save(&mut rig, &p);
    let target = rig.core.cfg.store.clone().unwrap();
    let (gone, stays) = (holder(&rig, 0), holder(&rig, 1));
    let release = p.hold_writes();
    writes(&mut rig, 0, b"last");
    writes(&mut rig, 1, b"more");
    rig.emit(0, PtyEvent::Exited);
    // The save that was asked for is written by hand, with something of the
    // other tab missing, and a PTY that was before in it.
    let (_, mut waiting) = target.pending.lock().unwrap().take().unwrap();
    waiting.open[0].from += 100;
    waiting.over.push(split::Link(stays.clone()));
    drop(release);
    p.disk.flush();
    target.write(&mut waiting);
    assert_eq!(gone.heard().last().unwrap(), "release");
    assert_eq!(stays.heard(), ["saved 6 6"]);
    save(&mut rig, &p);
    assert_eq!(stays.heard().last().unwrap(), "release");
}

/// R3: a snapshot that is older than the release names a PTY that is gone.
#[test]
fn no_record_is_written_for_a_pty_that_was_released() {
    let p = Persisted::new();
    let mut rig = started(&p);
    rig.attach_new();
    writes(&mut rig, 0, b"words");
    let mut old = rig.core.snapshot();
    let seat = holder(&rig, 0);
    p.disk.flush();
    let _ = std::fs::remove_dir_all(seat.records());
    seat.release();
    let target = rig.core.cfg.store.clone().unwrap();
    target.write(&mut old);
    assert_eq!(seat.heard(), ["release"]);
    let records = std::fs::read_dir(seat.records()).map_or(0, |d| d.count());
    assert_eq!(records, 0);
}

/// R4: BT-003 FR-35 and FR-88.
#[test]
fn without_saving_no_output_goes_to_files_either() {
    let p = Persisted::new();
    // Its name is too long to get the ending of what was moved away.
    let path = p.dir.join("s".repeat(240));
    std::fs::write(&path, b"not a store").unwrap();
    let mut rig = p.rig();
    *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
    let reading = store::read_store(&path);
    assert!(reading.needs_quarantine);
    rig.core.execute_startup_restore(Some(reading));
    assert_eq!(
        rig.core.saves_blocked,
        *rig.backend.saving_paused.lock().unwrap()
    );
    assert!(rig.core.saves_blocked);
}

/// R3 and R5: the coordinator waits for nobody, and the next shell for the
/// end of the one before, which comes after the save.
#[test]
fn a_restarted_shell_comes_when_the_one_before_is_gone() {
    let p = Persisted::new();
    let mut rig = restart_tests::setup(&p, true);
    *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"of the first");
    save(&mut rig, &p);
    let run = |rig: &mut Rig| {
        let answer = restart_tests::restart(rig, &id, None, "saved");
        p.disk.flush();
        while let Ok(command) = rig.rx.try_recv() {
            rig.core.handle(command);
        }
        answer
    };
    // It does not go in time: the tab waits, and says so.
    let mut answer = run(&mut rig);
    let hold = p.hold_writes();
    rig.emit(0, PtyEvent::Exited);
    let first = holder(&rig, 0);
    assert!(!first.released());
    drop(hold);
    p.disk.flush();
    assert_eq!(first.heard(), ["saved 12 12", "saved 12 12", "release"]);
    assert_eq!(rig.backend.births.lock().unwrap().len(), 1);
    assert!(rig.list()[0].restarting && answer.try_recv().is_err());
    first.answers(&mut rig, false);
    let refused = answer.try_recv().unwrap();
    assert!(matches!(refused, Err(crate::profiles::Error::Unavailable)));
    let tab = &rig.list()[0];
    assert!(!tab.alive && !tab.restarting && tab.binding.profile_pending);
    assert_eq!(rig.backend.births.lock().unwrap().len(), 1);
    // It has gone after all, and a person starts the tab.
    first.goes(&mut rig);
    let start = serde_json::json!({"session": id, "profile_id": null});
    rig.core.manage("/profiles/start", start, None).unwrap();
    assert!(rig.list()[0].alive);
    // The ordinary way.
    let mut answer = run(&mut rig);
    rig.emit(1, PtyEvent::Exited);
    assert_eq!(rig.backend.births.lock().unwrap().len(), 2);
    holder(&rig, 1).goes(&mut rig);
    assert!(answer.try_recv().unwrap().is_ok());
    assert!(rig.list()[0].alive);
    let births = rig.backend.births.lock().unwrap().clone();
    assert_eq!(
        (births.len(), rig.core.sessions[0].generation),
        (3, births[2])
    );
}

/// BT-005 FR-21: every program's end is asked for before the final save, and
/// before any shell is told anything; what became of the save comes before the
/// wait. Its failure is not hidden.
#[test]
fn the_end_of_the_server_says_what_became_of_the_final_save() {
    let end = |kept: bool, store: bool, broken: bool| {
        let p = Persisted::new();
        let mut rig = if store { p.started() } else { rig() };
        *rig.backend.kept_in.lock().unwrap() = kept.then(|| p.dir.clone());
        let mut page = rig.attach_new();
        p.disk.flush();
        if kept {
            writes(&mut rig, 0, b"last words");
        }
        if broken {
            // The place of the index's new file is taken.
            let new = p.index().with_extension("json.tmp");
            std::fs::create_dir_all(new.join("taken")).unwrap();
        }
        let before = rig.backend.spawns.lock().unwrap()[0].ops.lock().unwrap().len();
        let (reply, _done) = oneshot::channel();
        rig.core.handle(Command::Shutdown { ends: Vec::new(), reply });
        let ending = rig.backend.ending.lock().unwrap().clone();
        assert_eq!(ending[0], format!("quit after {before}"));
        // A page that knows the tab as a kept one goes back to it all the same
        // when the next server has started it again.
        let said = page.drain();
        assert_eq!(said.contains(&Outbound::Text(RENEWED_MSG.into())), kept, "{said:?}");
        assert_eq!(said.last(), Some(&Outbound::Close));
        if store {
            // What went wrong is on record.
            let noted = p.audit_lines().iter().any(|l| l.contains("a note"));
            assert_eq!(noted, kept);
        }
        ending[1..].to_vec()
    };
    assert_eq!(end(true, true, false), ["Done", "settle"]);
    assert_eq!(end(true, true, true), ["Failed", "settle"]);
    assert_eq!(end(true, false, false), ["NotKept", "settle"]);
    // A server whose shells are its own has nobody to tell.
    assert_eq!(end(false, true, false), ["settle"]);
}

/// The end of an update keeps the terminals: nothing is asked of them.
#[test]
fn a_handover_asks_for_the_end_of_nothing() {
    let p = Persisted::new();
    let mut rig = p.started();
    *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
    let mut page = rig.attach_new();
    let ticket = rig.core.ticket();
    let _answer = proceed(&mut rig, &ticket);
    deliver_final_save(&mut rig, &p);
    assert!(rig.core.guard.state() == GuardState::Saved);
    rig.backend.leave().unwrap();
    let (reply, _done) = oneshot::channel();
    rig.core.handle(Command::Shutdown { ends: Vec::new(), reply });
    // (The next version has the same shell.)
    assert!(!page.drain().contains(&Outbound::Text(RENEWED_MSG.into())));
    assert!(!rig.backend.ending.lock().unwrap().iter().any(|t| t.starts_with("quit")));
}

/// The third audit of #381: the place can be inside a string that is longer
/// than 1 MiB. Its end is none for this host either.
#[test]
fn a_host_that_goes_on_inside_a_long_string_takes_its_end_for_no_bell() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"$ ");
    let string = [b"\x1b]52;c;".as_slice(), &vec![b'A'; 1_500_000]].concat();
    writes(&mut rig, 0, &string);
    save(&mut rig, &p);
    let end = restored(&p, &holder(&rig, 0)).out;
    assert!((1_000_000..string.len() as u64 + 3).contains(&end), "{end}");
    let mut rig = after(&p, rig, here);
    writes(&mut rig, 0, b"\x07done");
    assert!(!rig.list()[0].bell);
    assert!(shown(&mut rig, &id).ends_with(b"AAAA\x07done"));
    writes(&mut rig, 0, b"\x07");
    assert!(rig.list()[0].bell);
}

/// BT-010 FR-18: the lock beside the PTY is newer than the store.
#[test]
fn a_lock_that_only_the_holder_knows_opens_to_no_key() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"text");
    save(&mut rig, &p);
    let locked = |rig: &mut Rig, key: Option<&str>| {
        let sent = rig.core.exec(&id, &id, "shell-1", "ls", key);
        matches!(sent, ExecOutcome::Locked)
    };
    let mut rig = after(&p, rig, here);
    assert!(!locked(&mut rig, None));
    // The server went before the store had it: with the tab in the store…
    let (lock, key) = Lock::issue("line".into());
    let seat = holder(&rig, 0);
    seat.locked(Some(lock.clone()));
    let mut rig = after(&p, rig, here);
    assert!(locked(&mut rig, None) && locked(&mut rig, Some(&key)));
    let now = seat.lock().unwrap().unwrap().unwrap();
    assert!(!now.agrees(&lock), "it is the new one from here on");
    // …and before it had ever been saved.
    let release = p.hold_writes();
    let new = rig.attach_new().session();
    let seat = holder(&rig, 1);
    seat.locked(Some(lock));
    *rig.core.cfg.store.as_ref().unwrap().pending.lock().unwrap() = None;
    drop(release);
    let rig = after(&p, rig, here);
    let tab = rig.core.sessions.iter().find(|s| s.id == new).unwrap();
    assert!(tab.alive && !tab.lock.as_ref().unwrap().accepts(Some(&key)));
}

/// The second audit of #387, N2: the tab is open by the time it is known that
/// its shell does not come.
#[test]
fn a_tab_whose_shell_does_not_come_after_all_stays_and_can_be_started() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let mut client = rig.attach_new();
    let id = client.session();
    client.drain();
    rig.emit(0, PtyEvent::NotStarted("no \x1b[31mroom".into()));
    let said = client.drain();
    let said = said.iter().find_map(|o| match o {
        Outbound::Binary(b) => Some(String::from_utf8(b.clone()).unwrap()),
        _ => None,
    });
    assert!(
        said.as_ref()
            .unwrap()
            .contains("not be started: no  [31mroom"),
        "{said:?}"
    );
    // (Also for the API, which gives the text of the tab.)
    let text = rig.core.sessions[0].transcript.text_since(0.0);
    assert!(text.contains("not be started: no"), "{text}");
    let tab = &rig.list()[0];
    assert!(!tab.alive && tab.binding.profile_pending);
    p.disk.flush();
    assert_eq!(holder(&rig, 0).heard(), ["release"]);
    holder(&rig, 0).goes(&mut rig);
    // (The event of a start that is over says nothing about the next one.)
    let start = serde_json::json!({"session": id, "profile_id": null});
    rig.core.manage("/profiles/start", start, None).unwrap();
    rig.emit(0, PtyEvent::NotStarted("late".into()));
    assert!(rig.list()[0].alive);
}

/// BT-005 FR-19: for how long there was no bt, and what ran on. Not after a
/// handover, which takes a moment and is told of otherwise.
#[test]
fn the_time_without_a_bt_is_told_once() {
    let ago = |secs| std::time::SystemTime::now() - Duration::from_secs(secs);
    let away = |secs, let_go, over| {
        Some(crate::pty::Away {
            since: ago(secs),
            let_go,
            over,
        })
    };
    for (first, second, told) in [
        (away(600, false, false), away(599, false, true), true),
        (away(3, false, false), None, true),
        (away(3, true, false), away(2, true, false), false),
        (away(90, true, false), None, true),
        (None, None, false),
    ] {
        let p = Persisted::new();
        let mut rig = started(&p);
        let ids = [rig.attach_new().session(), rig.attach_new().session()];
        writes(&mut rig, 0, b"a");
        writes(&mut rig, 1, b"b");
        save(&mut rig, &p);
        *holder(&rig, 0).away.lock().unwrap() = first;
        *holder(&rig, 1).away.lock().unwrap() = second;
        let mut rig = after(&p, rig, here);
        let lines = p.audit_lines();
        let lines: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("was not there"))
            .collect();
        assert_eq!(lines.len(), usize::from(told), "{lines:?}");
        let mut client = opens(&mut rig, &ids[0]);
        let shown = client.drain();
        let hello = shown.iter().find_map(|o| match o {
            Outbound::Text(t) if t.contains(r#""type":"session""#) => serde_json::from_str::<Json>(t).ok(),
            _ => None,
        });
        let absence = &hello.unwrap()["absence"];
        assert_eq!(!absence.is_null(), told, "{absence}");
        if first.is_some_and(|a| a.since < ago(500)) {
            let at = |id: &str| lines[0].find(id).unwrap();
            let ended = lines[0].find("ended meanwhile").unwrap();
            assert!(at(&ids[0]) < ended && ended < at(&ids[1]), "{lines:?}");
            assert_eq!(absence["kept"].as_array().unwrap().len(), 1);
            assert_eq!(absence["ended"].as_array().unwrap().len(), 1);
            let lasted = absence["to"].as_i64().unwrap() - absence["from"].as_i64().unwrap();
            assert!((600_000..630_000).contains(&lasted), "{lasted}");
        }
    }
}

/// The audit of #410: a tab whose holder was lost too has a new shell, so what
/// ran in it has ended. The notice is no news for ever.
#[test]
fn a_tab_that_lost_its_holder_is_told_as_ended() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let ids = [rig.attach_new().session(), rig.attach_new().session()];
    writes(&mut rig, 0, b"a");
    writes(&mut rig, 1, b"b");
    save(&mut rig, &p);
    *holder(&rig, 0).away.lock().unwrap() = Some(crate::pty::Away {
        since: std::time::SystemTime::now(),
        let_go: false,
        over: false,
    });
    let lost = holder(&rig, 1);
    let mut rig = after(&p, rig, |seat| match Arc::ptr_eq(&seat, &lost) {
        true => LeftNow::Gone,
        false => here(seat),
    });
    let told = |rig: &mut Rig| {
        let mut client = opens(rig, &ids[0]);
        let shown = client.drain();
        let hello = shown.iter().find_map(|o| match o {
            Outbound::Text(t) if t.contains(r#""type":"session""#) => serde_json::from_str::<Json>(t).ok(),
            _ => None,
        });
        hello.unwrap()["absence"].clone()
    };
    let absence = told(&mut rig);
    assert_eq!(absence["kept"].as_array().unwrap().len(), 1, "{absence}");
    assert_eq!(absence["ended"].as_array().unwrap().len(), 1, "{absence}");
    let lines = p.audit_lines();
    let line = lines.iter().find(|l| l.contains("was not there")).unwrap();
    assert!(line.contains(&format!("({}); ended meanwhile: ", ids[0])), "{line}");
    assert!(line.contains(&format!("({})", ids[1])), "{line}");
    rig.core.absence.as_mut().unwrap().to -= 24 * 60 * 60 * 1000;
    assert!(told(&mut rig).is_null());
}

/// The audit of #408, A: the tab is open by the time it is known that nothing
/// can keep its terminal. It gets its shell all the same.
#[test]
fn a_tab_that_nothing_can_keep_gets_its_shell_without() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let mut client = rig.attach_new();
    let id = client.session();
    rig.core.handle(Command::Resize {
        session: id.clone(),
        cols: 101,
        rows: 33,
    });
    client.drain();
    *rig.backend.kept_in.lock().unwrap() = None;
    rig.emit(0, PtyEvent::NotKept("no room".into()));
    assert_eq!(rig.backend.spawns.lock().unwrap().len(), 2);
    let tab = &rig.core.sessions[0];
    assert!(tab.alive && tab.kept.is_none() && tab.id == id);
    assert_eq!(tab.size, (101, 33));
    rig.output(1, b"here");
    let heard = client.drain();
    let shown = format!("{heard:?}");
    assert!(!shown.contains("could not"), "{shown}");
    // The page knew it by the shell that never started, as one that goes on
    // without the server.
    let renewed = Outbound::Text(RENEWED_MSG.into());
    assert_eq!(heard.iter().filter(|m| **m == renewed).count(), 1, "{shown}");
    assert!(!heard.contains(&Outbound::Close), "{shown}");
    assert!(rig.core.sessions[0]
        .transcript
        .text_since(0.0)
        .contains("here"));
    p.disk.flush();
    assert_eq!(holder(&rig, 0).heard(), ["release"]);
}

/// The quit is under way when it is known that no shell comes: the tab is an
/// open one all the same, and has its shell at the next start.
#[test]
fn a_tab_whose_shell_did_not_come_before_the_quit_stays_a_tab() {
    for event in [PtyEvent::NotKept("no room".into()), PtyEvent::NotStarted("it was to end".into())] {
        let p = Persisted::new();
        let mut rig = started(&p);
        rig.attach_new();
        rig.core.sessions[0].user_name = Some("build".into());
        *rig.backend.kept_in.lock().unwrap() = None;
        rig.core.ends.store(true, Ordering::Release);
        rig.emit(0, event);
        assert_eq!(rig.backend.spawns.lock().unwrap().len(), 1);
        rig.core.shutdown();
        p.disk.flush();
        let rig = p.started();
        let tabs: Vec<_> = rig.core.sessions.iter().map(|s| (s.user_name.clone(), s.alive)).collect();
        assert_eq!(tabs, [(Some("build".into()), true)]);
        assert!(!rig.core.sessions[0].transcript.text_since(0.0).contains("could not be started"));
    }
}

/// Its shell has only just started then, however long the tab has waited: a
/// page answers what it asks at its start (BT-009 FR-53).
#[test]
fn a_shell_that_came_late_is_one_that_is_starting() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    rig.core.sessions[0].shell_started = Instant::now().checked_sub(SHELL_STARTING);
    *rig.backend.kept_in.lock().unwrap() = None;
    rig.emit(0, PtyEvent::NotKept("it did not answer".into()));
    rig.output(1, b"\x1b[c$ ");
    let hello = text_json(&rig.attach_to(&id).drain()[0]);
    assert_eq!((&hello["escapes"], &hello["starting"]), (&1.into(), &true.into()));
}

/// The second audit of #408: what is typed while the holder does not answer
/// is typed into the shell that takes its place, or the tab says that it
/// was not.
#[test]
fn what_is_typed_before_there_is_a_shell_is_not_lost_unsaid() {
    let much = vec![b'x'; EARLY_INPUT];
    // Typed before, where the directory is gone by then, and what is passed on.
    let cases = [
        (&b"one"[..], false, Some(&b"onetwo\r"[..])),
        (&b"one"[..], true, None),
        (&much[..], false, None),
    ];
    for (first, gone, passed) in cases {
        let p = Persisted::new();
        let mut rig = started(&p);
        let mut client = rig.attach_new();
        let id = client.session();
        holder(&rig, 0).starting.store(true, Ordering::Relaxed);
        rig.core.input(&id, first.to_vec(), true);
        let name = rig.core.sessions[0].name.clone();
        rig.core.exec(&id, &id, &name, "two", None);
        client.drain();
        *rig.backend.kept_in.lock().unwrap() = None;
        if gone {
            let cwd = PathBuf::from(&rig.core.sessions[0].cwd);
            rig.core.sessions[0].cwd = cwd.join("gone").display().to_string();
            let gone = cwd.join("gone");
            rig.backend.bad_cwds.lock().unwrap().push(gone);
        }
        rig.emit(0, PtyEvent::NotKept("it did not answer".into()));
        let typed = passed.map(|p| PtyOp::Write(p.to_vec()));
        let size = PtyOp::Resize(INITIAL_COLS, INITIAL_ROWS);
        let ops: Vec<_> = [Some(size), typed].into_iter().flatten().collect();
        assert_eq!(rig.ops(1, ops.len()), ops);
        // From here on it is typed once.
        rig.core.input(&id, b"on".to_vec(), true);
        assert_eq!(rig.ops(1, ops.len() + 1)[ops.len()], PtyOp::Write(b"on".to_vec()));
        let shown = format!("{:?}", client.drain());
        let text = rig.core.sessions[0].transcript.text_since(0.0);
        assert_eq!(text.contains("was not passed on"), passed.is_none(), "{shown}");
    }
}

/// Nor where a person starts another shell first. What a shell that did start
/// was given is not said to be lost.
#[test]
fn what_never_came_to_a_shell_that_is_replaced_is_said_to_be_lost() {
    for (typed, starts) in [(true, false), (false, false), (true, true)] {
        let p = Persisted::new();
        let mut rig = restart_tests::setup(&p, true);
        *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
        let id = rig.attach_new().session();
        holder(&rig, 0).starting.store(true, Ordering::Relaxed);
        if typed {
            rig.core.input(&id, b"make\r".to_vec(), true);
        }
        let mut answer = restart_tests::restart(&mut rig, &id, None, "saved");
        p.disk.flush();
        while let Ok(command) = rig.rx.try_recv() {
            rig.core.handle(command);
        }
        if starts {
            holder(&rig, 0).starting.store(false, Ordering::Relaxed);
            rig.emit(0, PtyEvent::Exited);
        } else {
            rig.emit(0, PtyEvent::NotStarted("it did not answer".into()));
        }
        p.disk.flush();
        holder(&rig, 0).goes(&mut rig);
        assert!(answer.try_recv().unwrap().is_ok());
        assert!(rig.list()[0].alive);
        assert_eq!(rig.backend.births.lock().unwrap().len(), 2);
        let text = rig.core.sessions[0].transcript.text_since(0.0);
        let lost = usize::from(typed && !starts);
        assert_eq!(text.matches("was not passed on").count(), lost, "{text}");
    }
}

/// Once it has started, nothing of what is typed is held any more.
#[test]
fn what_a_started_shell_was_given_is_not_held() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    rig.core.input(&id, b"secret\r".to_vec(), true);
    assert_eq!(rig.core.sessions[0].early.as_deref(), Some(&b""[..]));
    // Nor what came before, as soon as the shell says something.
    holder(&rig, 0).starting.store(true, Ordering::Relaxed);
    rig.core.input(&id, b"secret\r".to_vec(), true);
    assert_eq!(rig.core.sessions[0].early.as_deref(), Some(&b"secret\r"[..]));
    holder(&rig, 0).starting.store(false, Ordering::Relaxed);
    writes(&mut rig, 0, b"$ ");
    assert_eq!(rig.core.sessions[0].early.as_deref(), Some(&b""[..]));
}

/// The holder says neither that the shell has ended nor that it goes.
#[test]
fn a_restart_does_not_wait_for_a_holder_that_is_silent() {
    let p = Persisted::new();
    let mut rig = restart_tests::setup(&p, true);
    *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
    let id = rig.attach_new().session();
    let generation = rig.core.sessions[0].generation;
    let mut answer = restart_tests::restart(&mut rig, &id, None, "saved");
    p.disk.flush();
    while let Ok(command) = rig.rx.try_recv() {
        rig.core.handle(command);
    }
    let other = Command::RestartOverdue {
        generation: uuid::Uuid::new_v4(),
    };
    rig.core.handle(other);
    assert!(rig.core.restart.as_ref().unwrap().stopping(generation));
    rig.core.handle(Command::RestartOverdue { generation });
    p.disk.flush();
    let seat = holder(&rig, 0);
    assert!(seat.released());
    seat.answers(&mut rig, false);
    let refused = answer.try_recv().unwrap();
    assert!(matches!(refused, Err(crate::profiles::Error::Unavailable)));
    assert!(rig.core.restart.is_none());
    let tab = &rig.list()[0];
    assert!(!tab.alive && !tab.restarting && tab.binding.profile_pending);
    // Its end comes after all: nothing more happens to the tab.
    rig.emit(0, PtyEvent::Exited);
    assert_eq!(rig.list().len(), 1);
}

/// `start`, while no history can be read by it; and where that of `id` is.
fn unread(p: &Persisted, id: &str, start: impl FnOnce() -> Rig) -> (Rig, PathBuf) {
    fault::unreadable(usize::MAX);
    let rig = start();
    fault::unreadable(0);
    let file = split::history_dir(&p.store()).join(format!("open-{id}.log"));
    (rig, file)
}
/// The tab `id` has to wait, and its history could not be read just when the
/// server started.
fn started_without_its_history(p: &Persisted, rig: Rig, id: &str) -> (Rig, PathBuf) {
    let (mut rig, file) = unread(p, id, || after(p, rig, here));
    assert!(rig.list()[0].held.is_some());
    // (Without the lock it gets, as nothing says whether it had one.)
    rig.core.sessions[0].lock = None;
    (rig, file)
}
fn lines(what: &str, many: usize) -> Vec<u8> {
    let lines = (0..many).map(|n| format!("{what} {n:06}\r\n"));
    lines.collect::<String>().into_bytes()
}
fn holds(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|there| there == part)
}

/// Nothing that comes later is written over it: here, when it is closed.
#[test]
fn a_history_that_was_not_read_at_the_start_is_whole_when_its_tab_is_closed() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    let before = lines("line", 5_000);
    writes(&mut rig, 0, &before);
    save(&mut rig, &p);
    let (mut rig, file) = started_without_its_history(&p, rig, &id);
    save(&mut rig, &p);
    assert_eq!(restored(&p, &holder(&rig, 0)).behind, 0);
    rig.core.act(&id, None, Action::Close(Close::Ui { unless_running: false })).unwrap();
    save(&mut rig, &p);
    let there = std::fs::read_dir(file.parent().unwrap()).unwrap();
    let mut there = there.map(|f| std::fs::read(f.unwrap().path()).unwrap());
    assert!(there.any(|bytes| holds(&bytes, &before)));
}

/// And here, when it gets a new shell, which puts out more than the file has
/// before the first save.
#[test]
fn what_a_new_shell_puts_out_goes_behind_a_history_that_was_not_read() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    let before = lines("line", 5_000);
    writes(&mut rig, 0, &before);
    save(&mut rig, &p);
    let (mut rig, file) = started_without_its_history(&p, rig, &id);
    let start = serde_json::json!({"session": id, "profile_id": null});
    rig.core.cfg.home = p.dir.clone();
    // (A restart of it was interrupted: a person starts the tab.)
    rig.core.sessions[0].binding.profile_pending = true;
    *holder(&rig, 0).gone.lock().unwrap() = true;
    rig.core.manage("/profiles/start", start, None).unwrap();
    assert!(rig.list()[0].alive);
    let more = lines("new", 10_000);
    writes(&mut rig, 1, &more);
    save(&mut rig, &p);
    let bytes = std::fs::read(&file).unwrap();
    assert!(holds(&bytes, &before) && holds(&bytes, &more));
}

/// And here, when it is an ordinary tab, which gets its new shell at once.
#[test]
fn an_ordinary_history_that_was_not_read_is_not_written_over() {
    let p = Persisted::new();
    let mut rig = p.started();
    let id = rig.attach_new().session();
    let before = lines("line", 5_000);
    rig.emit(0, PtyEvent::Output(before.clone()));
    save(&mut rig, &p);
    drop(rig);
    let (mut rig, file) = unread(&p, &id, || p.started());
    let more = lines("new", 10_000);
    rig.emit(0, PtyEvent::Output(more.clone()));
    save(&mut rig, &p);
    let bytes = std::fs::read(&file).unwrap();
    assert!(holds(&bytes, &before) && holds(&bytes, &more));
}

/// The host before had also died between a history and the index: the file is
/// longer than the index says.
#[test]
fn an_unread_history_that_the_index_does_not_know_whole_is_gone_on_with() {
    for kept in [false, true] {
        let p = Persisted::new();
        let mut rig = if kept { started(&p) } else { p.started() };
        let id = rig.attach_new().session();
        let puts_out = |rig: &mut Rig, n, bytes: &[u8]| match kept {
            true => writes(rig, n, bytes),
            false => rig.emit(n, PtyEvent::Output(bytes.to_vec())),
        };
        let (before, behind) = (lines("line", 5_000), lines("behind", 1_000));
        puts_out(&mut rig, 0, &before);
        save(&mut rig, &p);
        let index = std::fs::read(p.index()).unwrap();
        puts_out(&mut rig, 0, &behind);
        save(&mut rig, &p);
        let (mut rig, file) = match kept {
            false => {
                drop(rig);
                std::fs::write(p.index(), index).unwrap();
                unread(&p, &id, || p.started())
            }
            true => {
                p.disk.flush();
                std::fs::write(p.index(), index).unwrap();
                let (mut rig, file) = started_without_its_history(&p, rig, &id);
                rig.core.cfg.home = p.dir.clone();
                rig.core.sessions[0].binding.profile_pending = true;
                *holder(&rig, 0).gone.lock().unwrap() = true;
                let start = serde_json::json!({"session": id, "profile_id": null});
                rig.core.manage("/profiles/start", start, None).unwrap();
                (rig, file)
            }
        };
        let more = lines("new", 10_000);
        let n = usize::from(kept);
        puts_out(&mut rig, n, &more);
        save(&mut rig, &p);
        let bytes = std::fs::read(&file).unwrap();
        assert!(holds(&bytes, &before) && holds(&bytes, &behind));
        assert!(holds(&bytes, &more), "{kept}");
    }
}

/// The audit of #396, R4: a tab that is held can be closed, which ends its
/// program. A key that is not known to be the newest one does not do that.
#[test]
fn a_held_tab_opens_to_no_key_that_may_be_an_old_one() {
    let damaged = |seat: &Holder| {
        let record = seat.records().join(format!("{}.json", seat.birth));
        std::fs::write(record, b"{}").unwrap();
    };
    // What the store has, and what is beside the PTY.
    for case in ["another", "only the holder", "only the store", "the same"] {
        let p = Persisted::new();
        let mut rig = started(&p);
        let id = rig.attach_new().session();
        writes(&mut rig, 0, b"text");
        let (old, key) = Lock::issue("line".into());
        let seat = holder(&rig, 0);
        if case != "only the holder" {
            rig.core.sessions[0].lock = Some(old.clone());
            seat.locked(Some(old.clone()));
        }
        save(&mut rig, &p);
        match case {
            "another" | "only the holder" => seat.locked(Some(Lock::issue("me".into()).0)),
            "only the store" => seat.locked(None),
            _ => {}
        }
        damaged(&seat);
        let mut rig = after(&p, rig, here);
        assert!(rig.list()[0].held.is_some());
        let mut closed = |key: Option<&str>| rig.core.act(&id, key, Action::Kill(false)).is_ok();
        assert!(!closed(None), "{case}");
        assert_eq!(closed(Some(&key)), case == "the same", "{case}");
        p.disk.flush();
        assert_eq!(seat.released(), case == "the same", "{case}");
    }
}

/// The second audit of #396: whoever takes over a tab on hold has its key,
/// also when it goes on later.
#[test]
fn a_key_given_while_a_tab_is_held_stays_good() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"text");
    rig.core.sessions[0].lock = Some(Lock::issue("line".into()).0);
    rig.core.sessions[0].keep_lock();
    save(&mut rig, &p);
    let seat = holder(&rig, 0);
    let record = seat.records().join(format!("{}.json", seat.birth));
    let good = std::fs::read(&record).unwrap();
    std::fs::write(&record, b"{}").unwrap();
    seat.locked(None);
    let mut rig = after(&p, rig, here);
    let tab = rig.list().remove(0);
    assert!(tab.held.is_some());
    let takeover = Action::Takeover {
        owner: "me".into(),
        reason: "mine".into(),
        revision: tab.lock.unwrap().revision,
    };
    let Ok(Outcome::Key(key, _)) = rig.core.act(&id, None, takeover) else {
        panic!("takeover")
    };
    p.disk.flush();
    std::fs::write(&record, good).unwrap();
    let mut rig = after(&p, rig, here);
    assert!(rig.list()[0].alive);
    let mut locked = |key| {
        let sent = rig.core.exec(&id, &id, "shell-1", "ls", key);
        matches!(sent, ExecOutcome::Locked)
    };
    assert!(locked(None) && !locked(Some(&key)));
}

/// Output that was lost while there was no host is said to the first page.
#[test]
fn what_was_lost_while_no_page_was_there_is_said_later() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.core.create(None, None, None).unwrap().id;
    let seat = holder(&rig, 0);
    let mut small = LIMITS;
    (small.memory, small.disk, small.part) = (64, 128, 16);
    *seat.output.lock().unwrap() = Output::new(seat.birth.into_bytes(), 0, small, Keep::Memory);
    writes(&mut rig, 0, &[b'x'; 1000]);
    let said = |rig: &mut Rig| {
        let sent = opens(rig, &id).drain();
        let lost = |m: &Outbound| matches!(m, Outbound::Text(t) if t.contains("history_lost"));
        sent.iter().filter(|m| lost(m)).count()
    };
    assert_eq!((said(&mut rig), said(&mut rig)), (1, 0));
}

/// BT-005 FR-19: the pages go, and nothing of the tabs does. What their
/// programs say meanwhile is taken and saved; with the next start the same
/// tab goes on, without a marker.
#[test]
fn a_stopped_server_keeps_its_terminals_and_what_they_say() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let mut page = rig.attach_new();
    let id = page.session();
    page.drain();
    writes(&mut rig, 0, b"before ");
    page.drain();
    assert_eq!(rig.core.running(), Some(Running::Tabs(1)));
    let told = rig.ops(0, 0).len();

    assert_eq!(rig.core.stop_serving(), Some(true));
    assert_eq!(page.drain(), [Outbound::Close]);
    writes(&mut rig, 0, b"meanwhile");
    assert_eq!(page.drain(), []);
    save(&mut rig, &p);
    assert_eq!(p.saved()[0].scrollback, b"before meanwhile");
    assert!(holder(&rig, 0).heard().contains(&"saved 16 16".to_owned()), "{:?}", holder(&rig, 0).heard());
    // One that was let in just before.
    let mut late = rig.attach_to(&id);
    assert!(late.attached.is_none());
    assert_eq!(late.drain(), [Outbound::Close]);

    // The config was changed meanwhile. Where it is saved stays.
    let mut cfg = rig.core.cfg.clone();
    cfg.store = None;
    cfg.machine = "another name".into();
    rig.core.serve_again(cfg);
    assert_eq!(rig.core.cfg.machine, "another name");
    assert!(rig.core.cfg.store.is_some());
    assert_eq!(shown(&mut rig, &id), b"before meanwhile");
    assert_eq!(rig.ops(0, 0).len(), told, "the shell was told something");
    assert_eq!(rig.backend.spawns.lock().unwrap().len(), 1);
    assert!(rig.backend.ending.lock().unwrap().is_empty());
}

/// The stop comes while a new tab is being saved: the page knows its tab.
#[test]
fn a_tab_that_is_being_opened_at_the_stop_is_known_to_its_page() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let held = p.hold_writes();
    let (client, mut sent) = client_channel();
    let (reply, mut answer) = oneshot::channel();
    let target = AttachTarget::New { name: None, profile: None, cwd_of: None, group: None };
    rig.core.handle(Command::Attach { target, client, reply });
    assert!(answer.try_recv().is_err());
    assert_eq!(rig.core.stop_serving(), Some(true));
    let id = rig.core.sessions[0].id.clone();
    assert_eq!(answer.try_recv().unwrap().unwrap().session, id);
    let said: Vec<_> = std::iter::from_fn(|| sent.try_recv()).collect();
    assert!(matches!(&said[0], Outbound::Text(hello) if hello.contains(&id)), "{said:?}");
    assert_eq!(said.last(), Some(&Outbound::Close));
    drop(held);
}

/// A shell that ends while nobody is served closes its tab as ever, and a
/// tab that is held may still run: Quit ends that one too.
#[test]
fn the_terminals_that_go_on_are_counted() {
    let p = Persisted::new();
    let mut rig = started(&p);
    rig.attach_new();
    rig.attach_new();
    rig.core.stop_serving();
    assert_eq!(rig.core.running(), Some(Running::Tabs(2)));
    rig.emit(0, PtyEvent::Exited);
    assert_eq!(rig.core.running(), Some(Running::Tabs(1)));
    // Between two shells.
    let left = rig.core.sessions.last_mut().unwrap();
    (left.alive, left.restarting) = (false, true);
    assert_eq!(rig.core.running(), Some(Running::Tabs(1)));
    let left = rig.core.sessions.last_mut().unwrap();
    (left.alive, left.restarting) = (true, false);
    save(&mut rig, &p);
    let rig = after(&p, rig, |_| LeftNow::Unsure("nobody answers".into()));
    assert!(matches!(rig.core.running(), Some(Running::Tabs(1..))), "{:?}", rig.core.running());

    assert_eq!(p.rig().core.running(), None, "they end with the server");
}

/// An update and the stop: whichever comes first goes on.
#[test]
fn the_server_does_not_stop_in_the_middle_of_an_update() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let mut page = rig.attach_new();
    page.drain();
    rig.core.stop_serving();
    let ask = |rig: &mut Rig| {
        let (reply, mut answer) = oneshot::channel();
        rig.core.handle(Command::UpdateProceed { token: None, reply });
        answer.try_recv()
    };
    assert!(matches!(ask(&mut rig), Ok(HandoverStep::AlreadyUnderWay)));
    assert!(rig.core.guard.accepts_work());

    let cfg = rig.core.cfg.clone();
    rig.core.serve_again(cfg);
    let mut page = rig.attach_new();
    page.drain();
    assert!(ask(&mut rig).is_err(), "it is under way");
    assert_eq!(rig.core.stop_serving(), None);
    assert!(!page.drain().contains(&Outbound::Close));
}

/// A request that was let in before the stop and is answered after it.
#[test]
fn nobody_can_ask_a_stopped_server_for_anything() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    rig.core.stop_serving();
    let told = rig.ops(0, 0).len();
    assert!(rig.core.create_session(NewSession::default()).is_err());
    assert!(matches!(rig.core.exec(&id, &id, "shell-1", "exit", None), ExecOutcome::Updating));
    assert!(!rig.core.close(&id));
    rig.core.input(&id, b"exit\r".to_vec(), true);
    assert_eq!(rig.ops(0, 0).len(), told);
    assert_eq!(rig.core.running(), Some(Running::Tabs(1)));
}

/// BT-003 FR-91, AC-79: a new tab, by each of the ways there are.
#[test]
fn a_new_tab_is_answered_when_it_is_in_the_store() {
    let ask = |rig: &mut Rig, way: &str, past: &str| {
        let (client, mut sent) = client_channel();
        let (page, made, again) = (oneshot::channel(), oneshot::channel(), oneshot::channel());
        rig.core.handle(match way {
            "page" => Command::Attach {
                target: AttachTarget::New {
                    name: None,
                    profile: None,
                    cwd_of: None,
                    group: None,
                },
                client,
                reply: page.0,
            },
            "api" => Command::Create {
                name: None,
                subtitle: None,
                profile: None,
                cwd_of: None,
                group: None,
                reply: made.0,
            },
            _ => Command::Act {
                id: past.into(),
                key: None,
                action: Action::Reopen { api: true },
                reply: again.0,
            },
        });
        let (mut page, mut made, mut again) = (page.1, made.1, again.1);
        // The answer, if there is one: the tab, and whether it is saved.
        move || -> Option<(String, bool)> {
            let info = |info: SessionInfo| (info.id, info.saved.is_none());
            if let Ok(done) = made.try_recv() {
                return done.ok().map(info);
            }
            if let Ok(Ok(Outcome::Info(done))) = again.try_recv() {
                return Some(info(done));
            }
            let mut said = vec![];
            while let Some(message) = sent.try_recv() {
                said.push(message);
            }
            let Ok(done) = page.try_recv() else {
                assert!(said.is_empty(), "{said:?}");
                return None;
            };
            let not = |m: &Outbound| matches!(m, Outbound::Text(t) if t.contains("not_saved"));
            Some((done.unwrap().session, !said.iter().any(not)))
        }
    };
    let events = |rig: &mut Rig| {
        while let Ok(command) = rig.rx.try_recv() {
            rig.core.handle(command);
        }
    };
    for way in ["page", "api", "reopen"] {
        for fails in [false, true] {
            let p = Persisted::new();
            let mut rig = started(&p);
            let past = rig.attach_new().session();
            writes(&mut rig, 0, b"before");
            rig.emit(0, PtyEvent::Exited);
            save(&mut rig, &p);
            let saves = rig.core.save_count;
            let mut new = p.index().into_os_string();
            new.push(".tmp");
            let new = PathBuf::from(new);
            if fails {
                std::fs::create_dir_all(new.join("taken")).unwrap();
            }
            let release = p.hold_writes();
            let mut answer = ask(&mut rig, way, &past);
            events(&mut rig);
            assert_eq!(answer(), None, "{way}");
            // The others go on meanwhile.
            assert_eq!(rig.list().len(), 1);
            drop(release);
            p.disk.flush();
            // Killed right here, the tab comes back.
            let stored = store::read_store(&p.store()).plan.sessions.len();
            events(&mut rig);
            let (id, saved) = answer().unwrap();
            assert_eq!((saved, stored), (!fails, usize::from(!fails)), "{way}");
            assert_eq!(rig.core.save_count, saves + 1, "{way}");
            assert_eq!(rig.list()[0].id, id);
            assert!(rig.core.persist_due().is_some() || !fails);
        }
    }
}

/// FR-91: a store that does not answer does not keep the tab from anybody.
#[test]
fn a_new_tab_does_not_wait_for_ever_or_after_its_end() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let new = |rig: &mut Rig| {
        let (client, sent) = client_channel();
        let (reply, answer) = oneshot::channel();
        let target = AttachTarget::New {
            name: None,
            profile: None,
            cwd_of: None,
            group: None,
        };
        rig.core.handle(Command::Attach {
            target,
            client,
            reply,
        });
        (sent, answer)
    };
    let text = |sent: &mut ClientRx| {
        let mut all = String::new();
        while let Some(message) = sent.try_recv() {
            all += &format!("{message:?}\n");
        }
        all
    };
    let held = p.hold_writes();
    let (mut sent, mut answer) = new(&mut rig);
    rig.core.opened_overdue();
    assert!(answer.try_recv().is_err());
    let due = rig.core.opened_due().unwrap();
    assert!(due > Instant::now() && due < Instant::now() + Duration::from_secs(6));
    rig.core.waiting[0].overdue();
    rig.core.opened_overdue();
    assert!(answer.try_recv().unwrap().is_some());
    assert!(text(&mut sent).contains("not_saved"));
    assert_eq!(rig.core.opened_due(), None);
    // Its program ends at once: the page still sees what it said.
    let (mut sent, mut answer) = new(&mut rig);
    writes(&mut rig, 1, b"only this");
    rig.emit(1, PtyEvent::Exited);
    assert!(answer.try_recv().unwrap().is_some());
    let said = text(&mut sent);
    assert!(said.contains("replay_bytes") && said.contains("closed"));
    // bt stops.
    let (mut sent, mut answer) = new(&mut rig);
    drop(held);
    rig.core.shutdown();
    assert!(answer.try_recv().unwrap().is_some());
    assert!(text(&mut sent).contains("replay_bytes"));
    assert_eq!(rig.core.opened_due(), None);
}

/// The audit of #399: "the server goes on trying" is what it does.
#[test]
fn a_new_tab_that_is_not_saved_is_tried_until_it_is() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let mut new = p.index().into_os_string();
    new.push(".tmp");
    let new = PathBuf::from(new);
    std::fs::create_dir_all(new.join("taken")).unwrap();
    let answers: Vec<_> = (0..2)
        .map(|_| {
            let (reply, answer) = oneshot::channel();
            rig.core.handle(Command::Create {
                name: None,
                subtitle: None,
                profile: None,
                cwd_of: None,
                group: None,
                reply,
            });
            answer
        })
        .collect();
    let written = |rig: &mut Rig| {
        p.disk.flush();
        while let Ok(command) = rig.rx.try_recv() {
            rig.core.handle(command);
        }
    };
    written(&mut rig);
    for mut answer in answers {
        assert_eq!(answer.try_recv().unwrap().unwrap().saved, Some(false));
    }
    for _ in 0..3 {
        assert!(rig.core.persist_due().is_some());
        rig.core.persist_timer_fired();
        written(&mut rig);
    }
    std::fs::remove_dir_all(&new).unwrap();
    for _ in 0..2 {
        assert!(rig.core.persist_due().is_some());
        rig.core.persist_timer_fired();
        written(&mut rig);
    }
    assert_eq!(p.saved().len(), 2);
    assert!(rig.core.unsaved.is_empty() && rig.core.persist_due().is_none());
}

/// The second audit of #399, R1: neither a tab that goes nor one that is not
/// saved yet keeps the output of the others from the disk.
#[test]
fn the_next_save_waits_for_no_tab_that_goes_or_is_not_saved() {
    for kept in [false, true] {
        let p = Persisted::new();
        let mut rig = if kept { started(&p) } else { p.started() };
        let id = rig.attach_new().session();
        rig.attach_new();
        let written = |rig: &mut Rig| {
            p.disk.flush();
            while let Ok(command) = rig.rx.try_recv() {
                rig.core.handle(command);
            }
        };
        let soon = |rig: &Rig| {
            let due = rig.core.persist_due().expect("no save to come");
            assert!(due <= Instant::now() + PERSIST_DELAY, "{kept}");
        };
        rig.core.persist_timer_fired();
        written(&mut rig);
        assert!(rig.core.persist_due().is_none());
        assert!(rig.core.close(&id));
        written(&mut rig);
        assert!(
            rig.core.persist_due().is_none(),
            "{kept}: nothing is unsaved"
        );
        rig.core.schedule_persist();
        soon(&rig);
        rig.core.persist_timer_fired();
        written(&mut rig);
        let other = rig.core.sessions[0].id.clone();
        rig.core.opened_saved(&other, false);
        assert!(rig.core.persist_due().unwrap() > Instant::now() + PERSIST_DELAY);
        rig.core.schedule_persist();
        soon(&rig);
    }
}

/// Recommendation 2 there: a disk that hangs does not collect a snapshot for
/// every second.
#[test]
fn a_tab_that_is_not_saved_is_asked_about_once_at_a_time() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    p.disk.flush();
    while let Ok(command) = rig.rx.try_recv() {
        rig.core.handle(command);
    }
    let hold = p.hold_writes();
    rig.core.opened_saved(&id, false);
    for _ in 0..5 {
        rig.core.persist_timer_fired();
    }
    drop(hold);
    p.disk.flush();
    let answers = std::iter::from_fn(|| rig.rx.try_recv().ok());
    let answers: Vec<_> = answers
        .filter(|command| matches!(command, Command::Opened { .. }))
        .collect();
    assert_eq!(answers.len(), 1);
    // The answer lets the next one be asked, if it takes one.
    let Command::Opened { id, .. } = &answers[0] else {
        unreachable!()
    };
    rig.core.handle(Command::Opened {
        id: id.clone(),
        saved: false,
    });
    rig.core.persist_timer_fired();
    p.disk.flush();
    assert!(matches!(
        rig.rx.try_recv(),
        Ok(Command::Opened { saved: true, .. })
    ));
}

/// The audit of #399, R1: a save that waits, then a new tab, then the end of
/// another one. Its last words are not lost to the older save.
#[test]
fn opening_a_tab_puts_no_older_save_over_a_newer_one() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"first ");
    save(&mut rig, &p);
    let hold = p.hold_writes();
    writes(&mut rig, 0, b"second ");
    rig.core.persist_now();
    let (reply, _answer) = oneshot::channel();
    rig.core.handle(Command::Create {
        name: None,
        subtitle: None,
        profile: None,
        cwd_of: None,
        group: None,
        reply,
    });
    writes(&mut rig, 0, b"third");
    rig.emit(0, PtyEvent::Exited);
    drop(hold);
    p.disk.flush();
    let read = store::read_store(&p.store());
    assert!(read.plan.sessions.iter().all(|s| s.id != id));
    let last = read.plan.past[0].history().unwrap();
    assert!(last.starts_with(b"first second third"));
    assert!(holder(&rig, 0).released());
}

/// Without a holder nothing is waited for: as ever.
#[test]
fn a_new_tab_without_a_holder_is_answered_at_once() {
    let p = Persisted::new();
    let mut rig = p.started();
    let _held = p.hold_writes();
    let (reply, mut answer) = oneshot::channel();
    rig.core.handle(Command::Create {
        name: None,
        subtitle: None,
        profile: None,
        cwd_of: None,
        group: None,
        reply,
    });
    assert_eq!(answer.try_recv().unwrap().unwrap().saved, None);
    assert_eq!(rig.core.save_count, 1);
}

/// BT-002 FR-48: before a rollback the kept tabs are taken up and saved. The
/// others stay in the store as they are, for the version that comes next.
#[test]
fn where_no_shell_is_started_the_other_tabs_stay_as_they_were() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let kept = rig.attach_new().session();
    let other = rig.attach_new().session();
    writes(&mut rig, 0, b"one\r\n");
    writes(&mut rig, 1, b"two\r\n");
    save(&mut rig, &p);
    let before = p.saved();
    holder(&rig, 0).output.lock().unwrap().push(b"late");
    let left = |h: Arc<Holder>| if h.is(&kept) { here(h) } else { LeftNow::Gone };
    for _ in 0..2 {
        rig = taken_up(&p, rig, left, false);
        assert_eq!(new_shells(&rig), 0);
        let (reply, mut told) = oneshot::channel();
        rig.core.handle(Command::Save { reply });
        assert_eq!(told.try_recv(), Ok(Save::Done));
    }
    let saved = p.saved();
    let of = |all: &[StoredSession], id: &str| all.iter().find(|s| s.id == id).unwrap().clone();
    assert_eq!(of(&saved, &kept).scrollback, b"one\r\nlate");
    // (Not even a mark of a restore.)
    assert_eq!(of(&saved, &other), of(&before, &other));
    assert!(of(&saved, &other).alive);
    assert!(!p.audit_lines().iter().any(|l| l.contains("could not start a shell")));
    // The next start gives it a shell.
    rig = after(&p, rig, left);
    assert_eq!(new_shells(&rig), 1);
}

/// Goes on with an update as far as the final save. Tabs 0 and 1.
pub(super) fn updating(p: &Persisted, rig: &mut Rig) -> oneshot::Receiver<HandoverStep> {
    let ticket = rig.core.ticket();
    assert!(ticket.needs_confirmation() && ticket.sessions.iter().all(|s| s.kept));
    let said = ticket.confirmation().concat();
    assert!(!said.contains("ended") && said.contains("2 sessions keep running"));
    let (reply, mut answer) = oneshot::channel();
    rig.core
        .handle(Command::UpdateProceed { token: None, reply });
    // (With saving off nothing is waited for.)
    assert!(rig.core.cfg.store.is_none() || answer.try_recv().is_err());
    p.disk.flush();
    rig.pump();
    answer
}

/// BT-004 FR-28, BT-002 FR-47: an update ends nothing that a holder has, and
/// the next version goes on with it.
#[test]
fn an_update_leaves_the_kept_shells_to_the_next_version() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let ids = [rig.attach_new().session(), rig.attach_new().session()];
    writes(&mut rig, 0, b"before");
    let mut answer = updating(&p, &mut rig);
    assert_eq!(answer.try_recv().unwrap(), HandoverStep::Saved);
    assert!(rig.ops(0, 0).is_empty() && rig.ops(1, 0).is_empty());
    // This host has it, but it is not saved any more: the holder keeps it.
    writes(&mut rig, 0, b" between");
    // One ends just now. It is no tab without a shell yet, and no past one.
    writes(&mut rig, 1, b"last words");
    rig.emit(1, PtyEvent::Exited);
    assert!(rig.list().iter().all(|s| s.alive));
    rig.backend.leave().unwrap();
    rig.core.shutdown();
    let seats = [holder(&rig, 0), holder(&rig, 1)];
    for seat in &seats {
        assert!(!seat.released() && !seat.heard().iter().any(|t| t == "end"));
    }
    seats[0].output.lock().unwrap().push(b" after");
    let mut rig = after(&p, rig, here);
    assert_eq!(new_shells(&rig), 0);
    assert_eq!(shown(&mut rig, &ids[0]), b"before between after");
    assert_eq!(shown(&mut rig, &ids[1]), b"last words");
    rig.emit(1, PtyEvent::Exited);
    assert_eq!(rig.list().len(), 1);
    assert_eq!(rig.core.list_past().sessions[0].id, ids[1]);
}

/// The next version does not come: this one goes on as if nothing had been.
#[test]
fn an_update_that_did_not_happen_leaves_the_kept_shells_as_they_were() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let ids = [rig.attach_new().session(), rig.attach_new().session()];
    let _answer = updating(&p, &mut rig);
    rig.backend.leave().unwrap();
    writes(&mut rig, 0, b"meanwhile");
    rig.emit(1, PtyEvent::Exited);
    rig.backend.retake();
    rig.core.update_resume();
    // (Those that were there.)
    assert_eq!(new_shells(&rig), 2);
    let tabs = rig.list();
    assert_eq!((tabs.len(), tabs[0].alive), (1, true));
    assert_eq!(rig.core.list_past().sessions[0].id, ids[1]);
    assert_eq!(shown(&mut rig, &ids[0]), b"meanwhile");
    rig.core.input(&ids[0], b"x".to_vec(), true);
    assert_eq!(rig.ops(0, 1), [PtyOp::Write(b"x".to_vec())]);
    assert!(!holder(&rig, 0).released());
    save(&mut rig, &p);
    assert_eq!(p.saved()[0].scrollback, b"meanwhile");
    p.disk.flush();
    assert!(holder(&rig, 1).released());
}

/// bt is asked to stop before the next version is started: an ordinary stop.
#[test]
fn a_stop_before_the_handover_ends_the_kept_shells() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let (_a, _b) = (rig.attach_new(), rig.attach_new());
    let _answer = updating(&p, &mut rig);
    writes(&mut rig, 0, b"unsaved");
    rig.core.shutdown();
    p.disk.flush();
    assert_eq!(p.saved()[0].scrollback, b"unsaved");
    for n in 0..2 {
        assert_eq!(rig.ops(n, 1), [PtyOp::Kill]);
        assert!(holder(&rig, n).heard().iter().any(|t| t == "end"));
    }
}

/// One that ended on its own meanwhile is no tab at the next start.
#[test]
fn a_stop_before_the_handover_knows_what_ended_meanwhile() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let ids = [rig.attach_new().session(), rig.attach_new().session()];
    let _answer = updating(&p, &mut rig);
    rig.emit(0, PtyEvent::Exited);
    rig.core.shutdown();
    p.disk.flush();
    let open: Vec<_> = p.saved().iter().map(|s| s.id.clone()).collect();
    assert_eq!(open, ids[1..]);
}

/// The same where the only one is not known to run, whether it was typed into
/// or not, and where nothing more is heard of it.
#[test]
fn a_stop_before_the_handover_ends_what_waits_for_its_shell() {
    for (typed, heard) in [(true, false), (false, false), (true, true)] {
        let p = Persisted::new();
        let mut rig = started(&p);
        let id = rig.attach_new().session();
        holder(&rig, 0).starting.store(true, Ordering::Relaxed);
        if typed {
            rig.core.input(&id, b"one".to_vec(), true);
        }
        let (reply, mut answer) = oneshot::channel();
        rig.core
            .handle(Command::UpdateProceed { token: None, reply });
        p.disk.flush();
        rig.pump();
        assert_eq!(answer.try_recv().is_ok(), typed);
        assert!(rig.core.guard.state() == GuardState::Saved);
        if heard {
            rig.emit(0, PtyEvent::NotStarted("it cannot be told".into()));
        }
        let mut page = rig.attach_to(&id);
        page.drain();
        rig.core.shutdown();
        let ending = rig.backend.ending.lock().unwrap().clone();
        assert!(ending[0].starts_with("quit after"), "{ending:?}");
        let said = format!("{:?}", page.drain());
        assert!(!said.contains("updating") && said.contains("resumed"), "{said}");
        p.disk.flush();
        assert_eq!(p.saved().len(), 1);
        assert_eq!(p.saved()[0].id, id);
        if !heard {
            assert!(rig.ops(0, 1 + usize::from(typed)).contains(&PtyOp::Kill));
        }
    }
}

/// A shell that is still being started cannot be handed over.
#[test]
fn an_update_ends_a_kept_shell_that_is_only_starting() {
    let p = Persisted::new();
    let mut rig = started(&p);
    rig.attach_new();
    holder(&rig, 0).starting.store(true, Ordering::Relaxed);
    let ticket = rig.core.ticket();
    assert!(ticket.confirmation()[0].contains("will be ended"));
    let (reply, mut answer) = oneshot::channel();
    rig.core
        .handle(Command::UpdateProceed { token: None, reply });
    p.disk.flush();
    rig.pump();
    assert_eq!(rig.ops(0, 1), [PtyOp::Kill]);
    assert!(answer.try_recv().is_err());
    rig.emit(0, PtyEvent::Exited);
    assert_eq!(answer.try_recv().unwrap(), HandoverStep::Saved);
    // (Nothing was typed into it.)
    assert!(rig.core.handed_tabs()[0].keeps_back(Instant::now()).is_none());
}

/// The audits of #410: what was typed into it is not left behind, and the shell
/// is not ended that may still come and take it. Without an answer the update is
/// not applied, and the shell that comes in its place gets it.
#[test]
fn an_update_does_not_leave_behind_what_was_typed_before_there_was_a_shell() {
    let much = vec![b'x'; EARLY_INPUT + 1];
    let one = &b"one"[..];
    // What was typed, what is heard while the update is under way, whether a new
    // shell can be started, and whether that gets it.
    for (typed, heard, shell, passed) in [
        (one, "not kept", true, true),
        (one, "nothing", true, true),
        (&much[..], "not kept", true, false),
        // It is not certain that nothing was started.
        (one, "not started", true, false),
        // No later update waits for a shell that never comes.
        (one, "not kept", false, false),
        // It has it.
        (one, "started", true, false),
    ] {
        let p = Persisted::new();
        let mut rig = started(&p);
        let id = rig.attach_new().session();
        holder(&rig, 0).starting.store(true, Ordering::Relaxed);
        rig.core.input(&id, typed.to_vec(), true);
        let (reply, mut answer) = oneshot::channel();
        rig.core
            .handle(Command::UpdateProceed { token: None, reply });
        p.disk.flush();
        rig.pump();
        assert_eq!(answer.try_recv().unwrap(), HandoverStep::Saved);
        assert_eq!(rig.ops(0, 1), [PtyOp::Write(typed.to_vec())]);
        let why = |rig: &Rig| rig.core.handed_tabs()[0].keeps_back(Instant::now());
        assert!(why(&rig).unwrap().contains("before its shell had started"));
        let gone = |rig: &mut Rig| {
            if shell {
                holder(rig, 0).clone().goes(rig);
            }
        };
        match heard {
            "started" => {
                holder(&rig, 0).starting.store(false, Ordering::Relaxed);
                assert!(why(&rig).is_none());
                rig.core.update_resume();
                assert_eq!(new_shells(&rig), 1);
                assert_eq!(rig.ops(0, 1).len(), 1);
                continue;
            }
            "nothing" => {
                rig.core.update_resume();
                gone(&mut rig);
                *rig.backend.kept_in.lock().unwrap() = None;
                rig.emit(0, PtyEvent::NotKept("it did not answer".into()));
            }
            heard => {
                rig.emit(0, match heard {
                    "not kept" => PtyEvent::NotKept("it did not answer".into()),
                    _ => PtyEvent::NotStarted("it cannot be told".into()),
                });
                assert!(why(&rig).is_some());
                gone(&mut rig);
                rig.core.update_resume();
            }
        }
        if shell {
            let on = PtyOp::Write(b"on".to_vec());
            rig.core.input(&id, b"on".to_vec(), true);
            let mut ops = rig.ops(1, 1 + usize::from(passed));
            ops.retain(|op| matches!(op, PtyOp::Write(_)));
            let all = match passed {
                true => vec![PtyOp::Write(typed.to_vec()), on],
                false => vec![on],
            };
            let until = Instant::now() + Duration::from_secs(5);
            while ops.len() < all.len() && Instant::now() < until {
                ops = rig.ops(1, 1);
                ops.retain(|op| matches!(op, PtyOp::Write(_)));
            }
            assert_eq!(ops, all, "{heard}");
        }
        let text = rig.core.sessions[0].transcript.text_since(0.0);
        assert_eq!(text.contains("was not passed on"), !passed, "{heard}");
        assert!(why(&rig).is_none());
    }
}
