//! S0 spike: both-sides launch records (DESIGN.md §4.2 rule B, §10.1 S0).
//!
//! Modes:
//!   s0 spawn <logdir>          spawner: intent -> spawn self as child -> result
//!   s0 spawn-missing <logdir>  spawner: intent -> spawn a missing target -> result(error)
//!   s0 child <logdir> <exec>   child: write self record, exit 0
//!
//! Records are append-only `key=value` lines in <logdir>/launch-record.log.
//! Std-only: the frozen launcher lives under the same constraint.

use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::process::{Child, Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Process start time from /proc/<pid>/stat field 22 (clock ticks since boot).
/// Combined with the PID it identifies one process instance; PIDs get reused,
/// (PID, start time) pairs effectively do not.
#[cfg(not(windows))]
fn start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Field 3.. follow the parenthesised comm, which may contain spaces.
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // fields[0] is field 3 (state); starttime is field 22 -> index 19.
    fields.get(19)?.parse().ok()
}

/// Parent PID from /proc/self/stat field 4, same parsing as start_time.
#[cfg(not(windows))]
fn parent_pid() -> Option<u32> {
    let s = std::fs::read_to_string("/proc/self/stat").ok()?;
    s.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// Extra ` key=value` fields for the child's self record (none off Windows).
#[cfg(not(windows))]
fn platform_fields() -> String {
    String::new()
}

#[cfg(windows)]
use win::{parent_pid, platform_fields, start_time};

/// Windows identity fields via direct kernel32 FFI (std-only constraint).
#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};

    type Handle = *mut c_void;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const TH32CS_SNAPPROCESS: u32 = 0x2;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct ProcessEntry32W {
        size: u32,
        usage: u32,
        pid: u32,
        default_heap_id: usize,
        module_id: u32,
        threads: u32,
        parent_pid: u32,
        pri_class_base: i32,
        flags: u32,
        exe_file: [u16; 260],
    }

    /// JOBOBJECT_EXTENDED_LIMIT_INFORMATION; only `limit_flags` is read.
    #[repr(C)]
    struct JobExtendedLimitInfo {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        min_working_set: usize,
        max_working_set: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
        io_counters: [u64; 6],
        memory: [usize; 4],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn CloseHandle(h: Handle) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn GetProcessTimes(
            h: Handle,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
        fn Process32FirstW(snap: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snap: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn IsProcessInJob(process: Handle, job: Handle, result: *mut i32) -> i32;
        fn QueryInformationJobObject(
            job: Handle,
            class: i32,
            info: *mut c_void,
            len: u32,
            ret_len: *mut u32,
        ) -> i32;
        fn GetConsoleWindow() -> Handle;
    }

    /// Process creation time as the raw FILETIME (100 ns ticks since 1601).
    /// With the PID it identifies one process instance, like Linux starttime.
    pub fn start_time(pid: u32) -> Option<u64> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut t: [FileTime; 4] = zeroed();
            let p = t.as_mut_ptr();
            let ok = GetProcessTimes(h, p, p.add(1), p.add(2), p.add(3));
            CloseHandle(h);
            (ok != 0).then(|| ((t[0].high as u64) << 32) | t[0].low as u64)
        }
    }

    /// Parent PID from a Toolhelp32 process snapshot.
    pub fn parent_pid() -> Option<u32> {
        let me = std::process::id();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap as isize == -1 {
                return None;
            }
            let mut e: ProcessEntry32W = zeroed();
            e.size = size_of::<ProcessEntry32W>() as u32;
            let mut found = None;
            let mut more = Process32FirstW(snap, &mut e);
            while more != 0 {
                if e.pid == me {
                    found = Some(e.parent_pid);
                    break;
                }
                more = Process32NextW(snap, &mut e);
            }
            CloseHandle(snap);
            found
        }
    }

    /// ` in_job=.. [job_limit_flags=0x..] console=..` for the current process.
    /// A failed call omits its key rather than emitting a placeholder.
    pub fn platform_fields() -> String {
        let mut out = String::new();
        unsafe {
            let mut in_job = 0i32;
            if IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) != 0 {
                out.push_str(&format!(" in_job={}", in_job != 0));
            }
            if in_job != 0 {
                // A null job handle means "the job of the calling process".
                let mut info: JobExtendedLimitInfo = zeroed();
                let ok = QueryInformationJobObject(
                    std::ptr::null_mut(),
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    &mut info as *mut _ as *mut c_void,
                    size_of::<JobExtendedLimitInfo>() as u32,
                    std::ptr::null_mut(),
                );
                if ok != 0 {
                    out.push_str(&format!(" job_limit_flags={:#x}", info.limit_flags));
                }
            }
            out.push_str(&format!(" console={}", !GetConsoleWindow().is_null()));
        }
        out
    }
}

fn append_line(logdir: &str, line: &str) {
    let path = format!("{logdir}/launch-record.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

fn exec_id() -> String {
    format!("{}-{}", std::process::id(), now_ms())
}

fn spawn_child(logdir: &str, target: &str, exec: &str) -> std::io::Result<Child> {
    Command::new(target)
        .args(["child", logdir, exec])
        .spawn()
}

fn run_spawner(logdir: &str, missing: bool) -> ExitCode {
    std::fs::create_dir_all(logdir).ok();
    let exec = exec_id();
    let target = if missing {
        "/nonexistent/bt-spike-target".to_string()
    } else {
        env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    append_line(
        logdir,
        &format!(
            "side=spawner phase=intent exec={exec} t={} target={target}",
            now_ms()
        ),
    );
    match spawn_child(logdir, &target, &exec) {
        Ok(mut child) => {
            let pid = child.id();
            let st = start_time(pid).map(|v| v.to_string()).unwrap_or_else(|| "?".into());
            append_line(
                logdir,
                &format!(
                    "side=spawner phase=result exec={exec} t={} pid={pid} starttime={st} status=spawned",
                    now_ms()
                ),
            );
            let _ = child.wait();
            println!("spawned pid={pid} starttime={st} exec={exec}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            append_line(
                logdir,
                &format!(
                    "side=spawner phase=result exec={exec} t={} status=error error={}",
                    now_ms(),
                    e.raw_os_error().map(|c| c.to_string()).unwrap_or_else(|| e.kind().to_string())
                ),
            );
            println!("spawn failed (recorded): {e}");
            ExitCode::SUCCESS // the spike's subject is the record, not the launch
        }
    }
}

fn run_child(logdir: &str, exec: &str) -> ExitCode {
    let pid = std::process::id();
    let ppid = parent_pid().unwrap_or(0);
    let st = start_time(pid).map(|v| v.to_string()).unwrap_or_else(|| "?".into());
    let exe = env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    append_line(
        logdir,
        &format!(
            "side=child phase=self exec={exec} t={} pid={pid} ppid={ppid} starttime={st}{} exe={exe}",
            now_ms(),
            platform_fields()
        ),
    );
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("spawn") if args.len() == 3 => run_spawner(&args[2], false),
        Some("spawn-missing") if args.len() == 3 => run_spawner(&args[2], true),
        Some("child") if args.len() == 4 => run_child(&args[2], &args[3]),
        _ => {
            eprintln!("usage: s0 spawn <logdir> | s0 spawn-missing <logdir> | s0 child <logdir> <exec>");
            ExitCode::FAILURE
        }
    }
}
