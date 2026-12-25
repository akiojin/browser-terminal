//! Profile management runs in the same actor turn as creation, handover and deletion.
use super::*;
use crate::profiles::Error;
use serde_json::json;
pub type Result = std::result::Result<Json, Error>;

impl Session {
    pub(super) fn apply_launch(&mut self, launch: Option<&Launch>) {
        self.confirmation = uuid::Uuid::new_v4().to_string();
        self.cast_revision = Some(uuid::Uuid::new_v4().to_string());
        self.cwd_tracked = false;
        self.binding = self.binding.applied(launch);
        self.profile = launch.map(|l| l.profile.name.clone());
        // (Straight to them: also a page that waits for the terminal's state
        // may have come back to a tab that it knows.)
        let waited = self.terminal.as_ref().is_some_and(|t| !t.is_served());
        let renewed = std::mem::take(&mut self.kept_said) | waited;
        for (_, tx) in self.clients.drain(..) {
            if renewed {
                let _ = tx.send(Outbound::Text(RENEWED_MSG.into()));
            }
            let _ = tx.send(Outbound::Close);
        }
    }
}

impl Core {
    pub(super) fn reload_catalog(&mut self) {
        self.catalog = self
            .cfg
            .profiles_path
            .as_deref()
            .and_then(|p| Catalog::load(p).ok());
    }

    pub(super) fn resolve_profile(&self, p: &Choice) -> Option<Launch> {
        runtime::resolve(
            p,
            &self.cfg.profiles,
            self.catalog.as_ref(),
            &self.cfg.shell,
        )
    }

    pub(super) fn prune_deleted_profiles(&mut self) {
        let Some(db) = self.catalog.as_mut() else {
            return;
        };
        let retained = |id: &str| {
            self.sessions
                .iter()
                .any(|s| s.binding.managed_id() == Some(id))
                || self
                    .past
                    .iter()
                    .any(|s| s.binding.as_ref().and_then(Binding::managed_id) == Some(id))
        };
        match db.prune_deleted(retained) {
            Ok(true) => {
                self.broadcast_all(&Outbound::Text(r#"{"type":"profiles_changed"}"#.into()))
            }
            Ok(false) => {}
            Err(_) => self.audit(
                "server",
                "server",
                "could not remove unused profile references",
            ),
        }
    }

    pub(super) fn pending_reason(&self, binding: &Binding) -> &'static str {
        let Some(db) = &self.catalog else {
            return "unreadable";
        };
        let Some(id) = binding.managed_id() else {
            return "missing";
        };
        if db.deleted_name(id).is_some() {
            "deleted"
        } else if db.get(id).is_none() {
            "missing"
        } else {
            "spawn_failed"
        }
    }

    fn counts(&self, id: &str) -> [usize; 3] {
        let mut counts = [0; 3];
        for s in &self.sessions {
            if s.binding.managed_id() == Some(id) {
                counts[usize::from(!s.alive)] += 1;
            }
        }
        counts[2] = self
            .past
            .iter()
            .filter(|p| p.binding.as_ref().and_then(Binding::managed_id) == Some(id))
            .count();
        counts
    }

    pub(super) fn manage(&mut self, op: &str, body: Json, key: Option<&str>) -> Result {
        if !self.guard.accepts_work() {
            return Err(Error::Unavailable);
        }
        self.reload_catalog();
        if op == "/profiles/restart" {
            return self.plan_launch(&body, key, true).map(|p| p.preview);
        }
        if op == "/profiles/start" {
            return self.start_held(&body, key);
        }
        let db = self.catalog.as_ref().ok_or(Error::Unavailable)?;
        let config: Vec<_> = self.cfg.profiles.iter().map(|p| p.name.as_str()).collect();
        let id = || body["id"].as_str().ok_or(Error::Invalid);
        let result = match op {
            "/profiles/manage" => {
                let mut list = db.list();
                list["config"] = json!(config);
                for row in list["profiles"].as_array_mut().unwrap() {
                    row["counts"] = json!(self.counts(row["id"].as_str().unwrap()));
                }
                return Ok(list);
            }
            "/profiles/reveal" => {
                let name = body["name"].as_str().ok_or(Error::Invalid)?;
                return Ok(json!({"value":db.reveal(id()?,name).ok_or(Error::Missing)?}));
            }
            "/profiles/delete" => {
                let counts = self.counts(id()?);
                if body["counts"] != json!(counts) {
                    return Err(Error::Conflict);
                }
                let rev = body["revision"].as_u64().ok_or(Error::Invalid)?;
                self.catalog
                    .as_mut()
                    .unwrap()
                    .delete(id()?, rev, counts != [0; 3])?;
                json!({"ok":true})
            }
            "/profiles" => {
                let id = self.catalog.as_mut().unwrap().edit(body, &config)?;
                json!({"id":id})
            }
            _ => return Err(Error::Invalid),
        };
        self.broadcast_all(&Outbound::Text(r#"{"type":"profiles_changed"}"#.into()));
        Ok(result)
    }

    pub(super) fn start_held(&mut self, body: &Json, key: Option<&str>) -> Result {
        let restart::Plan {
            index,
            launch,
            mut cwd,
            preview,
        } = self.plan_launch(body, key, false)?;
        if body["preview"] == true {
            return Ok(preview);
        }
        let id = self.sessions[index].id.clone();
        self.recovery.prepare(&id).map_err(|_| Error::Unavailable)?;
        let mut generation = uuid::Uuid::new_v4();
        let worker = self
            .spawn_shell(&id, generation, &cwd, launch.as_ref())
            .or_else(|err| {
                if cwd == self.cfg.home {
                    return Err(err);
                }
                cwd = self.cfg.home.clone();
                generation = uuid::Uuid::new_v4(); // (each attempt is one of its own)
                self.spawn_shell(&id, generation, &cwd, launch.as_ref())
            })
            .map_err(|_| Error::Unavailable)?;
        if self.recovery.mark(&id, false).is_err() {
            worker.kill();
            return Err(Error::Unavailable);
        }
        let session = &mut self.sessions[index];
        // (Typed for the shell before, which never came to it.)
        if session.owes_input() {
            session.note(EARLY_LOST, self.cfg.scrollback_cap);
        }
        session.generation = generation;
        session.apply_launch(launch.as_ref());
        session.cwd = cwd.to_string_lossy().into_owned();
        session.started(worker);
        session.alive = true;
        session.held = None;
        session.away.clear();
        session.osc7 = Osc7Tracker::default();
        session.titles = TitleTracker::default();
        session.title.clear();
        session.bells = BellTracker::default();
        session.commands.shell_restarted();
        session.images.restart();
        session.sized(INITIAL_COLS, INITIAL_ROWS);
        let suffix = restore_suffix(&session.scrollback);
        session.scrollback.append_marker(&suffix);
        session
            .transcript
            .feed(&suffix, self.cfg.scrollback_cap.saturating_mul(4));
        session.restored_replay = true;
        session.restored_pending_seal = true;
        session.follow_program();
        self.guard.creation_accepted();
        self.audit(&id, "server", "profile: started shell");
        self.persist_now();
        self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.into()));
        Ok(json!({"ok":true}))
    }
}
