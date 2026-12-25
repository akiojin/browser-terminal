//! The PTY seam.
//!
//! A [`PtyBackend`] starts a program on a pseudo terminal and reports its
//! output through an [`EventSink`]. Everything behind this trait blocks
//! (pipe reads and writes, process waits), so none of it runs on the async
//! runtime: a backend owns its reader thread, and the coordinator talks to a
//! live PTY only through a [`PtyWorker`], which runs the blocking calls on a
//! thread of its own.

use bt_install::layout::env as names;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::image::Image;
use crate::session_lock::Lock;
use crate::supervisor::output::Chunk;
use crate::supervisor::replay::Point;
use crate::supervisor::shutdown::Save;
use crate::update::process::ProcessId;

#[cfg(windows)]
pub mod conpty;
#[cfg(unix)]
pub(crate) mod family;
#[cfg(unix)]
pub mod unix;

/// Variables of this process that a session's shell does not inherit.
///
/// `NO_COLOR`: a tool that starts the server may set it for its own
/// children (an editor's task runner, a CI step, a coding agent's shell).
/// It says nothing about the terminal in the page, which shows colour, and
/// handed down it turns colour off in every program of every session.
/// A session that names one of these itself (`SpawnSpec::env`) still gets it.
///
/// What the launcher tells the product that it starts is not for the shells
/// of its tabs: a product started from one, past the launcher, would take
/// itself for the one that the launcher had started (BT-001 FR-16).
pub const NOT_INHERITED: &[&str] = &[
    "NO_COLOR",
    names::LAUNCHER_VERSION,
    names::LAUNCHER_ENTRY,
    names::LAUNCH_ID,
    names::LAUNCH_SLOT,
    names::LAUNCH_REASON,
];

/// What to start, and how.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Variables set on top of this process's environment (which is
    /// inherited without [`NOT_INHERITED`]).
    pub env: Vec<(String, String)>,
    pub unset: Vec<String>,
    pub cols: u16,
    pub rows: u16,
}

impl std::fmt::Debug for SpawnSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnSpec").field("cols", &self.cols).field("rows", &self.rows).finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PtyEvent {
    /// Bytes read from the terminal, in stream order.
    Output(Vec<u8>),
    /// The same from a PTY that another process keeps ([`Retained`]): its
    /// images are lifted out already, and it says where it ends.
    Kept(Box<Chunk>),
    /// The program ended and the stream reached EOF. Sent exactly once,
    /// after every `Output` — including the tail that only arrives once the
    /// pseudo console is closed (spike S5).
    Exited,
    /// In place of all of it: the program could not be started, and why.
    /// Only where the start took longer than the caller waited.
    NotStarted(String),
    /// The same, and nothing but what was to keep it is the reason: no program
    /// was started, and another attempt does without.
    NotKept(String),
}

pub type EventSink = Box<dyn Fn(PtyEvent) + Send + Sync + 'static>;

/// A live pseudo terminal. Calls may block.
pub trait Pty: Send {
    fn write(&mut self, data: &[u8]) -> io::Result<()>;
    fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()>;
    /// Forcibly end the program this PTY started.
    fn kill(&mut self);
    /// The same kill as a detached handle: callable from any thread, at any
    /// time, without access to the PTY itself and without blocking — in
    /// particular while a `write` on the PTY is stuck.
    fn kill_handle(&self) -> KillHandle;
    /// For a server about to exit, called after the kill: returns only when
    /// the program is gone for certain. Where a kill is complete the moment
    /// it is made (Windows) there is nothing to wait for; where the kill is
    /// a request with a forced end after a grace period (POSIX: `SIGHUP`,
    /// then `SIGKILL`) this waits that period out — the process must not
    /// exit before the forced end, or a shell that ignores the request
    /// outlives the server.
    fn end_handle(&self) -> EndHandle {
        Arc::new(|| {})
    }
    /// A detached way to ask the operating system for the shell's current
    /// working directory, where the platform has one (Linux, macOS). Like
    /// the kill handle it is callable from any thread and does not block
    /// on the PTY. `None`: this platform cannot tell (Windows) — the
    /// directory then follows only what the shell reports (OSC 7).
    fn cwd_reader(&self) -> Option<CwdReader> {
        None
    }
    fn pid(&self) -> u32;
    /// The PTY is in another process, and outlives this one.
    fn retained(&self) -> Option<Arc<dyn Retained>> {
        None
    }
}

/// Which PTY it is, for a host that comes later (BT-003 FR-87).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    /// The data directory, and the start of the computer.
    pub area: [u8; 16],
    pub boot: [u8; 16],
    pub holder: ProcessId,
    pub birth: uuid::Uuid,
}

/// What the program asked its terminal and has the answer to, as the host that
/// hands its PTY over knows it (BT-009 FR-53). The questions are named by the
/// count of ESC, from how far that host had the output: what was asked in front
/// of there is 0 or less.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Answered {
    /// How far that is, as the program wrote it. (Not as it was passed on: what
    /// was lost is not counted there, and the next host can lose more.)
    pub raw: u64,
    /// The same as it was passed on.
    pub out: u64,
    /// And that with all that was lost of it, if that host knew it.
    pub at: Option<u64>,
    /// Up to here nobody waits for an answer.
    pub before: i64,
    pub since: Vec<i64>,
}

/// A PTY that a process of its own keeps (BT-001 FR-14). It keeps the output
/// too, until it is told that it was saved.
pub trait Retained: Send + Sync {
    /// The seat: the session's id.
    fn id(&self) -> &str;
    /// The program's. `None`: it has not started yet.
    fn pid(&self) -> Option<u32>;
    fn identity(&self) -> Identity;
    /// The directory of the recovery records.
    fn records(&self) -> PathBuf;
    /// The history, the index and the record are on disk up to there. Does
    /// not block.
    fn saved(&self, raw: u64, out: u64);
    /// An image its output refers to. Blocks.
    fn image(&self, id: u64) -> Option<Image>;
    /// The program has ended or is to end, and what it wrote is saved or
    /// nobody wants it: the PTY and whatever it left go. Does not block.
    fn release(&self);
    /// That was asked for: nothing is saved of it any more.
    fn released(&self) -> bool;
    /// `tell` hears once whether it is gone: as soon as it is, or after
    /// `limit`. Releases nothing. Does not block.
    fn await_gone(self: Arc<Self>, limit: Duration, tell: Box<dyn FnOnce(bool) + Send>);
    /// The lock of its tab as it is now (BT-010 FR-18): it is kept beside the
    /// PTY. Does not block.
    fn locked(&self, lock: Option<Lock>);
    /// What was kept there last. `None`: nothing yet. Blocks.
    fn lock(&self) -> io::Result<Option<Option<Lock>>>;
    /// For the next host, if this one lets the PTY go for it
    /// ([`PtyBackend::leave`]). If this is never said, the note of the host
    /// before stays as it is. Does not block.
    fn answered(&self, answered: Option<Answered>);
    /// What the host before noted there when it let the PTY go; the note is
    /// gone then. To be asked only if it did. Blocks.
    fn was_answered(&self) -> io::Result<Option<Answered>>;
    /// Where its output began. Blocks.
    fn origin(&self) -> io::Result<Point>;
    /// How far (`raw`) its output goes by now. Blocks.
    fn reaches(&self) -> io::Result<u64>;
    /// The proof of a place that a recovery record names. `None`: the output
    /// cannot be gone on with from there. Blocks.
    fn witness(&self, raw: u64, out: u64) -> io::Result<Option<[u8; 32]>>;
}

/// A PTY that an earlier host left (BT-003 FR-86).
pub struct Left {
    /// The seat: the session's id.
    pub id: String,
    pub now: LeftNow,
    pub away: Option<Away>,
}
/// How long nobody had it, as its holder says (BT-005 FR-19).
#[derive(Debug, Clone, Copy)]
pub struct Away {
    pub since: std::time::SystemTime,
    /// The host before gave it up for the next one, and was not lost.
    pub let_go: bool,
    /// Its program has ended.
    pub over: bool,
}
pub enum LeftNow {
    /// It is there, or its end is: [`PtyBackend::resume`].
    Here(Arc<dyn Retained>),
    /// Nothing of it is there any more.
    Gone,
    /// Why nothing may be started in its place.
    Unsure(String),
}

pub type KillHandle = Arc<dyn Fn() + Send + Sync>;

/// See [`Pty::end_handle`]. May block for the platform's kill grace period.
pub type EndHandle = Arc<dyn Fn() + Send + Sync>;

/// End the program of a kept terminal and all that it has started, and
/// return when none of it runs any more (BT-003 FR-90). The error says what
/// still does; it can be called again then. Otherwise: the processes that
/// belong to another user, which nobody but that user can end.
pub type EndAll = Box<dyn Fn() -> io::Result<Vec<u32>> + Send>;

/// Inside the error of an [`EndAll`]: the processes that still run, where
/// they are known one by one.
#[derive(Debug)]
pub struct StillRuns(pub Vec<u32>);
impl std::fmt::Display for StillRuns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pids: Vec<_> = self.0.iter().map(u32::to_string).collect();
        write!(f, "still running after it was ended: PID {}", pids.join(", "))
    }
}
impl std::error::Error for StillRuns {}

/// Reads a shell's current working directory from the operating system;
/// `None` when it cannot be read (the shell is gone, or the lookup failed).
pub type CwdReader = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

pub trait PtyBackend: Send + Sync {
    fn spawn(&self, spec: &SpawnSpec, sink: EventSink) -> io::Result<Box<dyn Pty>>;
    /// [`PtyBackend::spawn`] for the tab `id`. `birth` names this start of its
    /// shell and no other.
    fn spawn_seat(&self, id: &str, birth: uuid::Uuid, spec: &SpawnSpec, sink: EventSink) -> io::Result<Box<dyn Pty>> {
        let _ = (id, birth);
        self.spawn(spec, sink)
    }
    /// What an earlier host left. Asked once, before the first shell. An
    /// error: that cannot be said, and nothing may be started.
    fn left(&self) -> io::Result<Vec<Left>> {
        Ok(Vec::new())
    }
    /// Takes the PTY of a tab up where `from` ends; its output goes on from
    /// there. After an error nothing has changed.
    fn resume(&self, id: &str, from: Point, sink: EventSink) -> io::Result<Box<dyn Pty>> {
        let _ = (id, from, sink);
        Err(io::Error::other("nothing was left"))
    }
    /// Whether the programs go on without a server: the end of the serving is
    /// not theirs (BT-005 FR-19).
    fn keeps_on(&self) -> bool {
        false
    }
    /// For a server about to exit that leaves no program behind: returns when
    /// what was released is gone, or cannot be confirmed to be.
    /// Returned: what went wrong, for the record.
    fn settle(&self) -> Vec<String> {
        vec![]
    }
    /// The server ends, and every program with it (BT-005 FR-21): said after
    /// the last start of a shell and before the final save. `true`: it is to
    /// be told what became of that save, before [`PtyBackend::settle`].
    fn quit(&self) -> bool {
        false
    }
    fn quit_saved(&self, how: Save) {
        let _ = how;
    }
    /// Whether tabs get shells here. `false`: what is kept is taken up, and
    /// every other tab stays as the store has it.
    fn starts(&self) -> bool {
        true
    }
    /// Whether what is started now goes on when this process ends. (Not of
    /// what is there: [`PtyBackend::keeps_on`].)
    fn keeps(&self) -> bool {
        false
    }
    /// Another host is to follow, and takes up what is kept: this one does
    /// nothing to it any more. An error: something did not confirm that it was
    /// let go, and no other host may be started.
    fn leave(&self) -> io::Result<()> {
        Ok(())
    }
    /// That host did not come.
    fn retake(&self) {}
    /// Between the two.
    fn has_left(&self) -> bool {
        false
    }
    /// The store is not to be written in this run (BT-003 FR-35), and neither
    /// is any output. Said before the first shell starts.
    fn pause_saving(&self) {}
}

/// The backend for this platform.
pub fn native_backend() -> std::sync::Arc<dyn PtyBackend> {
    #[cfg(windows)]
    {
        std::sync::Arc::new(conpty::ConPtyBackend)
    }
    #[cfg(unix)]
    {
        std::sync::Arc::new(unix::UnixPtyBackend)
    }
    #[cfg(not(any(windows, unix)))]
    {
        std::sync::Arc::new(Unsupported)
    }
}

/// Placeholder for a platform that is neither Windows nor POSIX.
#[cfg(not(any(windows, unix)))]
struct Unsupported;

#[cfg(not(any(windows, unix)))]
impl PtyBackend for Unsupported {
    fn spawn(&self, _spec: &SpawnSpec, _sink: EventSink) -> io::Result<Box<dyn Pty>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no PTY implementation for this platform yet"))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PtyOp {
    Write(Vec<u8>),
    Resize(u16, u16),
    Kill,
}

/// Owns a [`Pty`] on a dedicated thread and feeds it writes and resizes in
/// order. Sending never blocks the caller. Dropping the worker ends the
/// thread, which drops the PTY.
///
/// Killing does NOT go through that queue: a write to a shell that stopped
/// reading can block the worker indefinitely, and a kill queued behind it
/// would never run. [`PtyWorker::kill`] acts at once, from the caller.
pub struct PtyWorker {
    unwritten: Arc<Unwritten>,
    tx: mpsc::Sender<PtyOp>,
    kill: KillHandle,
    end: EndHandle,
    cwd: Option<CwdReader>,
    pid: u32,
    retained: Option<Arc<dyn Retained>>,
}

impl PtyWorker {
    pub fn start(mut pty: Box<dyn Pty>) -> Self {
        let pid = pty.pid();
        let kill = pty.kill_handle();
        let end = pty.end_handle();
        let cwd = pty.cwd_reader();
        let retained = pty.retained();
        let (tx, rx) = mpsc::channel::<PtyOp>();
        let unwritten = Arc::new(Unwritten::default());
        let to_write = unwritten.clone();
        std::thread::Builder::new()
            .name(format!("pty-worker-{pid}"))
            .spawn(move || {
                for op in rx {
                    match op {
                        // A write or resize to a shell that has gone is not
                        // an error worth surfacing (the Node server ignores
                        // it the same way).
                        PtyOp::Write(data) => drop(pty.write(&data)),
                        PtyOp::Resize(cols, rows) => drop(pty.resize(cols, rows)),
                        PtyOp::Kill => pty.kill(),
                    }
                    to_write.add(-1);
                }
            })
            .expect("spawn pty worker thread");
        PtyWorker { unwritten, tx, kill, end, cwd, pid, retained }
    }

    /// The shell's working directory as the operating system has it now;
    /// `None` where it cannot be read. Does not go through the queue.
    pub fn cwd(&self) -> Option<PathBuf> {
        self.cwd.as_ref().and_then(|read| read())
    }

    /// End the shell now. Does not wait for queued writes and does not
    /// block; the shell has been told to die when this returns.
    pub fn kill(&self) {
        (self.kill)();
    }

    /// End the shell and return once it is gone for certain: what a server
    /// does last, before its process exits (see [`Pty::end_handle`]). Does
    /// not go through the queue; may block for the kill grace period,
    /// counted from the first kill.
    pub fn end(&self) {
        (self.end)();
    }

    pub fn send(&self, op: PtyOp) {
        self.unwritten.add(1);
        let _ = self.tx.send(op);
    }

    pub fn unwritten(&self) -> Arc<Unwritten> {
        self.unwritten.clone()
    }

    /// (No process has the number that stands for one still to come.)
    pub fn pid(&self) -> u32 {
        self.retained.as_ref().map_or(self.pid, |kept| kept.pid().unwrap_or(u32::MAX))
    }

    pub fn retained(&self) -> Option<&Arc<dyn Retained>> {
        self.retained.as_ref()
    }
}

/// What a [`PtyWorker`] was sent and its PTY has not taken yet.
#[derive(Default)]
pub struct Unwritten(Mutex<isize>, Condvar);

impl Unwritten {
    fn add(&self, n: isize) {
        *self.0.lock().unwrap() += n;
        self.1.notify_all();
    }

    /// Whether nothing is, `until` then at the latest.
    pub fn none_by(&self, until: Instant) -> bool {
        let left = until.saturating_duration_since(Instant::now());
        let some = |n: &mut isize| *n > 0;
        !self.1.wait_timeout_while(self.0.lock().unwrap(), left, some).unwrap().1.timed_out()
    }
}

/// The shell a session runs, and its arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// Run once inside a PowerShell session at start: makes the console output
/// code page UTF-8, so a native program that writes UTF-8 bytes is decoded
/// correctly (Issue #73). Spike S5 measured that this setting persists
/// across prompts while `chcp 65001` does not. It contains no spaces or
/// quotes on purpose, so it survives command-line quoting untouched.
pub const POWERSHELL_UTF8_INIT: &str = "[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new()";

/// Run once inside a cmd.exe session at start (`/K`): makes the console
/// code page UTF-8, for the same reason (Issue #73). In cmd the setting
/// stays for the session; nothing there puts it back, as PowerShell does.
pub const CMD_UTF8_INIT: &str = "chcp 65001>nul";

/// The program's file name without `.exe`, lower case.
fn shell_stem(program: &str) -> String {
    let name = program.rsplit(['\\', '/']).next().unwrap_or(program).to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_string()
}

/// Arguments for the session shell on Windows. The Node server passes
/// `-NoLogo` to whatever the shell is; here PowerShell (7 and Windows
/// PowerShell 5.1) and cmd.exe get their UTF-8 output setting instead
/// (cmd has no use for `-NoLogo`).
pub fn windows_shell_args(program: &str) -> Vec<String> {
    match shell_stem(program).as_str() {
        "pwsh" | "powershell" => ["-NoLogo", "-NoExit", "-Command", POWERSHELL_UTF8_INIT].map(String::from).to_vec(),
        "cmd" => ["/K", CMD_UTF8_INIT].map(String::from).to_vec(),
        _ => vec!["-NoLogo".to_string()],
    }
}

/// The program as it goes onto the command line: with backslashes.
/// Windows opens `C:/Windows/System32/cmd.exe` all the same, but the
/// program reads its own command line — and cmd.exe takes the `/Windows…`
/// of a forward-slash path for switches, prints a syntax error and exits.
pub fn windows_program_path(program: &str) -> String {
    program.replace('/', "\\")
}

/// Resolve the Windows shell like `resolveWindowsShellPath` in
/// `src/shell.js`: an explicit config value wins as-is; else the first of
/// `pwsh`, `powershell` found on PATH; else the stock Windows PowerShell.
pub fn resolve_windows_shell(
    config_shell: Option<&str>,
    find_on_path: impl Fn(&str) -> Option<String>,
    exists: impl Fn(&str) -> bool,
    system_root: Option<&str>,
) -> String {
    if let Some(shell) = config_shell.filter(|s| !s.is_empty()) {
        return shell.to_string();
    }
    for prog in ["pwsh", "powershell"] {
        if let Some(found) = find_on_path(prog) {
            return found;
        }
    }
    let fallback = format!(
        "{}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
        system_root.filter(|s| !s.is_empty()).unwrap_or("C:\\Windows")
    );
    if exists(&fallback) {
        fallback
    } else {
        "powershell".to_string()
    }
}

/// First `<name>.exe` on PATH.
pub fn find_on_path(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(format!("{name}.exe")))
        .find(|candidate| candidate.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

/// The shell command for this machine and config.
pub fn shell_command(config_shell: Option<&str>) -> ShellCommand {
    if cfg!(windows) {
        let program = resolve_windows_shell(
            config_shell,
            find_on_path,
            |p| std::path::Path::new(p).exists(),
            std::env::var("SystemRoot").ok().as_deref(),
        );
        let program = windows_program_path(&program);
        let args = windows_shell_args(&program);
        ShellCommand { program, args }
    } else {
        let program = resolve_posix_shell(config_shell, std::env::var("SHELL").ok().as_deref(), |p| {
            std::path::Path::new(p).exists()
        });
        ShellCommand { program, args: posix_shell_args() }
    }
}

/// A shell with a name, as a new tab can be opened with it (BT-006 FR-28).
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub name: String,
    pub shell: ShellCommand,
    /// Where it starts. `None`: where every new tab starts.
    pub cwd: Option<PathBuf>,
}

/// The arguments of a profile that names none: what this product gives
/// the shells it knows — and nothing to a program it does not know (a
/// `-NoLogo` or a `-l` would be an error to it).
pub fn profile_args(program: &str, windows: bool) -> Vec<String> {
    let stem = shell_stem(program);
    if windows {
        match stem.as_str() {
            "pwsh" | "powershell" | "cmd" => windows_shell_args(program),
            _ => Vec::new(),
        }
    } else {
        match stem.as_str() {
            "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" => posix_shell_args(),
            _ => Vec::new(),
        }
    }
}

/// A profile of the config as it is started on Windows (`windows`) or on
/// POSIX. Arguments that are written are passed as they are.
pub fn profile_of(cfg: &crate::config::ProfileConfig, windows: bool) -> Profile {
    let program = if windows { windows_program_path(&cfg.program) } else { cfg.program.clone() };
    let args = cfg.args.clone().unwrap_or_else(|| profile_args(&program, windows));
    Profile { name: cfg.name.clone(), shell: ShellCommand { program, args }, cwd: cfg.cwd.as_deref().map(PathBuf::from) }
}

/// Resolve the POSIX shell like `shellCommand` in `src/server.js`: the
/// config value, else `$SHELL`, else zsh where it is installed, else bash.
pub fn resolve_posix_shell(config_shell: Option<&str>, env_shell: Option<&str>, exists: impl Fn(&str) -> bool) -> String {
    config_shell
        .filter(|s| !s.is_empty())
        .or(env_shell.filter(|s| !s.is_empty()))
        .map(str::to_string)
        .unwrap_or_else(|| if exists("/bin/zsh") { "/bin/zsh" } else { "/bin/bash" }.to_string())
}

/// Arguments for the session shell on POSIX (`shellArgs` in
/// `src/shell.js`): login + interactive, so a session reads the same
/// startup files as a desktop terminal (`~/.zprofile`, `~/.bash_profile`,
/// `/etc/zprofile`) — where PATH setup such as Homebrew's conventionally
/// lives.
pub fn posix_shell_args() -> Vec<String> {
    vec!["-l".to_string(), "-i".to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// A PTY whose shell has stopped reading: every write blocks until the
    /// test lets it go.
    struct StuckPty {
        entered_write: mpsc::Sender<()>,
        release: Arc<Mutex<mpsc::Receiver<()>>>,
        killed: Arc<AtomicBool>,
    }

    impl Pty for StuckPty {
        fn write(&mut self, _data: &[u8]) -> io::Result<()> {
            let _ = self.entered_write.send(());
            let _ = self.release.lock().unwrap().recv();
            Ok(())
        }
        fn resize(&mut self, _cols: u16, _rows: u16) -> io::Result<()> {
            Ok(())
        }
        fn kill(&mut self) {
            self.killed.store(true, Ordering::SeqCst);
        }
        fn kill_handle(&self) -> KillHandle {
            let killed = self.killed.clone();
            Arc::new(move || killed.store(true, Ordering::SeqCst))
        }
        fn pid(&self) -> u32 {
            1
        }
    }

    #[test]
    fn what_the_terminal_has_not_taken_is_known() {
        let (entered_write, entered) = mpsc::channel();
        let (go, release) = mpsc::channel();
        let release = Arc::new(Mutex::new(release));
        let worker = PtyWorker::start(Box::new(StuckPty { entered_write, release, killed: Arc::default() }));
        let unwritten = worker.unwritten();
        let soon = || Instant::now() + Duration::from_millis(100);
        assert!(unwritten.none_by(soon()));
        worker.send(PtyOp::Write(b"a".to_vec()));
        entered.recv().unwrap();
        assert!(!unwritten.none_by(soon()));
        go.send(()).unwrap();
        assert!(unwritten.none_by(Instant::now() + Duration::from_secs(20)));
    }

    #[test]
    fn kill_is_not_held_up_by_a_blocked_write() {
        let (entered_write, entered) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let killed = Arc::new(AtomicBool::new(false));
        let worker = PtyWorker::start(Box::new(StuckPty {
            entered_write,
            release: Arc::new(Mutex::new(release_rx)),
            killed: killed.clone(),
        }));
        worker.send(PtyOp::Write(b"into a full pipe".to_vec()));
        entered.recv_timeout(Duration::from_secs(5)).expect("the worker is inside the blocked write");
        // More work piles up behind the stuck write.
        worker.send(PtyOp::Write(b"queued".to_vec()));

        let started = Instant::now();
        worker.kill();
        assert!(killed.load(Ordering::SeqCst), "the kill ran although the worker is stuck");
        assert!(started.elapsed() < Duration::from_secs(1), "kill returned at once");
        drop(release_tx); // let the worker thread finish
    }

    #[test]
    fn config_shell_wins_as_is() {
        let shell = resolve_windows_shell(Some("C:\\x\\cmd.exe"), |_| Some("found".into()), |_| true, None);
        assert_eq!(shell, "C:\\x\\cmd.exe");
    }

    #[test]
    fn pwsh_is_preferred_then_powershell() {
        let both = |p: &str| Some(format!("C:\\bin\\{p}.exe"));
        assert_eq!(resolve_windows_shell(None, both, |_| true, None), "C:\\bin\\pwsh.exe");
        let only_ps = |p: &str| (p == "powershell").then(|| "C:\\bin\\powershell.exe".to_string());
        assert_eq!(resolve_windows_shell(None, only_ps, |_| true, None), "C:\\bin\\powershell.exe");
    }

    #[test]
    fn falls_back_to_the_stock_location_then_the_bare_name() {
        let none = |_: &str| None;
        assert_eq!(
            resolve_windows_shell(None, none, |_| true, Some("D:\\Win")),
            "D:\\Win\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"
        );
        assert_eq!(
            resolve_windows_shell(None, none, |_| true, None),
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"
        );
        assert_eq!(resolve_windows_shell(None, none, |_| false, None), "powershell");
    }

    #[test]
    fn powershell_gets_the_utf8_output_setting() {
        for program in ["C:\\Program Files\\PowerShell\\7\\pwsh.exe", "powershell", "PWSH.EXE"] {
            let args = windows_shell_args(program);
            assert_eq!(args, ["-NoLogo", "-NoExit", "-Command", POWERSHELL_UTF8_INIT], "{program}");
        }
        // Windows PowerShell 5.1, by its stock path, in any spelling.
        for program in [
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
            "C:/Windows/System32/WindowsPowerShell/v1.0/PowerShell.EXE",
        ] {
            assert_eq!(windows_shell_args(program)[3], POWERSHELL_UTF8_INIT, "{program}");
        }
    }

    #[test]
    fn a_forward_slash_path_goes_onto_the_command_line_with_backslashes() {
        assert_eq!(windows_program_path("C:/Windows/System32/Cmd.EXE"), "C:\\Windows\\System32\\Cmd.EXE");
        assert_eq!(windows_program_path("C:\\Windows/System32\\cmd.exe"), "C:\\Windows\\System32\\cmd.exe");
        assert_eq!(windows_program_path("//server/share/pwsh.exe"), "\\\\server\\share\\pwsh.exe");
        // Nothing to change: as it is.
        assert_eq!(windows_program_path("powershell"), "powershell");
        assert_eq!(windows_program_path("C:\\Program Files\\PowerShell\\7\\pwsh.exe"), "C:\\Program Files\\PowerShell\\7\\pwsh.exe");
        assert_eq!(windows_program_path(""), "");
    }

    #[test]
    fn cmd_gets_the_utf8_code_page() {
        for program in ["C:\\Windows\\System32\\cmd.exe", "cmd", "CMD.EXE", "C:/Windows/System32/cmd.exe"] {
            assert_eq!(windows_shell_args(program), ["/K", CMD_UTF8_INIT], "{program}");
        }
        // As one argument it reaches cmd quoted, which /K takes as the
        // command; the redirection keeps "Active code page: 65001" off the
        // screen.
        assert_eq!(CMD_UTF8_INIT, "chcp 65001>nul");
    }

    #[test]
    fn a_shell_that_is_neither_gets_what_the_node_server_passes() {
        // Not PowerShell, not cmd — including names that merely contain
        // them, a directory called cmd.exe, and no name at all.
        for program in [
            "C:\\tools\\nu.exe",
            "C:\\Program Files\\Git\\bin\\bash.exe",
            "C:\\tools\\pwsh-preview.exe",
            "C:\\tools\\mycmd.exe",
            "C:\\cmd.exe\\shell.exe",
            "cmd.exe.bak",
            "",
        ] {
            assert_eq!(windows_shell_args(program), ["-NoLogo"], "{program}");
        }
    }

    #[test]
    fn the_posix_shell_is_the_config_value_then_shell_then_zsh_then_bash() {
        let any = |_: &str| true;
        let none = |_: &str| false;
        assert_eq!(resolve_posix_shell(Some("/opt/fish"), Some("/bin/zsh"), any), "/opt/fish");
        assert_eq!(resolve_posix_shell(None, Some("/usr/bin/fish"), any), "/usr/bin/fish");
        assert_eq!(resolve_posix_shell(Some(""), Some(""), any), "/bin/zsh");
        assert_eq!(resolve_posix_shell(None, None, |p| p == "/bin/zsh"), "/bin/zsh");
        assert_eq!(resolve_posix_shell(None, None, none), "/bin/bash");
    }

    #[test]
    fn a_posix_shell_is_started_as_a_login_and_interactive_shell() {
        assert_eq!(posix_shell_args(), ["-l", "-i"]);
    }

    #[test]
    fn a_profile_without_args_gets_what_its_shell_needs_and_one_with_args_gets_those() {
        // BT-006 FR-28. Windows: PowerShell and cmd get their UTF-8 setting.
        for program in ["pwsh", "C:\\Program Files\\PowerShell\\7\\pwsh.exe", "powershell.exe", "CMD.EXE"] {
            assert_eq!(profile_args(program, true), windows_shell_args(program), "{program}");
        }
        // …and a program this product does not know gets nothing (not `-NoLogo`).
        for program in ["wsl.exe", "C:\\Windows\\System32\\wsl.exe", "bash.exe", "python.exe", "nu"] {
            assert_eq!(profile_args(program, true), Vec::<String>::new(), "{program}");
        }
        // POSIX: a shell is a login shell that reads its start files; another program gets nothing.
        for program in ["/bin/zsh", "bash", "/usr/bin/fish", "sh", "dash", "ksh"] {
            assert_eq!(profile_args(program, false), ["-l", "-i"], "{program}");
        }
        for program in ["python3", "/usr/bin/tmux", "pwsh"] {
            assert_eq!(profile_args(program, false), Vec::<String>::new(), "{program}");
        }
        // The profile as it is started.
        let cfg = |args: Option<Vec<String>>, cwd: Option<&str>| crate::config::ProfileConfig {
            name: "p".into(),
            program: "C:/tools/x.exe".into(),
            args,
            cwd: cwd.map(str::to_string),
        };
        let given = profile_of(&cfg(Some(vec!["-d".into(), "Ubuntu".into()]), Some("/work")), true);
        assert_eq!((given.name.as_str(), given.shell.program.as_str()), ("p", "C:\\tools\\x.exe"), "with backslashes, as the shell of + is");
        assert_eq!(given.shell.args, ["-d", "Ubuntu"], "as written: nothing is added");
        assert_eq!(given.cwd, Some(PathBuf::from("/work")));
        let empty = profile_of(&cfg(Some(vec![]), None), true);
        assert_eq!((empty.shell.args.len(), empty.cwd.clone()), (0, None), "an empty list is no arguments");
        let posix = profile_of(&cfg(None, None), false);
        assert_eq!((posix.shell.program.as_str(), posix.shell.args.len()), ("C:/tools/x.exe", 0));
        let cmd = profile_of(&crate::config::ProfileConfig { name: "c".into(), program: "cmd.exe".into(), args: None, cwd: None }, true);
        assert_eq!(cmd.shell.args, ["/K", CMD_UTF8_INIT]);
    }
    #[test]
    fn the_utf8_setting_needs_no_quoting() {
        assert!(!POWERSHELL_UTF8_INIT.contains([' ', '"', '\t']));
    }
}
