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
//! while output keeps arriving, for at most [`DRAIN_AFTER_EXIT`], and then
//! reports the exit. node-pty does the same with the same bound.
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

use super::{CwdReader, EventSink, KillHandle, Pty, PtyBackend, PtyEvent, SpawnSpec};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the reader keeps reading after the shell has exited while
/// something else still holds the terminal open (see the module docs).
const DRAIN_AFTER_EXIT: Duration = Duration::from_millis(200);

/// How long a shell gets to end on `SIGHUP` before it is ended by
/// `SIGKILL`. `SIGHUP` is what the Node server sends, and it lets a shell
/// save its history; a program that ignores it must still not survive its
/// session.
const KILL_GRACE: Duration = Duration::from_secs(2);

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
/// until the fork), never more than the process may have.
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
    let limit = limit.min(AT_MOST) as RawFd;
    let listing = if cfg!(target_os = "linux") { "/proc/self/fd" } else { "/dev/fd" };
    let highest = std::fs::read_dir(listing).ok().and_then(|entries| {
        entries.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<RawFd>().ok()).max()
    });
    match highest {
        Some(highest) => highest.saturating_add(MARGIN).min(limit),
        // No listing (no /proc): the whole range.
        None => limit,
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
    kill_requested: AtomicBool,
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
    shell.signal(libc::SIGHUP);
    if shell.kill_requested.swap(true, Ordering::SeqCst) {
        return;
    }
    let shell = shell.clone();
    let name = format!("pty-kill-{}", shell.pid);
    // Without the thread the SIGHUP has still been sent.
    let _ = start_thread(name, move || {
        std::thread::sleep(KILL_GRACE);
        shell.signal(libc::SIGKILL);
    });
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

/// Wait until `fd` (and, when given, `other`) is readable or at its end.
/// `Ok((fd_ready, other_ready))`; both false on a timeout.
fn wait_readable(fd: RawFd, other: Option<RawFd>, timeout: Option<Duration>) -> io::Result<(bool, bool)> {
    let events = libc::POLLIN;
    let mut fds = [
        libc::pollfd { fd, events, revents: 0 },
        libc::pollfd { fd: other.unwrap_or(-1), events, revents: 0 },
    ];
    let count = if other.is_some() { 2 } else { 1 };
    let millis = match timeout {
        None => -1,
        // Rounded up: a remaining fraction of a millisecond must not turn
        // into a busy loop.
        Some(t) => t.as_millis().min(i32::MAX as u128 - 1) as libc::c_int + 1,
    };
    // SAFETY: `fds` is valid for `count` entries.
    retry(|| unsafe { libc::poll(fds.as_mut_ptr(), count, millis) })?;
    // An error or a hangup counts as ready: the read that follows sees it.
    Ok((fds[0].revents != 0, fds[1].revents != 0))
}

/// The reader thread: deliver the output to its end, then report the exit
/// — but only for a PTY that `spawn` actually returned (as in `conpty.rs`:
/// an abandoned attempt is read to its end and publishes nothing).
///
/// `exited` becomes readable (its other end is closed) once the shell has
/// been reaped.
fn pump(mut output: File, exited: UnixStream, committed: mpsc::Receiver<()>, sink: EventSink) {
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
            Err(_) => return false,
        }
    };
    let mut ended = false;
    // While the shell runs: output as it comes.
    loop {
        match wait_readable(fd, Some(exited.as_raw_fd()), None) {
            // Output first: what is readable now was written before the exit.
            Ok((true, _)) => {
                if !read_some(&mut output) {
                    ended = true;
                    break;
                }
            }
            Ok((false, true)) => break,
            Ok((false, false)) => {}
            Err(_) => {
                ended = true;
                break;
            }
        }
    }
    // The shell is gone but the stream has not ended: something else holds
    // the terminal. Take what still arrives, within the bound.
    let deadline = Instant::now() + DRAIN_AFTER_EXIT;
    while !ended {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match wait_readable(fd, None, Some(left)) {
            Ok((true, _)) => ended = !read_some(&mut output),
            _ => break,
        }
    }
    if live {
        sink(PtyEvent::Exited);
    }
}

pub struct UnixPty {
    master: File,
    shell: Arc<Shell>,
}

impl Pty for UnixPty {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.master.write_all(data)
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

fn spawn(spec: &SpawnSpec, sink: EventSink) -> io::Result<UnixPty> {
    let (master, child) = {
        let _no_fork_meanwhile = SPAWN_LOCK.lock().unwrap();
        let (master, slave) = open_terminal(spec.cols, spec.rows)?;
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .envs(spec.env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        let descriptor_limit = descriptor_limit();
        // SAFETY: the closure runs in the forked child before exec and
        // calls only async-signal-safe functions.
        unsafe {
            command.pre_exec(move || {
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
    let shell = Arc::new(Shell { pid, unreaped: Mutex::new(true), kill_requested: AtomicBool::new(false) });

    // The shell is running now. If a thread below cannot be started the
    // session is not usable: the shell is ended and reaped here.
    let abandon = |shell: &Arc<Shell>, e: io::Error| {
        shell.signal(libc::SIGKILL);
        shell.wait();
        e
    };
    let (exit_signal, exited) = UnixStream::pair().map_err(|e| abandon(&shell, e))?;
    let output = master.try_clone().map_err(|e| abandon(&shell, e))?;

    let (commit, committed) = mpsc::channel::<()>();
    start_thread(format!("pty-read-{pid}"), move || pump(output, exited, committed, sink))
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
    Ok(UnixPty { master, shell })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collects a PTY's events on a channel.
    fn collecting_sink() -> (EventSink, mpsc::Receiver<PtyEvent>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        (Box::new(move |ev| drop(tx.lock().unwrap().send(ev))), rx)
    }

    fn sh_spec(script: &str) -> SpawnSpec {
        SpawnSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: std::env::temp_dir(),
            env: vec![("BT_PTY_TEST".into(), "from-env".into()), ("TERM".into(), "xterm-256color".into())],
            cols: 80,
            rows: 24,
        }
    }

    /// An interactive `sh` with a fixed prompt and no startup files.
    fn interactive_spec() -> SpawnSpec {
        let mut spec = sh_spec("");
        spec.args = vec!["-i".into()];
        spec.env.push(("PS1".into(), "ready> ".into()));
        spec.env.push(("ENV".into(), "/dev/null".into()));
        spec
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    /// Read events until `Exited`: (output, events after Exited). Panics at
    /// the deadline.
    fn read_to_exit(rx: &mpsc::Receiver<PtyEvent>, timeout: Duration) -> (Vec<u8>, usize) {
        let deadline = Instant::now() + timeout;
        let mut bytes = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(PtyEvent::Output(data)) => bytes.extend(data),
                Ok(PtyEvent::Exited) => {
                    let after = rx.recv_timeout(Duration::from_millis(300)).is_ok() as usize;
                    return (bytes, after);
                }
                Err(_) => panic!("no Exited within {timeout:?}; got {:?}", text(&bytes)),
            }
        }
    }

    /// Read output until it contains `needle`; the output so far.
    fn read_until(rx: &mpsc::Receiver<PtyEvent>, seen: &mut Vec<u8>, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !text(seen).contains(needle) {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(PtyEvent::Output(data)) => seen.extend(data),
                other => panic!("waiting for {needle:?}: got {other:?} after {:?}", text(seen)),
            }
        }
    }

    const LONG: Duration = Duration::from_secs(20);

    /// What a terminal that echoes the end-of-input character prints for
    /// Ctrl+D (macOS does; Linux does not).
    const EOF_ECHO: &str = "^D\u{8}\u{8}";

    #[test]
    fn output_arrives_and_the_stream_ends_with_one_exited() {
        let (sink, rx) = collecting_sink();
        let pty = UnixPtyBackend.spawn(&sh_spec("echo marker-$BT_PTY_TEST"), sink).unwrap();
        assert!(pty.pid() > 0);
        let (bytes, after_exit) = read_to_exit(&rx, LONG);
        // ONLCR: the terminal turns the newline into CR LF.
        assert_eq!(text(&bytes), "marker-from-env\r\n");
        assert_eq!(after_exit, 0, "events after Exited");
    }

    #[test]
    fn a_missing_program_is_an_error_not_a_session() {
        let (sink, rx) = collecting_sink();
        let mut spec = sh_spec("");
        spec.program = "/no/such/dir/shell".into();
        let err = UnixPtyBackend.spawn(&spec, sink).err().expect("spawn must fail");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("/no/such/dir/shell"), "the error names the program: {err}");
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "a failed spawn published an event");
    }

    #[test]
    fn a_program_that_is_not_executable_is_an_error() {
        let dir = std::env::temp_dir().join(format!("bt-pty-noexec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("not-a-program");
        std::fs::write(&file, "plain text").unwrap();
        let (sink, _rx) = collecting_sink();
        let mut spec = sh_spec("");
        spec.program = file.to_string_lossy().into_owned();
        let err = UnixPtyBackend.spawn(&spec, sink).err().expect("spawn must fail");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_working_directory_that_is_gone_is_an_error() {
        // What the restore relies on: the failed start is reported, so the
        // session can be started again in the home directory.
        let (sink, _rx) = collecting_sink();
        let mut spec = sh_spec("echo never");
        spec.cwd = "/no/such/dir/for/bt".into();
        assert!(UnixPtyBackend.spawn(&spec, sink).is_err());
    }

    #[test]
    fn a_shell_that_exits_at_once_still_ends_with_exited() {
        for script in ["exit 0", "exit 7", "kill -9 $$"] {
            let (sink, rx) = collecting_sink();
            let _pty = UnixPtyBackend.spawn(&sh_spec(script), sink).unwrap();
            let (bytes, after_exit) = read_to_exit(&rx, LONG);
            assert_eq!((text(&bytes).as_str(), after_exit), ("", 0), "{script}");
        }
    }

    #[test]
    fn the_shell_starts_in_the_given_directory_as_a_session_leader_on_the_terminal() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let (sink, rx) = collecting_sink();
        // `ps -o` prints the session id / tty of the shell; `tty` fails
        // when stdin is not a terminal.
        let script = "pwd; tty >/dev/null && echo has-tty; echo sid=$(ps -o sess= -p $$ 2>/dev/null | tr -d ' ') pid=$$";
        let mut spec = sh_spec(script);
        spec.cwd = dir.clone();
        let pty = UnixPtyBackend.spawn(&spec, sink).unwrap();
        let pid = pty.pid();
        let out = text(&read_to_exit(&rx, LONG).0);
        let lines: Vec<&str> = out.split("\r\n").collect();
        assert_eq!(lines[0], dir.to_string_lossy(), "cwd, in {out:?}");
        assert_eq!(lines[1], "has-tty", "stdin is a terminal, in {out:?}");
        assert!(lines[2].ends_with(&format!("pid={pid}")), "the reported pid is the shell's, in {out:?}");
        // Linux reports the session id as a pid; macOS `ps` prints an
        // opaque value there, so only Linux is compared.
        if cfg!(target_os = "linux") {
            assert_eq!(lines[2], format!("sid={pid} pid={pid}"), "the shell leads its own session");
        }
    }

    #[test]
    fn the_initial_size_and_a_resize_reach_the_terminal() {
        let (sink, rx) = collecting_sink();
        let mut spec = interactive_spec();
        (spec.cols, spec.rows) = (97, 31);
        let mut pty = UnixPtyBackend.spawn(&spec, sink).unwrap();
        let mut seen = Vec::new();
        read_until(&rx, &mut seen, "ready> ", LONG);
        pty.write(b"echo size=$(stty size)\n").unwrap();
        read_until(&rx, &mut seen, "size=31 97", LONG);
        pty.resize(120, 40).unwrap();
        pty.write(b"echo again=$(stty size)\n").unwrap();
        read_until(&rx, &mut seen, "again=40 120", LONG);
    }

    #[test]
    fn a_storm_of_resizes_leaves_the_last_size_and_a_working_shell() {
        let (sink, rx) = collecting_sink();
        let mut pty = UnixPtyBackend.spawn(&interactive_spec(), sink).unwrap();
        let mut seen = Vec::new();
        read_until(&rx, &mut seen, "ready> ", LONG);
        for i in 0..2000u16 {
            pty.resize(20 + i % 200, 5 + i % 60).unwrap();
        }
        pty.resize(111, 33).unwrap();
        pty.write(b"echo storm=$(stty size)\n").unwrap();
        read_until(&rx, &mut seen, "storm=33 111", LONG);
    }

    #[test]
    fn japanese_goes_in_and_comes_back_byte_for_byte() {
        let (sink, rx) = collecting_sink();
        let mut pty = UnixPtyBackend.spawn(&sh_spec("cat"), sink).unwrap();
        let line = "日本語 テスト — ｶﾀｶﾅ 🍣";
        pty.write(format!("{line}\n").as_bytes()).unwrap();
        let mut seen = Vec::new();
        // Once echoed by the terminal, once printed by `cat`.
        read_until(&rx, &mut seen, &format!("{line}\r\n{line}\r\n"), LONG);
        pty.write(&[4]).unwrap(); // Ctrl+D: end of input
        let (rest, after_exit) = read_to_exit(&rx, LONG);
        // macOS echoes the end-of-input character (and erases it again).
        let rest = text(&rest).replace(EOF_ECHO, "");
        assert_eq!((rest.as_str(), after_exit), ("", 0));
    }

    #[test]
    fn backspace_erases_a_whole_multibyte_character() {
        // IUTF8: the kernel's line editing removes the three bytes of the
        // character, so `cat` receives exactly "ab".
        let (sink, rx) = collecting_sink();
        let mut pty = UnixPtyBackend.spawn(&sh_spec("cat | od -An -c"), sink).unwrap();
        pty.write("a語".as_bytes()).unwrap();
        pty.write(&[0x7f]).unwrap();
        pty.write(b"b\n").unwrap();
        pty.write(&[4]).unwrap();
        let out = text(&read_to_exit(&rx, LONG).0);
        // After the echoed line: the dump (padded, on one or more lines).
        let dump: String =
            out.split_once("\r\n").map_or("", |(_, rest)| rest).replace(EOF_ECHO, "").split_whitespace().collect();
        assert_eq!(dump, "ab\\n", "what cat received, in {out:?}");
    }

    #[test]
    fn a_large_output_arrives_complete_and_in_order() {
        // 200,000 numbered lines (about 1.4 MB), then the exit.
        let (sink, rx) = collecting_sink();
        let script = "i=0; while [ $i -lt 200000 ]; do echo $i; i=$((i+1)); done";
        let _pty = UnixPtyBackend.spawn(&sh_spec(script), sink).unwrap();
        let (bytes, after_exit) = read_to_exit(&rx, Duration::from_secs(120));
        let out = text(&bytes);
        let mut expected = 0u32;
        let mut at = 0usize;
        for line in out.split_terminator('\n') {
            // Every line ends in CR LF. macOS now and then writes the CR
            // twice (its terminal driver repeats it when the output queue
            // was full between the two bytes): nothing is lost, and a
            // terminal shows the same.
            let number = line.strip_suffix('\r').map(|l| if cfg!(target_os = "macos") { l.trim_end_matches('\r') } else { l });
            if number.and_then(|n| n.parse::<u32>().ok()) != Some(expected) {
                let around: String = out[at.saturating_sub(60)..].chars().take(200).collect();
                panic!("line {expected} is {line:?} (byte {at} of {}); around it: {around:?}", out.len());
            }
            at += line.len() + 1;
            expected += 1;
        }
        assert_eq!((expected, after_exit), (200_000, 0));
    }

    #[test]
    fn output_written_right_before_the_exit_is_never_lost() {
        // The last thing the program does is write; it exits without
        // waiting for anybody to read. Repeated, because a lost tail would
        // be a race.
        let tail = "x".repeat(3000);
        for round in 0..200 {
            let (sink, rx) = collecting_sink();
            let script = format!("printf 'head-{round}-%s-tail' {tail}; exit 3");
            let _pty = UnixPtyBackend.spawn(&sh_spec(&script), sink).unwrap();
            let (bytes, after_exit) = read_to_exit(&rx, LONG);
            assert_eq!(text(&bytes), format!("head-{round}-{tail}-tail"), "round {round}");
            assert_eq!(after_exit, 0);
        }
    }

    #[test]
    fn the_exit_is_reported_although_a_background_program_keeps_the_terminal() {
        // `sleep` inherits the terminal and outlives the shell: the stream
        // has no end of its own, and the exit must be reported anyway —
        // with the shell's last output.
        let (sink, rx) = collecting_sink();
        let started = Instant::now();
        let pty = UnixPtyBackend.spawn(&sh_spec("sleep 30 & echo shell-done"), sink).unwrap();
        let (bytes, after_exit) = read_to_exit(&rx, LONG);
        assert_eq!((text(&bytes).as_str(), after_exit), ("shell-done\r\n", 0));
        assert!(started.elapsed() < Duration::from_secs(10), "the exit waited for the background program");
        drop(pty);
    }

    #[test]
    fn kill_ends_the_shell_and_the_stream() {
        let (sink, rx) = collecting_sink();
        let pty = UnixPtyBackend.spawn(&interactive_spec(), sink).unwrap();
        let mut seen = Vec::new();
        read_until(&rx, &mut seen, "ready> ", LONG);
        let started = Instant::now();
        (pty.kill_handle())();
        assert!(started.elapsed() < Duration::from_secs(1), "kill returned at once");
        let (_, after_exit) = read_to_exit(&rx, LONG);
        assert_eq!(after_exit, 0);
        // Killing again, after the shell has been reaped, touches nothing.
        (pty.kill_handle())();
    }

    #[test]
    fn a_shell_that_ignores_the_hangup_is_killed_after_the_grace() {
        let (sink, rx) = collecting_sink();
        let pty = UnixPtyBackend.spawn(&sh_spec("trap '' HUP; echo armed; while :; do sleep 1; done"), sink).unwrap();
        let mut seen = Vec::new();
        read_until(&rx, &mut seen, "armed", LONG);
        let started = Instant::now();
        (pty.kill_handle())();
        let (_, after_exit) = read_to_exit(&rx, LONG);
        assert_eq!(after_exit, 0);
        assert!(started.elapsed() >= KILL_GRACE, "ended by the hangup it ignores?");
    }

    #[test]
    fn kill_ends_a_shell_that_reads_nothing_while_writes_pile_up() {
        // A program that never reads its input, a worker fed far more than
        // a terminal buffers, and a kill that must not wait for any of it.
        let (sink, rx) = collecting_sink();
        let pty = UnixPtyBackend.spawn(&sh_spec("stty raw -echo; echo raw; sleep 300"), sink).unwrap();
        let mut seen = Vec::new();
        read_until(&rx, &mut seen, "raw", LONG);
        let worker = crate::pty::PtyWorker::start(pty);
        for _ in 0..64 {
            worker.send(crate::pty::PtyOp::Write(vec![b'x'; 1 << 20]));
        }
        std::thread::sleep(Duration::from_millis(500)); // the worker is in the middle of them
        let started = Instant::now();
        worker.kill();
        assert!(started.elapsed() < Duration::from_secs(1), "kill returned at once");
        let (_, after_exit) = read_to_exit(&rx, LONG);
        assert_eq!(after_exit, 0);
    }

    #[test]
    fn dropping_the_pty_ends_the_shell() {
        let (sink, rx) = collecting_sink();
        let pty = UnixPtyBackend.spawn(&interactive_spec(), sink).unwrap();
        let mut seen = Vec::new();
        read_until(&rx, &mut seen, "ready> ", LONG);
        drop(pty);
        let (_, after_exit) = read_to_exit(&rx, LONG);
        assert_eq!(after_exit, 0);
    }

    #[test]
    fn the_working_directory_is_read_back_from_the_os() {
        let (sink, rx) = collecting_sink();
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("bt-pty-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut pty = UnixPtyBackend.spawn(&interactive_spec(), sink).unwrap();
        let cwd = pty.cwd_reader().expect("this platform reads the cwd");
        let mut seen = Vec::new();
        read_until(&rx, &mut seen, "ready> ", LONG);
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            assert_eq!(cwd(), None);
            return;
        }
        assert_eq!(cwd(), Some(std::fs::canonicalize(std::env::temp_dir()).unwrap()));
        // The marker is typed in two pieces: the echo of the typed line
        // must not be taken for the command's output.
        pty.write(format!("cd '{}' && echo mo''ved\n", dir.display()).as_bytes()).unwrap();
        read_until(&rx, &mut seen, "moved\r\n", LONG);
        assert_eq!(cwd(), Some(dir.clone()));
        // After the exit there is no process to ask.
        pty.write(b"exit\n").unwrap();
        read_to_exit(&rx, LONG);
        assert_eq!(cwd(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_session_inherits_another_sessions_terminal() {
        // The second shell lists its open descriptors: only 0, 1, 2 (and
        // what `ls` itself opens for the directory) — not the first
        // session's master, which would keep that session from ending, and
        // not a descriptor some other part of the process left inheritable
        // (planted here: a pipe without close-on-exec).
        let mut planted = [0; 2];
        // SAFETY: pipe writes two descriptors into the array.
        assert_eq!(unsafe { libc::pipe(planted.as_mut_ptr()) }, 0);
        let planted = planted.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        let (sink_a, rx_a) = collecting_sink();
        let mut first = UnixPtyBackend.spawn(&interactive_spec(), sink_a).unwrap();
        let mut seen = Vec::new();
        read_until(&rx_a, &mut seen, "ready> ", LONG);
        let fd_dir = if cfg!(target_os = "linux") { "/proc/self/fd" } else { "/dev/fd" };
        let (sink_b, rx_b) = collecting_sink();
        let _second = UnixPtyBackend.spawn(&sh_spec(&format!("ls {fd_dir} | tr '\\n' ' '")), sink_b).unwrap();
        let listed = text(&read_to_exit(&rx_b, LONG).0);
        let fds: Vec<u32> = listed.split_whitespace().filter_map(|f| f.parse().ok()).collect();
        assert!(fds.iter().all(|&fd| fd <= 4), "inherited descriptors: {listed:?}");
        drop(planted);
        // And the first session does end when its shell exits.
        first.write(b"exit\n").unwrap();
        assert_eq!(read_to_exit(&rx_a, LONG).1, 0);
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
        pump(File::from(OwnedFd::from(reader)), exited, committed, sink);
        assert!(rx.try_recv().is_err(), "an abandoned attempt published an event");
    }

    #[test]
    fn nothing_is_published_before_the_commit() {
        let (sink, rx) = collecting_sink();
        let (commit, committed) = mpsc::channel::<()>();
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"tail").unwrap();
        drop(writer);
        let (_exit_signal, exited) = UnixStream::pair().unwrap();
        let thread = std::thread::spawn(move || pump(File::from(OwnedFd::from(reader)), exited, committed, sink));
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        commit.send(()).unwrap();
        thread.join().unwrap();
        assert_eq!(rx.try_recv().ok(), Some(PtyEvent::Output(b"tail".to_vec())));
        assert_eq!(rx.try_recv().ok(), Some(PtyEvent::Exited));
        assert!(rx.try_recv().is_err());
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
