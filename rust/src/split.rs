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

use crate::scrollback::{Mark, MarkKind};
use crate::restore::{sanitize_user_name, PastOnDisk, RestorePlan, StoredPast, StoredSession};
use crate::store::PastRecord;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub mod recovery_record;

// Used only for tabs whose PTY a holder keeps. No ordinary build has any.
pub mod recovery;
mod unwritten;
pub use unwritten::Unwritten;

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
/// A history that cannot be read for this long, whatever is tried, is given up.
const REFUSED_AT_MOST: Duration = Duration::from_secs(60);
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lock: Option<crate::session_lock::Lock>,
    cwd: Option<String>,
    created_at: Option<String>,
    alive: bool,
    /// The profile the tab was opened with (BT-003 FR-70); none: the
    /// shell of `+`. A version that knows no profiles reads past it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    #[serde(default,skip_serializing_if="Option::is_none")]
    binding: Option<crate::profiles::runtime::Binding>,
    /// The tab is pinned (BT-003 FR-77), and the colour of its own
    /// (FR-78). A tab without them is written as it always was; a version
    /// that knows neither reads past them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    color: Option<String>,
    /// Nothing was typed into it yet (BT-003 FR-82). Written only while
    /// that is so; a version that does not know it reads past it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    untouched: bool,
    history: HistoryRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct PastRef {
    file: String,
    /// How long the history in the file is.
    bytes: u64,
    /// The file is the one the tab had while it was open (Issue #140: a
    /// past session keeps its whole history): it holds `from..` of the
    /// session's stream, of which `start..` is what memory kept when
    /// the tab was closed — what is read when the session is opened.
    /// Not said for a history that was written from memory alone: all
    /// of that file is read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<Piece>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alt_entry: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    held_end: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct IndexPast {
    id: String,
    name: String,
    user_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lock: Option<crate::session_lock::Lock>,
    cwd: Option<String>,
    created_at: Option<String>,
    last_active_at: Option<String>,
    closed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    #[serde(default,skip_serializing_if="Option::is_none")]
    binding: Option<crate::profiles::runtime::Binding>,
    history: PastRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Index {
    version: u32,
    /// `None`: there was no `sessions.json` to read.
    migrated_from: Option<V1Stamp>,
    /// `sessions` is in the order of the tabs (BT-003 FR-62, Issue #168).
    /// An index without it was written by a version that listed the
    /// sessions by `created_at`, whatever their order here: it is read
    /// in that order. Such a version skips this, and lists what this one
    /// wrote by `created_at` again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    tab_order: bool,
    /// The groups of tabs (BT-003 FR-66, Issue #169), in the order of the
    /// row. A version that knows none reads past them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    groups: Vec<crate::tabs::Group>,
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

/// The name of the file beside the history file `name` that holds its
/// marks: records of nine bytes, the stream offset (LE) and the kind.
fn marks_name(name: &str) -> String {
    format!("{}.marks", name.strip_suffix(".log").unwrap_or(name))
}

fn read_marks(path: &Path) -> Vec<Mark> {
    let Ok(bytes) = fs::read(path) else { return Vec::new() };
    let mut marks: Vec<Mark> = bytes
        .chunks_exact(9)
        .filter_map(|r| Some(Mark { at: u64::from_le_bytes(r[..8].try_into().ok()?), kind: MarkKind::from_u8(r[8])? }))
        .collect();
    marks.sort_by_key(Mark::offset);
    marks
}

/// The sizes the terminal of the open tab `id` had, as the store's marks
/// say them: each with the stream offset it holds from, oldest first —
/// of the history file and of its earlier pieces.
pub fn read_sizes(history: &Path, id: &str) -> Vec<(u64, (u16, u16))> {
    sizes_of(history, &file_name("open", id))
}

/// The history file of the past session `id` (BT-003 FR-56).
pub fn past_file(history: &Path, id: &str) -> PathBuf {
    history.join(file_name("past", id))
}

/// The same of a past session, whose history file is `file` (BT-003
/// FR-56: the marks and the earlier pieces have its name).
pub fn read_past_sizes(file: &Path) -> Vec<(u64, (u16, u16))> {
    match (file.parent(), file.file_name()) {
        (Some(history), Some(name)) => sizes_of(history, &name.to_string_lossy()),
        _ => Vec::new(),
    }
}

/// The sizes the marks of the history file `name` say, and those of its
/// earlier pieces.
fn sizes_of(history: &Path, name: &str) -> Vec<(u64, (u16, u16))> {
    let mut files = vec![marks_name(name)];
    if let Ok(entries) = fs::read_dir(history) {
        files.extend(entries.flatten().filter_map(|e| piece_of(&e.file_name().to_string_lossy())).filter(|(of, _)| of == name).map(|(_, piece)| marks_name(&piece.file)));
    }
    let mut sizes: Vec<(u64, (u16, u16))> = files.iter().flat_map(|file| read_marks(&history.join(file))).filter_map(|m| Some((m.offset(), m.sized()?))).collect();
    sizes.sort_by_key(|&(at, _)| at);
    sizes
}

/// The most one older part holds, whatever it is asked for: where no line
/// starts within what was asked for, the part begins at the start of a
/// line further back — but not further than this.
pub const OLDER_PART_MOST: u64 = 16 * 1024 * 1024;

/// The longest sequence entering an alt screen that an older part gives
/// (a CSI may hold any number of bytes before its final one, and an
/// entry is not cut): a span with a longer one is left out, as a span
/// that ended without a kept screen is.
pub const OLDER_ENTRY_MOST: u64 = 4096;

/// An older part of an open tab's history, for a page that asks for it
/// (Issue #140).
#[derive(Debug, PartialEq, Eq)]
pub struct OlderPart {
    /// The stream offset the part begins at: what to ask for next ends
    /// here.
    pub from: u64,
    /// Whether the store holds anything in front of `from`.
    pub more: bool,
    pub bytes: Vec<u8>,
    /// What was asked for ends where a stretch begins that the store
    /// does not hold (it was not kept while the disk was short of
    /// space, or no save could be written): the stretch, which ends at
    /// what was asked for. `from` is its beginning, and there are no
    /// bytes: what lies in front of it is asked for next.
    pub gap: Option<(u64, u64)>,
}

#[derive(Debug)]
pub enum OlderError {
    /// There is no history file for the session.
    NoFile,
    /// Nothing older than what was asked for is held.
    Gone,
    /// What was asked for ends where the history does not reach.
    NotAPlace,
    /// The file does not hold yet what memory let go: a save is under way.
    NotYet,
    Io(io::Error),
}

/// The part of the history of the open tab `id` that ends at the stream
/// offset `before` and is about `max` bytes long.
///
/// It begins where a reader may begin as if nothing had come before: at
/// the start of a line on the main screen with no attribute set (found
/// from the marks, and by reading on from the last mark in front of the
/// place — not by reading the history from its start), or at the file's
/// first byte. Alt-screen spans that have ended are left out: nothing of
/// them is on the main screen. A span that a marker ended and kept the
/// last screen of ([`crate::scrollback::KEEP_SCREEN`]) is given as a
/// replay gives it: its entry and its last `cap` bytes.
///
/// `memory`: what memory holds of the stream from an offset on. The file
/// may not have the newest bytes yet; they are taken from here.
pub fn read_older(history: &Path, id: &str, before: u64, max: u64, cap: usize, memory: (u64, &[u8])) -> Result<OlderPart, OlderError> {
    let name = file_name("open", id);
    // The earlier pieces of the history (what the file held when it
    // could not be gone on with): they are read as the file is.
    let mut pieces: Vec<Piece> = fs::read_dir(history)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| piece_of(&entry.file_name().to_string_lossy()))
        .filter(|(of, _)| *of == name)
        .map(|(_, piece)| piece)
        .collect();
    pieces.sort_by_key(|piece| (piece.from, piece.end));
    let first = pieces.first().map(|piece| piece.from);
    let whole = |mut part: OlderPart| {
        part.more = part.more || first.is_some_and(|first| part.from > first);
        part
    };
    match read_older_in(history, &name, before, max, cap, memory) {
        Err(OlderError::Gone) if !pieces.is_empty() => {}
        other => return other.map(whole),
    }
    // In front of the file: the piece that holds it…
    if let Some(piece) = pieces.iter().rev().find(|piece| piece.from < before && before <= piece.end) {
        return read_older_in(history, &piece.file, before, max, cap, (before, &[])).map(whole);
    }
    // …or nothing does: a stretch that was not kept.
    match pieces.iter().filter(|piece| piece.end < before).map(|piece| piece.end).max() {
        Some(end) => Ok(OlderPart { from: end, more: true, bytes: Vec::new(), gap: Some((end, before)) }),
        None => Err(OlderError::Gone),
    }
}

/// [`read_older`] of the one history file `name`.
fn read_older_in(history: &Path, name: &str, before: u64, max: u64, cap: usize, memory: (u64, &[u8])) -> Result<OlderPart, OlderError> {
    let mut file = fs::File::open(history.join(name)).map_err(|e| if e.kind() == io::ErrorKind::NotFound { OlderError::NoFile } else { OlderError::Io(e) })?;
    let mut head = [0u8; HEADER];
    file.read_exact(&mut head).map_err(OlderError::Io)?;
    if &head[..8] != MAGIC {
        return Err(OlderError::NoFile);
    }
    let origin = u64::from_le_bytes(head[8..].try_into().expect("eight bytes"));
    let file_end = origin + file.metadata().map_err(OlderError::Io)?.len().saturating_sub(HEADER as u64);
    let (mem_from, mem) = memory;
    let mem_end = mem_from + mem.len() as u64;
    if before <= origin {
        return Err(OlderError::Gone);
    }
    if before > file_end.max(mem_end) {
        return Err(OlderError::NotAPlace);
    }
    if before > file_end && file_end < mem_from {
        return Err(OlderError::NotYet);
    }
    // `a..b` of the stream: from the file as far as it goes, then memory.
    let mut slice = |a: u64, b: u64| -> Result<Vec<u8>, OlderError> {
        let mut out = vec![0u8; (b - a) as usize];
        let on_file = b.min(file_end).saturating_sub(a) as usize;
        if on_file > 0 {
            file.seek(SeekFrom::Start(HEADER as u64 + a - origin)).map_err(OlderError::Io)?;
            file.read_exact(&mut out[..on_file]).map_err(OlderError::Io)?;
        }
        if on_file < out.len() {
            let at = a + on_file as u64;
            out[on_file..].copy_from_slice(&mem[(at - mem_from) as usize..(b - mem_from) as usize]);
        }
        Ok(out)
    };

    use crate::scrollback::{SeenWhat, Walk, KEEP_SCREEN, MARK_EVERY};
    // The marks say where to begin reading, and which alt-screen spans
    // need not be read. What is in the part is decided by the bytes: a
    // history without marks (or with some missing) gives the same part.
    let marks: Vec<Mark> = read_marks(&history.join(marks_name(name))).into_iter().filter(|m| m.kind != MarkKind::Size && m.at >= origin && m.at <= before).collect();
    let mut marked: Vec<(u64, u64)> = Vec::new();
    let mut entered = None;
    for m in &marks {
        match m.kind {
            // (Marks were lost here: what was entered in front of it is
            // not what is left behind it.)
            MarkKind::Break => entered = None,
            MarkKind::AltIn => entered = Some(m.at),
            MarkKind::AltOut | MarkKind::AltKept => {
                if let Some(entry) = entered.take().filter(|&entry| entry < m.at) {
                    marked.push((entry, m.at));
                }
            }
            MarkKind::Line | MarkKind::Size => {}
        }
    }
    // About where the part begins: `max` bytes of what is not in such a
    // span, counted back from `before`.
    let max = max.max(1);
    let (mut left, mut at) = (max, before);
    for &(entry, exit) in marked.iter().rev() {
        if at - exit >= left {
            break;
        }
        left -= at - exit;
        at = entry;
    }
    let about = at.saturating_sub(left).max(origin);
    // Read from the last marked start of a line in front of that (the
    // file's first byte, with none), to `before`.
    let line_at_or_before = |at: u64| marks.iter().rev().find(|m| m.kind == MarkKind::Line && m.at <= at).map_or(origin, |m| m.at);
    let mut known = line_at_or_before(about);
    let keep = KEEP_SCREEN.as_bytes();
    let (walk, spans) = loop {
        let mut walk = Walk::new(known, 4096, OLDER_PART_MOST);
        let mut pos = known;
        let read_to = |walk: &mut Walk, pos: &mut u64, to: u64, slice: &mut dyn FnMut(u64, u64) -> Result<Vec<u8>, OlderError>| -> Result<(), OlderError> {
            while *pos < to {
                let next = to.min(*pos + MARK_EVERY as u64);
                walk.feed(&slice(*pos, next)?);
                *pos = next;
            }
            Ok(())
        };
        for &(entry, exit) in marked.iter().filter(|&&(entry, _)| entry >= known) {
            if entry < pos {
                continue; // inside a span the bytes showed
            }
            read_to(&mut walk, &mut pos, entry, &mut slice)?;
            // The span is entered as its bytes say, and is not read: the
            // sequence that leaves it is at its end.
            let head = slice(entry, exit.min(entry + 80))?;
            let fed = head.iter().position(|&b| {
                walk.feed(&[b]);
                walk.in_alt()
            });
            pos = entry + fed.map_or(head.len(), |at| at + 1) as u64;
            if fed.is_none() {
                continue; // the bytes say otherwise: they are read
            }
            let tail = slice(pos.max(exit.saturating_sub(80)), exit)?;
            let leaves = tail.windows(3).rposition(|w| w == b"\x1b[?").unwrap_or(tail.len());
            walk.leave(&tail[leaves..], exit);
            pos = exit;
        }
        read_to(&mut walk, &mut pos, before, &mut slice)?;

        // The alt-screen spans that ended — with how much of each is given
        // (the last screen a marker kept: no more than `cap`, and its entry)
        // — and where the part may begin.
        // (A kept span: where its entry ends, and where what is kept of
        // it ends. An entry is a CSI: it ends at its first final byte.)
        let mut spans: Vec<(u64, u64, u64, Option<(u64, u64)>)> = Vec::new();
        let kept_span = |entry: u64, exit: u64, keep_at: u64, slice: &mut dyn FnMut(u64, u64) -> Result<Vec<u8>, OlderError>| -> Result<(u64, u64, u64, Option<(u64, u64)>), OlderError> {
            let head = slice(entry, keep_at.min(entry + OLDER_ENTRY_MOST))?;
            Ok(match head.iter().skip(2).position(|b| (0x40..=0x7e).contains(b)) {
                Some(i) => {
                    let entry_len = i as u64 + 3;
                    (entry, exit, (exit - entry).min(entry_len + cap as u64 + 64), Some((entry + entry_len, keep_at)))
                }
                // An entry longer than one may be: nothing of the span.
                None => (entry, exit, 0, None),
            })
        };
        let mut entered = None;
        for seen in walk.seen() {
            match seen.what {
                SeenWhat::AltIn => entered = Some(seen.at),
                SeenWhat::AltOut => {
                    if let Some(entry) = entered.take() {
                        let end_from = seen.at.saturating_sub(keep.len() as u64 + 256).max(entry);
                        let end = slice(end_from, seen.at)?;
                        match end.windows(keep.len()).rposition(|w| w == keep) {
                            Some(at) => spans.push(kept_span(entry, seen.at, end_from + at as u64, &mut slice)?),
                            None => spans.push((entry, seen.at, 0, None)),
                        }
                    }
                }
                _ => {}
            }
        }
        // What is asked for ends inside an alt screen that has not ended:
        // it is given as a replay gives one — its entry and its end, no
        // more than is kept — and counted so.
        if let Some(entry) = entered {
            spans.push(kept_span(entry, before, before, &mut slice)?);
        }
        // Less than was asked for, and not from the history's first byte:
        // a span that no mark told of lay in what was read. Further back.
        let given = walk.main() + spans.iter().map(|&(_, _, kept, _)| kept).sum::<u64>();
        if given >= max || known <= origin {
            break (walk, spans);
        }
        known = line_at_or_before(known.saturating_sub((max - given).max(1)).max(origin));
    };
    let total = walk.main();
    // The first start of a line that leaves no more than `max`; the last
    // one in front of it; the first place a character begins at.
    // (How much the spans from each one on give: asked once per place.)
    let mut kept_from: Vec<u64> = vec![0; spans.len() + 1];
    for (i, span) in spans.iter().enumerate().rev() {
        kept_from[i] = kept_from[i + 1] + span.2;
    }
    let given = |at: u64, main: u64| total - main + kept_from[spans.partition_point(|&(entry, _, _, _)| entry < at)];
    let (mut line, mut line_before, mut other, mut nearest) = (None, None, None, None);
    if given(known, 0) <= max {
        line = Some(known);
    }
    for seen in walk.seen() {
        let within = seen.at < before && given(seen.at, seen.main) <= max;
        match seen.what {
            SeenWhat::Line if within => line = line.or(Some(seen.at)),
            // (Never `before` itself: a part does not begin where it ends.)
            SeenWhat::Line if seen.at < before => line_before = Some(seen.at),
            SeenWhat::Char if within => other = other.or(Some(seen.at)),
            SeenWhat::Char if seen.at < before => nearest = Some(seen.at),
            _ => {}
        }
    }
    // No start of a line within `max` (a line longer than that, or
    // output that never puts its attributes back): the start of a line
    // in front of it, as long as the part stays within what one answer
    // may hold — and only past that, a place inside a line: the first
    // within `max`, or with none (`max` is less than the places are
    // apart) the one nearest to it.
    let within_most = |from: u64| before - from <= OLDER_PART_MOST;
    let from = line
        .or(line_before.filter(|&at| within_most(at)))
        .or(Some(known).filter(|&at| within_most(at)))
        .or(other)
        .or(nearest)
        .unwrap_or(known);
    let mut bytes = Vec::with_capacity(((before - from) as usize).min(2 * max as usize));
    let mut at = from;
    for &(entry, exit, _, kept) in spans.iter().filter(|&&(entry, _, _, _)| entry >= from) {
        bytes.extend_from_slice(&slice(at, entry)?);
        // A span that a marker ended and kept the last screen of: its
        // entry and its end, as a replay gives it. (The span is read
        // through for where its end may begin, and is not held: it may
        // be far larger than an answer.)
        if let Some((entry_end, keep_at)) = kept {
            let mut finder = crate::scrollback::KeptTail::new(entry as usize, entry_end as usize, keep_at as usize, cap);
            let mut pos = entry;
            while pos < keep_at && !finder.done() {
                let next = keep_at.min(pos + MARK_EVERY as u64);
                finder.feed(&slice(pos, next)?);
                pos = next;
            }
            bytes.extend_from_slice(&slice(entry, entry_end)?);
            bytes.extend_from_slice(&slice(finder.tail() as u64, exit)?);
        }
        at = exit;
    }
    bytes.extend_from_slice(&slice(at, before)?);
    if bytes.is_empty() && from > origin {
        // Nothing of `from..before` is given (an alt screen that ended
        // is all there is in it): the part begins further back, where
        // there is something to give.
        return read_older_in(history, name, from, max, cap, (mem_from, mem));
    }
    Ok(OlderPart { from, more: from > origin, bytes, gap: None })
}

/// A part of a whole history, in the stream's order ([`read_whole`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Whole<'a> {
    /// Bytes of the stream, and the stream offset of the first of them.
    Bytes(u64, &'a [u8]),
    /// This many bytes of the stream are not held here: they came while
    /// no save could be written.
    Gap(u64),
}

/// The whole history of the open tab `id`, from the oldest byte the
/// store holds to the newest that memory holds, given to `sink` piece by
/// piece (a quarter of a mebibyte at a time): the earlier pieces of the
/// history (FR-51), its file, and from `memory` what the file does not
/// hold yet. With no file (nothing was saved yet, or there is no store)
/// it is what memory holds.
///
/// Nothing is given to `sink` before it is known that the file and
/// memory meet: [`OlderError::NotYet`] while a save is under way.
/// `sink` says `false` to stop (nobody is reading).
pub fn read_whole(history: Option<&Path>, id: &str, memory: (u64, &[u8]), mut sink: impl FnMut(Whole) -> bool) -> Result<(), OlderError> {
    const STEP: usize = 256 * 1024;
    let (mem_from, mem) = memory;
    let name = file_name("open", id);
    let opened = match history.map(|dir| fs::File::open(dir.join(&name))) {
        Some(Ok(mut file)) => {
            let mut head = [0u8; HEADER];
            file.read_exact(&mut head).map_err(OlderError::Io)?;
            if &head[..8] != MAGIC {
                return Err(OlderError::NoFile);
            }
            let origin = u64::from_le_bytes(head[8..].try_into().expect("eight bytes"));
            let end = origin + file.metadata().map_err(OlderError::Io)?.len().saturating_sub(HEADER as u64);
            Some((file, origin, end))
        }
        Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => return Err(OlderError::Io(e)),
        _ => None,
    };
    if let Some((_, _, end)) = &opened {
        if *end < mem_from {
            return Err(OlderError::NotYet);
        }
    }
    // The earlier pieces, oldest first.
    let mut pieces: Vec<Piece> = match (history, &opened) {
        (Some(dir), Some(_)) => fs::read_dir(dir)
            .map(|entries| entries.flatten().filter_map(|e| piece_of(&e.file_name().to_string_lossy())).filter(|(of, _)| *of == name).map(|(_, piece)| piece).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    pieces.sort_by_key(|piece| piece.from);
    let mut at: Option<u64> = None;
    let mut buf = vec![0u8; STEP];
    let mut pour = |file: &mut fs::File, from: u64, end: u64, at: &mut Option<u64>, sink: &mut dyn FnMut(Whole) -> bool| -> Result<bool, OlderError> {
        match *at {
            Some(seen) if from > seen => {
                if !sink(Whole::Gap(from - seen)) {
                    return Ok(false);
                }
            }
            _ => {}
        }
        // (What an earlier part gave already is not given twice.)
        let mut pos = from.max(at.unwrap_or(from));
        file.seek(SeekFrom::Start(HEADER as u64 + pos - from)).map_err(OlderError::Io)?;
        while pos < end {
            let n = ((end - pos) as usize).min(STEP);
            file.read_exact(&mut buf[..n]).map_err(OlderError::Io)?;
            if !sink(Whole::Bytes(pos, &buf[..n])) {
                return Ok(false);
            }
            pos += n as u64;
        }
        *at = Some(end.max(at.unwrap_or(end)));
        Ok(true)
    };
    for piece in &pieces {
        let Some(dir) = history else { break };
        let Ok(mut file) = fs::File::open(dir.join(&piece.file)) else { continue };
        let held = file.metadata().map_err(OlderError::Io)?.len().saturating_sub(HEADER as u64);
        if !pour(&mut file, piece.from, piece.from + held.min(piece.end - piece.from), &mut at, &mut sink)? {
            return Ok(());
        }
    }
    let mut end = mem_from;
    if let Some((mut file, origin, file_end)) = opened {
        if !pour(&mut file, origin, file_end, &mut at, &mut sink)? {
            return Ok(());
        }
        end = file_end;
    } else if mem_from > 0 && !sink(Whole::Gap(mem_from)) {
        return Ok(());
    }
    // What the file does not hold yet.
    let rest = &mem[((end - mem_from) as usize).min(mem.len())..];
    let mut pos = end.max(mem_from);
    for piece in rest.chunks(STEP) {
        if !sink(Whole::Bytes(pos, piece)) {
            break;
        }
        pos += piece.len() as u64;
    }
    Ok(())
}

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
    (of.starts_with("open-") || of.starts_with("past-")).then(|| (format!("{of}.log"), Piece { file: file.to_string(), from, end }))
}

/// What a history file holds from the stream offset `start` on: the
/// offset of the first byte read (`start`, or the file's first if that
/// is later), and the bytes — read into one allocation, once. What lies
/// in front of `start` is not read, however much it is.
fn read_history_file(path: &Path, start: u64) -> io::Result<(u64, Vec<u8>)> {
    read_history_from(path, start).map(|(_, at, bytes)| (at, bytes))
}

/// A history file, opened: the stream offset of its first byte, and how
/// many bytes of the stream it holds. The file is read from there on.
fn open_history(path: &Path) -> io::Result<(fs::File, u64, u64)> {
    let not_one = || io::Error::new(io::ErrorKind::InvalidData, "not a history file");
    let mut file = fault::open(path)?;
    let mut head = [0u8; HEADER];
    file.read_exact(&mut head).map_err(|e| if e.kind() == io::ErrorKind::UnexpectedEof { not_one() } else { e })?;
    if &head[..8] != MAGIC {
        return Err(not_one());
    }
    let origin = u64::from_le_bytes(head[8..].try_into().expect("eight bytes"));
    let held = file.metadata()?.len().saturating_sub(HEADER as u64);
    Ok((file, origin, held))
}

/// [`read_history_file`], and the stream offset of the file's first byte.
fn read_history_from(path: &Path, start: u64) -> io::Result<(u64, u64, Vec<u8>)> {
    let (mut file, origin, held) = open_history(path)?;
    let skip = start.saturating_sub(origin).min(held);
    if skip > 0 {
        file.seek(SeekFrom::Start(HEADER as u64 + skip))?;
    }
    let mut bytes = Vec::with_capacity((held - skip) as usize + MARKER_ROOM);
    file.read_to_end(&mut bytes)?;
    Ok((origin, origin + skip, bytes))
}

/// The end of `start..end` of a past session's stream, from its history
/// file (`end`: `None` is the file's end): at most `most` bytes, and the
/// stream offset of the first of them. Nothing else of the file is read,
/// however much it holds (a preview: BT-003 FR-58).
pub fn read_past_end(path: &Path, start: u64, end: Option<u64>, most: u64) -> io::Result<(u64, Vec<u8>)> {
    let (mut file, origin, held) = open_history(path)?;
    let file_end = origin + held;
    let end = end.map_or(file_end, |end| end.clamp(origin, file_end));
    let from = start.max(origin).max(end.saturating_sub(most)).min(end);
    file.seek(SeekFrom::Start(HEADER as u64 + (from - origin)))?;
    let mut bytes = vec![0u8; (end - from) as usize];
    file.read_exact(&mut bytes)?;
    Ok((from, bytes))
}

/// What a past session's history file holds from the stream offset
/// `start` on: what memory kept of it when its tab was closed. What lies
/// in front is not read, however much it is.
pub fn read_past_tail(path: &Path, start: u64) -> io::Result<Vec<u8>> {
    read_history_file(path, start).map(|(_, bytes)| bytes)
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
    /// The stream offset of the first byte the file holds: the history
    /// on disk begins here, in front of `start`.
    pub from: u64,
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
    /// The plan's sessions are in the order of the tabs (the index says so).
    pub tab_order: bool,
    /// The groups of tabs, as the index names them.
    pub groups: Vec<crate::tabs::Group>,
    /// The profile each session — open or past — was opened with, by the
    /// session's id; one that is not here had the shell of `+`.
    pub profiles: HashMap<String, String>,
    pub bindings: HashMap<String, crate::profiles::runtime::Binding>,
    /// The open sessions whose tab is pinned or has a colour of its own
    /// (BT-003 FR-79), by the session's id: (pinned, colour).
    pub tab_marks: HashMap<String, (bool, Option<String>)>,
    /// The open sessions nothing was typed into yet (BT-003 FR-82).
    pub untouched: std::collections::HashSet<String>,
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

/// Where the earlier pieces of the history `file` end that are in the
/// directory `history`. (The last one may be newer than the index.)
fn pieces_end(history: &Path, file: &str) -> u64 {
    let entries = fs::read_dir(history).into_iter().flatten().flatten();
    let pieces = entries.filter_map(|entry| piece_of(&entry.file_name().to_string_lossy()));
    pieces.filter(|(of, _)| of == file).map(|(_, piece)| piece.end).max().unwrap_or(0)
}

/// Read the index at `index` and the histories it names. Reads only.
/// `Ok(None)`: there is no index.
pub fn read_split(index: &Path, history: &Path) -> Result<Option<SplitReading>, IndexFailure> {
    let Some(index) = load_index(index)? else { return Ok(None) };
    let mut plan = RestorePlan::default();
    let mut bindings = HashMap::new();
    let mut profiles = HashMap::new();
    let mut tab_marks = HashMap::new();
    let mut untouched = std::collections::HashSet::new();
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
        let (scrollback, disk) = match read_history_from(&history.join(&s.history.file), s.history.start) {
            Ok((from, start, bytes)) => {
                let end = start + bytes.len() as u64;
                // (What the file holds behind `end` was put out after the
                // index was written: where the history ends then is not
                // what the index knows.)
                let alt_entry = s.history.alt_entry.filter(|&entry| end == s.history.end && entry >= start);
                // (A span the history begins with has ended, whatever
                // came after — as long as it still begins there.)
                let held_end = s.history.held_end.filter(|&held| start == s.history.start && held > start && held <= end);
                // (The history on disk begins with its earliest piece.)
                let from = s.history.earlier.iter().map(|piece| piece.from).fold(from, u64::min);
                (bytes, OnDisk { start, saved: true, alt_entry, held_end, from })
            }
            Err(e) => {
                if s.history.end > s.history.start || e.kind() != io::ErrorKind::NotFound {
                    problems.push(format!("{}: {e}", s.history.file));
                }
                // (Where a host died before it wrote its index, the file goes
                // on behind what the index knows. That it cannot be read does
                // not keep its size from being told.)
                let there = fs::metadata(history.join(&s.history.file)).ok().filter(|_| !matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData));
                let size = there.filter(|there| there.is_file()).map_or(0, |there| there.len().saturating_sub(HEADER as u64));
                let from = s.history.from.filter(|_| size > 0);
                let start = from.map_or(0, |from| from + size).max(s.history.end);
                let from = s.history.earlier.iter().map(|piece| piece.from).chain(from).min().unwrap_or(start);
                let start = pieces_end(history, &s.history.file).max(start);
                (Vec::new(), OnDisk { start, saved: false, alt_entry: None, held_end: None, from })
            }
        };
        on_disk.push(disk);
        if let Some(binding) = s.binding { bindings.insert(s.id.clone(), binding); }
        if let Some(profile) = s.profile.filter(|p| !p.is_empty()) {
            profiles.insert(s.id.clone(), profile);
        }
        if s.pinned || s.color.is_some() {
            tab_marks.insert(s.id.clone(), (s.pinned, s.color));
        }
        if s.untouched {
            untouched.insert(s.id.clone());
        }
        plan.sessions.push(StoredSession {
            id: s.id,
            name: s.name,
            user_name: s.user_name.as_deref().and_then(sanitize_user_name),
            subtitle: s.subtitle.as_deref().and_then(sanitize_user_name),
            lock: s.lock.clone(),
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
        let from = p.history.from.unwrap_or(0);
        let on_disk = PastOnDisk {
            file: history.join(&p.history.file),
            bytes: p.history.bytes,
            from,
            start: p.history.start.unwrap_or(from),
            alt_entry: p.history.alt_entry,
            held_end: p.history.held_end,
        };
        if let Some(binding) = p.binding { bindings.insert(p.id.clone(), binding); }
        if let Some(profile) = p.profile.filter(|p| !p.is_empty()) {
            profiles.insert(p.id.clone(), profile);
        }
        plan.past.push(StoredPast {
            id: p.id,
            name: p.name,
            user_name: p.user_name.as_deref().and_then(sanitize_user_name),
            subtitle: p.subtitle.as_deref().and_then(sanitize_user_name),
            lock: p.lock.clone(),
            cwd: p.cwd,
            created_at: p.created_at,
            last_active_at: p.last_active_at,
            closed_at: p.closed_at,
            scrollback: Vec::new(),
            on_disk: Some(on_disk),
        });
    }
    Ok(Some(SplitReading { plan, on_disk, migrated_from: index.migrated_from, tab_order: index.tab_order, groups: index.groups, bindings, profiles, tab_marks, untouched, problems }))
}

/// One open tab in a save: who it is, and what of its history the save
/// brings.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenSave {
    pub id: String,
    pub name: String,
    pub user_name: Option<String>,
    pub subtitle: Option<String>,
    pub lock: Option<crate::session_lock::Lock>,
    pub cwd: String,
    pub created_at: String,
    pub alive: bool,
    /// The profile the tab was opened with; none: the shell of `+`.
    pub profile: Option<String>,
    pub binding: Option<crate::profiles::runtime::Binding>,
    /// The tab is pinned; the colour of its own (BT-003 FR-79).
    pub pinned: bool,
    pub color: Option<String>,
    /// Nothing was typed into it yet (BT-003 FR-82).
    pub untouched: bool,
    /// The history that is to be kept is `start..from + bytes.len()` of
    /// the session's stream…
    pub start: u64,
    /// …of which `from..` is brought along: everything behind what an
    /// earlier save brought (`from == start`: all of it).
    pub from: u64,
    pub bytes: Vec<u8>,
    pub alt_entry: Option<u64>,
    pub held_end: Option<u64>,
    /// The places found in what is brought ([`Mark`]): written beside
    /// the history, for reading an older part of it.
    pub marks: Vec<Mark>,
    /// The tab is a past session that was opened again: its history
    /// file is that session's, taken over.
    pub adopt: Option<Arc<Adopt>>,
}

/// A tab's history as it was when the tab was closed, for a store that
/// keeps it whole (Issue #140): the tab's last save — what the store had
/// not got of the history yet, and where memory's part of it began.
#[derive(Debug, Clone, PartialEq)]
pub struct Closed {
    pub last: OpenSave,
    /// The stream offset the history on disk began at.
    pub disk_from: u64,
}

/// The past session a tab was opened again from: whose history file the
/// tab's becomes. `closed`: that session was closed in this run, and its
/// last save may not have been written yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Adopt {
    pub past_id: String,
    pub closed: Option<Closed>,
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
        if self.from > earlier.end() {
            return false;
        }
        let mut marks = earlier.marks.clone();
        marks.append(&mut self.marks);
        self.marks = marks;
        // (The earlier one says more of what is taken over, or the same.)
        if earlier.adopt.as_ref().is_some_and(|adopt| adopt.closed.is_some()) || self.adopt.is_none() {
            self.adopt = earlier.adopt.clone();
        }
        if self.from <= earlier.from {
            return true; // begins where the earlier one began, or before
        }
        let mut bytes = Vec::with_capacity(earlier.bytes.len() + self.bytes.len());
        // (What both bring is the same.)
        bytes.extend_from_slice(&earlier.bytes[..(self.from - earlier.from) as usize]);
        bytes.extend_from_slice(&self.bytes);
        self.bytes = bytes;
        self.from = earlier.from;
        true
    }
}

/// What one save writes.
#[derive(Debug, Default)]
pub struct Snapshot {
    /// The groups of tabs, as they are.
    pub groups: Vec<crate::tabs::Group>,
    pub open: Vec<OpenSave>,
    pub past: Vec<Arc<PastRecord>>,
    /// The tabs of `open` whose PTY a holder keeps, with the end of what is
    /// brought of each (BT-003 FR-87).
    pub kept: Vec<KeptSave>,
    /// The tabs of `open` that wait, because it is not certain what an earlier
    /// host left of their PTYs: their histories stay as they are, whole.
    pub held: Vec<String>,
    /// PTYs that nothing is wanted of once this is on disk.
    pub over: Vec<Link>,
    /// No other one follows: another process goes on with what this says.
    pub last: bool,
}

/// The other end of a PTY that a holder keeps.
#[derive(Clone)]
pub struct Link(pub Arc<dyn crate::pty::Retained>);
impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Link({})", self.0.identity().birth)
    }
}

#[derive(Debug)]
pub struct KeptSave {
    pub link: Link,
    pub place: recovery::Retained,
    /// The state of its terminal there, if that is not on disk yet.
    pub terminal: Option<crate::coordinator::follow::Recorded>,
}

impl Snapshot {
    /// This snapshot in place of `earlier`, which was not written: each
    /// session's bytes joined. Sessions whose bytes do not join are
    /// counted — the caller has to bring them whole.
    pub fn take_over(&mut self, earlier: &Snapshot) -> usize {
        let mut apart = 0;
        // (Of a tab that is still open this has the later place.)
        self.over.extend(earlier.over.iter().cloned());
        // A close moves the last save to the past record. Only the queued
        // snapshot knows which earlier bytes it inherited (#266). Preserve
        // that record across further saves, up to and including a reopen.
        let closed: HashMap<_, _> = earlier.past.iter()
            .filter(|p| p.closed.is_some())
            .map(|p| (p.id.as_str(), p))
            .collect();
        for past in &mut self.past {
            if past.closed.is_none() {
                continue;
            }
            if let Some(before) = closed.get(past.id.as_str()) {
                Arc::clone_from(past, before);
            } else if let Some(before) = earlier.open.iter().find(|o| o.id == past.id) {
                let last = &mut Arc::make_mut(past).closed.as_mut().unwrap().last;
                if !last.take_over(before) {
                    apart += 1;
                }
            }
        }
        for open in &mut self.open {
            if let Some(before) = earlier.open.iter().find(|o| o.id == open.id) {
                if !open.take_over(before) {
                    apart += 1;
                }
            } else if let Some(adopt) = &mut open.adopt {
                if let Some(before) = closed.get(adopt.past_id.as_str()) {
                    *adopt = Arc::new(Adopt { past_id: before.id.clone(), closed: before.closed.clone() });
                }
            } else if open.from != 0 && open.from != open.start {
                // (A session the earlier one did not have began after
                // it: what it brings begins with its first byte — or
                // goes on from the past session's file it takes over.)
                apart += 1;
            }
        }
        apart
    }
}

/// Below this much free space on the store's volume, histories are no
/// longer kept whole (Issue #140, decision 1: only when the disk is
/// truly short)…
pub const SHORT_BELOW: u64 = 512 << 20;
/// …and from this much on they are again.
pub const EASED_FROM: u64 = 1 << 30;

/// Whether histories are kept whole, as the disk thread found it at its
/// last save: for the coordinator, which tells the pages.
#[derive(Debug, Default)]
pub struct Valve {
    stopped: AtomicBool,
    free: AtomicU64,
}

impl Valve {
    /// Keeping is stopped: the disk is short of space.
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// The free space that was found last, in bytes.
    pub fn free(&self) -> u64 {
        self.free.load(Ordering::Acquire)
    }
}

/// The free space on the volume that holds a directory (`None`: it
/// cannot be told).
#[derive(Clone)]
pub struct FreeSpace(Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>);

impl FreeSpace {
    pub fn new(ask: impl Fn(&Path) -> Option<u64> + Send + Sync + 'static) -> FreeSpace {
        FreeSpace(Arc::new(ask))
    }
}

impl std::fmt::Debug for FreeSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FreeSpace")
    }
}

/// The free space a user of the volume of `dir` can still write to.
pub fn free_space(dir: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let mut free = 0u64;
        // SAFETY: `wide` is NUL-terminated and outlives the call; `free`
        // is a valid place for the one value asked for.
        let ok = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
        (ok != 0).then_some(free)
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        // SAFETY: `path` is NUL-terminated and outlives the call; `stat`
        // is a valid place for what is asked for.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let ok = unsafe { libc::statvfs(path.as_ptr(), &mut stat) };
        (ok == 0).then(|| (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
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
    /// How much room the store's volume has ([`free_space`]).
    free: FreeSpace,
    valve: Arc<Valve>,
    /// The histories that, with the disk short of space, were begun
    /// again as their end only: such a file is begun again whenever it
    /// has grown, and what it held in front is let go. (Any other file
    /// is a whole history, and is kept — as an earlier piece.)
    ends: HashSet<String>,
    /// Histories whose marks could not be written: written anew (from
    /// what the next save brings) rather than left with a hole.
    marks_stale: HashSet<String>,
    /// The histories whose marks this writer wrote without a gap, from
    /// its first save of them on. For any other, marks may be missing
    /// in front of what is written next (a save that was not written:
    /// its bytes are brought again, its marks are not; a writer before
    /// this one that ended between a history and its marks): the next
    /// marks are written behind a [`MarkKind::Break`].
    marks_joined: HashSet<String>,
    /// Histories that a recovery record names a place in (BT-003 FR-87).
    /// Only while a save of retained seats is under way.
    proofs: HashMap<String, Proof>,
    /// The histories that this save leaves as they are ([`Snapshot::held`]),
    /// and what the index said of them before they had to wait. (Nobody
    /// writes to them meanwhile: it stays true.)
    waiting: HashMap<String, Option<HistoryRef>>,
    /// The histories whose files this writer knows to hold what the session's
    /// memory does, as far as both go: it wrote to them, or compared them.
    known: HashSet<String>,
    /// Since when a history could not be read, and how often it was tried.
    refused: HashMap<String, (Instant, u32)>,
    /// How long that may last.
    patience: Duration,
    /// By the past session's id: the file its history still has from when its
    /// tab was open. It could not be given the past session's name yet.
    elsewhere: HashMap<String, String>,
    /// By a past session's id: the one that it went on from itself, while its
    /// tab was open, and that it has not taken over yet.
    went_on: HashMap<String, String>,
    /// Those of the host before have been looked for.
    recalled: bool,
    /// The first byte of each history's file, at the last save.
    origins: HashMap<String, u64>,
    /// The histories this writer flushed after the last byte it wrote to
    /// them. What a writer before it left may never have reached the disk.
    flushed: HashSet<String>,
    /// The histories that a write or a flush failed for, and the stream
    /// offset up to which they were good before. What lies behind it may be
    /// right to read and never get to the disk, however often it is flushed.
    suspect: HashMap<String, u64>,
    /// The histories of the host before of which nothing is known to be bad or
    /// good: their record is there, and could not be read. No receipt.
    unread: HashSet<String>,
    /// The open histories that the last save could not write.
    failed: HashSet<String>,
    /// The last save got as far as its index.
    indexed: bool,
}

/// What a save must leave of a history that a recovery record speaks of.
#[derive(Debug, Clone, Copy)]
struct Proof {
    /// The first byte that the record proves its place with: however short
    /// the disk is, the file keeps what follows it, and never leaves its
    /// name for a moment.
    from: u64,
    /// The history is whole up to here, and has to go on from here. The
    /// holder still has what follows.
    reached: u64,
    /// There is a record.
    recorded: bool,
}

/// Every step of a save that changes the disk passes here, so that a test
/// can stop the save at each of them.
#[cfg(not(test))]
mod fault {
    use super::*;
    #[inline(always)]
    pub(super) fn step() -> io::Result<()> {
        Ok(())
    }
    #[inline(always)]
    pub(super) fn put(file: &mut fs::File, bytes: &[u8]) -> io::Result<()> {
        file.write_all(bytes)
    }
    #[inline(always)]
    pub(super) fn open(path: &Path) -> io::Result<fs::File> {
        fs::File::open(path)
    }
    #[inline(always)]
    pub(super) fn link(from: &Path, to: &Path) -> io::Result<()> {
        fs::hard_link(from, to)
    }
}
#[cfg(test)]
pub(crate) mod fault;

fn write_private(path: &Path, parts: &[&[u8]]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    fault::step()?;
    let mut file = options.open(path)?;
    for part in parts {
        fault::put(&mut file, part)?;
    }
    fault::step()?;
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
            marks_stale: HashSet::new(),
            free: FreeSpace::new(free_space),
            valve: Arc::new(Valve::default()),
            ends: HashSet::new(),
            marks_joined: HashSet::new(),
            proofs: HashMap::new(),
            waiting: HashMap::new(),
            known: HashSet::new(),
            refused: HashMap::new(),
            patience: REFUSED_AT_MOST,
            elsewhere: HashMap::new(),
            went_on: HashMap::new(),
            recalled: false,
            origins: HashMap::new(),
            flushed: HashSet::new(),
            suspect: HashMap::new(),
            unread: HashSet::new(),
            failed: HashSet::new(),
            indexed: false,
        }
    }

    /// The same writer, told how to find the free space and where to
    /// say what it found.
    pub fn with_valve(mut self, valve: Arc<Valve>, free: FreeSpace) -> Writer {
        self.valve = valve;
        self.free = free;
        self
    }

    /// Whether histories are kept whole from here on: not while the
    /// volume has less than [`SHORT_BELOW`] free, and again once it has
    /// [`EASED_FROM`]. (Where the free space cannot be told, nothing
    /// changes.)
    fn judge(&mut self) -> bool {
        let stopped = self.valve.stopped();
        let Some(free) = (self.free.0)(&self.dir) else { return stopped };
        self.valve.free.store(free, Ordering::Release);
        let now = if stopped { free < EASED_FROM } else { free < SHORT_BELOW };
        if now != stopped {
            self.valve.stopped.store(now, Ordering::Release);
        }
        if !now {
            self.ends.clear();
        }
        now
    }

    /// The disk is short of space: the file `name` is not to grow. Where
    /// it holds more than twice what memory keeps of the history
    /// (`keep..` of the stream), it is begun again with that end. A
    /// whole history is not lost by it: the file stays, as an earlier
    /// piece. What a file that was begun again so held in front is let
    /// go — the stretch that is not kept.
    fn hold_back(&mut self, name: &str, open: &OpenSave) -> io::Result<()> {
        let (keep, span) = (open.start.min(open.from), open.end().saturating_sub(open.start));
        let proven = self.proofs.contains_key(name);
        // (What a write that failed left behind is not to become a piece of
        // the history: nothing would ever put it right there. It is taken
        // off where what is brought has it.)
        if let Some(&good) = self.suspect.get(name).filter(|&&good| !proven && open.from <= good) {
            self.cut_back(name, good)?;
        }
        let Some(state) = self.state(name) else { return Ok(()) };
        let end = state.origin + state.len;
        let proof = self.proofs.get(name).map(|proof| proof.from);
        let keep = keep.min(proof.unwrap_or(keep)).clamp(state.origin, end);
        if keep - state.origin <= span.max(64 << 10) {
            return Ok(());
        }
        let suspect = self.suspect.get(name).copied();
        // (The next save mends the file of a seat first.)
        if proven && (suspect.is_some() || self.unread.contains(name)) {
            return Ok(());
        }
        let first = !self.ends.contains(name);
        if first && proven && !self.piece_beside(name, state) {
            return Ok(());
        }
        let (_, tail) = read_history_file(&self.dir.join(name), keep)?;
        match first && !proven {
            true => self.begin_again(name, state, keep, &tail)?,
            false => self.rewrite(name, keep, &tail)?,
        }
        // (A copy of the file's own bytes is no better than they were.)
        if let Some(good) = suspect {
            self.suspect.insert(name.to_string(), good.max(keep));
        }
        self.ends.insert(name.to_string());
        Ok(())
    }

    /// [`Writer::set_piece_aside`] for a file whose end is about to take
    /// its place: it gets the piece's name as well, and keeps its own until
    /// then. `false`: it cannot have two names (a file system without hard
    /// links). Then it stays as it is, and grows: under the piece's name
    /// alone it would prove nothing if what is to take its place is never
    /// written.
    fn piece_beside(&mut self, name: &str, state: FileState) -> bool {
        let end = state.origin + state.len;
        let piece = Piece { file: piece_name(name, state.origin, end), from: state.origin, end };
        let path = self.dir.join(&piece.file);
        // (A save that ended here once left it.)
        let _ = fs::remove_file(&path);
        let linked = fault::link(&self.dir.join(name), &path).is_ok();
        self.pieces(name);
        let pieces = self.pieces.get_or_insert_with(HashMap::new).entry(name.to_string()).or_default();
        pieces.retain(|p| p.file != piece.file);
        if linked {
            pieces.push(piece);
            let _ = fs::rename(self.dir.join(marks_name(name)), self.dir.join(marks_name(&piece_name(name, state.origin, end))));
        }
        linked
    }

    /// A writer for the same store that knows nothing of what is on disk
    /// (the files were moved away).
    pub fn fresh(&self) -> Writer {
        Writer { files: HashMap::new(), past: HashSet::new(), doomed: HashSet::new(), pieces: None, marks_stale: HashSet::new(), ends: HashSet::new(), marks_joined: HashSet::new(), proofs: HashMap::new(), waiting: HashMap::new(), known: HashSet::new(), refused: HashMap::new(), patience: self.patience, elsewhere: HashMap::new(), went_on: HashMap::new(), recalled: true, origins: HashMap::new(), flushed: HashSet::new(), suspect: HashMap::new(), unread: HashSet::new(), failed: HashSet::new(), indexed: false, free: self.free.clone(), valve: self.valve.clone(), index: self.index.clone(), dir: self.dir.clone(), migrated_from: self.migrated_from.clone(), resync: self.resync.clone() }
    }

    pub fn set_migrated_from(&mut self, stamp: Option<V1Stamp>) {
        self.migrated_from = stamp;
    }

    /// What the file `name` holds, from memory or from its header.
    fn state(&mut self, name: &str) -> Option<FileState> {
        if let Some(state) = self.files.get(name) {
            return Some(*state);
        }
        self.read_state(name).ok().flatten()
    }

    /// [`Writer::state`], which tells a file that cannot be read just now
    /// from none (or none that is a history).
    fn read_state(&mut self, name: &str) -> io::Result<Option<FileState>> {
        if let Some(state) = self.files.get(name) {
            return Ok(Some(*state));
        }
        let none = |kind| move |e: io::Error| if e.kind() == kind { Ok(None) } else { Err(e) };
        let mut file = match fault::open(&self.dir.join(name)) {
            Ok(file) => file,
            Err(e) => return none(io::ErrorKind::NotFound)(e),
        };
        let mut head = [0u8; HEADER];
        if let Err(e) = file.read_exact(&mut head) {
            return none(io::ErrorKind::UnexpectedEof)(e);
        }
        if &head[..8] != MAGIC {
            return Ok(None);
        }
        let Some(len) = file.metadata()?.len().checked_sub(HEADER as u64) else { return Ok(None) };
        let state = FileState { origin: u64::from_le_bytes(head[8..].try_into().expect("eight bytes")), len };
        self.files.insert(name.to_string(), state);
        Ok(Some(state))
    }

    fn rewrite(&mut self, name: &str, origin: u64, bytes: &[u8]) -> io::Result<()> {
        let path = self.dir.join(name);
        let tmp = with_suffix(&path, ".tmp");
        // (Whatever happens to the file from here on, what memory says
        // about it is no longer known to be true.)
        self.files.remove(name);
        write_private(&tmp, &[&header(origin), bytes])?;
        fault::step()?;
        fs::rename(&tmp, &path)?;
        self.flushed.insert(name.to_string());
        self.suspect.remove(name);
        self.unread.remove(name);
        self.files.insert(name.to_string(), FileState { origin, len: bytes.len() as u64 });
        Ok(())
    }

    /// `bytes` after the first `keep` bytes of what the file holds.
    fn append(&mut self, name: &str, state: FileState, keep: u64, bytes: &[u8]) -> io::Result<()> {
        self.files.remove(name);
        self.flushed.remove(name);
        let end = state.origin + keep;
        let good = self.suspect.get(name).map_or(end, |&good| good.min(end));
        self.suspect.insert(name.to_string(), good);
        let mut file = fs::OpenOptions::new().write(true).open(self.dir.join(name))?;
        // At the end that is asked for — not wherever a write that
        // failed half-way left it.
        fault::step()?;
        file.set_len(HEADER as u64 + keep)?;
        file.seek(SeekFrom::End(0))?;
        fault::put(&mut file, bytes)?;
        fault::step()?;
        file.sync_all()?;
        if good == end {
            self.suspect.remove(name);
            if !self.unread.contains(name) {
                self.flushed.insert(name.to_string());
            }
        }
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
        if state.len == 0 {
            // (Nothing to keep. It stays until the next one has its place: a
            // history with pieces alone is not found by its name.)
            return Ok(());
        }
        let piece = Piece { file: piece_name(name, state.origin, state.origin + state.len), from: state.origin, end: state.origin + state.len };
        self.pieces(name);
        self.files.remove(name);
        fault::step()?;
        fs::rename(self.dir.join(name), self.dir.join(&piece.file))?;
        self.flushed.remove(name);
        self.suspect.remove(name);
        self.unread.remove(name);
        // (Its marks go with it: a piece is read as the file is.)
        if fs::rename(self.dir.join(marks_name(name)), self.dir.join(marks_name(&piece.file))).is_err() {
            let _ = fs::remove_file(self.dir.join(marks_name(name)));
        }
        self.pieces.get_or_insert_with(HashMap::new).entry(name.to_string()).or_default().push(piece);
        Ok(())
    }

    /// The history file `name`, unless it cannot be read just now: then it is
    /// not taken for none, and written over. One that stays like that is put
    /// out of the way, whole, so that its tab is saved again.
    fn there(&mut self, name: &str) -> io::Result<Option<FileState>> {
        let e = match self.read_state(name) {
            Ok(state) => {
                self.refused.remove(name);
                return Ok(state);
            }
            Err(e) => e,
        };
        // (No more files can be opened just now: that says nothing of this one.)
        let none_left: &[i32] = if cfg!(windows) { &[4, 8, 1450, 1455] } else { &[12, 23, 24] };
        if e.raw_os_error().is_some_and(|code| none_left.contains(&code)) {
            self.refused.remove(name);
            return Err(e);
        }
        let (since, times) = self.refused.entry(name.to_string()).or_insert_with(|| (Instant::now(), 0));
        *times += 1;
        if since.elapsed() < self.patience || *times < 10 || self.proofs.contains_key(name) || self.waiting.contains_key(name) {
            return Err(e);
        }
        let now = std::time::UNIX_EPOCH.elapsed().map_or(0, |now| now.as_millis());
        let aside = format!("unread-{now}-{name}");
        if fs::rename(self.dir.join(name), self.dir.join(&aside)).is_err() {
            return Err(e);
        }
        crate::log_warn!("session persistence: the history {name} cannot be read ({e}); it is kept as {aside}, and a new one is begun");
        self.refused.remove(name);
        self.flushed.remove(name);
        self.suspect.remove(name);
        self.unread.remove(name);
        self.known.remove(name);
        Ok(None)
    }

    /// The first time this writer sees the file `name`: where it has other
    /// bytes than what is brought, at the same places, it was longer than the
    /// start that made this memory knew. What is brought counts. (Not in front
    /// of what a record proves: then nothing here is what it seems, and
    /// nothing is taken off.)
    fn part(&mut self, name: &str, open: &OpenSave) -> io::Result<bool> {
        let Some(state) = self.state(name).filter(|_| !self.known.contains(name)) else { return Ok(false) };
        let end = open.end().min(state.origin + state.len);
        if open.from < state.origin || end <= open.from || self.holds(name, state, open, end - open.from)? {
            return Ok(false);
        }
        if self.proofs.get(name).is_some_and(|proof| proof.recorded && proof.reached > open.from) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the saved history is not this session's"));
        }
        self.append(name, state, open.from - state.origin, &[])?;
        Ok(true)
    }

    /// Whether the file `name` has the first `both` bytes of what is brought
    /// where they belong.
    fn holds(&self, name: &str, state: FileState, open: &OpenSave, both: u64) -> io::Result<bool> {
        let mut file = fs::File::open(self.dir.join(name))?;
        file.seek(SeekFrom::Start(HEADER as u64 + open.from - state.origin))?;
        let mut bytes = vec![0; both as usize];
        file.read_exact(&mut bytes)?;
        Ok(bytes == open.bytes[..both as usize])
    }

    /// The tabs `held` wait from this save on, or still do.
    fn leave(&mut self, held: &[String]) {
        let names: HashSet<String> = held.iter().map(|id| file_name("open", id)).collect();
        self.waiting.retain(|name, _| names.contains(name));
        if names.iter().all(|name| matches!(self.waiting.get(name), Some(Some(_)))) {
            return;
        }
        let said = match load_index(&self.index) {
            // (A host died between the two renames of a save.)
            Ok(None) => load_index(&with_suffix(&self.index, ".bak")),
            said => said,
        };
        let mut said: HashMap<String, HistoryRef> = match said {
            Ok(Some(index)) => index.sessions.into_iter().map(|s| (file_name("open", &s.id), s.history)).collect(),
            _ => HashMap::new(),
        };
        for name in names {
            let before = said.remove(&name).filter(|history| history.from.is_some() && history.file == name);
            let known = self.waiting.entry(name).or_insert(None);
            *known = known.take().or(before);
        }
    }

    /// The history of a tab that waits: what is on disk, whatever memory has
    /// of it. (It may have nothing: the host could not read it when it
    /// started.) `None`: there is no such file, and what is brought is all
    /// there is.
    fn left_as_it_is(&mut self, name: &str, open: &OpenSave) -> io::Result<Option<HistoryRef>> {
        let state = self.read_state(name);
        if let Ok(None) = state {
            return Ok(None);
        }
        let mut history = match (self.waiting.get(name).cloned().flatten(), state) {
            (Some(history), _) => history,
            (None, Ok(Some(state))) => {
                let end = state.origin + state.len;
                HistoryRef { file: name.to_string(), from: Some(state.origin), start: open.start.clamp(state.origin, end), end, earlier: Vec::new(), alt_entry: None, held_end: None }
            }
            (None, state) => return state.map(|_| None),
        };
        let pieces = self.pieces(name);
        if !pieces.is_empty() {
            history.earlier = pieces;
        }
        Ok(Some(history))
    }

    /// The file `name` becomes an earlier piece, and one with `bytes` takes its
    /// place. If that cannot be written it is what it was: a history has its
    /// name, or nothing finds it.
    fn begin_again(&mut self, name: &str, state: FileState, origin: u64, bytes: &[u8]) -> io::Result<()> {
        let suspect = self.suspect.get(name).copied();
        self.set_piece_aside(name, state)?;
        let Err(e) = self.rewrite(name, origin, bytes) else { return Ok(()) };
        let piece = piece_name(name, state.origin, state.origin + state.len);
        if state.len > 0 && fs::rename(self.dir.join(&piece), self.dir.join(name)).is_ok() {
            let _ = fs::rename(self.dir.join(marks_name(&piece)), self.dir.join(marks_name(name)));
            if let Some(pieces) = self.pieces.as_mut().and_then(|pieces| pieces.get_mut(name)) {
                pieces.retain(|p| p.file != piece);
            }
            if let Some(good) = suspect {
                self.suspect.insert(name.to_string(), good);
            }
        }
        Err(e)
    }

    /// One open tab's history; what the index is to say about it.
    ///
    /// The file is the whole history (Issue #140): it is appended to,
    /// and nothing is ever taken off its front. What memory keeps of the
    /// history (`open.start..`) is what the index says a start reads.
    fn save_open(&mut self, open: &OpenSave, saved: &mut Saved) -> io::Result<HistoryRef> {
        let name = file_name("open", &open.id);
        if self.waiting.contains_key(&name) {
            if let Some(history) = self.left_as_it_is(&name, open)? {
                return Ok(history);
            }
        }
        if self.there(&name)?.is_none() && self.pieces(&name).is_empty() {
            if let Some(adopt) = &open.adopt {
                self.adopt(&name, adopt, saved)?;
            }
        }
        let parted = self.part(&name, open)?;
        if self.valve.stopped() {
            self.hold_back(&name, open)?;
        }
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
        let mut cut_back = parted;
        // (A file that is written anew holds what was brought, and its
        // marks are the ones brought with it.)
        let was_end = state.map(|state| state.origin + state.len);
        let mut begun = false;
        let state = match state {
            // What is brought begins inside what the file holds, or at
            // its end: the file gets what it does not have yet. (Bytes
            // the file holds behind what is brought are not the
            // history's any more: memory is what says how it ends. But it
            // does not take back what a holder was told is saved.)
            Some(state)
                if state.origin <= open.from
                    && open.from <= state.origin + state.len
                    && self.proofs.get(&name).is_none_or(|proof| proof.reached <= open.end()) =>
            {
                let (file_end, end) = (state.origin + state.len, open.end());
                if end > file_end {
                    let new = &open.bytes[(file_end - open.from) as usize..];
                    self.append(&name, state, state.len, new)?;
                    saved.appended += 1;
                    saved.appended_bytes += new.len() as u64;
                } else if end < file_end {
                    self.append(&name, state, end - state.origin, &[])?;
                    cut_back = true;
                }
                self.files[&name]
            }
            // It begins in front of the file and reaches its end: all
            // the file holds is in it.
            Some(state) if open.from < state.origin && open.end() >= state.origin + state.len => {
                begun = true;
                self.rewrite(&name, open.from, &open.bytes)?;
                saved.rewritten += 1;
                saved.rewritten_bytes += open.bytes.len() as u64;
                self.files[&name]
            }
            // It begins behind the file's end, and it is all there is
            // (`from <= start`): nothing will ever bridge the two. The
            // file is kept, as an earlier piece. (Unless a holder still has
            // what is missing: then it has to be brought. Or the file has to
            // be mended first, see `hold_back`.)
            Some(state)
                if open.from <= open.start
                    && open.from > state.origin + state.len
                    && self.proofs.get(&name).is_none_or(|proof| open.from <= proof.reached && !self.suspect.contains_key(&name) && !self.unread.contains(&name)) =>
            {
                begun = true;
                self.begin_again(&name, state, open.from, &open.bytes)?;
                saved.rewritten += 1;
                saved.rewritten_bytes += open.bytes.len() as u64;
                self.files[&name]
            }
            Some(state) => {
                // What was brought does not fit what the file holds:
                // the file stays as it is, and the next save is asked
                // to bring everything. (Its marks are not brought again.)
                self.marks_joined.remove(&name);
                self.resync.fetch_add(1, Ordering::AcqRel);
                return Ok(said(self, state, open.start, None, None));
            }
            // No file: what is brought is written, when it is all there
            // is — it begins where memory's history does, or in front
            // of it (more came than memory keeps, before a first save).
            None if open.from <= open.start => {
                begun = true;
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
        // The marks of what was brought, beside the file. (Marks are
        // places in the stream: those of a file that was begun again
        // further on stay true, and are not looked at. Where the file
        // was cut back to what memory says, the marks behind the cut
        // are not true any more: they are written anew.)
        let anew = cut_back || begun || self.marks_stale.remove(&name);
        let marks_path = self.dir.join(marks_name(&name));
        if anew && open.marks.is_empty() {
            // (No marks: no file of them.)
            if fs::remove_file(&marks_path).is_err() && marks_path.exists() {
                self.marks_stale.insert(name.clone());
            }
        } else if anew || self.marks_joined.contains(&name) || !marks_path.exists() {
            self.write_marks(&name, &open.marks, anew);
        } else {
            // There are marks this writer does not know to be all there
            // are up to here: what it writes is not joined to them.
            let mut marks = vec![Mark { at: was_end.unwrap_or(open.from), kind: MarkKind::Break }];
            marks.extend_from_slice(&open.marks);
            self.write_marks(&name, &marks, false);
        }
        self.marks_joined.insert(name.clone());
        self.known.insert(name.clone());
        self.origins.insert(name.clone(), state.origin);
        Ok(said(self, state, open.start, open.alt_entry, open.held_end))
    }

    /// The history file of the tab that was closed, with the tab's last
    /// save in it: the whole history. Its name; `None` where the save
    /// cannot be joined to the file and there is nothing else to write.
    ///
    /// `memory`: what memory held of the history when the tab was closed
    /// (from `closed.last.start`). Where the last save does not fit what
    /// the file holds, it is what is written — beside what the file
    /// held, which stays as an earlier piece.
    fn closed_file(&mut self, closed: &Closed, memory: Option<&[u8]>, saved: &mut Saved) -> io::Result<Option<String>> {
        let last = &closed.last;
        let name = file_name("open", &last.id);
        if self.there(&name)?.is_none() && self.pieces(&name).is_empty() {
            if let Some(adopt) = &last.adopt {
                self.adopt(&name, adopt, saved)?;
            }
        }
        let fits = match self.there(&name)? {
            Some(state) => {
                let end = state.origin + state.len;
                (state.origin <= last.from && last.from <= end) || (last.from < state.origin && last.end() >= end) || (last.from == last.start && last.from > end)
            }
            None => last.from <= last.start,
        };
        if fits {
            self.save_open(last, saved)?;
            return Ok(Some(name));
        }
        let Some(memory) = memory else { return Ok(None) };
        let all = OpenSave { from: last.start, bytes: memory.to_vec(), marks: Vec::new(), adopt: None, ..last.clone() };
        self.save_open(&all, saved)?;
        Ok(self.state(&name).map(|_| name))
    }

    /// The history file `source` — with its marks and its earlier
    /// pieces — under the name `name` as well. (A second name for the
    /// same file, not a copy: the generation of the index before this
    /// one names `source`, which goes when no index names it any more.
    /// Where the file system has no such thing, it is copied.)
    fn link_history(&mut self, source: &str, name: &str) -> io::Result<()> {
        fn link(dir: &Path, from: &str, to: &str) -> io::Result<()> {
            let (from, to) = (dir.join(from), dir.join(to));
            let _ = fs::remove_file(&to);
            fs::hard_link(&from, &to).or_else(|_| fs::copy(&from, &to).map(|_| ()))
        }
        let state = self.state(source);
        let pieces = self.pieces(source);
        self.known.remove(name);
        self.files.remove(name);
        self.flushed.remove(name);
        self.suspect.remove(name);
        self.unread.remove(name);
        self.ends.remove(name);
        let main = pieces.is_empty() || state.is_some() || self.read_state(source)?.is_some();
        let mut mine = Vec::with_capacity(pieces.len());
        for piece in pieces {
            let file = piece_name(name, piece.from, piece.end);
            link(&self.dir, &piece.file, &file)?;
            if self.dir.join(marks_name(&piece.file)).exists() {
                let _ = link(&self.dir, &marks_name(&piece.file), &marks_name(&file));
            }
            mine.push(Piece { file, from: piece.from, end: piece.end });
        }
        // (The file itself last: with it the history counts as linked.)
        if main {
            link(&self.dir, source, name)?;
        }
        let _ = fs::remove_file(self.dir.join(marks_name(name)));
        if self.dir.join(marks_name(source)).exists() {
            // (Best effort, as the marks are.)
            let _ = link(&self.dir, &marks_name(source), &marks_name(name));
        }
        self.pieces(name);
        self.pieces.get_or_insert_with(HashMap::new).insert(name.to_string(), mine);
        if let Some(state) = state {
            self.files.insert(name.to_string(), state);
        }
        Ok(())
    }

    /// The history file `name` of a tab that is a past session opened
    /// again: that session's file, under the tab's name.
    fn adopt(&mut self, name: &str, adopt: &Adopt, saved: &mut Saved) -> io::Result<()> {
        let past = file_name("past", &adopt.past_id);
        let source = if self.read_state(&past)?.is_some() {
            Some(past)
        } else if let Some(closed) = &adopt.closed {
            // Closed and opened again before its last save was written.
            self.closed_file(closed, None, saved)?
        } else {
            None
        };
        // (Or it never got the past session's name.)
        let source = match source.or_else(|| self.elsewhere.get(&adopt.past_id).cloned()) {
            // (Nor was anything of it ever written.)
            Some(source) if self.read_state(&source)?.is_none() && self.pieces(&source).is_empty() => None,
            source => source,
        };
        // (But the session it went on from has something.)
        if let (None, Some(before)) = (&source, self.went_on.get(&adopt.past_id).cloned()) {
            self.adopt(name, &Adopt { past_id: before, closed: None }, saved)?;
        }
        if let Some(source) = source.filter(|source| source != name) {
            self.link_history(&source, name)?;
        }
        self.elsewhere.remove(&adopt.past_id);
        self.went_on.remove(&adopt.past_id);
        Ok(())
    }

    /// Append `marks` to the marks of the history file `name` (`anew`:
    /// in place of them). Best effort: without its marks a history is
    /// read on from further back, and is read all the same.
    fn write_marks(&mut self, name: &str, marks: &[Mark], anew: bool) {
        if marks.is_empty() && !anew {
            return;
        }
        let path = self.dir.join(marks_name(name));
        let mut records = Vec::with_capacity(marks.len() * 9);
        for mark in marks {
            records.extend_from_slice(&mark.at.to_le_bytes());
            records.push(mark.kind as u8);
        }
        // (Behind whole records only: a record that was cut short — the
        // product ended in the middle of writing it — is taken off, or
        // every record behind it would be read out of step.)
        // (Private to its owner, like the history beside it — also a
        // file an earlier version made, which did not see to that.)
        let mut options = fs::OpenOptions::new();
        options.create(true).write(true).truncate(anew);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let done = options.open(&path).and_then(|mut file| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            let len = file.metadata()?.len();
            let whole = len - len % 9;
            if whole != len {
                file.set_len(whole)?;
            }
            file.seek(SeekFrom::Start(whole))?;
            fault::put(&mut file, &records)
        });
        if done.is_err() {
            self.marks_stale.insert(name.to_string());
        }
    }

    /// Write `snapshot`: the histories first, then the index.
    pub fn save(&mut self, snapshot: &Snapshot) -> io::Result<Saved> {
        self.failed.clear();
        self.indexed = false;
        self.leave(&snapshot.held);
        let mut saved = Saved::default();
        let mut failed: Option<io::Error> = None;
        // A history that is to stay as it is, and nothing is known of it now.
        let mut unknown = false;
        if !std::mem::replace(&mut self.recalled, true) {
            // (Its tab may be opened again before the first save.)
            let before = load_index(&self.index).ok().flatten();
            let before = before.or_else(|| load_index(&with_suffix(&self.index, ".bak")).ok().flatten());
            let past = before.into_iter().flat_map(|index| index.past_sessions);
            self.elsewhere.extend(past.filter(|p| p.history.file.starts_with("open-")).map(|p| (p.id, p.history.file)));
        }
        // (Of the past sessions, and of those that a tab was opened again
        // from, also one that is closed by now. Which file a session has that
        // was closed and opened again, and what it went on from itself, only
        // one save says: this one may be refused.)
        let closed = |p: &&Arc<PastRecord>| !self.past.contains(&file_name("past", &p.id));
        let closed = snapshot.past.iter().filter(closed).filter_map(|p| p.closed.as_ref()).map(|closed| &closed.last);
        let mut wanted: HashSet<String> = snapshot.past.iter().map(|p| p.id.clone()).collect();
        for tab in snapshot.open.iter().chain(closed) {
            let mut next = tab.adopt.as_deref();
            while let Some(adopt) = next {
                wanted.insert(adopt.past_id.clone());
                next = None;
                if let Some(closed) = &adopt.closed {
                    self.elsewhere.insert(adopt.past_id.clone(), file_name("open", &closed.last.id));
                    next = closed.last.adopt.as_deref();
                    if let Some(before) = next {
                        self.went_on.insert(adopt.past_id.clone(), before.past_id.clone());
                    }
                }
            }
            let mut last = tab.adopt.as_ref().map(|adopt| &adopt.past_id);
            while let Some(before) = last.and_then(|id| self.went_on.get(id)) {
                wanted.insert(before.clone());
                last = Some(before);
            }
        }
        self.elsewhere.retain(|id, _| wanted.contains(id));
        self.went_on.retain(|id, _| wanted.contains(id));
        create_private_dir(&self.dir)?;
        self.judge();
        let mut sessions = Vec::with_capacity(snapshot.open.len());
        for open in &snapshot.open {
            let history = match self.save_open(open, &mut saved) {
                Ok(history) => {
                    if let Some(adopt) = &open.adopt {
                        self.elsewhere.remove(&adopt.past_id);
                        self.went_on.remove(&adopt.past_id);
                    }
                    history
                }
                Err(e) => {
                    // The other sessions are still saved; this one is
                    // brought whole the next time.
                    self.resync.fetch_add(1, Ordering::AcqRel);
                    let name = file_name("open", &open.id);
                    self.marks_joined.remove(&name);
                    self.failed.insert(name.clone());
                    let state = self.read_state(&name);
                    unknown |= state.is_err() && self.waiting.contains_key(&name);
                    failed.get_or_insert(e);
                    let earlier = self.pieces(&name);
                    match state {
                        Ok(Some(state)) => HistoryRef {
                            file: name,
                            from: Some(state.origin),
                            start: open.start.max(state.origin).min(state.origin + state.len),
                            end: state.origin + state.len,
                            earlier,
                            alt_entry: None,
                            held_end: None,
                        },
                        // (Not readable just now, but there, with what its
                        // record proves. How far it goes its own size says:
                        // no further than memory does.)
                        Err(_) => {
                            let proof = self.proofs.get(&name);
                            let reached = proof.map_or(open.start, |proof| proof.reached);
                            let start = open.start.min(reached);
                            HistoryRef { file: name.clone(), from: self.origins.get(&name).copied().or(proof.map(|proof| proof.from)).map(|from| from.min(start)), start, end: open.end().max(reached), earlier, alt_entry: None, held_end: None }
                        }
                        Ok(None) => HistoryRef { file: name, from: None, start: open.start, end: open.start, earlier, alt_entry: None, held_end: None },
                    }
                }
            };
            sessions.push(IndexSession {
                id: open.id.clone(),
                name: open.name.clone(),
                user_name: open.user_name.clone().filter(|s| !s.is_empty()),
                subtitle: open.subtitle.clone().filter(|s| !s.is_empty()),
                lock: open.lock.clone(),
                cwd: Some(open.cwd.clone()).filter(|s| !s.is_empty()),
                created_at: Some(open.created_at.clone()).filter(|s| !s.is_empty()),
                alive: open.alive,
                binding: open.binding.clone(),
                profile: open.profile.clone().filter(|s| !s.is_empty()),
                pinned: open.pinned,
                color: open.color.clone().filter(|c| crate::tabs::COLORS.contains(&c.as_str())),
                untouched: open.untouched,
                history,
            });
        }
        let mut past_sessions = Vec::with_capacity(snapshot.past.len());
        for p in &snapshot.past {
            let kept = p.on_disk.as_ref().and_then(|on_disk| on_disk.file.file_name()).map(|name| name.to_string_lossy().into_owned());
            let name = kept.unwrap_or_else(|| file_name("past", &p.id));
            if name.starts_with("open-") {
                self.elsewhere.insert(p.id.clone(), name.clone());
            }
            let mut history = PastRef { file: name.clone(), bytes: p.bytes() as u64, from: None, start: None, earlier: Vec::new(), alt_entry: None, held_end: None };
            if let Some(on_disk) = &p.on_disk {
                // By what the index said: it is not looked at. (A history
                // that was written from memory alone says no range.)
                if on_disk.from != 0 || on_disk.start != 0 {
                    history.from = Some(on_disk.from);
                    history.start = Some(on_disk.start);
                }
                history.alt_entry = on_disk.alt_entry;
                history.held_end = on_disk.held_end;
                history.earlier = self.pieces(&name);
                self.past.insert(name.clone());
            } else if let Some(closed) = &p.closed {
                // The file the tab had, whole, with the tab's last save
                // in it — under the past session's name.
                if !self.past.contains(&name) {
                    let there = self.state(&name).is_some_and(|state| state.origin + state.len >= closed.last.end());
                    let done = if there {
                        Ok(true)
                    } else {
                        self.closed_file(closed, Some(&p.scrollback), &mut saved).and_then(|source| match source {
                            Some(source) => self.link_history(&source, &name).map(|()| true),
                            None => Ok(false),
                        })
                    };
                    match done {
                        Ok(true) => {
                            self.elsewhere.remove(&p.id);
                            self.past.insert(name.clone());
                        }
                        Ok(false) => {}
                        Err(e) => {
                            // (It stays under the name it has, and the index
                            // says so, also for the next host.)
                            let there = file_name("open", &closed.last.id);
                            let earlier = self.pieces(&there);
                            // (Of a file that was to begin again, only the
                            // pieces may be there.)
                            if !earlier.is_empty() || fs::symlink_metadata(self.dir.join(&there)).is_ok() {
                                history.from = Some(closed.disk_from);
                                history.start = Some(closed.last.start);
                                history.bytes = closed.last.end().saturating_sub(closed.disk_from);
                                history.alt_entry = closed.last.alt_entry;
                                history.held_end = closed.last.held_end;
                                history.earlier = earlier;
                                history.file = there.clone();
                                self.elsewhere.insert(p.id.clone(), there);
                            }
                            failed.get_or_insert(e);
                        }
                    }
                }
                if let Some(state) = self.state(&name) {
                    let end = state.origin + state.len;
                    history.bytes = state.len;
                    history.from = Some(state.origin);
                    history.start = Some(closed.last.start.max(state.origin).min(end));
                    history.alt_entry = closed.last.alt_entry;
                    history.held_end = closed.last.held_end;
                    history.earlier = self.pieces(&name);
                }
            } else {
                // A past session never changes: its file is written once.
                let there = self.past.contains(&name) || self.state(&name).is_some_and(|s| s.len == p.scrollback.len() as u64);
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
                if self.files.contains_key(&name) {
                    self.past.insert(name.clone());
                }
            }
            past_sessions.push(IndexPast {
                id: p.id.clone(),
                name: p.name.clone(),
                user_name: p.user_name.clone().filter(|s| !s.is_empty()),
                subtitle: p.subtitle.clone().filter(|s| !s.is_empty()),
                lock: p.lock.clone(),
                cwd: Some(p.cwd.clone()).filter(|s| !s.is_empty()),
                created_at: Some(p.created_at.clone()).filter(|s| !s.is_empty()),
                last_active_at: p.last_active_at.clone().filter(|s| !s.is_empty()),
                closed_at: Some(p.closed_at.clone()).filter(|s| !s.is_empty()),
                binding: p.binding.clone(),
                profile: p.profile.clone().filter(|s| !s.is_empty()),
                history,
            });
        }
        sync_dir(&self.dir);

        if let Some(e) = failed.take_if(|_| unknown) {
            // (The index before this one may know: it stays.)
            return Err(e);
        }
        let index = Index { version: FORMAT, migrated_from: self.migrated_from.clone(), tab_order: true, groups: snapshot.groups.clone(), sessions, past_sessions };
        let mut text = serde_json::to_string_pretty(&index).expect("serialize the index");
        text.push('\n');
        saved.index_bytes = text.len() as u64;
        let tmp = with_suffix(&self.index, ".tmp");
        let bak = with_suffix(&self.index, ".bak");
        write_private(&tmp, &[text.as_bytes()])?;
        #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
        crate::supervisor::save_probe::before_index_swap(&tmp);
        if self.index.exists() {
            let _ = fault::step().and_then(|_| fs::rename(&self.index, &bak));
        }
        if let Err(e) = fault::step().and_then(|_| fs::rename(&tmp, &self.index)) {
            // The swap failed after the index was rotated away: put it
            // back, so that the store is not lost with this save.
            if !self.index.exists() && bak.exists() {
                let _ = fs::rename(&bak, &self.index);
            }
            return Err(e);
        }
        self.indexed = true;
        if let Some(dir) = self.index.parent() {
            sync_dir(dir);
        }

        let _ = fault::step();
        // Files nobody names: those that were nameless at the save before
        // as well go now. (While something is not written, not those of the
        // sessions there are, or that a tab goes on from: they may still be
        // needed for that.)
        wanted.extend(snapshot.open.iter().map(|open| open.id.clone()));
        let wanted: HashSet<String> = wanted.iter().filter(|_| failed.is_some()).flat_map(|id| [file_name("open", id), file_name("past", id)]).collect();
        let named: HashSet<&str> = index
            .sessions
            .iter()
            .flat_map(|s| std::iter::once(s.history.file.as_str()).chain(s.history.earlier.iter().map(|piece| piece.file.as_str())))
            .chain(index.past_sessions.iter().flat_map(|p| std::iter::once(p.history.file.as_str()).chain(p.history.earlier.iter().map(|piece| piece.file.as_str()))))
            .collect();
        let mut nameless = HashSet::new();
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                // (A history's marks go with its file.)
                let of = match name.strip_suffix(".marks") {
                    Some(stem) if name.starts_with("open-") || name.starts_with("past-") => format!("{stem}.log"),
                    _ => name.clone(),
                };
                let ours = (of.starts_with("open-") || of.starts_with("past-")) && of.ends_with(".log");
                if !ours || named.contains(of.as_str()) {
                    continue;
                }
                let whole = piece_of(&of).map_or(of, |(whole, _)| whole);
                if wanted.contains(&whole) || self.elsewhere.values().any(|name| *name == whole) {
                    continue;
                }
                if self.doomed.contains(&name) {
                    let _ = fs::remove_file(entry.path());
                    self.files.remove(&name);
                    self.flushed.remove(&name);
                    self.suspect.remove(&name);
                    self.unread.remove(&name);
                    self.known.remove(&name);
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

    mod model;
    mod recovery;
    mod retained;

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
        OpenSave { binding: None, profile: None, pinned: false, color: None, untouched: false,
            id: id.into(),
            name: format!("shell-{id}"),
            user_name: None,
            subtitle: None,
            lock: None,
            cwd: "/work".into(),
            created_at: "2026-12-04T10:00:00.000+09:00".into(),
            alive: true,
            start,
            from,
            bytes: bytes.to_vec(),
            alt_entry: None,
            held_end: None,
            marks: Vec::new(),
            adopt: None,
        }
    }

    fn past(id: &str, bytes: &[u8]) -> Arc<PastRecord> {
        Arc::new(PastRecord { binding: None, profile: None,
            id: id.into(),
            name: format!("shell-{id}"),
            user_name: Some("build".into()),
            subtitle: None,
            lock: None,
            cwd: "/work".into(),
            created_at: "2026-12-04T10:00:00.000+09:00".into(),
            last_active_at: None,
            closed_at: "2026-12-05T10:00:00.000+09:00".into(),
            scrollback: bytes.to_vec(),
            on_disk: None,
            closed: None,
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
        let first = w.save(&Snapshot { groups: vec![], open: vec![open("aaaa1111", 0, 0, b"PS> one\r\n")], past: vec![past("cccc3333", b"old\r\n")], ..Default::default() }).unwrap();
        assert_eq!((first.rewritten, first.appended), (2, 0));
        let read = dir.read();
        assert_eq!(read.plan.sessions.len(), 1);
        assert_eq!(read.plan.sessions[0].scrollback, b"PS> one\r\n");
        assert_eq!((read.plan.sessions[0].name.as_str(), read.plan.sessions[0].cwd.as_deref()), ("shell-aaaa1111", Some("/work")));
        assert_eq!(read.on_disk, [OnDisk { start: 0, saved: true, alt_entry: None, held_end: None, from: 0 }]);
        // The past session's history is where it is, and was not read
        // (FR-49): it is read when it is asked for.
        assert!(read.plan.past[0].scrollback.is_empty());
        assert_eq!(read.plan.past[0].on_disk, Some(PastOnDisk { file: dir.history("past-cccc3333.log"), bytes: 5, from: 0, start: 0, alt_entry: None, held_end: None }));
        assert_eq!((read.plan.past[0].bytes(), read.plan.past[0].history().unwrap()), (5, b"old\r\n".to_vec()));
        assert_eq!(read.plan.past[0].user_name.as_deref(), Some("build"));

        // The next save brings what came after: appended, and the past
        // session's file is not written again.
        let size = fs::metadata(dir.history("open-aaaa1111.log")).unwrap().len();
        let second = w.save(&Snapshot { groups: vec![], open: vec![open("aaaa1111", 0, 9, b"PS> two\r\n")], past: vec![past("cccc3333", b"old\r\n")], ..Default::default() }).unwrap();
        assert_eq!((second.appended, second.appended_bytes, second.rewritten), (1, 9, 0));
        assert_eq!(fs::metadata(dir.history("open-aaaa1111.log")).unwrap().len(), size + 9);
        assert_eq!(dir.read().plan.sessions[0].scrollback, b"PS> one\r\nPS> two\r\n");
        // Nothing to bring: nothing is written to the histories.
        let third = w.save(&Snapshot { groups: vec![], open: vec![open("aaaa1111", 0, 18, b"")], past: vec![past("cccc3333", b"old\r\n")], ..Default::default() }).unwrap();
        assert_eq!((third.appended, third.rewritten), (0, 0));
        assert_eq!(resync.load(Ordering::Acquire), 0);
        assert!(index_backup_path(&dir.store()).exists(), "the generation before is kept");
    }

    #[test]
    fn a_history_cut_at_its_front_is_read_from_the_cut() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"0123456789")], past: vec![], ..Default::default() }).unwrap();
        // The cut moved to 4; six more bytes came.
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 4, 10, b"abcdef")], past: vec![], ..Default::default() }).unwrap();
        let read = dir.read();
        assert_eq!(read.plan.sessions[0].scrollback, b"456789abcdef");
        assert_eq!(read.on_disk[0], OnDisk { start: 4, saved: true, alt_entry: None, held_end: None, from: 0 });
        // (The file still holds the four bytes in front: too few to
        // write it anew for.)
        assert_eq!(fs::metadata(dir.history("open-a.log")).unwrap().len(), 16 + 16);
    }

    /// BT-003 FR-58: the end of a history is read for a preview, a part
    /// of the stream by its offsets and no more than is asked for — the
    /// rest of the file is not read.
    #[test]
    fn the_end_of_a_history_file_is_read_by_itself() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        // A file that begins at 4 of the stream, and holds 4..16.
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 4, 4, b"456789abcdef")], past: vec![], ..Default::default() }).unwrap();
        let file = dir.history("open-a.log");
        assert_eq!(fs::metadata(&file).unwrap().len(), 16 + 12);
        // All of it, from where it is asked for; no more than the most.
        assert_eq!(read_past_end(&file, 4, None, 100).unwrap(), (4, b"456789abcdef".to_vec()));
        assert_eq!(read_past_end(&file, 10, None, 100).unwrap(), (10, b"abcdef".to_vec()));
        assert_eq!(read_past_end(&file, 4, None, 3).unwrap(), (13, b"def".to_vec()));
        // Up to an end: what lies behind it is not read either.
        assert_eq!(read_past_end(&file, 4, Some(10), 100).unwrap(), (4, b"456789".to_vec()));
        assert_eq!(read_past_end(&file, 4, Some(10), 2).unwrap(), (8, b"89".to_vec()));
        // Places the file does not hold are its nearest ones.
        assert_eq!(read_past_end(&file, 0, Some(99), 100).unwrap(), (4, b"456789abcdef".to_vec()));
        assert_eq!(read_past_end(&file, 4, Some(2), 100).unwrap(), (4, Vec::new()));
        assert_eq!(read_past_end(&file, 50, None, 100).unwrap(), (16, Vec::new()));
        assert_eq!(read_past_end(&file, 12, Some(10), 100).unwrap(), (10, Vec::new()));
        // No file, or not a history file: an error, as the other readers'.
        assert_eq!(read_past_end(&dir.history("none.log"), 0, None, 100).unwrap_err().kind(), io::ErrorKind::NotFound);
        fs::write(dir.history("other.log"), b"not a history file at all").unwrap();
        assert_eq!(read_past_end(&dir.history("other.log"), 0, None, 100).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    /// Issue #140: the file is the whole history. What memory no longer
    /// keeps of it stays in the file, however much that is.
    #[test]
    fn a_file_keeps_what_was_cut_off_the_history() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        let big: Vec<u8> = (0..3 * 1024 * 1024u32).map(|i| b'a' + (i % 23) as u8).collect();
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, &big)], past: vec![], ..Default::default() }).unwrap();
        let cut = big.len() as u64 - 100;
        let saved = w.save(&Snapshot { groups: vec![], open: vec![open("a", cut, big.len() as u64, b"tail")], past: vec![], ..Default::default() }).unwrap();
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
        let saved = w.save(&Snapshot { groups: vec![], open: vec![open("a", cut + 50, whole.len() as u64, b"!")], past: vec![], ..Default::default() }).unwrap();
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
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"0123456789")], past: vec![], ..Default::default() }).unwrap();
        for mut w in [w, writer(&dir).0] {
            let saved = w.save(&Snapshot { groups: vec![], open: vec![open("a", 6, 6, b"6789abc")], past: vec![], ..Default::default() }).unwrap();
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
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"0123456789")], past: vec![], ..Default::default() }).unwrap();
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 50, 50, b"later")], past: vec![], ..Default::default() }).unwrap();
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
                w.save(&Snapshot { groups: vec![], open: vec![open("a", 50, 55 + n, b"")], past: vec![], ..Default::default() }).unwrap();
                w.save(&Snapshot { groups: vec![], open: vec![open("a", 50, 55, b"")], past: vec![], ..Default::default() }).unwrap();
            }
            assert!(dir.history(earlier).is_file());
            let index: serde_json::Value = serde_json::from_slice(&fs::read(index_path(&dir.store())).unwrap()).unwrap();
            assert_eq!(index["sessions"][0]["history"]["earlier"][0]["file"], earlier);
        }
        // Until the session is gone: its pieces go with its file.
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 50, 55, b"")], past: vec![], ..Default::default() }).unwrap();
        w.save(&Snapshot { groups: vec![], open: vec![], past: vec![], ..Default::default() }).unwrap();
        w.save(&Snapshot { groups: vec![], open: vec![], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(dir.names(), Vec::<String>::new());
    }

    #[test]
    fn bytes_that_do_not_start_where_the_file_ends_ask_for_everything() {
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"0123456789")], past: vec![], ..Default::default() }).unwrap();
        // A save was lost in between: these bytes start at 15.
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 15, b"later")], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(resync.load(Ordering::Acquire), 1);
        // The file was left alone, and the index says what it holds.
        assert_eq!(dir.read().plan.sessions[0].scrollback, b"0123456789");
        // Everything, brought again: the file is that.
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"0123456789abcdelater")], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(dir.read().plan.sessions[0].scrollback, b"0123456789abcdelater");
        assert_eq!(resync.load(Ordering::Acquire), 1);
    }

    #[test]
    fn a_writer_that_starts_on_files_that_are_there_appends_to_them() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 3, 3, b"3456789")], past: vec![past("p", b"past")], ..Default::default() }).unwrap();
        // A new process: what the files hold is read from them.
        let (mut w, resync) = writer(&dir);
        let saved = w.save(&Snapshot { groups: vec![], open: vec![open("a", 3, 10, b"ab")], past: vec![past("p", b"past")], ..Default::default() }).unwrap();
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
        w.save(&Snapshot { groups: vec![], open: vec![first], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(dir.read().on_disk[0].alt_entry, Some(0));
        let mut file = fs::OpenOptions::new().append(true).open(dir.history("open-a.log")).unwrap();
        file.write_all(b" more\x1b[?1049l").unwrap();
        drop(file);
        let read = dir.read();
        assert_eq!(read.plan.sessions[0].scrollback, b"\x1b[?1049hframe more\x1b[?1049l");
        // (Where it ends now is not what the index knew.)
        assert_eq!(read.on_disk[0], OnDisk { start: 0, saved: true, alt_entry: None, held_end: None, from: 0 });
    }

    #[test]
    fn a_history_file_that_is_missing_or_damaged_costs_that_history_only() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"aaa"), open("b", 0, 0, b"bbb"), open("c", 0, 0, b"ccc")], past: vec![past("p", b"past")], ..Default::default() }).unwrap();
        fs::remove_file(dir.history("open-a.log")).unwrap();
        fs::write(dir.history("open-b.log"), b"not a history file").unwrap();
        fs::write(dir.history("past-p.log"), b"").unwrap();
        let read = dir.read();
        assert_eq!(read.plan.sessions.iter().map(|s| s.scrollback.clone()).collect::<Vec<_>>(), [b"".to_vec(), b"".to_vec(), b"ccc".to_vec()]);
        assert_eq!(read.on_disk[0], OnDisk { start: 3, saved: false, alt_entry: None, held_end: None, from: 3 });
        // (A past session's file is not looked at by a start: that it
        // cannot be read shows when the session is opened.)
        assert!(read.plan.past[0].history().is_err());
        assert_eq!(read.problems.len(), 2, "{:?}", read.problems);
        // The save that follows writes them anew (everything is brought
        // for a history that no file holds).
        let (mut w, resync) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 3, 3, b"new"), open("b", 3, 3, b"new"), open("c", 0, 3, b"+")], past: vec![past("p", b"past")], ..Default::default() }).unwrap();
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
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"aaa"), open("b", 0, 0, b"bbb")], past: vec![], ..Default::default() }).unwrap();
        // `b` was closed: it is a past session now.
        let closed = Snapshot { groups: vec![], open: vec![open("a", 0, 3, b"")], past: vec![past("b", b"bbb")], ..Default::default() };
        w.save(&closed).unwrap();
        // The index before this one (in `.bak`) still names the open
        // tab's file: it stays for one more save.
        assert_eq!(dir.names(), ["open-a.log", "open-b.log", "past-b.log"]);
        w.save(&closed).unwrap();
        assert_eq!(dir.names(), ["open-a.log", "past-b.log"]);
        // A file that is not one of ours is never touched.
        fs::write(dir.history("notes.txt"), b"mine").unwrap();
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 3, b"")], past: vec![], ..Default::default() }).unwrap();
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 3, b"")], past: vec![], ..Default::default() }).unwrap();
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
        w.save(&Snapshot { groups: vec![], open: vec![open("../../etc", 0, 0, b"safe")], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(dir.names().len(), 1);
        assert_eq!(dir.read().plan.sessions[0].id, "../../etc");
    }

    #[test]
    fn a_save_that_was_not_written_is_taken_over_by_the_next() {
        // Appends join.
        let mut later = Snapshot { groups: vec![], open: vec![open("a", 0, 10, b"cd")], past: vec![], ..Default::default() };
        assert_eq!(later.take_over(&Snapshot { groups: vec![], open: vec![open("a", 0, 8, b"ab")], past: vec![], ..Default::default() }), 0);
        assert_eq!((later.open[0].from, later.open[0].bytes.as_slice()), (8, b"abcd".as_slice()));
        // Memory's cut moved into what the earlier one brought: the file
        // is the whole history (Issue #140), and all of it is brought.
        let mut later = Snapshot { groups: vec![], open: vec![open("a", 9, 10, b"cd")], past: vec![], ..Default::default() };
        assert_eq!(later.take_over(&Snapshot { groups: vec![], open: vec![open("a", 0, 8, b"ab")], past: vec![], ..Default::default() }), 0);
        assert_eq!((later.open[0].start, later.open[0].from, later.open[0].bytes.as_slice()), (9, 8, b"abcd".as_slice()));
        // One that brings all memory holds, from where the earlier one
        // ended: what the earlier one brought is not in memory any more,
        // and is brought with it.
        let mut later = Snapshot { groups: vec![], open: vec![open("a", 5, 5, b"whole")], past: vec![], ..Default::default() };
        assert_eq!(later.take_over(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"01234")], past: vec![], ..Default::default() }), 0);
        assert_eq!((later.open[0].start, later.open[0].from, later.open[0].bytes.as_slice()), (5, 0, b"01234whole".as_slice()));
        // One that begins where the earlier one began, or before, has
        // all of it already.
        let mut later = Snapshot { groups: vec![], open: vec![open("a", 3, 3, b"34567")], past: vec![], ..Default::default() };
        assert_eq!(later.take_over(&Snapshot { groups: vec![], open: vec![open("a", 3, 4, b"45")], past: vec![], ..Default::default() }), 0);
        assert_eq!((later.open[0].from, later.open[0].bytes.as_slice()), (3, b"34567".as_slice()));
        // A session that began after the earlier snapshot, and put out
        // more than memory keeps before its first save.
        let mut later = Snapshot { groups: vec![], open: vec![open("n", 6, 0, b"0123456789")], past: vec![], ..Default::default() };
        assert_eq!(later.take_over(&Snapshot { groups: vec![], open: vec![], past: vec![], ..Default::default() }), 0);
        // Bytes that do not join, and a session the earlier one did not
        // have: counted.
        let mut later = Snapshot { groups: vec![], open: vec![open("a", 0, 12, b"cd"), open("b", 0, 4, b"x")], past: vec![], ..Default::default() };
        assert_eq!(later.take_over(&Snapshot { groups: vec![], open: vec![open("a", 0, 8, b"ab")], past: vec![], ..Default::default() }), 2);
    }

    /// Saves that queue up while the disk is busy, with more output than
    /// memory keeps between them: the file still gets every byte, in one
    /// piece.
    #[test]
    fn saves_that_were_not_written_lose_nothing_of_the_history() {
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"0123")], past: vec![], ..Default::default() }).unwrap();
        // Not written: 4..10, of which memory kept 8..10.
        let waiting = Snapshot { groups: vec![], open: vec![open("a", 8, 4, b"456789")], past: vec![], ..Default::default() };
        // The next one: 10..16, memory keeps 14..16.
        let mut next = Snapshot { groups: vec![], open: vec![open("a", 14, 10, b"abcdef")], past: vec![], ..Default::default() };
        assert_eq!(next.take_over(&waiting), 0);
        w.save(&next).unwrap();
        assert_eq!(fs::read(dir.history("open-a.log")).unwrap()[16..], b"0123456789abcdef"[..]);
        assert_eq!(dir.names(), ["open-a.log"]);
        assert_eq!(resync.load(Ordering::Acquire), 0);
        assert_eq!((dir.read().plan.sessions[0].scrollback.as_slice(), dir.read().on_disk[0].start), (&b"ef"[..], 14));
    }

    // --- an older part of a history (Issue #140) -------------------------

    const MIB: u64 = 1024 * 1024;

    /// A history as a session builds it, saved every `step` bytes; what
    /// it put out, and the store's directory.
    fn saved_history(dir: &TempDir, pieces: &[&[u8]], step: usize) -> Vec<u8> {
        let (mut w, _) = writer(dir);
        let mut history = crate::scrollback::History::default();
        history.keep_unsaved(true);
        let (mut all, mut saved) = (Vec::new(), 0usize);
        let mut save = |history: &mut crate::scrollback::History, all: &Vec<u8>, saved: &mut usize| {
            let mut o = open("a", history.base() as u64, *saved as u64, &all[*saved..]);
            o.marks = history.take_marks();
            history.take_unsaved();
            history.mark_saved(all.len());
            w.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
            *saved = all.len();
        };
        for piece in pieces {
            for chunk in piece.chunks(4096) {
                history.push(chunk, 256 * 1024);
                all.extend_from_slice(chunk);
                if all.len() - saved >= step {
                    save(&mut history, &all, &mut saved);
                }
            }
        }
        save(&mut history, &all, &mut saved);
        all
    }

    fn lines(bytes: usize, tag: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes + 64);
        let mut n = 0;
        while out.len() < bytes {
            n += 1;
            out.extend_from_slice(format!("\x1b[32m{n:07}\x1b[0m {tag} compiling module::path::item\r\n").as_bytes());
        }
        out
    }

    fn older(dir: &TempDir, before: u64, max: u64) -> Result<OlderPart, OlderError> {
        read_older(&history_dir(&dir.store()), "a", before, max, 256 * 1024, (before, &[]))
    }

    /// Asked for again and again from where the last answer began, the
    /// parts are the whole history: each begins at a line's start with
    /// no attribute set, none is longer than what was asked for, and the
    /// last one says that nothing is older.
    #[test]
    fn older_parts_are_the_history_in_pieces_that_begin_at_a_lines_start() {
        let dir = TempDir::new();
        let all = saved_history(&dir, &[&lines(5 * MIB as usize, "plain")], 300 * 1024);
        assert!(fs::metadata(dir.history("open-a.marks")).unwrap().len() >= 9 * 15, "the marks were not written");
        for marks in [true, false] {
            if !marks {
                // A history from before there were marks: read all the same.
                fs::remove_file(dir.history("open-a.marks")).unwrap();
            }
            let mut before = all.len() as u64 - 200 * 1024;
            let mut parts = Vec::new();
            loop {
                let part = older(&dir, before, MIB).unwrap();
                assert!(part.from < before && before - part.from <= MIB, "{}..{before}", part.from);
                assert_eq!(part.bytes, all[part.from as usize..before as usize]);
                assert_eq!(part.more, part.from > 0);
                if part.from > 0 {
                    assert!(before - part.from > MIB - 64 * 1024, "a part of {} bytes", before - part.from);
                    assert_eq!(all[part.from as usize - 1], b'\n');
                    assert!(all[..part.from as usize].ends_with(b"item\r\n"), "after a line that reset the colour");
                }
                parts.push(part.from);
                before = part.from;
                if !part.more {
                    break;
                }
            }
            assert_eq!(parts.len(), 5, "{parts:?}");
            assert!(matches!(older(&dir, 0, MIB), Err(OlderError::Gone)));
            assert!(matches!(read_older(&history_dir(&dir.store()), "a", all.len() as u64 + 1, MIB, 1 << 18, (all.len() as u64, &[])), Err(OlderError::NotAPlace)));
        }
        assert!(matches!(read_older(&history_dir(&dir.store()), "nobody", 10, MIB, 1 << 18, (10, &[])), Err(OlderError::NoFile)));
    }

    /// A full-screen program that ran and ended: nothing of it is in an
    /// older part, however much it wrote — and it is not read.
    #[test]
    fn an_older_part_leaves_out_alt_screen_spans_that_ended() {
        let dir = TempDir::new();
        let (first, second) = (lines(300 * 1024, "first"), lines(300 * 1024, "second"));
        let mut span = b"\x1b[?1049h\x1b[H\x1b[2J".to_vec();
        while span.len() < 3 * MIB as usize {
            span.extend_from_slice(b"\x1b[3;9H\x1b[31mworking\x1b[0m ");
        }
        span.extend_from_slice(b"\x1b[?1049l");
        let all = saved_history(&dir, &[&first, &span, &second], 200 * 1024);
        let part = older(&dir, all.len() as u64, MIB).unwrap();
        assert_eq!((part.from, part.more), (0, false));
        assert!(part.bytes == [&first[..], &second[..]].concat(), "{} bytes", part.bytes.len());
        // A part that ends inside what came before the span.
        let part = older(&dir, first.len() as u64, MIB).unwrap();
        assert_eq!((part.from, part.bytes.as_slice()), (0, &first[..]));
    }

    /// A span that a restore marker ended, keeping its last screen: the
    /// part gives the entry and the span's end, as a replay does.
    #[test]
    fn an_older_part_gives_the_last_screen_a_marker_kept() {
        let dir = TempDir::new();
        let first = lines(100 * 1024, "first");
        let mut span = b"\x1b[?1049h\x1b[H\x1b[2J".to_vec();
        while span.len() < 2 * MIB as usize {
            span.extend_from_slice(b"\x1b[3;9Hworking ");
        }
        // The session as it is restored: the marker after the history.
        let (mut w, _) = writer(&dir);
        let mut history = crate::scrollback::History::default();
        history.keep_unsaved(true);
        history.push(&first, 256 * 1024);
        history.push(&span, 256 * 1024);
        let stored = [&first[..], &span[..]].concat();
        let marker = crate::restore::restore_suffix(&stored);
        assert!(marker.windows(crate::scrollback::KEEP_SCREEN.len()).any(|w| w == crate::scrollback::KEEP_SCREEN.as_bytes()), "the marker keeps no screen");
        history.append_marker(&marker);
        let after = lines(300 * 1024, "after");
        history.push(&after, 256 * 1024);
        let all = [&stored[..], &marker[..], &after[..]].concat();
        let mut o = open("a", history.base() as u64, 0, &all);
        o.marks = history.take_marks();
        w.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();

        let part = older(&dir, all.len() as u64, MIB).unwrap();
        assert_eq!(part.from, 0);
        assert!(part.bytes.starts_with(&first) && part.bytes.ends_with(&after));
        let middle = &part.bytes[first.len()..part.bytes.len() - after.len()];
        assert!(middle.starts_with(b"\x1b[?1049h") && middle.ends_with(&marker), "{} bytes of the span", middle.len());
        assert!(middle.len() <= 256 * 1024 + marker.len() + 64, "{} bytes of the span", middle.len());
    }

    /// Lines with no sequence in them.
    fn bare_lines(bytes: usize, tag: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes + 64);
        let mut n = 0;
        while out.len() < bytes {
            n += 1;
            out.extend_from_slice(format!("{n:07} {tag} a line with nothing set on it\r\n").as_bytes());
        }
        out
    }

    /// Every part from the history's end down to its first byte.
    fn all_parts(dir: &TempDir, end: u64, max: u64) -> Vec<(u64, Vec<u8>)> {
        let mut parts = Vec::new();
        let mut before = end;
        loop {
            let part = older(dir, before, max).unwrap();
            assert!(part.from < before, "{}..{before}", part.from);
            before = part.from;
            let more = part.more;
            parts.push((part.from, part.bytes));
            if !more {
                return parts;
            }
        }
    }

    /// The marks make reading quicker and decide nothing: a history that
    /// has none (or has lost some) gives the same parts. A full-screen
    /// program's span is left out and a kept last screen is given as its
    /// entry and its end, whether a mark says so or only the bytes do.
    #[test]
    fn older_parts_are_the_same_with_marks_and_without() {
        let dir = TempDir::new();
        let (first, second, third) = (lines(700 * 1024, "first"), lines(700 * 1024, "second"), lines(300 * 1024, "third"));
        let mut span = b"\x1b[?1049h\x1b[H\x1b[2J".to_vec();
        while span.len() < 3 * MIB as usize {
            span.extend_from_slice(b"\x1b[3;9H\x1b[31mworking\x1b[0m\r\n");
        }
        let mut kept = span.clone();
        span.extend_from_slice(b"\x1b[?1049l");
        // A span that a restore marker ended, keeping its last screen.
        let marker = crate::restore::restore_suffix(&kept);
        kept.extend_from_slice(&marker);
        let all = saved_history(&dir, &[&first, &span, &second, &kept, &third], 200 * 1024);
        assert!(fs::metadata(dir.history("open-a.marks")).unwrap().len() >= 9 * 6);
        let with = all_parts(&dir, all.len() as u64, MIB);
        for (from, bytes) in &with {
            assert!(bytes.len() as u64 <= MIB + 300 * 1024, "a part of {} bytes from {from}", bytes.len());
        }
        let text: Vec<u8> = with.iter().rev().flat_map(|(_, bytes)| bytes.iter().copied()).collect();
        assert!(text.starts_with(&first) && text.ends_with(&third));
        // Of the first span nothing; of the second its entry and its
        // last screen (no more than memory keeps), and the marker.
        let middle = &text[first.len()..text.len() - third.len()];
        assert!(middle.starts_with(&second), "{} bytes between", middle.len());
        let screen = &middle[second.len()..];
        assert!(screen.starts_with(b"\x1b[?1049h") && screen.ends_with(&marker) && screen.len() <= 256 * 1024 + marker.len() + 64, "{} bytes of the kept span", screen.len());

        // Without the marks; and with only the line marks (the spans'
        // marks lost).
        let marks = fs::read(dir.history("open-a.marks")).unwrap();
        fs::remove_file(dir.history("open-a.marks")).unwrap();
        let without = all_parts(&dir, all.len() as u64, MIB);
        assert!(without == with, "{:?} with marks, {:?} without", with.iter().map(|p| (p.0, p.1.len())).collect::<Vec<_>>(), without.iter().map(|p| (p.0, p.1.len())).collect::<Vec<_>>());
        let lines_only: Vec<u8> = marks.chunks_exact(9).filter(|r| r[8] == MarkKind::Line as u8).flatten().copied().collect();
        assert!(!lines_only.is_empty() && lines_only.len() < marks.len());
        fs::write(dir.history("open-a.marks"), &lines_only).unwrap();
        let some = all_parts(&dir, all.len() as u64, MIB);
        assert!(some == with, "{:?} with all marks, {:?} with the line marks", with.iter().map(|p| (p.0, p.1.len())).collect::<Vec<_>>(), some.iter().map(|p| (p.0, p.1.len())).collect::<Vec<_>>());
    }

    /// What memory supplies is read like what the file holds: a span in
    /// it is left out, though no mark of it has been written yet.
    #[test]
    fn an_older_part_leaves_out_a_span_that_only_memory_holds() {
        let dir = TempDir::new();
        let first = lines(200 * 1024, "first");
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, &first)], past: vec![], ..Default::default() }).unwrap();
        let mut rest = b"\x1b[?1049h".to_vec();
        while rest.len() < 300 * 1024 {
            rest.extend_from_slice(b"\x1b[3;9Hworking\r\n");
        }
        rest.extend_from_slice(b"\x1b[?1049l");
        let after = lines(100 * 1024, "after");
        rest.extend_from_slice(&after);
        let end = (first.len() + rest.len()) as u64;
        let part = read_older(&history_dir(&dir.store()), "a", end, MIB, 1 << 18, (first.len() as u64, &rest)).unwrap();
        assert_eq!(part.from, 0);
        assert!(part.bytes == [&first[..], &after[..]].concat(), "{} bytes", part.bytes.len());
    }

    /// A part begins where nothing is set. Output that sets a colour and
    /// never puts it back has no such line: the part begins at the start
    /// of a line in front of what was asked for — the history's first, as
    /// long as one answer may hold that much — and not inside it.
    #[test]
    fn an_older_part_does_not_begin_where_an_attribute_is_set() {
        let dir = TempDir::new();
        let mut red = b"\x1b[31m".to_vec();
        red.extend_from_slice(&bare_lines(3 * MIB as usize, "red"));
        let all = saved_history(&dir, &[&red], 300 * 1024);
        let part = older(&dir, all.len() as u64, MIB).unwrap();
        assert_eq!((part.from, part.more, part.bytes.len()), (0, false, all.len()));

        // The colour is put back: from there on a line is a place to
        // begin, and none before it is.
        let dir = TempDir::new();
        let mut reset = b"\x1b[0m\r\n".to_vec();
        reset.extend_from_slice(&bare_lines(300 * 1024, "plain"));
        let all = saved_history(&dir, &[&red, &reset], 300 * 1024);
        let part = older(&dir, all.len() as u64, MIB).unwrap();
        assert!(part.from as usize >= red.len() + 6 && all[part.from as usize - 1] == b'\n', "from {} (the colour ends at {})", part.from, red.len());
        assert!(part.bytes == all[part.from as usize..]);

        // Left set over a full-screen program: leaving the alt screen
        // puts back what was set when it was entered.
        let dir = TempDir::new();
        let mut over = b"\x1b[31m\x1b[?1049h\x1b[2Jdrawn\x1b[?1049l".to_vec();
        over.extend_from_slice(&bare_lines(700 * 1024, "still red"));
        let all = saved_history(&dir, &[&over, &reset], 200 * 1024);
        for marks in [true, false] {
            if !marks {
                fs::remove_file(dir.history("open-a.marks")).unwrap();
            }
            let part = older(&dir, all.len() as u64, 512 * 1024).unwrap();
            assert!(part.from as usize >= over.len() + 6, "from {} (the colour ends at {}), marks: {marks}", part.from, over.len());
        }
    }

    /// More than one answer may hold with no line to begin at: only then
    /// does a part begin inside a line — where a character begins.
    #[test]
    fn an_older_part_begins_inside_a_line_only_past_what_an_answer_may_hold() {
        let dir = TempDir::new();
        let mut red = b"\x1b[31m".to_vec();
        red.extend_from_slice(&bare_lines(OLDER_PART_MOST as usize + MIB as usize, "日本語"));
        let all = saved_history(&dir, &[&red], 4 * MIB as usize);
        let part = older(&dir, all.len() as u64, MIB).unwrap();
        assert!(part.from > 0 && part.more);
        assert!(part.bytes.len() as u64 <= MIB && part.bytes.len() as u64 > MIB - 8192, "{} bytes", part.bytes.len());
        assert!(std::str::from_utf8(&part.bytes).is_ok(), "the part begins inside a character");
    }

    /// A part never begins where it ends: asked for from just behind a
    /// line that is longer than `max`, it begins at the start of a line
    /// in front of it (here: the history's first byte) — not at
    /// `before`, with nothing in it and "more" for ever.
    #[test]
    fn an_older_part_asked_for_at_a_lines_start_is_not_empty() {
        let dir = TempDir::new();
        let mut long = vec![b'x'; 2 * MIB as usize];
        long.extend_from_slice(b"\r\n");
        let all = saved_history(&dir, &[&long, b"after\r\n"], MIB as usize);
        let before = long.len() as u64;
        let part = older(&dir, before, MIB).unwrap();
        assert_eq!((part.from, part.more, part.bytes.len()), (0, false, long.len()));
        assert!(part.bytes == all[..long.len()]);
    }

    /// With no place within `max` and no start of a line within what an
    /// answer may hold, the part begins at the nearest place a character
    /// begins at — it is never the whole of a history that is longer
    /// than an answer may be.
    #[test]
    fn an_older_part_is_never_longer_than_an_answer_may_be() {
        let dir = TempDir::new();
        let all = saved_history(&dir, &[&vec![b'x'; OLDER_PART_MOST as usize + MIB as usize + 2]], 4 * MIB as usize);
        let part = older(&dir, all.len() as u64, 1).unwrap();
        assert!(part.from > 0 && part.more && !part.bytes.is_empty());
        assert!(part.bytes.len() <= 4096, "{} bytes for max=1", part.bytes.len());
    }

    /// Very many alt-screen spans in one part (30,000, each followed by
    /// a line of the main screen): the part is the main screen's lines,
    /// and choosing where it begins does not look at every span for
    /// every place.
    #[test]
    fn an_older_part_with_very_many_spans_is_the_main_screens_lines() {
        let dir = TempDir::new();
        let (mut all, mut main) = (Vec::new(), Vec::new());
        for n in 0..30_000u32 {
            all.extend_from_slice(b"\x1b[?1049h");
            all.extend_from_slice(&[b'#'; 100]);
            all.extend_from_slice(b"\x1b[?1049l");
            let line = format!("line {n:06}\r\n");
            all.extend_from_slice(line.as_bytes());
            main.extend_from_slice(line.as_bytes());
        }
        let all = saved_history(&dir, &[&all], MIB as usize);
        let began = std::time::Instant::now();
        let part = older(&dir, all.len() as u64, MIB).unwrap();
        eprintln!("30,000 spans: {} ms", began.elapsed().as_millis());
        assert_eq!((part.from, part.more), (0, false));
        assert!(part.bytes == main, "{} bytes, not {}", part.bytes.len(), main.len());
    }

    /// What is asked for ends inside an alt screen that has not ended:
    /// the span is given as a replay gives one — its entry and its end,
    /// no more than is kept — however long it is.
    #[test]
    fn an_older_part_that_ends_inside_an_alt_screen_gives_its_entry_and_its_end() {
        let dir = TempDir::new();
        let first = lines(100 * 1024, "first");
        let mut span = b"\x1b[?1049h\x1b[H\x1b[2J".to_vec();
        while span.len() < 3 * MIB as usize {
            span.extend_from_slice(b"\x1b[3;9Hworking ");
        }
        let all = saved_history(&dir, &[&first, &span], MIB as usize);
        let part = older(&dir, all.len() as u64, MIB).unwrap();
        assert_eq!(part.from, 0);
        assert!(part.bytes.starts_with(&first));
        let inside = &part.bytes[first.len()..];
        assert!(inside.starts_with(b"\x1b[?1049h") && inside.ends_with(b"\x1b[3;9Hworking "));
        assert!(inside.len() <= 256 * 1024 + 64 && inside.len() > 200 * 1024, "{} bytes of the span", inside.len());
        // (Its end begins where a sequence does.)
        assert!(inside[8..].starts_with(b"\x1b[3;9H"), "{:?}", String::from_utf8_lossy(&inside[8..28]));
    }

    /// Nothing but an alt screen that ended lies between the start of a
    /// line and what is asked for: the part is not empty for it — it
    /// begins further back, where there is something to show.
    #[test]
    fn an_older_part_is_not_empty_for_a_span_that_is_left_out() {
        let dir = TempDir::new();
        let mut long = vec![b'x'; 2 * MIB as usize];
        long.extend_from_slice(b"\r\n");
        let span = [&b"\x1b[?1049h"[..], &vec![b'#'; 4096][..], b"\x1b[?1049l"].concat();
        let all = saved_history(&dir, &[&long, &span, b"after\r\n"], MIB as usize);
        let before = (long.len() + span.len()) as u64;
        let part = older(&dir, before, MIB).unwrap();
        assert_eq!((part.from, part.more), (0, false));
        assert!(part.bytes == all[..long.len()], "{} bytes", part.bytes.len());
    }

    /// The sequence that enters the alt screen may be long (a CSI holds
    /// any number of intermediate bytes): of a span whose last screen a
    /// marker kept, all of it is given.
    #[test]
    fn a_kept_spans_entry_is_given_whole_however_long_it_is() {
        let dir = TempDir::new();
        let first = lines(100 * 1024, "first");
        let entry = [&b"\x1b[?1049"[..], &[b' '; 100][..], b"h"].concat();
        let mut span = [&entry[..], b"\x1b[H\x1b[2J"].concat();
        while span.len() < MIB as usize {
            span.extend_from_slice(b"\x1b[3;9Hworking ");
        }
        let (mut w, _) = writer(&dir);
        let mut history = crate::scrollback::History::default();
        history.keep_unsaved(true);
        history.push(&first, 256 * 1024);
        history.push(&span, 256 * 1024);
        let stored = [&first[..], &span[..]].concat();
        let marker = crate::restore::restore_suffix(&stored);
        history.append_marker(&marker);
        let after = lines(100 * 1024, "after");
        history.push(&after, 256 * 1024);
        let all = [&stored[..], &marker[..], &after[..]].concat();
        let mut o = open("a", history.base() as u64, 0, &all);
        o.marks = history.take_marks();
        w.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
        let part = older(&dir, all.len() as u64, MIB).unwrap();
        let middle = &part.bytes[first.len()..part.bytes.len() - after.len()];
        assert!(middle.starts_with(&entry), "{:?}", String::from_utf8_lossy(&middle[..120.min(middle.len())]));
        assert!(middle[entry.len()..].starts_with(b"\x1b[3;9H") && middle.ends_with(&marker));
    }

    /// An entry may be longer than an answer (megabytes of intermediate
    /// bytes): such a span is left out of an older part, as one that
    /// ended without a kept screen is — ended or not. (The history's
    /// file holds it; nothing gives it to a page.)
    #[test]
    fn a_span_whose_entry_is_longer_than_an_entry_may_be_is_left_out() {
        let entry = [&b"\x1b[?1049"[..], &vec![b' '; 2 * MIB as usize][..], b"h"].concat();
        let first = lines(100 * 1024, "first");
        let after = lines(1024, "after");
        for ended in [true, false] {
            let dir = TempDir::new();
            let span = [&entry[..], b"\x1b[H\x1b[2J\x1b[3;9Hworking "].concat();
            let (mut w, _) = writer(&dir);
            let mut history = crate::scrollback::History::default();
            history.keep_unsaved(true);
            history.push(&first, 256 * 1024);
            history.push(&span, 256 * 1024);
            let mut all = [&first[..], &span[..]].concat();
            if ended {
                let marker = crate::restore::restore_suffix(&all);
                history.append_marker(&marker);
                history.push(&after, 256 * 1024);
                all = [&all[..], &marker[..], &after[..]].concat();
            }
            let mut o = open("a", history.base() as u64, 0, &all);
            o.marks = history.take_marks();
            w.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
            let part = older(&dir, all.len() as u64, MIB).unwrap();
            assert!(part.bytes.len() < 2 * MIB as usize, "ended={ended}: {} bytes", part.bytes.len());
            assert!(!part.bytes.is_empty(), "ended={ended}");
            assert!(!part.bytes.windows(8).any(|w| w == b"\x1b[?1049 "), "ended={ended}: the entry is not in it");
            assert!(part.bytes.ends_with(if ended { &after[after.len() - 16..] } else { &first[first.len() - 16..] }), "ended={ended}");
        }
    }

    /// The sizes a tab's terminal had are among its marks: they are read
    /// back in the stream's order, and an older part of the history is
    /// read as if they were not there.
    #[test]
    fn the_sizes_among_a_historys_marks_are_read_back() {
        use crate::scrollback::{Mark, MarkKind};
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        let text = b"one\r\ntwo\r\nthree\r\n";
        let mut o = open("a", 0, 0, text);
        o.marks = vec![Mark::size(0, 80, 24).unwrap(), Mark { at: 5, kind: MarkKind::Line }, Mark::size(10, 135, 35).unwrap()];
        w.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
        let mut o = open("a", 0, text.len() as u64, b"four\r\n");
        o.marks = vec![Mark::size(text.len() as u64 + 2, 100, 30).unwrap()];
        w.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(read_sizes(&history_dir(&dir.store()), "a"), [(0, (80, 24)), (10, (135, 35)), (19, (100, 30))]);
        assert_eq!(read_sizes(&history_dir(&dir.store()), "nobody"), []);
        // (The records are in the file in the order they were written.)
        let marks = read_marks(&dir.history("open-a.marks"));
        assert_eq!(marks.iter().map(|m| (m.offset(), m.kind)).collect::<Vec<_>>(), [(0, MarkKind::Size), (5, MarkKind::Line), (10, MarkKind::Size), (19, MarkKind::Size)]);
        let part = read_older(&history_dir(&dir.store()), "a", 17, 1024, 256 * 1024, (17, &[])).unwrap();
        assert_eq!((part.from, part.bytes.as_slice()), (0, &text[..]));
        // The marks are private to their owner, as the history is — also
        // a file that was not (an earlier version made it so).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.history("open-a.marks");
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let mut o = open("a", 0, text.len() as u64 + 6, b"five\r\n");
            o.marks = vec![Mark { at: text.len() as u64 + 12, kind: MarkKind::Line }];
            w.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
            assert_eq!(mode(&path), 0o600);
        }
    }

    /// A record of the marks that was cut short (the product ended in
    /// the middle of writing it) is taken off before more are written:
    /// what follows is read as what it is.
    #[test]
    fn marks_are_written_behind_whole_records_only() {
        use crate::scrollback::{Mark, MarkKind};
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        let mut o = open("a", 0, 0, b"0123456789");
        o.marks = vec![Mark { at: 3, kind: MarkKind::Line }];
        w.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
        let path = dir.history("open-a.marks");
        let mut cut = fs::read(&path).unwrap();
        cut.extend_from_slice(&[7, 0, 0, 0]);
        fs::write(&path, &cut).unwrap();
        // (A writer that begins: the product was started again.)
        let mut writer = w.fresh();
        for _ in 0..2 {
            let end = fs::metadata(dir.history("open-a.log")).unwrap().len() - 16;
            let mut o = open("a", 0, end, b"ab\n");
            o.marks = vec![Mark { at: end + 3, kind: MarkKind::Line }];
            writer.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
            fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(&[9, 9]).unwrap();
        }
        let marks = read_marks(&path);
        assert_eq!(marks.iter().map(|m| (m.at, m.kind)).collect::<Vec<_>>(), [(3, MarkKind::Line), (10, MarkKind::Break), (13, MarkKind::Line), (16, MarkKind::Line)]);
    }

    /// The marks of a save that was not written are lost (the bytes are
    /// brought again, the marks are not): the alt-screen span the marks
    /// before it entered is not paired with the exit of a later one, and
    /// the main screen's output between the two is given.
    #[test]
    fn marks_that_were_lost_do_not_pair_one_spans_entry_with_anothers_exit() {
        use crate::scrollback::{Mark, MarkKind};
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        let first = lines(64 * 1024, "first");
        let a_in = [&b"\x1b[?1049h"[..], &vec![b'A'; 4096][..]].concat();
        let a_out = [&vec![b'a'; 4096][..], b"\x1b[?1049l"].concat();
        let between = lines(64 * 1024, "between");
        let b_span = [&b"\x1b[?1049h"[..], &vec![b'B'; 8192][..], b"\x1b[?1049l"].concat();
        let last = lines(16 * 1024, "last");
        let all = [&first[..], &a_in, &a_out, &between, &b_span, &last].concat();
        let (a_at, b_out) = (first.len() as u64, (all.len() - last.len()) as u64);
        // Saved: up to inside span A, with the mark of its entry.
        let saved = first.len() + a_in.len();
        let mut o = open("a", 0, 0, &all[..saved]);
        o.marks = vec![Mark { at: a_at, kind: MarkKind::AltIn }];
        w.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
        // Not written: A's exit, the output between, B's entry — and
        // their marks. (What was brought does not fit the file.)
        let mut o = open("a", 0, saved as u64 + 10, &all[saved + 10..b_out as usize - 100]);
        o.start = 1;
        o.marks = vec![Mark { at: (saved + a_out.len()) as u64, kind: MarkKind::AltOut }, Mark { at: (saved + a_out.len() + between.len()) as u64, kind: MarkKind::AltIn }];
        w.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(resync.load(Ordering::Acquire), 1);
        // Brought again, whole — with the marks since: B's exit.
        let mut o = open("a", 0, 0, &all);
        o.marks = vec![Mark { at: b_out, kind: MarkKind::AltOut }];
        w.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
        let part = older(&dir, all.len() as u64, MIB).unwrap();
        let expected = [&first[..], &between, &last].concat();
        assert_eq!(part.from, 0);
        assert!(part.bytes == expected, "{} bytes, not the {} of the main screen", part.bytes.len(), expected.len());
        // A writer that begins (the product was started again) does not
        // know that the marks on disk are all there are, either.
        let mut next = w.fresh();
        let more = lines(4096, "more");
        let grown = [&all[..], &more].concat();
        let mut o = open("a", 0, all.len() as u64, &more);
        o.marks = vec![Mark { at: all.len() as u64, kind: MarkKind::Line }];
        next.save(&Snapshot { groups: vec![], open: vec![o], past: vec![], ..Default::default() }).unwrap();
        let marks = fs::read(dir.history("open-a.marks")).unwrap();
        assert_eq!(marks.chunks_exact(9).filter(|r| r[8] == MarkKind::Break as u8).count(), 2, "one where marks were lost, one where the writer began");
        let part = older(&dir, grown.len() as u64, MIB).unwrap();
        assert!(part.bytes == [&expected[..], &more].concat());
    }

    /// What the file does not hold yet is taken from memory; while the
    /// file lacks what memory has let go, the answer is "not yet".
    #[test]
    fn an_older_part_takes_from_memory_what_the_file_does_not_hold_yet() {
        let dir = TempDir::new();
        let all = lines(600 * 1024, "plain");
        let (mut w, _) = writer(&dir);
        let on_file = 400 * 1024;
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, &all[..on_file])], past: vec![], ..Default::default() }).unwrap();
        let history = history_dir(&dir.store());
        let before = all.len() as u64;
        // Memory holds from 350 KiB on: the two overlap.
        let from = 350 * 1024;
        let part = read_older(&history, "a", before, MIB, 1 << 18, (from as u64, &all[from..])).unwrap();
        assert_eq!((part.from, part.bytes.len()), (0, all.len()));
        assert!(part.bytes == all);
        // Memory holds from 500 KiB on: 400..500 KiB is on its way to the file.
        let from = 500 * 1024;
        assert!(matches!(read_older(&history, "a", before, MIB, 1 << 18, (from as u64, &all[from..])), Err(OlderError::NotYet)));
        // (What is asked for lies in the file: it is answered.)
        assert!(read_older(&history, "a", 300 * 1024, MIB, 1 << 18, (from as u64, &[])).is_ok());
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
        let waiting = Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"01234")], past: vec![], ..Default::default() };
        // The next: 5..10. Memory keeps 8..10 by now.
        let mut next = Snapshot { groups: vec![], open: vec![open("a", 8, 5, b"56789")], past: vec![], ..Default::default() };
        assert_eq!(next.take_over(&waiting), 0);
        assert_eq!((next.open[0].from, next.open[0].start, next.open[0].bytes.as_slice()), (0, 8, &b"0123456789"[..]));
        w.save(&next).unwrap();
        assert_eq!(resync.load(Ordering::Acquire), 0, "the save was asked for again: 0..5 cannot be brought again");
        assert_eq!(fs::read(dir.history("open-a.log")).unwrap()[16..], b"0123456789"[..]);
        assert_eq!(dir.names(), ["open-a.log"]);
        let read = dir.read();
        assert_eq!((read.plan.sessions[0].scrollback.as_slice(), read.on_disk[0].start), (&b"89"[..], 8));
        // And the one after it is appended.
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 9, 10, b"ab")], past: vec![], ..Default::default() }).unwrap();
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
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 6, 0, b"0123456789")], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(resync.load(Ordering::Acquire), 0, "the save was asked for again");
        assert_eq!(fs::read(dir.history("open-a.log")).unwrap()[16..], b"0123456789"[..]);
        let read = dir.read();
        assert_eq!((read.plan.sessions[0].scrollback.as_slice(), read.on_disk[0].start), (&b"6789"[..], 6));
        // With no file, bytes that begin behind what memory keeps are
        // not all there is: everything is asked for.
        w.save(&Snapshot { groups: vec![], open: vec![open("b", 2, 5, b"567")], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(resync.load(Ordering::Acquire), 1);
        assert!(!dir.history("open-b.log").exists());
    }

    // --- the disk is short of space (Issue #140, decision 1) --------------

    /// A writer that is told how much room there is.
    fn writer_with_room(dir: &TempDir, room: u64) -> (Writer, Arc<AtomicU64>, Arc<Valve>) {
        let (writer, _) = writer(dir);
        let (free, valve) = (Arc::new(AtomicU64::new(room)), Arc::new(Valve::default()));
        let told = free.clone();
        (writer.with_valve(valve.clone(), FreeSpace::new(move |_: &Path| Some(told.load(Ordering::Acquire)))), free, valve)
    }

    /// `n` lines of 16 bytes, the first of them line `first`.
    fn numbered(first: u64, n: u64) -> Vec<u8> {
        (first..first + n).flat_map(|i| format!("line {i:09}\r\n").into_bytes()).collect()
    }

    /// With the disk short of space a history is no longer kept whole:
    /// its file stops growing. What it held is not deleted — it stays as
    /// an earlier piece — and what memory holds is still saved. With
    /// room again, the history is kept whole from there on.
    #[test]
    fn a_history_stops_growing_while_the_disk_is_short_and_loses_nothing_it_had() {
        const K: u64 = 16 << 10; // lines in 256 KiB: what "memory" keeps here
        let dir = TempDir::new();
        let (mut w, free, valve) = writer_with_room(&dir, EASED_FROM);
        let at = |line: u64| line * 16;
        // 1 MiB with room: all of it is in the file.
        let all = numbered(0, 4 * K);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", at(3 * K), 0, &all)], past: vec![], ..Default::default() }).unwrap();
        assert!(!valve.stopped() && body(&dir, "open-a.log") == all);

        // The disk gets short: the next save keeps the whole history as
        // a piece, and the file is the history's end.
        free.store(SHORT_BELOW - 1, Ordering::Release);
        let mut end = 4 * K;
        let step = |w: &mut Writer, end: &mut u64| {
            let more = numbered(*end, K);
            w.save(&Snapshot { groups: vec![], open: vec![open("a", at(*end), at(*end), &more)], past: vec![], ..Default::default() }).unwrap();
            *end += K;
        };
        step(&mut w, &mut end);
        assert!(valve.stopped() && valve.free() == SHORT_BELOW - 1);
        let piece = format!("open-a.0-{}.log", at(4 * K));
        assert!(body(&dir, &piece) == all, "what the file held is kept");
        // 5 MiB more: the file stays within what memory keeps, twice.
        for _ in 0..20 {
            step(&mut w, &mut end);
            assert!(fs::metadata(dir.history("open-a.log")).unwrap().len() <= 16 + 3 * at(K), "the file does not grow");
        }
        assert_eq!(dir.names(), [piece.clone(), "open-a.log".to_string()]);
        // What a start reads is what memory held; the index names the piece.
        let read = dir.read();
        assert!(read.plan.sessions[0].scrollback == numbered(end - K, K));
        assert_eq!((read.on_disk[0].start, read.on_disk[0].from), (at(end - K), 0));

        // Room again: from here on everything is kept.
        free.store(EASED_FROM, Ordering::Release);
        let resumed = fs::metadata(dir.history("open-a.log")).unwrap().len();
        for _ in 0..8 {
            step(&mut w, &mut end);
        }
        assert!(!valve.stopped());
        assert_eq!(fs::metadata(dir.history("open-a.log")).unwrap().len(), resumed + 8 * at(K));
        // Between the two thresholds nothing changes, either way.
        free.store(SHORT_BELOW, Ordering::Release);
        step(&mut w, &mut end);
        assert!(!valve.stopped());
        free.store(SHORT_BELOW - 1, Ordering::Release);
        step(&mut w, &mut end);
        free.store(EASED_FROM - 1, Ordering::Release);
        step(&mut w, &mut end);
        assert!(valve.stopped());
        // Short again: the file that grew meanwhile is a history to keep.
        assert_eq!(dir.names().len(), 3, "{:?}", dir.names());
    }

    /// Where the free space cannot be told, histories are kept whole.
    #[test]
    fn a_volume_that_does_not_say_its_room_changes_nothing() {
        let dir = TempDir::new();
        let (w, _) = writer(&dir);
        let valve = Arc::new(Valve::default());
        let mut w = w.with_valve(valve.clone(), FreeSpace::new(|_: &Path| None));
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, &numbered(0, 1 << 16))], past: vec![], ..Default::default() }).unwrap();
        assert!(!valve.stopped() && dir.names() == ["open-a.log"]);
        assert!(free_space(&dir.0).is_some_and(|free| free > 0), "this volume says its room");
    }

    /// An older part is read from the earlier pieces as from the file,
    /// and where a stretch was not kept, that is what is said: its
    /// range, and nothing else.
    #[test]
    fn an_older_part_is_read_across_the_pieces_and_names_what_was_not_kept() {
        const K: u64 = 16 << 10;
        let dir = TempDir::new();
        let (mut w, free, _) = writer_with_room(&dir, EASED_FROM);
        let at = |line: u64| line * 16;
        let all = numbered(0, 12 * K);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", at(3 * K), 0, &all[..at(4 * K) as usize])], past: vec![], ..Default::default() }).unwrap();
        free.store(0, Ordering::Release);
        for k in 4..12 {
            w.save(&Snapshot { groups: vec![], open: vec![open("a", at(k * K), at(k * K), &all[at(k * K) as usize..at((k + 1) * K) as usize])], past: vec![], ..Default::default() }).unwrap();
        }
        let origin = fs::read(dir.history("open-a.log")).unwrap()[8..16].try_into().map(u64::from_le_bytes).unwrap();
        assert!(origin > at(4 * K), "a stretch was let go: {origin}");
        let history = dir.history("");
        let older = |before: u64| read_older(&history, "a", before, 64 << 10, 1 << 20, (before, &[]));
        // Down to the file's first byte…
        let mut before = at(12 * K);
        while before > origin {
            let part = older(before).unwrap();
            assert!(part.more && part.gap.is_none() && part.bytes == all[part.from as usize..before as usize]);
            before = part.from;
        }
        // …then the stretch that was not kept, and nothing of it…
        let part = older(before).unwrap();
        assert_eq!((part.from, part.more, part.bytes.len(), part.gap), (at(4 * K), true, 0, Some((at(4 * K), origin))));
        // …then the piece, down to the history's first byte.
        before = part.from;
        while before > 0 {
            let part = older(before).unwrap();
            assert!(part.gap.is_none() && part.bytes == all[part.from as usize..before as usize] && part.more == (part.from > 0));
            before = part.from;
        }
        assert!(matches!(older(0), Err(OlderError::Gone)));
    }

    // --- a past session keeps the tab's whole history (Issue #140) -------

    /// The past session `id`, closed in this run: `last` is the tab's
    /// last save, `memory` what memory held of the history.
    fn closed(id: &str, last: OpenSave, memory: &[u8]) -> Arc<PastRecord> {
        let mut record = (*past(id, memory)).clone();
        record.closed = Some(Closed { last, disk_from: 0 });
        Arc::new(record)
    }

    fn body(dir: &TempDir, name: &str) -> Vec<u8> {
        fs::read(dir.history(name)).unwrap()[16..].to_vec()
    }

    /// A pending append is the only copy of bytes no longer in memory.
    /// Closing, then replacing the close again, must keep it and its marks.
    #[test]
    fn a_pending_append_survives_a_close_and_another_save() {
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        w.save(&Snapshot { open: vec![open("b", 0, 0, b"0123")], ..Snapshot::default() }).unwrap();
        let mut append = open("b", 3, 4, b"4567");
        append.marks.push(Mark { at: 5, kind: MarkKind::Line });
        let waiting = Snapshot { open: vec![append], ..Snapshot::default() };
        let record = closed("b", open("b", 8, 8, b"89"), b"89");
        let mut close = Snapshot { past: vec![record.clone()], ..Default::default() };
        assert_eq!(close.take_over(&waiting), 0);
        let mut next = Snapshot { past: vec![record], ..Default::default() };
        assert_eq!(next.take_over(&close), 0);
        w.save(&next).unwrap();
        assert_eq!(body(&dir, "past-b.log"), b"0123456789");
        assert_eq!(fs::read(dir.history("past-b.marks")).unwrap().len(), 9);
        assert_eq!(resync.load(Ordering::Acquire), 0);
    }

    /// A tab is closed: its history file — everything it ever put out,
    /// with what its last save brings — is the past session's. What is
    /// read when the session is opened is what memory held, not the rest.
    #[test]
    fn a_closed_tabs_whole_history_is_the_past_sessions() {
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        let mut first = open("b", 6, 0, b"0123456789");
        first.marks = vec![Mark { at: 4, kind: MarkKind::Line }];
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"aaa"), first], past: vec![], ..Default::default() }).unwrap();
        // Closed: 10..13 was not saved yet; memory held 8..13.
        let snapshot = Snapshot { groups: vec![], open: vec![open("a", 0, 3, b"")], past: vec![closed("b", open("b", 8, 10, b"abc"), b"89abc")], ..Default::default() };
        w.save(&snapshot).unwrap();
        assert_eq!(body(&dir, "past-b.log"), b"0123456789abc");
        assert_eq!(fs::read(dir.history("past-b.marks")).unwrap().len(), 9, "the marks go with the history");
        let read = dir.read();
        let p = &read.plan.past[0];
        assert_eq!(p.on_disk, Some(PastOnDisk { file: dir.history("past-b.log"), bytes: 13, from: 0, start: 8, alt_entry: None, held_end: None }));
        assert_eq!((p.bytes(), p.history().unwrap()), (13, b"89abc".to_vec()));
        // The name the tab's file had goes when no index names it; the
        // history stays, whoever writes next.
        for _ in 0..2 {
            w.save(&snapshot).unwrap();
        }
        assert_eq!(dir.names(), ["open-a.log", "past-b.log", "past-b.marks"]);
        let mut next = w.fresh();
        next.save(&snapshot).unwrap();
        next.save(&snapshot).unwrap();
        assert_eq!(body(&dir, "past-b.log"), b"0123456789abc");
        assert_eq!(dir.read().plan.past[0].on_disk, p.on_disk);
        // After a restart the record says where its history is.
        let restarted = Snapshot { groups: vec![], open: vec![open("a", 0, 3, b"")], past: vec![Arc::new(PastRecord { scrollback: Vec::new(), on_disk: p.on_disk.clone(), ..(*past("b", b"")).clone() })], ..Default::default() };
        let (mut w, _) = writer(&dir);
        w.save(&restarted).unwrap();
        w.save(&restarted).unwrap();
        assert_eq!(dir.read().plan.past[0].on_disk, p.on_disk);
        assert_eq!(dir.names(), ["open-a.log", "past-b.log", "past-b.marks"]);
        assert_eq!(resync.load(Ordering::Acquire), 0);
    }

    /// The tab's last save cannot be joined to its file (there is none,
    /// or it ends before the save begins): what memory held is written,
    /// and what the file held stays as an earlier piece of the past
    /// session's history.
    #[test]
    fn a_closed_tab_whose_last_save_does_not_fit_keeps_what_there_is() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        let snapshot = Snapshot { groups: vec![], open: vec![], past: vec![closed("b", open("b", 8, 10, b"abc"), b"89abc")], ..Default::default() };
        w.save(&snapshot).unwrap();
        assert_eq!(body(&dir, "past-b.log"), b"89abc");
        let read = dir.read();
        assert_eq!(read.plan.past[0].on_disk.as_ref().map(|d| (d.bytes, d.from, d.start)), Some((5, 8, 8)));
        assert_eq!(read.plan.past[0].history().unwrap(), b"89abc");

        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("b", 0, 0, b"0123")], past: vec![], ..Default::default() }).unwrap();
        for _ in 0..4 {
            w.save(&snapshot).unwrap();
        }
        assert_eq!(dir.names(), ["past-b.0-4.log", "past-b.log"]);
        assert_eq!((body(&dir, "past-b.0-4.log"), body(&dir, "past-b.log")), (b"0123".to_vec(), b"89abc".to_vec()));
    }

    /// A past session is opened again: its history file goes on as the
    /// new tab's — whole — and what the tab puts out is appended to it.
    #[test]
    fn a_reopened_sessions_history_file_goes_on_as_the_tabs() {
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("b", 6, 0, b"0123456789")], past: vec![], ..Default::default() }).unwrap();
        let past_b = closed("b", open("b", 8, 10, b"abc"), b"89abc");
        w.save(&Snapshot { groups: vec![], open: vec![], past: vec![past_b.clone()], ..Default::default() }).unwrap();
        // Opened again as `n`: the marker and the new shell's output.
        let mut n = open("n", 8, 13, b"[reopened]$ ");
        n.adopt = Some(Arc::new(Adopt { past_id: "b".into(), closed: None }));
        let saved = w.save(&Snapshot { groups: vec![], open: vec![n.clone()], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(body(&dir, "open-n.log"), b"0123456789abc[reopened]$ ");
        assert_eq!((saved.appended, saved.appended_bytes, saved.rewritten), (1, 12, 0));
        let read = dir.read();
        assert_eq!((read.plan.sessions[0].scrollback.as_slice(), read.on_disk[0].start, read.on_disk[0].from), (&b"89abc[reopened]$ "[..], 8, 0));
        let mut more = open("n", 8, 25, b"ls\r\n");
        more.adopt = n.adopt.clone();
        for _ in 0..3 {
            w.save(&Snapshot { groups: vec![], open: vec![more.clone()], past: vec![], ..Default::default() }).unwrap();
        }
        assert_eq!(dir.names(), ["open-n.log"]);
        assert_eq!(body(&dir, "open-n.log"), b"0123456789abc[reopened]$ ls\r\n");
        assert_eq!(resync.load(Ordering::Acquire), 0);
    }

    /// Closed and opened again before the close's save was written: the
    /// save that is written brings the closed tab's last save with it,
    /// and nothing of the history is lost.
    #[test]
    fn a_session_reopened_before_its_close_was_saved_loses_nothing() {
        let dir = TempDir::new();
        let (mut w, resync) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("b", 6, 0, b"0123456789")], past: vec![], ..Default::default() }).unwrap();
        let last = open("b", 8, 10, b"abc");
        // The close's save waits; the reopen's takes it over.
        let waiting = Snapshot { groups: vec![], open: vec![], past: vec![closed("b", last.clone(), b"89abc")], ..Default::default() };
        let mut n = open("n", 8, 13, b"[reopened]");
        n.adopt = Some(Arc::new(Adopt { past_id: "b".into(), closed: Some(Closed { last, disk_from: 0 }) }));
        let mut next = Snapshot { groups: vec![], open: vec![n], past: vec![], ..Default::default() };
        assert_eq!(next.take_over(&waiting), 0);
        w.save(&next).unwrap();
        assert_eq!(body(&dir, "open-n.log"), b"0123456789abc[reopened]");
        assert_eq!(resync.load(Ordering::Acquire), 0);
        // A save of the tab that waited is taken over with what it says
        // of the session.
        let mut later = open("n", 8, 23, b"!");
        later.adopt = Some(Arc::new(Adopt { past_id: "b".into(), closed: None }));
        let heavy = next.open[0].clone();
        assert!(later.take_over(&heavy));
        assert!(later.adopt.as_ref().unwrap().closed.is_some() && later.from == 13);
    }

    /// What `read_whole` gives, as one string: the bytes, and `<n>` for
    /// a gap of n bytes.
    fn whole(dir: Option<&TempDir>, memory: (u64, &[u8])) -> Result<String, OlderError> {
        let mut out = String::new();
        let history = dir.map(|d| history_dir(&d.store()));
        read_whole(history.as_deref(), "a", memory, |part| {
            match part {
                Whole::Bytes(_, bytes) => out.push_str(std::str::from_utf8(bytes).unwrap()),
                Whole::Gap(n) => out.push_str(&format!("<{n}>")),
            }
            true
        })?;
        Ok(out)
    }

    /// The whole history: the file from its first byte, and from memory
    /// what the file does not hold yet — whether memory begins inside
    /// the file, at its end, or holds nothing new.
    #[test]
    fn a_whole_history_is_the_file_and_what_memory_holds_behind_it() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 6, 0, b"0123456789")], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(whole(Some(&dir), (6, b"6789abc")).unwrap(), "0123456789abc");
        assert_eq!(whole(Some(&dir), (10, b"abc")).unwrap(), "0123456789abc");
        assert_eq!(whole(Some(&dir), (8, b"89")).unwrap(), "0123456789");
        // A save is under way: 10..12 is on its way to the file.
        assert!(matches!(whole(Some(&dir), (12, b"cd")), Err(OlderError::NotYet)));
        // A large one comes in pieces, and a reader that stops is not read to.
        let big = lines(700 * 1024, "plain");
        w.save(&Snapshot { groups: vec![], open: vec![open("b", 0, 0, &big)], past: vec![], ..Default::default() }).unwrap();
        let (mut parts, mut got) = (0, Vec::new());
        read_whole(Some(&history_dir(&dir.store())), "b", (big.len() as u64, &[]), |part| {
            let Whole::Bytes(_, bytes) = part else { panic!("a gap") };
            assert!(bytes.len() <= 256 * 1024);
            got.extend_from_slice(bytes);
            parts += 1;
            true
        })
        .unwrap();
        assert!(parts == 3 && got == big, "{parts} parts, {} bytes", got.len());
        let mut asked = 0;
        read_whole(Some(&history_dir(&dir.store())), "b", (big.len() as u64, &[]), |_| {
            asked += 1;
            false
        })
        .unwrap();
        assert_eq!(asked, 1);
    }

    /// With no file — nothing saved yet, or no store — it is what memory
    /// holds; what memory let go without a store is said as a gap.
    #[test]
    fn a_whole_history_with_no_file_is_what_memory_holds() {
        let dir = TempDir::new();
        fs::create_dir_all(history_dir(&dir.store())).unwrap();
        assert_eq!(whole(Some(&dir), (0, b"abc")).unwrap(), "abc");
        assert_eq!(whole(None, (0, b"abc")).unwrap(), "abc");
        assert_eq!(whole(None, (40, b"abc")).unwrap(), "<40>abc");
    }

    /// The earlier pieces of a history (what could not be joined) come
    /// first, in order, with the gaps between them said.
    #[test]
    fn a_whole_history_begins_with_its_earlier_pieces_and_says_the_gaps() {
        let dir = TempDir::new();
        let (mut w, _) = writer(&dir);
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"0123")], past: vec![], ..Default::default() }).unwrap();
        // 4..10 was never brought: what comes begins at 10.
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 10, 10, b"abcd")], past: vec![], ..Default::default() }).unwrap();
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 20, 20, b"UVW")], past: vec![], ..Default::default() }).unwrap();
        assert_eq!(dir.names(), ["open-a.0-4.log", "open-a.10-14.log", "open-a.log"]);
        assert_eq!(whole(Some(&dir), (21, b"VWXYZ")).unwrap(), "0123<6>abcd<6>UVWXYZ");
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
        w.save(&Snapshot { groups: vec![], open: vec![open("a", 0, 0, b"aaa")], past: vec![], ..Default::default() }).unwrap();
        set_aside(&dir.store(), "2026-12-09T01-02-03-045Z");
        assert!(!index_path(&dir.store()).exists() && !history_dir(&dir.store()).exists());
        assert!(dir.0.join("sessions.index.json.stale-2026-12-09T01-02-03-045Z").exists());
        assert!(dir.0.join("history.stale-2026-12-09T01-02-03-045Z").join("open-a.log").exists());
        assert_eq!(fs::read(dir.store()).unwrap(), b"{}");
    }
}
