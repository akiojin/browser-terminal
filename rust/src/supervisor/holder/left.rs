//! Of a seat whose holder was lost: whether anything of it still runs. A
//! seat of which nothing does is cleared away.
use super::*;

/// In the seat's folder: which process the PTY was started with; null from
/// just before that. Without it there never was a program.
pub(super) const SHELL: &str = "shell";
/// A holder that is not told what to start ends by itself before this.
const UNDER_WAY: Duration = Duration::from_secs(90);

impl Controller<'_> {
    /// Of a seat whose holder was lost: an error if anything of it may still
    /// run.
    pub fn clear(&self, seat: &str, birth: Uuid) -> io::Result<()> {
        let _owner = self.active()?;
        let dir = seat_dir(self.area, seat)?;
        if !dir.try_exists()? {
            return Ok(());
        }
        let half = placement::cut_off(&dir)?;
        if fs::read_dir(&dir)?.count() == half.len() {
            // It could not even be said what was about to start.
            half.iter().try_for_each(fs::remove_file)?;
            return fs::remove_dir(&dir);
        }
        let intent: Intent = load(&dir.join("intent"))?;
        intent.check(&dir)?;
        if intent.birth != birth.to_string() {
            return Ok(()); // (another one's)
        }
        let nobody = ProcessId { pid: 0, created: 0 };
        let gone = |holder, shell| placement::abandon(&self.install, &dir, &intent, holder, shell);
        let shell = match load::<Option<ProcessId>>(&dir.join(SHELL)) {
            Ok(Some(shell)) => Some(shell),
            Ok(None) if dir.join(NOT_STARTED).try_exists()? => Some(nobody),
            Ok(None) => return Err(io::Error::other("its program may have been started")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let Ok(holder) = identity(&dir) else {
            require(shell.is_none(), "it cannot be read whose it is")?;
            // It was being started. It may still come, and then goes.
            let since = fs::metadata(dir.join("intent"))?.modified()?.elapsed();
            require(
                since.is_ok_and(|since| since > UNDER_WAY),
                "it may still be starting",
            )?;
            return gone(nobody, nobody);
        };
        require(!holder.is_running(), "its holder is still there")?;
        let Some(shell) = shell.filter(|shell| *shell != nobody) else {
            return gone(holder, nobody);
        };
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
