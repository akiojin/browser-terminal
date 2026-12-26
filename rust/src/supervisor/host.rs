//! The terminals of a host whose PTYs a holder keeps (BT-001 FR-14): the
//! holder's controller as the [`PtyBackend`] that the coordinator knows.
//! Per seat one thread follows the output, and one makes the requests that
//! may take long, so that a seat that does not answer keeps nobody else
//! waiting. What is typed goes over the seat's own connection (`Typing`), on
//! the thread that every PTY has for it.
mod aside;
mod quit;
pub use aside::{listed, Aside};
pub use quit::look_back;
pub(super) use quit::{said, NOT_SEEN};

use super::holder::{forget_records, forget_visitors, handoff, left::{silent, Now}, no_holder, Controller, Status, Typing};
use super::shutdown::{self, Save, RECLAIM_WAIT};
use super::{enable::Rollout, identity, output::Keep, replay::Point, Writer, RECORDS, STATE};
use crate::image::Image;
use crate::pty::{
    native_backend, Answered, CwdReader, EndHandle, EventSink, Identity, KillHandle, Left, LeftNow, Pty,
    PtyBackend, PtyEvent, Retained, SpawnSpec, NOT_INHERITED,
};
use crate::session_lock::Lock;
use crate::update::{build, process::ProcessId};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Between two attempts at a request that failed: it doubles up to `LATEST`.
const AGAIN: Duration = Duration::from_millis(500);
const LATEST: Duration = Duration::from_secs(8);
/// How soon it is seen that this host has its seats again.
const TURNS: Duration = Duration::from_millis(50);
/// How long what a lost holder had started gets to end by itself.
const LOST: Duration = Duration::from_secs(2);
/// How long a handover waits for the end of what was closed just before.
const GOING: Duration = Duration::from_secs(6);
/// How long a new shell may wait for the end of the one before in its tab, on
/// the caller's thread. Where that can take longer, the caller waits first
/// (`await_gone`).
const MAKE_WAY: Duration = Duration::from_secs(2);
/// How long the caller waits for a new shell. One that takes longer comes to
/// the open tab, or the tab hears that there is none.
const START: Duration = Duration::from_secs(2);

/// More than the clearing up after the terminals takes when nothing is in its
/// way.
const CLEAR_UP: Duration = Duration::from_millis(500);
/// How long no holder is asked for after one that kept a tab waiting and did
/// not come.
const WITHOUT: Duration = Duration::from_secs(5 * 60);

const NOBODY: ProcessId = ProcessId { pid: 0, created: 0 };

type Seats = Mutex<HashMap<String, Arc<Seat>>>;

struct Host {
    writer: Arc<Writer>,
    /// Those that are not gone.
    seats: Seats,
    /// No program is started any more.
    closing: AtomicBool,
    /// Nothing is ended from here (see [`Aside`]).
    aside: bool,
    records: PathBuf,
    area: [u8; 16],
    boot: [u8; 16],
    /// How often this host has taken the seats back. A connection from before
    /// that is cut.
    turn: AtomicU64,
    /// No holder could be had for the last terminal that was started, and
    /// until when none is asked for.
    without: Mutex<Option<Instant>>,
}
impl Host {
    fn controller(&self) -> io::Result<Controller<'_>> {
        Controller::new(&self.writer)
    }
}

pub struct Backend {
    rollout: Arc<Rollout>,
    writer: Arc<Writer>,
    /// A trial has the data directory only once it is confirmed.
    host: OnceLock<Arc<Host>>,
    keep: Mutex<Keep>,
    quit: Mutex<Option<quit::Quit>>,
    aside: bool,
    /// Left with nothing kept, so that no controller knows of it.
    left_bare: AtomicBool,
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
    /// Known once it has started.
    who: OnceLock<Status>,
    /// Where the output of one that this host started began.
    origin: OnceLock<Point>,
    ops: mpsc::Sender<Op>,
    /// A tab of this host has it. (One that was left and could not be gone
    /// on with is not touched when this host ends.)
    taken: AtomicBool,
    released: AtomicBool,
    /// No holder came for it, and no program was started.
    bare: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
    /// For the next host, if there is anything to say.
    answered: Mutex<Option<Option<Answered>>>,
}

#[derive(Default)]
struct State {
    /// Whether the shell has started. `None`: not known yet.
    begun: Option<io::Result<()>>,
    /// Nobody waits for that any more: the tab is open.
    open: bool,
    gone: bool,
    /// Its holder is lost and something that it had started runs on. The next
    /// host looks again: there is nothing to wait for.
    lost: bool,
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
            rollout: Arc::default(),
            writer,
            host: OnceLock::new(),
            keep: Mutex::new(keep),
            quit: Mutex::default(),
            aside: false,
            left_bare: AtomicBool::new(false),
        }
    }

    /// The starts that tabs of this host have.
    fn taken(&self) -> std::collections::BTreeSet<Uuid> {
        let taken = |seat: &Arc<Seat>| seat.taken.load(Ordering::Relaxed).then_some(seat.birth);
        let host = self.host.get();
        let seats = host.map(|host| host.seats.lock().unwrap().values().filter_map(taken).collect());
        seats.unwrap_or_default()
    }

    /// Nobody keeps anything in the data directory: that is certain.
    fn nothing_there(&self) -> bool {
        let state = self.writer.area().map(|area| area.join(STATE));
        state.is_some_and(|state| matches!(state.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound))
    }

    /// Which start an earlier host has left there.
    fn birth(&self, id: &str) -> io::Result<Uuid> {
        let birth = self.host()?.seats.lock().unwrap().get(id).map(|seat| seat.birth);
        birth.ok_or_else(|| io::Error::other("nothing was left"))
    }

    /// Fails where a seat could not be told apart after a restart: then
    /// nothing may be kept.
    fn host(&self) -> io::Result<&Arc<Host>> {
        self.host_for(false)
    }
    fn host_for(&self, ending: bool) -> io::Result<&Arc<Host>> {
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
            closing: AtomicBool::new(false),
            aside: self.aside,
            turn: AtomicU64::new(0),
            without: Mutex::default(),
        };
        // (Not for a quit: nothing is started any more.)
        if !self.aside && !ending {
            // Known by the time that somebody wants to know.
            let rollout = self.rollout.clone();
            let _ = thread::Builder::new()
                .name("terminals-kept".into())
                .spawn(move || drop(rollout.may_start()));
        }
        Ok(self.host.get_or_init(|| Arc::new(host)))
    }
}

/// As a shell of this process would have it: a holder has only the few
/// variables that it needs itself.
fn with_environment(spec: &SpawnSpec) -> SpawnSpec {
    let own = std::env::vars_os().filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
    merged(own, spec)
}

/// `own`, without what the shell is not to have and what `spec` sets itself.
/// Each name is there once: which of two a shell sees is up to the system,
/// and Windows takes the first.
fn merged(own: impl Iterator<Item = (String, String)>, spec: &SpawnSpec) -> SpawnSpec {
    let same = |a: &str, b: &str| if cfg!(windows) { a.to_uppercase() == b.to_uppercase() } else { a == b };
    let mut spec = spec.clone();
    let mut env: Vec<_> = own
        .filter(|(name, _)| {
            !NOT_INHERITED.iter().any(|other| same(name, other))
                && !spec.unset.iter().any(|other| same(name, other))
                && !spec.env.iter().any(|(other, _)| same(name, other))
        })
        .collect();
    env.append(&mut spec.env);
    spec.env = env;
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
        let host = match self.host() {
            Ok(host) => host,
            Err(e) => {
                crate::log_warn!("terminal {id}: it ends with bt: {e}");
                return native_backend().spawn(spec, sink);
            }
        };
        // A shell that is started again in its tab: the one before is over.
        let before = host.seats.lock().unwrap().get(id).cloned();
        let mut own = false;
        if let Some(before) = before {
            let left = before.leave(MAKE_WAY);
            // (It never had a program: only its files are in the way.)
            own = !left && before.bare.load(Ordering::Acquire);
            if !left && !own {
                return Err(io::Error::other("the terminal before it is still there"));
            }
        }
        let without = *host.without.lock().unwrap();
        own |= without.is_some_and(|until| Instant::now() < until);
        if own || self.rollout.may_start().is_err() {
            return native_backend().spawn(spec, sink);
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
            origin: OnceLock::new(),
            ops,
            taken: AtomicBool::new(true),
            released: AtomicBool::new(false),
            bare: AtomicBool::new(false),
            state: Mutex::default(),
            changed: Condvar::new(),
            answered: Mutex::default(),
        });
        let sink = Arc::new(sink);
        host.seats
            .lock()
            .unwrap()
            .insert(id.to_owned(), seat.clone());
        let (served, all, to) = (seat.clone(), with_environment(spec), sink.clone());
        let run = move || {
            served.begin(all, keep, to);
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
            let failed = state.begun.take().unwrap();
            drop(state);
            if seat.bare.load(Ordering::Acquire) {
                // (Nothing of the seat uses it any more.)
                return native_backend().spawn(spec, Box::new(move |event| sink(event)));
            }
            return failed.map(|()| unreachable!());
        }
        state.open = true;
        drop(state);
        Ok(Box::new(Kept { seat, typing: None }))
    }

    fn left(&self) -> io::Result<Vec<Left>> {
        let looked = self.host().and_then(|host| Ok((host, host.controller()?.left()?)));
        let (host, found) = match looked {
            Ok(looked) => looked,
            // (Started in place of the confirmed version, say.)
            Err(_) if self.nothing_there() => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        // Of a seat that is gone the record says nothing any more. (Of one that
        // cannot be read it is not known which is its.)
        let all = found
            .iter()
            .all(|f| f.birth.is_some() || matches!(f.now, Now::Gone));
        let births: Vec<_> = found.iter().filter_map(|f| f.birth).collect();
        for entry in std::fs::read_dir(&host.records).into_iter().flatten() {
            let path = entry?.path();
            // (Its name begins with that, a record's as a terminal state's.)
            let name = path.file_name().and_then(|n| n.to_str());
            let birth = name.and_then(|n| n.split('.').next()?.parse().ok());
            let gone = |f: &super::holder::left::Found| matches!(f.now, Now::Gone);
            if birth.is_some_and(|birth: Uuid| {
                all && !births.contains(&birth)
                    || found.iter().any(|f| f.birth == Some(birth) && gone(f))
            }) {
                let _ = std::fs::remove_file(path);
            }
        }
        forget_visitors(&host.records);
        let _ = std::fs::remove_dir(&host.records);
        let _ = std::fs::remove_dir(host.records.parent().unwrap());
        let left = found.into_iter().map(|found| {
            let mut away = None;
            let now = match (found.now, found.birth) {
                (Now::Gone, _) => LeftNow::Gone,
                (Now::Here(status, since), Some(birth)) => {
                    away = since;
                    let (ops, rx) = mpsc::channel();
                    let seat = Arc::new(Seat {
                        host: host.clone(),
                        id: found.seat.clone(),
                        birth,
                        who: status.into(),
                        origin: OnceLock::new(),
                        ops,
                        taken: AtomicBool::new(false),
                        released: AtomicBool::new(false),
                        bare: AtomicBool::new(false),
                        state: Mutex::new(State {
                            begun: Some(Ok(())),
                            open: true,
                            gone: false,
                            lost: false,
                        }),
                        changed: Condvar::new(),
                        answered: Mutex::default(),
                    });
                    seat.control(rx)?;
                    let mut seats = host.seats.lock().unwrap();
                    seats.insert(found.seat.clone(), seat.clone());
                    LeftNow::Here(seat)
                }
                (Now::Here(..), None) => LeftNow::Unsure("it has no identity".into()),
                (Now::Unsure(why), _) => LeftNow::Unsure(why),
            };
            Ok(Left {
                id: found.seat,
                now,
                away,
            })
        });
        left.collect()
    }

    fn resume(&self, id: &str, from: Point, sink: EventSink) -> io::Result<Box<dyn Pty>> {
        let seat = self.host()?.seats.lock().unwrap().get(id).cloned();
        let seat = seat.ok_or_else(|| io::Error::other("nothing was left"))?;
        let controller = seat.host.controller()?;
        controller.keep(id, *self.keep.lock().unwrap())?;
        seat.follow_from(Some(from), Arc::new(sink))?;
        seat.taken.store(true, Ordering::Relaxed);
        // (The first key opens the connection for typing, on the tab's own
        // thread: a program that does not read keeps it waiting.)
        Ok(Box::new(Kept { seat, typing: None }))
    }

    fn keeps(&self) -> bool {
        let host = self.host.get();
        self.rollout.starts() && host.is_none_or(|host| host.without.lock().unwrap().is_none())
    }

    fn keeps_on(&self) -> bool {
        // (Also where new ones are not kept, or a hold leaves unknown what is
        // there: this process stays, and with it those that are its own.)
        true
    }

    fn quit(&self) -> bool {
        // (A trial has no data directory.)
        let Some(area) = self.writer.area() else {
            return false;
        };
        // (Also what an earlier host has left there.)
        let persist = *self.keep.lock().unwrap() != Keep::Memory;
        let begun = self.host_for(true).and_then(|host| {
            // (A start that is under way gets no program any more.)
            host.closing.store(true, Ordering::SeqCst);
            Ok(quit::Quit::begin(&host.controller()?, area, persist, self.taken()))
        });
        *self.quit.lock().unwrap() = match begun {
            // (Nothing that anybody could have been asked for.)
            Err(_) if self.nothing_there() => None,
            begun => Some(begun.unwrap_or_else(quit::Quit::refused)),
        };
        true
    }

    fn quit_saved(&self, how: Save) {
        if let (Some(area), Some(quit)) = (self.writer.area(), &mut *self.quit.lock().unwrap()) {
            // What this host has no tab for is not in its save.
            quit.saved(area, how, &self.taken());
        }
    }

    fn leave(&self) -> io::Result<()> {
        let Some(host) = self.host.get() else {
            self.left_bare.store(true, Ordering::Release);
            return Ok(());
        };
        // One that is just ending would come back as a tab.
        let mut going: Vec<_> = host.seats.lock().unwrap().values().cloned().collect();
        going.retain(|seat| seat.released());
        let until = Instant::now() + GOING;
        for seat in going {
            seat.gone_within(until.saturating_duration_since(Instant::now()));
        }
        let seats = host.seats.lock().unwrap();
        let answered = |s: &Seat| s.answered.lock().unwrap().clone();
        let seats: Vec<_> = seats.values().map(|s| (s.id.clone(), s.birth, answered(s))).collect();
        match host.controller() {
            Ok(controller) => controller.leave(&seats),
            // It could not become the host of any (started in place of the
            // confirmed version, say): nothing of it reaches one. An update
            // from there is the way out (BT-001 FR-8).
            Err(_) if seats.is_empty() => {
                self.left_bare.store(true, Ordering::Release);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn retake(&self) {
        // (Refused before anything was let go: every connection is good. And
        // whoever still asks a holder that is silent is not waited for.)
        self.left_bare.store(false, Ordering::Release);
        if !self.has_left() || !handoff::retake(&self.writer) {
            return;
        }
        if let Some(host) = self.host.get() {
            host.turn.fetch_add(1, Ordering::Release);
        }
    }

    fn has_left(&self) -> bool {
        self.left_bare.load(Ordering::Acquire) || handoff::has_left(&self.writer)
    }

    fn settle(&self) -> Vec<String> {
        if self.has_left() {
            return vec![]; // (Another host has what is kept.)
        }
        let quit = self.quit.lock().unwrap().take();
        let mut notes = vec![];
        let Some(host) = self.host.get() else {
            return quit.map_or(notes, quit::Quit::notes);
        };
        let mut seats: Vec<_> = host.seats.lock().unwrap().values().cloned().collect();
        if quit.as_ref().is_none_or(quit::Quit::accepted) {
            // What this host never took up is not its to end. (In a quit the
            // holder does so, and says how much output nobody has.)
            seats.retain(|seat| seat.taken.load(Ordering::Relaxed) || seat.released());
        }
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
        if let Some(quit) = quit {
            // Apart: another start of a holder can have the install's lock for
            // long, and a disk can take its time.
            let (tell, told) = mpsc::channel();
            let host = host.clone();
            thread::spawn(move || {
                let ended = match (host.writer.area(), host.controller()) {
                    (Some(area), Ok(controller)) => quit.end(&controller, area, until),
                    _ => quit.notes(),
                };
                let _ = tell.send(ended);
            });
            let left = until.saturating_duration_since(Instant::now()) + CLEAR_UP;
            match told.recv_timeout(left) {
                Ok(ended) => notes.extend(ended),
                Err(_) => notes.push("quit: what is left is cleared away at the next start".into()),
            }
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
            .wait_timeout_while(state, limit, |state| !state.gone && !state.lost)
            .unwrap()
            .0
            .gone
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
    fn follow_from(self: &Arc<Self>, from: Option<Point>, sink: Arc<EventSink>) -> io::Result<()> {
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

    /// Its holder may be running, as far as is known.
    fn runs(&self) -> bool {
        self.who.get().is_some_and(|who| who.holder.is_running())
    }

    fn was_lost(&self) -> bool {
        self.who.get().is_some() && !self.runs()
    }

    /// Starts the shell, however long that takes. The seat is known by then:
    /// whatever comes of it is let go with the seat.
    fn begin(self: &Arc<Self>, spec: SpawnSpec, keep: Keep, sink: Arc<EventSink>) {
        let since = Instant::now();
        let begun = (|| {
            let controller = self.host.controller()?;
            let open = || !self.host.closing.load(Ordering::SeqCst);
            let status = controller.start_while(open, &self.id, self.birth, spec, keep)?;
            // (Known before the seat counts as started.)
            let origin = controller.origin(&self.id, self.birth);
            let _ = origin.map(|origin| self.origin.set(origin));
            let _ = self.who.set(status);
            self.follow_from(None, sink.clone())
        })();
        let bare = begun.as_ref().is_err_and(no_holder);
        self.bare.store(bare, Ordering::Release);
        let wait = if since.elapsed() < START {
            Duration::ZERO
        } else {
            WITHOUT
        };
        *self.host.without.lock().unwrap() = bare.then(|| Instant::now() + wait);
        let late = begun.as_ref().err().map(silent);
        if let Some(why) = late.as_ref().filter(|_| bare) {
            let id = &self.id;
            crate::log_warn!("terminal {id}: nothing can keep it, so it ends with bt: {why}");
        }
        if late.is_some() {
            self.release();
        }
        let mut state = self.state.lock().unwrap();
        state.begun = Some(begun);
        let open = state.open;
        drop(state);
        self.changed.notify_all();
        if let Some(why) = late.filter(|_| open) {
            sink(match bare {
                true => PtyEvent::NotKept(why),
                false => PtyEvent::NotStarted(why),
            });
        }
    }

    fn serve(&self, ops: &mpsc::Receiver<Op>) {
        // The last place that was saved, until the holder has been told; and
        // what else was asked for and is not done. (While the seats are let go
        // for an update nothing is: it may not be applied.)
        let mut saved = None;
        let mut locked = None;
        let mut ending = false;
        let mut leaving = false;
        let mut pause = AGAIN;
        let mut said = Said::default();
        let mut lost: Option<Instant> = None;
        loop {
            let op = if saved.is_some() || locked.is_some() || ending || leaving {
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
                    pause = AGAIN;
                    locked = Some(lock);
                }
                Some(Op::End | Op::Release) if self.host.aside => continue,
                Some(Op::End) => {
                    pause = AGAIN;
                    ending = true;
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
                // (What had its terminal may take a moment to end.)
                if self.was_lost() && lost.get_or_insert_with(Instant::now).elapsed() > LOST {
                    self.state.lock().unwrap().lost = true;
                    self.changed.notify_all();
                }
                continue;
            }
            if let Some(lock) = locked.as_ref().filter(|_| !self.released()) {
                let kept = self
                    .host
                    .controller()
                    .and_then(|c| c.keep_lock(&self.id, self.birth, lock));
                match kept {
                    Err(e) if !self.was_lost() => {
                        said.say(&self.id, format!("its lock was not kept: {e}"));
                    }
                    _ => locked = None,
                }
            }
            if ending {
                let ended = self.host.controller().and_then(|c| c.end(&self.id));
                ending = ended.is_err() && !self.was_lost();
            }
            if let Some((raw, out)) = saved {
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
            if let Some(area) = self.host.writer.area().filter(|_| self.who.get().is_some()) {
                // (Only a quit that asked for its end hears it.)
                let _ = shutdown::gone(area, self.birth, shutdown::LOST);
            }
        }
        let records = &self.host.records;
        if let Err(e) = forget_records(records, self.birth) {
            let id = &self.id;
            crate::log_warn!("terminal {id}: its recovery record stays for now: {e}");
        }
        // (Both directories go only if they are empty. That of the records is
        // made again for the next one.)
        controller.tidy();
        self.host.seats.lock().unwrap().remove(&self.id);
        self.state.lock().unwrap().gone = true;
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
            let turn = self.host.turn.load(Ordering::Acquire);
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
            if matches!(ended, Ok(true)) || !self.runs() {
                sink(PtyEvent::Exited);
                return;
            }
            // (No news once this host has let go itself.)
            if let Some(e) = ended
                .err()
                .filter(|_| !handoff::has_left(&self.host.writer))
            {
                said.say(&self.id, format!("its output is interrupted: {e}"));
            }
            // (At once when this host has them again: a quit may be waiting.)
            let since = Instant::now();
            while since.elapsed() < AGAIN && self.host.turn.load(Ordering::Acquire) == turn {
                thread::sleep(TURNS);
            }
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
    fn locked(&self, lock: Option<Lock>) {
        let _ = self.ops.send(Op::Lock(lock));
    }
    fn lock(&self) -> io::Result<Option<Option<Lock>>> {
        self.host.controller()?.kept_lock(&self.id, self.birth)
    }
    fn answered(&self, answered: Option<Answered>) {
        *self.answered.lock().unwrap() = Some(answered);
    }
    fn was_answered(&self) -> io::Result<Option<Answered>> {
        self.host.controller()?.was_answered(&self.id, self.birth)
    }
    fn origin(&self) -> io::Result<Point> {
        if let Some(origin) = self.origin.get() {
            return Ok(origin.clone());
        }
        if self.who.get().is_none() {
            return Err(io::Error::other("its program has not started yet"));
        }
        self.host.controller()?.origin(&self.id, self.birth)
    }
    fn reaches(&self) -> io::Result<u64> {
        self.host.controller()?.reaches(&self.id)
    }
    fn witness(&self, raw: u64, out: u64) -> io::Result<Option<[u8; 32]>> {
        self.host.controller()?.witness(&self.id, raw, out)
    }
}

struct Kept {
    seat: Arc<Seat>,
    /// …and in which turn of this host it was opened.
    typing: Option<(u64, Typing)>,
}
impl Kept {
    /// A connection that failed is not used again: what was sent on it may
    /// have arrived. The next key gets a new one.
    ///
    /// What is typed before the shell is there waits for it.
    fn typing(&mut self, act: impl FnOnce(&mut Typing) -> io::Result<()>) -> io::Result<()> {
        let turn = self.seat.host.turn.load(Ordering::Acquire);
        let mut typing = match self.typing.take() {
            Some((opened, typing)) if opened == turn => typing,
            old => {
                // (The holder serves one at a time.)
                drop(old);
                let state = self.seat.state.lock().unwrap();
                let waits = |state: &mut State| state.begun.is_none();
                drop(self.seat.changed.wait_while(state, waits).unwrap());
                let host = &self.seat.host;
                let opened = host.controller().and_then(|c| c.typing(&self.seat.id));
                opened.map_err(|e| self.lost(e))?
            }
        };
        act(&mut typing).map_err(|e| self.lost(e))?;
        self.typing = Some((turn, typing));
        Ok(())
    }
    fn lost(&self, e: io::Error) -> io::Error {
        if self.seat.runs() && !self.seat.released() {
            let id = &self.seat.id;
            crate::log_warn!("terminal {id}: what was typed may not have arrived: {e}");
        }
        e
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_tab_sets_and_takes_away_wins_over_what_bt_has() {
        let pairs = |all: &[(&str, &str)]| -> Vec<(String, String)> { all.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect() };
        let spec = SpawnSpec {
            program: "shell".into(),
            args: vec![],
            cwd: PathBuf::from("."),
            env: pairs(&[("TERM", "xterm-256color"), ("BROWSER_TERMINAL_SESSION", "own")]),
            unset: vec!["GONE".into()],
            cols: 80,
            rows: 24,
        };
        let own = pairs(&[("A", "1"), ("BROWSER_TERMINAL_SESSION", "outer"), ("GONE", "x"), ("NO_COLOR", "1"), ("Term", "dumb"), ("Gone", "y")]);
        let got = merged(own.into_iter(), &spec).env;
        // (Names of other letters are others, but not on Windows.)
        let others = if cfg!(windows) { pairs(&[("A", "1")]) } else { pairs(&[("A", "1"), ("Term", "dumb"), ("Gone", "y")]) };
        assert_eq!(got, [others, spec.env].concat());
    }
}
