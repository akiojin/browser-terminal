//! Profile management runs in the same actor turn as creation, handover and deletion.
use super::*;
use crate::profiles::Error;
use serde_json::json;
pub type Result = std::result::Result<Json, Error>;

impl Session {
    pub(super) fn apply_launch(&mut self, launch: Option<&Launch>) {
        self.binding = self.binding.applied(launch);
        self.profile = launch.map(|l| l.profile.name.clone());
        for (_, tx) in self.clients.drain(..) {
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

    fn start_held(&mut self, body: &Json, key: Option<&str>) -> Result {
        let id = body["session"].as_str().ok_or(Error::Invalid)?;
        let i = self
            .sessions
            .iter()
            .position(|s| s.id == id)
            .ok_or(Error::Missing)?;
        let s = &self.sessions[i];
        if !s.binding.profile_pending || !self.allow_input(s, key, "profile-start") {
            return Err(Error::Conflict);
        }
        if body.get("profile_id").is_none() && body.get("profile").is_none() {
            return Err(Error::Invalid);
        }
        let launch = runtime::parse(body)?
            .map(|p| self.resolve_profile(&p).ok_or(Error::Invalid))
            .transpose()?;
        let changed = s.binding.profile_ref.as_ref() != launch.as_ref().map(|l| &l.reference);
        let mut cwd = launch
            .as_ref()
            .filter(|_| changed)
            .and_then(|l| l.profile.cwd.clone())
            .unwrap_or_else(|| PathBuf::from(&s.cwd));
        if !cwd.is_dir() {
            cwd = self.cfg.home.clone();
        }
        let preview = json!({
            "before":s.binding.profile_ref, "after":launch.as_ref().map(|l|&l.reference),
            "name":launch.as_ref().map(|l|&l.profile.name),
            "launch_revision":launch.as_ref().map(|l|&l.revision), "cwd":cwd,
            "fallback":self.cfg.home, "assignment":s.binding.assignment
        });
        if body["preview"] == true {
            return Ok(preview);
        }
        if body
            .get("confirmed")
            .is_some_and(|expected| *expected != preview)
        {
            return Err(Error::Conflict);
        }
        let worker = self
            .spawn_shell(id, &cwd, launch.as_ref())
            .or_else(|err| {
                if cwd == self.cfg.home {
                    return Err(err);
                }
                cwd = self.cfg.home.clone();
                self.spawn_shell(id, &cwd, launch.as_ref())
            })
            .map_err(|_| Error::Unavailable)?;
        let session = &mut self.sessions[i];
        session.apply_launch(launch.as_ref());
        session.cwd = cwd.to_string_lossy().into_owned();
        session.pty = Some(worker);
        session.alive = true;
        let suffix = restore_suffix(&session.scrollback);
        session.scrollback.append_marker(&suffix);
        session
            .transcript
            .feed(&suffix, self.cfg.scrollback_cap.saturating_mul(4));
        session.restored_replay = true;
        session.restored_pending_seal = true;
        self.guard.creation_accepted();
        self.audit(id, "server", "profile: started held session");
        self.persist_now();
        self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.into()));
        Ok(json!({"ok":true}))
    }
}
