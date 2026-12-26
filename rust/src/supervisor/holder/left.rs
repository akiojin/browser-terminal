//! What an earlier host left in the data directory (BT-003 FR-86), seat by
//! seat. The caller has the writer lock, so no other host is there; but
//! holders, programs without their holder, and half-made or half-removed
//! seats can be. Nothing that still runs is touched. A seat of which nothing
//! runs any more is cleared away here.
use super::{super::shutdown, *};
use crate::{
    pty::{Answered, Away},
    session_lock::Lock,
};

/// In the seat's folder: which process the PTY was started with; null from
/// just before that. Without it there never was a program.
pub(super) const SHELL: &str = "shell";
/// What still ran when its end had been asked for: known only to the holder,
/// which can be lost.
pub(super) const RUNNING: &str = "running";
/// The lock of its tab, as the host changed it last.
pub(super) const LOCK: &str = "lock";
/// What its program has the answers to, as the host noted it that let it go for
/// the next one (BT-009 FR-53).
pub(super) const ANSWERED: &str = "answered";
/// A holder that is not told what to start ends by itself before this.
const UNDER_WAY: Duration = Duration::from_secs(90);

/// How long the holders of the login before this one are waited for: until they
/// hear of its end, about 11 s after a logout, and from the start of the wait
/// until they have gone, once they have.
const HEARS: Duration = Duration::from_secs(20);
const LEAVES: Duration = Duration::from_secs(40);

pub(super) const SILENT: &str = "the process that keeps its terminal does not answer";

pub enum Now {
    /// The holder answers, and takes this host as its writer.
    Here(Status, Option<Away>),
    /// Neither the holder nor anything it had started runs any more.
    Gone,
    /// Why nothing may be started in its place.
    Unsure(String),
}

pub struct Found {
    pub seat: String,
    /// `None`: not even that could be read.
    pub birth: Option<Uuid>,
    pub now: Now,
}

impl Controller<'_> {
    /// Every seat there is. An error: something is there that cannot be
    /// told to be a seat, and nothing may be restored or started.
    pub fn left(&self) -> io::Result<Vec<Found>> {
        let _owner = self.active()?;
        self.go_on_clearing()?;
        let seats = self.seats()?;
        self.former_logins_end(&seats);
        // Side by side: one that does not answer costs its time only once.
        Ok(thread::scope(|scope| {
            let looks: Vec<_> = seats
                .iter()
                .map(|seat| scope.spawn(move || self.look(seat)))
                .collect();
            let found = looks.into_iter().map(|look| look.join().unwrap());
            found.collect()
        }))
    }

    /// What a login keeps ends with it. Whoever took that over from the login
    /// after it would have tabs that nothing answers in, and would then lose
    /// them, since nobody tells the end of a login. So it is waited for, and the
    /// tabs get new shells, as at any other time after a logout.
    fn former_logins_end(&self, seats: &[String]) {
        // Whether it has heard of the end. `None`: it is not waited for.
        let goes_on = |seat: &String| {
            let dir = seat_dir(self.area, seat).ok()?;
            let intent: Intent = load(&dir.join("intent")).ok()?;
            let startup: serde_json::Value = load(&dir.join("startup")).ok()?;
            let login = serde_json::from_value::<Login>(startup["login"].clone()).ok()?;
            let ends = intent.watch_login && super::super::identity::boot().ok()? == intent.boot;
            let there = ends && identity(&dir).ok()?.is_running() && login::is_former(&login);
            match load::<Note>(&dir.join(LOGIN_END)).ok() {
                _ if !there => None,
                // (It will hear of nothing.)
                Some(Note::Lost(_)) => None,
                note => Some(note.is_some()),
            }
        };
        let since = Instant::now();
        let mut said = false;
        loop {
            let heard: Vec<_> = seats.iter().filter_map(goes_on).collect();
            if heard.is_empty() {
                return;
            }
            if !std::mem::replace(&mut said, true) {
                crate::log_info!("terminals of the login before this one are still ending: waiting for that");
            }
            let limit = if heard.contains(&true) { LEAVES } else { HEARS };
            if since.elapsed() >= limit {
                crate::log_warn!("terminals of the login before this one have not ended in {} s", limit.as_secs());
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// What had been cleared away only in part when it was cut off.
    pub(super) fn go_on_clearing(&self) -> io::Result<()> {
        for seat in placement::receipts(self.area)? {
            // (If it fails its folder is still there, or the receipt: the
            // seat cannot be used again before that.)
            if let Err(e) = placement::resume(&self.install, self.area, &seat, None) {
                crate::log_warn!("terminal {seat}: clearing it away failed: {e}");
            }
        }
        Ok(())
    }

    /// The folders of the seats. An error: something unknown is among them.
    pub(super) fn seats(&self) -> io::Result<Vec<String>> {
        let state = self.area.join(super::super::STATE);
        match state.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e),
            Ok(there) => require(there.is_dir(), "the place of the terminals is no directory")?,
        }
        placement::forget_visitors(&state);
        let mut seats = vec![];
        for entry in fs::read_dir(&state)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            // (A quit that is not over holds the restore by itself.)
            if [super::super::RECORDS, shutdown::DIR].contains(&name.as_str()) {
                continue;
            }
            let known = seat_dir(self.area, &name).is_ok() && entry.file_type()?.is_dir();
            require(known, "something unknown is among the terminals")?;
            seats.push(name);
        }
        Ok(seats)
    }

    /// Beside the seat, for whoever comes when this host is gone. (Only the
    /// host changes it, so its holder is not asked.)
    pub fn keep_lock(&self, seat: &str, birth: Uuid, lock: &Option<Lock>) -> io::Result<()> {
        let _owner = self.active()?;
        save(&self.of(seat, birth)?.join(LOCK), lock)
    }
    /// `None`: none was kept yet.
    pub fn kept_lock(&self, seat: &str, birth: Uuid) -> io::Result<Option<Option<Lock>>> {
        let _owner = self.active()?;
        match load(&self.of(seat, birth)?.join(LOCK)) {
            Ok(lock) => Ok(Some(lock)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    /// See [`ANSWERED`]. (It says nothing about what this host answers: it is
    /// not left there for one after it.)
    pub fn was_answered(&self, seat: &str, birth: Uuid) -> io::Result<Option<Answered>> {
        let _owner = self.active()?;
        let note = self.of(seat, birth)?.join(ANSWERED);
        match load(&note) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            answered => {
                // (It counts only as long as it is known who let go last.)
                if let Err(e) = fs::remove_file(&note) {
                    crate::log_warn!("terminal {seat}: a note cannot be removed: {e}");
                }
                answered
            }
        }
    }
    fn of(&self, seat: &str, birth: Uuid) -> io::Result<PathBuf> {
        let dir = seat_dir(self.area, seat)?;
        let intent: Intent = load(&dir.join("intent"))?;
        require(intent.birth == birth.to_string(), "seat was replaced")?;
        Ok(dir)
    }

    /// Of a seat whose holder was lost: an error if anything of it may still
    /// run.
    pub fn clear(&self, seat: &str, birth: Uuid) -> io::Result<()> {
        let _owner = self.active()?;
        let dir = seat_dir(self.area, seat)?;
        let known = |dir| load::<Intent>(dir).is_ok_and(|i| i.birth != birth.to_string());
        if !dir.try_exists()? || known(&dir.join("intent")) {
            return Ok(()); // (that is another one's)
        }
        match self.look(seat).now {
            Now::Gone => Ok(()),
            Now::Here(..) => Err(io::Error::other("its holder answers")),
            Now::Unsure(why) => Err(io::Error::other(why)),
        }
    }

    fn look(&self, seat: &str) -> Found {
        self.find(seat, true)
    }

    /// `clear`: what is left of one that is gone goes now.
    pub(super) fn find(&self, seat: &str, clear: bool) -> Found {
        let mut birth = None;
        let now = self
            .judge(seat, &mut birth, clear)
            .unwrap_or_else(|e| Now::Unsure(said(&e)));
        Found {
            seat: seat.to_owned(),
            birth,
            now,
        }
    }

    pub(super) fn judge(&self, seat: &str, birth: &mut Option<Uuid>, clear: bool) -> io::Result<Now> {
        let dir = seat_dir(self.area, seat)?;
        placement::forget_visitors(&dir);
        let half = placement::cut_off(&dir)?;
        if fs::read_dir(&dir)?.count() == half.len() {
            // It could not even be said what was about to start.
            if !clear {
                return Ok(Now::Gone);
            }
            half.iter().try_for_each(fs::remove_file)?;
            fs::remove_dir(&dir)?;
            return Ok(Now::Gone);
        }
        let intent = load::<Intent>(&dir.join("intent"));
        let intent = intent.and_then(|intent| intent.check(&dir).map(|()| intent));
        // (Nothing else says since when it is there.)
        let intent = intent.map_err(|e| {
            io::Error::other(format!(
                "{}; if that is still so after a restart of the computer, delete the folder {}",
                said(&e),
                dir.display()
            ))
        })?;
        *birth = Some(Uuid::parse_str(&intent.birth).map_err(io::Error::other)?);
        let gone = |holder, shell| {
            if clear {
                placement::abandon(&self.install, &dir, &intent, holder, shell)?;
            }
            Ok(Now::Gone)
        };
        let nobody = ProcessId { pid: 0, created: 0 };
        let holder = identity(&dir);
        if intent.boot != super::super::identity::boot()? {
            return gone(holder.unwrap_or(nobody), nobody);
        }
        let shell = match load::<Option<ProcessId>>(&dir.join(SHELL)) {
            Ok(Some(shell)) => Some(shell),
            Ok(None) if dir.join(NOT_STARTED).try_exists()? => Some(nobody),
            Ok(None) => None,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(nobody),
            Err(e) => return Err(e),
        };
        let Ok(holder) = holder else {
            // (A program that was started had a holder that can be named.)
            require(
                shell == Some(nobody),
                "it cannot be read which process keeps its terminal",
            )?;
            // It was being started. It may still come, and then goes.
            let since = fs::metadata(dir.join("intent"))?.modified()?.elapsed();
            require(
                since.is_ok_and(|since| since > UNDER_WAY),
                "it was still being started",
            )?;
            return gone(nobody, nobody);
        };
        if holder.is_running() {
            // (The request makes this host the last one.)
            let last = load::<Option<Generation>>(&dir.join("generation"));
            let last = last.ok().flatten().map(|generation| generation.host);
            match self.exchange(&dir, &intent, Action::Inspect, |_, _| Ok(())) {
                Ok(Reply {
                    status, away_ms, ..
                }) => {
                    let away = away_ms.filter(|_| last != Some(ProcessId::current()));
                    let since = |ms| SystemTime::now().checked_sub(Duration::from_millis(ms));
                    let away = away.and_then(since).map(|since| Away {
                        since,
                        let_go: last.is_none(),
                        over: status.exited,
                    });
                    return Ok(Now::Here(status, away));
                }
                // (It may have gone just now.)
                Err(_) if holder.is_running() => return Err(io::Error::other(SILENT)),
                Err(_) => {}
            }
        }
        let shell = shell.ok_or_else(|| io::Error::other("its program may have been started"))?;
        if shell == nobody {
            return gone(holder, nobody);
        }
        if shell.is_running() {
            return Err(io::Error::other(format!(
                "its program (PID {}) still runs, but its terminal is lost",
                shell.pid
            )));
        }
        require(
            !has_session(shell)?,
            "processes that its program had started still run",
        )?;
        let running = match load::<Vec<ProcessId>>(&dir.join(RUNNING)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => vec![],
            running => running?,
        };
        let running = running.iter().filter(|p| p.is_running());
        let pids: Vec<_> = running.map(|p| p.pid.to_string()).collect();
        if !pids.is_empty() {
            return Err(io::Error::other(format!(
                "what its program had started still runs (PID {})",
                pids.join(", ")
            )));
        }
        gone(holder, shell)
    }
}

/// Whether nothing of what is left runs any more, neither a holder nor what
/// one had started. For whoever has not the writer lock: it only looks, and
/// asks nobody. An error: it cannot be told.
pub fn nothing_runs(area: &Path) -> io::Result<bool> {
    for seat in super::query::seats(area)? {
        let dir = seat_dir(area, &seat)?;
        if fs::read_dir(&dir)?.count() == placement::cut_off(&dir)?.len() {
            continue; // (Nothing had been started.)
        }
        let intent = load::<Intent>(&dir.join("intent"))?;
        intent.check(&dir)?;
        if intent.boot != super::super::identity::boot()? {
            continue;
        }
        // (First: what it writes last is read after it has gone.)
        if identity(&dir)?.is_running() {
            return Ok(false);
        }
        let shell = match load::<Option<ProcessId>>(&dir.join(SHELL)) {
            Ok(Some(shell)) => Some(shell),
            Ok(None) if dir.join(NOT_STARTED).try_exists()? => None,
            Ok(None) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let running = match load::<Vec<ProcessId>>(&dir.join(RUNNING)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => vec![],
            running => running?,
        };
        if shell.iter().chain(&running).any(ProcessId::is_running) {
            return Ok(false);
        }
        if shell.map_or(Ok(false), has_session)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// For a person: what the system calls an answer that did not come says little.
pub(in crate::supervisor) fn silent(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => SILENT.into(),
        _ => e.to_string(),
    }
}

/// The same for what is found of an earlier host.
pub(super) fn said(e: &io::Error) -> String {
    if silent(e) == SILENT {
        return SILENT.into();
    }
    let kind = matches!(
        e.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    );
    match e.raw_os_error().is_some() || kind {
        true => format!("what was noted down about its terminal cannot be read ({e})"),
        false => e.to_string(),
    }
}

/// Whether anything of its terminal's session still runs.
#[cfg(unix)]
fn has_session(leader: ProcessId) -> io::Result<bool> {
    crate::pty::family::session_runs(leader.pid as libc::pid_t)
}
/// The holder had them in a job that ends with it.
#[cfg(windows)]
fn has_session(_: ProcessId) -> io::Result<bool> {
    Ok(false)
}
