//! Per-seat holder lifecycle (BT-001 FR-14/15, #330). A host comes here only
//! where terminals are kept (`supervisor::keeps`).
//!
//! Two channels per seat. One takes requests, a connection each: a host, a
//! trial and the operator all come this way. The other carries the output
//! to the one host that owns the seat, for as long as that host lives.
use super::shutdown::{self, Outcome, Reason};
use super::{
    login::{
        self,
        ending::{Ending, Note},
        Login,
    },
    output::{Keep, Output, LIMITS},
    replay::Point,
    Writer,
};
use crate::{
    image::Images,
    install,
    pty::{self, PtyEvent, SpawnSpec},
    update::{
        build,
        journal::write_atomically,
        permit,
        process::{created_at, ProcessId},
        spawn,
        stage::UPDATE_DIR,
    },
};
use bt_install::{layout, selection};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use uuid::Uuid;
pub mod transport;
use transport::Endpoint;
pub mod absent;
mod files;
#[cfg(all(feature = "supervisor-lab", debug_assertions))]
mod fixture;
pub mod handoff;
mod held;
pub use held::{Life, Over};
pub(super) use handoff::Ownership;
pub mod left;
mod placement;
pub(super) use placement::{forget_records, forget_visitors};
pub mod query;
mod reclaim;
mod stream;
mod typing;
#[cfg(all(feature = "supervisor-lab", debug_assertions))]
pub use fixture::{
    answer_fixture, check_fixture_trial, committed_update, fixture_keeps, fixture_target, observe_update,
    quit_update, resume_update, surrender_update,
};
pub use stream::Stream;
pub use typing::Typing;

// v2 requires acknowledged detach and stable writer generations. v3 keeps
// the output for the next host and takes input.
const PROTOCOL: u32 = 3;
const PROBE: &str = "--holder-capabilities";
const RUN: &str = "--seat-holder";
/// One request carries at most this much input.
pub const INPUT: usize = 256 * 1024;

fn require(ok: bool, why: &'static str) -> io::Result<()> {
    ok.then_some(()).ok_or_else(|| io::Error::other(why))
}
fn save(path: &Path, value: &impl Serialize) -> io::Result<()> {
    write_atomically(path, &serde_json::to_vec(value)?)
}
fn load<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
fn send(stream: &mut impl Write, data: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(data)?;
    require(bytes.len() <= 1024 * 1024, "oversized holder message")?;
    stream.write_all(&(bytes.len() as u32).to_le_bytes())?;
    stream.write_all(&bytes)
}
fn receive<T: DeserializeOwned>(stream: &mut impl Read) -> io::Result<T> {
    let mut n = [0; 4];
    stream.read_exact(&mut n)?;
    let len = u32::from_le_bytes(n) as usize;
    require(len <= 1024 * 1024, "oversized holder message")?;
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid holder message"))
}

#[derive(Serialize, Deserialize)]
struct Intent {
    area: PathBuf,
    seat: String,
    birth: String,
    host: ProcessId,
    /// The start of the computer: after another one nothing of it is left.
    boot: [u8; 16],
    slot: String,
    launcher: Option<String>,
    digest: String,
    version: String,
    protocol: u32,
    args: Vec<String>,
    /// It ends with the login it belongs to (BT-005 FR-22), or does not start.
    #[serde(default)]
    watch_login: bool,
}
// The coordinator and the Node store use eight hex digits for the seat.
// A new PTY on the same seat has a separate UUID (the birth).
fn seat_dir(area: &Path, seat: &str) -> io::Result<PathBuf> {
    require(
        seat.len() == 8 && seat.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid seat id",
    )?;
    Ok(area.join(super::STATE).join(seat))
}

impl Intent {
    fn endpoint(&self) -> io::Result<Endpoint> {
        Ok(Endpoint::Seat(
            Uuid::parse_str(&self.birth).map_err(io::Error::other)?,
        ))
    }
    fn check(&self, dir: &Path) -> io::Result<()> {
        require(
            self.protocol == PROTOCOL
                && seat_dir(&self.area, &self.seat)? == dir
                && self.digest.len() == 64
                && self.digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "incompatible holder record",
        )?;
        self.endpoint().map(drop)
    }
}

#[derive(Serialize, Deserialize)]
enum Action {
    Start(SpawnSpec, Keep),
    Keep(Keep),
    Inspect,
    Detach,
    Query {
        seat: String,
    },
    /// The proof of the boundary that a record names.
    Witness {
        raw: u64,
        out: u64,
    },
    /// Only on the output channel, and answered until the host leaves:
    /// everything after this place, or from the beginning.
    Follow(Option<Point>),
    Saved {
        raw: u64,
        out: u64,
    },
    Image {
        id: u64,
    },
    /// Only on the channel for typing (`typing`).
    Type,
    /// End the program and read its last output, but keep that for the
    /// host (FR-90). Stop also gives up the seat.
    End,
    Stop,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Generation {
    host: ProcessId,
    nonce: String,
}
#[derive(Serialize, Deserialize)]
struct Request {
    generation: Generation,
    holder: ProcessId,
    area: PathBuf,
    birth: String,
    protocol: u32,
    secret: String,
    action: Action,
    /// Who asks is no bt that serves: it is not told of the time without one,
    /// and that goes on.
    #[serde(default)]
    aside: bool,
}
#[derive(Serialize, Deserialize, Debug)]
pub struct Status {
    pub holder: ProcessId,
    pub shell: ProcessId,
    pub birth: String,
    pub bytes: u64,
    /// So far a host can have it now: what is still inside a control string
    /// comes with its end. `None`: a holder that does not say it.
    #[serde(default)]
    pub ready: Option<u64>,
    pub exited: bool,
}

/// What every request of a writer is answered with. `done` is false where
/// the holder understood the request and refused it: a position it cannot
/// prove, an image it no longer has, a program that does not end. `payload` bytes follow.
#[derive(Serialize, Deserialize)]
struct Reply {
    status: Status,
    done: bool,
    witness: Option<[u8; 32]>,
    /// Bytes that no history will hold.
    lost: u64,
    /// The images of this PTY are numbered after it.
    images: u64,
    /// [`Output::reaches`]
    #[serde(default)]
    reaches: u64,
    payload: u32,
    /// What could not be ended.
    why: Option<String>,
    /// How long no host has followed the output.
    #[serde(default)]
    away_ms: Option<u64>,
}

const CLOSING: &str = "the server is ending";
/// So long a new terminal waits for its holder, at the most: the system may
/// look into a program that it has not seen before it runs.
const FIRST_ANSWER: Duration = Duration::from_secs(10);

/// In the folder of a seat whose program could not be started: why.
const NOT_STARTED: &str = "not-started";
/// There too: its login has ended, or is not watched any more ([`Note`]).
const LOGIN_END: &str = "login-end";
/// The end of the program is confirmed, and of all that it had started.
const FINISHED: &str = "finished";

/// No holder could be had for a new terminal, and it is certain that no
/// program was started.
#[derive(Debug)]
struct NoHolder(String);
impl std::fmt::Display for NoHolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NoHolder {}
/// Whether [`Controller::start`] failed like that.
pub fn no_holder(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|e| e.is::<NoHolder>())
}

/// The borrow prevents any request after surrendering the data writer.
pub struct Controller<'a> {
    writer: &'a Writer,
    epoch: Uuid,
    area: &'a Path,
    install: PathBuf,
}
impl<'a> Controller<'a> {
    pub fn new(writer: &'a Writer) -> io::Result<Self> {
        let (area, _) = writer
            .held
            .get()
            .ok_or_else(|| io::Error::other("writer required"))?;
        // Only the first one changes it. A request holds the lock for as long
        // as its holder takes, and none of them waits for another's.
        let epoch = match *writer.ownership.read().unwrap() {
            Ownership::Active(epoch) => Some(epoch),
            _ => None,
        };
        // Whoever has its seats goes on with them, and can end them, when
        // another server of this install (with another config) has updated it.
        // It starts no more: that asks again.
        let root = match epoch {
            Some(_) => placement::own_install()?.0,
            None => placement::confirmed()?.0,
        };
        let epoch = match epoch {
            Some(epoch) => epoch,
            None => writer.ownership.write().unwrap().current()?,
        };
        Ok(Self {
            writer,
            epoch,
            area,
            install: root,
        })
    }
    pub fn start(
        &self,
        seat: &str,
        birth: Uuid,
        spec: SpawnSpec,
        keep: Keep,
    ) -> io::Result<Status> {
        self.start_while(|| true, seat, birth, spec, keep)
    }
    /// No program is started once `open` says no. A seat that was there before
    /// it did has a holder that can be named.
    pub fn start_while(
        &self,
        open: impl Fn() -> bool,
        seat: &str,
        birth: Uuid,
        spec: SpawnSpec,
        keep: Keep,
    ) -> io::Result<Status> {
        let _owner = self.active()?;
        let dir = seat_dir(self.area, seat)?;
        placement::free(&dir, self.area, seat)?;
        let start = Action::Start(spec, keep);
        // Up to where it is told what to start no program can come of it.
        let asked = placement::launch(&open, &self.install, &dir, self.area, seat, birth)
            .and_then(|()| load::<Intent>(&dir.join("intent")))
            .and_then(|intent| {
                require(open(), CLOSING)?;
                let reached = self.reach(&dir, &intent, intent.endpoint()?, start)?;
                #[cfg(all(feature = "supervisor-lab", debug_assertions))]
                fixture::slow(self.area, "slow-reach");
                // (That can have taken long.)
                require(open(), CLOSING)?;
                Ok((reached, intent))
            })
            .map_err(|e| self.not_launched(&dir, seat, &e))
            // (Then it gets no shell elsewhere either.)
            .map_err(|e| if open() { e } else { io::Error::other(CLOSING) });
        let ((mut link, holder, request), intent) = asked?;
        send(&mut link, &request)
            .and_then(|()| Self::answer(link, holder, &intent, |_, _| Ok(())))
            .map(|reply| reply.status)
            .map_err(|e| self.not_started(&dir, &intent).unwrap_or(e))
    }
    /// Nothing of it stays, as far as that can be had: whatever comes late
    /// finds neither its folder nor its order, and ends.
    fn not_launched(&self, dir: &Path, seat: &str, why: &io::Error) -> io::Error {
        let there = identity(dir).is_ok_and(|holder| !holder.kill());
        // (Its own reason, if it had come to say one.)
        let said: Option<String> = load(&dir.join(NOT_STARTED)).ok();
        let nobody = ProcessId { pid: 0, created: 0 };
        let cleared = match load::<Intent>(&dir.join("intent")) {
            _ if there => Err(io::Error::other("its holder does not end")),
            Ok(intent) => placement::abandon(&self.install, dir, &intent, nobody, nobody),
            Err(_) => match dir.try_exists() {
                Ok(true) => self.judge(seat, &mut None, true).map(drop),
                there => there.map(drop),
            },
        };
        if let Err(e) = cleared {
            crate::log_warn!("terminal {seat}: clearing it away failed: {e}");
        }
        io::Error::other(NoHolder(said.unwrap_or_else(|| why.to_string())))
    }
    /// Its holder ends by itself, and says why. The seat is free again after
    /// that; it stays taken when it is not certain that nothing runs in it.
    fn not_started(&self, dir: &Path, intent: &Intent) -> Option<io::Error> {
        let holder = identity(dir).ok()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while holder.is_running() {
            if Instant::now() > deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(5));
        }
        // (Otherwise it was lost, and `clear` looks after it.)
        let why: String = load(&dir.join(NOT_STARTED)).ok()?;
        let nobody = ProcessId { pid: 0, created: 0 };
        if let Err(e) = placement::abandon(&self.install, dir, intent, holder, nobody) {
            crate::log_warn!("terminal {}: clearing it away failed: {e}", intent.seat);
        }
        Some(io::Error::other(why))
    }
    /// The directory of the seats goes with the last of them.
    pub fn tidy(&self) {
        placement::tidy(&self.install, &self.area.join(super::STATE));
    }
    pub fn reconnect(&self, seat: &str) -> io::Result<Status> {
        let _owner = self.active()?;
        let dir = seat_dir(self.area, seat)?;
        self.request(&dir, &load(&dir.join("intent"))?, Action::Inspect)
    }
    /// The holder's proof of the boundary that a recovery record names, to
    /// check the record with. `None`: it cannot be continued from there.
    pub fn witness(&self, seat: &str, raw: u64, out: u64) -> io::Result<Option<[u8; 32]>> {
        Ok(self.ask(seat, Action::Witness { raw, out })?.witness)
    }
    /// How far (`raw`) its output goes by now. 0: its holder does not say.
    pub fn reaches(&self, seat: &str) -> io::Result<u64> {
        Ok(self.ask(seat, Action::Inspect)?.reaches)
    }
    /// Where the output of the seat began: its first recovery record.
    pub fn origin(&self, seat: &str, birth: Uuid) -> io::Result<Point> {
        let reply = self.ask(seat, Action::Inspect)?;
        require(reply.status.birth == birth.to_string(), "seat was replaced")?;
        Ok(Point::origin(birth.into_bytes(), reply.images))
    }
    /// The output from there on: after the last chunk that this host has, a
    /// record it checked, or the beginning. `None`: the holder cannot prove
    /// that place, and nothing changed.
    pub fn follow(&self, seat: &str, from: Option<Point>) -> io::Result<Option<Stream<'_, 'a>>> {
        Stream::open(self, seat, from)
    }
    /// Call only when the history, the index and the record are durable
    /// (BT-003 FR-87). The holder forgets the output up to there.
    pub fn saved(&self, seat: &str, raw: u64, out: u64) -> io::Result<bool> {
        Ok(self.ask(seat, Action::Saved { raw, out })?.done)
    }
    /// Where unsaved output may be kept from now on.
    pub fn keep(&self, seat: &str, keep: Keep) -> io::Result<()> {
        self.ask(seat, Action::Keep(keep)).map(drop)
    }
    pub fn image(&self, seat: &str, id: u64) -> io::Result<Option<Vec<u8>>> {
        let _owner = self.active()?;
        let dir = seat_dir(self.area, seat)?;
        let intent = load(&dir.join("intent"))?;
        let mut image = vec![];
        let reply = self.exchange(&dir, &intent, Action::Image { id }, |link, reply| {
            image = payload(link, reply.payload, crate::image::IMAGE_MAX)?;
            Ok(())
        })?;
        Ok(reply.done.then_some(image))
    }
    /// To type into the seat, and to change its size.
    pub fn typing(&self, seat: &str) -> io::Result<Typing> {
        Typing::open(self, seat)
    }
    pub fn end(&self, seat: &str) -> io::Result<Status> {
        let reply = self.ask(seat, Action::End)?;
        ended(seat, &reply)?;
        Ok(reply.status)
    }
    fn ask(&self, seat: &str, action: Action) -> io::Result<Reply> {
        let _owner = self.active()?;
        let dir = seat_dir(self.area, seat)?;
        self.exchange(&dir, &load(&dir.join("intent"))?, action, |_, _| Ok(()))
    }
    pub fn stop(&self, seat: &str, birth: &str) -> io::Result<Status> {
        let _owner = self.active()?;
        let dir = seat_dir(self.area, seat)?;
        if let Some(done) = placement::resume(&self.install, self.area, seat, Some(birth))? {
            return Ok(done);
        }
        let intent: Intent = load(&dir.join("intent"))?;
        intent.check(&dir)?;
        require(intent.birth == birth, "seat was replaced")?;
        let holder = identity(&dir)?;
        if !dir.join(FINISHED).try_exists()? {
            let reply = self.exchange(&dir, &intent, Action::Stop, |_, _| Ok(()))?;
            ended(seat, &reply)?;
        }
        let done: Status = load(&dir.join(FINISHED))?;
        require(
            done.exited && done.birth == birth && done.holder == holder,
            "unconfirmed shutdown",
        )?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while holder.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        require(
            !holder.is_running() && !done.shell.is_running(),
            "holder still running",
        )?;
        placement::release(&self.install, &dir, &intent, &done)?;
        Ok(done)
    }
    fn request(&self, dir: &Path, intent: &Intent, action: Action) -> io::Result<Status> {
        self.request_with_ack(dir, intent, action, || Ok(()))
    }
    fn request_with_ack(
        &self,
        dir: &Path,
        intent: &Intent,
        action: Action,
        before_ack: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<Status> {
        Ok(self
            .exchange(dir, intent, action, |_, _| before_ack())?
            .status)
    }
    fn exchange(
        &self,
        dir: &Path,
        intent: &Intent,
        action: Action,
        before_ack: impl FnOnce(&mut transport::Link, &Reply) -> io::Result<()>,
    ) -> io::Result<Reply> {
        let (link, holder) = self.open(dir, intent, intent.endpoint()?, action)?;
        Self::answer(link, holder, intent, before_ack)
    }
    fn answer(
        mut link: transport::Link,
        holder: ProcessId,
        intent: &Intent,
        before_ack: impl FnOnce(&mut transport::Link, &Reply) -> io::Result<()>,
    ) -> io::Result<Reply> {
        let reply: Reply = receive(&mut link)?;
        before_ack(&mut link, &reply)?;
        link.write_all(&[1])?;
        require(
            reply.status.holder == holder && reply.status.birth == intent.birth,
            "wrong holder response",
        )?;
        Ok(reply)
    }
    /// Connect as the current writer, and send the request.
    fn open(
        &self,
        dir: &Path,
        intent: &Intent,
        endpoint: Endpoint,
        action: Action,
    ) -> io::Result<(transport::Link, ProcessId)> {
        let (mut link, holder, request) = self.reach(dir, intent, endpoint, action)?;
        send(&mut link, &request)?;
        Ok((link, holder))
    }
    /// All of it but the sending.
    fn reach(
        &self,
        dir: &Path,
        intent: &Intent,
        endpoint: Endpoint,
        action: Action,
    ) -> io::Result<(transport::Link, ProcessId, Request)> {
        intent.check(dir)?;
        let holder = identity(dir)?;
        // (A tab waits for a new one, and gets its shell without it.)
        let new = matches!(action, Action::Start(..));
        let limit = if new { FIRST_ANSWER } else { spawn::RELAY_TIMEOUT };
        let deadline = Instant::now() + limit;
        let link = loop {
            require(holder.is_running(), "holder unavailable")?;
            match transport::connect(endpoint, holder.pid) {
                Ok(link) => break link,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                Err(e) if new => {
                    return Err(io::Error::other(format!(
                        "its holder did not answer: {e}"
                    )));
                }
                Err(e) => return Err(e),
            }
        };
        let generation = Generation {
            host: ProcessId::current(),
            nonce: self.epoch.to_string(),
        };
        note_owner(dir, &generation, !matches!(action, Action::Detach))?;
        let req = Request {
            generation,
            holder,
            area: self.area.to_owned(),
            birth: intent.birth.clone(),
            protocol: PROTOCOL,
            secret: load(&dir.join("secret"))?,
            action,
            aside: self.writer.aside.load(Ordering::Relaxed),
        };
        Ok((link, holder, req))
    }
}
/// Whether the program and all that it started are gone.
fn ended(seat: &str, reply: &Reply) -> io::Result<()> {
    match (&reply.why, reply.done) {
        (Some(why), true) => crate::log_warn!("terminal {seat}: {why}"),
        (None, true) => {}
        (why, false) => return Err(io::Error::other(why.clone().unwrap_or_default())),
    }
    Ok(())
}
/// One thread of this process at a time writes that file. The others are not
/// held up: a slow disk would have a holder give its connection up while the
/// tabs wait for each other.
struct OneWrites<'a>(&'a Path);
static WRITTEN: (Mutex<Vec<PathBuf>>, Condvar) = (Mutex::new(Vec::new()), Condvar::new());
impl<'a> OneWrites<'a> {
    fn to(path: &'a Path) -> Self {
        let written = WRITTEN.0.lock().unwrap();
        let mut written = WRITTEN.1.wait_while(written, |all| all.iter().any(|one| one == path)).unwrap();
        written.push(path.to_owned());
        Self(path)
    }
}
impl Drop for OneWrites<'_> {
    fn drop(&mut self) {
        WRITTEN.0.lock().unwrap().retain(|one| one != self.0);
        WRITTEN.1.notify_all();
    }
}
/// This host is the seat's writer from here on, if it `may`. Written through
/// to the disk, so not again for every key.
fn note_owner(dir: &Path, generation: &Generation, may: bool) -> io::Result<()> {
    // What is typed and what is printed go their own ways. After a handover
    // that did not happen both come here at once, and would take the file
    // from each other before it has its name.
    let path = dir.join("generation");
    let noted = || load::<Generation>(&path).is_ok_and(|noted| noted == *generation);
    if noted() {
        return Ok(());
    }
    let _one = OneWrites::to(&path);
    if noted() {
        return Ok(());
    }
    require(may, "not the current owner")?;
    save(&path, generation)
}
fn payload(link: &mut impl Read, len: u32, most: usize) -> io::Result<Vec<u8>> {
    let len = len as usize;
    require(len <= most, "oversized holder message")?;
    let mut bytes = vec![0; len];
    link.read_exact(&mut bytes)?;
    Ok(bytes)
}
fn identity(dir: &Path) -> io::Result<ProcessId> {
    let result: spawn::RelayResult = load(&dir.join("result"))?;
    result
        .started
        .filter(|id| id.created != 0)
        .ok_or_else(|| io::Error::other("unconfirmed holder identity"))
}

/// The output of the seat, for the thread that reads the PTY and the two
/// channels. A change of the writer is made under this lock, so nothing is
/// given to the old one after it.
struct Kept {
    output: Mutex<Output>,
    /// It has changed.
    grown: Condvar,
    files: files::Files,
    alone: Mutex<Alone>,
}

/// Since when no host was there, as far as the next one is told (BT-005 FR-19).
#[derive(Default)]
struct Alone {
    /// The host that follows the output, and which of its streams that is.
    follower: Option<(u64, ProcessId)>,
    streams: u64,
    since: Option<SystemTime>,
}
impl Alone {
    fn follows(&mut self, host: ProcessId) -> u64 {
        self.streams += 1;
        self.follower = Some((self.streams, host));
        self.since = None;
        self.streams
    }
    /// (That may be noticed when the next host is there already.)
    fn leaves(&mut self, stream: u64) {
        if self.follower.take_if(|(of, _)| *of == stream).is_some() {
            self.since = Some(SystemTime::now());
        }
    }
    /// Told once: a host that knows of it and does not follow, as with a tab on
    /// hold, was there all the same.
    fn tell(&mut self, host: ProcessId) -> Option<SystemTime> {
        match self.follower.take_if(|(_, of)| *of != host) {
            Some(_) => Some(SystemTime::now()),
            None => self.since.take(),
        }
    }
}
impl Kept {
    /// For the read-only query: nothing of it is consumed.
    fn more(&self) -> query::More {
        let output = self.output.lock().unwrap();
        let alone = self.alone.lock().unwrap().since;
        query::More {
            exited: Some(output.finished()),
            lost: Some(output.lost()),
            away_ms: alone.map(|since| since.elapsed().unwrap_or_default().as_millis() as u64),
        }
    }
}

/// For a host that has to do without this holder.
fn note_running(dir: &Path, why: &io::Error) {
    let still = why.get_ref().and_then(|e| e.downcast_ref::<pty::StillRuns>());
    let Some(pty::StillRuns(pids)) = still else {
        return;
    };
    let running = pids.iter().filter_map(|&pid| Some(ProcessId { pid, created: created_at(pid)? }));
    if let Err(e) = save(&dir.join(left::RUNNING), &running.collect::<Vec<_>>()) {
        crate::log_warn!("what still runs is not on record: {e}");
    }
}

struct Seat {
    end_all: Arc<Mutex<pty::EndAll>>,
    shell: ProcessId,
    bytes: Arc<AtomicU64>,
    kept: Arc<Kept>,
    exit: mpsc::Receiver<()>,
    exited: bool,
    /// Its folder.
    dir: PathBuf,
    /// What another user has in it, and nobody else can end. Known only when
    /// the rest is ended.
    others: Option<String>,
}
impl Seat {
    fn start(
        spec: SpawnSpec,
        birth: Uuid,
        keep: Keep,
        gate: &Arc<Gate>,
        typing: transport::Listener,
        ending: &Arc<Ending>,
    ) -> io::Result<Self> {
        let bytes = Arc::new(AtomicU64::new(0));
        let count = bytes.clone();
        let kept = Arc::new(Kept {
            output: Mutex::new(Output::new(
                birth.into_bytes(),
                Images::first_apart(),
                LIMITS,
                keep,
            )),
            grown: Condvar::new(),
            files: files::Files::new(&gate.dir),
            alone: Mutex::new(Alone {
                since: Some(SystemTime::now()),
                ..Default::default()
            }),
        });
        files::serve(kept.clone())?;
        let (sink_to, over) = (kept.clone(), ending.clone());
        let watched = gate.intent.watch_login;
        let (tx, exit) = mpsc::channel();
        let sink: pty::EventSink = Box::new(move |event| match event {
            PtyEvent::Output(data) => {
                // Counted first: a record never names more than a query sees.
                count.fetch_add(data.len() as u64, Ordering::Relaxed);
                sink_to.push(&data);
            }
            // (Only a host is told of these.)
            PtyEvent::Kept(_) | PtyEvent::NotStarted(_) | PtyEvent::NotKept(_) => {}
            PtyEvent::Exited => {
                let kept = sink_to.clone();
                over.exited(move || watched && login::is_ending(), move || {
                    kept.output.lock().unwrap().finish();
                    kept.grown.notify_all();
                });
                let _ = tx.send(());
            }
        });
        #[cfg(windows)]
        let (pty, end_all) = pty::conpty::retained(&spec, sink)?;
        #[cfg(unix)]
        let (pty, end_all) = {
            #[cfg(all(feature = "supervisor-lab", debug_assertions))]
            let started = pty::unix::retained_where(&spec, sink, fixture::ends(&gate.intent.area));
            #[cfg(not(all(feature = "supervisor-lab", debug_assertions)))]
            let started = pty::unix::retained(&spec, sink);
            started?
        };
        let pid = pty.pid();
        let shell = ProcessId {
            pid,
            created: created_at(pid).ok_or_else(|| io::Error::other("unknown shell identity"))?,
        };
        // (Whoever ends it first, the host or the login: the other one waits.)
        let end_all = Arc::new(Mutex::new(end_all));
        let (ends, dir) = (end_all.clone(), gate.dir.clone());
        let all: login::ending::EndAll = Arc::new(move || match (ends.lock().unwrap())() {
            Ok(others) => others.is_empty(),
            Err(e) => {
                note_running(&dir, &e);
                false
            }
        });
        require(ending.runs(pty.kill_handle(), all), "its login has ended")?;
        typing::serve(gate.clone(), typing, kept.clone(), pty)?;
        Ok(Self {
            end_all,
            shell,
            bytes,
            kept,
            exit,
            exited: false,
            dir: gate.dir.clone(),
            others: None,
        })
    }
    fn status(&mut self, birth: &str) -> Status {
        self.exited |= self.exit.try_recv().is_ok();
        Status {
            holder: ProcessId::current(),
            shell: self.shell,
            birth: birth.to_owned(),
            bytes: self.bytes.load(Ordering::Relaxed),
            ready: Some(self.kept.output.lock().unwrap().ready()),
            exited: self.exited,
        }
    }
    /// The end of the program with all that it started, and of its output.
    fn end(&mut self) -> io::Result<Option<String>> {
        let others = (self.end_all.lock().unwrap())().inspect_err(|e| note_running(&self.dir, e))?;
        if !self.exited {
            self.exit.recv().map_err(io::Error::other)?;
            self.exited = true;
        }
        if !others.is_empty() {
            let pids: Vec<_> = others.iter().map(u32::to_string).collect();
            self.others = Some(format!("PID {} of another user was not ended", pids.join(", ")));
        }
        Ok(self.others.clone())
    }
    fn act(
        &mut self,
        action: Action,
        birth: &str,
        host: ProcessId,
        aside: bool,
    ) -> io::Result<(Reply, Vec<u8>)> {
        let kept = self.kept.clone();
        let mut done = true;
        let mut witness = None;
        let mut payload = vec![];
        let mut why = None;
        let asks = matches!(action, Action::Inspect) && !aside;
        match action {
            Action::Start(..) | Action::Inspect | Action::Detach => {}
            Action::Query { .. } | Action::Follow(_) | Action::Type => {
                return Err(io::Error::other("wrong channel"));
            }
            Action::Witness { raw, out } => {
                witness = kept.output.lock().unwrap().witness(raw, out);
                done = witness.is_some();
            }
            Action::Saved { raw, out } => done = kept.saved(raw, out),
            Action::Keep(keep) => kept.keep(keep),
            Action::Image { id } => match kept.output.lock().unwrap().image(id) {
                Some(image) => payload = image.bytes.to_vec(),
                None => done = false,
            },
            Action::End | Action::Stop => match self.end() {
                Ok(others) => why = others,
                Err(e) => (done, why) = (false, Some(e.to_string())),
            },
        }
        let status = self.status(birth); // (It looks at the output too.)
        let output = kept.output.lock().unwrap();
        let alone = asks
            .then(|| kept.alone.lock().unwrap().tell(host))
            .flatten();
        let reply = Reply {
            away_ms: alone.map(|since| since.elapsed().unwrap_or_default().as_millis() as u64),
            status,
            done,
            witness,
            lost: output.lost(),
            images: output.origin().last_id,
            reaches: output.reaches(),
            payload: payload.len() as u32,
            why,
        };
        Ok((reply, payload))
    }
}

/// Who may ask, on either channel.
struct Gate {
    dir: PathBuf,
    intent: Intent,
    secret: String,
    me: ProcessId,
    /// The writer that has given the seats up, from before the record says
    /// so. Read and changed under the lock of the output.
    detached: Mutex<Option<Generation>>,
    /// How often that has happened. A stream is of one time only: the last
    /// writer to go may not be the one it belongs to.
    handoffs: AtomicU64,
}
impl Gate {
    /// Which time it is, if this writer has not given the seat up.
    fn attached(&self, generation: &Generation) -> io::Result<u64> {
        let held = self.detached.lock().unwrap();
        require(held.as_ref() != Some(generation), "stale writer")?;
        Ok(self.handoffs.load(Ordering::Relaxed))
    }
    /// Fences delayed messages, and the output channel, before the handoff
    /// is acknowledged. The query of a trial intentionally accepts no owner.
    fn detach(&self, generation: Generation, kept: Option<&Kept>) -> io::Result<()> {
        let put = |value| {
            let held = kept.map(|kept| kept.output.lock().unwrap());
            *self.detached.lock().unwrap() = value;
            self.handoffs.fetch_add(1, Ordering::Relaxed);
            drop(held);
        };
        put(Some(generation));
        let saved = save(&self.dir.join("generation"), &Option::<Generation>::None);
        if saved.is_err() {
            put(None);
        }
        saved
    }
    fn admit(&self, request: &Request, peer: u32) -> io::Result<()> {
        require(
            request.protocol == PROTOCOL
                && request.secret == self.secret
                && request.area == self.intent.area
                && request.birth == self.intent.birth
                && request.holder == self.me
                && request.generation.host.pid == peer
                && request.generation.host.is_running()
                && identity(&self.dir)? == self.me,
            "stale or unauthorized connection",
        )
    }
    fn current(&self, generation: &Generation) -> io::Result<()> {
        require(
            *generation == load(&self.dir.join("generation"))?,
            "stale writer",
        )
    }
}

/// How long a holder whose login has ended stays for its host, which takes a
/// holder that is gone for a tab that is over.
const HOST_GOES: Duration = Duration::from_secs(30);
/// And until what it kept has ended, which has a limit of its own.
const ENDS: Duration = Duration::from_secs(10);

/// Ends what is kept here with `login`, and then this process.
fn watch_login(login: &Login, gate: &Arc<Gate>, ending: &Arc<Ending>) -> Result<login::Watch, String> {
    let (its, ends) = (gate.clone(), ending.clone());
    let hears = move |event| {
        let note = ends.hears(event);
        let _ = save(&its.dir.join(LOGIN_END), &note);
        if matches!(note, Note::Lost(_)) {
            return;
        }
        // (Not here: Windows waits for this to return, and ends the process
        // itself.)
        let leaves = move || leave_after_host(&its, &ends);
        if thread::Builder::new().name("login-leaves".into()).spawn(leaves).is_err() {
            std::process::exit(0);
        }
    };
    #[cfg(all(feature = "supervisor-lab", debug_assertions))]
    let hears = said_by_a_test(gate, hears);
    login::watch(login, hears).map_err(|e| e.to_string())
}
fn leave_after_host(gate: &Gate, ending: &Arc<Ending>) {
    // (What was started would outlive a holder that goes before it is done.)
    ending.settles(ENDS);
    let until = Instant::now() + HOST_GOES;
    let here = || {
        let of: io::Result<Option<Generation>> = load(&gate.dir.join("generation"));
        // (Nobody, where it is being handed over: whoever gave it up may take
        // it back.)
        let of = of.ok().flatten().or_else(|| gate.detached.lock().unwrap().clone());
        of.is_some_and(|of| of.host.is_running())
    };
    while here() && Instant::now() < until {
        thread::sleep(Duration::from_millis(100));
    }
    #[cfg(unix)]
    if let Ok(birth) = Uuid::parse_str(&gate.intent.birth) {
        for endpoint in [Endpoint::Seat(birth), Endpoint::Output(birth), Endpoint::Typing(birth)] {
            transport::cleanup(endpoint);
        }
    }
    std::process::exit(0);
}
/// A test cannot end its login. It says so with a file in its data area, for all
/// of them or for the births that it names.
#[cfg(all(feature = "supervisor-lab", debug_assertions))]
fn said_by_a_test(
    gate: &Gate,
    hears: impl FnOnce(login::Event) + Send + 'static,
) -> impl FnOnce(login::Event) + Send + 'static {
    let hears = Arc::new(Mutex::new(Some(hears)));
    let (file, once) = (gate.intent.area.join("login-ends"), hears.clone());
    let birth = gate.intent.birth.clone();
    let said = move || fs::read_to_string(&file).is_ok_and(|to| to.is_empty() || to.contains(&birth));
    thread::spawn(move || {
        while !said() {
            thread::sleep(Duration::from_millis(50));
        }
        let hears = once.lock().unwrap().take();
        if let Some(hears) = hears {
            hears(login::Event::Ended(login::How::SignOut));
        }
    });
    move |event| {
        let hears = hears.lock().unwrap().take();
        if let Some(hears) = hears {
            hears(event);
        }
    }
}

/// `--holder-capabilities` and `--seat-holder`, if that is how the process was
/// started: by [`placement`], from a copy outside of the slots.
pub fn answer() {
    let result = match env::args_os().nth(1).as_ref().and_then(|arg| arg.to_str()) {
        Some(PROBE) => {
            println!("{} {PROTOCOL}", build::version());
            Ok(())
        }
        Some(RUN) => run(),
        _ => return,
    };
    if let Err(e) = result {
        eprintln!("seat holder: {e}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

/// Entry for the verified, out-of-slot copy. Never pass the PTY command
/// or environment to the relay, persist it, or echo it into diagnostics.
pub fn run() -> io::Result<()> {
    let startup = spawn::SelfRecord::take();
    let dir = env::current_dir()?.canonicalize()?;
    let intent: Intent = load(&dir.join("intent"))?;
    intent.check(&dir)?;
    let exe = env::current_exe()?;
    let login = intent.watch_login.then(Login::current);
    placement::verify_launch(&intent, &exe)?;
    save(
        &dir.join("startup"),
        &json!({"process":startup.process,"parent":startup.parent_pid,
        "exe":exe,"slot":intent.slot,"launcher":intent.launcher,"job":startup.job,"console":startup.has_console,
        "group":startup.process_group,"session":startup.session,"birth":intent.birth,
        "login":login.as_ref().and_then(|login| login.as_ref().ok())}),
    )?;
    require(
        !startup.has_console
            && (!startup.job.in_job
                || startup
                    .job
                    .limit_flags
                    .is_some_and(|flags| flags & crate::update::verdict::JOB_KILL_ON_CLOSE == 0)),
        "holder not isolated",
    )?;
    let endpoint = intent.endpoint()?;
    let birth = Uuid::parse_str(&intent.birth).map_err(io::Error::other)?;
    let gate = Arc::new(Gate {
        secret: load(&dir.join("secret"))?,
        me: startup.process,
        detached: Mutex::new(None),
        handoffs: AtomicU64::new(0),
        intent,
        dir,
    });
    // Before there is anything to end. Where it cannot be watched there is no
    // seat: it would outlive its login.
    let ending = Arc::new(Ending::default());
    let _watch = match login {
        None => None,
        Some(login) => {
            let watch = login
                .map_err(|e| e.to_string())
                .and_then(|login| watch_login(&login, &gate, &ending));
            Some(watch.map_err(|why| {
                let _ = save(&gate.dir.join(NOT_STARTED), &why);
                io::Error::other(why)
            })?)
        }
    };
    // All places are taken before there is a PTY, or there will be none: a
    // seat whose output nobody can fetch must not start.
    let mut channels = Some((
        transport::Listener::bind(Endpoint::Output(birth))?,
        transport::Listener::bind(Endpoint::Typing(birth)).inspect_err(|_| {
            #[cfg(unix)]
            transport::cleanup(Endpoint::Output(birth));
        })?,
    ));
    let requests = transport::Listener::bind(endpoint).inspect_err(|_| {
        #[cfg(unix)]
        {
            transport::cleanup(Endpoint::Output(birth));
            transport::cleanup(Endpoint::Typing(birth));
        }
    })?;
    // If the initiating host disappears before sending Start, there is
    // no PTY to retain. Once Start is accepted, host absence has no limit.
    let (started, pending) = mpsc::sync_channel(0);
    thread::Builder::new()
        .name("holder-bootstrap".into())
        .spawn(move || {
            if matches!(
                pending.recv_timeout(spawn::RELAY_TIMEOUT * 2),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                #[cfg(unix)]
                {
                    transport::cleanup(endpoint);
                    transport::cleanup(Endpoint::Output(birth));
                    transport::cleanup(Endpoint::Typing(birth));
                }
                std::process::exit(1);
            }
        })?;
    // (Never locked while a host is waited for: the end by a request on disk
    // does not depend on one.)
    let seat: Arc<Mutex<Option<Seat>>> = Arc::default();
    let mut unsaid = None;
    requests.serve(|link, peer| {
        let mut finished = false;
        let mut exchange = || -> io::Result<()> {
            let request: Request = receive(link)?;
            gate.admit(&request, peer)?;
            // A candidate proves its identity but never acquires a write
            // generation. In particular do not ask the seat for its status
            // (it can consume the exit) or dispatch a writer action.
            if let Action::Query { seat: id } = &request.action {
                require(id == &gate.intent.seat, "wrong seat")?;
                let (bytes, more) = seat
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|active| (active.bytes.load(Ordering::Relaxed), active.kept.more()))
                    .ok_or_else(|| io::Error::other("no active PTY"))?;
                query::reply(link, &request, bytes, more)?;
                return link.read_exact(&mut [0]);
            }
            gate.current(&request.generation)?;
            if matches!(request.action, Action::Detach) {
                let kept = seat.lock().unwrap().as_ref().map(|s| s.kept.clone());
                gate.detach(request.generation.clone(), kept.as_deref())?;
            }
            if let Action::Start(spec, keep) = &request.action {
                require(
                    seat.lock().unwrap().is_none() && gate.intent.host == request.generation.host,
                    "duplicate launch",
                )?;
                // Disarm before spawning. A failed spawn ends this attempt,
                // leaving the reservation for inspection instead of retrying.
                finished = true;
                started.send(()).map_err(io::Error::other)?;
                let (output, typing) = channels
                    .take()
                    .ok_or_else(|| io::Error::other("no channels"))?;
                let not_started = |e: &io::Error| drop(save(&gate.dir.join(NOT_STARTED), &e.to_string()));
                // (Before the program: one that nobody watches must not start.)
                reclaim::watch(gate.clone(), birth, seat.clone()).inspect_err(not_started)?;
                // For a host that has to do without its holder.
                save(&gate.dir.join(left::SHELL), &Option::<ProcessId>::None)?;
                #[cfg(all(feature = "supervisor-lab", debug_assertions))]
                fixture::slow(&gate.intent.area, "slow-start");
                let mut live = Seat::start(spec.clone(), birth, *keep, &gate, typing, &ending).inspect_err(not_started)?;
                let served = save(&gate.dir.join(left::SHELL), &Some(live.shell))
                    .and_then(|()| stream::serve(gate.clone(), output, live.kept.clone()));
                if let Err(e) = served {
                    live.end()?;
                    not_started(&e);
                    return Err(e);
                }
                *seat.lock().unwrap() = Some(live);
                finished = false;
            }
            let stop = matches!(request.action, Action::Stop);
            let (reply, payload) = {
                let mut seat = seat.lock().unwrap();
                // (Without a program there is nothing to stay for.)
                finished = stop && seat.is_none();
                let done = seat
                    .as_mut()
                    .ok_or_else(|| io::Error::other("no active PTY"))?
                    .act(request.action, &gate.intent.birth, request.generation.host, request.aside)?;
                // (Where something of it still runs it is asked again.)
                if stop && done.0.done {
                    // Nothing is left to be asked for after this: the process
                    // ends, and leaves its word behind as soon as it can.
                    let live = seat.take().unwrap();
                    let others = done.0.why.clone();
                    let word = reclaim::word(&live, Reason::Asked, Outcome::Reclaimed, others);
                    drop(live);
                    finished = true;
                    if let Err(e) = save(&gate.dir.join(FINISHED), &done.0.status) {
                        unsaid = Some((done.0.status, word));
                        return Err(e);
                    }
                    // (For a quit. If it fails the host sees for itself that
                    // the seat is over.)
                    let _ = shutdown::reclaimed(&gate.intent.area, birth, &word);
                }
                done
            };
            send(link, &reply)?;
            link.write_all(&payload)?;
            // A named pipe disconnect discards unread bytes.
            link.read_exact(&mut [0])
        };
        let _ = exchange();
        finished
    });
    if let Some((status, word)) = unsaid {
        reclaim::say(&gate, birth, Some(&status), Some(&word));
    }
    reclaim::leave(birth);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BT-005 FR-19: a host is told once, and whoever was there does not count
    /// as away, whether it followed or not.
    #[test]
    fn only_the_time_without_any_host_is_told() {
        let host = |pid| ProcessId { pid, created: 1 };
        let mut alone = Alone {
            since: Some(SystemTime::now()),
            ..Default::default()
        };
        assert!(alone.tell(host(1)).is_some());
        assert!(alone.tell(host(1)).is_none());
        let first = alone.follows(host(1));
        assert!(alone.tell(host(1)).is_none());
        // Another connection of the same host.
        let second = alone.follows(host(1));
        alone.leaves(first);
        assert!(alone.since.is_none());
        alone.leaves(second);
        // It only holds the tab, and is lost too.
        assert!(alone.tell(host(2)).is_some());
        assert!(alone.tell(host(3)).is_none());
        // The next one is there before it is noticed that the last has gone.
        let last = alone.follows(host(3));
        assert!(alone.tell(host(4)).is_some());
        alone.leaves(last);
        assert!(alone.tell(host(5)).is_none());
    }

    /// It ends when it is asked for the second time, but for two of another
    /// user.
    fn stubborn() -> (PathBuf, mpsc::Sender<()>, Seat) {
        let dir = env::temp_dir().join(format!("bt-seat-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let (tx, exit) = mpsc::channel();
        let asked = AtomicU64::new(0);
        let seat = Seat {
            end_all: Arc::new(Mutex::new(Box::new(move || match asked.fetch_add(1, Ordering::Relaxed) {
                0 => Err(io::Error::other(pty::StillRuns(vec![std::process::id()]))),
                1 => Ok(vec![8, 9]),
                _ => Ok(vec![]), // (it was asked before)
            }))),
            shell: ProcessId::current(),
            bytes: Arc::default(),
            kept: Arc::new(Kept {
                output: Mutex::new(Output::new([0; 16], 0, LIMITS, Keep::Memory)),
                grown: Condvar::new(),
                files: files::Files::new(&dir),
                alone: Mutex::default(),
            }),
            exit,
            exited: false,
            dir: dir.clone(),
            others: None,
        };
        (dir, tx, seat)
    }

    /// BT-003 FR-90: it may be asked again, and the seat is not given up.
    #[test]
    fn a_seat_whose_program_does_not_end_says_so() {
        let (dir, tx, mut seat) = stubborn();
        let (reply, _) = seat.act(Action::Stop, "birth", ProcessId::current(), false).unwrap();
        assert!(!reply.done && !reply.status.exited);
        let said = ended("a1000001", &reply).unwrap_err();
        assert!(said.to_string().ends_with(&format!("PID {}", std::process::id())), "{said}");
        // For a host that finds this holder gone.
        let running: Vec<ProcessId> = load(&dir.join(left::RUNNING)).unwrap();
        assert_eq!(running, [ProcessId::current()]);
        tx.send(()).unwrap();
        // (Of a tab that is closed: End, and then Stop.)
        let (reply, _) = seat.act(Action::End, "birth", ProcessId::current(), false).unwrap();
        assert!(reply.done && reply.why.is_some());
        let (reply, _) = seat.act(Action::Stop, "birth", ProcessId::current(), false).unwrap();
        assert!(reply.done && reply.status.exited);
        let said = reply.why.as_deref().unwrap();
        assert!(said.starts_with("PID 8, 9 of another user"), "{said}");
        ended("a1000001", &reply).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The same where the end of every terminal is asked for (BT-005 FR-21):
    /// what is on record is what is the case, first and last.
    #[test]
    fn a_quit_does_not_give_up_a_seat_whose_program_does_not_end() {
        use super::super::shutdown::{Seat as End, Target};
        let (dir, tx, seat) = stubborn();
        fs::create_dir(dir.join(super::super::STATE)).unwrap();
        let (birth, me) = (Uuid::new_v4(), ProcessId::current());
        let target = Target { seat: "a1000001".into(), birth, holder: me };
        let request = shutdown::accept(&dir, Uuid::new_v4(), vec![target]).unwrap().remove(0);
        let gate = Gate {
            dir: dir.clone(),
            intent: Intent {
                area: dir.clone(),
                seat: "a1000001".into(),
                birth: birth.to_string(),
                host: me,
                boot: [0; 16],
                slot: String::new(),
                launcher: None,
                digest: String::new(),
                version: String::new(),
                protocol: PROTOCOL,
                args: vec![],
                watch_login: false,
            },
            secret: String::new(),
            me,
            detached: Mutex::default(),
            handoffs: AtomicU64::default(),
        };
        let mut seat = Some(seat);
        let mut turn = || reclaim::try_out(&gate, birth, &mut seat, Reason::Saved);
        let known = || shutdown::standing(&dir, &request).seats.remove(0).1;
        assert!(!turn());
        let End::Failed(first) = known() else { panic!("{:?}", known()) };
        let why = pty::StillRuns(vec![me.pid]).to_string();
        assert_eq!(first.outcome, Outcome::Unconfirmed(why));
        assert!(!dir.join(FINISHED).exists());
        tx.send(()).unwrap();
        assert!(turn());
        // (This process, which stands for the holder, goes on.)
        let End::Ending(last) = known() else { panic!("{:?}", known()) };
        assert_eq!(last.outcome, Outcome::Reclaimed);
        assert_eq!(last.others.as_deref(), Some("PID 8, 9 of another user was not ended"));
        assert!(dir.join(FINISHED).exists() && !turn());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_writer_notes_itself_from_several_threads_at_once() {
        let dir = env::temp_dir().join(format!("bt-owner-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        for round in 0..100 {
            let writer = Generation { host: ProcessId::current(), nonce: round.to_string() };
            assert!(note_owner(&dir, &writer, false).is_err());
            let start = std::sync::Barrier::new(4);
            thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        start.wait();
                        note_owner(&dir, &writer, true).unwrap();
                    });
                }
            });
            note_owner(&dir, &writer, false).unwrap();
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        // Another seat does not wait for this one.
        let (here, there) = (dir.join("generation"), dir.join("other"));
        let _writing = OneWrites::to(&here);
        let (tell, done) = mpsc::channel();
        thread::spawn(move || {
            drop(OneWrites::to(&there));
            tell.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(10)).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stream_ends_with_the_writer_it_belongs_to_however_many_follow() {
        let dir = env::temp_dir().join(format!("bt-gate-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let me = ProcessId::current();
        let writer = |nonce: &str| Generation {
            host: me,
            nonce: nonce.into(),
        };
        let gate = Gate {
            dir: dir.clone(),
            intent: Intent {
                area: dir.clone(),
                seat: "a1000001".into(),
                birth: Uuid::new_v4().to_string(),
                host: me,
                boot: [0; 16],
                slot: "a".into(),
                launcher: None,
                digest: "0".repeat(64),
                version: "0".into(),
                protocol: PROTOCOL,
                args: vec![],
                watch_login: false,
            },
            secret: String::new(),
            me,
            detached: Mutex::new(None),
            handoffs: AtomicU64::new(0),
        };
        let first = gate.attached(&writer("first")).unwrap();
        assert_eq!(gate.attached(&writer("first")).unwrap(), first);
        gate.detach(writer("first"), None).unwrap();
        assert!(gate.attached(&writer("first")).is_err());
        assert_ne!(gate.attached(&writer("second")).unwrap(), first);
        gate.detach(writer("second"), None).unwrap();
        assert!(gate
            .attached(&writer("first"))
            .is_ok_and(|time| time != first));
        assert!(gate.current(&writer("first")).is_err());
        // It could not be written: the writer still has the seat, and opens
        // its stream again.
        fs::remove_file(dir.join("generation")).unwrap();
        fs::create_dir_all(dir.join("generation").join("in the way")).unwrap();
        let third = gate.attached(&writer("third")).unwrap();
        gate.detach(writer("third"), None).unwrap_err();
        assert_ne!(gate.attached(&writer("third")).unwrap(), third);
        fs::remove_dir_all(&dir).unwrap();
    }
}
