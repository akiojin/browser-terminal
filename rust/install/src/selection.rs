//! The selection record (BT-001 FR-5, FR-6): the file `selection` in the
//! install directory. It names the slot to start (`confirmed`) and the slot
//! that was confirmed before it (`previous`).
//!
//! # Format
//!
//! Exactly two lines, each ended by a line feed: the confirmed slot, then
//! the previous slot. Without a previous generation the second line is
//! empty:
//!
//! ```text
//! a\nb\n      confirmed a, previous b
//! a\n\n       confirmed a, no previous
//! ```
//!
//! Anything else is malformed and is an error — nothing is trimmed, nothing
//! is guessed. The final line feed is part of the format: a record cut
//! short is not a record.
//!
//! # Replacing it (spike S3)
//!
//! [`write`] puts the whole content in a temporary file in the same
//! directory, flushes it to disk, and renames it over `selection` (on
//! Windows with POSIX semantics, so an open reader does not block the
//! rename). The existing record is never opened for writing. A rename that
//! is still refused when the retry budget is used up is a normal result:
//! the old record is intact, the update is simply not committed.
//!
//! # Reading it
//!
//! A reader gets the old record or the new one, never a mixture. On Windows
//! there is one more thing it can meet: while a rename is in progress the
//! name can be absent for a few milliseconds (measured: about once in
//! 35,000 renames). [`read`] therefore reads again when the file is not
//! found, on the same schedule as for a sharing violation; a record that is
//! really missing is reported after that budget (about 1.3 s). Every reader
//! of the record must go through [`read`]; [`read_once`] is one bare
//! observation, for diagnostics and tests.

use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

/// The record's file name.
pub const FILE_NAME: &str = "selection";
/// A writer's temporary file is `selection.tmp.<pid>`.
pub const TEMP_PREFIX: &str = "selection.tmp.";

/// The wait before retry n, in milliseconds.
pub const BACKOFF_MS: [u64; 10] = [20, 40, 80, 160, 250, 250, 250, 250, 250, 250];
/// A read retries 8 times: 1300 ms in total.
pub const READ_RETRIES: usize = 8;
/// A write retries its rename 10 times: 1800 ms in total.
pub const WRITE_RETRIES: usize = 10;

/// One of the three fixed slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Slot {
    A,
    B,
    C,
}

impl Slot {
    pub const ALL: [Slot; 3] = [Slot::A, Slot::B, Slot::C];

    pub fn name(self) -> &'static str {
        match self {
            Slot::A => "a",
            Slot::B => "b",
            Slot::C => "c",
        }
    }

    /// Exactly `a`, `b` or `c`.
    pub fn from_name(name: &str) -> Option<Slot> {
        Slot::ALL.into_iter().find(|s| s.name() == name)
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A valid record. `previous` is never the confirmed slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Selection {
    confirmed: Slot,
    previous: Option<Slot>,
}

/// Why bytes are not a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Malformed {
    /// No bytes at all.
    Empty,
    NotUtf8,
    /// The last line has no line feed: the record was cut short.
    Unterminated,
    /// Not exactly two lines.
    LineCount(usize),
    /// A line that is not `a`, `b` or `c` (or, for the second, empty).
    UnknownSlot,
    /// Confirmed and previous name the same slot.
    SameSlot,
}

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Malformed::Empty => f.write_str("empty"),
            Malformed::NotUtf8 => f.write_str("not-utf8"),
            Malformed::Unterminated => f.write_str("unterminated"),
            Malformed::LineCount(n) => write!(f, "line-count={n}"),
            Malformed::UnknownSlot => f.write_str("unknown-slot"),
            Malformed::SameSlot => f.write_str("confirmed-equals-previous"),
        }
    }
}

impl Selection {
    pub fn new(confirmed: Slot, previous: Option<Slot>) -> Result<Selection, Malformed> {
        if previous == Some(confirmed) {
            return Err(Malformed::SameSlot);
        }
        Ok(Selection { confirmed, previous })
    }

    pub fn confirmed(&self) -> Slot {
        self.confirmed
    }

    pub fn previous(&self) -> Option<Slot> {
        self.previous
    }

    /// The slots a candidate may be written to: those the record names
    /// neither as confirmed nor as previous (BT-001 FR-5 (3)).
    pub fn free_slots(&self) -> Vec<Slot> {
        Slot::ALL.into_iter().filter(|s| *s != self.confirmed && Some(*s) != self.previous).collect()
    }

    /// The record after `candidate` has been confirmed: it becomes the
    /// confirmed slot and the slot confirmed until now becomes the previous
    /// one. `None` unless `candidate` is a free slot — a candidate is never
    /// written over a slot the record names.
    pub fn committed(&self, candidate: Slot) -> Option<Selection> {
        self.free_slots()
            .contains(&candidate)
            .then_some(Selection { confirmed: candidate, previous: Some(self.confirmed) })
    }

    /// The record after a manual rollback: the two entries swapped
    /// (BT-002 FR-42). `None` without a previous generation.
    pub fn rolled_back(&self) -> Option<Selection> {
        self.previous.map(|p| Selection { confirmed: p, previous: Some(self.confirmed) })
    }

    /// The record's bytes.
    pub fn encode(&self) -> String {
        format!("{}\n{}\n", self.confirmed, self.previous.map(Slot::name).unwrap_or(""))
    }
}

impl fmt::Display for Selection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.confirmed, self.previous.map(Slot::name).unwrap_or("-"))
    }
}

/// Strict parse; see the module documentation for the format.
pub fn parse(bytes: &[u8]) -> Result<Selection, Malformed> {
    if bytes.is_empty() {
        return Err(Malformed::Empty);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| Malformed::NotUtf8)?;
    let body = text.strip_suffix('\n').ok_or(Malformed::Unterminated)?;
    let lines: Vec<&str> = body.split('\n').collect();
    if lines.len() != 2 {
        return Err(Malformed::LineCount(lines.len()));
    }
    let confirmed = Slot::from_name(lines[0]).ok_or(Malformed::UnknownSlot)?;
    let previous = match lines[1] {
        "" => None,
        name => Some(Slot::from_name(name).ok_or(Malformed::UnknownSlot)?),
    };
    Selection::new(confirmed, previous)
}

#[derive(Debug)]
pub enum ReadError {
    /// There is no record (after the re-reads).
    NoRecord,
    Malformed(Malformed),
    /// The file could not be read (after the retries).
    Io(io::Error),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::NoRecord => f.write_str("no-record"),
            ReadError::Malformed(why) => write!(f, "malformed:{why}"),
            ReadError::Io(e) => write!(f, "io:os_error={}", e.raw_os_error().unwrap_or(-1)),
        }
    }
}

/// Read the record, with the retry budget.
pub fn read(dir: &Path) -> Result<Selection, ReadError> {
    read_with(dir, &BACKOFF_MS[..READ_RETRIES]).0
}

/// One bare observation, without any retry. While a commit is in progress
/// this can report `NoRecord` for a record that exists (Windows).
pub fn read_once(dir: &Path) -> Result<Selection, ReadError> {
    read_with(dir, &[]).0
}

/// Whether a failed open is worth another try. Windows: the name can be
/// absent during a rename, and a third party can hold the file (5, 32, 33).
/// Elsewhere a rename is atomic for lookups and none of this applies.
fn worth_another_read(e: &io::Error) -> bool {
    cfg!(windows) && (e.kind() == io::ErrorKind::NotFound || matches!(e.raw_os_error(), Some(5 | 32 | 33)))
}

fn read_with(dir: &Path, waits_ms: &[u64]) -> (Result<Selection, ReadError>, usize) {
    let mut used = 0;
    loop {
        match fs::read(dir.join(FILE_NAME)) {
            Ok(bytes) => return (parse(&bytes).map_err(ReadError::Malformed), used),
            Err(e) if used < waits_ms.len() && worth_another_read(&e) => {
                sleep(Duration::from_millis(waits_ms[used]));
                used += 1;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (Err(ReadError::NoRecord), used),
            Err(e) => return (Err(ReadError::Io(e)), used),
        }
    }
}

/// A write that did not commit. The record on disk is what it was.
#[derive(Debug)]
pub enum WriteError {
    /// The temporary file could not be written or flushed.
    Stage(io::Error),
    /// The rename was refused, and still refused when the budget was used
    /// up (or refused for a reason that is not worth a retry).
    Rename { error: io::Error, retries: usize, waited: Duration },
    #[cfg(test)]
    Interrupted,
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::Stage(e) => write!(f, "stage os_error={}", e.raw_os_error().unwrap_or(-1)),
            WriteError::Rename { error, retries, waited } => write!(
                f,
                "rename os_error={} retries={retries} waited_ms={}",
                error.raw_os_error().unwrap_or(-1),
                waited.as_millis()
            ),
            #[cfg(test)]
            WriteError::Interrupted => f.write_str("interrupted"),
        }
    }
}

/// A committed write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    /// How many times the rename had to be retried.
    pub retries: usize,
    /// Whether the rename itself is known to be on disk. The record IS
    /// replaced either way — every reader sees the new one — and its
    /// content was flushed before the rename; `false` means that a power
    /// loss right now could still bring the old record back. Unix: the
    /// directory was synced. Windows: only the classic rename can ask for
    /// this (`WRITE_THROUGH`); the POSIX-semantics rename cannot, so there
    /// it is `false`. A caller that must not go on before the commit is
    /// durable (BT-002 FR-29, FR-39) checks this.
    pub durable: bool,
}

/// The points at which a writer can be cut off (tests stop there and leave
/// everything as a killed process would).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    TempCreated,
    TempWritten,
    TempFlushed,
    Renamed,
}

/// One writer at a time per process: the temporary file is named by pid.
static WRITING: Mutex<()> = Mutex::new(());

/// Replace the record with `selection`. See the module documentation.
pub fn write(dir: &Path, selection: &Selection) -> Result<Written, WriteError> {
    write_with(dir, selection, &BACKOFF_MS[..WRITE_RETRIES], None)
}

fn write_with(dir: &Path, selection: &Selection, waits_ms: &[u64], stop_at: Option<Stage>) -> Result<Written, WriteError> {
    let _one_writer = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let target = dir.join(FILE_NAME);
    let tmp = dir.join(format!("{TEMP_PREFIX}{}", std::process::id()));
    match stage_temp(&tmp, selection, stop_at) {
        Ok(true) => {}
        Ok(false) => return Err(interrupted()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(WriteError::Stage(e));
        }
    }
    if stop_at == Some(Stage::TempFlushed) {
        return Err(interrupted());
    }
    let started = Instant::now();
    let mut retries = 0;
    let durable = loop {
        match rename_over(&tmp, &target) {
            Ok(durable) => break durable,
            Err(e) if retries < waits_ms.len() && worth_another_rename(&e) => {
                sleep(Duration::from_millis(waits_ms[retries]));
                retries += 1;
            }
            Err(error) => {
                let _ = fs::remove_file(&tmp);
                return Err(WriteError::Rename { error, retries, waited: started.elapsed() });
            }
        }
    };
    if stop_at == Some(Stage::Renamed) {
        return Err(interrupted());
    }
    Ok(Written { retries, durable })
}

/// The whole content into the temporary file, flushed to disk and closed.
/// `Ok(false)`: cut off at `stop_at` (tests only).
fn stage_temp(tmp: &Path, selection: &Selection, stop_at: Option<Stage>) -> io::Result<bool> {
    let mut file = fs::File::create(tmp)?;
    if stop_at == Some(Stage::TempCreated) {
        return Ok(false);
    }
    file.write_all(selection.encode().as_bytes())?;
    if stop_at == Some(Stage::TempWritten) {
        return Ok(false);
    }
    file.sync_all()?;
    Ok(true)
}

/// Only tests pass a `stop_at`.
fn interrupted() -> WriteError {
    #[cfg(test)]
    return WriteError::Interrupted;
    #[cfg(not(test))]
    unreachable!("a write is cut off only in tests")
}

/// Windows: a holder that shares nothing refuses the rename with 5, 32 or
/// 33 for as long as it holds the file. Elsewhere nothing is retried.
fn worth_another_rename(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// Rename `tmp` over `target`. `Ok(durable)`: the record is replaced;
/// `durable` says whether the rename itself is known to be on disk (see
/// [`Written::durable`]).
#[cfg(not(windows))]
fn rename_over(tmp: &Path, target: &Path) -> io::Result<bool> {
    fs::rename(tmp, target)?;
    // The rename is a change to the directory: that has to reach the disk
    // too. A directory that cannot be opened for it (no read permission)
    // or synced is not an undone rename — it is a commit of unknown
    // durability, and reported as that.
    let dir = target.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    Ok(fs::File::open(dir).and_then(|dir| dir.sync_all()).is_ok())
}

#[cfg(windows)]
fn rename_over(tmp: &Path, target: &Path) -> io::Result<bool> {
    match windows::rename_posix(tmp, target) {
        Ok(()) => Ok(false),
        // A file system without POSIX-semantics rename (not NTFS): the
        // classic replacing rename, written through. It can be refused by
        // any open handle; the retry budget is the same.
        Err(e) if matches!(e.raw_os_error(), Some(1 | 50 | 87)) => windows::rename_classic(tmp, target).map(|()| true),
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetFileInformationByHandle(file: *mut c_void, class: i32, info: *const c_void, size: u32) -> i32;
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }

    const DELETE: u32 = 0x0001_0000;
    const FILE_RENAME_INFO_EX: i32 = 22;
    const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x1;
    const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x2;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    /// `SetFileInformationByHandle(FileRenameInfoEx)` with
    /// `REPLACE_IF_EXISTS | POSIX_SEMANTICS` on a DELETE handle to `tmp`.
    ///
    /// `FILE_RENAME_INFO` is: flags (4 bytes, padded to a pointer), the root
    /// directory handle (null: the name is a full path), the name's length
    /// in bytes (4 bytes), then the name.
    pub fn rename_posix(tmp: &Path, target: &Path) -> io::Result<()> {
        let file = std::fs::OpenOptions::new().access_mode(DELETE).share_mode(7).open(tmp)?;
        let name: Vec<u16> = std::path::absolute(target)?.as_os_str().encode_wide().collect();
        let pointer = std::mem::size_of::<usize>();
        let (length_at, name_at) = (2 * pointer, 2 * pointer + 4);
        let name_bytes = name.len() * 2;
        // u64 elements: the buffer is aligned for the handle field. Room
        // for the name's terminating NUL is included and stays zero.
        let mut buffer = vec![0u64; (name_at + name_bytes + 2).div_ceil(8)];
        let size = (buffer.len() * 8) as u32;
        let base = buffer.as_mut_ptr() as *mut u8;
        // SAFETY: every write is inside `buffer` (see its length above);
        // the handle is open for the duration of the call.
        unsafe {
            (base as *mut u32).write(FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS);
            (base.add(length_at) as *mut u32).write_unaligned(name_bytes as u32);
            std::ptr::copy_nonoverlapping(name.as_ptr() as *const u8, base.add(name_at), name_bytes);
            if SetFileInformationByHandle(file.as_raw_handle() as *mut c_void, FILE_RENAME_INFO_EX, base as *const c_void, size) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)`.
    pub fn rename_classic(tmp: &Path, target: &Path) -> io::Result<()> {
        let wide = |p: &Path| p.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<u16>>();
        let (from, to) = (wide(tmp), wide(target));
        // SAFETY: both are NUL-terminated and live across the call.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Whether `name` is a writer's temporary file: `selection.tmp.<digits>`.
fn is_temp_name(name: &str) -> bool {
    name.strip_prefix(TEMP_PREFIX).is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

/// Remove the temporary files that interrupted writers left in `dir`, and
/// return the ones removed. The launcher never does this (it writes
/// nothing but its log); the product does it when it starts.
///
/// Only files last modified at least `min_age` ago are removed: a younger
/// one may belong to a writer that is about to rename it. A write takes
/// milliseconds and gives up after 1.8 s, so a minute is ample.
pub fn sweep_temp_files(dir: &Path, min_age: Duration) -> io::Result<Vec<PathBuf>> {
    let now = SystemTime::now();
    let mut removed = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_name().to_str().is_some_and(is_temp_name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        // A modification time in the future gives no age: leave the file.
        let old_enough = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age >= min_age);
        if meta.is_file() && old_enough && fs::remove_file(entry.path()).is_ok() {
            removed.push(entry.path());
        }
    }
    removed.sort();
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A fresh directory (with non-ASCII in its name), removed on drop.
    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Dir {
            static N: AtomicUsize = AtomicUsize::new(0);
            let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
            let name = format!("bt-選択-{}-{}-{nanos}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
            let path = std::env::temp_dir().join(name);
            fs::create_dir_all(&path).unwrap();
            Dir(path)
        }

        fn files(&self) -> Vec<String> {
            let mut names: Vec<String> =
                fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        }

        fn record_bytes(&self) -> Vec<u8> {
            fs::read(self.0.join(FILE_NAME)).unwrap()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sel(confirmed: Slot, previous: Option<Slot>) -> Selection {
        Selection::new(confirmed, previous).unwrap()
    }

    const AB: (Slot, Option<Slot>) = (Slot::A, Some(Slot::B));
    const CA: (Slot, Option<Slot>) = (Slot::C, Some(Slot::A));

    // ---- the format ----

    #[test]
    fn every_valid_record_round_trips() {
        let mut seen = 0;
        for confirmed in Slot::ALL {
            for previous in [None, Some(Slot::A), Some(Slot::B), Some(Slot::C)] {
                let Ok(s) = Selection::new(confirmed, previous) else {
                    assert_eq!(previous, Some(confirmed));
                    continue;
                };
                assert_eq!(parse(s.encode().as_bytes()), Ok(s));
                seen += 1;
            }
        }
        assert_eq!(seen, 9);
        assert_eq!(sel(Slot::A, Some(Slot::B)).encode(), "a\nb\n");
        assert_eq!(sel(Slot::C, None).encode(), "c\n\n");
    }

    #[test]
    fn malformed_bytes_are_errors_not_guesses() {
        let cases: &[(&[u8], Malformed)] = &[
            (b"", Malformed::Empty),
            // No line feed at the end: cut short.
            (b"a", Malformed::Unterminated),
            (b"a\nb", Malformed::Unterminated),
            (b"a\n\nb", Malformed::Unterminated),
            // One line, three lines, four lines.
            (b"a\n", Malformed::LineCount(1)),
            (b"\n", Malformed::LineCount(1)),
            (b"a\nb\nc\n", Malformed::LineCount(3)),
            (b"a\nb\n\n", Malformed::LineCount(3)),
            (b"a\n\n\n", Malformed::LineCount(3)),
            (b"a\nb\n\n\n", Malformed::LineCount(4)),
            // Unknown slot names — including near misses nothing trims.
            (b"x\nb\n", Malformed::UnknownSlot),
            (b"a\nz\n", Malformed::UnknownSlot),
            (b"A\nb\n", Malformed::UnknownSlot),
            (b"a \nb\n", Malformed::UnknownSlot),
            (b" a\nb\n", Malformed::UnknownSlot),
            (b"a\r\nb\r\n", Malformed::UnknownSlot),
            (b"a\n-\n", Malformed::UnknownSlot),
            (b"a\nnone\n", Malformed::UnknownSlot),
            (b"\nb\n", Malformed::UnknownSlot),
            (b"\n\n", Malformed::UnknownSlot),
            (b"ab\n\n", Malformed::UnknownSlot),
            (b"\xef\xbb\xbfa\nb\n", Malformed::UnknownSlot),
            (b"a\nb\0\n", Malformed::UnknownSlot),
            (b"a\na\n", Malformed::SameSlot),
            (b"c\nc\n", Malformed::SameSlot),
            (b"\xff\xfe\x80\n", Malformed::NotUtf8),
            (b"a\n\xffb\n", Malformed::NotUtf8),
        ];
        for (bytes, why) in cases {
            assert_eq!(parse(bytes), Err(*why), "{:?}", String::from_utf8_lossy(bytes));
        }
    }

    #[test]
    fn a_record_never_names_one_slot_twice() {
        for slot in Slot::ALL {
            assert_eq!(Selection::new(slot, Some(slot)), Err(Malformed::SameSlot));
        }
    }

    // ---- the slot invariants (BT-001 FR-5) ----

    #[test]
    fn a_candidate_goes_only_to_a_slot_the_record_does_not_name() {
        assert_eq!(sel(Slot::A, Some(Slot::B)).free_slots(), [Slot::C]);
        assert_eq!(sel(Slot::C, Some(Slot::A)).free_slots(), [Slot::B]);
        assert_eq!(sel(Slot::B, None).free_slots(), [Slot::A, Slot::C]);
        for confirmed in Slot::ALL {
            for previous in [None, Some(Slot::A), Some(Slot::B), Some(Slot::C)] {
                let Ok(s) = Selection::new(confirmed, previous) else { continue };
                for candidate in Slot::ALL {
                    let free = candidate != confirmed && Some(candidate) != previous;
                    match s.committed(candidate) {
                        // Committing makes the candidate confirmed and what
                        // was confirmed the previous generation.
                        Some(next) => {
                            assert!(free);
                            assert_eq!((next.confirmed(), next.previous()), (candidate, Some(confirmed)));
                        }
                        None => assert!(!free, "{s} + {candidate}"),
                    }
                }
            }
        }
    }

    #[test]
    fn three_updates_in_a_row_cycle_through_the_slots() {
        let mut s = sel(Slot::A, None);
        let mut history = vec![s.to_string()];
        for _ in 0..4 {
            let candidate = s.free_slots()[0];
            s = s.committed(candidate).unwrap();
            history.push(s.to_string());
        }
        assert_eq!(history, ["a/-", "b/a", "c/b", "a/c", "b/a"]);
    }

    #[test]
    fn a_rollback_swaps_the_two_entries() {
        assert_eq!(sel(Slot::A, Some(Slot::B)).rolled_back(), Some(sel(Slot::B, Some(Slot::A))));
        assert_eq!(sel(Slot::A, None).rolled_back(), None);
        let s = sel(Slot::C, Some(Slot::A));
        assert_eq!(s.rolled_back().unwrap().rolled_back(), Some(s));
    }

    // ---- reading and writing ----

    #[test]
    fn a_written_record_reads_back() {
        let dir = Dir::new();
        for (confirmed, previous) in [AB, CA, (Slot::B, None)] {
            let s = sel(confirmed, previous);
            assert_eq!(write(&dir.0, &s).unwrap(), Written { retries: 0, durable: cfg!(unix) });
            assert_eq!(read(&dir.0).unwrap(), s);
            assert_eq!(dir.record_bytes(), s.encode().as_bytes());
            // Nothing but the record is left behind.
            assert_eq!(dir.files(), [FILE_NAME]);
        }
    }

    /// Unix: the directory can be written to but not opened for reading,
    /// so the rename cannot be synced. The record is replaced — and the
    /// write says that it does not know whether that is on disk yet.
    #[cfg(unix)]
    #[test]
    fn a_rename_that_cannot_be_synced_is_a_commit_reported_as_not_durable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new();
        assert!(write(&dir.0, &sel(Slot::A, Some(Slot::B))).unwrap().durable);
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o300)).unwrap();
        // Root opens anything; then there is nothing to observe here.
        let unreadable = fs::File::open(&dir.0).is_err();
        let written = write(&dir.0, &sel(Slot::C, Some(Slot::A)));
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(written.unwrap(), Written { retries: 0, durable: !unreadable });
        assert_eq!(read(&dir.0).unwrap(), sel(Slot::C, Some(Slot::A)));
        assert_eq!(dir.files(), [FILE_NAME]);
    }

    #[test]
    fn a_malformed_record_on_disk_is_reported_as_malformed() {
        let dir = Dir::new();
        fs::write(dir.0.join(FILE_NAME), b"a\nb").unwrap();
        assert!(matches!(read(&dir.0), Err(ReadError::Malformed(Malformed::Unterminated))));
        assert_eq!(read(&dir.0).unwrap_err().to_string(), "malformed:unterminated");
        // Reading changes nothing.
        assert_eq!(dir.record_bytes(), b"a\nb");
        assert_eq!(dir.files(), [FILE_NAME]);
    }

    #[test]
    fn a_missing_record_is_no_record() {
        let dir = Dir::new();
        assert!(matches!(read_once(&dir.0), Err(ReadError::NoRecord)));
        let started = Instant::now();
        assert!(matches!(read(&dir.0), Err(ReadError::NoRecord)));
        // Windows re-reads a missing record for the whole budget before
        // saying so; elsewhere the answer is immediate.
        if cfg!(windows) {
            assert!(started.elapsed() >= Duration::from_millis(1300), "{:?}", started.elapsed());
        } else {
            assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
        }
        assert!(dir.files().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_record_that_appears_during_the_re_reads_is_read() {
        let dir = Dir::new();
        let path = dir.0.clone();
        let writer = std::thread::spawn(move || {
            sleep(Duration::from_millis(150));
            fs::write(path.join(FILE_NAME), b"c\na\n").unwrap();
        });
        let (result, retries) = read_with(&dir.0, &BACKOFF_MS[..READ_RETRIES]);
        writer.join().unwrap();
        assert_eq!(result.unwrap(), sel(Slot::C, Some(Slot::A)));
        assert!((1..READ_RETRIES).contains(&retries), "{retries}");
    }

    #[test]
    fn a_write_into_a_missing_directory_fails_at_the_staging() {
        let dir = Dir::new();
        let missing = dir.0.join("not-there");
        let err = write(&missing, &sel(Slot::A, None)).unwrap_err();
        assert!(matches!(err, WriteError::Stage(_)), "{err}");
        assert!(dir.files().is_empty());
    }

    /// A writer cut off at any stage before the rename leaves the old
    /// record (or no record) and its temporary file; cut off after the
    /// rename, the new record. Nothing in between exists.
    #[test]
    fn an_interrupted_write_leaves_the_old_record_or_the_new_one() {
        let new = sel(Slot::C, Some(Slot::A));
        for before in [None, Some(sel(Slot::A, Some(Slot::B)))] {
            for stage in [Stage::TempCreated, Stage::TempWritten, Stage::TempFlushed, Stage::Renamed] {
                let dir = Dir::new();
                if let Some(old) = &before {
                    write(&dir.0, old).unwrap();
                }
                let err = write_with(&dir.0, &new, &BACKOFF_MS, Some(stage)).unwrap_err();
                assert!(matches!(err, WriteError::Interrupted));
                let after = read_once(&dir.0).ok();
                let temp = format!("{TEMP_PREFIX}{}", std::process::id());
                if stage == Stage::Renamed {
                    assert_eq!(after, Some(new), "{stage:?}");
                    assert_eq!(dir.files(), [FILE_NAME]);
                } else {
                    assert_eq!(after, before, "{stage:?}");
                    assert!(dir.files().contains(&temp), "{stage:?}: {:?}", dir.files());
                    // The leftover is never taken for a record, and the next
                    // write is not disturbed by it.
                    assert_eq!(write(&dir.0, &new).unwrap(), Written { retries: 0, durable: cfg!(unix) });
                    assert_eq!(read(&dir.0).unwrap(), new);
                    assert_eq!(dir.files(), [FILE_NAME]);
                }
            }
        }
    }

    #[cfg(windows)]
    fn hold_exclusively(path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap()
    }

    /// The rename is refused for as long as someone holds the record
    /// without sharing it. When the budget is used up the write fails —
    /// and the record is exactly what it was.
    #[cfg(windows)]
    #[test]
    fn a_write_that_reaches_the_limit_leaves_the_old_record_intact() {
        let dir = Dir::new();
        let old = sel(Slot::A, Some(Slot::B));
        write(&dir.0, &old).unwrap();
        let held = hold_exclusively(&dir.0.join(FILE_NAME));

        let err = write(&dir.0, &sel(Slot::C, Some(Slot::A))).unwrap_err();
        let WriteError::Rename { error, retries, waited } = &err else { panic!("{err}") };
        assert_eq!(*retries, WRITE_RETRIES);
        assert!(matches!(error.raw_os_error(), Some(5 | 32 | 33)), "{error}");
        // The whole budget, and not much more (the time spent on the
        // renames themselves).
        assert!(*waited >= Duration::from_millis(1800) && *waited < Duration::from_millis(3500), "{waited:?}");
        assert!(err.to_string().starts_with("rename os_error="), "{err}");

        // A reader is refused as well while the holder is there: an error
        // after its own budget, never a guess.
        let started = Instant::now();
        let read_err = read(&dir.0).unwrap_err();
        assert!(matches!(&read_err, ReadError::Io(e) if e.raw_os_error() == Some(32)), "{read_err}");
        assert!(started.elapsed() >= Duration::from_millis(1300));

        drop(held);
        assert_eq!(read(&dir.0).unwrap(), old);
        assert_eq!(dir.record_bytes(), b"a\nb\n");
        // The failed writer cleaned up its temporary file.
        assert_eq!(dir.files(), [FILE_NAME]);
    }

    #[cfg(windows)]
    #[test]
    fn a_write_succeeds_when_the_holder_lets_go_within_the_budget() {
        let dir = Dir::new();
        write(&dir.0, &sel(Slot::A, Some(Slot::B))).unwrap();
        let held = hold_exclusively(&dir.0.join(FILE_NAME));
        // Let go a little after the writer has staged its temporary file
        // (it may first have to wait for another test's write: one writer
        // at a time per process).
        let path = dir.0.clone();
        let release = std::thread::spawn(move || {
            let temp = path.join(format!("{TEMP_PREFIX}{}", std::process::id()));
            while !temp.exists() {
                sleep(Duration::from_millis(5));
            }
            sleep(Duration::from_millis(300));
            drop(held);
        });
        let written = write(&dir.0, &sel(Slot::C, Some(Slot::A))).unwrap();
        release.join().unwrap();
        assert!((1..WRITE_RETRIES).contains(&written.retries), "{written:?}");
        assert_eq!(read(&dir.0).unwrap(), sel(Slot::C, Some(Slot::A)));
        assert_eq!(dir.files(), [FILE_NAME]);
    }

    /// A reader that keeps the record open with the usual sharing does not
    /// block the commit (the point of the POSIX-semantics rename).
    #[cfg(windows)]
    #[test]
    fn an_ordinary_open_reader_does_not_block_the_write() {
        let dir = Dir::new();
        write(&dir.0, &sel(Slot::A, Some(Slot::B))).unwrap();
        let reader = fs::File::open(dir.0.join(FILE_NAME)).unwrap();
        assert_eq!(write(&dir.0, &sel(Slot::C, Some(Slot::A))).unwrap(), Written { retries: 0, durable: cfg!(unix) });
        assert_eq!(read(&dir.0).unwrap(), sel(Slot::C, Some(Slot::A)));
        // The open handle still shows the record it opened, whole.
        let mut old = String::new();
        io::Read::read_to_string(&mut &reader, &mut old).unwrap();
        assert_eq!(old, "a\nb\n");
    }

    #[cfg(windows)]
    #[test]
    fn both_rename_paths_replace_the_record() {
        for rename in [windows::rename_posix as fn(&Path, &Path) -> io::Result<()>, windows::rename_classic] {
            let dir = Dir::new();
            let (tmp, target) = (dir.0.join("selection.tmp.1"), dir.0.join(FILE_NAME));
            fs::write(&target, b"a\nb\n").unwrap();
            fs::write(&tmp, b"c\na\n").unwrap();
            rename(&tmp, &target).unwrap();
            assert_eq!(dir.record_bytes(), b"c\na\n");
            assert_eq!(dir.files(), [FILE_NAME]);
            // Also when there is nothing to replace.
            fs::remove_file(&target).unwrap();
            fs::write(&tmp, b"b\n\n").unwrap();
            rename(&tmp, &target).unwrap();
            assert_eq!(dir.record_bytes(), b"b\n\n");
        }
    }

    /// One writer flipping the record, several readers reading as fast as
    /// they can. A bare observation is the old record, the new record, or
    /// (while a commit is in progress, Windows) "not found" — nothing else,
    /// ever. A reader that goes through `read` gets a record every time.
    #[test]
    fn concurrent_readers_see_the_old_record_the_new_record_or_nothing() {
        const FLIPS: usize = 1500;
        let dir = Dir::new();
        let states = [sel(AB.0, AB.1), sel(CA.0, CA.1)];
        write(&dir.0, &states[0]).unwrap();
        let done = Arc::new(AtomicBool::new(false));

        #[derive(Default, Debug)]
        struct Seen {
            old_or_new: usize,
            not_found: usize,
            other: Vec<String>,
        }
        let reader = |bare: bool| {
            let (path, done) = (dir.0.clone(), done.clone());
            std::thread::spawn(move || {
                let mut seen = Seen::default();
                while !done.load(Ordering::Relaxed) {
                    match if bare { read_once(&path) } else { read(&path) } {
                        Ok(s) if s == states[0] || s == states[1] => seen.old_or_new += 1,
                        Err(ReadError::NoRecord) => seen.not_found += 1,
                        Ok(s) => seen.other.push(s.to_string()),
                        Err(e) => seen.other.push(e.to_string()),
                    }
                }
                seen
            })
        };
        let bare: Vec<_> = (0..3).map(|_| reader(true)).collect();
        let careful: Vec<_> = (0..3).map(|_| reader(false)).collect();

        let mut retries = 0;
        for i in 0..FLIPS {
            retries += write(&dir.0, &states[(i + 1) % 2]).expect("every commit succeeds").retries;
        }
        done.store(true, Ordering::Relaxed);

        for handle in bare {
            let seen = handle.join().unwrap();
            assert!(seen.other.is_empty(), "a bare read saw something that is neither state: {:?}", seen.other);
            assert!(seen.old_or_new > 0);
            if !cfg!(windows) {
                assert_eq!(seen.not_found, 0, "a rename is atomic for lookups here");
            }
        }
        for handle in careful {
            let seen = handle.join().unwrap();
            assert!(seen.other.is_empty(), "{:?}", seen.other);
            assert_eq!(seen.not_found, 0, "`read` must never report a record that exists as missing");
            assert!(seen.old_or_new > 0);
        }
        // Open readers never starve the writer.
        assert_eq!(retries, 0);
        assert_eq!(read(&dir.0).unwrap(), states[FLIPS % 2]);
        assert_eq!(dir.files(), [FILE_NAME]);
    }

    // ---- the startup sweep ----

    #[test]
    fn the_sweep_removes_leftover_temporary_files_and_nothing_else() {
        let dir = Dir::new();
        write(&dir.0, &sel(Slot::A, Some(Slot::B))).unwrap();
        for name in ["selection.tmp.", "selection.tmp", "selection.tmp.-1", "selection.tmp.１", "selection"] {
            assert!(!is_temp_name(name), "{name}");
        }
        let keep = ["selection.tmp", "selection.tmp.12x", "selection.tmp.1.bak", "selection.bak", "launcher.log", "xselection.tmp.5"];
        let leftovers = ["selection.tmp.1", "selection.tmp.4242", "selection.tmp.99999999"];
        for name in keep.iter().chain(&leftovers) {
            fs::write(dir.0.join(name), b"c\n").unwrap();
        }
        // A directory with a matching name is not a file to remove.
        fs::create_dir(dir.0.join("selection.tmp.7")).unwrap();

        // Too young: a writer may be about to rename them.
        assert!(sweep_temp_files(&dir.0, Duration::from_secs(60)).unwrap().is_empty());
        assert_eq!(dir.files().len(), keep.len() + leftovers.len() + 2);

        let removed = sweep_temp_files(&dir.0, Duration::ZERO).unwrap();
        let removed: Vec<String> = removed.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(removed, leftovers);
        let mut expected: Vec<String> = keep.iter().map(|s| s.to_string()).collect();
        expected.extend([FILE_NAME.to_string(), "selection.tmp.7".to_string()]);
        expected.sort();
        assert_eq!(dir.files(), expected);
        // The record itself is untouched, and a second sweep finds nothing.
        assert_eq!(dir.record_bytes(), b"a\nb\n");
        assert!(sweep_temp_files(&dir.0, Duration::ZERO).unwrap().is_empty());
    }

    #[test]
    fn the_sweep_of_a_missing_directory_is_an_error_and_of_an_empty_one_is_nothing() {
        let dir = Dir::new();
        assert!(sweep_temp_files(&dir.0, Duration::ZERO).unwrap().is_empty());
        assert!(sweep_temp_files(&dir.0.join("gone"), Duration::ZERO).is_err());
    }

    #[test]
    fn errors_have_stable_texts() {
        assert_eq!(ReadError::NoRecord.to_string(), "no-record");
        assert_eq!(ReadError::Malformed(Malformed::LineCount(3)).to_string(), "malformed:line-count=3");
        assert_eq!(ReadError::Malformed(Malformed::SameSlot).to_string(), "malformed:confirmed-equals-previous");
        let io = ReadError::Io(io::Error::from_raw_os_error(32));
        assert_eq!(io.to_string(), "io:os_error=32");
    }
}
