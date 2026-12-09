//! The store, split (BT-003 FR-43..FR-48; Issue #124): an index and one
//! history file per session, next to the `sessions.json` of format 1.
//!
//! ```text
//! <config>/sessions.json          format 1 — read once, never written again
//! <config>/sessions.index.json    who the open tabs and the past sessions are
//! <config>/history/open-<id>.log  an open tab's history, as bytes
//! <config>/history/past-<id>.log  a past session's history
//! ```
//!
//! Format 1 is one JSON file with every history in it as base64. A save
//! writes all of it again — 0.74 s for 100 MB, about once a second while
//! anything prints — and a start decodes all of it before it can say which
//! tabs there are. Here a save appends what a session has put out since
//! the save before and writes the index, which is small; a start reads the
//! index and the histories as the bytes they are.
//!
//! # A history file
//!
//! Sixteen bytes of header — the magic, and the *stream offset* of the
//! first byte that follows, little endian — and then the history. A
//! session's stream is everything it ever put out; its history is a piece
//! of it, `start..end` in stream offsets, of which the file holds
//! `origin..origin + len`. A save appends when what it brings starts where
//! the file ends, and writes the file anew (to a temporary name, then
//! renamed) when it does not, or when more of the file lies in front of
//! `start` than behind it.
//!
//! The index is written after the files, each of them flushed. A crash in
//! between leaves files that hold more than the index says, never less:
//! what a file holds behind the index's `end` is output that was saved,
//! and it is used; a file written anew begins at or behind the index's
//! `start`, and is used from its own first byte.
//!
//! # Format 1
//!
//! `sessions.json` is read when there is no index — the first start of a
//! version that knows this layout — and what it holds is written out in
//! the new layout at once. It stays where it is, as it is: a version that
//! only knows format 1 starts from it, with the tabs and histories of that
//! moment (owner decision of 2026-12-09). The index remembers what the
//! file looked like then; a `sessions.json` that looks different later was
//! written by such a version, is the newer of the two, and is read again.

use crate::restore::{sanitize_user_name, PastOnDisk, RestorePlan, StoredPast, StoredSession};
use crate::store::PastRecord;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// The index, next to the format 1 store at `store`.
pub fn index_path(store: &Path) -> PathBuf {
    store.with_file_name("sessions.index.json")
}

/// The directory of the history files.
pub fn history_dir(store: &Path) -> PathBuf {
    store.with_file_name("history")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The generation of the index a save replaced.
pub fn index_backup_path(store: &Path) -> PathBuf {
    with_suffix(&index_path(store), ".bak")
}

const MAGIC: &[u8; 8] = b"BTHIST1\n";
const HEADER: usize = 16;
/// The index's `version`. 3 (Issue #140): a history file holds the whole
/// history, not what memory keeps of it — a version of format 2 would
/// cut it, and so is not to read it (it does not: an index of a version
/// it does not know is set aside, with the histories).
pub const FORMAT: u32 = 3;
/// The format before, which is read as well: its files are histories
/// that begin later.
const FORMAT_BEFORE: u32 = 2;

/// What `sessions.json` looked like when it was read into this layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct V1Stamp {
    pub len: u64,
    /// Last written, in milliseconds since 1970.
    pub modified_ms: u64,
    pub sha256: String,
}

fn modified_ms(meta: &fs::Metadata) -> u64 {
    meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

impl V1Stamp {
    /// Of the file's `bytes`, as they were read, and its metadata.
    pub fn of(bytes: &[u8], meta: &fs::Metadata) -> V1Stamp {
        V1Stamp { len: bytes.len() as u64, modified_ms: modified_ms(meta), sha256: sha256_hex(bytes) }
    }

    /// Whether the file at `path` is still the one this is the stamp of.
    /// Its length and time are looked at first; the content is read only
    /// when they differ (a copy of the directory changes the time).
    pub fn still_holds(&self, path: &Path) -> bool {
        let Ok(meta) = fs::metadata(path) else { return false };
        if meta.len() != self.len {
            return false;
        }
        if modified_ms(&meta) == self.modified_ms {
            return true;
        }
        fs::read(path).is_ok_and(|bytes| sha256_hex(&bytes) == self.sha256)
    }
}

/// An earlier piece of a history: a file of its own, holding
/// `from..end` of the session's stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Piece {
    file: String,
    from: u64,
    end: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct HistoryRef {
    file: String,
    /// What the file holds is `from..end` of the session's stream (not
    /// said by an index of format 2: the file's header says it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<u64>,
    /// What a start reads of it — the history memory keeps — is
    /// `start..end`.
    start: u64,
    end: u64,
    /// Pieces of the history from before `from`, oldest first: files
    /// that what came later could not be joined to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<Piece>,
    /// The stream offset of the sequence that entered the alt screen the
    /// history ends in, if it ends in one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alt_entry: Option<u64>,
    /// The stream offset just past the ended alt-screen span the history
    /// begins with, if it is kept from such a span's entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    held_end: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct IndexSession {
    id: String,
    name: String,
    user_name: Option<String>,
    cwd: Option<String>,
    created_at: Option<String>,
    alive: bool,
    history: HistoryRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct PastRef {
    file: String,
    bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct IndexPast {
    id: String,
    name: String,
    user_name: Option<String>,
    cwd: Option<String>,
    created_at: Option<String>,
    last_active_at: Option<String>,
    closed_at: Option<String>,
    history: PastRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Index {
    version: u32,
    /// `None`: there was no `sessions.json` to read.
    migrated_from: Option<V1Stamp>,
    sessions: Vec<IndexSession>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    past_sessions: Vec<IndexPast>,
}

/// The name of the history file of the session `id`: the id itself where
/// it is a plain word, its bytes in hex where it is not (ids are read
/// from stores, and a store can hold anything).
fn file_name(kind: &str, id: &str) -> String {
    let plain = !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if plain {
        format!("{kind}-{id}.log")
    } else {
        let hex: String = id.bytes().map(|b| format!("{b:02x}")).collect();
        format!("{kind}-x{hex}.log")
    }
}

/// Room left behind a history that is read, for the marker a restore puts
/// after it: the history is not moved to make that room.
const MARKER_ROOM: usize = 1024;

/// The name of the file that holds `from..end` of the history whose
/// file is `name` (`open-<id>.log`), as an earlier piece of it.
fn piece_name(name: &str, from: u64, end: u64) -> String {
    format!("{}.{from}-{end}.log", name.strip_suffix(".log").unwrap_or(name))
}

/// The history's file and the piece, if `file` is named as one.
fn piece_of(file: &str) -> Option<(String, Piece)> {
    let stem = file.strip_suffix(".log")?;
    let (of, span) = stem.rsplit_once('.')?;
    let (from, end) = span.split_once('-')?;
    let (from, end) = (from.parse().ok()?, end.parse().ok()?);
    of.starts_with("open-").then(|| (format!("{of}.log"), Piece { file: file.to_string(), from, end }))
}

/// What a history file holds from the stream offset `start` on: the
/// offset of the first byte read (`start`, or the file's first if that
/// is later), and the bytes — read into one allocation, once. What lies
/// in front of `start` is not read, however much it is.
fn read_history_file(path: &Path, start: u64) -> io::Result<(u64, Vec<u8>)> {
    let not_one = || io::Error::new(io::ErrorKind::InvalidData, "not a history file");
    let mut file = fs::File::open(path)?;
    let mut head = [0u8; HEADER];
    file.read_exact(&mut head).map_err(|e| if e.kind() == io::ErrorKind::UnexpectedEof { not_one() } else { e })?;
    if &head[..8] != MAGIC {
        return Err(not_one());
    }
    let origin = u64::from_le_bytes(head[8..].try_into().expect("eight bytes"));
    let held = file.metadata()?.len().saturating_sub(HEADER as u64);
    let skip = start.saturating_sub(origin).min(held);
    if skip > 0 {
        file.seek(SeekFrom::Start(HEADER as u64 + skip))?;
    }
    let mut bytes = Vec::with_capacity((held - skip) as usize + MARKER_ROOM);
    file.read_to_end(&mut bytes)?;
    Ok((origin + skip, bytes))
}

/// A past session's history, from its file.
pub fn read_past_history(path: &Path) -> io::Result<Vec<u8>> {
    read_history_file(path, 0).map(|(_, bytes)| bytes)
}

/// Where an open tab's history is on disk, for the save that follows a
/// restore: what of its stream the file holds, so that only what comes
/// after it has to be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OnDisk {
    /// The stream offset of the first byte of the history that was read.
    pub start: u64,
    /// Whether a file holds it (`false`: read from format 1, or the file
    /// was not usable — everything is written).
    pub saved: bool,
    /// The history ends inside the alt screen that was entered at this
    /// stream offset.
    pub alt_entry: Option<u64>,
    /// The history begins with an alt-screen span that has ended, and
    /// this is the stream offset just past its exit.
    pub held_end: Option<u64>,
}

/// Why the index could not be used.
#[derive(Debug, Clone, PartialEq)]
pub enum IndexFailure {
    Read(String),
    Parse(String),
}

/// The index as it was read, with the histories it names.
#[derive(Debug, Clone, PartialEq)]
pub struct SplitReading {
    pub plan: RestorePlan,
    /// One per session of the plan, in its order.
    pub on_disk: Vec<OnDisk>,
    pub migrated_from: Option<V1Stamp>,
    /// History files that were named and could not be used.
    pub problems: Vec<String>,
}

fn load_index(path: &Path) -> Result<Option<Index>, IndexFailure> {
    let text = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(IndexFailure::Read(e.to_string())),
    };
    let index: Index = serde_json::from_slice(&text).map_err(|e| IndexFailure::Parse(e.to_string()))?;
    if index.version != FORMAT && index.version != FORMAT_BEFORE {
        return Err(IndexFailure::Parse(format!("version {} is not {FORMAT}", index.version)));
    }
    Ok(Some(index))
}

/// Read the index at `index` and the histories it names. Reads only.
/// `Ok(None)`: there is no index.
pub fn read_split(index: &Path, history: &Path) -> Result<Option<SplitReading>, IndexFailure> {
    let Some(index) = load_index(index)? else { return Ok(None) };
    let mut plan = RestorePlan::default();
    let mut on_disk = Vec::new();
    let mut problems = Vec::new();
    let mut seen = HashSet::new();
    for s in index.sessions {
        // (As a format 1 store is read: an id once, and no empty one.)
        if s.id.is_empty() || !seen.insert(s.id.clone()) {
            continue;
        }
        // In front of `start` lies what memory no longer keeps of the
        // history: it stays in the file, and is not read here.
        let (scrollback, disk) = match read_history_file(&history.join(&s.history.file), s.history.start) {
            Ok((start, bytes)) => {
                let end = start + bytes.len() as u64;
                // (What the file holds behind `end` was put out after the
                // index was written: where the history ends then is not
                // what the index knows.)
                let alt_entry = s.history.alt_entry.filter(|&entry| end == s.history.end && entry >= start);
                // (A span the history begins with has ended, whatever
                // came after — as long as it still begins there.)
                let held_end = s.history.held_end.filter(|&held| start == s.history.start && held > start && held <= end);
                (bytes, OnDisk { start, saved: true, alt_entry, held_end })
            }
            Err(e) => {
                if s.history.end > s.history.start || e.kind() != io::ErrorKind::NotFound {
                    problems.push(format!("{}: {e}", s.history.file));
                }
                (Vec::new(), OnDisk { start: s.history.end, saved: false, alt_entry: None, held_end: None })
            }
        };
        on_disk.push(disk);
        plan.sessions.push(StoredSession {
            id: s.id,
            name: s.name,
            user_name: s.user_name.as_deref().and_then(sanitize_user_name),
            cwd: s.cwd,
            created_at: s.created_at,
            alive: s.alive,
            scrollback,
        });
    }
    let mut seen = HashSet::new();
    for p in index.past_sessions {
        if p.id.is_empty() || !seen.insert(p.id.clone()) {
            continue;
        }
        // A past session's history is not read here: it is read when the
        // session is opened (FR-49). A start does not wait for histories
        // that nobody may ever look at again.
        let on_disk = PastOnDisk { file: history.join(&p.history.file), bytes: p.history.bytes };
        plan.past.push(StoredPast {
            id: p.id,
            name: p.name,
            user_name: p.user_name.as_deref().and_then(sanitize_user_name),
            cwd: p.cwd,
            created_at: p.created_at,
            last_active_at: p.last_active_at,
            closed_at: p.closed_at,
            scrollback: Vec::new(),
            on_disk: Some(on_disk),
        });
    }
    Ok(Some(SplitReading { plan, on_disk, migrated_from: index.migrated_from, problems }))
}

/// One open tab in a save: who it is, and what of its history the save
/// brings.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenSave {
    pub id: String,
    pub name: String,
    pub user_name: Option<String>,
    pub cwd: String,
    pub created_at: String,
    pub alive: bool,
    /// The history that is to be kept is `start..from + bytes.len()` of
    /// the session's stream…
    pub start: u64,
    /// …of which `from..` is brought along: everything behind what an
    /// earlier save brought (`from == start`: all of it).
    pub from: u64,
    pub bytes: Vec<u8>,
    pub alt_entry: Option<u64>,
    pub held_end: Option<u64>,
}

impl OpenSave {
    fn end(&self) -> u64 {
        self.from + self.bytes.len() as u64
    }

    /// `self` after `earlier`, a save of the same session that was not
    /// written: what both bring, as one. `false`: they do not join.
    ///
    /// Everything the earlier one brought is kept, also what memory has
    /// let go since (`self.start` has moved past it): the file is the
    /// whole history (Issue #140), and these bytes are nowhere else.
    pub fn take_over(&mut self, earlier: &OpenSave) -> bool {
        if self.from <= earlier.from {
            return true; // begins where the earlier one began, or before
        }
        if earlier.end() != self.from {
            return false;
        }
        let mut bytes = Vec::with_capacity(earlier.bytes.len() + self.bytes.len());
        bytes.extend_from_slice(&earlier.bytes);
        bytes.extend_from_slice(&self.bytes);
        self.bytes = bytes;
        self.from = earlier.from;
        true
    }
}

/// What one save writes.
#[derive(Debug, Default)]
pub struct Snapshot {
    pub open: Vec<OpenSave>,
    pub past: Vec<Arc<PastRecord>>,
}

impl Snapshot {
    /// This snapshot in place of `earlier`, which was not written: each
    /// session's bytes joined. Sessions whose bytes do not join are
    /// counted — the caller has to bring them whole.
    pub fn take_over(&mut self, earlier: &Snapshot) -> usize {
        let mut apart = 0;
        for open in &mut self.open {
            if let Some(before) = earlier.open.iter().find(|o| o.id == open.id) {
                if !open.take_over(before) {
                    apart += 1;
                }
            } else if open.from != 0 && open.from != open.start {
                // (A session the earlier one did not have began after
                // it: what it brings begins with its first byte.)
                apart += 1;
            }
        }
        apart
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileState {
    origin: u64,
    len: u64,
}

/// How a save went, for the stage lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Saved {
    pub appended: usize,
    pub appended_bytes: u64,
    pub rewritten: usize,
    pub rewritten_bytes: u64,
    pub index_bytes: u64,
}

/// The writing side: the disk thread's. It knows what each file holds,
/// from what it wrote and — after a start — from the files' headers.
#[derive(Debug)]
pub struct Writer {
    index: PathBuf,
    dir: PathBuf,
    files: HashMap<String, FileState>,
    /// Past sessions whose file is known to be there.
    past: HashSet<String>,
    migrated_from: Option<V1Stamp>,
    /// Files no index names any more, as of the save before: removed by
    /// the next one (the generation in `.bak` may still name them).
    doomed: HashSet<String>,
    /// Counted up whenever what a save brought did not fit what a file
    /// holds: the coordinator brings every history whole the next time.
    resync: Arc<AtomicU64>,
    /// The earlier pieces of each history, by its file's name: from the
    /// directory, once, and from what this writer set aside since.
    pieces: Option<HashMap<String, Vec<Piece>>>,
}

fn write_private(path: &Path, parts: &[&[u8]]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    for part in parts {
        file.write_all(part)?;
    }
    file.sync_all()
}

/// The directory of the histories: the owner's alone, as the files are.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(dir) {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn header(origin: u64) -> [u8; HEADER] {
    let mut out = [0u8; HEADER];
    out[..8].copy_from_slice(MAGIC);
    out[8..].copy_from_slice(&origin.to_le_bytes());
    out
}

impl Writer {
    /// For the store at `store` (the path of `sessions.json`).
    /// `migrated_from` is what the index is to say about format 1.
    pub fn new(store: &Path, migrated_from: Option<V1Stamp>, resync: Arc<AtomicU64>) -> Writer {
        Writer {
            index: index_path(store),
            dir: history_dir(store),
            files: HashMap::new(),
            past: HashSet::new(),
            migrated_from,
            doomed: HashSet::new(),
            resync,
            pieces: None,
        }
    }

    /// A writer for the same store that knows nothing of what is on disk
    /// (the files were moved away).
    pub fn fresh(&self) -> Writer {
        Writer { files: HashMap::new(), past: HashSet::new(), doomed: HashSet::new(), pieces: None, index: self.index.clone(), dir: self.dir.clone(), migrated_from: self.migrated_from.clone(), resync: self.resync.clone() }
    }

    pub fn set_migrated_from(&mut self, stamp: Option<V1Stamp>) {
        self.migrated_from = stamp;
    }

    /// What the file `name` holds, from memory or from its header.
    fn state(&mut self, name: &str) -> Option<FileState> {
        if let Some(state) = self.files.get(name) {
            return Some(*state);
        }
        let mut file = fs::File::open(self.dir.join(name)).ok()?;
        let mut head = [0u8; HEADER];
        file.read_exact(&mut head).ok()?;
        if &head[..8] != MAGIC {
            return None;
        }
        let len = file.metadata().ok()?.len().checked_sub(HEADER as u64)?;
        let state = FileState { origin: u64::from_le_bytes(head[8..].try_into().expect("eight bytes")), len };
        self.files.insert(name.to_string(), state);
        Some(state)
    }

    fn rewrite(&mut self, name: &str, origin: u64, bytes: &[u8]) -> io::Result<()> {
        let path = self.dir.join(name);
        let tmp = with_suffix(&path, ".tmp");
        // (Whatever happens to the file from here on, what memory says
        // about it is no longer known to be true.)
        self.files.remove(name);
        write_private(&tmp, &[&header(origin), bytes])?;
        fs::rename(&tmp, &path)?;
        self.files.insert(name.to_string(), FileState { origin, len: bytes.len() as u64 });
        Ok(())
    }

    /// `bytes` after the first `keep` bytes of what the file holds.
    fn append(&mut self, name: &str, state: FileState, keep: u64, bytes: &[u8]) -> io::Result<()> {
        self.files.remove(name);
        let mut file = fs::OpenOptions::new().write(true).open(self.dir.join(name))?;
        // At the end that is asked for — not wherever a write that
        // failed half-way left it.
        file.set_len(HEADER as u64 + keep)?;
        file.seek(SeekFrom::End(0))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        self.files.insert(name.to_string(), FileState { origin: state.origin, len: keep + bytes.len() as u64 });
        Ok(())
    }

    /// The earlier pieces of the history in the file `name`, oldest
    /// first: the files beside it whose names say so.
    fn pieces(&mut self, name: &str) -> Vec<Piece> {
        let dir = &self.dir;
        let pieces = self.pieces.get_or_insert_with(|| {
            let mut found: HashMap<String, Vec<Piece>> = HashMap::new();
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let file = entry.file_name().to_string_lossy().into_owned();
                if let Some((of, piece)) = piece_of(&file) {
                    found.entry(of).or_default().push(piece);
                }
            }
            for pieces in found.values_mut() {
                pieces.sort_by_key(|piece| (piece.from, piece.end));
            }
            found
        });
        pieces.get(name).cloned().unwrap_or_default()
    }

    /// The file `name` becomes an earlier piece of its history: what is
    /// to be written next cannot be joined to it.
    fn set_piece_aside(&mut self, name: &str, state: FileState) -> io::Result<()> {
        let piece = Piece { file: piece_name(name, state.origin, state.origin + state.len), from: state.origin, end: state.origin + state.len };
        self.pieces(name);
        self.files.remove(name);
        fs::rename(self.dir.join(name), self.dir.join(&piece.file))?;
        self.pieces.get_or_insert_with(HashMap::new).entry(name.to_string()).or_default().push(piece);
        Ok(())
    }

    /// One open tab's history; what the index is to say about it.
    ///
    /// The file is the whole history (Issue #140): it is appended to,
    /// and nothing is ever taken off its front. What memory keeps of the
    /// history (`open.start..`) is what the index says a start reads.
    fn save_open(&mut self, open: &OpenSave, saved: &mut Saved) -> io::Result<HistoryRef> {
        let name = file_name("open", &open.id);
        let state = self.state(&name);
        let said = |writer: &mut Writer, state: FileState, start: u64, alt_entry, held_end| HistoryRef {
            earlier: writer.pieces(&name),
            file: name.clone(),
            from: Some(state.origin),
            start: start.max(state.origin).min(state.origin + state.len),
            end: state.origin + state.len,
            alt_entry,
            held_end,
        };
        let state = match state {
            // What is brought begins inside what the file holds, or at
            // its end: the file gets what it does not have yet. (Bytes
            // the file holds behind what is brought are not the
            // history's any more: memory is what says how it ends.)
            Some(state) if state.origin <= open.from && open.from <= state.origin + state.len => {
                let (file_end, end) = (state.origin + state.len, open.end());
                if end > file_end {
                    let new = &open.bytes[(file_end - open.from) as usize..];
                    self.append(&name, state, state.len, new)?;
                    saved.appended += 1;
                    saved.appended_bytes += new.len() as u64;
                } else if end < file_end {
                    self.append(&name, state, end - state.origin, &[])?;
                }
                self.files[&name]
            }
            // It begins in front of the file and reaches its end: all
            // the file holds is in it.
            Some(state) if open.from < state.origin && open.end() >= state.origin + state.len => {
                self.rewrite(&name, open.from, &open.bytes)?;
                saved.rewritten += 1;
                saved.rewritten_bytes += open.bytes.len() as u64;
                self.files[&name]
            }
            // It begins behind the file's end, and it is all there is
            // (`from == start`): nothing will ever bridge the two. The
            // file is kept, as an earlier piece.
            Some(state) if open.from == open.start && open.from > state.origin + state.len => {
                self.set_piece_aside(&name, state)?;
                self.rewrite(&name, open.from, &open.bytes)?;
                saved.rewritten += 1;
                saved.rewritten_bytes += open.bytes.len() as u64;
                self.files[&name]
            }
            Some(state) => {
                // What was brought does not fit what the file holds:
                // the file stays as it is, and the next save is asked
                // to bring everything.
                self.resync.fetch_add(1, Ordering::AcqRel);
                return Ok(said(self, state, open.start, None, None));
            }
            // No file: what is brought is written, when it is all there
            // is — it begins where memory's history does, or in front
            // of it (more came than memory keeps, before a first save).
            None if open.from <= open.start => {
                self.rewrite(&name, open.from, &open.bytes)?;
                saved.rewritten += 1;
                saved.rewritten_bytes += open.bytes.len() as u64;
                self.files[&name]
            }
            None => {
                self.resync.fetch_add(1, Ordering::AcqRel);
                return Ok(HistoryRef { file: name.clone(), from: None, start: open.start, end: open.start, earlier: self.pieces(&name), alt_entry: None, held_end: None });
            }
        };
        Ok(said(self, state, open.start, open.alt_entry, open.held_end))
    }

    /// Write `snapshot`: the histories first, then the index.
    pub fn save(&mut self, snapshot: &Snapshot) -> io::Result<Saved> {
        create_private_dir(&self.dir)?;
        let mut saved = Saved::default();
        let mut failed: Option<io::Error> = None;
        let mut sessions = Vec::with_capacity(snapshot.open.len());
        for open in &snapshot.open {
            let history = match self.save_open(open, &mut saved) {
                Ok(history) => history,
                Err(e) => {
                    // The other sessions are still saved; this one is
                    // brought whole the next time.
                    self.resync.fetch_add(1, Ordering::AcqRel);
                    let name = file_name("open", &open.id);
                    let state = self.state(&name);
                    failed.get_or_insert(e);
                    let earlier = self.pieces(&name);
                    match state {
                        Some(state) => HistoryRef {
                            file: name,
                            from: Some(state.origin),
                            start: open.start.max(state.origin).min(state.origin + state.len),
                            end: state.origin + state.len,
                            earlier,
                            alt_entry: None,
                            held_end: None,
                        },
                        None => HistoryRef { file: name, from: None, start: open.start, end: open.start, earlier, alt_entry: None, held_end: None },
                    }
                }
            };
            sessions.push(IndexSession {
                id: open.id.clone(),
                name: open.name.clone(),
                user_name: open.user_name.clone().filter(|s| !s.is_empty()),
                cwd: Some(open.cwd.clone()).filter(|s| !s.is_empty()),
                created_at: Some(open.created_at.clone()).filter(|s| !s.is_empty()),
                alive: open.alive,
                history,
            });
        }
        let mut past_sessions = Vec::with_capacity(snapshot.past.len());
        for p in &snapshot.past {
            let name = file_name("past", &p.id);
            // A past session never changes: its file is written once. One
            // whose history is on disk is there by what the index said,
            // and is not looked at.
            let there = p.on_disk.is_some() || self.past.contains(&name) || self.state(&name).is_some_and(|s| s.len == p.scrollback.len() as u64);
            if !there {
                match self.rewrite(&name, 0, &p.scrollback) {
                    Ok(()) => {
                        saved.rewritten += 1;
                        saved.rewritten_bytes += p.scrollback.len() as u64;
                    }
                    Err(e) => {
                        failed.get_or_insert(e);
                    }
                }
            }
            if p.on_disk.is_some() || self.files.contains_key(&name) {
                self.past.insert(name.clone());
            }
            past_sessions.push(IndexPast {
                id: p.id.clone(),
                name: p.name.clone(),
                user_name: p.user_name.clone().filter(|s| !s.is_empty()),
                cwd: Some(p.cwd.clone()).filter(|s| !s.is_empty()),
                created_at: Some(p.created_at.clone()).filter(|s| !s.is_empty()),
                last_active_at: p.last_active_at.clone().filter(|s| !s.is_empty()),
                closed_at: Some(p.closed_at.clone()).filter(|s| !s.is_empty()),
                history: PastRef { file: name, bytes: p.bytes() as u64 },
            });
        }
        sync_dir(&self.dir);

        let index = Index { version: FORMAT, migrated_from: self.migrated_from.clone(), sessions, past_sessions };
        let mut text = serde_json::to_string_pretty(&index).expect("serialize the index");
        text.push('\n');
        saved.index_bytes = text.len() as u64;
        let tmp = with_suffix(&self.index, ".tmp");
        let bak = with_suffix(&self.index, ".bak");
        write_private(&tmp, &[text.as_bytes()])?;
        if self.index.exists() {
            let _ = fs::rename(&self.index, &bak);
        }
        if let Err(e) = fs::rename(&tmp, &self.index) {
            // The swap failed after the index was rotated away: put it
            // back, so that the store is not lost with this save.
            if !self.index.exists() && bak.exists() {
                let _ = fs::rename(&bak, &self.index);
            }
            return Err(e);
        }
        if let Some(dir) = self.index.parent() {
            sync_dir(dir);
        }

        // Files nobody names: those that were nameless at the save before
        // as well go now.
        let named: HashSet<&str> = index
            .sessions
            .iter()
            .flat_map(|s| std::iter::once(s.history.file.as_str()).chain(s.history.earlier.iter().map(|piece| piece.file.as_str())))
            .chain(index.past_sessions.iter().map(|p| p.history.file.as_str()))
            .collect();
        let mut nameless = HashSet::new();
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let ours = (name.starts_with("open-") || name.starts_with("past-")) && name.ends_with(".log");
                if !ours || named.contains(name.as_str()) {
                    continue;
                }
                if self.doomed.contains(&name) {
                    let _ = fs::remove_file(entry.path());
                    self.files.remove(&name);
                    self.past.remove(&name);
                    if let (Some((of, piece)), Some(pieces)) = (piece_of(&name), self.pieces.as_mut()) {
                        if let Some(list) = pieces.get_mut(&of) {
                            list.retain(|p| p.file != piece.file);
                        }
                    }
                } else {
                    nameless.insert(name);
                }
            }
        }
        self.doomed = nameless;
        match failed {
            Some(e) => Err(e),
            None => Ok(saved),
        }
    }
}

/// Set an index and its histories aside, to names with `stamp` in them:
/// a `sessions.json` that was written after them is the newer store, and
/// what is read from it is written to a layout of its own. Best effort.
pub fn set_aside(store: &Path, stamp: &str) {
    for path in [index_path(store), index_backup_path(store), history_dir(store)] {
        if path.exists() {
            let _ = fs::rename(&path, with_suffix(&path, &format!(".stale-{stamp}")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("bt-split-test-{}", uuid::Uuid::new_v4().simple()));
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn store(&self) -> PathBuf {
            self.0.join("sessions.json")
        }
        fn history(&self, name: &str) -> PathBuf {
            history_dir(&self.store()).join(name)
        }
        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(history_dir(&self.store()))
                .map(|d| d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect())
                .unwrap_or_default();
            names.sort();
            names
        }
        fn read(&self) -> SplitReading {
            read_split(&index_path(&self.store()), &history_dir(&self.store())).unwrap().expect("an index")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn open(id: &str, start: u64, from: u64, bytes: &[u8]) -> OpenSave {
        OpenSave {
            id: id.into(),
            name: format!("shell-{id}"),
            user_name: None,
            cwd: "/work".into(),
            created_at: "2026-12-04T10:00:00.000+09:00".into(),
            alive: true,
            start,
            from,
            bytes: bytes.to_vec(),
            alt_entry: None,
            held_end: None,
        }
    }

    fn past(id: &str, bytes: &[u8]) -> Arc<PastRecord> {
        Arc::new(PastRecord {
            id: id.into(),
            name: format!("shell-{id}"),
            user_name: Some("build".into()),
            cwd: "/work".into(),
            created_at: "2026-12-04T10:00:00.000+09:00".into(),
            last_active_at: None,
            closed_at: "2026-12-05T10:00:00.000+09:00".into(),
            scrollback: bytes.to_vec(),
            on_disk: None,
        })
    }

    fn writer(dir: &TempDir) -> (Writer, Arc<AtomicU64>) {
        let resync = Arc::new(AtomicU64::new(0));
        (Writer::new(&dir.store(), None, resync.clone()), resync)
    }

    #[test]
    fn what_is_saved_is_read_back_and_a_later_save_appends() {
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        let first = w.save(&Snapshot { open: vec![open("aaaa1111", 0, 0, b"PS> one\r\n")], past: vec![past("cccc3333", b"old\r\n")] }).unwrap();
        assert_eq!((first.rewritten, first.appended), (2, 0));
        let read = dir.read();
        assert_eq!(read.plan.sessions.len(), 1);
        assert_eq!(read.plan.sessions[0].scrollback, b"PS> one\r\n");
        assert_eq!((read.plan.sessions[0].name.as_str(), read.plan.sessions[0].cwd.as_deref()), ("shell-aaaa1111", Some("/work")));
        assert_eq!(read.on_disk, [OnDisk { start: 0, saved: true, alt_entry: None, held_end: None }]);
        // The past session's history is where it is, and was not read
        // (FR-49): it is read when it is asked for.
        assert!(read.plan.past[0].scrollback.is_empty());
        assert_eq!(read.plan.past[0].on_disk, Some(PastOnDisk { file: dir.history("past-cccc3333.log"), bytes: 5 }));
        assert_eq!((read.plan.past[0].bytes(), read.plan.past[0].history().unwrap()), (5, b"old\r\n".to_vec()));
        assert_eq!(read.plan.past[0].user_name.as_deref(), Some("build"));

        // The next save brings what came after: appended, and the past
        // session's file is not written again.
        let size = fs::metadata(dir.history("open-aaaa1111.log")).unwrap().len();
        let second = w.save(&Snapshot { open: vec![open("aaaa1111", 0, 9, b"PS> two\r\n")], past: vec![past("cccc3333", b"old\r\n")] }).unwrap();
        assert_eq!((second.appended, second.appended_bytes, second.rewritten), (1, 9, 0));
        assert_eq!(fs::metadata(dir.history("open-aaaa1111.log")).unwrap().len(), size + 9);
        assert_eq!(dir.read().plan.sessions[0].scrollback, b"PS> one\r\nPS> two\r\n");
        // Nothing to bring: nothing is written to the histories.
        let third = w.save(&Snapshot { open: vec![open("aaaa1111", 0, 18, b"")], past: vec![past("cccc3333", b"old\r\n")] }).unwrap();
        assert_eq!((third.appended, third.rewritten), (0, 0));
        assert_eq!(resync.load(Ordering::Acquire), 0);
        assert!(index_backup_path(&dir.store()).exists(), "the generation before is kept");
    }

    #[test]
    fn a_history_cut_at_its_front_is_read_from_the_cut() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 0, 0, b"0123456789")], past: vec![] }).unwrap();
        // The cut moved to 4; six more bytes came.
        w.save(&Snapshot { open: vec![open("a", 4, 10, b"abcdef")], past: vec![] }).unwrap();
        let read = dir.read();
        assert_eq!(read.plan.sessions[0].scrollback, b"456789abcdef");
        assert_eq!(read.on_disk[0], OnDisk { start: 4, saved: true, alt_entry: None, held_end: None });
        // (The file still holds the four bytes in front: too few to
        // write it anew for.)
        assert_eq!(fs::metadata(dir.history("open-a.log")).unwrap().len(), 16 + 16);
    }

    /// Issue #140: the file is the whole history. What memory no longer
    /// keeps of it stays in the file, however much that is.
    #[test]
    fn a_file_keeps_what_was_cut_off_the_history() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        let big: Vec<u8> = (0..3 * 1024 * 1024u32).map(|i| b'a' + (i % 23) as u8).collect();
        w.save(&Snapshot { open: vec![open("a", 0, 0, &big)], past: vec![] }).unwrap();
        let cut = big.len() as u64 - 100;
        let saved = w.save(&Snapshot { open: vec![open("a", cut, big.len() as u64, b"tail")], past: vec![] }).unwrap();
        assert_eq!((saved.appended, saved.rewritten, saved.rewritten_bytes), (1, 0, 0));
        let whole = [&big[..], b"tail"].concat();
        assert_eq!(fs::read(dir.history("open-a.log")).unwrap()[16..], whole[..], "the file is not the whole history");
        // What is read at a start is what memory kept: from the cut.
        let read = dir.read();
        assert_eq!(read.plan.sessions[0].scrollback, whole[cut as usize..]);
        assert_eq!(read.on_disk[0].start, cut);
        // The index says both: what the file holds, and what is read.
        let index: serde_json::Value = serde_json::from_slice(&fs::read(index_path(&dir.store())).unwrap()).unwrap();
        let history = &index["sessions"][0]["history"];
        assert_eq!((history["from"].as_u64(), history["start"].as_u64(), history["end"].as_u64()), (Some(0), Some(cut), Some(whole.len() as u64)), "{history}");
        // A writer that starts on the file goes on appending to it.
        let (mut w, _) = writer(&dir);
        let saved = w.save(&Snapshot { open: vec![open("a", cut + 50, whole.len() as u64, b"!")], past: vec![] }).unwrap();
        assert_eq!((saved.appended, saved.rewritten), (1, 0));
        assert_eq!(fs::read(dir.history("open-a.log")).unwrap().len(), 16 + whole.len() + 1);
    }

    /// A save that brings all that memory holds (the first one after a
    /// start, or one that was asked to) finds the file holding more, in
    /// front: it appends what the file does not have, and cuts nothing.
    #[test]
    fn a_save_that_brings_everything_adds_to_the_file_what_it_does_not_hold() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 0, 0, b"0123456789")], past: vec![] }).unwrap();
        for mut w in [w, writer(&dir).0] {
            let saved = w.save(&Snapshot { open: vec![open("a", 6, 6, b"6789abc")], past: vec![] }).unwrap();
            assert_eq!(saved.rewritten, 0, "{saved:?}");
            assert_eq!(fs::read(dir.history("open-a.log")).unwrap()[16..], b"0123456789abc"[..]);
            let read = dir.read();
            assert_eq!((read.plan.sessions[0].scrollback.as_slice(), read.on_disk[0].start), (&b"6789abc"[..], 6));
        }
    }

    /// What is brought begins behind the file's end, with nothing to
    /// bridge the two (a history that could not be written for a while):
    /// the file is kept as an earlier piece of the history, under a name
    /// that says what it holds, and the index names it. No later save
    /// removes it.
    #[test]
    fn a_history_that_cannot_be_joined_to_its_file_keeps_the_file_as_an_earlier_piece() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 0, 0, b"0123456789")], past: vec![] }).unwrap();
        w.save(&Snapshot { open: vec![open("a", 50, 50, b"later")], past: vec![] }).unwrap();
        let earlier = "open-a.0-10.log";
        assert_eq!(fs::read(dir.history(earlier)).unwrap()[16..], b"0123456789"[..]);
        assert_eq!(fs::read(dir.history("open-a.log")).unwrap()[16..], b"later"[..]);
        let index: serde_json::Value = serde_json::from_slice(&fs::read(index_path(&dir.store())).unwrap()).unwrap();
        let history = &index["sessions"][0]["history"];
        assert_eq!(history["earlier"], serde_json::json!([{ "file": earlier, "from": 0, "end": 10 }]), "{history}");
        assert_eq!((history["from"].as_u64(), history["start"].as_u64(), history["end"].as_u64()), (Some(50), Some(50), Some(55)));
        // Saves go by — also those of a writer that starts on the files —
        // and the piece stays, named.
        for mut w in [w, writer(&dir).0] {
            for n in 0..3u64 {
                w.save(&Snapshot { open: vec![open("a", 50, 55 + n, b"")], past: vec![] }).unwrap();
                w.save(&Snapshot { open: vec![open("a", 50, 55, b"")], past: vec![] }).unwrap();
            }
            assert!(dir.history(earlier).is_file());
            let index: serde_json::Value = serde_json::from_slice(&fs::read(index_path(&dir.store())).unwrap()).unwrap();
            assert_eq!(index["sessions"][0]["history"]["earlier"][0]["file"], earlier);
        }
        // Until the session is gone: its pieces go with its file.
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 50, 55, b"")], past: vec![] }).unwrap();
        w.save(&Snapshot { open: vec![], past: vec![] }).unwrap();
        w.save(&Snapshot { open: vec![], past: vec![] }).unwrap();
        assert_eq!(dir.names(), Vec::<String>::new());
    }

    #[test]
    fn bytes_that_do_not_start_where_the_file_ends_ask_for_everything() {
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 0, 0, b"0123456789")], past: vec![] }).unwrap();
        // A save was lost in between: these bytes start at 15.
        w.save(&Snapshot { open: vec![open("a", 0, 15, b"later")], past: vec![] }).unwrap();
        assert_eq!(resync.load(Ordering::Acquire), 1);
        // The file was left alone, and the index says what it holds.
        assert_eq!(dir.read().plan.sessions[0].scrollback, b"0123456789");
        // Everything, brought again: the file is that.
        w.save(&Snapshot { open: vec![open("a", 0, 0, b"0123456789abcdelater")], past: vec![] }).unwrap();
        assert_eq!(dir.read().plan.sessions[0].scrollback, b"0123456789abcdelater");
        assert_eq!(resync.load(Ordering::Acquire), 1);
    }

    #[test]
    fn a_writer_that_starts_on_files_that_are_there_appends_to_them() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 3, 3, b"3456789")], past: vec![past("p", b"past")] }).unwrap();
        // A new process: what the files hold is read from them.
        let (mut w, resync) = writer(&dir);
        let saved = w.save(&Snapshot { open: vec![open("a", 3, 10, b"ab")], past: vec![past("p", b"past")] }).unwrap();
        assert_eq!((saved.appended, saved.rewritten), (1, 0), "{saved:?}");
        assert_eq!(resync.load(Ordering::Acquire), 0);
        assert_eq!(dir.read().plan.sessions[0].scrollback, b"3456789ab");
    }

    #[test]
    fn what_a_file_holds_behind_the_index_is_used() {
        // The crash between a file's append and the index.
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        let mut first = open("a", 0, 0, b"\x1b[?1049hframe");
        first.alt_entry = Some(0);
        w.save(&Snapshot { open: vec![first], past: vec![] }).unwrap();
        assert_eq!(dir.read().on_disk[0].alt_entry, Some(0));
        let mut file = fs::OpenOptions::new().append(true).open(dir.history("open-a.log")).unwrap();
        file.write_all(b" more\x1b[?1049l").unwrap();
        drop(file);
        let read = dir.read();
        assert_eq!(read.plan.sessions[0].scrollback, b"\x1b[?1049hframe more\x1b[?1049l");
        // (Where it ends now is not what the index knew.)
        assert_eq!(read.on_disk[0], OnDisk { start: 0, saved: true, alt_entry: None, held_end: None });
    }

    #[test]
    fn a_history_file_that_is_missing_or_damaged_costs_that_history_only() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 0, 0, b"aaa"), open("b", 0, 0, b"bbb"), open("c", 0, 0, b"ccc")], past: vec![past("p", b"past")] }).unwrap();
        fs::remove_file(dir.history("open-a.log")).unwrap();
        fs::write(dir.history("open-b.log"), b"not a history file").unwrap();
        fs::write(dir.history("past-p.log"), b"").unwrap();
        let read = dir.read();
        assert_eq!(read.plan.sessions.iter().map(|s| s.scrollback.clone()).collect::<Vec<_>>(), [b"".to_vec(), b"".to_vec(), b"ccc".to_vec()]);
        assert_eq!(read.on_disk[0], OnDisk { start: 3, saved: false, alt_entry: None, held_end: None });
        // (A past session's file is not looked at by a start: that it
        // cannot be read shows when the session is opened.)
        assert!(read.plan.past[0].history().is_err());
        assert_eq!(read.problems.len(), 2, "{:?}", read.problems);
        // The save that follows writes them anew (everything is brought
        // for a history that no file holds).
        let (mut w, resync) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 3, 3, b"new"), open("b", 3, 3, b"new"), open("c", 0, 3, b"+")], past: vec![past("p", b"past")] }).unwrap();
        let read = dir.read();
        assert_eq!(read.plan.sessions.iter().map(|s| s.scrollback.clone()).collect::<Vec<_>>(), [b"new".to_vec(), b"new".to_vec(), b"ccc+".to_vec()]);
        assert_eq!(read.plan.past[0].history().unwrap(), b"past");
        assert!(read.problems.is_empty());
        assert_eq!(resync.load(Ordering::Acquire), 0);
    }

    #[test]
    fn files_nobody_names_go_one_save_later() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 0, 0, b"aaa"), open("b", 0, 0, b"bbb")], past: vec![] }).unwrap();
        // `b` was closed: it is a past session now.
        let closed = Snapshot { open: vec![open("a", 0, 3, b"")], past: vec![past("b", b"bbb")] };
        w.save(&closed).unwrap();
        // The index before this one (in `.bak`) still names the open
        // tab's file: it stays for one more save.
        assert_eq!(dir.names(), ["open-a.log", "open-b.log", "past-b.log"]);
        w.save(&closed).unwrap();
        assert_eq!(dir.names(), ["open-a.log", "past-b.log"]);
        // A file that is not one of ours is never touched.
        fs::write(dir.history("notes.txt"), b"mine").unwrap();
        w.save(&Snapshot { open: vec![open("a", 0, 3, b"")], past: vec![] }).unwrap();
        w.save(&Snapshot { open: vec![open("a", 0, 3, b"")], past: vec![] }).unwrap();
        assert_eq!(dir.names(), ["notes.txt", "open-a.log"]);
    }

    #[test]
    fn ids_that_are_not_plain_words_get_a_file_name_all_the_same() {
        assert_eq!(file_name("open", "abc12345"), "open-abc12345.log");
        assert_eq!(file_name("past", "A_b-9"), "past-A_b-9.log");
        assert_eq!(file_name("open", "../x"), "open-x2e2e2f78.log");
        assert_eq!(file_name("open", "日"), "open-xe697a5.log");
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { open: vec![open("../../etc", 0, 0, b"safe")], past: vec![] }).unwrap();
        assert_eq!(dir.names().len(), 1);
        assert_eq!(dir.read().plan.sessions[0].id, "../../etc");
    }

    #[test]
    fn a_save_that_was_not_written_is_taken_over_by_the_next() {
        // Appends join.
        let mut later = Snapshot { open: vec![open("a", 0, 10, b"cd")], past: vec![] };
        assert_eq!(later.take_over(&Snapshot { open: vec![open("a", 0, 8, b"ab")], past: vec![] }), 0);
        assert_eq!((later.open[0].from, later.open[0].bytes.as_slice()), (8, b"abcd".as_slice()));
        // Memory's cut moved into what the earlier one brought: the file
        // is the whole history (Issue #140), and all of it is brought.
        let mut later = Snapshot { open: vec![open("a", 9, 10, b"cd")], past: vec![] };
        assert_eq!(later.take_over(&Snapshot { open: vec![open("a", 0, 8, b"ab")], past: vec![] }), 0);
        assert_eq!((later.open[0].start, later.open[0].from, later.open[0].bytes.as_slice()), (9, 8, b"abcd".as_slice()));
        // One that brings all memory holds, from where the earlier one
        // ended: what the earlier one brought is not in memory any more,
        // and is brought with it.
        let mut later = Snapshot { open: vec![open("a", 5, 5, b"whole")], past: vec![] };
        assert_eq!(later.take_over(&Snapshot { open: vec![open("a", 0, 0, b"01234")], past: vec![] }), 0);
        assert_eq!((later.open[0].start, later.open[0].from, later.open[0].bytes.as_slice()), (5, 0, b"01234whole".as_slice()));
        // One that begins where the earlier one began, or before, has
        // all of it already.
        let mut later = Snapshot { open: vec![open("a", 3, 3, b"34567")], past: vec![] };
        assert_eq!(later.take_over(&Snapshot { open: vec![open("a", 3, 4, b"45")], past: vec![] }), 0);
        assert_eq!((later.open[0].from, later.open[0].bytes.as_slice()), (3, b"34567".as_slice()));
        // A session that began after the earlier snapshot, and put out
        // more than memory keeps before its first save.
        let mut later = Snapshot { open: vec![open("n", 6, 0, b"0123456789")], past: vec![] };
        assert_eq!(later.take_over(&Snapshot { open: vec![], past: vec![] }), 0);
        // Bytes that do not join, and a session the earlier one did not
        // have: counted.
        let mut later = Snapshot { open: vec![open("a", 0, 12, b"cd"), open("b", 0, 4, b"x")], past: vec![] };
        assert_eq!(later.take_over(&Snapshot { open: vec![open("a", 0, 8, b"ab")], past: vec![] }), 2);
    }

    /// Saves that queue up while the disk is busy, with more output than
    /// memory keeps between them: the file still gets every byte, in one
    /// piece.
    #[test]
    fn saves_that_were_not_written_lose_nothing_of_the_history() {
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 0, 0, b"0123")], past: vec![] }).unwrap();
        // Not written: 4..10, of which memory kept 8..10.
        let waiting = Snapshot { open: vec![open("a", 8, 4, b"456789")], past: vec![] };
        // The next one: 10..16, memory keeps 14..16.
        let mut next = Snapshot { open: vec![open("a", 14, 10, b"abcdef")], past: vec![] };
        assert_eq!(next.take_over(&waiting), 0);
        w.save(&next).unwrap();
        assert_eq!(fs::read(dir.history("open-a.log")).unwrap()[16..], b"0123456789abcdef"[..]);
        assert_eq!(dir.names(), ["open-a.log"]);
        assert_eq!(resync.load(Ordering::Acquire), 0);
        assert_eq!((dir.read().plan.sessions[0].scrollback.as_slice(), dir.read().on_disk[0].start), (&b"ef"[..], 14));
    }

    /// A new tab's first save is not written before the next one comes,
    /// and memory has let go of what the first one brought: the two are
    /// joined, there is no file yet, and the file that is made holds all
    /// of it. (Asked for again, the first part could not be brought: the
    /// session counts it as saved, and memory does not have it.)
    #[test]
    fn a_first_save_joined_with_the_next_is_written_whole_where_there_is_no_file() {
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        // The first save of the tab: 0..5. It waits.
        let waiting = Snapshot { open: vec![open("a", 0, 0, b"01234")], past: vec![] };
        // The next: 5..10. Memory keeps 8..10 by now.
        let mut next = Snapshot { open: vec![open("a", 8, 5, b"56789")], past: vec![] };
        assert_eq!(next.take_over(&waiting), 0);
        assert_eq!((next.open[0].from, next.open[0].start, next.open[0].bytes.as_slice()), (0, 8, &b"0123456789"[..]));
        w.save(&next).unwrap();
        assert_eq!(resync.load(Ordering::Acquire), 0, "the save was asked for again: 0..5 cannot be brought again");
        assert_eq!(fs::read(dir.history("open-a.log")).unwrap()[16..], b"0123456789"[..]);
        assert_eq!(dir.names(), ["open-a.log"]);
        let read = dir.read();
        assert_eq!((read.plan.sessions[0].scrollback.as_slice(), read.on_disk[0].start), (&b"89"[..], 8));
        // And the one after it is appended.
        w.save(&Snapshot { open: vec![open("a", 9, 10, b"ab")], past: vec![] }).unwrap();
        assert_eq!(fs::read(dir.history("open-a.log")).unwrap()[16..], b"0123456789ab"[..]);
        assert_eq!(resync.load(Ordering::Acquire), 0);
    }

    /// A tab that puts out more than memory keeps before its first save:
    /// what is brought begins in front of what memory keeps, and there
    /// is no file yet. It is written, all of it.
    #[test]
    fn a_first_save_that_brings_more_than_memory_keeps_is_written() {
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 6, 0, b"0123456789")], past: vec![] }).unwrap();
        assert_eq!(resync.load(Ordering::Acquire), 0, "the save was asked for again");
        assert_eq!(fs::read(dir.history("open-a.log")).unwrap()[16..], b"0123456789"[..]);
        let read = dir.read();
        assert_eq!((read.plan.sessions[0].scrollback.as_slice(), read.on_disk[0].start), (&b"6789"[..], 6));
        // With no file, bytes that begin behind what memory keeps are
        // not all there is: everything is asked for.
        w.save(&Snapshot { open: vec![open("b", 2, 5, b"567")], past: vec![] }).unwrap();
        assert_eq!(resync.load(Ordering::Acquire), 1);
        assert!(!dir.history("open-b.log").exists());
    }

    #[test]
    fn the_stamp_of_format_1_tells_a_file_that_was_written_since() {
        let dir = TempDir::new();
        let v1 = dir.store();
        fs::write(&v1, br#"{"version":1,"sessions":[]}"#).unwrap();
        let stamp = V1Stamp::of(&fs::read(&v1).unwrap(), &fs::metadata(&v1).unwrap());
        assert!(stamp.still_holds(&v1));
        // The same content under another time (a copy of the directory).
        let moved = V1Stamp { modified_ms: stamp.modified_ms + 5000, ..stamp.clone() };
        assert!(moved.still_holds(&v1));
        // Another content of the same length; another length; no file.
        fs::write(&v1, br#"{"version":1,"sessions":[ ]}"#.iter().take(27).copied().collect::<Vec<u8>>()).unwrap();
        assert!(!moved.still_holds(&v1));
        fs::write(&v1, br#"{"version":1,"sessions":[{"id":"n"}]}"#).unwrap();
        assert!(!stamp.still_holds(&v1));
        fs::remove_file(&v1).unwrap();
        assert!(!stamp.still_holds(&v1));
        // It is kept in the index.
        let (mut w, _) = writer(&dir);
        w.set_migrated_from(Some(stamp.clone()));
        w.save(&Snapshot::default()).unwrap();
        assert_eq!(dir.read().migrated_from, Some(stamp));
    }

    #[test]
    fn an_index_that_is_not_one_is_an_error_and_none_is_none() {
        let dir = TempDir::new();
        let (index, history) = (index_path(&dir.store()), history_dir(&dir.store()));
        assert_eq!(read_split(&index, &history), Ok(None));
        fs::write(&index, b"{ damaged").unwrap();
        assert!(matches!(read_split(&index, &history), Err(IndexFailure::Parse(_))));
        fs::write(&index, format!(r#"{{"version":{},"migrated_from":null,"sessions":[]}}"#, FORMAT + 1)).unwrap();
        assert!(matches!(read_split(&index, &history), Err(IndexFailure::Parse(_))));
        // The format before is read: its histories are files that begin
        // where memory's history began.
        fs::write(&index, br#"{"version":2,"migrated_from":null,"sessions":[]}"#).unwrap();
        assert!(matches!(read_split(&index, &history), Ok(Some(_))));
    }

    #[test]
    fn set_aside_moves_the_layout_away_and_leaves_format_1() {
        let dir = TempDir::new();
        fs::write(dir.store(), b"{}").unwrap();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { open: vec![open("a", 0, 0, b"aaa")], past: vec![] }).unwrap();
        set_aside(&dir.store(), "2026-12-09T01-02-03-045Z");
        assert!(!index_path(&dir.store()).exists() && !history_dir(&dir.store()).exists());
        assert!(dir.0.join("sessions.index.json.stale-2026-12-09T01-02-03-045Z").exists());
        assert!(dir.0.join("history.stale-2026-12-09T01-02-03-045Z").join("open-a.log").exists());
        assert_eq!(fs::read(dir.store()).unwrap(), b"{}");
    }
}
