//! BT-011 FR-14..16. The actor owns the transition across the disk callback
//! and the old PTY's exit. No actor turn waits for either of those events.
use super::*;
use crate::profiles::Error;
use serde_json::json;
use std::path::Path;
/// How long the new shell waits for the one before and its holder to go, from
/// when it was told to. Its last output is saved first.
const FREE_WITHIN: Duration = Duration::from_secs(15);
type Reply = oneshot::Sender<profile_actions::Result>;

pub(super) struct Restart {
    id: String,
    generation: uuid::Uuid,
    request: Json,
    key: Option<String>,
    stopping: bool,
    /// When a kept terminal has to be gone.
    until: Option<Instant>,
    owner_changed: bool,
    reply: Reply,
}

impl Restart {
    pub(super) fn stopping(&self, generation: uuid::Uuid) -> bool {
        self.generation == generation && self.stopping
    }
}

pub(super) fn interrupted(mut binding: Binding, reason: &str) -> Binding {
    binding.profile_pending = true;
    binding.profile_pending_reason = Some(reason.into());
    binding
}

pub(super) fn requires_resume(b: &Binding) -> bool {
    b.profile_pending
        && matches!(
            b.profile_pending_reason.as_deref(),
            Some("restart_interrupted" | "recovery_unreadable")
        )
}

#[cfg(unix)]
fn usable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(name) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: CString holds the NUL-terminated path throughout access().
    unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(windows)]
fn usable(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    if path.is_dir() {
        return path.read_dir().is_ok();
    }
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut kind = 0;
    // SAFETY: the path is terminated, kind points to a writable DWORD.
    unsafe {
        windows_sys::Win32::Storage::FileSystem::GetBinaryTypeW(wide.as_ptr(), &mut kind) != 0
    }
}

#[cfg(windows)]
fn app_execution_alias(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{
            FindClose, FindFirstFileW, FILE_ATTRIBUTE_REPARSE_POINT, WIN32_FIND_DATAW,
        },
    };
    // GetBinaryTypeW cannot inspect an App Execution Alias. Read its tag
    // without following the link or launching the application.
    const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000001B;
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    if wide.iter().any(|&c| c == b'*' as u16 || c == b'?' as u16) {
        return false;
    }
    // SAFETY: the path is terminated and the output is read only on success.
    unsafe {
        let mut data = std::mem::MaybeUninit::<WIN32_FIND_DATAW>::uninit();
        let handle = FindFirstFileW(wide.as_ptr(), data.as_mut_ptr());
        if handle == INVALID_HANDLE_VALUE {
            return false;
        }
        FindClose(handle);
        let data = data.assume_init();
        data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && data.dwReserved0 == IO_REPARSE_TAG_APPEXECLINK
    }
}

fn executable(program: &str, cwd: &Path, launch: Option<&Launch>) -> bool {
    let path = Path::new(program);
    let check = |mut p: PathBuf| {
        if cfg!(windows) && p.extension().is_none() {
            p.set_extension("exe");
        }
        #[cfg(windows)]
        {
            if p.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
            }) {
                return p.is_file();
            }
            (p.is_file() && usable(&p)) || app_execution_alias(&p)
        }
        #[cfg(unix)]
        {
            p.is_file() && usable(&p)
        }
    };
    if path.components().count() > 1 {
        return check(cwd.join(path));
    }
    // CreateProcess searches the host PATH. POSIX exec searches the child's PATH.
    let mut search = std::env::var_os("PATH");
    #[cfg(unix)]
    if let Some(l) = launch {
        if let Some((_, v)) = l.env.iter().find(|(k, _)| k == "PATH") {
            search = Some(v.into());
        } else if l.unset.iter().any(|k| k == "PATH") {
            search = Some("/bin:/usr/bin".into());
        }
    }
    #[cfg(windows)]
    {
        let _ = launch;
        if let Some(root) = std::env::var_os("SystemRoot") {
            if check(PathBuf::from(root).join("System32").join(path)) {
                return true;
            }
        }
        if search.is_none() {
            search = Some(Default::default());
        }
    }
    search.is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| check(cwd.join(dir).join(path)))
    })
}

pub(super) struct Plan {
    pub index: usize,
    pub launch: Option<Launch>,
    pub cwd: PathBuf,
    pub preview: Json,
}

impl Core {
    pub(super) fn plan_launch(
        &mut self,
        body: &Json,
        key: Option<&str>,
        live: bool,
    ) -> Result<Plan, Error> {
        // (Not whether anybody is served: a restart that was accepted goes on
        // to its new shell.)
        if !self.guard.accepts_work() {
            return Err(Error::Unavailable);
        }
        let id = body["session"].as_str().ok_or(Error::Invalid)?;
        let index = self
            .sessions
            .iter()
            .position(|s| s.id == id)
            .ok_or(Error::Missing)?;
        if live {
            self.refresh_cwd(index);
        }
        let s = &self.sessions[index];
        let unavailable = if live {
            !s.alive || s.pty.is_none()
        } else {
            s.alive || !s.binding.profile_pending || s.restarting
        };
        if unavailable || !self.allow_input(s, key, "profile-start") {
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
        if !cwd.is_dir() || !usable(&cwd) {
            cwd = self.cfg.home.clone();
        }
        if live {
            let program = launch
                .as_ref()
                .map_or(&self.cfg.shell, |l| &l.profile.shell)
                .program
                .as_str();
            if !cwd.is_dir() || !usable(&cwd) || !executable(program, &cwd, launch.as_ref()) {
                return Err(Error::Invalid);
            }
        }
        let persistence = if self.cfg.store.is_none() {
            "disabled"
        } else if self.saves_blocked {
            "blocked"
        } else {
            "saved"
        };
        let preview = json!({
            "session":id,"label":s.user_name.as_ref().unwrap_or(&s.name), "confirmation":s.confirmation,
            "lock":s.lock.as_ref().map(|l|&l.info.revision),
            "before":s.binding.profile_ref, "after":launch.as_ref().map(|l|&l.reference),
            "name":launch.as_ref().map(|l|&l.profile.name),
            "launch_revision":launch.as_ref().map(|l|&l.revision), "cwd":cwd,
            "fallback":self.cfg.home, "assignment":s.binding.assignment, "persistence":persistence
        });
        if body["preview"] != true
            && (live || body.get("confirmed").is_some())
            && body["confirmed"] != preview
        {
            return Err(Error::Conflict);
        }
        Ok(Plan {
            index,
            launch,
            cwd,
            preview,
        })
    }

    pub(super) fn begin_restart(&mut self, request: Json, key: Option<&str>, reply: Reply) {
        if self.restart.is_some() || !self.accepts_work() || !self.restore_executed {
            let _ = reply.send(Err(Error::Conflict));
            return;
        }
        self.reload_catalog();
        let plan = match self.plan_launch(&request, key, true) {
            Ok(plan) => plan,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        let s = &mut self.sessions[plan.index];
        let id = s.id.clone();
        let generation = s.generation;
        s.restarting = true;
        self.restart = Some(Restart {
            id: id.clone(),
            generation,
            request,
            key: key.map(str::to_owned),
            stopping: false,
            until: None,
            owner_changed: false,
            reply,
        });
        self.guard.creation_accepted();
        self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.into()));
        if self.cfg.store.is_none() {
            self.restart_saved(generation, true);
        } else if self.saves_blocked {
            let saved = self.recovery.mark(&id, true).is_ok();
            self.restart_saved(generation, saved);
        } else {
            let snapshot = self.snapshot();
            let events = self.events.clone();
            self.cfg
                .store
                .as_ref()
                .unwrap()
                .save_and_report(snapshot, Some(id), move |saved| {
                    let _ = events.send(Command::RestartSaved { generation, saved });
                });
        }
    }

    pub(super) fn restart_owner_changed(&mut self, id: &str) {
        if let Some(r) = self.restart.as_mut().filter(|r| r.id == id) {
            r.owner_changed = true;
        }
    }

    pub(super) fn restart_saved(&mut self, generation: uuid::Uuid, saved: bool) {
        if !self
            .restart
            .as_ref()
            .is_some_and(|r| r.generation == generation && !r.stopping)
        {
            return;
        }
        let mut r = self.restart.take().unwrap();
        self.reload_catalog();
        let plan = if !saved {
            Err(Error::Unavailable)
        } else if r.owner_changed {
            Err(Error::Conflict)
        } else {
            self.plan_launch(&r.request, r.key.as_deref(), true)
        };
        match plan {
            Err(error) => {
                if let Some(s) = self.session_mut(&r.id) {
                    s.restarting = false;
                }
                if saved && self.saves_blocked {
                    let _ = self.recovery.mark(&r.id, false);
                }
                self.audit(&r.id, "server", "restart cancelled before stopping shell");
                self.persist_now();
                self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.into()));
                let _ = r.reply.send(Err(error));
            }
            Ok(plan) => {
                r.stopping = true;
                self.audit(&r.id, "server", "profile restart: stopping shell");
                let pty = self.sessions[plan.index].pty.as_ref().unwrap();
                pty.kill();
                if pty.retained().is_some() {
                    r.until = Some(Instant::now() + FREE_WITHIN);
                    let events = self.events.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(FREE_WITHIN);
                        let _ = events.send(Command::RestartOverdue { generation });
                    });
                }
                self.restart = Some(r);
            }
        }
    }

    /// Its holder does not even say that the shell has ended. The tab does not
    /// wait for it any longer; it goes when it answers.
    pub(super) fn restart_overdue(&mut self, generation: uuid::Uuid) {
        let ours = |r: &&Restart| r.generation == generation && r.stopping;
        if let Some(id) = self.restart.as_ref().filter(ours).map(|r| r.id.clone()) {
            self.restart_exited(&id);
        }
    }

    pub(super) fn restart_exited(&mut self, id: &str) -> bool {
        if !self.restart.as_ref().is_some_and(|r| r.id == id) {
            return false;
        }
        let mut r = self.restart.take().unwrap();
        let s = self.session_mut(id).unwrap();
        s.restarting = false;
        if !r.stopping {
            let _ = r.reply.send(Err(Error::Conflict));
            return false; // natural exit during the pre-stop save
        }
        // Invalidate the old sink even when the next spawn or marker release fails.
        s.generation = uuid::Uuid::new_v4();
        s.pty = None;
        s.alive = false;
        let kept = s.kept.take();
        // (A shell that did start may have had what was typed.)
        if kept.as_ref().is_some_and(|kept| kept.link.0.pid().is_some()) {
            s.early = Some(Vec::new());
        }
        s.binding = interrupted(s.binding.clone(), "restart_interrupted");
        let Some(kept) = kept else {
            self.start_again(r, true);
            return true;
        };
        // Its seat is the tab's: there is a new one only when it is gone, and
        // it goes only when its output is on disk.
        let generation = s.generation;
        s.restarting = true;
        r.generation = generation;
        r.stopping = false;
        let until = r.until;
        self.restart = Some(r);
        let left = until.map_or(FREE_WITHIN, |at| {
            at.saturating_duration_since(Instant::now())
        });
        let (link, events) = (kept.link.0.clone(), self.events.clone());
        self.release(Some(kept));
        self.persist_now();
        link.await_gone(
            left,
            Box::new(move |gone| {
                let _ = events.send(Command::RestartFree { generation, gone });
            }),
        );
        true
    }

    pub(super) fn restart_free(&mut self, generation: uuid::Uuid, gone: bool) {
        let ours = |r: &mut Restart| r.generation == generation;
        let Some(r) = self.restart.take_if(ours) else {
            return;
        };
        let Some(s) = self.session_mut(&r.id) else {
            let _ = r.reply.send(Err(Error::Missing));
            return;
        };
        s.restarting = false;
        self.start_again(r, gone);
    }

    fn start_again(&mut self, r: Restart, gone: bool) {
        self.reload_catalog();
        let result = if r.owner_changed {
            Err(Error::Conflict)
        } else if !gone {
            self.audit(&r.id, "server", "the terminal before it is still there");
            Err(Error::Unavailable)
        } else {
            self.start_held(&r.request, r.key.as_deref())
        };
        if result.is_err() {
            self.audit(
                &r.id,
                "server",
                "restart interrupted; explicit resume required",
            );
            self.persist_now();
            self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.into()));
        }
        let _ = r.reply.send(result);
    }
}
