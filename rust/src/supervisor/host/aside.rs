//! The seats of a manual rollback (BT-002 FR-48), with no server running: the
//! real way to the holders for [`make_way`](super::super::rollback). The tabs
//! are taken up as by a server that starts, so that what their holders still
//! have comes into the history, but no tab gets a shell. Nothing is ended
//! from here: the holders do that themselves, on the request.
use super::super::{
    holder::{Controller, Life, Over},
    output::Keep,
    replay::Point,
    rollback::{Held, Holders},
    shutdown::{self, Save, Standing, Target, LOST},
    Writer,
};
use super::{quit, Backend};
use crate::{
    coordinator::{CoreConfig, Coordinator},
    pty::{EventSink, Left, Pty, PtyBackend, PtyEvent, SpawnSpec},
    store,
    update::process::ProcessId,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

/// How long the output of a holder may stand still on its way here.
const STILL: Duration = Duration::from_secs(15);
const LOOK: Duration = Duration::from_millis(20);

/// Takes up what is kept, and neither starts nor ends anything.
struct TakenUp {
    host: Backend,
    /// How far the output of each has come.
    at: Mutex<BTreeMap<String, Arc<AtomicU64>>>,
    /// Told of the last save.
    saved: Mutex<Option<Save>>,
}
impl PtyBackend for TakenUp {
    fn spawn(&self, _: &SpawnSpec, _: EventSink) -> io::Result<Box<dyn Pty>> {
        Err(io::Error::other("no program is started for a rollback"))
    }
    fn starts(&self) -> bool {
        false
    }
    fn left(&self) -> io::Result<Vec<Left>> {
        self.host.left()
    }
    fn resume(&self, id: &str, from: Point, sink: EventSink) -> io::Result<Box<dyn Pty>> {
        let at = Arc::new(AtomicU64::new(from.raw));
        let here = at.clone();
        let (writer, birth) = (self.host.writer.clone(), self.host.birth(id)?);
        let sink: EventSink = Box::new(move |event| {
            let after = match &event {
                PtyEvent::Kept(chunk) => chunk.after.raw,
                _ => 0,
            };
            // Its shell was ended by a quit, and its holder cannot end the
            // rest: the user has not closed that tab (BT-005 FR-20).
            if matches!(event, PtyEvent::Exited) && asked_to_end(&writer, birth) {
                return;
            }
            sink(event);
            // (Once it is in the queue: a save that is asked for next has it.)
            here.fetch_max(after, Ordering::Release);
        });
        let pty = self.host.resume(id, from, sink)?;
        self.at.lock().unwrap().insert(id.to_owned(), at);
        Ok(pty)
    }
    fn quit(&self) -> bool {
        true // (It is on record already.)
    }
    fn quit_saved(&self, how: Save) {
        *self.saved.lock().unwrap() = Some(how);
    }
    fn pause_saving(&self) {
        self.host.pause_saving();
    }
}

/// (Where that cannot be read the tab stays.)
fn asked_to_end(writer: &Writer, birth: Uuid) -> bool {
    let Some(area) = writer.area() else { return false };
    let asked = |found: shutdown::Requests| {
        !found.unreadable.is_empty() || found.readable.iter().any(|r| r.target(birth).is_some())
    };
    shutdown::requests(area).map_or(true, asked)
}

/// The tabs, taken up.
struct Up {
    runtime: tokio::runtime::Runtime,
    coordinator: Coordinator,
    backend: Arc<TakenUp>,
}

pub struct Aside {
    writer: Arc<Writer>,
    area: PathBuf,
    store: PathBuf,
    /// Until the tabs are taken up. Without its `store` nothing is saved.
    cfg: Option<CoreConfig>,
    persist: bool,
    /// Of the tabs in the store: the name, and the revision of the lock.
    tabs: BTreeMap<String, (String, Option<String>)>,
    up: Option<Up>,
    /// Those whose output does not come. The user knows.
    given_up: BTreeSet<Uuid>,
    /// What the final save has, and what became of it.
    covered: BTreeSet<Uuid>,
    how: Save,
    /// Those that were lost, also when nothing is there any more to see it by.
    lost: Vec<Target>,
    /// Those whose holder was there at the last look.
    held: BTreeSet<Uuid>,
}

impl Aside {
    /// `store`: where the tabs are, also if nothing is saved.
    pub fn new(writer: Arc<Writer>, store: PathBuf, cfg: CoreConfig) -> io::Result<Self> {
        let area = writer.area();
        let area = area.ok_or_else(|| io::Error::other("writer required"))?;
        let reading = store::read_store(&store);
        let sessions = reading.plan.sessions.into_iter();
        Ok(Self {
            area: area.to_owned(),
            writer,
            store,
            persist: cfg.store.is_some(),
            cfg: Some(cfg),
            tabs: sessions
                .map(|s| {
                    let lock = s.lock.map(|lock| lock.info.revision);
                    (s.id, (s.user_name.unwrap_or(s.name), lock))
                })
                .collect(),
            up: None,
            given_up: BTreeSet::new(),
            covered: BTreeSet::new(),
            how: Save::Failed,
            lost: vec![],
            held: BTreeSet::new(),
        })
    }

    /// What is only just ending from an earlier quit gets its moment, as at
    /// any start.
    pub fn settle(&self) -> io::Result<()> {
        let asked = shutdown::requests(&self.area)?.readable;
        let until = Instant::now() + quit::JUST_ENDING;
        quit::wait(&self.controller()?, &self.area, &asked, until);
        Ok(())
    }

    pub fn epoch(&self) -> io::Result<Uuid> {
        Ok(self.controller()?.epoch())
    }

    fn controller(&self) -> io::Result<Controller<'_>> {
        Controller::new(&self.writer)
    }

    /// What the user is to know of what has ended.
    pub fn said(&self, ended: &[Standing]) -> Vec<String> {
        let (mut lines, mut told) = (vec![], BTreeSet::new());
        let me = ProcessId::current();
        for of in ended {
            for line in quit::said(of, self.persist) {
                // (Two of them can name the same seat.)
                if told.insert(line.clone()) {
                    lines.push(match of.request.writer == me {
                        true => line,
                        false => format!("the last quit: {line}"),
                    });
                }
            }
        }
        lines
    }

    fn asked(&self) -> io::Result<Vec<Target>> {
        let found = shutdown::requests(&self.area)?.readable;
        let open = found.iter().flat_map(|r| shutdown::standing(&self.area, r).open());
        Ok(open.collect())
    }

    /// Until what each has now is here. Returned: those of which it does not
    /// come. (Of one whose holder is gone nothing more can come.) `Err`: one
    /// does not answer.
    fn take_over(&self, backend: &TakenUp, seats: &[Held]) -> io::Result<BTreeSet<Uuid>> {
        struct Behind<'a> {
            target: &'a Target,
            at: Arc<AtomicU64>,
            to: u64,
            last: u64,
            moved: Instant,
        }
        let mut missing = self.given_up.clone();
        let mut open = vec![];
        for target in seats.iter().map(|s| &s.target) {
            let at = backend.at.lock().unwrap().get(&target.seat).cloned();
            let Some(at) = at.filter(|_| !missing.contains(&target.birth)) else {
                continue;
            };
            let status = self.controller()?.reconnect(&target.seat);
            match status.map(|status| status.ready) {
                Ok(Some(to)) => open.push(Behind {
                    target,
                    at,
                    to,
                    last: 0,
                    moved: Instant::now(),
                }),
                // (An older holder: nobody can say when all of it is here.)
                Ok(None) => drop(missing.insert(target.birth)),
                Err(why) if target.holder.is_running() => {
                    let seat = &target.seat;
                    return Err(io::Error::other(format!("terminal {seat}: {why}")));
                }
                Err(_) => {}
            }
        }
        while !open.is_empty() {
            open.retain_mut(|seat| {
                let now = seat.at.load(Ordering::Acquire);
                if now >= seat.to || !seat.target.holder.is_running() {
                    return false;
                }
                if now != seat.last {
                    (seat.last, seat.moved) = (now, Instant::now());
                }
                let still = seat.moved.elapsed() > STILL;
                if still {
                    missing.insert(seat.target.birth);
                }
                !still
            });
            thread::sleep(LOOK);
        }
        Ok(missing)
    }

    /// One that was lost since the look, and was cleared away with that.
    fn see_lost(&mut self, seats: &[Held]) -> io::Result<()> {
        let had = |s: &&Held| self.held.contains(&s.target.birth);
        let gone: Vec<_> = seats.iter().filter(had).filter(|s| !s.target.holder.is_running()).collect();
        for seat in gone {
            let over = self.controller()?.is_over(&seat.target);
            if over.is_ok() && !self.lost.contains(&seat.target) {
                self.lost.push(seat.target.clone());
            }
        }
        Ok(())
    }

    fn take_up(&mut self) -> io::Result<()> {
        let mut host = Backend::new(self.writer.clone(), Keep::Disk);
        host.aside = true;
        let Some(cfg) = self.cfg.take().filter(|_| self.persist) else {
            // (Nothing is saved: only what is over is cleared away.)
            return host.left().map(drop);
        };
        let reading = store::read_for_restore(&self.store, &self.area);
        let backend = Arc::new(TakenUp {
            host,
            at: Mutex::default(),
            saved: Mutex::default(),
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let coordinator = {
            let _in = runtime.enter();
            Coordinator::start(cfg, backend.clone())
        };
        let restored = runtime.block_on(coordinator.begin_restore(Some(reading)));
        // (Kept, for its threads: whatever comes now, nothing has ended.)
        self.up = Some(Up {
            runtime,
            coordinator,
            backend,
        });
        restored
            .map(drop)
            .map_err(|_| io::Error::other("the tabs could not be taken up"))
    }
}

impl Holders for Aside {
    fn seats(&mut self) -> io::Result<Vec<Held>> {
        let mut known = self.asked()?;
        known.extend(self.lost.iter().cloned());
        let there = self.controller()?.there(&known)?;
        let held = there.iter().filter(|(_, life)| !matches!(life, Life::Over(_)));
        self.held = held.map(|(target, _)| target.birth).collect();
        for (target, life) in &there {
            if *life == Life::Over(Over::Seen) && !self.lost.contains(target) {
                self.lost.push(target.clone());
            }
        }
        let controller = self.controller()?;
        let held = there.into_iter().map(|(target, life)| {
            let (name, stored) = self.tabs.get(&target.seat).cloned().unzip();
            let lock = match controller.kept_lock(&target.seat, target.birth) {
                Ok(Some(lock)) => lock.map(|lock| lock.info.revision),
                // (None was kept beside it yet, or its folder is gone.)
                Ok(None) => stored.flatten(),
                Err(_) if matches!(life, Life::Over(_)) => stored.flatten(),
                Err(e) => return Err(e),
            };
            Ok(Held {
                name,
                lock,
                ended: life != Life::Running,
                lost: self.lost.contains(&target),
                target,
            })
        });
        held.collect()
    }

    fn prepare(&mut self, seats: &[Held]) -> io::Result<Vec<Held>> {
        // On record while there is something of them to see it by, for the next
        // start if this goes no further.
        let asked = shutdown::requests(&self.area)?.readable;
        for lost in &self.lost {
            if asked.iter().any(|r| r.targets.contains(lost)) {
                shutdown::gone(&self.area, lost.birth, LOST)?;
            }
        }
        if self.up.is_none() {
            self.take_up()?;
            self.see_lost(seats)?;
        }
        let Some(up) = &self.up else {
            return Ok(vec![]);
        };
        let missing = self.take_over(&up.backend, seats)?;
        match up.runtime.block_on(up.coordinator.save()) {
            Some(Save::Done) => {}
            _ => return Err(io::Error::other("the tabs and their output could not be saved")),
        }
        // (One that went meanwhile is seen at the next look.)
        let taken = up.backend.host.taken();
        let whole = |birth: &Uuid| taken.contains(birth) && !missing.contains(birth);
        let not = |s: &&Held| s.target.holder.is_running() && !whole(&s.target.birth);
        self.given_up = missing.clone();
        Ok(seats.iter().filter(not).cloned().collect())
    }

    fn save(&mut self, seats: &[Held]) -> (Save, BTreeSet<Uuid>) {
        if !self.persist {
            return (Save::NotKept, BTreeSet::new());
        }
        let Some(up) = self.up.take() else {
            // (Nothing more is to be had of any.)
            return (self.how, self.covered.clone());
        };
        let mut covered = up.backend.host.taken();
        match self.take_over(&up.backend, seats) {
            Ok(missing) => covered.retain(|birth| !missing.contains(birth)),
            Err(_) => covered.clear(),
        }
        up.runtime.block_on(up.coordinator.shutdown());
        up.runtime.shutdown_background();
        let how = up.backend.saved.lock().unwrap().unwrap_or(Save::Failed);
        self.how = how;
        if how == Save::Done {
            self.covered = covered;
        }
        (how, self.covered.clone())
    }

    fn release(&mut self, ended: &Target) -> io::Result<()> {
        let controller = self.controller()?;
        quit::clear_away(&controller, &self.area, ended)?;
        quit::tidy_records(&self.area);
        controller.tidy();
        Ok(())
    }
}

/// For the user, a line each.
pub fn listed(seats: &[Held]) -> Vec<String> {
    let line = |s: &Held| {
        let name = s.name.as_deref().unwrap_or("(not saved yet)");
        let locked = if s.lock.is_some() { ", locked" } else { "" };
        let ended = match (s.lost, s.ended) {
            (true, _) => ", its terminal was lost: the last output may be missing",
            (_, true) => ", its program has ended",
            _ => "",
        };
        format!("  {}  {name}{locked}{ended}", s.target.seat)
    };
    let mut lines: Vec<_> = seats.iter().map(line).collect();
    lines.sort();
    lines
}
