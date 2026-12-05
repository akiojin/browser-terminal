//! Which process is meant: a pid alone is reused by the system, so a
//! process is named by its pid AND the time it was created (BT-002 FR-23,
//! FR-27).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessId {
    pub pid: u32,
    /// When the process was created, in the system's own unit (Windows:
    /// FILETIME; Linux: start time in clock ticks since boot).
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

#[cfg(not(windows))]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn this_process_is_running_and_a_different_creation_time_is_another_process() {
        let me = ProcessId::current();
        assert_ne!(me.created, 0);
        assert!(me.is_running());
        assert_eq!(ProcessId::current(), me);
        assert!(!ProcessId { created: me.created + 1, ..me }.is_running());
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_process_that_has_ended_is_not_running() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap()).arg("--list").stdout(std::process::Stdio::null()).spawn().unwrap();
        let id = ProcessId { pid: child.id(), created: created_at(child.id()).unwrap_or(0) };
        child.wait().unwrap();
        // (The Child still holds its handle: the number cannot be reused yet.)
        assert!(!id.is_running());
    }
}
