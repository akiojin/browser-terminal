//! S2 spike shared helpers: append-only `key=value` logs next to the exe,
//! Win32 identity fields (same kernel32 FFI as spike S0) and a sibling-exe
//! spawn. Std-only, Windows-only.

use std::ffi::c_void;
use std::io::Write;
use std::mem::{size_of, zeroed};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

type Handle = *mut c_void;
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
}

pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Append one line to `file` in the directory of the running exe. The line
/// goes out in a single write so concurrent appenders do not interleave.
pub fn append(file: &str, line: &str) {
    let Ok(exe) = std::env::current_exe() else { return };
    let path = exe.with_file_name(file);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

/// Parent PID from a Toolhelp32 process snapshot (0 when not found).
fn parent_pid() -> u32 {
    let me = std::process::id();
    let mut found = 0;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap as isize == -1 {
            return 0;
        }
        let mut e: ProcessEntry32W = zeroed();
        e.size = size_of::<ProcessEntry32W>() as u32;
        let mut more = Process32FirstW(snap, &mut e);
        while more != 0 {
            if e.pid == me {
                found = e.parent_pid;
                break;
            }
            more = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    found
}

/// `pid=.. ppid=.. creation=<FILETIME> in_job=.. job_limit_flags=0x..` for the
/// current process. `job_limit_flags` is `-` outside a job, `?` on failure.
pub fn identity() -> String {
    let pid = std::process::id();
    let ppid = parent_pid();
    unsafe {
        let mut t: [FileTime; 4] = zeroed();
        let p = t.as_mut_ptr();
        let creation = if GetProcessTimes(GetCurrentProcess(), p, p.add(1), p.add(2), p.add(3)) != 0 {
            (((t[0].high as u64) << 32) | t[0].low as u64).to_string()
        } else {
            "?".to_string()
        };
        let mut in_job = 0i32;
        let job_ok = IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) != 0;
        let mut flags = if job_ok { "-".to_string() } else { "?".to_string() };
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
            flags = if ok != 0 { format!("{:#x}", info.limit_flags) } else { "?".to_string() };
        }
        let in_job = if job_ok { (in_job != 0).to_string() } else { "?".to_string() };
        format!("pid={pid} ppid={ppid} creation={creation} in_job={in_job} job_limit_flags={flags}")
    }
}

/// Spawn `exe` from this exe's own directory with `cell` as its only
/// argument, null stdio and the given process creation flags. Returns the
/// child pid; the child is never waited on.
pub fn spawn_sibling(exe: &str, cell: &str, creation_flags: u32) -> std::io::Result<u32> {
    let path = std::env::current_exe()?.with_file_name(exe);
    let mut cmd = Command::new(path);
    cmd.arg(cell).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if creation_flags != 0 {
        cmd.creation_flags(creation_flags);
    }
    cmd.spawn().map(|child| child.id())
}

/// `os_error=<code> kind=<ErrorKind>` (ASCII-only; the OS message is localized).
pub fn describe_error(e: &std::io::Error) -> String {
    let code = e.raw_os_error().map(|c| c.to_string()).unwrap_or_else(|| "-".into());
    format!("os_error={code} kind={:?}", e.kind())
}
