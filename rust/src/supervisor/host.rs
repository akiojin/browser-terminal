//! The terminals of a host whose PTYs a holder keeps (BT-001 FR-14): the
//! holder's controller as the [`PtyBackend`] that the coordinator knows.
//! Per seat one thread follows the output, and one makes the requests that
//! may take long, so that a seat that does not answer keeps nobody else
//! waiting. What is typed goes over the seat's own connection (`Typing`), on
//! the thread that every PTY has for it.
mod quit;
pub use quit::look_back;

use super::holder::{Controller, Status, Typing};
use super::shutdown::{Save, RECLAIM_WAIT};
use super::{identity, output::Keep, replay::Point, Writer, RECORDS, STATE};
use crate::image::Image;
use crate::pty::{
    CwdReader, EndHandle, EventSink, Identity, KillHandle, Pty, PtyBackend, PtyEvent, Retained,
    SpawnSpec, NOT_INHERITED,
};
use crate::update::{build, process::ProcessId};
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
/// How long the caller waits for a new shell. One that takes longer comes to
/// the open tab, or the tab hears that there is none.
const START: Duration = Duration::from_secs(2);

const NOBODY: ProcessId = ProcessId { pid: 0, created: 0 };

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
    quit: Mutex<Option<quit::Quit>>,
}

enum Op {
    Saved(u64, u64),
    End,
    Release,
}

struct Seat {
    host: Arc<Host>,
    id: String,
    birth: Uuid,
    /// Known once it has started.
    who: OnceLock<Status>,
    ops: mpsc::Sender<Op>,
    released: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// Whether the shell has started. `None`: not known yet.
    begun: Option<io::Result<()>>,
    /// Nobody waits for that any more: the tab is open.
    open: bool,
    gone: bool,
}

/// A line of the log, once for as long as it stays the same.
#[derive(Default)]
struct Said(String);
impl Said {
    fn say(&mut self, seat: &str, what: impl std::fmt::Display) {
        let line = format!("terminal {seat}: {what}");
        if self.0 != line {
            crate::log_warn!("{line}");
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
            quit: Mutex::default(),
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
        // (Said at once: another directory is tried then.)
        let there = std::fs::metadata(&spec.cwd)?.is_dir();
        if !there {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let keep = *self.keep.lock().unwrap();
        let (ops, rx) = mpsc::channel();
        let seat = Arc::new(Seat {
            host: host.clone(),
            id: id.to_owned(),
            birth,
            who: OnceLock::new(),
            ops,
            released: AtomicBool::new(false),
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        host.seats
            .lock()
            .unwrap()
            .insert(id.to_owned(), seat.clone());
        let (served, spec) = (seat.clone(), with_environment(spec));
        let run = move || {
            served.begin(spec, keep, sink);
            served.serve(&rx);
        };
        let run = thread::Builder::new().name(format!("seat-{id}")).spawn(run);
        if let Err(e) = run {
            host.seats.lock().unwrap().remove(id);
            return Err(e);
        }
        let state = seat.state.lock().unwrap();
        let waits = |state: &mut State| state.begun.is_none();
        let mut state = seat
            .changed
            .wait_timeout_while(state, START, waits)
            .unwrap()
            .0;
        if let Some(Err(_)) = state.begun {
            return state.begun.take().unwrap().map(|()| unreachable!());
        }
        state.open = true;
        drop(state);
        Ok(Box::new(Kept { seat, typing: None }))
    }

    fn quit(&self) -> bool {
        // (A trial has no data directory.)
        let Some(area) = self.writer.area() else {
            return false;
        };
        // (Also what an earlier host has left there.)
        let persist = *self.keep.lock().unwrap() != Keep::Memory;
        let begun = self
            .host()
            .and_then(|host| Ok(quit::Quit::begin(&host.controller()?, area, persist)));
        *self.quit.lock().unwrap() = Some(begun.unwrap_or_else(quit::Quit::refused));
        true
    }

    fn quit_saved(&self, how: Save) {
        if let (Some(area), Some(quit)) = (self.writer.area(), &mut *self.quit.lock().unwrap()) {
            quit.saved(area, how);
        }
    }

    fn settle(&self) -> Vec<String> {
        let quit = self.quit.lock().unwrap().take();
        let mut notes = vec![];
        let Some(host) = self.host.get() else {
            return quit.map_or(notes, quit::Quit::notes);
        };
        let seats: Vec<_> = host.seats.lock().unwrap().values().cloned().collect();
        seats.iter().for_each(|seat| seat.release());
        let until = Instant::now() + RECLAIM_WAIT;
        for seat in seats {
            if seat.gone_within(until.saturating_duration_since(Instant::now())) {
                build::die_at("quit:some-reclaimed");
            } else {
                notes.push(format!(
                    "terminal {}: its end could not be confirmed",
                    seat.id
                ));
            }
        }
        if let (Some(area), Some(quit)) = (self.writer.area(), quit) {
            notes.extend(match host.controller() {
                Ok(controller) => quit.end(&controller, area, until),
                Err(_) => quit.notes(),
            });
        }
        notes
    }

    fn pause_saving(&self) {
        *self.keep.lock().unwrap() = Keep::Paused;
    }
}

impl Seat {
    fn gone_within(&self, limit: Duration) -> bool {
        let state = self.state.lock().unwrap();
        self.changed
            .wait_timeout_while(state, limit, |state| !state.gone)
            .unwrap()
            .0
            .gone
    }
    fn leave(&self, limit: Duration) -> bool {
        self.release();
        self.gone_within(limit)
    }

    /// Its holder may be running, as far as is known.
    fn runs(&self) -> bool {
        self.who.get().is_some_and(|who| who.holder.is_running())
    }

    /// Starts the shell, however long that takes. The seat is known by then:
    /// whatever comes of it is let go with the seat.
    fn begin(self: &Arc<Self>, spec: SpawnSpec, keep: Keep, sink: EventSink) {
        let sink = Arc::new(sink);
        let begun = (|| {
            let controller = self.host.controller()?;
            let status = controller.start(&self.id, self.birth, spec, keep)?;
            let _ = self.who.set(status);
            let (seat, sink) = (self.clone(), sink.clone());
            thread::Builder::new()
                .name(format!("seat-output-{}", self.id))
                .spawn(move || seat.follow(&sink))
                .map(drop)
        })();
        let late = begun.as_ref().err().map(io::Error::to_string);
        if late.is_some() {
            self.release();
        }
        let mut state = self.state.lock().unwrap();
        state.begun = Some(begun);
        let open = state.open;
        drop(state);
        self.changed.notify_all();
        if let Some(why) = late.filter(|_| open) {
            sink(PtyEvent::NotStarted(why));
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
                if told.is_ok() || !self.runs() {
                    saved = None;
                }
            }
        }
    }

    fn stop(&self) -> io::Result<()> {
        let controller = self.host.controller()?;
        if let Err(e) = controller.stop(&self.id, &self.birth.to_string()) {
            // It may have been killed, or never have come: nobody else clears
            // up after it then.
            if self.runs() {
                return Err(e);
            }
            controller.clear(&self.id, self.birth)?;
        }
        let records = &self.host.records;
        let _ = std::fs::remove_file(records.join(format!("{}.json", self.birth)));
        // (Both only if they are empty. The directory of the records is made
        // again for the next one.)
        let _ = std::fs::remove_dir(records);
        controller.tidy();
        self.host.seats.lock().unwrap().remove(&self.id);
        self.state.lock().unwrap().gone = true;
        self.changed.notify_all();
        Ok(())
    }

    fn follow(&self, sink: &EventSink) {
        let mut place: Option<Point> = None;
        let mut said = Said::default();
        loop {
            let ended = (|| -> io::Result<bool> {
                let controller = self.host.controller()?;
                let mut stream = controller
                    .follow(&self.id, place.clone())?
                    .ok_or_else(|| io::Error::other("the place is not known"))?;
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
            // An error: the holder was not answered in time, or it is on its
            // way to another host. Its end is the end of the terminal.
            if matches!(ended, Ok(true)) || !self.runs() {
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
    fn id(&self) -> &str {
        &self.id
    }
    fn pid(&self) -> Option<u32> {
        self.who.get().map(|who| who.shell.pid)
    }
    fn identity(&self) -> Identity {
        Identity {
            area: self.host.area,
            boot: self.host.boot,
            // (Asked for with the first output, so it is known.)
            holder: self.who.get().map_or(NOBODY, |who| who.holder),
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
}

struct Kept {
    seat: Arc<Seat>,
    typing: Option<Typing>,
}
impl Kept {
    /// A connection that failed is not used again: what was sent on it may
    /// have arrived. The next key gets a new one.
    ///
    /// What is typed before the shell is there waits for it.
    fn typing(&mut self, act: impl FnOnce(&mut Typing) -> io::Result<()>) -> io::Result<()> {
        let mut typing = match self.typing.take() {
            Some(typing) => typing,
            None => {
                let state = self.seat.state.lock().unwrap();
                let waits = |state: &mut State| state.begun.is_none();
                drop(self.seat.changed.wait_while(state, waits).unwrap());
                self.seat.host.controller()?.typing(&self.seat.id)?
            }
        };
        if let Err(e) = act(&mut typing) {
            if self.seat.runs() && !self.seat.released() {
                let id = &self.seat.id;
                crate::log_warn!("terminal {id}: what was typed may not have arrived: {e}");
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
            let seat = self.seat.clone();
            Some(Arc::new(move || {
                let shell = seat.who.get()?.shell;
                let cwd = crate::pty::unix::process_cwd(shell.pid as libc::pid_t);
                cwd.filter(|_| shell.is_running())
            }))
        }
        #[cfg(not(unix))]
        None
    }
    fn pid(&self) -> u32 {
        self.seat.pid().unwrap_or(0)
    }
    fn retained(&self) -> Option<Arc<dyn Retained>> {
        Some(self.seat.clone())
    }
}
