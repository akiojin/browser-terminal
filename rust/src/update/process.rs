//! Which process is meant: a pid alone is reused by the system, so a
//! process is named by its pid AND the time it was created (BT-002 FR-23,
//! FR-27).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessId {
    pub pid: u32,
    /// When the process was created, in the system's own unit (Windows:
    /// FILETIME; Linux: start time in clock ticks since boot; macOS:
    /// microseconds since the epoch).
    pub created: u64,
}

impl ProcessId {
    /// This process.
    pub fn current() -> ProcessId {
        let pid = std::process::id();
        ProcessId { pid, created: created_at(pid).unwrap_or(0) }
    }

    /// Whether exactly this process — not a later one with its number —
    /// is running.
    pub fn is_running(&self) -> bool {
        created_at(self.pid) == Some(self.created)
    }

    /// End exactly this process, if it is running. Returns whether it is
    /// gone afterwards. A later process with the same number is not
    /// touched.
    pub fn kill(&self) -> bool {
        if self.is_running() {
            end(self);
        }
        for _ in 0..100 {
            if !self.is_running() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    }
}

#[cfg(windows)]
fn end(process: &ProcessId) {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE};
    // SAFETY: a handle this function opens and closes; out-pointers to
    // locals. The creation time is checked on the SAME handle the process
    // is ended through, so the number cannot change hands in between.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, 0, process.pid);
        if handle.is_null() {
            return;
        }
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        if GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0
            && (((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64) == process.created
        {
            TerminateProcess(handle, 1);
        }
        CloseHandle(handle);
    }
}

#[cfg(not(windows))]
fn end(process: &ProcessId) {
    let _ = std::process::Command::new("kill").args(["-9", &process.pid.to_string()]).status();
}

/// The file the running process `pid` was started from; `None` when there
/// is no such process (or it may not be asked). Asked of the system, not
/// of the process: what a process says of itself is not taken for it.
#[cfg(windows)]
pub fn image_path(pid: u32) -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: a handle this function opens and closes; the buffer is a
    // local, and its length is what the call is told.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buffer = vec![0u16; 32768];
        let mut length = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut length) != 0;
        CloseHandle(handle);
        ok.then(|| std::ffi::OsString::from_wide(&buffer[..length as usize]).into())
    }
}

#[cfg(target_os = "macos")]
pub fn image_path(pid: u32) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // (PROC_PIDPATHINFO_MAXSIZE.)
    let mut buffer = vec![0u8; 4096];
    // SAFETY: the call writes at most the length it is told into a local.
    let n = unsafe { libc::proc_pidpath(pid as libc::c_int, buffer.as_mut_ptr() as *mut libc::c_void, buffer.len() as u32) };
    (n > 0).then(|| std::ffi::OsStr::from_bytes(&buffer[..n as usize]).into())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn image_path(pid: u32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// The creation time of the running process `pid`; `None` when there is no
/// such process (or it has ended, or it may not be asked).
#[cfg(windows)]
pub fn created_at(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: plain calls on a handle this function opens and closes; the
    // out-pointers are to locals.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        let mut code = 0u32;
        let ok = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0 && GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        // A process that has ended still has times while someone holds a
        // handle to it; it is not running.
        (ok && code == STILL_ACTIVE as u32).then(|| ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64)
    }
}

/// macOS: the start time the kernel keeps for the process.
#[cfg(target_os = "macos")]
pub fn created_at(pid: u32) -> Option<u64> {
    // SAFETY: the struct is plain data; the call writes at most `size` bytes.
    let info = unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut libc::c_void, size);
        if n != size {
            return None;
        }
        info
    };
    // A process that has ended and is not reaped yet is not running.
    if info.pbi_status == libc::SZOMB {
        return None;
    }
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn created_at(pid: u32) -> Option<u64> {
    // Linux: field 22 of /proc/<pid>/stat, after the command name (which
    // may itself contain spaces and parentheses).
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_name = &stat[stat.rfind(')')? + 1..];
    let mut fields = after_name.split_ascii_whitespace();
    if fields.next()? == "Z" {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

/// Which processes have a child process right now (BT-004 FR-21): how a
/// session in which something runs is told from one whose shell waits at
/// its prompt. Looked up once for all the sessions asked about.
pub struct Parents {
    /// Windows and Linux: for every process that is named as a parent,
    /// the processes that name it. macOS asks per process instead.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    all: std::collections::HashMap<u32, Vec<u32>>,
}

impl Parents {
    #[cfg(windows)]
    pub fn now() -> Parents {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
        let mut all: std::collections::HashMap<u32, Vec<u32>> = Default::default();
        // SAFETY: the snapshot handle is checked and closed; the entry is
        // plain data with its size set as the call requires.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot != INVALID_HANDLE_VALUE {
                let mut entry: PROCESSENTRY32W = std::mem::zeroed();
                entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
                let mut more = Process32FirstW(snapshot, &mut entry) != 0;
                while more {
                    all.entry(entry.th32ParentProcessID).or_default().push(entry.th32ProcessID);
                    more = Process32NextW(snapshot, &mut entry) != 0;
                }
                CloseHandle(snapshot);
            }
        }
        Parents { all }
    }

    #[cfg(target_os = "macos")]
    pub fn now() -> Parents {
        Parents { all: Default::default() }
    }

    /// Linux: field 4 of every /proc/<pid>/stat.
    #[cfg(not(any(windows, target_os = "macos")))]
    pub fn now() -> Parents {
        let mut all: std::collections::HashMap<u32, Vec<u32>> = Default::default();
        for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            if !entry.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
            let Some(end) = stat.rfind(')') else { continue };
            let mut fields = stat[end + 1..].split_ascii_whitespace();
            // A child that has ended and is not reaped yet runs nothing.
            if fields.next() == Some("Z") {
                continue;
            }
            if let (Some(parent), Ok(child)) = (fields.next().and_then(|p| p.parse().ok()), entry.file_name().to_string_lossy().parse()) {
                all.entry(parent).or_default().push(child);
            }
        }
        Parents { all }
    }

    /// The parent number in the ToolHelp snapshot. As with `has`, a
    /// caller tracing ancestry must check for reuse of this number.
    #[cfg(windows)]
    pub(crate) fn parent_of(&self, child: u32) -> Option<u32> {
        self.all.iter().find_map(|(&parent, children)| children.contains(&child).then_some(parent))
    }

    /// Whether the process `pid` has a child process. Process 0 is nobody's.
    ///
    /// Windows keeps the parent's NUMBER with a process, also after the
    /// parent has ended and the number has gone to another process: a
    /// process counts as a child only if it was created no earlier than
    /// the one it names. (Linux and macOS give a process whose parent
    /// ended another parent.)
    #[cfg(windows)]
    pub fn has(&self, pid: u32) -> bool {
        let Some(named_by) = self.all.get(&pid).filter(|_| pid != 0) else { return false };
        let Some(parent_created) = created_at(pid) else { return false };
        named_by.iter().any(|child| created_at(*child).is_some_and(|created| created >= parent_created))
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub fn has(&self, pid: u32) -> bool {
        pid != 0 && self.all.contains_key(&pid)
    }

    #[cfg(target_os = "macos")]
    pub fn has(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        let mut children = [0 as libc::pid_t; 16];
        // SAFETY: the call writes at most the given number of bytes.
        let n = unsafe { libc::proc_listchildpids(pid as libc::pid_t, children.as_mut_ptr().cast(), std::mem::size_of_val(&children) as libc::c_int) };
        n > 0
    }
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    /// BT-004 FR-21: a process with a child is told from one without.
    #[test]
    fn a_process_that_has_a_child_is_told_from_one_that_has_none() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "update::process::tests::a_child_that_waits", "--nocapture"])
            .env("BT_TEST_WAITING_CHILD", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let parents = Parents::now();
        assert!(parents.has(std::process::id()), "this process has a child");
        assert!(!parents.has(child.id()), "the child has none");
        assert!(!parents.has(0) && !parents.has(u32::MAX - 7));
        // A process that names a parent older than itself is its child;
        // one that names a number which a YOUNGER process now has is not
        // (Windows: the number of a parent that ended was given out again).
        #[cfg(windows)]
        {
            let younger = Parents { all: [(child.id(), vec![std::process::id()])].into_iter().collect() };
            assert!(!younger.has(child.id()), "this process is older than the child: it is not the child's child");
            let older = Parents { all: [(std::process::id(), vec![child.id()])].into_iter().collect() };
            assert!(older.has(std::process::id()));
        }
        drop(child.stdin.take());
        child.wait().unwrap();
    }

    /// Not a test of its own: the child of the one above. It stays until
    /// its input closes.
    #[test]
    fn a_child_that_waits() {
        if std::env::var("BT_TEST_WAITING_CHILD").is_ok() {
            let _ = std::io::Read::read(&mut std::io::stdin(), &mut [0u8; 1]);
        }
    }

    #[test]
    fn this_process_is_running_and_a_different_creation_time_is_another_process() {
        let me = ProcessId::current();
        assert_ne!(me.created, 0);
        assert!(me.is_running());
        assert_eq!(ProcessId::current(), me);
        assert!(!ProcessId { created: me.created + 1, ..me }.is_running());
    }

    #[test]
    fn a_process_that_has_ended_is_not_running() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap()).arg("--list").stdout(std::process::Stdio::null()).spawn().unwrap();
        let id = ProcessId { pid: child.id(), created: created_at(child.id()).unwrap_or(0) };
        child.wait().unwrap();
        // (The Child still holds its handle: the number cannot be reused yet.)
        assert!(!id.is_running());
    }

    /// What a process runs from is asked of the system (BT-007 FR-20).
    #[test]
    fn the_system_says_which_file_a_process_runs_from() {
        let this = std::env::current_exe().unwrap();
        let said = image_path(std::process::id()).expect("this process has a file");
        assert_eq!(std::fs::canonicalize(said).unwrap(), std::fs::canonicalize(this).unwrap());
        // A number no process has.
        assert_eq!(image_path(u32::MAX - 7), None);
    }
}
