//! Windows ConPTY, called directly with creation flags 0.
//!
//! Spike S5 decided this: flags 0 is what node-pty uses and it reproduced
//! node-pty's byte stream; `portable-pty` hard-codes
//! `PSEUDOCONSOLE_INHERIT_CURSOR`, under which the shell prints nothing
//! until somebody answers a cursor-position request — a dead terminal for a
//! session nobody has attached to yet.
//!
//! End of stream is this module's job (S5, "End of stream"): the output pipe
//! does not reach EOF when the shell exits. A waiter thread watches the
//! process handle and then calls `ClosePseudoConsole`; only then do the last
//! bytes (about 19: win32-input mode off, focus reporting off, attribute
//! reset) and EOF arrive. The reader thread delivers that tail before it
//! reports `Exited`.
//!
//! Process creation lives in this one function (spike S2, rule A): handles
//! are not inherited (`bInheritHandles = FALSE`), and nothing here relies on
//! a Job Object existing or not existing around the server.

use super::{EndAll, EventSink, KillHandle, Pty, PtyBackend, PtyEvent, SpawnSpec, NOT_INHERITED};
use std::ffi::{c_void, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::sync::{mpsc, Arc, Mutex};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Console::{
    ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
    INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
    STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

/// Start a named thread.
fn start_thread(name: String, body: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new().name(name).spawn(body).map(drop)
}

/// The reader thread: deliver the output stream to EOF, then report the
/// exit — but only for a PTY that `spawn` actually returned.
///
/// `committed` receives a message once `spawn` has succeeded and is
/// dropped without one when the attempt is abandoned after this thread was
/// started. An abandoned attempt is still read to EOF (the pseudo console
/// cannot close otherwise) but publishes NOTHING: its sink belongs to a
/// session the caller may already be creating again under the same id (the
/// restore retry), and a late `Exited` from the failed attempt would end
/// the new session.
fn pump(mut output: impl Read, committed: mpsc::Receiver<()>, sink: EventSink) {
    let live = committed.recv().is_ok();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match output.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) if live => sink(PtyEvent::Output(buf[..n].to_vec())),
            Ok(_) => {}
        }
    }
    if live {
        sink(PtyEvent::Exited);
    }
}

/// `dwFlags` for `CreatePseudoConsole`. Must stay 0 (see the module docs).
const PSEUDOCONSOLE_FLAGS: u32 = 0;

pub struct ConPtyBackend;

impl PtyBackend for ConPtyBackend {
    fn spawn(&self, spec: &SpawnSpec, sink: EventSink) -> io::Result<Box<dyn Pty>> {
        spawn(spec, sink, false).map(|pty| Box::new(pty) as Box<dyn Pty>)
    }
}

/// Only retained PTYs use a seat Job. The ordinary backend stays unchanged.
pub fn retained(spec: &SpawnSpec, sink: EventSink) -> io::Result<(Box<dyn Pty>, EndAll)> {
    let pty = spawn(spec, sink, true)?;
    let (process, console) = (pty.process.clone(), pty.console.clone());
    Ok((Box::new(pty), Box::new(move || end_all(&process, &console))))
}

/// How long the system gets to end what was in the Job of a seat: the shell,
/// and then the rest. (The host waits 10 s for the answer.)
const END_ALL: std::time::Duration = std::time::Duration::from_secs(4);

/// End everything in the seat's Job, and be sure of it: the Job counts what
/// still runs. Whatever the shell started is in it, and cannot leave it.
fn end_all(process: &Process, console: &PseudoConsole) -> io::Result<Vec<u32>> {
    let mut seat = process.seat.lock().unwrap();
    // (`None`: it had been ended before, to the last one.)
    let Some(job) = seat.as_ref() else { return Ok(vec![]) };
    job.terminate()?;
    // SAFETY: the reference keeps the process handle open for the wait.
    if unsafe { WaitForSingleObject(process.handle(), END_ALL.as_millis() as u32) } != WAIT_OBJECT_0 {
        return Err(io::Error::other("the program still runs after it was ended"));
    }
    // As in `end_handle`.
    console.close();
    let until = std::time::Instant::now() + END_ALL;
    loop {
        match job.running()? {
            0 => break,
            left if std::time::Instant::now() >= until => {
                return Err(io::Error::other(format!("{left} of its processes still run after they were ended")));
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
    *seat = None;
    Ok(vec![])
}

/// BT-008 FR-18. Only the comparison workload exposes handle numbers.
#[cfg(all(feature = "supervisor-lab", debug_assertions))]
pub struct ComparisonHandles {
    pub input: usize,
    pub output: usize,
    pub shell: usize,
    pub job: usize,
    pub console_closed: Arc<std::sync::atomic::AtomicBool>,
}

/// Record numbers only. Keeping a duplicate Job handle would prevent kill-on-close.
#[cfg(all(feature = "supervisor-lab", debug_assertions))]
pub fn comparison_seat(spec: &SpawnSpec, sink: EventSink) -> io::Result<(Box<dyn Pty>, ComparisonHandles)> {
    use std::os::windows::io::AsRawHandle;
    let pty = spawn(spec, sink, true)?;
    let handles = ComparisonHandles {
        input: pty.input.as_raw_handle() as usize,
        output: pty.output_number,
        shell: pty.process.handle as usize,
        job: pty.process.seat.lock().unwrap().as_ref().expect("isolated seat").comparison_number(),
        console_closed: pty.console_closed.clone(),
    };
    Ok((Box::new(pty), handles))
}

/// The pseudo console handle, closed exactly once. Stored as an integer so
/// the wrapper is `Send + Sync` whatever the handle's pointer-ness.
struct PseudoConsole(Mutex<Option<isize>>);

impl PseudoConsole {
    fn close(&self) {
        // Held across the call so a concurrent resize cannot use a handle
        // that is being closed.
        let mut guard = self.0.lock().unwrap();
        if let Some(hpc) = guard.take() {
            unsafe { ClosePseudoConsole(hpc as HPCON) };
        }
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        self.close();
    }
}

/// The shell's process handle.
struct Process {
    handle: isize,
    seat: Mutex<Option<crate::update::job::OwnJob>>,
}

impl Process {
    fn handle(&self) -> HANDLE {
        self.handle as HANDLE
    }

    /// End the process. Harmless when it has already exited.
    fn terminate(&self) {
        if self.seat.lock().unwrap().take().is_some() {
            return; // Closing this seat's Job also terminates its descendants.
        }
        unsafe { TerminateProcess(self.handle(), 1) };
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle()) };
    }
}

pub struct ConPty {
    #[cfg(all(feature = "supervisor-lab", debug_assertions))]
    output_number: usize,
    #[cfg(all(feature = "supervisor-lab", debug_assertions))]
    console_closed: Arc<std::sync::atomic::AtomicBool>,
    isolated: bool,
    input: File,
    console: Arc<PseudoConsole>,
    process: Arc<Process>,
    pid: u32,
}

impl Pty for ConPty {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.input.write_all(data)
    }

    fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        let guard = self.console.0.lock().unwrap();
        let Some(hpc) = *guard else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pseudo console is closed"));
        };
        let hr = unsafe { ResizePseudoConsole(hpc as HPCON, coord(cols, rows)) };
        if hr == 0 {
            Ok(())
        } else {
            Err(io::Error::other(format!("ResizePseudoConsole failed: {hr:#x}")))
        }
    }

    fn kill(&mut self) {
        self.process.terminate();
    }

    fn kill_handle(&self) -> KillHandle {
        // Shares the process handle, so it stays valid for as long as the
        // handle is held, and needs nothing else of the PTY.
        let process = self.process.clone();
        Arc::new(move || process.terminate())
    }

    fn end_handle(&self) -> super::EndHandle {
        if !self.isolated {
            return Arc::new(|| {});
        }
        // EOF can race the return of ClosePseudoConsole. Join the close
        // through its mutex before the holder publishes its final receipt.
        // The reader keeps draining the pipe on its own thread.
        let process = self.process.clone();
        let console = self.console.clone();
        Arc::new(move || {
            // SAFETY: the Arc keeps the process handle open for the wait.
            unsafe { WaitForSingleObject(process.handle(), INFINITE) };
            console.close();
        })
    }

    fn pid(&self) -> u32 {
        self.pid
    }
}

impl Drop for ConPty {
    fn drop(&mut self) {
        // A PTY nobody owns any more must not leave its shell running. The
        // waiter thread then closes the pseudo console and the reader
        // drains to EOF.
        self.kill();
    }
}

fn coord(cols: u16, rows: u16) -> COORD {
    COORD { X: cols.min(i16::MAX as u16) as i16, Y: rows.min(i16::MAX as u16) as i16 }
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

/// Quote one argument for a Windows command line (the rules
/// `CommandLineToArgvW` and the MSVC runtime parse by).
pub fn quote_arg(arg: &str, out: &mut String) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, and the quote escaped.
                out.extend(std::iter::repeat('\\').take(backslashes * 2 + 1));
                backslashes = 0;
                out.push('"');
                continue;
            }
            _ => {
                out.extend(std::iter::repeat('\\').take(backslashes));
                backslashes = 0;
            }
        }
        if ch != '\\' {
            out.push(ch);
        }
    }
    // Trailing backslashes are doubled so they do not escape the closing quote.
    out.extend(std::iter::repeat('\\').take(backslashes * 2));
    out.push('"');
}

pub fn command_line(program: &str, args: &[String]) -> String {
    let mut line = String::new();
    quote_arg(program, &mut line);
    for arg in args {
        line.push(' ');
        quote_arg(arg, &mut line);
    }
    line
}

/// A `CREATE_UNICODE_ENVIRONMENT` block: this process's environment
/// without [`NOT_INHERITED`], with `overrides` applied (names compare
/// case-insensitively), sorted by name.
pub fn environment_block(
    base: impl Iterator<Item = (OsString, OsString)>,
    overrides: &[(String, String)],
) -> Vec<u16> {
    let key = |name: &OsStr| name.to_string_lossy().to_uppercase();
    let mut vars: Vec<(OsString, OsString)> = base
        .filter(|(name, _)| !NOT_INHERITED.contains(&key(name).as_str()))
        .filter(|(name, _)| !overrides.iter().any(|(o, _)| o.to_uppercase() == key(name)))
        .collect();
    vars.extend(overrides.iter().map(|(n, v)| (OsString::from(n), OsString::from(v))));
    vars.sort_by_key(|(name, _)| key(name));
    let mut block = Vec::new();
    for (name, value) in vars {
        block.extend(name.encode_wide());
        block.push(b'=' as u16);
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

fn spawn(spec: &SpawnSpec, sink: EventSink, _isolate: bool) -> io::Result<ConPty> {
    unsafe {
        let mut in_read: HANDLE = std::ptr::null_mut();
        let mut in_write: HANDLE = std::ptr::null_mut();
        let mut out_read: HANDLE = std::ptr::null_mut();
        let mut out_write: HANDLE = std::ptr::null_mut();
        if CreatePipe(&mut in_read, &mut in_write, std::ptr::null(), 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        if CreatePipe(&mut out_read, &mut out_write, std::ptr::null(), 0) == 0 {
            let err = io::Error::last_os_error();
            CloseHandle(in_read);
            CloseHandle(in_write);
            return Err(err);
        }

        let mut hpc: HPCON = std::mem::zeroed();
        let hr = CreatePseudoConsole(coord(spec.cols, spec.rows), in_read, out_write, PSEUDOCONSOLE_FLAGS, &mut hpc);
        // The pseudo console holds its own references to these two ends.
        CloseHandle(in_read);
        CloseHandle(out_write);
        // From here on these own the remaining handles: an early return
        // closes them.
        let input = File::from_raw_handle(in_write as _);
        let out_read = File::from_raw_handle(out_read as _);
        if hr != 0 {
            return Err(io::Error::other(format!("CreatePseudoConsole failed: {hr:#x}")));
        }
        let console = Arc::new(PseudoConsole(Mutex::new(Some(hpc as isize))));
        // Declared AFTER `console` on purpose: locals are dropped in reverse
        // order, so on every early return below the output pipe is closed
        // before the pseudo console is. Before Windows 11 24H2
        // `ClosePseudoConsole` waits until that pipe is drained or closed,
        // and nobody reads it until the reader thread runs.
        #[cfg(all(feature = "supervisor-lab", debug_assertions))]
        let output_number = std::os::windows::io::AsRawHandle::as_raw_handle(&out_read) as usize;
        let output = out_read;

        let mut size = 0usize;
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
        let mut list = vec![0u64; size / 8 + 1];
        let list_ptr = list.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        if InitializeProcThreadAttributeList(list_ptr, 1, 0, &mut size) == 0 {
            return Err(io::Error::last_os_error());
        }
        if UpdateProcThreadAttribute(
            list_ptr,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            hpc as *const c_void,
            std::mem::size_of::<HPCON>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        ) == 0
        {
            let err = io::Error::last_os_error();
            DeleteProcThreadAttributeList(list_ptr);
            return Err(err);
        }

        let mut si: STARTUPINFOEXW = std::mem::zeroed();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        // Keep the child off whatever std handles this (possibly
        // redirected) server process has; it talks to the pseudo console.
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        si.lpAttributeList = list_ptr;

        let mut cmd = wide(OsStr::new(&command_line(&spec.program, &spec.args)));
        let env = environment_block(std::env::vars_os().filter(|(name, _)| !spec.unset.iter().any(|s| s.to_uppercase() == name.to_string_lossy().to_uppercase())), &spec.env);
        let cwd = wide(spec.cwd.as_os_str());
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
        let flags = if _isolate { flags | windows_sys::Win32::System::Threading::CREATE_SUSPENDED } else { flags };
        let created = CreateProcessW(
            std::ptr::null(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0, // bInheritHandles = FALSE
            flags,
            env.as_ptr() as *const c_void,
            cwd.as_ptr(),
            &si.StartupInfo,
            &mut pi,
        );
        let create_err = io::Error::last_os_error();
        DeleteProcThreadAttributeList(list_ptr);
        if created == 0 {
            return Err(create_err);
        }
        // Assign before the first instruction so even the first child
        // belongs to this seat. A failed assignment starts nothing.
        let seat = if _isolate {
            let assigned = crate::update::job::OwnJob::create(crate::update::verdict::JOB_KILL_ON_CLOSE)
                .and_then(|job| {
                    job.assign(pi.hProcess)?;
                    if windows_sys::Win32::System::Threading::ResumeThread(pi.hThread) == u32::MAX {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(job)
                });
            match assigned {
                Ok(job) => Some(job),
                Err(e) => {
                    TerminateProcess(pi.hProcess, 1);
                    CloseHandle(pi.hProcess);
                    CloseHandle(pi.hThread);
                    return Err(e);
                }
            }
        } else { None };
        CloseHandle(pi.hThread);
        let process = Arc::new(Process {
            handle: pi.hProcess as isize,
            seat: Mutex::new(seat),
        });
        let pid = pi.dwProcessId;

        // The shell is running now. If a thread below cannot be started the
        // session is not usable: the shell must be ended, and the pseudo
        // console must never be closed while nobody reads the output pipe
        // (before Windows 11 24H2 `ClosePseudoConsole` waits for the pipe
        // to be drained or closed).

        // Reader first: deliver the stream to EOF, then report the exit.
        // If the thread cannot start, the closure is dropped and with it
        // the output pipe — closed before `console` goes out of scope.
        // The reader publishes nothing until this function has committed
        // to returning the PTY (see `pump`).
        let (commit, committed) = mpsc::channel::<()>();
        let reader = start_thread(format!("pty-read-{pid}"), move || pump(output, committed, sink));
        if let Err(e) = reader {
            TerminateProcess(process.handle(), 1);
            return Err(e);
        }

        // Waiter: once the shell has exited, close the pseudo console so
        // the output pipe can reach EOF.
        #[cfg(all(feature = "supervisor-lab", debug_assertions))]
        let console_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiter = {
            #[cfg(all(feature = "supervisor-lab", debug_assertions))]
            let closed = console_closed.clone();
            let process = process.clone();
            let console = console.clone();
            start_thread(format!("pty-wait-{pid}"), move || {
                WaitForSingleObject(process.handle(), INFINITE);
                console.close();
                #[cfg(all(feature = "supervisor-lab", debug_assertions))]
                closed.store(true, std::sync::atomic::Ordering::Release);
            })
        };
        if let Err(e) = waiter {
            // Abandon the attempt: the reader now drains the pipe without
            // publishing anything, so closing the console here cannot
            // block, and it lets the reader finish.
            drop(commit);
            TerminateProcess(process.handle(), 1);
            console.close();
            return Err(e);
        }

        // Both threads run: the PTY is returned, its events are published.
        let _ = commit.send(());
        Ok(ConPty {
            #[cfg(all(feature = "supervisor-lab", debug_assertions))]
            output_number,
            #[cfg(all(feature = "supervisor-lab", debug_assertions))]
            console_closed,
            isolated: _isolate,
            input,
            console,
            process,
            pid,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn quoted(arg: &str) -> String {
        let mut out = String::new();
        quote_arg(arg, &mut out);
        out
    }

    #[test]
    fn creation_flags_are_zero() {
        // Spike S5: any INHERIT_CURSOR here silences the shell until a
        // client answers ESC[6n.
        assert_eq!(PSEUDOCONSOLE_FLAGS, 0);
    }

    #[test]
    fn arguments_are_quoted_for_the_windows_parser() {
        assert_eq!(quoted("-NoLogo"), "-NoLogo");
        assert_eq!(quoted(""), "\"\"");
        assert_eq!(quoted("a b"), "\"a b\"");
        assert_eq!(quoted("a\"b"), "\"a\\\"b\"");
        assert_eq!(quoted("C:\\dir with space\\"), "\"C:\\dir with space\\\\\"");
        assert_eq!(quoted("a\\\"b"), "\"a\\\\\\\"b\"");
        assert_eq!(quoted("C:\\plain\\path"), "C:\\plain\\path");
        assert_eq!(
            command_line("C:\\Program Files\\PowerShell\\7\\pwsh.exe", &["-NoLogo".into()]),
            "\"C:\\Program Files\\PowerShell\\7\\pwsh.exe\" -NoLogo"
        );
    }

    #[test]
    fn environment_block_overrides_case_insensitively_and_sorts() {
        let base = vec![
            (OsString::from("b"), OsString::from("2")),
            (OsString::from("Term"), OsString::from("dumb")),
            (OsString::from("A"), OsString::from("1")),
        ];
        let block = environment_block(base.into_iter(), &[("TERM".into(), "xterm-256color".into())]);
        let text = String::from_utf16(&block).unwrap();
        assert_eq!(text, "A=1\0b=2\0TERM=xterm-256color\0\0");
    }

    #[test]
    fn environment_block_leaves_no_color_behind() {
        // NO_COLOR is not handed down, however this process spells it;
        // what a session asks for by name still is.
        let base = || {
            vec![
                (OsString::from("No_Color"), OsString::from("1")),
                (OsString::from("BT_LAUNCHER_VERSION"), OsString::from("1")),
                (OsString::from("NO_COLOR_SCHEME"), OsString::from("kept")),
                (OsString::from("A"), OsString::from("1")),
            ]
        };
        let text = String::from_utf16(&environment_block(base().into_iter(), &[])).unwrap();
        assert_eq!(text, "A=1\0NO_COLOR_SCHEME=kept\0\0");
        let text = String::from_utf16(&environment_block(base().into_iter(), &[("NO_COLOR".into(), "asked".into())])).unwrap();
        assert_eq!(text, "A=1\0NO_COLOR=asked\0NO_COLOR_SCHEME=kept\0\0");
    }

    #[test]
    fn a_shell_does_not_inherit_no_color() {
        // The server was started from a tool that sets NO_COLOR for its
        // own children: the shell must not see it. The variable has to be
        // in the spawning process's environment, and this process's
        // environment is shared with the tests running beside this one,
        // so the test runs itself again, alone, in a process that is
        // started with it. (`cmd` leaves the name of an unset variable
        // as it is.)
        const INNER: &str = "BT_TEST_STARTED_WITH_NO_COLOR";
        if std::env::var_os(INNER).is_none() {
            let again = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "pty::conpty::tests::a_shell_does_not_inherit_no_color", "--test-threads=1"])
                .env(INNER, "1")
                .env("NO_COLOR", "1")
                .output()
                .unwrap();
            let said = format!("{}{}", String::from_utf8_lossy(&again.stdout), String::from_utf8_lossy(&again.stderr));
            assert!(again.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        assert_eq!(std::env::var("NO_COLOR").as_deref(), Ok("1"), "the precondition of this test");
        let (sink, rx) = collecting_sink();
        let _pty = ConPtyBackend.spawn(&cmd_spec(&["/d", "/c", "echo marker-%BT_PTY_TEST%-[%NO_COLOR%]"]), sink).unwrap();
        let (bytes, _) = read_to_exit(&rx, Duration::from_secs(20));
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("marker-from-env-block-[%NO_COLOR%]"), "output was {text:?}");
    }

    /// Collects a PTY's events on a channel.
    fn collecting_sink() -> (EventSink, mpsc::Receiver<PtyEvent>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        (Box::new(move |ev| drop(tx.lock().unwrap().send(ev))), rx)
    }

    fn cmd_spec(args: &[&str]) -> SpawnSpec {
        SpawnSpec {
            program: format!("{}\\System32\\cmd.exe", std::env::var("SystemRoot").unwrap_or("C:\\Windows".into())),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: std::env::temp_dir(),
            unset: vec![], env: vec![("BT_PTY_TEST".into(), "from-env-block".into())],
            cols: 80,
            rows: 24,
        }
    }

    /// Read events until `Exited`, or panic at the deadline.
    fn read_to_exit(rx: &mpsc::Receiver<PtyEvent>, timeout: Duration) -> (Vec<u8>, usize) {
        let deadline = Instant::now() + timeout;
        let mut bytes = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(PtyEvent::Output(data)) => bytes.extend(data),
                Ok(PtyEvent::Kept(_) | PtyEvent::NotStarted(_) | PtyEvent::NotKept(_)) => unreachable!("its PTY is here"),
                Ok(PtyEvent::Exited) => {
                    // Nothing may follow Exited.
                    let after = rx.recv_timeout(Duration::from_millis(300)).is_ok() as usize;
                    return (bytes, after);
                }
                Err(_) => panic!("no Exited within {timeout:?}; got {:?}", String::from_utf8_lossy(&bytes)),
            }
        }
    }

    #[test]
    fn an_abandoned_spawn_is_drained_but_publishes_no_events() {
        // The attempt failed after the reader was started: the stream is
        // read to its end, and neither output nor Exited reaches the sink.
        let (sink, rx) = collecting_sink();
        let (commit, committed) = mpsc::channel::<()>();
        drop(commit);
        let mut stream = io::Cursor::new(b"output of the failed attempt".to_vec());
        pump(&mut stream, committed, sink);
        assert_eq!(stream.position(), 28, "the stream was drained");
        assert!(rx.try_recv().is_err(), "an abandoned attempt published an event");
    }

    #[test]
    fn a_committed_spawn_publishes_its_output_then_exited_and_nothing_before_the_commit() {
        let (sink, rx) = collecting_sink();
        let (commit, committed) = mpsc::channel::<()>();
        let reader = std::thread::spawn(move || pump(io::Cursor::new(b"tail".to_vec()), committed, sink));
        // Not committed yet: nothing is published, however long it takes.
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        commit.send(()).unwrap();
        reader.join().unwrap();
        assert_eq!(rx.try_recv().ok(), Some(PtyEvent::Output(b"tail".to_vec())));
        assert_eq!(rx.try_recv().ok(), Some(PtyEvent::Exited));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn output_arrives_without_a_client_and_the_stream_ends_with_exited() {
        // Nobody answers anything here: with flags 0 the program's output
        // must arrive on its own (the AT-PTY-1 precondition), the
        // environment block must reach the child, and Exited must come
        // exactly once, after the drained tail.
        let (sink, rx) = collecting_sink();
        let pty = ConPtyBackend.spawn(&cmd_spec(&["/d", "/c", "echo marker-%BT_PTY_TEST%"]), sink).unwrap();
        assert!(pty.pid() > 0);
        let (bytes, after_exit) = read_to_exit(&rx, Duration::from_secs(20));
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("marker-from-env-block"), "output was {text:?}");
        assert_eq!(after_exit, 0, "events after Exited");
        // The tail that only arrives after ClosePseudoConsole (S5).
        assert!(text.contains("\x1b[?9001l\x1b[?1004l"), "no drained tail in {text:?}");
    }

    /// BT-003 FR-90, AC-83.
    #[test]
    fn ending_a_kept_terminal_ends_all_that_its_program_has_started() {
        use crate::update::process::created_at;
        let (sink, rx) = collecting_sink();
        let mut spec = cmd_spec(&[]);
        spec.program = spec.program.replace("cmd.exe", "WindowsPowerShell\\v1.0\\powershell.exe");
        // Two with consoles of their own, which no end of this one reaches.
        let start = "$p = Start-Process ping -ArgumentList '-n','600','127.0.0.1' -WindowStyle Hidden -PassThru; ('child-' + $p.Id + '-'); ";
        spec.args = vec!["-NoProfile".into(), "-Command".into(), format!("{start}{start}Start-Sleep 600")];
        let (pty, end) = retained(&spec, sink).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut bytes = Vec::new();
        let pids = loop {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let found: Vec<u32> = text.split("child-").skip(1).filter_map(|t| t.split_once('-')?.0.parse().ok()).collect();
            if found.len() == 2 {
                break found;
            }
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(PtyEvent::Output(data)) => bytes.extend(data),
                other => panic!("expected output, got {other:?} after {text:?}"),
            }
        };
        assert!(pids.iter().all(|pid| created_at(*pid).is_some()));
        assert_eq!(end().unwrap(), Vec::<u32>::new());
        assert!(pids.iter().all(|pid| created_at(*pid).is_none()), "{pids:?}");
        assert!(created_at(pty.pid()).is_none());
        read_to_exit(&rx, Duration::from_secs(20));
        end().unwrap();
    }

    #[test]
    fn input_reaches_the_shell_and_kill_ends_the_stream() {
        let (sink, rx) = collecting_sink();
        let mut pty = ConPtyBackend.spawn(&cmd_spec(&["/d", "/q"]), sink).unwrap();
        pty.write(b"echo typed-%BT_PTY_TEST%\r").unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut bytes = Vec::new();
        while !String::from_utf8_lossy(&bytes).contains("typed-from-env-block") {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(PtyEvent::Output(data)) => bytes.extend(data),
                other => panic!("expected output, got {other:?} after {:?}", String::from_utf8_lossy(&bytes)),
            }
        }
        pty.resize(100, 30).unwrap();
        // Through the detached handle, as the coordinator kills.
        (pty.kill_handle())();
        let (_, after_exit) = read_to_exit(&rx, Duration::from_secs(20));
        assert_eq!(after_exit, 0);
        // The console is closed once the shell is gone: resize now fails
        // cleanly instead of touching a dead handle.
        assert!(pty.resize(90, 20).is_err());
    }

    #[test]
    fn kill_ends_a_shell_that_reads_nothing_while_writes_pile_up() {
        // The shutdown case on a real pseudo console: a program that never
        // reads its input, a worker fed far more input than any pipe
        // buffers, and a kill that must not wait for any of it.
        let (sink, rx) = collecting_sink();
        let pty = ConPtyBackend.spawn(&cmd_spec(&["/d", "/c", "ping -n 300 127.0.0.1 >nul"]), sink).unwrap();
        let worker = crate::pty::PtyWorker::start(pty);
        for _ in 0..256 {
            worker.send(crate::pty::PtyOp::Write(vec![b'x'; 1 << 20])); // 256 MiB in all
        }
        std::thread::sleep(Duration::from_millis(500)); // the worker is in the middle of them
        let started = Instant::now();
        worker.kill();
        assert!(started.elapsed() < Duration::from_secs(1), "kill returned at once");
        // The shell (which would otherwise run for five minutes) is gone.
        let (_, after_exit) = read_to_exit(&rx, Duration::from_secs(20));
        assert_eq!(after_exit, 0);
    }

    #[test]
    fn a_missing_program_is_an_error_not_a_session() {
        let (sink, _rx) = collecting_sink();
        let mut spec = cmd_spec(&[]);
        spec.program = "C:\\no\\such\\dir\\shell.exe".into();
        assert!(ConPtyBackend.spawn(&spec, sink).is_err());
    }
}
