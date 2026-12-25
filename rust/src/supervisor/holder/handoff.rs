//! BT-002 FR-47. The writer lock outlives a failed trial, but the old
//! generation must not. No operation of a controller overlaps a transfer;
//! they do not wait for each other, and least of all for a slow seat.
use super::*;
use query::Target;
use std::sync::RwLockReadGuard;

#[derive(Default)]
pub(in crate::supervisor) enum Ownership {
    #[default]
    Fresh,
    Active(Uuid),
    Paused(Vec<Target>),
}

impl Ownership {
    fn is(&self, epoch: Uuid) -> bool {
        matches!(self, Self::Active(active) if *active == epoch)
    }
    pub(super) fn current(&mut self) -> io::Result<Uuid> {
        if matches!(self, Self::Fresh) {
            *self = Self::Active(Uuid::new_v4());
        }
        match self {
            Self::Active(epoch) => Ok(*epoch),
            _ => Err(io::Error::other("holder operations suspended")),
        }
    }
}

impl<'a> Controller<'a> {
    pub(super) fn active(&self) -> io::Result<RwLockReadGuard<'a, Ownership>> {
        let gate = self.writer.ownership.read().unwrap();
        require(gate.is(self.epoch), "superseded writer")?;
        Ok(gate)
    }

    fn binding(&self, target: &Target) -> io::Result<(PathBuf, Intent)> {
        let expected = &target.expected;
        let dir = seat_dir(self.area, &expected.id)?;
        let intent: Intent = load(&dir.join("intent"))?;
        intent.check(&dir)?;
        require(
            identity(&dir)? == expected.holder
                && intent.birth == Uuid::from_bytes(expected.birth).to_string(),
            "holder or PTY changed",
        )?;
        Ok((dir, intent))
    }

    /// Called with the final save complete, before yielding the port.
    /// Even a partial detach leaves this controller suspended.
    pub fn surrender(&self, targets: &[Target]) -> io::Result<()> {
        let mut gate = self.writer.ownership.write().unwrap();
        require(gate.is(self.epoch), "superseded writer")?;
        require(!targets.is_empty(), "missing surrender targets")?;
        *gate = Ownership::Paused(targets.to_vec());
        for target in targets {
            let (dir, intent) = self.binding(target)?;
            let status = self.request(&dir, &intent, Action::Detach)?;
            require(
                !status.exited
                    && status.holder == target.expected.holder
                    && load::<Option<Generation>>(&dir.join("generation"))?.is_none(),
                "handoff not acknowledged",
            )?;
        }
        Ok(())
    }

    /// A confirmed successor after durable Commit, or the confirmed
    /// predecessor after refusal. The caller supplies the complete snapshot.
    pub fn take_over(writer: &'a Writer, targets: &[Target]) -> io::Result<(Self, Vec<Status>)> {
        let (area, _) = writer
            .held
            .get()
            .ok_or_else(|| io::Error::other("writer required"))?;
        let mut gate = writer.ownership.write().unwrap();
        require(!targets.is_empty(), "missing takeover targets")?;
        match &*gate {
            Ownership::Active(_) => return Err(io::Error::other("writer still active")),
            Ownership::Paused(previous) => {
                require(previous == targets, "handoff inventory changed")?
            }
            Ownership::Fresh => *gate = Ownership::Paused(targets.to_vec()),
        }
        let (install, _) = placement::confirmed()?;
        query::check(area, Ok(targets.to_vec())).map_err(io::Error::other)?;
        let host = Self {
            writer,
            area,
            install,
            epoch: Uuid::new_v4(),
        };
        let mut acquired = Vec::new();
        let mut statuses = Vec::new();
        let result = (|| -> io::Result<()> {
            for target in targets {
                let (dir, intent) = host.binding(target)?;
                acquired.push(dir.clone());
                let status = host.request(&dir, &intent, Action::Inspect)?;
                require(
                    !status.exited
                        && status.holder == target.expected.holder
                        && status.shell.is_running(),
                    "seat no longer alive",
                )?;
                statuses.push(status);
            }
            Ok(())
        })();
        if let Err(e) = result {
            // No controller escapes on partial acquisition. Revoke even
            // the last request if its acknowledgement was lost.
            let mut failure = None;
            for dir in acquired {
                if let Err(error) = save(&dir.join("generation"), &Option::<Generation>::None) {
                    failure = Some(error);
                }
            }
            if let Some(error) = failure {
                return Err(io::Error::other(format!(
                    "{e}; failed to revoke generation: {error}"
                )));
            }
            return Err(e);
        }
        *gate = Ownership::Active(host.epoch);
        Ok((host, statuses))
    }
}
