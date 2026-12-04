// S1 spike: console-subsystem entry.
//   bt-console.exe -- <cmd> [args...]   relay stdio to a child, exit with its code
//   bt-console.exe --stub [args...]     stub product: log args, heartbeat every 10 s
//   (copied as stub-target.exe)         log args to stub-args.log and exit 0
// Spike-only env switches:
//   BT_SPIKE_LOG=1              relay mode appends received args / child exit to entry.log
//   BT_SPIKE_NO_CTRL_HANDLER=1  relay mode does not install the Ctrl-C handler

use std::ffi::{c_void, OsString};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::{exit, Command};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[link(name = "kernel32")]
extern "system" {
    fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    fn GetConsoleWindow() -> *mut c_void;
}
#[link(name = "user32")]
extern "system" {
    fn IsWindowVisible(hwnd: *mut c_void) -> i32;
}

// Swallow Ctrl-C / Ctrl-Break in the relay so it survives to report the
// child's exit code; the child receives the same console event directly.
unsafe extern "system" fn ctrl_handler(ctrl_type: u32) -> i32 {
    (ctrl_type == 0 || ctrl_type == 1) as i32
}

fn exe_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    exe.parent().expect("exe dir").to_path_buf()
}

// UTC timestamp without external crates (days-to-civil, Howard Hinnant).
fn timestamp() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z epoch={secs}", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn append(file: &str, line: &str) {
    let path = exe_dir().join(file);
    match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut f) => {
            let _ = writeln!(f, "{line}");
        }
        Err(e) => eprintln!("bt-console: cannot append to {}: {e}", path.display()),
    }
}

// Arguments as text plus the raw UTF-16 code units (byte-level evidence).
fn describe(args: &[OsString]) -> String {
    let text: Vec<String> = args.iter().map(|a| format!("{:?}", a.to_string_lossy())).collect();
    let units: Vec<String> = args
        .iter()
        .map(|a| a.encode_wide().map(|u| format!("{u:04X}")).collect::<Vec<_>>().join(" "))
        .collect();
    format!("argc={} args=[{}] utf16=[{}]", args.len(), text.join(", "), units.join(" | "))
}

fn log_stub_start(mode: &str, args: &[OsString]) {
    let hwnd = unsafe { GetConsoleWindow() };
    let visible = if hwnd.is_null() { 0 } else { unsafe { IsWindowVisible(hwnd) } };
    append(
        "stub-args.log",
        &format!(
            "{} pid={} mode={mode} {} console_hwnd={:#x} console_visible={visible}",
            timestamp(),
            std::process::id(),
            describe(args),
            hwnd as usize
        ),
    );
}

fn run_stub(args: &[OsString]) -> ! {
    log_stub_start("stub", args);
    loop {
        append("stub-heartbeat.log", &format!("{} pid={}", timestamp(), std::process::id()));
        std::thread::sleep(Duration::from_secs(10));
    }
}

fn run_relay(child: &[OsString], all: &[OsString]) -> ! {
    let log = std::env::var_os("BT_SPIKE_LOG").is_some();
    let pid = std::process::id();
    if log {
        append("entry.log", &format!("{} pid={pid} relay-start {}", timestamp(), describe(all)));
    }
    if std::env::var_os("BT_SPIKE_NO_CTRL_HANDLER").is_none() {
        unsafe { SetConsoleCtrlHandler(Some(ctrl_handler), 1) };
    }
    // stdin/stdout/stderr are inherited by default: that is the relay.
    let status = match Command::new(&child[0]).args(&child[1..]).status() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("bt-console: cannot start {:?}: {e}", child[0]);
            exit(127);
        }
    };
    let code = status.code().unwrap_or(1);
    if log {
        append("entry.log", &format!("{} pid={pid} child-exit code={code} ({:#010X})", timestamp(), code as u32));
    }
    exit(code);
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let stem = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    if stem == "stub-target" {
        log_stub_start("stub-target", &args);
        exit(0);
    }
    if args.first().map(|a| a == "--stub").unwrap_or(false) {
        run_stub(&args);
    }
    match args.iter().position(|a| a == "--") {
        Some(i) if i + 1 < args.len() => run_relay(&args[i + 1..], &args),
        _ => {
            eprintln!("usage: bt-console -- <command> [args...] | bt-console --stub");
            exit(2);
        }
    }
}
