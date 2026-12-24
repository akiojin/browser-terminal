//! The terminals of a host whose PTYs a holder keeps (BT-001 FR-14): the
//! holder's controller as the [`PtyBackend`] that the coordinator knows.
//! Per seat one thread follows the output, and one makes the requests that
//! may take long, so that a seat that does not answer keeps nobody else
//! waiting. What is typed goes over the seat's own connection (`Typing`), on
//! the thread that every PTY has for it.
use super::holder::{left::Now, Controller, Typing};
use super::{identity, output::Keep, replay::Point, Writer, RECORDS, STATE};
use crate::image::Image;
use crate::pty::{
    CwdReader, EndHandle, EventSink, Identity, KillHandle, Left, LeftNow, Pty, PtyBackend,
    PtyEvent, Retained, SpawnSpec, NOT_INHERITED,
};
use crate::session_lock::Lock;
use crate::update::process::ProcessId;
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Between two attempts at a request that failed: it doubles up to `LATEST`.
const AGAIN: Duration = Duration::from_millis(500);
const LATEST: Duration = Duration::from_secs(8);
/// How long a new shell may wait for the end of the one before in its tab, on
/// the caller's thread. Where that can take longer, the caller waits first
/// (`await_gone`).
const MAKE_WAY: Duration = Duration::from_secs(2);
/// How long a host that ends waits for its seats to be gone.
const SETTLE: Duration = Duration::from_secs(15);

type Seats = Mutex<HashMap<String, Arc<Seat>>>;

struct Host {
    writer: Arc<Writer>,
    /// Those that are not gone.
    seats: Seats,
    records: PathBuf,
    area: [u8; 16],
    boot: [u8; 16],
}
impl Host {
    fn controller(&self) -> io::Result<Controller<'_>> {
        Controller::new(&self.writer)
    }
}

pub struct Backend {
    writer: Arc<Writer>,
    /// A trial has the data directory only once it is confirmed.
    host: OnceLock<Arc<Host>>,
    keep: Mutex<Keep>,
}

enum Op {
    Saved(u64, u64),
    Lock(Option<Lock>),
    End,
    Release,
}

struct Seat {
    host: Arc<Host>,
    id: String,
    birth: Uuid,
    holder: ProcessId,
    shell: ProcessId,
    ops: mpsc::Sender<Op>,
    /// A tab of this host has it. (One that was left and could not be gone
    /// on with is not touched when this host ends.)
    taken: AtomicBool,
    released: AtomicBool,
    gone: Mutex<bool>,
    changed: Condvar,
}

/// A line of the log, once for as long as it stays the same.
#[derive(Default)]
struct Said(String);
impl Said {
    fn say(&mut self, seat: &str, what: impl std::fmt::Display) {
        let line = format!("terminal {seat}: {what}");
        if self.0 != line {
            eprintln!("{line}");
            self.0 = line;
        }
    }
}

impl Backend {
    pub fn new(writer: Arc<Writer>, keep: Keep) -> Self {
        Self {
            writer,
            host: OnceLock::new(),
            keep: Mutex::new(keep),
        }
    }

    /// Fails where a seat could not be told apart after a restart: then
    /// nothing may be kept.
    fn host(&self) -> io::Result<&Arc<Host>> {
        if let Some(host) = self.host.get() {
            return Ok(host);
        }
        let area = self
            .writer
            .area()
            .ok_or_else(|| io::Error::other("writer required"))?;
        let host = Host {
            records: area.join(STATE).join(RECORDS),
            area: identity::area(area),
            boot: identity::boot()?,
            writer: self.writer.clone(),
            seats: Mutex::default(),
        };
        Ok(self.host.get_or_init(|| Arc::new(host)))
    }
}

/// As a shell of this process would have it: a holder has only the few
/// variables that it needs itself.
fn with_environment(spec: &SpawnSpec) -> SpawnSpec {
    let mut spec = spec.clone();
    let own = std::env::vars_os().filter_map(|(name, value)| {
        let (name, value) = (name.into_string().ok()?, value.into_string().ok()?);
        (!NOT_INHERITED.contains(&name.as_str())).then_some((name, value))
    });
    spec.env = own.chain(std::mem::take(&mut spec.env)).collect();
    spec
}

impl PtyBackend for Backend {
    fn spawn(&self, spec: &SpawnSpec, sink: EventSink) -> io::Result<Box<dyn Pty>> {
        let _ = (spec, sink);
        Err(io::Error::other("a kept terminal needs a seat"))
    }

    fn spawn_seat(
        &self,
        id: &str,
        birth: Uuid,
        spec: &SpawnSpec,
        sink: EventSink,
    ) -> io::Result<Box<dyn Pty>> {
        let host = self.host()?;
        // A shell that is started again in its tab: the one before is over.
        let before = host.seats.lock().unwrap().get(id).cloned();
        if before.is_some_and(|seat| !seat.leave(MAKE_WAY)) {
            return Err(io::Error::other("the terminal before it is still there"));
        }
        let controller = host.controller()?;
        let keep = *self.keep.lock().unwrap();
        let status = controller.start(id, birth, with_environment(spec), keep)?;
        let (ops, rx) = mpsc::channel();
        let seat = Arc::new(Seat {
            host: host.clone(),
            id: id.to_owned(),
            birth,
            holder: status.holder,
            shell: status.shell,
            ops,
            taken: AtomicBool::new(true),
            released: AtomicBool::new(false),
            gone: Mutex::new(false),
            changed: Condvar::new(),
        });
        host.seats
            .lock()
            .unwrap()
            .insert(id.to_owned(), seat.clone());
        let served = (|| {
            seat.control(rx)?;
            let typing = controller.typing(id)?;
            seat.follow_from(None, sink)?;
            Ok(typing)
        })();
        match served {
            Ok(typing) => Ok(Box::new(Kept {
                seat,
                typing: Some(typing),
            })),
            Err(e) => {
                // Nobody has seen anything of it.
                seat.release();
                if seat.ops.send(Op::Release).is_err() {
                    let _ = seat.stop(); // (no thread to do it)
                }
                Err(e)
            }
        }
    }

    fn left(&self) -> io::Result<Vec<Left>> {
        let host = self.host()?;
        let found = host.controller()?.left()?;
        // Of a seat that is gone the record says nothing any more.
        let births: Vec<_> = found.iter().filter_map(|f| f.birth).collect();
        for entry in std::fs::read_dir(&host.records).into_iter().flatten() {
            let path = entry?.path();
            let birth = path.file_stem().and_then(|s| s.to_str()?.parse().ok());
            let gone = |f: &super::holder::left::Found| matches!(f.now, Now::Gone);
            if birth.is_some_and(|birth: Uuid| {
                !births.contains(&birth) || found.iter().any(|f| f.birth == Some(birth) && gone(f))
            }) {
                let _ = std::fs::remove_file(path);
            }
        }
        let _ = std::fs::remove_dir(&host.records);
        let _ = std::fs::remove_dir(host.records.parent().unwrap());
        let left = found.into_iter().map(|found| {
            let now = match (found.now, found.birth) {
                (Now::Gone, _) => LeftNow::Gone,
                (Now::Here(status), Some(birth)) => {
                    let (ops, rx) = mpsc::channel();
                    let seat = Arc::new(Seat {
                        host: host.clone(),
                        id: found.seat.clone(),
                        birth,
                        holder: status.holder,
                        shell: status.shell,
                        ops,
                        taken: AtomicBool::new(false),
                        released: AtomicBool::new(false),
                        gone: Mutex::new(false),
                        changed: Condvar::new(),
                    });
                    seat.control(rx)?;
                    let mut seats = host.seats.lock().unwrap();
                    seats.insert(found.seat.clone(), seat.clone());
                    LeftNow::Here(seat)
                }
                (Now::Here(_), None) => LeftNow::Unsure("it has no identity".into()),
                (Now::Unsure(why), _) => LeftNow::Unsure(why),
            };
            Ok(Left {
                id: found.seat,
                now,
            })
        });
        left.collect()
    }

    fn resume(&self, id: &str, from: Point, sink: EventSink) -> io::Result<Box<dyn Pty>> {
        let seat = self.host()?.seats.lock().unwrap().get(id).cloned();
        let seat = seat.ok_or_else(|| io::Error::other("nothing was left"))?;
        let controller = seat.host.controller()?;
        controller.keep(id, *self.keep.lock().unwrap())?;
        // (After the end of its program there is nothing to type to.)
        let typing = controller.typing(id).ok();
        seat.follow_from(Some(from), sink)?;
        seat.taken.store(true, Ordering::Relaxed);
        Ok(Box::new(Kept { seat, typing }))
    }

    fn settle(&self) {
        let Some(host) = self.host.get() else { return };
        let mut seats: Vec<_> = host.seats.lock().unwrap().values().cloned().collect();
        seats.retain(|seat| seat.taken.load(Ordering::Relaxed) || seat.released());
        seats.iter().for_each(|seat| seat.release());
        let until = Instant::now() + SETTLE;
        for seat in seats {
            if !seat.gone_within(until.saturating_duration_since(Instant::now())) {
                eprintln!("terminal {}: its end could not be confirmed", seat.id);
            }
        }
    }

    fn pause_saving(&self) {
        *self.keep.lock().unwrap() = Keep::Paused;
    }
}

impl Seat {
    fn gone_within(&self, limit: Duration) -> bool {
        let gone = self.gone.lock().unwrap();
        *self
            .changed
            .wait_timeout_while(gone, limit, |gone| !*gone)
            .unwrap()
            .0
    }
    fn leave(&self, limit: Duration) -> bool {
        self.release();
        self.gone_within(limit)
    }

    fn control(self: &Arc<Self>, ops: mpsc::Receiver<Op>) -> io::Result<()> {
        let seat = self.clone();
        thread::Builder::new()
            .name(format!("seat-{}", self.id))
            .spawn(move || seat.serve(&ops))
            .map(drop)
    }

    /// Returns when the holder has accepted the place.
    fn follow_from(self: &Arc<Self>, from: Option<Point>, sink: EventSink) -> io::Result<()> {
        let seat = self.clone();
        let (tell, accepted) = mpsc::channel();
        thread::Builder::new()
            .name(format!("seat-output-{}", self.id))
            .spawn(move || seat.follow(from, &sink, &tell))?;
        match accepted.recv() {
            Ok(answer) => answer,
            Err(_) => Err(io::Error::other("the output is not followed")),
        }
    }

    fn serve(&self, ops: &mpsc::Receiver<Op>) {
        // The last place that was saved, until the holder has been told.
        let mut saved = None;
        let mut leaving = false;
        let mut pause = AGAIN;
        let mut said = Said::default();
        loop {
            let op = if saved.is_some() || leaving {
                match ops.recv_timeout(pause) {
                    Ok(op) => Some(op),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match ops.recv() {
                    Ok(op) => Some(op),
                    Err(_) => return,
                }
            };
            match op {
                None => pause = (pause * 2).min(LATEST),
                Some(Op::Saved(raw, out)) => {
                    pause = AGAIN;
                    saved = Some((raw, out));
                }
                Some(Op::Lock(lock)) => {
                    let kept = self
                        .host
                        .controller()
                        .and_then(|c| c.keep_lock(&self.id, self.birth, &lock));
                    if let Err(e) = kept {
                        said.say(&self.id, format!("its lock was not kept: {e}"));
                    }
                    continue;
                }
                Some(Op::End) => {
                    let _ = self.host.controller().and_then(|c| c.end(&self.id));
                    continue;
                }
                Some(Op::Release) => {
                    pause = AGAIN;
                    leaving = true;
                }
            }
            if leaving {
                // (Nothing else matters to its holder then.)
                match self.stop() {
                    Ok(()) => return,
                    Err(e) => said.say(&self.id, format!("it is not gone yet: {e}")),
                }
            } else if let Some((raw, out)) = saved {
                // (An answer of `false` is one too: it is behind already.)
                let told = self
                    .host
                    .controller()
                    .and_then(|c| c.saved(&self.id, raw, out));
                if told.is_ok() || !self.holder.is_running() {
                    saved = None;
                }
            }
        }
    }

    fn stop(&self) -> io::Result<()> {
        let controller = self.host.controller()?;
        if let Err(e) = controller.stop(&self.id, &self.birth.to_string()) {
            // It may have been killed: nobody else ends its program then.
            if self.holder.is_running() {
                return Err(e);
            }
            controller.clear(&self.id)?;
        }
        let records = &self.host.records;
        let _ = std::fs::remove_file(records.join(format!("{}.json", self.birth)));
        // (Both only if they are empty. The directory of the records is made
        // again for the next one.)
        let _ = std::fs::remove_dir(records);
        controller.tidy();
        self.host.seats.lock().unwrap().remove(&self.id);
        *self.gone.lock().unwrap() = true;
        self.changed.notify_all();
        Ok(())
    }

    fn follow(
        &self,
        mut place: Option<Point>,
        sink: &EventSink,
        first: &mpsc::Sender<io::Result<()>>,
    ) {
        let mut accepted = false;
        let mut said = Said::default();
        loop {
            let ended = (|| -> io::Result<bool> {
                let controller = self.host.controller()?;
                let mut stream = controller
                    .follow(&self.id, place.clone())?
                    .ok_or_else(|| io::Error::other("the place is not known"))?;
                if !std::mem::replace(&mut accepted, true) {
                    let _ = first.send(Ok(()));
                }
                loop {
                    let message = stream.next()?;
                    if let Some(chunk) = message.chunk {
                        place = Some(chunk.after.clone());
                        sink(PtyEvent::Kept(Box::new(chunk)));
                    }
                    if message.over {
                        return Ok(true);
                    }
                }
            })();
            if !accepted {
                let _ = first.send(ended.map(drop));
                return;
            }
            // An error: the holder was not answered in time, or it is on its
            // way to another host. Its end is the end of the terminal.
            if matches!(ended, Ok(true)) || !self.holder.is_running() {
                sink(PtyEvent::Exited);
                return;
            }
            if let Err(e) = ended {
                said.say(&self.id, format!("its output is interrupted: {e}"));
            }
            thread::sleep(AGAIN);
        }
    }
}

impl Retained for Seat {
    fn identity(&self) -> Identity {
        Identity {
            area: self.host.area,
            boot: self.host.boot,
            holder: self.holder,
            birth: self.birth,
        }
    }
    fn records(&self) -> PathBuf {
        self.host.records.clone()
    }
    fn saved(&self, raw: u64, out: u64) {
        let _ = self.ops.send(Op::Saved(raw, out));
    }
    fn image(&self, id: u64) -> Option<Image> {
        let bytes = self.host.controller().ok()?.image(&self.id, id).ok()??;
        Image::read(id, bytes)
    }
    fn release(&self) {
        self.released.store(true, Ordering::Release);
        let _ = self.ops.send(Op::Release);
    }
    fn released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }
    fn await_gone(self: Arc<Self>, limit: Duration, tell: Box<dyn FnOnce(bool) + Send>) {
        thread::spawn(move || tell(self.gone_within(limit)));
    }
    fn locked(&self, lock: Option<Lock>) {
        let _ = self.ops.send(Op::Lock(lock));
    }
    fn lock(&self) -> io::Result<Option<Option<Lock>>> {
        self.host.controller()?.kept_lock(&self.id, self.birth)
    }
    fn origin(&self) -> io::Result<Point> {
        self.host.controller()?.origin(&self.id, self.birth)
    }
    fn witness(&self, raw: u64, out: u64) -> io::Result<Option<[u8; 32]>> {
        self.host.controller()?.witness(&self.id, raw, out)
    }
}

struct Kept {
    seat: Arc<Seat>,
    typing: Option<Typing>,
}
impl Kept {
    /// A connection that failed is not used again: what was sent on it may
    /// have arrived. The next key gets a new one.
    fn typing(&mut self, act: impl FnOnce(&mut Typing) -> io::Result<()>) -> io::Result<()> {
        let mut typing = match self.typing.take() {
            Some(typing) => typing,
            None => self.seat.host.controller()?.typing(&self.seat.id)?,
        };
        if let Err(e) = act(&mut typing) {
            if self.seat.holder.is_running() && !self.seat.released() {
                let id = &self.seat.id;
                eprintln!("terminal {id}: what was typed may not have arrived: {e}");
            }
            return Err(e);
        }
        self.typing = Some(typing);
        Ok(())
    }
}
impl Pty for Kept {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.typing(|typing| typing.write(data))
    }
    fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        self.typing(|typing| typing.resize(cols, rows))
    }
    fn kill(&mut self) {
        (self.kill_handle())();
    }
    fn kill_handle(&self) -> KillHandle {
        let ops = self.seat.ops.clone();
        Arc::new(move || drop(ops.send(Op::End)))
    }
    fn end_handle(&self) -> EndHandle {
        // (`settle` waits for all of them at once.)
        let seat = self.seat.clone();
        Arc::new(move || seat.release())
    }
    fn cwd_reader(&self) -> Option<CwdReader> {
        #[cfg(unix)]
        {
            let shell = self.seat.shell;
            Some(Arc::new(move || {
                let cwd = crate::pty::unix::process_cwd(shell.pid as libc::pid_t);
                cwd.filter(|_| shell.is_running())
            }))
        }
        #[cfg(not(unix))]
        None
    }
    fn pid(&self) -> u32 {
        self.seat.shell.pid
    }
    fn retained(&self) -> Option<Arc<dyn Retained>> {
        Some(self.seat.clone())
    }
}
