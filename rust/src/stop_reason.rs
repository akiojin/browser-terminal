//! Which process sent the signal that stops this one (Issue #134; BT-006
//! FR-9). A server that was stopped from outside said that it stopped, not
//! by whom, and the sender could not be found afterwards.

use std::sync::atomic::{AtomicI32, Ordering};

/// The process that sent each of the three signals last; 0: none did, or
/// it was the system (a Ctrl+C typed at the terminal, a terminal that went
/// away).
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
/// `SIGTERM from pid 501 (launchd)`. The name of the process is missing
/// when it is gone already.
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

/// The short name of a running process, on one line.
fn process_name(pid: i32) -> Option<String> {
    #[cfg(target_os = "macos")]
    let raw = {
        let mut buffer = [0u8; 256];
        // SAFETY: the buffer is as long as the call is told.
        let length = unsafe { libc::proc_name(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
        buffer.get(..usize::try_from(length).ok()?)?.to_vec()
    };
    #[cfg(not(target_os = "macos"))]
    let raw = std::fs::read(format!("/proc/{pid}/comm")).ok()?;
    let name = String::from_utf8_lossy(&raw).trim().replace(char::is_control, " ");
    (!name.is_empty()).then_some(name)
}
