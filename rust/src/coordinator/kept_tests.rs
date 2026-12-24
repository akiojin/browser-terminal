use super::*;
use crate::pty::{Identity, Left, LeftNow, Retained};
use crate::split::recovery;
use crate::supervisor::output::{Keep, Next, Output, LIMITS};
use crate::update::process::ProcessId;

/// The holder's side of a kept PTY: its real output store, and what it was
/// told, in order.
pub(super) struct Holder {
    area: PathBuf,
    id: String,
    birth: uuid::Uuid,
    output: Mutex<Output>,
    told: Mutex<Vec<String>>,
    /// What it is told of a save does not arrive.
    deaf: std::sync::atomic::AtomicBool,
    awaited: Mutex<Vec<Tell>>,
    gone: Mutex<bool>,
    lock: Mutex<Option<Option<Lock>>>,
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
        }
    }
    pub(super) fn told(&self, what: &str) {
        self.told.lock().unwrap().push(what.to_owned());
    }
    pub(super) fn is(&self, id: &str) -> bool {
        self.id == id
    }
    pub(super) fn follow(&self, from: Point) -> std::io::Result<()> {
        let there = self.output.lock().unwrap().attach(Some(from));
        there
            .then_some(())
            .ok_or_else(|| std::io::Error::other("no such place"))
    }
    /// Nobody was told that it is gone. (By then it is.)
    pub(super) fn stays(&self, id: &str) -> bool {
        self.id == id && !*self.gone.lock().unwrap()
    }
    fn goes(&self, rig: &mut Rig) {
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
    fn origin(&self) -> std::io::Result<Point> {
        Ok(self.output.lock().unwrap().origin().clone())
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
fn started(p: &Persisted) -> Rig {
    let rig = p.started();
    *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
    rig
}
/// The host is killed, and another one starts: it finds the holders, or
/// whatever `left` says of them.
fn after(p: &Persisted, killed: Rig, left: impl Fn(Arc<Holder>) -> LeftNow) -> Rig {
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
        Left { id, now }
    });
    *rig.backend.left.lock().unwrap() = Some(left.collect());
    *rig.backend.kept_in.lock().unwrap() = Some(p.dir.clone());
    *rig.backend.holders.lock().unwrap() = holders;
    let reading = store::read_store(&p.store());
    rig.core.execute_startup_restore(Some(reading));
    let found = rig.backend.holders.lock().unwrap().len();
    for n in 0..found {
        comes(&mut rig, n);
    }
    rig
}
fn here(holder: Arc<Holder>) -> LeftNow {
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
/// What a page that opens the tab is shown.
fn shown(rig: &mut Rig, id: &str) -> Vec<u8> {
    let sent = rig.attach_to(id).drain();
    let bytes = sent.iter().filter_map(|m| match m {
        Outbound::Binary(b) => Some(b.clone()),
        _ => None,
    });
    bytes.collect::<Vec<_>>().concat()
}
fn holder(rig: &Rig, n: usize) -> Arc<Holder> {
    rig.backend.holders.lock().unwrap()[n].clone()
}
/// What the program of spawn `n` writes, by way of its holder.
fn writes(rig: &mut Rig, n: usize, bytes: &[u8]) {
    holder(rig, n).output.lock().unwrap().push(bytes);
    comes(rig, n);
}
/// What the holder has for its host.
fn comes(rig: &mut Rig, n: usize) {
    let holder = holder(rig, n);
    loop {
        let next = holder.output.lock().unwrap().next(usize::MAX);
        let Next::Chunk(chunk) = next else { return };
        rig.emit(n, PtyEvent::Kept(Box::new(chunk)));
    }
}
fn save(rig: &mut Rig, p: &Persisted) {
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
    assert!(matches!(&said[1], Outbound::Binary(b) if b.ends_with(b"xxxx")));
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
    rig.core.handle(Command::Shutdown { reply });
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
    assert!(tabs.iter().all(|t| !t.alive && t.held.is_some()));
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
    std::fs::write(&record, before).unwrap();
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

/// R3: the final save of an update is under way.
#[test]
fn a_shell_that_ends_during_the_final_save_is_released_after_it() {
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
        while let Ok(command) = rig.rx.try_recv() {
            rig.core.handle(command);
        }
        p.disk.flush();
        if fails {
            // Service goes on, and so does the holder until the next save.
            assert!(seat.heard().is_empty());
            std::fs::remove_dir_all(&new).unwrap();
            save(&mut rig, &p);
        }
        assert_eq!(seat.heard().last().unwrap(), "release");
    }
}

/// R3: a save can go through although it left a history out.
#[test]
fn a_save_that_left_a_history_out_releases_nothing() {
    let p = Persisted::new();
    let mut rig = started(&p);
    rig.attach_new();
    rig.attach_new();
    writes(&mut rig, 0, b"first ");
    writes(&mut rig, 1, b"other ");
    save(&mut rig, &p);
    let target = rig.core.cfg.store.clone().unwrap();
    let release = p.hold_writes();
    writes(&mut rig, 0, b"last");
    rig.emit(0, PtyEvent::Exited);
    // The save that was asked for is written by hand, with something of the
    // other tab missing.
    let mut waiting = target.pending.lock().unwrap().take().unwrap();
    waiting.open[0].from += 100;
    drop(release);
    p.disk.flush();
    let seat = holder(&rig, 0);
    target.write(&mut waiting).unwrap();
    assert!(!seat.released(), "{:?}", seat.heard());
    save(&mut rig, &p);
    assert!(seat.released());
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
    target.write(&mut old).unwrap();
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
