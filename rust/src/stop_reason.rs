//! Which process sent the signal that stops this one (Issue #134; BT-006
//! FR-9). A server that was stopped from outside said that it stopped, not
//! by whom, and the sender could not be found afterwards.

use std::sync::atomic::{AtomicI32, Ordering};

/// The process that sent each of the three signals last, or 0.
///
/// A Ctrl+C typed at the terminal has no sender on Linux; macOS names the
/// process that wrote the key to it, the terminal application. When the
/// terminal goes away, a shell this server was started from may pass the
/// SIGHUP on to it (bash does), and is then the sender, on both. So a
/// sender does not say that the server was stopped on purpose. macOS also
/// keeps one sender for all the signals of a process, so that two of them
/// close together, or a child that ends just then, can put another
/// process in its place: there it is a hint, not a proof.
static SENDERS: [(i32, AtomicI32); 3] =
    [(libc::SIGINT, AtomicI32::new(0)), (libc::SIGTERM, AtomicI32::new(0)), (libc::SIGHUP, AtomicI32::new(0))];

/// Note the senders from now on. To be called before the listeners that
/// act on the signals are registered: the notes are then made first. Calls
/// after the first change nothing. A signal whose sender cannot be noted
/// still stops the server; the record then names the signal alone.
pub fn note_senders() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for (signal, sender) in &SENDERS {
            // SAFETY: the action runs in the signal handler and does what
            // is allowed there alone: it reads the handler's own argument
            // and stores a number in an atomic.
            let _ = unsafe {
                signal_hook_registry::register_sigaction(*signal, move |info| sender.store(info.si_pid(), Ordering::Release))
            };
        }
    });
}

/// `name` (of `signal`), and who sent it where that is known:
/// `SIGTERM from pid 1 (launchd)`. The name of the process may be
/// missing, above all when it is gone already, as `kill` is.
pub fn describe(name: &str, signal: i32) -> String {
    let pid = SENDERS.iter().find(|(known, _)| *known == signal).map_or(0, |(_, sender)| sender.load(Ordering::Acquire));
    if pid <= 0 {
        return name.to_string();
    }
    match process_name(pid) {
        Some(process) => format!("{name} from pid {pid} ({process})"),
        None => format!("{name} from pid {pid}"),
    }
}

/// The short name of a running process, on one line. It may be another
/// user's — launchd's, above all.
fn process_name(pid: i32) -> Option<String> {
    #[cfg(target_os = "macos")]
    let raw = {
        // By its path: `proc_name` answers for the processes of the same
        // user only.
        let mut buffer = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: the buffer is as long as the call is told.
        let length = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
        let path = buffer.get(..usize::try_from(length).ok()?)?;
        path.rsplit(|&b| b == b'/').next()?.to_vec()
    };
    #[cfg(not(target_os = "macos"))]
    let raw = std::fs::read(format!("/proc/{pid}/comm")).ok()?;
    let name = String::from_utf8_lossy(&raw).trim().replace(char::is_control, " ");
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The process a logout or `launchctl` has its signals from runs as
    /// root, and this test as an ordinary user.
    #[cfg(target_os = "macos")]
    #[test]
    fn launchd_is_named_though_it_is_another_users_process() {
        assert_eq!(process_name(1).as_deref(), Some("launchd"));
    }

    #[test]
    fn a_running_process_is_named_and_one_that_is_gone_is_not() {
        let mut child = std::process::Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let pid = child.id() as i32;
        // (Its own program may not have replaced the test's yet.)
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while process_name(pid).as_deref() != Some("sleep") {
            assert!(std::time::Instant::now() < deadline, "{:?}", process_name(pid));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(process_name(pid), None);
    }
}
