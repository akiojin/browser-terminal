//! BT-002 FR-47. The writer lock outlives a failed trial, but the old
//! generation must not. No operation of a controller overlaps a transfer;
//! they do not wait for each other, and least of all for a slow seat.
use super::*;
use crate::pty::Answered;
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

    /// Another host is to follow. From here on this one does nothing to any
    /// seat, whatever the answer, until it has taken them back
    /// ([`retake`]). `seats`: all that it has, with what the next one is to
    /// know of each. An error: a holder that runs did
    /// not confirm that nothing of this host reaches it any more.
    pub fn leave(&self, seats: &[(String, Uuid, Option<Option<Answered>>)]) -> io::Result<()> {
        let mut gate = self.writer.ownership.write().unwrap();
        require(gate.is(self.epoch), "superseded writer")?;
        *gate = Ownership::Paused(vec![]);
        // Side by side: one that does not answer costs its time only once.
        thread::scope(|scope| {
            let all: Vec<_> = seats
                .iter()
                .map(|(seat, birth, answered)| (seat, scope.spawn(|| self.let_go(seat, *birth, answered))))
                .collect();
            all.into_iter().try_for_each(|(seat, done)| {
                let done = done.join().unwrap();
                done.map_err(|e| io::Error::other(format!("terminal {seat}: {}", left::said(&e))))
            })
        })
    }

    fn let_go(&self, seat: &str, birth: Uuid, answered: &Option<Option<Answered>>) -> io::Result<()> {
        let dir = seat_dir(self.area, seat)?;
        let intent: Intent = match load(&dir.join("intent")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            intent => intent?,
        };
        if intent.birth != birth.to_string() {
            return Ok(());
        }
        let holder = identity(&dir)?;
        if !holder.is_running() {
            return Ok(());
        }
        // Nobody has it since an earlier handover: this host has not used it
        // again (a tab that is held).
        if let Ok(None) = load::<Option<Generation>>(&dir.join("generation")) {
            return Ok(());
        }
        // (Also that nothing is known. An update does not wait for this:
        // without it the next host answers nothing of what was asked before.)
        let place = dir.join(left::ANSWERED);
        if let Some(Err(e)) = answered.as_ref().map(|answered| save(&place, answered)) {
            crate::log_warn!("terminal {seat}: what it was answered is not handed over: {e}");
            let _ = fs::remove_file(&place);
        }
        match self.request(&dir, &intent, Action::Detach) {
            Err(_) if !holder.is_running() => Ok(()),
            Err(e) => Err(e),
            Ok(_) => require(
                load::<Option<Generation>>(&dir.join("generation"))?.is_none(),
                "it did not let go",
            ),
        }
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

/// The other host did not come after all ([`Controller::leave`]). `false`:
/// this one had not let anything go.
pub fn retake(writer: &Writer) -> bool {
    let mut gate = writer.ownership.write().unwrap();
    let left = matches!(&*gate, Ownership::Paused(targets) if targets.is_empty());
    if left {
        *gate = Ownership::Active(Uuid::new_v4());
    }
    left
}
/// Whether this host has given its seats up.
pub fn has_left(writer: &Writer) -> bool {
    matches!(&*writer.ownership.read().unwrap(), Ownership::Paused(_))
}
