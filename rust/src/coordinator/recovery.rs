//! FR-15/16. A separate ID-only barrier for a store we must not write.
//! Keep the original in place during quarantine. There must never be an
//! interval where a crash could turn unreadable evidence into "no file".
use super::*;
use crate::update::journal::write_atomically;
use std::{collections::BTreeSet, fs, io};

#[derive(Default)]
pub(super) struct Recovery {
    path: Option<PathBuf>,
    ids: BTreeSet<String>,
    damaged: bool,
    repair_required: bool,
}

impl Recovery {
    pub(super) fn read(store: &Path, plan: &RestorePlan, readable: bool) -> Self {
        let path = store.with_file_name("restart-pending.json");
        let mut state = Self {
            path: Some(path.clone()),
            ..Self::default()
        };
        match Self::load(&path) {
            Ok(ids) => state.ids = ids,
            Err(_) => {
                state.damaged = true;
                state.ids = plan
                    .sessions
                    .iter()
                    .filter(|s| s.alive)
                    .map(|s| s.id.clone())
                    .collect();
                // Without a restore source there are no IDs to reconstruct.
                // Never turn unreadable evidence into an empty list in that case.
                state.repair_required = !readable || state.rebuild().is_err();
            }
        }
        state
    }

    pub(super) fn diagnostic(&self) -> Option<&'static str> {
        self.damaged.then_some(if self.repair_required {
            "restart-pending.json unreadable; unable to reconstruct pending IDs, original retained"
        } else {
            "restart-pending.json unreadable; original archived, pending IDs rebuilt from the session store"
        })
    }

    fn load(path: &Path) -> io::Result<BTreeSet<String>> {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
            Ok(meta) if !meta.is_file() => return Err(io::ErrorKind::InvalidData.into()),
            Err(e) => return Err(e),
            _ => {}
        }
        let ids: BTreeSet<String> = serde_json::from_slice(&fs::read(path)?)?;
        if ids
            .iter()
            .any(|id| id.trim().is_empty() || id.chars().any(char::is_control))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(ids)
    }

    fn rebuild(&mut self) -> io::Result<()> {
        let path = self.path.as_ref().unwrap();
        if let Ok(repaired) = Self::load(path) {
            self.ids.extend(repaired);
        } else {
            if !fs::symlink_metadata(path)?.is_file() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let copy = path.with_extension(format!("corrupt-{}", uuid::Uuid::new_v4()));
            fs::copy(path, &copy)?;
            fs::OpenOptions::new().write(true).open(copy)?.sync_all()?;
        }
        write_atomically(path, &serde_json::to_vec(&self.ids)?)
    }

    pub(super) fn reason(&self, id: &str) -> Option<&'static str> {
        self.ids.contains(id).then_some(if self.damaged {
            "recovery_unreadable"
        } else {
            "restart_interrupted"
        })
    }

    pub(super) fn prepare(&mut self, id: &str) -> io::Result<()> {
        if self.repair_required && self.ids.contains(id) {
            self.rebuild()?;
            self.repair_required = false;
        }
        Ok(())
    }

    pub(super) fn mark(&mut self, id: &str, hold: bool) -> io::Result<()> {
        if !hold && !self.ids.contains(id) {
            return Ok(());
        }
        let path = self.path.as_ref().ok_or(io::ErrorKind::NotFound)?;
        if self.repair_required {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut next = Self::load(path)?;
        next.extend(self.ids.iter().cloned());
        if hold {
            next.insert(id.into());
        } else {
            next.remove(id);
        }
        write_atomically(path, &serde_json::to_vec(&next)?)?;
        self.ids = next;
        Ok(())
    }
}
