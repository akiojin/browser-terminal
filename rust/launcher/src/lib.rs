//! The fixed launcher (BT-001): `bt` and, on Windows, `btw`.
//!
//! It does four things and nothing else:
//!
//! 1. read the selection record;
//! 2. start the confirmed version;
//! 3. if — and only if — the operating system refuses to create that
//!    process, start the previous generation, telling it why;
//! 4. pass the arguments and the exit code through, untouched.
//!
//! Once a version has started, the launcher never starts another one: a
//! crash or a non-zero exit is the product's result, not a reason to run
//! the same arguments again with a different version.
//!
//! It interprets no arguments, opens no network connection, and writes no
//! file any program decides by — only `launcher.log` next to itself, an
//! append-only trace (time, launcher version, entry, pid, launch id, slot,
//! reason; never the arguments).
//!
//! How it gets out of the way differs by system. Unix: `bt` becomes the
//! product (exec). Windows: `bt.exe` waits and relays stdio and the exit
//! code; `btw.exe` (GUI subsystem, no console) starts the product and
//! leaves.

use bt_install::layout::{self, env as names, exit};
use bt_install::selection::{self, Slot};
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// The launcher's version, as the product and the log see it.
pub const VERSION: &str = match option_env!("BT_LAUNCHER_BUILD_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

struct Launch {
    dir: PathBuf,
    entry: &'static str,
    id: String,
    gui: bool,
}

/// The whole launcher. `gui`: the Windows GUI entry (start and leave).
pub fn run(gui: bool) -> ! {
    stop_ignoring_ctrl_c(gui);
    let entry = if gui { "btw" } else { "bt" };
    let Some(dir) = own_directory() else {
        eprintln!("{entry}: cannot tell where this launcher is installed");
        std::process::exit(exit::NO_SELECTION);
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let id = format!("{:x}-{:x}", now.as_millis(), std::process::id());
    let launch = Launch { dir, entry, id, gui };

    let record = match selection::read(&launch.dir) {
        Ok(record) => record,
        Err(e) => launch.give_up(
            exit::NO_SELECTION,
            &format!("phase=no-selection error={e}"),
            &format!("cannot use the selection record in {} ({e}); nothing was started", launch.dir.display()),
        ),
    };

    let mut reason = layout::REASON_CONFIRMED.to_string();
    let mut refusals = Vec::new();
    for slot in [Some(record.confirmed()), record.previous()].into_iter().flatten() {
        launch.log(&format!("phase=before slot={slot} reason={reason}"));
        // Returns only if the operating system refused to create the process.
        let refused = launch.start(slot, &reason);
        let code = refused.raw_os_error().unwrap_or(-1);
        launch.log(&format!("phase=refused slot={slot} os_error={code}"));
        refusals.push(format!("slot {slot}: {refused}"));
        reason = format!("{}confirmed-refused:os_error={code}", layout::REASON_PREVIOUS_PREFIX);
    }
    let previous = if record.previous().is_none() { "; there is no previous version" } else { "" };
    launch.give_up(
        exit::NOTHING_STARTED,
        "phase=nothing-started",
        &format!("the system refused to start browser-terminal ({}){previous}", refusals.join("; ")),
    )
}

impl Launch {
    /// One line in `launcher.log`. A log that cannot be written stops nothing.
    fn log(&self, what: &str) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let (time, pid) = (utc(now.as_secs(), now.subsec_millis()), std::process::id());
        let line = format!("{time} launcher={VERSION} entry={} pid={pid} id={} {what}\n", self.entry, self.id);
        let path = self.dir.join(layout::LAUNCHER_LOG);
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = file.write_all(line.as_bytes());
        }
    }

    fn give_up(&self, code: i32, trace: &str, message: &str) -> ! {
        self.log(trace);
        if !self.gui {
            eprintln!("{}: {message}", self.entry);
        }
        std::process::exit(code)
    }

    fn environment(&self, slot: Slot, reason: &str) -> [(&'static str, String); 5] {
        [
            (names::LAUNCHER_VERSION, VERSION.to_string()),
            (names::LAUNCHER_ENTRY, self.entry.to_string()),
            (names::LAUNCH_ID, self.id.clone()),
            (names::LAUNCH_SLOT, slot.name().to_string()),
            (names::LAUNCH_REASON, reason.to_string()),
        ]
    }

    /// Become the product in `slot`. Returns only if `execv` came back —
    /// the system refused. `execv` itself, not `execvp`: no search path,
    /// and no fallback that feeds a damaged binary to the shell.
    #[cfg(unix)]
    fn start(&self, slot: Slot, reason: &str) -> io::Error {
        use std::ffi::{c_char, c_int, CString};
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        extern "C" {
            fn execv(path: *const c_char, argv: *const *const c_char) -> c_int;
        }
        for (name, value) in self.environment(slot, reason) {
            std::env::set_var(name, value);
        }
        let product = layout::product_path(&self.dir, slot);
        let Ok(path) = CString::new(product.as_os_str().as_bytes()) else {
            return io::Error::from(io::ErrorKind::InvalidInput);
        };
        // An argument handed over by the system holds no NUL.
        let args: Vec<CString> = std::env::args_os().skip(1).filter_map(|a| CString::new(a.into_vec()).ok()).collect();
        let mut argv: Vec<*const c_char> = std::iter::once(&path).chain(&args).map(|a| a.as_ptr()).collect();
        argv.push(std::ptr::null());
        // SAFETY: `path` and every element of `argv` are NUL-terminated
        // strings that live across the call; `argv` ends with a null.
        unsafe { execv(path.as_ptr(), argv.as_ptr()) };
        io::Error::last_os_error()
    }

    /// Start the product in `slot`. Returns only if the process could not
    /// be created. `bt.exe` waits and exits with the product's code;
    /// `btw.exe` leaves as soon as the product exists.
    #[cfg(windows)]
    fn start(&self, slot: Slot, reason: &str) -> io::Error {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = Command::new(layout::product_path(&self.dir, slot));
        command.args(std::env::args_os().skip(1)).envs(self.environment(slot, reason));
        if self.gui {
            command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW);
            keep_own_stdio_out_of_the_product();
        }
        let mut product = match command.spawn() {
            Ok(product) => product,
            Err(refused) => return refused,
        };
        self.log(&format!("phase=started slot={slot} product_pid={}", product.id()));
        if self.gui {
            std::process::exit(0);
        }
        match product.wait() {
            Ok(status) => {
                let code = status.code().unwrap_or(1);
                self.log(&format!("phase=exited slot={slot} code={code}"));
                std::process::exit(code)
            }
            // The product runs but cannot be waited for. It is not started
            // again; there is no exit code to pass on.
            Err(e) => self.give_up(exit::NO_SELECTION, &format!("phase=wait-failed slot={slot}"), &format!("lost the product: {e}")),
        }
    }
}

/// The directory this launcher is in — the install directory. On Unix the
/// entry on the PATH may be a link to it, so links are resolved. If that
/// fails the path is used as it is: on Linux it is resolved already, and
/// for a `bt` whose own file a launcher replacement has just removed it
/// can no longer be looked up — its directory is still the install.
fn own_directory() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    #[cfg(unix)]
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    Some(exe.parent()?.to_path_buf())
}

/// A parent that ignores Ctrl+C passes that on to its children, and so
/// would this launcher: neither it nor the product would react to Ctrl+C
/// (Issue #74). Clear what was inherited before anything is started.
///
/// `bt.exe` then takes Ctrl+C and Ctrl+Break itself — a handler, which is
/// not inherited — so that it outlives the product's own handling of the
/// key and can still pass on its exit code.
#[cfg(windows)]
fn stop_ignoring_ctrl_c(gui: bool) {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }
    unsafe extern "system" fn leave_it_to_the_product(event: u32) -> i32 {
        (event <= 1) as i32 // CTRL_C_EVENT, CTRL_BREAK_EVENT: handled, do not end this process
    }
    // SAFETY: plain calls; the handler is a static function.
    unsafe {
        SetConsoleCtrlHandler(None, 0);
        if !gui {
            SetConsoleCtrlHandler(Some(leave_it_to_the_product), 1);
        }
    }
}

/// `btw.exe` leaves, the product stays. Whatever `btw.exe` was given as its
/// own stdio (a pipe someone reads to its end, say) must not stay open in
/// the product: a child inherits every inheritable handle, used or not.
#[cfg(windows)]
fn keep_own_stdio_out_of_the_product() {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    }
    for which in [-10i32, -11, -12] {
        // SAFETY: plain calls; an absent or invalid handle is refused, harmlessly.
        unsafe { SetHandleInformation(GetStdHandle(which as u32), 1 /* HANDLE_FLAG_INHERIT */, 0) };
    }
}

/// See the Windows version. Here the ignored SIGINT would survive the exec.
#[cfg(unix)]
fn stop_ignoring_ctrl_c(_gui: bool) {
    extern "C" {
        fn signal(signal: std::ffi::c_int, handler: usize) -> usize;
    }
    // SAFETY: SIGINT (2) back to SIG_DFL (0); no handler function involved.
    unsafe { signal(2, 0) };
}

/// Seconds since the epoch as `2026-12-05T01:02:03.004Z` (days to a civil
/// date after Howard Hinnant; std has no calendar).
fn utc(seconds: u64, millis: u32) -> String {
    let (days, second_of_day) = ((seconds / 86_400) as i64, seconds % 86_400);
    let shifted = days + 719_468;
    let (era, day_of_era) = (shifted.div_euclid(146_097), shifted.rem_euclid(146_097));
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let (h, m, s) = (second_of_day / 3600, second_of_day % 3600 / 60, second_of_day % 60);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
    use super::utc;

    #[test]
    fn log_times_are_utc_calendar_dates() {
        assert_eq!(utc(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc(951_782_399, 999), "2000-02-28T23:59:59.999Z");
        assert_eq!(utc(951_782_400, 0), "2000-02-29T00:00:00.000Z");
        assert_eq!(utc(1_709_251_199, 7), "2024-02-29T23:59:59.007Z");
        assert_eq!(utc(1_796_432_523, 40), "2026-12-05T01:02:03.040Z");
        assert_eq!(utc(4_102_444_800, 0), "2100-01-01T00:00:00.000Z");
    }
}
