//! A stand-in for the product, for the launcher's end-to-end tests. It is a
//! real program the launcher really starts; what it does is chosen by the
//! environment, which the launcher passes through:
//!
//! * `STUB_REPORT=<file>` — append what this process was given: pid, exe,
//!   every argument, the launcher's variables, whether Ctrl+C is ignored
//! * `STUB_STDOUT` / `STUB_STDERR` — text to print
//! * `STUB_ECHO_STDIN=1` — copy stdin to stdout
//! * `STUB_SLEEP_MS` — sleep, then append a `woke` line to the report
//! * `STUB_ABORT=1` — end abnormally
//! * `STUB_EXIT=<code>` — exit with that code
//! * `STUB_ON_CTRL_C_EXIT=<code>` (Windows) — on Ctrl+C, exit with that code
//!
//! Two helper roles for the Ctrl+C test (Windows), chosen by the first
//! argument so that they are not passed on through the launcher:
//!
//! * `--stub-run-ignoring-ctrl-c <program>` — ignore Ctrl+C, run the
//!   program as a child (which inherits that), exit with its code
//! * `--stub-send-ctrl-c <pid>` — join that process's console and press
//!   Ctrl+C there

use std::io::{Read, Write};

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Whether this process was born ignoring Ctrl+C.
#[cfg(all(windows, target_pointer_width = "64"))]
fn ctrl_c_ignored() -> String {
    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetCurrentPeb() -> *const u8;
    }
    // PEB.ProcessParameters is at 0x20; RTL_USER_PROCESS_PARAMETERS.ConsoleFlags
    // at 0x18; bit 0 is "ignore Ctrl+C" (set by SetConsoleCtrlHandler(NULL, TRUE)
    // and by CREATE_NEW_PROCESS_GROUP, and inherited).
    let flags = unsafe {
        let parameters = *(RtlGetCurrentPeb().add(0x20) as *const *const u8);
        *(parameters.add(0x18) as *const u32)
    };
    (flags & 1).to_string()
}

#[cfg(unix)]
fn ctrl_c_ignored() -> String {
    extern "C" {
        fn signal(signal: std::ffi::c_int, handler: usize) -> usize;
    }
    // Setting the default returns what was there: 1 is SIG_IGN.
    let before = unsafe { signal(2, 0) };
    ((before == 1) as u8).to_string()
}

#[cfg(not(any(unix, all(windows, target_pointer_width = "64"))))]
fn ctrl_c_ignored() -> String {
    "unknown".into()
}

#[cfg(windows)]
mod console {
    use std::sync::atomic::{AtomicU32, Ordering};

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
        fn FreeConsole() -> i32;
        fn AttachConsole(pid: u32) -> i32;
        fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
        fn ExitProcess(code: u32) -> !;
    }

    static EXIT_WITH: AtomicU32 = AtomicU32::new(0);

    unsafe extern "system" fn exit_on_ctrl_c(event: u32) -> i32 {
        if event == 0 {
            ExitProcess(EXIT_WITH.load(Ordering::SeqCst));
        }
        0
    }

    pub fn exit_on_ctrl_c_with(code: u32) {
        EXIT_WITH.store(code, Ordering::SeqCst);
        assert!(unsafe { SetConsoleCtrlHandler(Some(exit_on_ctrl_c), 1) } != 0);
    }

    pub fn ignore_ctrl_c() {
        assert!(unsafe { SetConsoleCtrlHandler(None, 1) } != 0);
    }

    /// Press Ctrl+C in the console `pid` is attached to.
    pub fn send_ctrl_c_to_console_of(pid: u32) {
        unsafe {
            FreeConsole();
            assert!(AttachConsole(pid) != 0, "AttachConsole: {}", std::io::Error::last_os_error());
            ignore_ctrl_c();
            assert!(GenerateConsoleCtrlEvent(0, 0) != 0, "GenerateConsoleCtrlEvent: {}", std::io::Error::last_os_error());
        }
    }
}

#[cfg(windows)]
fn helper_role() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--stub-run-ignoring-ctrl-c") => {
            console::ignore_ctrl_c();
            let status = std::process::Command::new(&args[2]).status().expect("run the program");
            std::process::exit(status.code().unwrap_or(1));
        }
        Some("--stub-send-ctrl-c") => {
            console::send_ctrl_c_to_console_of(args[2].parse().unwrap());
            std::process::exit(0);
        }
        _ => {}
    }
}

fn append(report: &Option<String>, text: &str) {
    if let Some(path) = report {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).expect("open the report");
        file.write_all(text.as_bytes()).expect("write the report");
    }
}

fn main() {
    #[cfg(windows)]
    {
        helper_role();
        if let Some(code) = var("STUB_ON_CTRL_C_EXIT") {
            console::exit_on_ctrl_c_with(code.parse().unwrap());
        }
    }
    let report = var("STUB_REPORT");
    let pid = std::process::id();
    let mut text = format!("launch pid={pid}\nexe={}\n", std::env::current_exe().unwrap().display());
    for arg in std::env::args_os().skip(1) {
        text.push_str(&format!("arg={:?}\n", arg.to_string_lossy()));
    }
    for name in ["BT_LAUNCHER_VERSION", "BT_LAUNCHER_ENTRY", "BT_LAUNCH_ID", "BT_LAUNCH_SLOT", "BT_LAUNCH_REASON"] {
        text.push_str(&format!("{name}={}\n", var(name).unwrap_or_else(|| "(unset)".into())));
    }
    text.push_str(&format!("ctrl_c_ignored={}\nend\n", ctrl_c_ignored()));
    append(&report, &text);

    if let Some(out) = var("STUB_STDOUT") {
        print!("{out}");
        std::io::stdout().flush().unwrap();
    }
    if let Some(err) = var("STUB_STDERR") {
        eprint!("{err}");
    }
    if var("STUB_ECHO_STDIN").is_some() {
        let mut input = Vec::new();
        std::io::stdin().read_to_end(&mut input).unwrap();
        std::io::stdout().write_all(&input).unwrap();
        std::io::stdout().flush().unwrap();
    }
    if let Some(ms) = var("STUB_SLEEP_MS") {
        std::thread::sleep(std::time::Duration::from_millis(ms.parse().unwrap()));
        append(&report, &format!("woke pid={pid}\n"));
    }
    if var("STUB_ABORT").is_some() {
        std::process::abort();
    }
    if let Some(code) = var("STUB_EXIT") {
        std::process::exit(code.parse::<u32>().unwrap() as i32);
    }
}
