//! Starting the successor (BT-001 rule C, BT-002 NFR-2; spike S2).
//!
//! S2 measured what a successor must not be: a child of the predecessor
//! (a tree kill takes it), or a member of a Job the predecessor is held in
//! (the Job's close takes it, and a relay hop does not leave a Job). The
//! one recipe that survived both was a process the predecessor does not
//! create itself: WMI's `Win32_Process.Create` starts it from the WMI
//! provider host, so it inherits neither the parent link nor the Job.
//!
//! The procedure here:
//!
//! 1. the predecessor writes a [`Spec`] (program, arguments, environment,
//!    directory) to a file;
//! 2. it asks WMI to start the **mediator** — this same product binary
//!    with `--relay <spec>` — which is therefore outside every Job and
//!    tree the predecessor is in;
//! 3. the mediator starts the program from the spec as its own child —
//!    with exactly the spec's environment (the provider host's is a
//!    service's, not the user's), without a console or a window — writes
//!    who it started next to the spec, and exits. That is the relay: the
//!    successor's parent is gone at once, so no tree walk reaches it.
//!
//! The successor then makes and owns its own Job ([`super::job::OwnJob`]).
//!
//! Linux and macOS have no Jobs. What takes a process down with another
//! there is the process group — a kill of the group; a supervisor
//! (launchd) that ends the group of the job it started when that job's
//! process ends — and the session (the hang-up when its terminal goes).
//! The same three steps hold, with another step 2: the predecessor starts
//! the mediator itself, as the leader of a NEW SESSION (`setsid`: a new
//! process group, no terminal). The mediator starts the successor and
//! exits; the successor is then nobody's child (the system's first
//! process takes it over), in a group and a session that are not the
//! predecessor's.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::journal::write_atomically;
use super::process::{created_at, ProcessId};

pub const RELAY_ARG: &str = "--relay";
pub const SELF_RECORD_ARG: &str = "--self-record";
/// How long the mediator may take to start the successor (WMI start
/// included; S2 measured about a second through PowerShell).
pub const RELAY_TIMEOUT: Duration = Duration::from_secs(20);

/// What the mediator starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub program: String,
    pub args: Vec<String>,
    /// The whole environment of the successor: nothing else is passed on.
    pub env: Vec<(String, String)>,
    pub current_dir: String,
}

/// What the mediator answers, in `<spec>.result`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayResult {
    pub mediator: ProcessId,
    /// The successor, when it was started.
    pub started: Option<ProcessId>,
    /// Why not, otherwise.
    pub error: Option<String>,
}

#[derive(Debug)]
pub enum SpawnError {
    Io { step: &'static str, error: std::io::Error },
    /// WMI could not be reached or refused (service stopped, policy).
    Wmi(String),
    /// `Win32_Process.Create` answered with this return value (2: access
    /// denied, 3: insufficient privilege, 8: unknown failure, 9: path not
    /// found, 21: invalid parameter).
    WmiReturned(u32),
    /// The mediator did not answer in time.
    NoAnswer { mediator_pid: u32 },
    /// It was not waited for any longer. A successor may be there all the same.
    LeftAlone { mediator_pid: u32 },
    /// The mediator answered: the successor could not be started.
    Relay(String),
    /// This platform has no such procedure (yet).
    Unsupported,
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpawnError::Io { step, error } => write!(f, "{step}: {error}"),
            SpawnError::Wmi(why) => write!(f, "WMI could not start the mediator: {why}"),
            SpawnError::WmiReturned(code) => write!(f, "WMI refused to start the mediator (Win32_Process.Create returned {code})"),
            SpawnError::NoAnswer { mediator_pid } => write!(f, "the mediator (pid {mediator_pid}) did not answer"),
            SpawnError::LeftAlone { mediator_pid } => write!(f, "the mediator (pid {mediator_pid}) was not waited for"),
            SpawnError::Relay(why) => write!(f, "the mediator could not start the successor: {why}"),
            SpawnError::Unsupported => f.write_str("starting a successor is not supported on this platform yet"),
        }
    }
}

fn result_path(spec: &Path) -> PathBuf {
    let mut name = spec.as_os_str().to_owned();
    name.push(".result");
    PathBuf::from(name)
}

/// The predecessor's side: start `spec` through a mediator that is not
/// its descendant. `mediator` is a product binary the predecessor trusts
/// (its own); `spec_file` is where the spec is written (it and its answer
/// are removed again).
pub fn start_successor(mediator: &Path, spec: &Spec, spec_file: &Path) -> Result<RelayResult, SpawnError> {
    start_successor_unless(mediator, spec, spec_file, &|| false)
}

/// The same, and the answer is not waited for once `leave` says so.
pub fn start_successor_unless(mediator: &Path, spec: &Spec, spec_file: &Path, leave: &dyn Fn() -> bool) -> Result<RelayResult, SpawnError> {
    let io_at = |step: &'static str| move |error: std::io::Error| SpawnError::Io { step, error };
    let answer_file = result_path(spec_file);
    let _ = fs::remove_file(&answer_file);
    write_atomically(spec_file, &serde_json::to_vec_pretty(spec).expect("a spec is plain data")).map_err(io_at("writing the relay spec"))?;
    let clean = || {
        let _ = fs::remove_file(spec_file);
        let _ = fs::remove_file(&answer_file);
    };
    let mediator_pid = match create_outside(mediator, spec_file) {
        Ok(pid) => pid,
        Err(error) => {
            clean();
            return Err(error);
        }
    };
    let deadline = Instant::now() + RELAY_TIMEOUT;
    let answer = loop {
        if let Ok(text) = fs::read(&answer_file) {
            if let Ok(answer) = serde_json::from_slice::<RelayResult>(&text) {
                break answer;
            }
        }
        if Instant::now() >= deadline {
            clean();
            return Err(SpawnError::NoAnswer { mediator_pid });
        }
        if leave() {
            clean();
            return Err(SpawnError::LeftAlone { mediator_pid });
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    clean();
    match &answer.error {
        Some(why) => Err(SpawnError::Relay(why.clone())),
        None => Ok(answer),
    }
}

/// The mediator's side (`--relay <spec>`): start what the spec says, say
/// who was started, and leave. Returns the exit code.
pub fn run_relay(spec_file: &Path) -> i32 {
    let spec = fs::read(spec_file)
        .map_err(|e| format!("reading the spec: {e}"))
        .and_then(|text| serde_json::from_slice::<Spec>(&text).map_err(|e| format!("the spec is malformed: {e}")));
    let tries = spec.as_ref().is_ok_and(|spec| spec.args.iter().any(|arg| arg == super::trial::TRIAL_ARG));
    let started = spec.and_then(|spec| spawn_from(&spec));
    let (started, error) = match started {
        Ok(process) => (Some(process), None),
        Err(why) => (None, Some(why)),
    };
    if tries {
        super::build::die_at("mediator:after-start");
    }
    let failed = error.is_some();
    let answer = RelayResult { mediator: ProcessId::current(), started, error };
    let written = write_atomically(&result_path(spec_file), &serde_json::to_vec(&answer).expect("an answer is plain data"));
    if failed || written.is_err() { 1 } else { 0 }
}

fn spawn_from(spec: &Spec) -> Result<ProcessId, String> {
    let mut command = std::process::Command::new(&spec.program);
    command.args(&spec.args).env_clear().envs(spec.env.iter().map(|(k, v)| (k, v))).current_dir(&spec.current_dir);
    command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console and no window of its own; its own process group, so
        // that a Ctrl+C meant for someone else is not its.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    let child = command.spawn().map_err(|e| format!("{}: {e}", spec.program))?;
    let pid = child.id();
    // (The Child is dropped without waiting: the successor runs on.)
    Ok(ProcessId { pid, created: created_at(pid).unwrap_or(0) })
}

/// One argument of a Windows command line, quoted the way the C runtime
/// and `CommandLineToArgvW` undo it.
#[cfg_attr(not(windows), allow(dead_code))]
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        quoted.push(c);
    }
    quoted.push_str(&"\\".repeat(backslashes));
    quoted.push('"');
    quoted
}

/// Start the mediator (`<mediator> --relay <spec file>`) as a process
/// that is not created by this one: `Win32_Process.Create` over WMI,
/// window hidden. Returns its pid.
#[cfg(windows)]
pub fn create_outside(mediator: &Path, spec_file: &Path) -> Result<u32, SpawnError> {
    let command_line = [mediator.as_os_str(), RELAY_ARG.as_ref(), spec_file.as_os_str()].iter().map(|a| quote(&a.to_string_lossy())).collect::<Vec<_>>().join(" ");
    // COM is initialised per thread, and this must not depend on (or
    // change) how the caller's thread uses COM.
    std::thread::spawn(move || wmi::create(&command_line)).join().unwrap_or_else(|_| Err(SpawnError::Wmi("the WMI call panicked".into())))
}

/// Start the mediator (`<mediator> --relay <spec file>`) as the leader
/// of a new session: outside this process's group and session, without a
/// terminal. It is this process's child for the moment it lives — it
/// starts the successor and exits — and is waited for, so that it leaves
/// nothing behind. Returns its pid.
#[cfg(unix)]
pub fn create_outside(mediator: &Path, spec_file: &Path) -> Result<u32, SpawnError> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let mut command = std::process::Command::new(mediator);
    command.arg(RELAY_ARG).arg(spec_file).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: between fork and exec only `setsid` is called, which is
    // async-signal-safe; nothing is allocated.
    unsafe {
        command.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut mediator = command.spawn().map_err(|error| SpawnError::Io { step: "starting the mediator", error })?;
    let pid = mediator.id();
    std::thread::spawn(move || {
        let _ = mediator.wait();
    });
    Ok(pid)
}

#[cfg(not(any(windows, unix)))]
pub fn create_outside(_mediator: &Path, _spec_file: &Path) -> Result<u32, SpawnError> {
    Err(SpawnError::Unsupported)
}

#[cfg(windows)]
mod wmi {
    use super::SpawnError;
    use windows::core::{w, Interface, BSTR};
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE};
    use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
    use windows::Win32::System::Wmi::{IWbemClassObject, IWbemLocator, WbemLocator, WBEM_FLAG_RETURN_WBEM_COMPLETE};

    pub fn create(command_line: &str) -> Result<u32, SpawnError> {
        // SAFETY: COM calls on interfaces obtained here, on a thread that
        // initialises and uninitialises COM itself.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().map_err(|e| SpawnError::Wmi(format!("COM: {e}")))?;
            let result = call(command_line);
            CoUninitialize();
            result
        }
    }

    unsafe fn call(command_line: &str) -> Result<u32, SpawnError> {
        let wmi = |what: &'static str| move |e: windows::core::Error| SpawnError::Wmi(format!("{what}: {e}"));
        unsafe {
            let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).map_err(wmi("locator"))?;
            let services = locator
                .ConnectServer(&BSTR::from("ROOT\\CIMV2"), &BSTR::new(), &BSTR::new(), &BSTR::new(), 0, &BSTR::new(), None)
                .map_err(wmi("connecting to ROOT\\CIMV2"))?;
            CoSetProxyBlanket(&services, RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE, None, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE)
                .map_err(wmi("proxy blanket"))?;

            let class = |name: &str| -> Result<IWbemClassObject, SpawnError> {
                let mut object = None;
                services.GetObject(&BSTR::from(name), WBEM_FLAG_RETURN_WBEM_COMPLETE, None, Some(&mut object), None).map_err(wmi("class"))?;
                object.ok_or_else(|| SpawnError::Wmi(format!("no class {name}")))
            };
            // Win32_ProcessStartup { ShowWindow = SW_HIDE }.
            let startup = class("Win32_ProcessStartup")?.SpawnInstance(0).map_err(wmi("startup instance"))?;
            startup.Put(w!("ShowWindow"), 0, &VARIANT::from(0i32), 0).map_err(wmi("ShowWindow"))?;

            let mut signature = None;
            class("Win32_Process")?.GetMethod(w!("Create"), 0, &mut signature, std::ptr::null_mut()).map_err(wmi("method Create"))?;
            let input = signature.ok_or_else(|| SpawnError::Wmi("Create has no parameters".into()))?.SpawnInstance(0).map_err(wmi("parameters"))?;
            input.Put(w!("CommandLine"), 0, &VARIANT::from(BSTR::from(command_line)), 0).map_err(wmi("CommandLine"))?;
            let startup: windows::core::IUnknown = startup.cast().map_err(wmi("startup"))?;
            input.Put(w!("ProcessStartupInformation"), 0, &VARIANT::from(startup), 0).map_err(wmi("ProcessStartupInformation"))?;

            let mut output = None;
            services
                .ExecMethod(&BSTR::from("Win32_Process"), &BSTR::from("Create"), WBEM_FLAG_RETURN_WBEM_COMPLETE, None, &input, Some(&mut output), None)
                .map_err(wmi("Win32_Process.Create"))?;
            let output = output.ok_or_else(|| SpawnError::Wmi("Create returned nothing".into()))?;
            let number = |name| -> Result<u32, SpawnError> {
                let mut value = VARIANT::default();
                output.Get(name, 0, &mut value, None, None).map_err(wmi("result"))?;
                // (WMI hands uint32 over as a signed 32-bit variant.)
                i32::try_from(&value).map(|n| n as u32).or_else(|_| u32::try_from(&value)).map_err(wmi("result type"))
            };
            match number(w!("ReturnValue"))? {
                0 => number(w!("ProcessId")),
                code => Err(SpawnError::WmiReturned(code)),
            }
        }
    }
}

// ------------------------------------------------------------ rule B's record

/// What a process finds about itself right after it starts (BT-001 rule
/// B): who it is, who started it, the Job it is in, whether it has a
/// console or a window, and its environment's names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelfRecord {
    pub process: ProcessId,
    pub parent_pid: Option<u32>,
    /// Whether the parent process is (still) running.
    pub parent_running: Option<bool>,
    pub job: super::verdict::JobReport,
    /// Windows: a console. Elsewhere: a controlling terminal.
    pub has_console: bool,
    pub console_window_visible: bool,
    /// Linux, macOS: the session and the process group this process is
    /// in (each named by its leader's pid).
    #[serde(default)]
    pub session: Option<u32>,
    #[serde(default)]
    pub process_group: Option<u32>,
    pub args: Vec<String>,
    pub current_dir: String,
    pub env: Vec<(String, String)>,
}

impl SelfRecord {
    pub fn take() -> SelfRecord {
        let (parent_pid, parent_running) = match parent() {
            Some(pid) => (Some(pid), Some(created_at(pid).is_some())),
            None => (None, None),
        };
        let (has_console, console_window_visible) = console();
        let mut env: Vec<(String, String)> = std::env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())).collect();
        env.sort();
        SelfRecord {
            process: ProcessId::current(),
            parent_pid,
            parent_running,
            job: super::job::ambient(),
            has_console,
            console_window_visible,
            session: group_and_session().0,
            process_group: group_and_session().1,
            args: std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect(),
            current_dir: std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default(),
            env,
        }
    }
}

#[cfg(windows)]
fn console() -> (bool, bool) {
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    #[link(name = "user32")]
    extern "system" {
        fn IsWindowVisible(window: *mut core::ffi::c_void) -> i32;
    }
    // SAFETY: plain queries; a null window is handled.
    unsafe {
        let window = GetConsoleWindow();
        (!window.is_null(), !window.is_null() && IsWindowVisible(window) != 0)
    }
}

/// A controlling terminal can be opened by its own name; a process
/// without one cannot. (Nothing here has a window.)
#[cfg(unix)]
fn console() -> (bool, bool) {
    (std::fs::File::open("/dev/tty").is_ok(), false)
}

#[cfg(not(any(windows, unix)))]
fn console() -> (bool, bool) {
    (false, false)
}

/// The session and the process group of this process.
fn group_and_session() -> (Option<u32>, Option<u32>) {
    #[cfg(unix)]
    {
        // SAFETY: plain queries about this process.
        let (session, group) = unsafe { (libc::getsid(0), libc::getpgrp()) };
        (u32::try_from(session).ok(), u32::try_from(group).ok())
    }
    #[cfg(not(unix))]
    (None, None)
}

#[cfg(windows)]
fn parent() -> Option<u32> {
    // NtQueryInformationProcess(ProcessBasicInformation): the sixth
    // pointer-sized field is the parent's pid.
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(process: *mut core::ffi::c_void, class: u32, info: *mut core::ffi::c_void, len: u32, returned: *mut u32) -> i32;
    }
    let mut info = [0usize; 6];
    // SAFETY: the buffer is the documented size of
    // PROCESS_BASIC_INFORMATION; the pseudo-handle is always valid.
    let status = unsafe {
        NtQueryInformationProcess(windows_sys::Win32::System::Threading::GetCurrentProcess(), 0, info.as_mut_ptr().cast(), std::mem::size_of_val(&info) as u32, std::ptr::null_mut())
    };
    (status == 0).then_some(info[5] as u32)
}

#[cfg(unix)]
fn parent() -> Option<u32> {
    // SAFETY: a plain query about this process.
    u32::try_from(unsafe { libc::getppid() }).ok()
}

#[cfg(not(any(windows, unix)))]
fn parent() -> Option<u32> {
    None
}

/// The two start-up modes that are not the product: `--relay <spec>` (the
/// mediator) and `--self-record <file>` (write [`SelfRecord`] and stay
/// until the file `<file>.go` appears — a stand-in successor for checks).
/// Returns only if the arguments name neither.
pub fn answer_internal_modes() {
    let mut args = std::env::args_os().skip(1);
    let Some(first) = args.next() else { return };
    if first == RELAY_ARG {
        let code = match (args.next(), args.next()) {
            (Some(spec), None) => run_relay(Path::new(&spec)),
            _ => 2,
        };
        std::process::exit(code);
    }
    if first == SELF_RECORD_ARG {
        let Some(file) = args.next() else { std::process::exit(2) };
        let file = PathBuf::from(file);
        let record = SelfRecord::take();
        if write_atomically(&file, &serde_json::to_vec_pretty(&record).expect("a record is plain data")).is_err() {
            std::process::exit(1);
        }
        let mut go = file.into_os_string();
        go.push(".go");
        let deadline = Instant::now() + Duration::from_secs(120);
        while !Path::new(&go).exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::process::exit(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_the_way_windows_unquotes_them() {
        let cases = [
            ("plain", "plain"),
            ("", "\"\""),
            ("two words", "\"two words\""),
            (r"C:\dir with space\app.exe", r#""C:\dir with space\app.exe""#),
            (r"C:\dir with space\", r#""C:\dir with space\\""#),
            (r#"say "hi""#, r#""say \"hi\"""#),
            (r#"back\"slash"#, r#""back\\\"slash""#),
            (r"C:\plain\trailing\", r"C:\plain\trailing\"),
            ("日本語 パス", "\"日本語 パス\""),
        ];
        for (arg, quoted) in cases {
            assert_eq!(quote(arg), quoted, "{arg}");
        }
    }

    #[test]
    fn a_relay_that_cannot_start_the_program_says_so() {
        let dir = std::env::temp_dir().join(format!("bt-relay-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let spec_file = dir.join("spec.json");
        let spec = Spec { program: dir.join("no-such-program").to_string_lossy().into_owned(), args: vec![], env: vec![], current_dir: dir.to_string_lossy().into_owned() };
        fs::write(&spec_file, serde_json::to_vec(&spec).unwrap()).unwrap();
        assert_eq!(run_relay(&spec_file), 1);
        let answer: RelayResult = serde_json::from_slice(&fs::read(result_path(&spec_file)).unwrap()).unwrap();
        assert_eq!((answer.mediator, answer.started), (ProcessId::current(), None));
        assert!(answer.error.unwrap().contains("no-such-program"));

        // A spec that is not one.
        for text in ["", "{}", "not json", r#"{"program":"x","args":[],"env":[],"current_dir":".","more":1}"#] {
            fs::write(&spec_file, text).unwrap();
            assert_eq!(run_relay(&spec_file), 1);
            let answer: RelayResult = serde_json::from_slice(&fs::read(result_path(&spec_file)).unwrap()).unwrap();
            assert!(answer.error.unwrap().contains("malformed"), "{text}");
        }
        // No spec at all.
        fs::remove_file(&spec_file).unwrap();
        assert_eq!(run_relay(&spec_file), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
