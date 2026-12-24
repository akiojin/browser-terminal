//! The seats of a manual rollback (BT-002 FR-48), with no server running: the
//! real way to the holders for [`make_way`](super::super::rollback). The tabs
//! are taken up as by a server that starts, so that what their holders still
//! have comes into the history, but no tab gets a shell. Nothing is ended
//! from here: the holders do that themselves, on the request.
use super::super::{
    holder::Controller,
    output::Keep,
    replay::Point,
    rollback::{Held, Holders},
    shutdown::{self, Save, Standing, Target},
    Writer,
};
use super::{quit, Backend};
use crate::{
    coordinator::{CoreConfig, Coordinator},
    pty::{EventSink, Left, Pty, PtyBackend, PtyEvent, SpawnSpec},
    store,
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
impl TakenUp {
    fn births(&self) -> BTreeSet<Uuid> {
        self.host.taken()
    }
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
        let sink: EventSink = Box::new(move |event| {
            let after = match &event {
                PtyEvent::Kept(chunk) => chunk.after.raw,
                PtyEvent::Exited => u64::MAX,
                _ => 0,
            };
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
    /// What the final save has.
    covered: BTreeSet<Uuid>,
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
            covered: BTreeSet::new(),
        })
    }

    pub fn epoch(&self) -> io::Result<Uuid> {
        Ok(self.controller()?.epoch())
    }

    fn controller(&self) -> io::Result<Controller<'_>> {
        Controller::new(&self.writer)
    }

    /// What the user is to know of what has ended.
    pub fn said(&self, ended: &[Standing]) -> Vec<String> {
        let mut lines = vec![];
        for line in ended.iter().flat_map(|s| quit::said(s, self.persist)) {
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        lines
    }

    fn asked(&self) -> io::Result<Vec<Target>> {
        let found = shutdown::requests(&self.area)?.readable;
        let open = found.iter().flat_map(|r| shutdown::standing(&self.area, r).open());
        Ok(open.collect())
    }

    /// Until what each had when it was asked is here.
    fn take_over(&self, backend: &TakenUp) -> io::Result<()> {
        let taken = backend.at.lock().unwrap().clone();
        let mut open = vec![];
        for (seat, at) in taken {
            // (One that went meanwhile has said its last.)
            if let Ok(status) = self.controller()?.reconnect(&seat) {
                open.push((seat, at, status.bytes));
            }
        }
        let far = |open: &[(String, Arc<AtomicU64>, u64)]| -> Vec<u64> {
            open.iter().map(|(_, at, _)| at.load(Ordering::Acquire)).collect()
        };
        let (mut last, mut moved) = (far(&open), Instant::now());
        loop {
            let now = far(&open);
            let Some(behind) = open.iter().zip(&now).position(|((_, _, to), at)| at < to) else {
                return Ok(());
            };
            if now != last {
                (last, moved) = (now, Instant::now());
            }
            if moved.elapsed() > STILL {
                let seat = &open[behind].0;
                return Err(io::Error::other(format!("the output of terminal {seat} does not come")));
            }
            thread::sleep(LOOK);
        }
    }
}

impl Holders for Aside {
    fn seats(&mut self) -> io::Result<Vec<Held>> {
        let controller = self.controller()?;
        let there = controller.there(&self.asked()?)?;
        let held = there.into_iter().map(|(target, ended)| {
            let (name, stored) = self.tabs.get(&target.seat).cloned().unzip();
            let lock = match controller.kept_lock(&target.seat, target.birth) {
                Ok(Some(lock)) => lock.map(|lock| lock.info.revision),
                // (None was kept beside it yet, or its folder is gone.)
                Ok(None) => stored.flatten(),
                Err(_) if ended => stored.flatten(),
                Err(e) => return Err(e),
            };
            Ok(Held {
                name,
                target,
                lock,
                ended,
            })
        });
        held.collect()
    }

    fn prepare(&mut self) -> io::Result<()> {
        let Some(cfg) = self.cfg.take().filter(|_| self.persist) else {
            return Ok(());
        };
        let reading = store::read_for_restore(&self.store, &self.area);
        let mut host = Backend::new(self.writer.clone(), Keep::Disk);
        host.aside = true;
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
        let no = || io::Error::other("the tabs could not be taken up");
        runtime
            .block_on(coordinator.begin_restore(Some(reading)))
            .map_err(|_| no())?;
        self.take_over(&backend)?;
        let saved = runtime.block_on(coordinator.save());
        // (Kept, for its threads: whatever comes now, nothing has ended.)
        self.up = Some(Up {
            runtime,
            coordinator,
            backend,
        });
        match saved {
            Some(Save::Done) => Ok(()),
            _ => Err(io::Error::other("the tabs and their output could not be saved")),
        }
    }

    fn save(&mut self, seats: &[Held]) -> (Save, BTreeSet<Uuid>) {
        if !self.persist {
            return (Save::NotKept, BTreeSet::new());
        }
        let Some(up) = self.up.take() else {
            // (Of one that ended since there is nothing more to be had.)
            let all = seats.iter().all(|s| self.covered.contains(&s.target.birth));
            let how = if all { Save::Done } else { Save::Failed };
            return (how, self.covered.clone());
        };
        let _ = self.take_over(&up.backend);
        let covered = up.backend.births();
        up.runtime.block_on(up.coordinator.shutdown());
        up.runtime.shutdown_background();
        let how = up.backend.saved.lock().unwrap().unwrap_or(Save::Failed);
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
        let ended = if s.ended { ", its program has ended" } else { "" };
        format!("  {}  {name}{locked}{ended}", s.target.seat)
    };
    let mut lines: Vec<_> = seats.iter().map(line).collect();
    lines.sort();
    lines
}
