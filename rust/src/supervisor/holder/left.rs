//! What an earlier host left in the data directory (BT-003 FR-86), seat by
//! seat. The caller has the writer lock, so no other host is there; but
//! holders, programs without their holder, and half-made or half-removed
//! seats can be. Nothing that still runs is touched. A seat of which nothing
//! runs any more is cleared away here.
use super::{super::shutdown, *};
use crate::session_lock::Lock;

/// In the seat's folder: which process the PTY was started with; null from
/// just before that. Without it there never was a program.
pub(super) const SHELL: &str = "shell";
/// The lock of its tab, as the host changed it last.
pub(super) const LOCK: &str = "lock";
/// A holder that is not told what to start ends by itself before this.
const UNDER_WAY: Duration = Duration::from_secs(90);

pub(super) const SILENT: &str = "the process that keeps its terminal does not answer";

pub enum Now {
    /// The holder answers, and takes this host as its writer.
    Here(Status),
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
            Now::Here(_) => Err(io::Error::other("its holder answers")),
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

    fn judge(&self, seat: &str, birth: &mut Option<Uuid>, clear: bool) -> io::Result<Now> {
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
            match self.request(&dir, &intent, Action::Inspect) {
                Ok(status) => return Ok(Now::Here(status)),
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
        gone(holder, shell)
    }
}

/// For a person: what the system calls an error says little.
pub(super) fn said(e: &io::Error) -> String {
    if matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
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

/// Whether anything of the terminal session that `leader` began still runs.
/// The number is not given out again before that.
#[cfg(unix)]
fn has_session(leader: ProcessId) -> io::Result<bool> {
    if created_at(leader.pid).is_some() {
        return Ok(false);
    }
    let session = leader.pid as libc::pid_t;
    // SAFETY: asks for a number only.
    let of = |pid: libc::pid_t| unsafe { libc::getsid(pid) };
    // (One that has ended and that nobody has asked about yet does nothing
    // any more.)
    Ok(processes()?
        .into_iter()
        .any(|pid| pid > 0 && of(pid) == session && !ended(pid)))
}
/// The holder had them in a job that ends with it.
#[cfg(windows)]
fn has_session(_: ProcessId) -> io::Result<bool> {
    Ok(false)
}

#[cfg(target_os = "macos")]
fn ended(pid: libc::pid_t) -> bool {
    // SAFETY: plain data, filled in by the call for its size.
    unsafe {
        let mut info: libc::proc_bsdshortinfo = std::mem::zeroed();
        let size = std::mem::size_of_val(&info) as libc::c_int;
        let got = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdshortinfo).cast(),
            size,
        );
        got == size && info.pbsi_status == libc::SZOMB
    }
}
#[cfg(all(unix, not(target_os = "macos")))]
fn ended(pid: libc::pid_t) -> bool {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    // (The name before it can hold anything.)
    stat.rsplit(')')
        .next()
        .is_some_and(|rest| rest.trim_start().starts_with('Z'))
}

#[cfg(target_os = "macos")]
fn processes() -> io::Result<Vec<libc::pid_t>> {
    // SAFETY: without a buffer the call only counts.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    // (Some may have been added since.)
    let mut pids = vec![0 as libc::pid_t; count as usize + 256];
    let size = std::mem::size_of_val(&pids[..]) as libc::c_int;
    // SAFETY: a buffer of the size given.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    pids.truncate(count as usize);
    Ok(pids)
}
#[cfg(all(unix, not(target_os = "macos")))]
fn processes() -> io::Result<Vec<libc::pid_t>> {
    let all = fs::read_dir("/proc")?.flatten();
    Ok(all
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect())
}
