//! `logs/bt.log` in the config directory — what the product says about
//! itself (BT-006 FR-33; Issue #222).
//!
//! The product started by the login item, or by `btw.exe`, has no console:
//! what it prints is seen by nobody. Every line it prints while it serves
//! ([`log_info!`], [`log_warn!`]) therefore goes into this file too. With
//! Developer mode on (BT-005 FR-23) the file also gets the lines that say
//! step by step what the product does ([`log_debug!`]); the console never
//! does. The level is one switch, changed while the product runs.
//!
//! What a line may hold: versions, addresses, paths, session ids, counts,
//! times, the system's errors, the names of tabs. Never what was typed or shown in a
//! terminal, the text of a config, a query string or a key. (The audit log
//! holds what was typed; it is another file.) As a second line of
//! defence the token is taken out of every line before it is written.
//!
//! A thread of its own writes the lines, in the order they were said, so
//! no caller waits for the disk. A file that has reached [`MAX_BYTES`]
//! becomes `bt.log.1`, in the place of the one before it: the two hold
//! about twice that. A line that cannot be written is dropped, and counted:
//! logging must not stop the product.

use std::fmt::Display;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

/// How large the file grows before it is put aside. (Where it cannot be —
/// a program on Windows has it open and does not let it be renamed — it
/// grows to twice this.)
pub const MAX_BYTES: u64 = 2 * 1024 * 1024;

/// The longest text of a line, in characters: whatever a line is made of,
/// one of them does not push the others out of the file.
const MAX_TEXT: usize = 2000;

/// The lines that can wait for the disk. More than that are dropped, and
/// the log says how many.
const QUEUE: usize = 4096;

/// How long [`flush`] waits for the disk.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// A token shorter than this is not looked for in the lines: taking it
/// out would take the lines apart. (The product's own has 64 characters.)
pub(crate) const SHORTEST_SECRET: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    /// Only while Developer mode is on.
    Debug,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Debug => "DEBUG",
        }
    }
}

/// `<config directory>/logs`.
pub fn dir(config_dir: &Path) -> PathBuf {
    config_dir.join("logs")
}

/// The file being written.
pub fn file(config_dir: &Path) -> PathBuf {
    dir(config_dir).join("bt.log")
}

/// The file before it.
pub fn earlier_file(config_dir: &Path) -> PathBuf {
    dir(config_dir).join("bt.log.1")
}

/// One line as it is written: `<local RFC 3339 time>\t<level>\t<text>\n`.
/// A line break in the text would forge a second line: each control
/// character becomes a space.
fn format_line(time: &str, level: Level, text: &str) -> String {
    let clean: String = text.chars().take(MAX_TEXT).map(|c| if c.is_control() { ' ' } else { c }).collect();
    format!("{time}\t{}\t{clean}\n", level.name())
}

/// `text` without `secret`, also where it stands percent-encoded.
pub fn without_secret(text: &str, secret: &str) -> String {
    if secret.len() < SHORTEST_SECRET {
        return text.to_string();
    }
    let encoded: String = form_urlencoded::byte_serialize(secret.as_bytes()).collect();
    text.replace(secret, "<redacted>").replace(&encoded, "<redacted>")
}

/// Append `lines` (whole lines) to the log in `config_dir`; a file that
/// would grow past `max` is put aside first.
fn append(config_dir: &Path, lines: &str, max: u64) -> std::io::Result<()> {
    let dir = dir(config_dir);
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    // (One level only: a config directory that is gone is not made again.)
    match builder.create(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let path = file(config_dir);
    let len = std::fs::metadata(&path).map_or(0, |meta| meta.len());
    if len > 0 && len + lines.len() as u64 > max {
        if let Err(e) = std::fs::rename(&path, earlier_file(config_dir)) {
            if len + lines.len() as u64 > 2 * max {
                return Err(e);
            }
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&path)?.write_all(lines.as_bytes())
}

/// The last lines of the log in `config_dir`, oldest first: at most
/// `max_bytes` of them, whole lines only, the earlier file's first.
pub fn tail(config_dir: &Path, max_bytes: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut room = max_bytes;
    for path in [file(config_dir), earlier_file(config_dir)] {
        let Ok((text, whole)) = read_end(&path, room) else { continue };
        let mut these: Vec<String> = text.lines().map(str::to_string).collect();
        if !whole && !these.is_empty() {
            // The first one begins somewhere in the middle.
            these.remove(0);
        }
        these.append(&mut lines);
        lines = these;
        room = room.saturating_sub(text.len());
        if !whole || room == 0 {
            break;
        }
    }
    lines
}

/// The last `max` bytes of a file as text, and whether that is all of it.
fn read_end(path: &Path, max: usize) -> std::io::Result<(String, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let from = len.saturating_sub(max as u64);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.take(max as u64).read_to_end(&mut bytes)?;
    Ok((String::from_utf8_lossy(&bytes).into_owned(), from == 0))
}

enum Job {
    Line(String),
    Flush(mpsc::Sender<()>),
}

/// The log of one config directory, and the thread that writes it.
struct Log {
    tx: mpsc::SyncSender<Job>,
    /// Lines that found the queue full or could not be written, not yet
    /// said.
    dropped: Arc<AtomicU64>,
}

impl Log {
    fn start(config_dir: PathBuf, max: u64) -> std::io::Result<Log> {
        let (tx, rx) = mpsc::sync_channel::<Job>(QUEUE);
        let dropped = Arc::new(AtomicU64::new(0));
        let lost = dropped.clone();
        std::thread::Builder::new().name("log-writer".into()).spawn(move || {
            while let Ok(job) = rx.recv() {
                let (mut lines, mut waiting) = (String::new(), Vec::new());
                let mut next = Some(job);
                // Everything that waits goes out in one write.
                while let Some(job) = next {
                    match job {
                        Job::Line(line) => lines.push_str(&line),
                        Job::Flush(done) => waiting.push(done),
                    }
                    next = if lines.len() < 64 * 1024 { rx.try_recv().ok() } else { None };
                }
                if !lines.is_empty() {
                    // What was lost before is said in front of the first
                    // lines that are written again, and forgotten only then.
                    let missing = lost.load(Ordering::Acquire);
                    let count = lines.lines().count() as u64;
                    if missing > 0 {
                        let said = format!("log: {missing} lines before this one could not be written");
                        lines.insert_str(0, &format_line(&crate::coordinator::now_rfc3339(), Level::Warn, &said));
                    }
                    match append(&config_dir, &lines, max) {
                        Ok(()) => lost.fetch_sub(missing, Ordering::AcqRel),
                        Err(_) => lost.fetch_add(count, Ordering::AcqRel),
                    };
                }
                for done in waiting {
                    let _ = done.send(());
                }
            }
        })?;
        Ok(Log { tx, dropped })
    }

    fn line(&self, level: Level, text: &str) {
        self.line_at(&crate::coordinator::now_rfc3339(), level, text);
    }

    fn line_at(&self, time: &str, level: Level, text: &str) {
        if self.tx.try_send(Job::Line(format_line(time, level, text))).is_err() {
            self.dropped.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn flush(&self) {
        let (done, wait) = mpsc::channel();
        if self.tx.try_send(Job::Flush(done)).is_ok() {
            let _ = wait.recv_timeout(FLUSH_TIMEOUT);
        }
    }
}

static LOG: OnceLock<Log> = OnceLock::new();
static DEBUG: AtomicBool = AtomicBool::new(false);
static SECRET: Mutex<String> = Mutex::new(String::new());
/// What was said before [`start`]: written then, with the time it was
/// said. (An unfinished update that is settled before the server binds,
/// what a candidate said while it was on trial.)
static EARLY: Mutex<Vec<(String, Level, String)>> = Mutex::new(Vec::new());
const EARLY_LINES: usize = 200;

/// Write the log in `config_dir` from now on (the first call decides the
/// directory: a process has one). `token` is what no line may hold; a
/// later call — the server started again — says the one of now.
///
/// Not before the process owns the config directory: a start that is
/// refused, and a candidate on trial, change nothing (BT-006 FR-16).
pub fn start(config_dir: &Path, token: &str) {
    *SECRET.lock().unwrap_or_else(|e| e.into_inner()) = token.to_string();
    if LOG.get().is_none() {
        if let Ok(log) = Log::start(config_dir.to_path_buf(), MAX_BYTES) {
            let mut early = EARLY.lock().unwrap_or_else(|e| e.into_inner());
            for (time, level, text) in early.drain(..) {
                log.line_at(&time, level, &without_secret(&text, token));
            }
            let _ = LOG.set(log);
        }
    }
}

/// Whether the log gets the debug lines (Developer mode).
pub fn set_debug(on: bool) {
    if DEBUG.swap(on, Ordering::AcqRel) != on {
        write(Level::Info, format_args!("log level: {}", if on { "debug (Developer mode is on)" } else { "info (Developer mode is off)" }));
    }
}

pub fn debug_on() -> bool {
    DEBUG.load(Ordering::Acquire)
}

/// `text` as it can be shown at the most: without the token — taken out
/// first, so that no piece of it is left at the end — and cut at `max`
/// characters. For what somebody else chose (the path of a request).
pub fn clipped(text: &str, max: usize) -> String {
    without_secret(text, &SECRET.lock().unwrap_or_else(|e| e.into_inner())).chars().take(max).collect()
}

/// Put a line into the log, and nowhere else. (For a line that is printed
/// as well: [`log_info!`], [`log_warn!`].)
pub fn write(level: Level, text: impl Display) {
    if level == Level::Debug && !debug_on() {
        return;
    }
    let Some(log) = LOG.get() else {
        if level == Level::Debug {
            // (Steps before the start of the service would only push out
            // what is worth keeping.)
            return;
        }
        // (Held for the whole look: `start` empties the list and sets the
        // log under the same lock, so no line falls between the two.)
        let mut early = EARLY.lock().unwrap_or_else(|e| e.into_inner());
        if LOG.get().is_none() {
            if early.len() < EARLY_LINES {
                early.push((crate::coordinator::now_rfc3339(), level, text.to_string()));
            }
            return;
        }
        drop(early);
        return write(level, text);
    };
    let text = without_secret(&text.to_string(), &SECRET.lock().unwrap_or_else(|e| e.into_inner()));
    log.line(level, &text);
}

/// Wait — for a moment at the most — until what was said is in the file.
/// BLOCKS: for the end of the process, and for a test.
pub fn flush() {
    if let Some(log) = LOG.get() {
        log.flush();
    }
}

/// Print a line (standard output) and put it into the log.
#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {{
        let line = format!($($arg)*);
        println!("{line}");
        $crate::applog::write($crate::applog::Level::Info, &line);
    }};
}

/// Print a line that says that something is wrong (standard error) and
/// put it into the log.
#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {{
        let line = format!($($arg)*);
        eprintln!("{line}");
        $crate::applog::write($crate::applog::Level::Warn, &line);
    }};
}

/// Put a line into the log while Developer mode is on. When it is off the
/// arguments are not looked at: one atomic load.
#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        if $crate::applog::debug_on() {
            $crate::applog::write($crate::applog::Level::Debug, format_args!($($arg)*));
        }
    };
}

/// The switch is one for the process, and unit tests share a process: a
/// test that turns it holds this meanwhile.
#[cfg(test)]
pub(crate) fn switch_for_tests() -> std::sync::MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Dir {
            let dir = std::env::temp_dir().join(format!("bt-applog-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }
        fn text(&self) -> String {
            std::fs::read_to_string(file(&self.0)).unwrap_or_default()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_line_is_a_time_a_level_and_one_line_of_text() {
        assert_eq!(format_line("T", Level::Info, "listening"), "T\tINFO\tlistening\n");
        assert_eq!(format_line("T", Level::Debug, "a\r\nT\tWARN\tforged\x1b[2J"), "T\tDEBUG\ta  T WARN forged [2J\n");
        // One line cannot fill the file.
        assert_eq!(format_line("T", Level::Info, &"長".repeat(300_000)), format!("T\tINFO\t{}\n", "長".repeat(MAX_TEXT)));
    }

    #[test]
    fn the_token_is_taken_out_of_a_line_as_it_is_and_percent_encoded() {
        let token = "s3cret/token+0123";
        assert_eq!(without_secret(&format!("GET /?token={token} x"), token), "GET /?token=<redacted> x");
        assert_eq!(without_secret("GET /?token=s3cret%2Ftoken%2B0123 x", token), "GET /?token=<redacted> x");
        // One so short that it is part of every word is left alone.
        assert_eq!(without_secret("listening", "t"), "listening");
        assert_eq!(without_secret("listening", ""), "listening");
    }

    #[test]
    fn lines_reach_the_file_in_order_and_a_full_file_is_put_aside() {
        let dir = Dir::new();
        let log = Log::start(dir.0.clone(), 300).unwrap();
        for n in 0..3 {
            log.line(Level::Info, &format!("first {n}"));
        }
        log.flush();
        let first = dir.text();
        assert_eq!(first.lines().map(|l| l.rsplit('\t').next().unwrap()).collect::<Vec<_>>(), ["first 0", "first 1", "first 2"]);
        assert!(!earlier_file(&dir.0).exists());
        // The next ones do not fit any more.
        log.line(Level::Warn, &"x".repeat(200));
        log.flush();
        assert_eq!(std::fs::read_to_string(earlier_file(&dir.0)).unwrap(), first);
        assert_eq!(dir.text().lines().count(), 1);
        // Again: the one put aside is replaced, not added to.
        log.line(Level::Warn, &"y".repeat(200));
        log.flush();
        assert!(std::fs::read_to_string(earlier_file(&dir.0)).unwrap().contains("xxx"));
        assert!(dir.text().contains("yyy"));
        assert_eq!(std::fs::read_dir(super::dir(&dir.0)).unwrap().count(), 2);
    }

    #[test]
    fn a_log_that_cannot_be_written_stops_nobody_and_goes_on_when_it_can() {
        let dir = Dir::new();
        // A file where the directory should be.
        std::fs::write(super::dir(&dir.0), b"in the way").unwrap();
        let log = Log::start(dir.0.clone(), MAX_BYTES).unwrap();
        for _ in 0..5 {
            log.line(Level::Info, "lost");
            log.flush();
        }
        std::fs::remove_file(super::dir(&dir.0)).unwrap();
        log.line(Level::Info, "kept");
        log.flush();
        assert!(dir.text().ends_with("\tINFO\tkept\n") && !dir.text().contains("lost"));
        assert!(dir.text().contains("\tWARN\tlog: 5 lines before this one could not be written\n"), "{}", dir.text());
        log.line(Level::Info, "said once");
        log.flush();
        assert_eq!(dir.text().matches("could not be written").count(), 1);
    }

    /// A program that has the file open can keep it from being put aside
    /// (Windows): the lines go on into the same file, up to twice its size.
    #[test]
    fn a_file_that_cannot_be_put_aside_is_written_on_up_to_a_limit() {
        let dir = Dir::new();
        // (Something that no file can be renamed over.)
        std::fs::create_dir_all(earlier_file(&dir.0).join("in the way")).unwrap();
        append(&dir.0, &"a".repeat(90), 100).unwrap();
        append(&dir.0, &"b".repeat(90), 100).unwrap();
        assert!(append(&dir.0, &"c".repeat(90), 100).is_err());
        assert_eq!(dir.text(), "a".repeat(90) + &"b".repeat(90));
    }

    /// The one test of the switch and the log of the process itself (other
    /// tests may say lines too: only this one's are looked at).
    #[test]
    fn what_is_said_early_is_kept_and_debug_lines_come_only_in_developer_mode() {
        let _switch = switch_for_tests();
        let dir = Dir::new();
        let token = "0123456789abcdef";
        let mark = uuid::Uuid::new_v4().simple().to_string();
        set_debug(true);
        crate::log_debug!("{mark} too early");
        write(Level::Info, format_args!("{mark} early, with {token}"));
        start(&dir.0, token);
        set_debug(false);
        crate::log_debug!("{mark} not said");
        set_debug(true);
        crate::log_debug!("{mark} step");
        set_debug(false);
        crate::log_debug!("{mark} not said either");
        crate::log_warn!("{mark} wrong");
        flush();
        let text = dir.text();
        let said: Vec<&str> = text.lines().filter(|line| line.contains(&mark)).map(|line| line.split_once('\t').unwrap().1).collect();
        assert_eq!(said, [format!("INFO\t{mark} early, with <redacted>"), format!("DEBUG\t{mark} step"), format!("WARN\t{mark} wrong")]);
        // (Cut after the token is out: no piece of it is left.)
        assert_eq!(clipped(&format!("/{token}/x"), 6), "/<reda");
        assert!(text.contains("log level: debug (Developer mode is on)") && text.contains("log level: info (Developer mode is off)"));
    }

    #[test]
    fn the_end_of_the_log_is_whole_lines_of_both_files() {
        let dir = Dir::new();
        assert_eq!(tail(&dir.0, 100), Vec::<String>::new());
        std::fs::create_dir_all(super::dir(&dir.0)).unwrap();
        std::fs::write(earlier_file(&dir.0), "old one\nold two\n").unwrap();
        std::fs::write(file(&dir.0), "new one\nnew two\n").unwrap();
        assert_eq!(tail(&dir.0, 1000), ["old one", "old two", "new one", "new two"]);
        // 16 bytes are the new file; what is left of the old one starts
        // in the middle of a line.
        assert_eq!(tail(&dir.0, 16), ["new one", "new two"]);
        assert_eq!(tail(&dir.0, 27), ["old two", "new one", "new two"]);
        assert_eq!(tail(&dir.0, 12), ["new two"]);
    }

    #[cfg(unix)]
    #[test]
    fn the_log_is_its_owners_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new();
        append(&dir.0, "line\n", MAX_BYTES).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&super::dir(&dir.0)), mode(&file(&dir.0))), (0o700, 0o600));
    }
}
