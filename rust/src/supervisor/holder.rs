//! Per-seat holder lifecycle (BT-001 FR-14/15, #330). Not wired into
//! session creation or restore. Only the instrumented driver exercises
//! this boundary until product acceptance. No output store or image parser.
use super::Writer;
use crate::{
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
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;
pub mod transport;
use transport::Endpoint;
#[cfg(all(feature = "supervisor-lab", debug_assertions))]
mod fixture;
mod handoff;
pub(super) use handoff::Ownership;
mod placement;
pub mod query;
#[cfg(all(feature = "supervisor-lab", debug_assertions))]
pub use fixture::{
    answer_fixture, check_fixture_trial, committed_update, fixture_target, observe_update,
    quit_update, resume_update, surrender_update,
};

// v2 requires acknowledged detach and stable writer generations.
const PROTOCOL: u32 = 2;
const PROBE: &str = "--holder-capabilities";
const RUN: &str = "--seat-holder";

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
    slot: String,
    launcher: Option<String>,
    digest: String,
    version: String,
    protocol: u32,
    args: Vec<String>,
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
    Start(SpawnSpec),
    Inspect,
    Detach,
    Query { seat: String },
    Stop,
}
#[derive(Serialize, Deserialize, PartialEq)]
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
}
#[derive(Serialize, Deserialize, Debug)]
pub struct Status {
    pub holder: ProcessId,
    pub shell: ProcessId,
    pub birth: String,
    pub bytes: u64,
    pub exited: bool,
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
        let (root, _) = placement::confirmed()?;
        let epoch = writer.ownership.lock().unwrap().current()?;
        Ok(Self {
            writer,
            epoch,
            area,
            install: root,
        })
    }
    pub fn start(&self, seat: &str, birth: Uuid, spec: SpawnSpec) -> io::Result<Status> {
        let _owner = self.active()?;
        let dir = seat_dir(self.area, seat)?;
        placement::launch(&self.install, &dir, self.area, seat, birth)?;
        self.request(&dir, &load(&dir.join("intent"))?, Action::Start(spec))
    }
    pub fn reconnect(&self, seat: &str) -> io::Result<Status> {
        let _owner = self.active()?;
        let dir = seat_dir(self.area, seat)?;
        self.request(&dir, &load(&dir.join("intent"))?, Action::Inspect)
    }
    pub fn stop(&self, seat: &str, birth: &str) -> io::Result<Status> {
        let _owner = self.active()?;
        let dir = seat_dir(self.area, seat)?;
        if let Some(done) = placement::resume(&self.install, self.area, seat, birth)? {
            return Ok(done);
        }
        let intent: Intent = load(&dir.join("intent"))?;
        intent.check(&dir)?;
        require(intent.birth == birth, "seat was replaced")?;
        let holder = identity(&dir)?;
        if !dir.join("finished").try_exists()? {
            self.request(&dir, &intent, Action::Stop)?;
        }
        let done: Status = load(&dir.join("finished"))?;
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
        intent.check(dir)?;
        let holder = identity(dir)?;
        let deadline = Instant::now() + spawn::RELAY_TIMEOUT;
        let mut link = loop {
            require(holder.is_running(), "holder unavailable")?;
            match transport::connect(intent.endpoint()?, holder.pid) {
                Ok(link) => break link,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                Err(e) => return Err(e),
            }
        };
        let generation = Generation {
            host: ProcessId::current(),
            nonce: self.epoch.to_string(),
        };
        if matches!(action, Action::Detach) {
            require(
                load::<Generation>(&dir.join("generation"))? == generation,
                "not the current owner",
            )?;
        } else {
            save(&dir.join("generation"), &generation)?;
        }
        let req = Request {
            generation,
            holder,
            area: self.area.to_owned(),
            birth: intent.birth.clone(),
            protocol: PROTOCOL,
            secret: load(&dir.join("secret"))?,
            action,
        };
        send(&mut link, &req)?;
        let status: Status = receive(&mut link)?;
        before_ack()?;
        link.write_all(&[1])?;
        require(
            status.holder == holder && status.birth == req.birth,
            "wrong holder response",
        )?;
        Ok(status)
    }
}
fn identity(dir: &Path) -> io::Result<ProcessId> {
    let result: spawn::RelayResult = load(&dir.join("result"))?;
    result
        .started
        .filter(|id| id.created != 0)
        .ok_or_else(|| io::Error::other("unconfirmed holder identity"))
}

struct Seat {
    pty: Box<dyn pty::Pty>,
    shell: ProcessId,
    bytes: Arc<AtomicU64>,
    exit: mpsc::Receiver<()>,
    exited: bool,
}
impl Seat {
    fn start(spec: SpawnSpec) -> io::Result<Self> {
        let bytes = Arc::new(AtomicU64::new(0));
        let count = bytes.clone();
        let (tx, exit) = mpsc::channel();
        let sink: pty::EventSink = Box::new(move |event| match event {
            PtyEvent::Output(data) => {
                count.fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            PtyEvent::Exited => {
                let _ = tx.send(());
            }
        });
        #[cfg(windows)]
        let pty = pty::conpty::retained(&spec, sink)?;
        #[cfg(unix)]
        let pty = pty::native_backend().spawn(&spec, sink)?;
        let pid = pty.pid();
        let shell = ProcessId {
            pid,
            created: created_at(pid).ok_or_else(|| io::Error::other("unknown shell identity"))?,
        };
        Ok(Self {
            pty,
            shell,
            bytes,
            exit,
            exited: false,
        })
    }
    fn report(&mut self, birth: &str, stop: bool) -> io::Result<Status> {
        self.exited |= self.exit.try_recv().is_ok();
        if stop {
            self.pty.kill();
            self.pty.end_handle()();
            if !self.exited {
                self.exit.recv().map_err(io::Error::other)?;
                self.exited = true;
            }
        }
        Ok(Status {
            holder: ProcessId::current(),
            shell: self.shell,
            birth: birth.to_owned(),
            bytes: self.bytes.load(Ordering::Relaxed),
            exited: self.exited,
        })
    }
}

/// Entry for the verified, out-of-slot copy. Never pass the PTY command
/// or environment to the relay, persist it, or echo it into diagnostics.
pub fn run() -> io::Result<()> {
    let startup = spawn::SelfRecord::take();
    let dir = env::current_dir()?.canonicalize()?;
    let intent: Intent = load(&dir.join("intent"))?;
    intent.check(&dir)?;
    let exe = env::current_exe()?;
    placement::verify_launch(&intent, &exe)?;
    save(
        &dir.join("startup"),
        &json!({"process":startup.process,"parent":startup.parent_pid,
        "exe":exe,"slot":intent.slot,"launcher":intent.launcher,"job":startup.job,"console":startup.has_console,
        "group":startup.process_group,"session":startup.session,"birth":intent.birth}),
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
    let secret: String = load(&dir.join("secret"))?;
    let endpoint = intent.endpoint()?;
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
                transport::cleanup(endpoint);
                std::process::exit(1);
            }
        })?;
    let mut seat: Option<Seat> = None;
    let result = transport::serve(endpoint, |link, peer| {
        let mut finished = false;
        let mut exchange = || -> io::Result<()> {
            let request: Request = receive(link)?;
            require(
                request.protocol == PROTOCOL
                    && request.secret == secret
                    && request.area == intent.area
                    && request.birth == intent.birth
                    && request.holder == startup.process
                    && request.generation.host.pid == peer
                    && request.generation.host.is_running()
                    && identity(&dir)? == startup.process,
                "stale or unauthorized connection",
            )?;
            // A candidate proves its identity but never acquires a write
            // generation. In particular do not poll Seat::report (it can
            // consume the exit notification) or dispatch a writer action.
            if let Action::Query { seat: id } = &request.action {
                require(id == &intent.seat, "wrong seat")?;
                let active = seat
                    .as_ref()
                    .ok_or_else(|| io::Error::other("no active PTY"))?;
                query::reply(link, &request, active.bytes.load(Ordering::Relaxed))?;
                return link.read_exact(&mut [0]);
            }
            require(
                request.generation == load(&dir.join("generation"))?,
                "stale writer",
            )?;
            if matches!(request.action, Action::Detach) {
                // Fence delayed messages before acknowledging the handoff.
                // The read-only query path intentionally accepts no owner.
                save(&dir.join("generation"), &Option::<Generation>::None)?;
            }
            let stop = matches!(request.action, Action::Stop);
            if let Action::Start(spec) = request.action {
                require(
                    seat.is_none() && intent.host == request.generation.host,
                    "duplicate launch",
                )?;
                // Disarm before spawning. A failed spawn ends this attempt,
                // leaving the reservation for inspection instead of retrying.
                finished = true;
                started.send(()).map_err(io::Error::other)?;
                seat = Some(Seat::start(spec)?);
                finished = false;
            }
            let status = seat
                .as_mut()
                .ok_or_else(|| io::Error::other("no active PTY"))?
                .report(&intent.birth, stop)?;
            if stop {
                drop(seat.take());
                save(&dir.join("finished"), &status)?;
                finished = true;
            }
            send(link, &status)?;
            // A named pipe disconnect discards unread bytes.
            link.read_exact(&mut [0])
        };
        let _ = exchange();
        finished
    });
    #[cfg(unix)]
    transport::cleanup(endpoint);
    result
}
