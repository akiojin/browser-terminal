//! The PTY seam.
//!
//! A [`PtyBackend`] starts a program on a pseudo terminal and reports its
//! output through an [`EventSink`]. Everything behind this trait blocks
//! (pipe reads and writes, process waits), so none of it runs on the async
//! runtime: a backend owns its reader thread, and the coordinator talks to a
//! live PTY only through a [`PtyWorker`], which runs the blocking calls on a
//! thread of its own.

use std::io;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

#[cfg(windows)]
pub mod conpty;

/// What to start, and how.
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Variables set on top of this process's environment.
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PtyEvent {
    /// Bytes read from the terminal, in stream order.
    Output(Vec<u8>),
    /// The program ended and the stream reached EOF. Sent exactly once,
    /// after every `Output` — including the tail that only arrives once the
    /// pseudo console is closed (spike S5).
    Exited,
}

pub type EventSink = Box<dyn Fn(PtyEvent) + Send + Sync + 'static>;

/// A live pseudo terminal. Calls may block.
pub trait Pty: Send {
    fn write(&mut self, data: &[u8]) -> io::Result<()>;
    fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()>;
    /// Forcibly end the program this PTY started.
    fn kill(&mut self);
    fn pid(&self) -> u32;
}

pub trait PtyBackend: Send + Sync {
    fn spawn(&self, spec: &SpawnSpec, sink: EventSink) -> io::Result<Box<dyn Pty>>;
}

/// The backend for this platform.
pub fn native_backend() -> std::sync::Arc<dyn PtyBackend> {
    #[cfg(windows)]
    {
        std::sync::Arc::new(conpty::ConPtyBackend)
    }
    #[cfg(not(windows))]
    {
        std::sync::Arc::new(Unsupported)
    }
}

/// Placeholder for the platforms whose PTY is not part of this slice (the
/// POSIX implementation comes with the 3-OS release work of Phase 1).
#[cfg(not(windows))]
struct Unsupported;

#[cfg(not(windows))]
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

/// Owns a [`Pty`] on a dedicated thread and feeds it operations in order.
/// Sending never blocks the caller. Dropping the worker ends the thread,
/// which drops the PTY.
pub struct PtyWorker {
    tx: mpsc::Sender<PtyOp>,
    /// One message per executed `Kill`.
    killed: mpsc::Receiver<()>,
    pid: u32,
}

impl PtyWorker {
    pub fn start(mut pty: Box<dyn Pty>) -> Self {
        let pid = pty.pid();
        let (tx, rx) = mpsc::channel::<PtyOp>();
        let (killed_tx, killed) = mpsc::channel::<()>();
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
                        PtyOp::Kill => {
                            pty.kill();
                            let _ = killed_tx.send(());
                        }
                    }
                }
            })
            .expect("spawn pty worker thread");
        PtyWorker { tx, killed, pid }
    }

    /// Wait until a `Kill` sent earlier has been carried out. Returns
    /// `false` when it had not within `timeout` (a worker stuck in a
    /// blocking write, for instance). Blocks the caller.
    pub fn wait_killed(&self, timeout: Duration) -> bool {
        self.killed.recv_timeout(timeout).is_ok()
    }

    pub fn send(&self, op: PtyOp) {
        let _ = self.tx.send(op);
    }

    pub fn pid(&self) -> u32 {
        self.pid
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

fn is_powershell(program: &str) -> bool {
    let name = program.rsplit(['\\', '/']).next().unwrap_or(program).to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    stem == "pwsh" || stem == "powershell"
}

/// Arguments for the session shell on Windows. The Node server passes
/// `-NoLogo`; PowerShell additionally gets the UTF-8 output setting.
pub fn windows_shell_args(program: &str) -> Vec<String> {
    if is_powershell(program) {
        ["-NoLogo", "-NoExit", "-Command", POWERSHELL_UTF8_INIT].map(String::from).to_vec()
    } else {
        vec!["-NoLogo".to_string()]
    }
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
        let args = windows_shell_args(&program);
        ShellCommand { program, args }
    } else {
        let program = config_shell
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| {
                if std::path::Path::new("/bin/zsh").exists() { "/bin/zsh" } else { "/bin/bash" }.to_string()
            });
        ShellCommand { program, args: vec!["-l".into(), "-i".into()] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(windows_shell_args("C:\\Windows\\System32\\cmd.exe"), ["-NoLogo"]);
    }

    #[test]
    fn the_utf8_setting_needs_no_quoting() {
        assert!(!POWERSHELL_UTF8_INIT.contains([' ', '"', '\t']));
    }
}
