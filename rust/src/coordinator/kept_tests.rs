use super::*;
use crate::pty::{Identity, Retained};
use crate::split::{fault, recovery};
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
    awaited: Mutex<Vec<Tell>>,
    gone: Mutex<bool>,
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
            awaited: Mutex::default(),
            gone: Mutex::default(),
        }
    }
    pub(super) fn told(&self, what: &str) {
        self.told.lock().unwrap().push(what.to_owned());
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
    fn id(&self) -> &str {
        &self.id
    }
    fn pid(&self) -> Option<u32> {
        Some(4242)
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
        assert!(self.output.lock().unwrap().saved(raw, out));
        self.told(&format!("saved {raw} {out}"));
    }
    fn image(&self, id: u64) -> Option<Image> {
        self.output.lock().unwrap().image(id)
    }
    fn release(&self) {
        self.told("release");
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
fn holder(rig: &Rig, n: usize) -> Arc<Holder> {
    rig.backend.holders.lock().unwrap()[n].clone()
}
/// What the program of spawn `n` writes, by way of its holder.
fn writes(rig: &mut Rig, n: usize, bytes: &[u8]) {
    let holder = holder(rig, n);
    holder.output.lock().unwrap().push(bytes);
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

/// What waits to be written goes to a disk that refuses `many` steps from
/// `step` on. Answers how many there were.
fn refused(rig: &mut Rig, p: &Persisted, step: usize, many: usize) -> usize {
    let target = rig.core.cfg.store.clone().unwrap();
    let release = p.hold_writes();
    rig.core.persist_now();
    let mut waiting = target.pending.lock().unwrap().take().unwrap();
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
    let mut waiting = target.pending.lock().unwrap().take().unwrap();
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
        rig.attach_new();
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
        rig.core.handle(Command::Shutdown { reply });
        let ending = rig.backend.ending.lock().unwrap().clone();
        assert_eq!(ending[0], format!("quit after {before}"));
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
    rig.attach_new();
    let ticket = rig.core.ticket();
    let _answer = proceed(&mut rig, &ticket);
    deliver_final_save(&mut rig, &p);
    assert!(rig.core.guard.state() == GuardState::Saved);
    let (reply, _done) = oneshot::channel();
    rig.core.handle(Command::Shutdown { reply });
    assert!(!rig.backend.ending.lock().unwrap().iter().any(|t| t.starts_with("quit")));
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
