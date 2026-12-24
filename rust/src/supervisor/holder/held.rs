//! What is held in the data area, by its folders: also seats that this
//! process never had a connection to.
use super::{
    super::{shutdown::Target, STATE},
    *,
};

/// Of a request to end them all (BT-005 FR-21).
#[derive(Debug, Default)]
pub struct Held {
    pub targets: Vec<Target>,
    /// Folders without a holder that can be named: it was still being started.
    pub unknown: Vec<String>,
}

/// How it is known that nothing of a seat runs any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Over {
    /// Its holder had confirmed it, or never had a program.
    Said,
    /// The holder was lost, and none of its processes is there.
    Seen,
}

/// What is known of one start of a seat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Life {
    Running,
    /// Its program has ended; its holder has the output.
    Exited,
    Over(Over),
}

impl Controller<'_> {
    /// Tells one time of owning the area from another.
    pub fn epoch(&self) -> Uuid {
        self.epoch
    }

    /// Only while no seat is being started.
    pub fn held(&self) -> io::Result<Held> {
        let _owner = self.active()?;
        let mut held = Held::default();
        let entries = match fs::read_dir(self.area.join(STATE)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(held),
            other => other?,
        };
        for entry in entries {
            let name = entry?.file_name().to_string_lossy().into_owned();
            let Ok(dir) = seat_dir(self.area, &name) else {
                continue; // (not a seat's)
            };
            let target = (|| {
                let intent: Intent = load(&dir.join("intent"))?;
                Ok::<_, io::Error>(Target {
                    birth: Uuid::parse_str(&intent.birth).map_err(io::Error::other)?,
                    holder: identity(&dir)?,
                    seat: name.clone(),
                })
            })();
            match target {
                Ok(target) => held.targets.push(target),
                Err(_) => held.unknown.push(name),
            }
        }
        held.targets.sort_by(|a, b| a.seat.cmp(&b.seat));
        held.unknown.sort();
        Ok(held)
    }

    /// Every start that is there, and each of `known`, which is only looked at
    /// again. Nothing is cleared away. An error: that cannot be told of all of
    /// them.
    pub fn there(&self, known: &[Target]) -> io::Result<Vec<(Target, Life)>> {
        self.go_on_clearing()?;
        self.seats()?; // (Nothing unknown is among them.)
        let held = self.held()?;
        let not = |seat: &str, why| io::Error::other(format!("terminal {seat}: {why}"));
        for seat in &held.unknown {
            match self.find(seat, false).now {
                left::Now::Gone => {}
                left::Now::Here(..) => return Err(not(seat, "it has only just started".into())),
                left::Now::Unsure(why) => return Err(not(seat, why)),
            }
        }
        let mut all = held.targets;
        for target in known {
            if !all.contains(target) {
                all.push(target.clone());
            }
        }
        let mut there = vec![];
        for target in all {
            let life = self.life(&target).map_err(|why| not(&target.seat, why.to_string()))?;
            if life != Life::Over(Over::Said) || known.contains(&target) {
                there.push((target, life));
            }
        }
        Ok(there)
    }

    /// [`Controller::over`], and nothing is cleared away but what was being
    /// cleared away already: that had a confirmed end.
    pub fn is_over(&self, target: &Target) -> io::Result<Over> {
        let birth = target.birth.to_string();
        if placement::resume(&self.install, self.area, &target.seat, Some(&birth))?.is_some() {
            return Ok(Over::Said);
        }
        match self.life(target)? {
            Life::Over(over) => Ok(over),
            _ => Err(io::Error::other("its holder answers")),
        }
    }

    fn life(&self, target: &Target) -> io::Result<Life> {
        let said = Ok(Life::Over(Over::Said));
        let dir = seat_dir(self.area, &target.seat)?;
        // (A folder goes only when nothing of its seat runs any more.)
        let intent = match load::<Intent>(&dir.join("intent")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && !dir.try_exists()? => return said,
            other => other?,
        };
        if intent.birth != target.birth.to_string() {
            return said;
        }
        if !target.holder.is_running() && load::<Status>(&dir.join(FINISHED)).is_ok() {
            return said;
        }
        let program = matches!(load::<Option<ProcessId>>(&dir.join(left::SHELL)), Ok(Some(_)));
        match self.find(&target.seat, false).now {
            left::Now::Here(status, _) if status.exited => Ok(Life::Exited),
            left::Now::Here(..) => Ok(Life::Running),
            left::Now::Gone if program => Ok(Life::Over(Over::Seen)),
            left::Now::Gone => said,
            left::Now::Unsure(why) => Err(io::Error::other(why)),
        }
    }

    /// Whether this start of the seat is over, all of it: its holder is gone,
    /// and had confirmed the end of what ran there or left nothing of it
    /// running. What it left goes now, if
    /// it has not gone before. `known`: the caller has that confirmation from
    /// elsewhere.
    pub fn over(&self, target: &Target, known: bool) -> io::Result<Over> {
        require(!target.holder.is_running(), "the holder is still running")?;
        let dir = seat_dir(self.area, &target.seat)?;
        let birth = target.birth.to_string();
        // (A folder goes only when nothing of its seat runs any more, and
        // another start of the seat comes only after that.)
        if placement::resume(&self.install, self.area, &target.seat, Some(&birth))?.is_some()
            || !dir.try_exists()?
        {
            return Ok(Over::Said);
        }
        let intent: Intent = load(&dir.join("intent"))?;
        if intent.birth != birth {
            return Ok(Over::Said);
        }
        if load::<Status>(&dir.join(FINISHED)).is_ok() {
            return self.stop(&target.seat, &birth).map(|_| Over::Said);
        }
        if known {
            intent.check(&dir)?;
            let nobody = ProcessId { pid: 0, created: 0 };
            placement::abandon(&self.install, &dir, &intent, target.holder, nobody)?;
            return Ok(Over::Said);
        }
        let program = matches!(load::<Option<ProcessId>>(&dir.join(left::SHELL)), Ok(Some(_)));
        self.clear(&target.seat, target.birth)?;
        Ok(if program { Over::Seen } else { Over::Said })
    }
}
