//! What the running product measures about itself (BT-005 FR-25; Issue
//! #223): how long it has run, its sessions, the size of the store, the
//! memory of the process, and the clients that are connected.
//!
//! The tray shows this while Developer mode is on. Nothing here is on the
//! network: no route of the server gives any of it. Each value is
//! measured when it is asked for; one that cannot be had is "unknown",
//! never 0.

use crate::coordinator::Coordinator;
use crate::server::Sockets;
use crate::{split, store};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often what is shown is measured again.
pub const REFRESH_EVERY: Duration = Duration::from_secs(5);

/// How long the coordinator is given to answer. It answers after what is
/// queued before the question: after the restore, for one.
const ANSWER_WITHIN: Duration = Duration::from_secs(2);

/// What is measured of a server that serves.
#[derive(Clone)]
pub struct Server {
    pub coordinator: Coordinator,
    pub sockets: Sockets,
    /// The store's `sessions.json` ([`store::store_path`]); `None`: this
    /// server saves nothing (`persist_sessions = false`).
    pub store: Option<PathBuf>,
}

/// The values. The default is: nothing known yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Diagnostics {
    /// Since the process was created, as the system says it. (The server
    /// can stop and start in between.)
    pub uptime: Option<Duration>,
    pub memory: Option<Memory>,
    pub serving: Serving,
}

/// The memory of this process, in bytes. Shells are processes of their
/// own and are not in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    /// Windows: the working set. macOS, Linux: the resident size.
    pub resident: u64,
    /// Windows: the private bytes. macOS: the physical footprint (what
    /// Activity Monitor calls "Memory"). Linux: not measured.
    pub private: Option<u64>,
}

/// What there is only while a server serves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Serving {
    #[default]
    Unknown,
    Stopped,
    Now {
        /// `None`: the coordinator did not answer in time.
        sessions: Option<Sessions>,
        /// WebSocket connections being served: one per open page.
        clients: usize,
        store: StoreSize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sessions {
    /// Open tabs.
    pub open: usize,
    /// Those whose shell is alive.
    pub running: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreSize {
    /// This server saves nothing.
    Off,
    Bytes(u64),
    Unknown,
}

/// Measure everything, now. `server`: the server, if it serves. The
/// system and the disk are asked on a thread that may wait for them.
pub async fn measure(server: Option<&Server>) -> Diagnostics {
    let file = server.and_then(|server| server.store.clone());
    let (uptime, memory, store) = tokio::task::spawn_blocking(move || {
        let store = file.map_or(StoreSize::Off, |file| store_size(&file).map_or(StoreSize::Unknown, StoreSize::Bytes));
        (uptime(), memory(), store)
    })
    .await
    .unwrap_or((None, None, StoreSize::Unknown));
    let serving = match server {
        None => Serving::Stopped,
        Some(server) => {
            let counted = tokio::time::timeout(ANSWER_WITHIN, server.coordinator.session_counts()).await;
            let sessions = counted.ok().flatten().map(|(open, running)| Sessions { open, running });
            Serving::Now { sessions, clients: server.sockets.open(), store }
        }
    };
    Diagnostics { uptime, memory, serving }
}

/// The bytes of the store whose `sessions.json` is `file`: that file and
/// its backup, the index, its backup and the copy from before the default
/// group, and every file in `history/` (open and past sessions). What was
/// set aside (`.corrupt-…`, `.stale-…`) is not the store any more and is
/// not counted, nor is anything else in the config directory.
///
/// The sizes come out of the directories: no file of the store is opened,
/// so a save that renames one is never in the way of this, nor this of it.
fn store_size(file: &Path) -> std::io::Result<u64> {
    let files = [
        file.to_path_buf(),
        store::backup_path(file),
        split::index_path(file),
        split::index_backup_path(file),
        store::before_default_group_path(file),
    ];
    let names: Vec<_> = files.iter().filter_map(|file| file.file_name()).collect();
    let beside = sizes(file.parent().unwrap_or(Path::new(".")), |name| names.contains(&name))?;
    Ok(beside + sizes(&split::history_dir(file), |_| true)?)
}

/// The bytes of the files directly in `dir` whose name is `counted`. A
/// directory that is not there holds none.
fn sizes(dir: &Path, counted: impl Fn(&std::ffi::OsStr) -> bool) -> std::io::Result<u64> {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if gone(&e) => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut bytes = 0;
    for entry in entries {
        let entry = entry?;
        if !counted(&entry.file_name()) {
            continue;
        }
        match entry.metadata() {
            Ok(meta) if meta.is_file() => bytes += meta.len(),
            Ok(_) => {}
            // Renamed or removed by a save since the directory was read.
            Err(e) if gone(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(bytes)
}

/// How long this process has been there.
fn uptime() -> Option<Duration> {
    let created = crate::update::process::created_at(std::process::id())?;
    since(created)
}

/// The time since `created`, in the unit `process::created_at` has it in.
/// `None` if the clock was set back to before it.
#[cfg(windows)]
fn since(created: u64) -> Option<Duration> {
    // FILETIME: 100 ns since 1601.
    const UNIX_EPOCH_AS_FILETIME: u64 = 116_444_736_000_000_000;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?;
    let now = UNIX_EPOCH_AS_FILETIME + (now.as_nanos() / 100) as u64;
    now.checked_sub(created).map(|passed| Duration::from_micros(passed / 10))
}

#[cfg(target_os = "macos")]
fn since(created: u64) -> Option<Duration> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?;
    now.checked_sub(Duration::from_micros(created))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn since(created: u64) -> Option<Duration> {
    // Both count from the start of the system.
    let now: f64 = std::fs::read_to_string("/proc/uptime").ok()?.split_ascii_whitespace().next()?.parse().ok()?;
    // SAFETY: a plain question to the system.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks <= 0 {
        return None;
    }
    Duration::try_from_secs_f64(now - created as f64 / ticks as f64).ok()
}

/// The memory of this process.
#[cfg(windows)]
fn memory() -> Option<Memory> {
    // (The `K32` name is the one kernel32 has: psapi.dll is not needed.)
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: the struct is plain data; the call writes at most `cb` bytes,
    // and takes the longer struct for the shorter one by its size.
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let cb = counters.cb;
        let ok = K32GetProcessMemoryInfo(GetCurrentProcess(), (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), cb) != 0;
        ok.then(|| Memory { resident: counters.WorkingSetSize as u64, private: Some(counters.PrivateUsage as u64) })
    }
}

#[cfg(target_os = "macos")]
fn memory() -> Option<Memory> {
    // SAFETY: the struct is plain data and the one the flavor names.
    unsafe {
        let mut info: libc::rusage_info_v0 = std::mem::zeroed();
        let ok = libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V0, (&mut info as *mut libc::rusage_info_v0).cast()) == 0;
        ok.then_some(Memory { resident: info.ri_resident_size, private: Some(info.ri_phys_footprint) })
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn memory() -> Option<Memory> {
    // The second number is the resident size, in pages.
    let pages: u64 = std::fs::read_to_string("/proc/self/statm").ok()?.split_ascii_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: a plain question to the system.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    Some(Memory { resident: pages * page, private: None })
}

/// What the two memory values are called on this system.
const MEMORY_NAMES: [&str; 2] =
    if cfg!(windows) { ["working set", "private"] } else { ["resident", "physical footprint"] };

const UNKNOWN: &str = "unknown";

/// The values as they are shown.
impl Diagnostics {
    pub fn uptime_text(&self) -> String {
        self.uptime.map_or(UNKNOWN.to_string(), duration_text)
    }

    pub fn memory_text(&self) -> String {
        self.memory.map_or(UNKNOWN.to_string(), |memory| memory_text(memory, MEMORY_NAMES))
    }

    pub fn sessions_text(&self) -> String {
        self.serving.text(|sessions, _, _| match sessions {
            Some(Sessions { open, running }) => format!("{open} open ({running} running)"),
            None => UNKNOWN.to_string(),
        })
    }

    pub fn clients_text(&self) -> String {
        self.serving.text(|_, clients, _| clients.to_string())
    }

    pub fn store_text(&self) -> String {
        self.serving.text(|_, _, store| match store {
            StoreSize::Off => "off (persist_sessions = false)".to_string(),
            StoreSize::Bytes(bytes) => size_text(bytes),
            StoreSize::Unknown => UNKNOWN.to_string(),
        })
    }
}

impl Serving {
    fn text(&self, now: impl FnOnce(Option<Sessions>, usize, StoreSize) -> String) -> String {
        match *self {
            Serving::Unknown => UNKNOWN.to_string(),
            Serving::Stopped => "server stopped".to_string(),
            Serving::Now { sessions, clients, store } => now(sessions, clients, store),
        }
    }
}

fn memory_text(memory: Memory, [resident, private]: [&str; 2]) -> String {
    let first = format!("{} {resident}", mib(memory.resident));
    match memory.private {
        Some(bytes) => format!("{first}, {} {private}", mib(bytes)),
        None => first,
    }
}

/// The two largest units: `45 s`, `12 min`, `3 h 12 min`, `2 d 3 h`.
fn duration_text(passed: Duration) -> String {
    let seconds = passed.as_secs();
    let (minutes, hours, days) = (seconds / 60, seconds / 3600, seconds / 86400);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds} s"),
        (0, 0, _) => format!("{minutes} min"),
        (0, _, _) => format!("{hours} h {} min", minutes % 60),
        _ => format!("{days} d {} h", hours % 24),
    }
}

/// MiB with one decimal, the unit of the measurements of Issue #214.
fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

/// As [`mib`], but a store so small that this would say 0.0 is given in
/// smaller units.
fn size_text(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=104_857 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        _ => mib(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn the_values_are_shown_in_words() {
        let shown = Diagnostics {
            uptime: Some(Duration::from_secs(3 * 3600 + 12 * 60 + 59)),
            memory: Some(Memory { resident: 111 * MIB + MIB / 5, private: Some(113 * MIB + MIB * 3 / 5) }),
            serving: Serving::Now { sessions: Some(Sessions { open: 5, running: 4 }), clients: 2, store: StoreSize::Bytes(12 * MIB + MIB * 3 / 10) },
        };
        assert_eq!(shown.uptime_text(), "3 h 12 min");
        assert_eq!(shown.sessions_text(), "5 open (4 running)");
        assert_eq!(shown.store_text(), "12.3 MiB");
        assert_eq!(shown.clients_text(), "2");
        let memory = shown.memory.unwrap();
        assert_eq!(memory_text(memory, ["working set", "private"]), "111.2 MiB working set, 113.6 MiB private");
        assert_eq!(memory_text(Memory { private: None, ..memory }, ["resident", "-"]), "111.2 MiB resident");
        assert!(shown.memory_text().starts_with("111.2 MiB "));
    }

    #[test]
    fn a_value_that_is_not_known_is_never_shown_as_zero() {
        let nothing = Diagnostics::default();
        let all = |shown: &Diagnostics| [shown.uptime_text(), shown.memory_text(), shown.sessions_text(), shown.clients_text(), shown.store_text()];
        assert_eq!(all(&nothing), ["unknown"; 5]);
        let stopped = Diagnostics { serving: Serving::Stopped, ..nothing };
        assert_eq!(all(&stopped)[2..], ["server stopped"; 3]);
        // A coordinator without an answer, a store that cannot be read.
        let half = Diagnostics { serving: Serving::Now { sessions: None, clients: 0, store: StoreSize::Unknown }, ..Default::default() };
        assert_eq!(all(&half)[2..], ["unknown", "0", "unknown"]);
        let off = Diagnostics { serving: Serving::Now { sessions: None, clients: 0, store: StoreSize::Off }, ..Default::default() };
        assert_eq!(off.store_text(), "off (persist_sessions = false)");
    }

    #[test]
    fn a_time_is_shown_in_its_two_largest_units() {
        let said = |seconds| duration_text(Duration::from_secs(seconds));
        assert_eq!([said(0), said(59), said(60), said(3599)], ["0 s", "59 s", "1 min", "59 min"]);
        assert_eq!([said(3600), said(86399)], ["1 h 0 min", "23 h 59 min"]);
        assert_eq!([said(86400), said(400 * 86400 + 3600)], ["1 d 0 h", "400 d 1 h"]);
    }

    #[test]
    fn a_small_store_is_not_shown_as_zero() {
        assert_eq!([size_text(0), size_text(1023), size_text(1024)], ["0 B", "1023 B", "1.0 KiB"]);
        assert_eq!([size_text(104_857), size_text(104_858)], ["102.4 KiB", "0.1 MiB"]);
        assert_eq!(size_text(5000 * MIB), "5000.0 MiB");
    }

    /// Exactly the files of the store, by their sizes in the directory.
    #[test]
    fn the_store_is_its_files_and_nothing_else_beside_them() {
        let dir = std::env::temp_dir().join(format!("bt-diagnostics-{}", uuid::Uuid::new_v4().simple()));
        let file = store::store_path(&dir);
        // Not there at all: nothing is stored.
        assert_eq!(store_size(&file).unwrap(), 0);
        std::fs::create_dir_all(split::history_dir(&file).join("a directory")).unwrap();
        let write = |name: &str, bytes: usize| std::fs::write(dir.join(name), vec![0u8; bytes]).unwrap();
        for (name, bytes) in [
            ("sessions.json", 1),
            ("sessions.json.bak", 10),
            ("sessions.index.json", 100),
            ("sessions.index.json.bak", 1000),
            ("sessions.index.json.before-default-group", 10_000),
            ("history/open-a.log", 100_000),
            ("history/past-b.log", 1_000_000),
        ] {
            write(name, bytes);
        }
        for name in ["config.toml", "audit.log", "perf.log", "sessions.json.corrupt-1", "sessions.index.json.stale-1", "history/a directory/x"] {
            write(name, 7);
        }
        assert_eq!(store_size(&file).unwrap(), 1_111_111);
        // Something else where the directory should be: not "nothing".
        std::fs::remove_dir_all(split::history_dir(&file)).unwrap();
        std::fs::write(split::history_dir(&file), b"in the way").unwrap();
        assert!(store_size(&file).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// On every system: what it says about this very process can be true.
    #[test]
    fn the_system_says_a_plausible_memory_and_uptime() {
        let memory = memory().expect("the memory of this process");
        let plausible = MIB..64 * 1024 * MIB;
        assert!(plausible.contains(&memory.resident), "{memory:?}");
        assert_eq!(memory.private.is_some(), cfg!(any(windows, target_os = "macos")));
        assert!(memory.private.is_none_or(|private| plausible.contains(&private)), "{memory:?}");
        // Memory that is taken — and touched — is in it. (Other tests give
        // memory back meanwhile: far more is taken than has to be seen.)
        let taken = vec![1u8; 256 * MIB as usize];
        let more = super::memory().unwrap();
        assert!(more.resident > memory.resident + 64 * MIB, "{memory:?} {more:?}");
        assert!(more.private.is_none_or(|private| private > memory.private.unwrap() + 64 * MIB), "{memory:?} {more:?}");
        drop(std::hint::black_box(taken));

        let before = uptime().expect("the uptime of this process");
        assert!(before < Duration::from_secs(24 * 3600), "{before:?}");
        std::thread::sleep(Duration::from_millis(300));
        let passed = uptime().unwrap().saturating_sub(before);
        assert!((Duration::from_millis(200)..Duration::from_secs(60)).contains(&passed), "{passed:?}");
    }

    /// Linux: the resident size is the one the system adds up from the
    /// process's pages (another file, counted another way).
    #[cfg(target_os = "linux")]
    #[test]
    fn the_resident_size_is_the_sum_of_the_pages() {
        let rollup = || -> Option<u64> {
            let text = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
            let line = text.lines().find_map(|line| line.strip_prefix("Rss:"))?;
            line.split_ascii_whitespace().next()?.parse::<u64>().ok().map(|kib| kib * 1024)
        };
        let Some(_) = rollup() else { return eprintln!("no smaps_rollup here") };
        // Other tests run in this process: one look in a quiet moment is enough.
        let mut seen = Vec::new();
        for _ in 0..100 {
            let (measured, counted) = (memory().unwrap().resident, rollup().unwrap());
            if measured.abs_diff(counted) < 2 * MIB {
                return;
            }
            seen.push((measured, counted));
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("measured, counted: {seen:?}");
    }
}
