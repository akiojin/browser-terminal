use super::*;
use crate::pty::{Identity, Retained};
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
}
impl Holder {
    pub(super) fn new(area: &Path, id: &str, birth: uuid::Uuid) -> Self {
        let output = Output::new(birth.into_bytes(), 0, LIMITS, Keep::Disk);
        Self {
            area: area.to_owned(),
            id: id.to_owned(),
            birth,
            output: Mutex::new(output),
            told: Mutex::default(),
        }
    }
    pub(super) fn told(&self, what: &str) {
        self.told.lock().unwrap().push(what.to_owned());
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
        assert!(self.output.lock().unwrap().saved(raw, out));
        self.told(&format!("saved {raw} {out}"));
    }
    fn image(&self, id: u64) -> Option<Image> {
        self.output.lock().unwrap().image(id)
    }
    fn release(&self) {
        self.told("release");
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
