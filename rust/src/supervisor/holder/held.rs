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

    /// Every start that is there, or of which an open request (`asked`) has
    /// to hear; `true`: nothing of its program runs any more. An error: that
    /// cannot be told of all of them.
    pub fn there(&self, asked: &[Target]) -> io::Result<Vec<(Target, bool)>> {
        let held = self.held()?;
        let not = |seat: &str, why| io::Error::other(format!("terminal {seat}: {why}"));
        for seat in &held.unknown {
            match self.look(seat).now {
                left::Now::Gone => {}
                left::Now::Here(_) => return Err(not(seat, "it has only just started".into())),
                left::Now::Unsure(why) => return Err(not(seat, why)),
            }
        }
        let mut all = held.targets;
        all.extend(asked.iter().filter(|a| !all.contains(a)).cloned().collect::<Vec<_>>());
        let mut there = vec![];
        for target in all {
            let ended = match target.holder.is_running() {
                true => match self.look(&target.seat).now {
                    left::Now::Here(status) => status.exited,
                    // (It went just now.)
                    left::Now::Gone => true,
                    left::Now::Unsure(why) => return Err(not(&target.seat, why)),
                },
                false => match self.over(&target, false) {
                    Ok(_) => true,
                    Err(why) => return Err(not(&target.seat, why.to_string())),
                },
            };
            if !target.holder.is_running() && ended && !asked.contains(&target) {
                continue; // (Nothing is left of it.)
            }
            there.push((target, ended));
        }
        Ok(there)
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
