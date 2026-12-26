//! The POSIX PTY (Linux, macOS): `openpty`, the shell as the leader of a
//! session of its own with the slave as its controlling terminal.
//!
//! The reference is what the Node server gets from node-pty, and the shape
//! is the Windows implementation's (`conpty.rs`): the same trait, the same
//! "publish nothing before the spawn is committed", the same "exactly one
//! `Exited`, after the last output".
//!
//! Terminal settings: the ones node-pty applies to a new terminal (its
//! `pty.cc`), so a session behaves as it does under the Node server —
//! notably `IUTF8`, without which the kernel's line editing erases one byte
//! of a multi-byte character per backspace.
//!
//! End of stream. The master reads EOF (macOS) or `EIO` (Linux) once every
//! process that had the slave open has closed it; whatever the shell wrote
//! before it exited is delivered before that. This is the usual end, and it
//! loses nothing. A program the shell left running in the background keeps
//! the slave open, though, and the end would never come: so once the shell
//! itself has exited (a waiter thread sees that), the reader reads on only
//! while output keeps arriving, for at most [`DRAIN_AFTER_EXIT`] from the
//! moment the exit was seen, and then reports the exit. node-pty does the
//! same with the same bound. The other way round — the stream ends while
//! the shell still runs, because it closed its terminal — is not an exit:
//! the reader then waits for the shell itself.
//!
//! No file descriptor of this process reaches a shell (a shell holding
//! another session's master would keep that session's stream from ever
//! ending): the terminal's descriptors are close-on-exec, [`SPAWN_LOCK`]
//! keeps a fork from falling between opening a terminal and marking it, and
//! the child marks every descriptor above stderr itself before it starts
//! the shell — whoever opened it, and however.
//!
//! Sources: POSIX and the Linux/macOS manual pages. The retired `rust-impl`
//! branch used the `portable-pty` crate for this; nothing of it is reused —
//! the terminal is opened directly here, as on Windows (spike S5).

#[cfg(target_os = "macos")]
#[doc(hidden)]
pub use super::family::traced;
use super::{family::Family, CwdReader, EndAll, EndHandle, EventSink, KillHandle, Pty, PtyBackend, PtyEvent, SpawnSpec, NOT_INHERITED};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the reader keeps reading after the shell has exited while
/// something else still holds the terminal open (see the module docs).
const DRAIN_AFTER_EXIT: Duration = Duration::from_millis(200);

/// How long a shell gets to end on `SIGHUP` before it is ended by
/// `SIGKILL`. `SIGHUP` is what the Node server sends, and it lets a shell
/// save its history; a program that ignores it must still not survive its
/// session.
pub const KILL_GRACE: Duration = Duration::from_secs(2);

/// Held from opening a terminal until its descriptors are close-on-exec and
/// the shell is started: no fork of this process can inherit a descriptor
/// that is not marked yet.
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

pub struct UnixPtyBackend;

impl PtyBackend for UnixPtyBackend {
    fn spawn(&self, spec: &SpawnSpec, sink: EventSink) -> io::Result<Box<dyn Pty>> {
        spawn(spec, sink).map(|pty| Box::new(pty) as Box<dyn Pty>)
    }
}

/// The same for a terminal that is kept, and how it is ended.
pub fn retained(spec: &SpawnSpec, sink: EventSink) -> io::Result<(Box<dyn Pty>, EndAll)> {
    retained_where(spec, sink, |_| true)
}

/// For the tests: a process that is not to be ended stands for one that the
/// system does not end yet.
#[doc(hidden)]
pub fn retained_where(
    spec: &SpawnSpec,
    sink: EventSink,
    may_be_ended: impl Fn(libc::pid_t) -> bool + Send + 'static,
) -> io::Result<(Box<dyn Pty>, EndAll)> {
    let pty = spawn(spec, sink)?;
    let shell = pty.shell.clone();
    Ok((Box::new(pty), Box::new(move || end_all(&shell, &may_be_ended))))
}

fn start_thread(name: String, body: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new().name(name).spawn(body).map(drop)
}

/// Retry a libc call that fails with `EINTR`; -1 becomes the OS error.
fn retry(mut call: impl FnMut() -> libc::c_int) -> io::Result<libc::c_int> {
    loop {
        let r = call();
        if r != -1 {
            return Ok(r);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// The terminal settings node-pty gives a new terminal.
fn terminal_settings() -> libc::termios {
    // SAFETY: termios is plain data; every field that matters is set below.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    t.c_iflag = libc::ICRNL | libc::IXON | libc::IXANY | libc::IMAXBEL | libc::BRKINT | libc::IUTF8;
    t.c_oflag = libc::OPOST | libc::ONLCR;
    t.c_cflag = libc::CREAD | libc::CS8 | libc::HUPCL;
    t.c_lflag = libc::ICANON
        | libc::ISIG
        | libc::IEXTEN
        | libc::ECHO
        | libc::ECHOE
        | libc::ECHOK
        | libc::ECHOKE
        | libc::ECHOCTL;
    let cc = &mut t.c_cc;
    cc[libc::VEOF] = 4;
    cc[libc::VEOL] = libc::_POSIX_VDISABLE;
    cc[libc::VEOL2] = libc::_POSIX_VDISABLE;
    cc[libc::VERASE] = 0x7f;
    cc[libc::VWERASE] = 23;
    cc[libc::VKILL] = 21;
    cc[libc::VREPRINT] = 18;
    cc[libc::VINTR] = 3;
    cc[libc::VQUIT] = 0x1c;
    cc[libc::VSUSP] = 26;
    cc[libc::VSTART] = 17;
    cc[libc::VSTOP] = 19;
    cc[libc::VLNEXT] = 22;
    cc[libc::VDISCARD] = 15;
    cc[libc::VMIN] = 1;
    cc[libc::VTIME] = 0;
    #[cfg(target_os = "macos")]
    {
        cc[libc::VDSUSP] = 25;
        cc[libc::VSTATUS] = 20;
    }
    // SAFETY: `t` is a valid termios.
    unsafe {
        libc::cfsetispeed(&mut t, libc::B38400);
        libc::cfsetospeed(&mut t, libc::B38400);
    }
    t
}

fn window_size(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 }
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on a descriptor this function's caller owns.
    unsafe {
        let flags = retry(|| libc::fcntl(fd, libc::F_GETFD))?;
        retry(|| libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC))?;
    }
    Ok(())
}

/// One past the highest descriptor number the child has to look at: a
/// margin above the highest one open now (other threads may open more
/// until the fork), never more than the process may have. However high
/// that highest one is, it is covered: only the fallback, for a system
/// that cannot list the open descriptors, is capped.
///
/// The margin matters because the walk happens between fork and exec, and
/// in that window the child holds a copy of everything the process has
/// open — a lock file included. Walking the whole limit (65,536 on a CI
/// machine) kept such a copy alive for milliseconds.
fn descriptor_limit() -> RawFd {
    const MARGIN: RawFd = 256;
    const AT_MOST: libc::rlim_t = 65_536;
    // SAFETY: getrlimit writes the struct it is given.
    let limit = unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur
        } else {
            1024
        }
    };
    let limit = limit.min(RawFd::MAX as libc::rlim_t) as RawFd;
    let listing = if cfg!(target_os = "linux") { "/proc/self/fd" } else { "/dev/fd" };
    let highest = std::fs::read_dir(listing).ok().and_then(|entries| {
        entries.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<RawFd>().ok()).max()
    });
    match highest {
        Some(highest) => highest.saturating_add(MARGIN).min(limit),
        // No listing (no /proc): the whole range, as far as a walk can go.
        None => limit.min(AT_MOST as RawFd),
    }
}

/// Open a terminal: (master, slave), both close-on-exec. Call with
/// [`SPAWN_LOCK`] held.
fn open_terminal(cols: u16, rows: u16) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let mut settings = terminal_settings();
    let mut size = window_size(cols, rows);
    // SAFETY: the out-pointers are valid for the call; the name is not asked for.
    let r = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), &mut settings, &mut size) };
    if r == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty succeeded, so both are open descriptors nobody else owns.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    set_cloexec(master.as_raw_fd())?;
    set_cloexec(slave.as_raw_fd())?;
    Ok((master, slave))
}

/// The shell process. Its pid is only ever used while the process has not
/// been reaped — after that the number may belong to another process.
struct Shell {
    pid: libc::pid_t,
    /// False once the process has been reaped. Signals and the cwd lookup
    /// hold this lock, and so does the reaping itself.
    unreaped: Mutex<bool>,
    /// Set by the first kill: when the shell is ended by `SIGKILL` if the
    /// hangup has not ended it.
    kill_at: Mutex<Option<Instant>>,
    /// What [`end_all`] is ending, until all of it has ended.
    family: Mutex<Option<Family>>,
}

impl Shell {
    fn signal(&self, signal: libc::c_int) {
        let unreaped = self.unreaped.lock().unwrap();
        if *unreaped {
            // SAFETY: the pid is this process's own unreaped child.
            unsafe { libc::kill(self.pid, signal) };
        }
    }

    /// Block until the process has exited, then reap it.
    fn wait(&self) {
        // First wait WITHOUT reaping, so the pid stays the shell's while
        // the lock is not held; then reap under the lock.
        // SAFETY: siginfo is plain data, written by the call.
        let _ = retry(|| unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(libc::P_PID, self.pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT)
        });
        let mut unreaped = self.unreaped.lock().unwrap();
        let mut status = 0;
        // SAFETY: waits for this process's own child.
        let _ = retry(|| unsafe { libc::waitpid(self.pid, &mut status, 0) });
        *unreaped = false;
    }

    fn reaped(&self) -> bool {
        !*self.unreaped.lock().unwrap()
    }

    /// Wait for the shell to be reaped, until `deadline` at the latest;
    /// whether it was.
    fn reaped_by(&self, deadline: Instant) -> bool {
        loop {
            if self.reaped() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn cwd(&self) -> Option<PathBuf> {
        let unreaped = self.unreaped.lock().unwrap();
        if !*unreaped {
            return None;
        }
        process_cwd(self.pid)
    }
}

/// End the shell: `SIGHUP` now, `SIGKILL` if it is still there after
/// [`KILL_GRACE`]. Returns at once.
fn kill(shell: &Arc<Shell>) {
    kill_at(shell);
}

/// [`kill`], and when the `SIGKILL` is due.
fn kill_at(shell: &Arc<Shell>) -> Instant {
    let mut kill_at = shell.kill_at.lock().unwrap();
    if let Some(at) = *kill_at {
        // Asked before. No second hangup: a shell that is saving its
        // history on the first one may be back at the default action, and
        // would be cut short by another.
        return at;
    }
    shell.signal(libc::SIGHUP);
    let at = Instant::now() + KILL_GRACE;
    *kill_at = Some(at);
    let timer = {
        let shell = shell.clone();
        start_thread(format!("pty-kill-{}", shell.pid), move || {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            shell.signal(libc::SIGKILL);
        })
    };
    if timer.is_err() {
        // Nothing would send the SIGKILL later: the grace is given up,
        // the end of the shell is not.
        shell.signal(libc::SIGKILL);
    }
    at
}

/// How long [`end`] waits for a shell it has sent `SIGKILL` to be reaped.
/// (The signal cannot be ignored; this only bounds the wait for the
/// bookkeeping.)
const REAP_AFTER_KILL: Duration = Duration::from_secs(1);

/// End the shell and wait until it is gone: for a server that is about to
/// exit, where the thread [`kill`] leaves behind would die with the process
/// before its `SIGKILL` — and a shell that ignores the hangup would outlive
/// the server. Blocks until the shell has been reaped, for [`KILL_GRACE`]
/// counted from the first kill at the most, then sends the `SIGKILL` itself.
fn end(shell: &Arc<Shell>) {
    let at = kill_at(shell);
    if shell.reaped_by(at) {
        return;
    }
    shell.signal(libc::SIGKILL);
    shell.reaped_by(Instant::now() + REAP_AFTER_KILL);
}

/// How long each request to [`end_all`] goes on after the grace.
const END_ALL: Duration = Duration::from_secs(3);

/// End the shell, and all that it has started ([`Family`]). Like a shell it
/// gets [`KILL_GRACE`] to end by itself. Where the shell had ended by itself
/// before, what the user left running on purpose (`nohup`) stays, as after
/// any other terminal.
fn end_all(shell: &Arc<Shell>, may_be_ended: &dyn Fn(libc::pid_t) -> bool) -> io::Result<Vec<u32>> {
    // (Locked for the whole of it. What it knows stays for the next time.)
    let mut known = shell.family.lock().unwrap();
    if known.is_none() {
        let unreaped = shell.unreaped.lock().unwrap();
        // The number stands for the shell only until that is reaped: now it
        // had ended by itself, or all of it was ended before.
        if !*unreaped {
            return Ok(vec![]);
        }
        *known = Some(Family::of(shell.pid));
    }
    let family = known.as_mut().unwrap();
    // Before the hangup: afterwards nobody knows who had started whom.
    family.look()?;
    let at = kill_at(shell);
    let until = at.max(Instant::now()) + END_ALL;
    let mut told = false;
    let mut nothing_left = false;
    loop {
        let left = family.look()?;
        let now = Instant::now();
        // (Those of others got the hangup too, and may be about to end.)
        if left.ours.is_empty() && shell.reaped() && (left.others.is_empty() || now >= at) {
            // (Twice: one look can fall between a program that ends and what
            // it had just started.)
            if std::mem::replace(&mut nothing_left, true) {
                *known = None;
                return Ok(left.others.iter().map(|pid| *pid as u32).collect());
            }
        } else {
            nothing_left = false;
        }
        if now >= until {
            return Err(io::Error::other(super::StillRuns(left.ours.iter().map(|(pid, _)| *pid as u32).collect())));
        }
        let ours = left.ours.iter().filter(|(pid, _)| may_be_ended(*pid));
        if now >= at {
            ours.for_each(|(pid, _)| family.signal(*pid, libc::SIGKILL));
        } else if (shell.reaped() || now + KILL_GRACE / 2 >= at) && !told {
            // The hangup of the terminal does not reach another session. (In
            // its own one it did, and a second one could cut short what a
            // program does on the first.) A shell that takes long over it
            // does not use up the time of the others.
            told = true;
            let apart = ours.filter(|(_, session)| *session != shell.pid);
            apart.for_each(|(pid, _)| family.signal(*pid, libc::SIGHUP));
        }
        std::thread::sleep(Duration::from_millis(if now >= at { 5 } else { 20 }));
    }
}

/// The working directory of a process of this user, read from the OS: what
/// the Node server reads with `/proc/<pid>/cwd` (Linux) and `lsof` (macOS).
#[cfg(target_os = "linux")]
pub fn process_cwd(pid: libc::pid_t) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// macOS: the same answer `lsof -a -p <pid> -d cwd` gives, asked of the
/// kernel directly (no child process, so it can be read on demand).
#[cfg(target_os = "macos")]
pub fn process_cwd(pid: libc::pid_t) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    // SAFETY: the struct is plain data; the call writes at most `size` bytes.
    let info = unsafe {
        let mut info: libc::proc_vnodepathinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, &mut info as *mut _ as *mut libc::c_void, size);
        if n != size {
            return None;
        }
        info
    };
    let bytes: Vec<u8> =
        info.pvi_cdir.vip_path.iter().flatten().map(|&c| c as u8).take_while(|&b| b != 0).collect();
    (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_cwd(_pid: libc::pid_t) -> Option<PathBuf> {
    None
}

/// `poll` until one of `fds` is ready or `deadline` has passed. The time
/// left is taken from the deadline again after every interruption by a
/// signal, so interruptions cannot stretch the wait.
fn poll_until(fds: &mut [libc::pollfd], deadline: Option<Instant>) -> io::Result<()> {
    loop {
        let millis = match deadline {
            None => -1,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    0
                } else {
                    // Rounded up: a remaining fraction of a millisecond
                    // must not turn into a busy loop.
                    left.as_millis().min(i32::MAX as u128 - 1) as libc::c_int + 1
                }
            }
        };
        // SAFETY: `fds` is valid for its length.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
        if r != -1 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Wait until `fd` (and, when given, `other`) is readable or at its end.
/// `Ok((fd_ready, other_ready))`; both false when `deadline` passed first.
fn wait_readable(fd: RawFd, other: Option<RawFd>, deadline: Option<Instant>) -> io::Result<(bool, bool)> {
    let events = libc::POLLIN;
    let mut fds = [
        libc::pollfd { fd, events, revents: 0 },
        libc::pollfd { fd: other.unwrap_or(-1), events, revents: 0 },
    ];
    let count = if other.is_some() { 2 } else { 1 };
    poll_until(&mut fds[..count], deadline)?;
    // An error or a hangup counts as ready: the read that follows sees it.
    Ok((fds[0].revents != 0, fds[1].revents != 0))
}

/// Write all of `data` to the terminal, which is in non-blocking mode.
/// When the terminal takes no more (nothing reads the other side), wait
/// for room — or for `stopped` to become readable (its other end closed:
/// the session's exit has been reported), which ends the write with an
/// error. Without that, a write to a terminal whose shell is gone but
/// which a program left behind still holds, unread, would wait for ever,
/// and with it the worker thread and the terminal itself.
fn write_until_stopped(mut terminal: &File, stopped: RawFd, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        match terminal.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut fds = [
                    libc::pollfd { fd: terminal.as_raw_fd(), events: libc::POLLOUT, revents: 0 },
                    libc::pollfd { fd: stopped, events: libc::POLLIN, revents: 0 },
                ];
                poll_until(&mut fds, None)?;
                if fds[1].revents != 0 {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the session has ended"));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on a descriptor this function's caller owns.
    unsafe {
        let flags = retry(|| libc::fcntl(fd, libc::F_GETFL))?;
        retry(|| libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
    }
    Ok(())
}

/// The reader thread: deliver the output to its end, then report the exit
/// — but only for a PTY that `spawn` actually returned (as in `conpty.rs`:
/// an abandoned attempt is read to its end and publishes nothing).
///
/// `exited` becomes readable (its other end is closed) once the shell has
/// been reaped. `_reported` is the other way round: this function's end
/// closes it, which is what a write still waiting for room is ended by
/// (see [`write_until_stopped`]).
fn pump(
    mut output: File,
    exited: UnixStream,
    _reported: UnixStream,
    committed: mpsc::Receiver<()>,
    sink: EventSink,
) {
    let live = committed.recv().is_ok();
    let fd = output.as_raw_fd();
    let mut buf = vec![0u8; 64 * 1024];
    // One read; false at the end of the stream (EOF, or EIO on Linux).
    let mut read_some = |output: &mut File| loop {
        match output.read(&mut buf) {
            Ok(0) => return false,
            Ok(n) => {
                if live {
                    sink(PtyEvent::Output(buf[..n].to_vec()));
                }
                return true;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // Non-blocking mode, and nothing there after all: not the end.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
            Err(_) => return false,
        }
    };
    // Output as it comes, to the end of the stream. Once the shell is gone
    // (`drain_until` is set the moment that is seen — also while output is
    // still arriving, or a background program that never stops writing
    // would keep the exit from ever being reported) only what still
    // arrives within the bound is taken: something else holds the terminal.
    let mut drain_until: Option<Instant> = None;
    let mut ended = false;
    while !ended {
        let ready = match drain_until {
            None => wait_readable(fd, Some(exited.as_raw_fd()), None),
            Some(until) => {
                if Instant::now() >= until {
                    break;
                }
                wait_readable(fd, None, Some(until))
            }
        };
        match ready {
            Ok((readable, gone)) => {
                if gone && drain_until.is_none() {
                    drain_until = Some(Instant::now() + DRAIN_AFTER_EXIT);
                }
                if readable {
                    // What is readable now is read even if the exit was
                    // seen in the same moment: it was written before it.
                    ended = !read_some(&mut output);
                } else if drain_until.is_some() && !gone {
                    break; // the bound passed with nothing more arriving
                }
            }
            Err(_) => ended = true,
        }
    }
    // The stream can end while the shell still runs (it closed its
    // terminal, `exec >/dev/null` and so on). That is not the exit: the
    // session ends when its shell does.
    if drain_until.is_none() {
        let _ = wait_readable(exited.as_raw_fd(), None, None);
    }
    if live {
        sink(PtyEvent::Exited);
    }
}

pub struct UnixPty {
    master: File,
    /// Readable once the reader has reported the exit.
    reported: UnixStream,
    shell: Arc<Shell>,
}

impl Pty for UnixPty {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        write_until_stopped(&self.master, self.reported.as_raw_fd(), data)
    }

    fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        let size = window_size(cols, rows);
        // SAFETY: TIOCSWINSZ reads a winsize.
        retry(|| unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) }).map(drop)
    }

    fn kill(&mut self) {
        kill(&self.shell);
    }

    fn kill_handle(&self) -> KillHandle {
        let shell = self.shell.clone();
        Arc::new(move || kill(&shell))
    }

    fn end_handle(&self) -> EndHandle {
        let shell = self.shell.clone();
        Arc::new(move || end(&shell))
    }

    fn cwd_reader(&self) -> Option<CwdReader> {
        let shell = self.shell.clone();
        Some(Arc::new(move || shell.cwd()))
    }

    fn pid(&self) -> u32 {
        self.shell.pid as u32
    }
}

impl Drop for UnixPty {
    fn drop(&mut self) {
        // A PTY nobody owns any more must not leave its shell running.
        // Closing the master (right after this) hangs up whatever else
        // still has the terminal.
        kill(&self.shell);
    }
}

const ENDS_A_PROGRAM: [libc::c_int; 5] = [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGALRM];

fn spawn(spec: &SpawnSpec, sink: EventSink) -> io::Result<UnixPty> {
    let (master, child) = {
        let _no_fork_meanwhile = SPAWN_LOCK.lock().unwrap();
        let (master, slave) = open_terminal(spec.cols, spec.rows)?;
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .current_dir(&spec.cwd);
        for name in &spec.unset { command.env_remove(name); }
        for name in NOT_INHERITED {
            command.env_remove(name);
        }
        command
            .envs(spec.env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        let descriptor_limit = descriptor_limit();
        // SAFETY: the closure runs in the forked child before exec and
        // calls only async-signal-safe functions.
        unsafe {
            command.pre_exec(move || {
                // What this process ignores a program would go on to ignore:
                // under `nohup`, or put in the background by a script, the
                // hangup at the end, or Ctrl+C.
                for signal in ENDS_A_PROGRAM {
                    if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                        return Err(io::Error::last_os_error());
                    }
                }
                // A session of its own, with the terminal (already stdin)
                // as its controlling terminal: job control, Ctrl+C and the
                // hangup at the end all depend on it.
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                // Nothing but stdin, stdout and stderr goes on to the
                // shell. Marked, not closed: the descriptor the failed
                // exec is reported through must stay open until then.
                for fd in 3..descriptor_limit {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags != -1 && flags & libc::FD_CLOEXEC == 0 {
                        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
                Ok(())
            });
        }
        // A program that cannot be started (not found, not executable, a
        // directory that is gone) is an error here, not a session: the
        // child reports a failed exec back before this returns.
        // The error names the program: "No such file or directory" alone
        // does not say whether the shell or its directory is missing.
        let child = command
            .spawn()
            .map_err(|e| io::Error::new(e.kind(), format!("{} (in {}): {e}", spec.program, spec.cwd.display())))?;
        // `command` goes out of scope here and with it this process's last
        // descriptors of the slave: from now on only the shell (and what
        // it starts) holds the terminal open.
        (File::from(master), child)
    };
    let pid = child.id() as libc::pid_t;
    // The process is waited for by the waiter below, not through `Child`.
    drop(child);
    let shell = Arc::new(Shell { pid, unreaped: Mutex::new(true), kill_at: Mutex::new(None), family: Mutex::new(None) });

    // The shell is running now. If a thread below cannot be started the
    // session is not usable: the shell is ended and reaped here.
    let abandon = |shell: &Arc<Shell>, e: io::Error| {
        shell.signal(libc::SIGKILL);
        shell.wait();
        e
    };
    let (exit_signal, exited) = UnixStream::pair().map_err(|e| abandon(&shell, e))?;
    let (report_signal, reported) = UnixStream::pair().map_err(|e| abandon(&shell, e))?;
    // Non-blocking, for the writes (the reader waits with `poll` anyway).
    // The mode belongs to the terminal's open file, so the reader's
    // duplicate has it too.
    set_nonblocking(master.as_raw_fd()).map_err(|e| abandon(&shell, e))?;
    let output = master.try_clone().map_err(|e| abandon(&shell, e))?;

    let (commit, committed) = mpsc::channel::<()>();
    start_thread(format!("pty-read-{pid}"), move || pump(output, exited, report_signal, committed, sink))
        .map_err(|e| abandon(&shell, e))?;

    // Waiter: reap the shell, then tell the reader (by closing this end).
    let waiter = {
        let shell = shell.clone();
        start_thread(format!("pty-wait-{pid}"), move || {
            shell.wait();
            drop(exit_signal);
        })
    };
    if let Err(e) = waiter {
        // The reader was started and now drains without publishing (the
        // commit is dropped); `exit_signal` went with the closure, so it
        // sees the exit as well.
        drop(commit);
        return Err(abandon(&shell, e));
    }

    let _ = commit.send(());
    Ok(UnixPty { master, reported, shell })
}

#[cfg(test)]
mod tests {
    //! What needs this module's private parts and starts no process. The
    //! tests that run real shells are in `tests/posix_pty.rs`: a process of
    //! their own, because a fork copies every open file of the process for
    //! a moment — a lock file another test holds included.
    use super::*;

    /// Collects a PTY's events on a channel.
    fn collecting_sink() -> (EventSink, mpsc::Receiver<PtyEvent>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        (Box::new(move |ev| drop(tx.lock().unwrap().send(ev))), rx)
    }

    #[test]
    fn an_abandoned_spawn_is_drained_but_publishes_no_events() {
        let (sink, rx) = collecting_sink();
        let (commit, committed) = mpsc::channel::<()>();
        drop(commit);
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"output of the failed attempt").unwrap();
        drop(writer);
        let (exit_signal, exited) = UnixStream::pair().unwrap();
        drop(exit_signal);
        pump(File::from(OwnedFd::from(reader)), exited, UnixStream::pair().unwrap().0, committed, sink);
        assert!(rx.try_recv().is_err(), "an abandoned attempt published an event");
    }

    #[test]
    fn nothing_is_published_before_the_commit() {
        let (sink, rx) = collecting_sink();
        let (commit, committed) = mpsc::channel::<()>();
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"tail").unwrap();
        drop(writer);
        let (exit_signal, exited) = UnixStream::pair().unwrap();
        drop(exit_signal);
        let thread = std::thread::spawn(move || pump(File::from(OwnedFd::from(reader)), exited, UnixStream::pair().unwrap().0, committed, sink));
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        commit.send(()).unwrap();
        thread.join().unwrap();
        assert_eq!(rx.try_recv().ok(), Some(PtyEvent::Output(b"tail".to_vec())));
        assert_eq!(rx.try_recv().ok(), Some(PtyEvent::Exited));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn the_end_of_the_stream_alone_is_not_the_exit() {
        // The shell closed its terminal and runs on: output, the end of
        // the stream — and `Exited` only once the shell itself is gone.
        let (sink, rx) = collecting_sink();
        let (commit, committed) = mpsc::channel::<()>();
        commit.send(()).unwrap();
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"last words").unwrap();
        drop(writer);
        let (exit_signal, exited) = UnixStream::pair().unwrap();
        let thread = std::thread::spawn(move || pump(File::from(OwnedFd::from(reader)), exited, UnixStream::pair().unwrap().0, committed, sink));
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)).ok(), Some(PtyEvent::Output(b"last words".to_vec())));
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "Exited while the shell still runs");
        drop(exit_signal);
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)).ok(), Some(PtyEvent::Exited));
        thread.join().unwrap();
    }

    #[test]
    fn output_that_never_stops_does_not_hold_back_the_exit() {
        // The shell is gone, and something that kept the terminal writes
        // without a pause: the stream is readable every time the reader
        // looks. The exit is reported within the bound all the same.
        let (sink, rx) = collecting_sink();
        let (commit, committed) = mpsc::channel::<()>();
        commit.send(()).unwrap();
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let (exit_signal, exited) = UnixStream::pair().unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flood = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                // A write that waits for room gives up after a moment and
                // looks at `stop` again: the test can always end it.
                writer.set_write_timeout(Some(Duration::from_millis(200))).unwrap();
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    match writer.write(&[b'x'; 4096]) {
                        Ok(_) => {}
                        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                        Err(_) => break,
                    }
                }
            })
        };
        let thread = std::thread::spawn(move || pump(File::from(OwnedFd::from(reader)), exited, UnixStream::pair().unwrap().0, committed, sink));
        assert!(matches!(rx.recv_timeout(Duration::from_secs(10)), Ok(PtyEvent::Output(_))));
        drop(exit_signal);
        // One deadline for the whole wait: output that keeps arriving does
        // not extend it.
        let seen = Instant::now();
        let deadline = seen + Duration::from_secs(5);
        let exited = loop {
            if Instant::now() >= deadline {
                break None;
            }
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(PtyEvent::Output(_)) => {}
                other => break other.ok(),
            }
        };
        // The writer is stopped before anything is asserted.
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        flood.join().unwrap();
        assert_eq!(exited, Some(PtyEvent::Exited), "no Exited within {:?} while output kept arriving", seen.elapsed());
        thread.join().unwrap();
    }

    #[test]
    fn the_terminal_settings_are_node_ptys() {
        let t = terminal_settings();
        assert_ne!(t.c_iflag & libc::IUTF8, 0, "IUTF8");
        assert_ne!(t.c_iflag & libc::ICRNL, 0, "ICRNL");
        assert_ne!(t.c_oflag & libc::ONLCR, 0, "ONLCR");
        assert_ne!(t.c_lflag & (libc::ICANON | libc::ECHO | libc::ISIG), 0);
        assert_eq!((t.c_cc[libc::VINTR], t.c_cc[libc::VEOF], t.c_cc[libc::VERASE]), (3, 4, 0x7f));
    }
}
