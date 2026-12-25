//! What a seat wrote and no host has saved yet (BT-003 FR-88/89).
//!
//! The holder reads the PTY whether or not a host is there. The images are
//! lifted out here, once; what follows from then on is the history as it
//! will be saved. A host takes it in chunks. Each chunk ends where another
//! host could go on, and the holder keeps the proof of every such end until
//! a host says that it has saved that far. Only that releases the bytes. (An
//! end can be inside a control string that is longer than 1 MiB: the next host
//! has the beginning of it in the history, and reads on from there.)
//!
//! Three counts, never to be mixed up:
//! * `raw`: read from the PTY. It never goes back or skips, so it names a
//!   boundary whatever was lost before it.
//! * `at`: after the images became references, including what was lost.
//! * `out`: what the history of this PTY holds up to there.
//!
//! The newest of it is in memory, what is older in files (`Keep`). Nothing in
//! here reads or writes one: `work` and `Next::Fetch` say what is to be done,
//! and the reader of the PTY waits for neither. This grants no input and says
//! nothing about the state of the terminal at a boundary (BT-009 FR-51).
use super::replay::{Birth, Loss, Notice, Point};
use crate::image::{Image, Images};
use crate::scrollback::cut::Head;
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, sync::Arc};

/// The most unsaved output of one seat (owner's decision of 2026-12-24,
/// #291). What arrives counts, not what was sent.
#[derive(Clone, Copy)]
pub struct Limits {
    pub memory: usize,
    /// With the files, and what is in memory.
    pub disk: usize,
    /// So much is moved to a file, or given up, at once.
    pub part: usize,
    /// Boundaries closer together than this are not all remembered.
    pub spacing: u64,
}
pub const LIMITS: Limits = Limits {
    memory: 8 * 1024 * 1024,
    disk: 64 * 1024 * 1024,
    part: 256 * 1024,
    spacing: 16 * 1024,
};
/// A chunk is no longer than this, unless a single control string is.
pub const CHUNK: usize = 256 * 1024;
/// Without a save (persistence off) the ends of chunks would pile up.
const GIVEN: usize = 4096;
/// Closes whatever is open, and shows nothing. The chunk before a loss can
/// end inside a sequence or a character, whose rest is gone: it must not
/// swallow what follows. (`ESC \` alone would show the `\` after `ESC (`. The
/// same bytes are tried on the page's emulator in tests/term-core.test.js.)
pub const CLOSED: &[u8] = b"\x1b\x1b\x1b\\";

/// Where the host lets the output be kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Keep {
    /// Persistence is off. Files there already go when they were given.
    Memory,
    Disk,
    /// The store must not be written (BT-003 FR-35): no new file, and those
    /// there stay as they are.
    Paused,
}

/// One attempt to put a part, which begins `at`, into a file. No two attempts
/// have the same name: what a failed one left behind is in nobody's way, and
/// when it is removed, that hits no other.
///
/// A file is, from the moment it is asked for until it is gone, in exactly one
/// place: `writing`; the body of its part; or `removed`, `spared` or `stuck`,
/// which only a removal that succeeded leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct File {
    pub at: u64,
    pub attempt: u64,
}

/// What is to be done with the files.
pub enum Work {
    /// Answered by `wrote`.
    Write(File, Arc<Vec<u8>>),
    /// Answered by `cleared`.
    Remove(File),
}

pub enum Next {
    Chunk(Chunk),
    /// This file is needed first.
    Fetch(File),
    Nothing,
}

struct Part {
    at: u64,
    len: usize,
    /// The first place in it where a sequence or a character can begin.
    safe: Option<u64>,
    body: Body,
}
enum Body {
    Memory(Arc<Vec<u8>>),
    /// And what was read back from it.
    File(File, Option<Vec<u8>>),
}
impl Part {
    fn end(&self) -> u64 {
        self.at + self.len as u64
    }
    fn in_memory(&self) -> bool {
        matches!(self.body, Body::Memory(_))
    }
}

/// Where the output could be cut without splitting an image sequence.
struct Mark {
    at: u64,
    raw: u64,
    last_id: u64,
}

/// The end of a chunk that a host was given.
struct Given {
    at: u64,
    raw: u64,
    out: u64,
    digest: [u8; 32],
    lost: u64,
}

/// `bytes` follow the previous chunk in the history. If something was lost
/// between the two, `loss` says what, and `bytes` begin with `CLOSED`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chunk {
    pub after: Point,
    pub loss: Option<Loss>,
    pub proof: [u8; 32],
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

pub struct Output {
    limits: Limits,
    keep: Keep,
    images: Images,
    raw: u64,
    /// `at` after the last byte.
    end: u64,
    /// Up to here it is saved.
    released: u64,
    /// In order. Where one does not begin at the end of the one before,
    /// what was between them is lost. The last one is in memory, and grows.
    parts: VecDeque<Part>,
    /// The parser's state at `end`.
    tail: Head,
    marks: VecDeque<Mark>,
    origin: Point,
    /// The end of the last chunk, where the next one begins.
    cursor: Point,
    cursor_at: u64,
    /// Oldest first. The first one is what a host saved last.
    given: VecDeque<Given>,
    settled: u64,
    finished: bool,
    /// The part that is being written to its file.
    writing: Option<File>,
    attempts: u64,
    /// Files whose part is gone.
    removed: VecDeque<File>,
    /// The same, but not to be touched while saving is paused.
    spared: Vec<File>,
    /// The same, but it could not be removed.
    stuck: VecDeque<File>,
    /// So many of those are to be tried again now.
    due: usize,
    /// The last thing that was asked for was a removal.
    clearing: bool,
    /// Files cannot be written for now.
    stalled: bool,
}

/// Where the output goes on after a place.
struct Place {
    /// Something in between is lost, up to here at least.
    lost_to: Option<u64>,
    /// Unknown while what remains is inside a sequence.
    from: Option<u64>,
}

impl Output {
    /// `last_id`: the images of this PTY are numbered after it.
    pub fn new(birth: Birth, last_id: u64, limits: Limits, keep: Keep) -> Self {
        let origin = Point::origin(birth, last_id);
        Self {
            limits,
            keep,
            images: Images::numbered_after(last_id),
            raw: 0,
            end: 0,
            released: 0,
            parts: VecDeque::new(),
            tail: Head::default(),
            marks: VecDeque::new(),
            cursor: origin.clone(),
            cursor_at: 0,
            given: [Given {
                at: 0,
                raw: 0,
                out: 0,
                digest: origin.witness(),
                lost: 0,
            }]
            .into(),
            origin,
            settled: 0,
            finished: false,
            writing: None,
            attempts: 0,
            removed: VecDeque::new(),
            spared: vec![],
            stuck: VecDeque::new(),
            due: 0,
            clearing: false,
            stalled: false,
        }
    }

    /// Never refuses: the reader of the PTY must not stop (FR-88).
    pub fn push(&mut self, read: &[u8]) {
        let (raw, end) = (self.raw, self.end);
        self.raw += read.len() as u64;
        // A read can end inside an image although others ended in it: where
        // they come one after the other, every one may.
        let (lifted, cut) = self.images.lift_to(read);
        let mut rest = &lifted[..];
        while !rest.is_empty() {
            if self.parts.back().is_none_or(|p| p.len >= self.limits.part) {
                self.parts.push_back(Part {
                    at: self.end,
                    len: 0,
                    safe: None,
                    body: Body::Memory(Arc::new(Vec::with_capacity(self.limits.part))),
                });
            }
            let part = self.parts.back_mut().unwrap();
            let (now, later) = rest.split_at(rest.len().min(self.limits.part - part.len));
            for (i, &b) in now.iter().enumerate() {
                if part.safe.is_none() && self.tail.starts(b) {
                    part.safe = Some(self.end + i as u64);
                }
                self.tail.consume([b].into_iter());
            }
            let Body::Memory(bytes) = &mut part.body else {
                unreachable!("only a full part goes to a file");
            };
            Arc::make_mut(bytes).extend_from_slice(now);
            part.len += now.len();
            self.end += now.len() as u64;
            rest = later;
        }
        if let Some(cut) = cut {
            self.mark(Mark {
                at: end + cut.out as u64,
                raw: raw + cut.read as u64,
                last_id: cut.last_id,
            });
        }
        self.fit();
    }

    /// Unsaved bytes of the parts that `which` names.
    fn unsaved(&self, which: impl Fn(&Part) -> bool) -> usize {
        self.parts
            .iter()
            .filter(|p| which(p))
            .map(|p| (p.end() - p.at.max(self.released)) as usize)
            .sum()
    }

    /// Gives up the oldest of what does not fit: of everything, or of what
    /// is in memory if that is what has no room.
    fn fit(&mut self) {
        while self.parts.len() > 1 {
            let oldest = if self.keep == Keep::Disk && self.unsaved(|_| true) > self.limits.disk {
                0
            } else if self.unsaved(Part::in_memory) > self.limits.memory {
                match self.parts.iter().position(Part::in_memory) {
                    Some(i) if i + 1 < self.parts.len() => i,
                    _ => return,
                }
            } else {
                return;
            };
            self.give_up(oldest);
        }
    }

    fn give_up(&mut self, i: usize) {
        let part = self.parts.remove(i).unwrap();
        // Nothing ends at a boundary without the output before it.
        let begins = i == 0 || self.parts[i - 1].end() < part.at;
        self.marks
            .retain(|m| m.at < part.at || m.at >= part.end() || (m.at == part.at && !begins));
        self.forget(&part);
    }

    fn forget(&mut self, part: &Part) {
        if let Body::File(file, _) = part.body {
            self.removed.push_back(file);
        }
    }

    pub fn keep(&mut self, keep: Keep) {
        self.keep = keep;
        if keep != Keep::Paused {
            self.removed.extend(self.spared.drain(..));
        }
        self.fit();
        self.drop_given();
    }

    /// The reader of the PTY should wait a moment for the files, or it will
    /// have to give something up.
    pub fn crowded(&self) -> bool {
        self.keep == Keep::Disk
            && !self.stalled
            && self.unsaved(Part::in_memory) + self.limits.part > self.limits.memory
    }

    /// The files are not written, or not fast enough. Memory has to do
    /// until the disk has answered, whatever it was doing.
    pub fn stall(&mut self) {
        self.stalled = true;
    }
    #[cfg(all(test, any(windows, target_os = "macos")))]
    pub fn stalled(&self) -> bool {
        self.stalled
    }

    /// The next thing to do with the files, one at a time: whoever asks has
    /// done the one before. So the disk is not busy now, and nothing that
    /// takes long, a removal included, ends the use of files for good.
    pub fn work(&mut self) -> Option<Work> {
        debug_assert!(self.writing.is_none());
        self.stalled = false;
        // In turns: removals that take long must not keep the writes waiting
        // until memory is full.
        let none = self.removed.is_empty() && self.due == 0;
        if self.clearing || none {
            self.clearing = false;
            if let Some(write) = self.write() {
                return Some(write);
            }
        }
        let file = match self.removed.pop_front() {
            Some(file) => file,
            None if self.due > 0 => {
                self.due -= 1;
                self.stuck.pop_front()?
            }
            None => return None,
        };
        self.clearing = true;
        Some(Work::Remove(file))
    }

    fn write(&mut self) -> Option<Work> {
        // Not before it is worth it: a host that keeps up needs none.
        if self.keep != Keep::Disk || self.unsaved(Part::in_memory) <= self.limits.memory / 8 {
            return None;
        }
        // What cannot be removed takes room on the disk too. Without any left,
        // memory has to do.
        if !self.stuck.is_empty() {
            let written = self.parts.iter().filter(|p| !p.in_memory());
            let written: usize = written.map(|p| p.len).sum();
            let stuck = self.stuck.len() * self.limits.part;
            if written + stuck + self.limits.part > self.limits.disk {
                self.stalled = true;
                return None;
            }
        }
        let last = self.parts.len() - 1;
        let part = self.parts.iter().take(last).find(|p| p.in_memory())?;
        let Body::Memory(bytes) = &part.body else {
            return None;
        };
        let file = File {
            at: part.at,
            attempt: self.attempts,
        };
        self.attempts += 1;
        self.writing = Some(file);
        Some(Work::Write(file, bytes.clone()))
    }

    /// After a failure the reader does not wait for the next attempt.
    pub fn wrote(&mut self, file: File, done: bool) {
        self.writing = None;
        self.stalled = !done;
        // It may have been saved or given up meanwhile, or files are not
        // wanted any more. What a failed attempt left behind is not needed
        // either.
        match self.parts.iter_mut().find(|p| p.at == file.at) {
            Some(part) if done && self.keep == Keep::Disk => part.body = Body::File(file, None),
            _ => self.removed.push_back(file),
        }
    }

    pub fn cleared(&mut self, file: File, done: bool) {
        if !done {
            self.stuck.push_back(file);
        }
    }
    /// Some files could not be removed.
    pub fn stuck(&self) -> bool {
        !self.stuck.is_empty()
    }
    /// It is time to try those again.
    pub fn again(&mut self) {
        self.due = self.stuck.len();
    }

    /// The answer to `Fetch`: what `Write` said, or nothing if the file does
    /// not have that any more. Then it is lost.
    pub fn fetched(&mut self, file: File, bytes: Option<Vec<u8>>) {
        let here = |p: &Part| matches!(p.body, Body::File(f, _) if f == file);
        let Some(i) = self.parts.iter().position(here) else {
            return;
        };
        match bytes.filter(|bytes| bytes.len() == self.parts[i].len) {
            Some(bytes) => self.parts[i].body = Body::File(file, Some(bytes)),
            None => {
                self.give_up(i);
                if self.keep == Keep::Paused {
                    self.spared.extend(self.removed.pop_back());
                }
            }
        }
    }

    /// The stream is over. A sequence it left open is none, as when the
    /// shell of a tab is started again, so its last bytes can be given.
    pub fn finish(&mut self) {
        self.images.restart();
        self.mark(Mark {
            at: self.end,
            raw: self.raw,
            last_id: self.images.last_id(),
        });
        self.finished = true;
    }

    /// The place (`raw`) up to which a host that goes on from the cursor can be
    /// given everything now.
    pub fn ready(&self) -> u64 {
        let from = self.place(self.cursor_at, false).from;
        let last = self.marks.back().filter(|m| from.is_some_and(|from| m.at >= from));
        last.map_or(0, |m| m.raw).max(self.cursor.raw)
    }

    /// The program has ended, whoever has read its output or not.
    pub fn finished(&self) -> bool {
        self.finished
    }

    /// The host has been given the last byte there will be.
    pub fn over(&self) -> bool {
        self.finished && self.marks.back().is_none_or(|m| m.raw <= self.cursor.raw)
    }

    /// How far (`raw`) chunks go with what there is by now.
    pub fn reaches(&self) -> u64 {
        let last = self.marks.back().map_or(0, |m| m.raw);
        last.max(self.cursor.raw)
    }

    fn mark(&mut self, mark: Mark) {
        let n = self.marks.len();
        if self.marks.back().is_some_and(|m| m.at == mark.at)
            || (n >= 2 && mark.at - self.marks[n - 2].at < self.limits.spacing)
        {
            self.marks.pop_back();
        }
        self.marks.push_back(mark);
    }

    /// `broken`: what follows `at` directly cannot be used.
    fn place(&self, at: u64, broken: bool) -> Place {
        let next = self.parts.iter().position(|p| p.end() > at);
        let Some(i) = next.filter(|&i| broken || self.parts[i].at > at) else {
            return Place {
                lost_to: None,
                from: Some(at),
            };
        };
        // A program that has ended inside a control string leaves no other
        // place than the end.
        let end = || (self.finished || self.tail.complete()).then_some(self.end);
        Place {
            lost_to: Some(self.parts[i].at),
            from: self.parts.range(i..).find_map(|p| p.safe).or_else(end),
        }
    }

    /// Lost after the last chunk, as far as it is known. `resume` is unknown
    /// while the output that remains begins inside a sequence.
    pub fn notice(&self) -> Option<Notice> {
        let place = self.place(self.cursor_at, false);
        place.lost_to.map(|evicted_to| Notice {
            from: self.cursor_at,
            evicted_to,
            resume: place.from,
        })
    }

    /// Bytes that no history will ever hold, up to now.
    pub fn lost(&self) -> u64 {
        let there: u64 = self
            .parts
            .iter()
            .map(|p| p.end().saturating_sub(p.at.max(self.cursor_at)))
            .sum();
        self.settled
            + self.given.iter().map(|g| g.lost).sum::<u64>()
            + (self.end - self.cursor_at - there)
    }

    /// What follows the cursor, if any of it can be given yet.
    pub fn next(&mut self, max: usize) -> Next {
        let (mut at, mut broken) = (self.cursor_at, false);
        let (loss, from, to) = loop {
            let place = self.place(at, broken);
            let Some(from) = place.from else {
                return Next::Nothing;
            };
            let loss = place.lost_to.map(|evicted_to| Loss {
                from: self.cursor_at,
                evicted_to,
                resume: from,
            });
            // Up to where nothing is missing.
            let mut whole = from;
            for part in self.parts.iter().filter(|p| p.end() > from) {
                if part.at > whole {
                    break;
                }
                whole = part.end();
            }
            let mut to = None;
            for m in &self.marks {
                if m.at < from || m.raw <= self.cursor.raw {
                    continue;
                }
                if m.at > whole || (to.is_some() && m.at - from > max as u64) {
                    break;
                }
                to = Some(Mark { ..*m });
            }
            match to {
                Some(to) => break (loss, from, to),
                // A control string whose middle is lost.
                None if whole < self.end => (at, broken) = (whole, true),
                None => return Next::Nothing,
            }
        };
        let closed = if loss.is_some() { CLOSED } else { &[] };
        let mut bytes = Vec::with_capacity(closed.len() + (to.at - from) as usize);
        bytes.extend(closed);
        for part in &self.parts {
            let (a, b) = (from.max(part.at), to.at.min(part.end()));
            if a < b {
                let there = match &part.body {
                    Body::File(file, None) => return Next::Fetch(*file),
                    Body::File(_, Some(bytes)) => bytes,
                    Body::Memory(bytes) => &**bytes,
                };
                bytes.extend(&there[(a - part.at) as usize..(b - part.at) as usize]);
            }
        }
        let after = self.cursor.append(to.raw, to.last_id, &bytes);
        let chunk = Chunk {
            proof: self.cursor.proof(self.cursor.out, &bytes),
            after: after.clone(),
            loss,
            bytes,
        };
        self.cursor_at = to.at;
        self.given.push_back(Given {
            at: to.at,
            raw: after.raw,
            out: after.out,
            digest: after.witness(),
            lost: loss.map_or(0, |l| l.resume - l.from),
        });
        self.cursor = after;
        if self.given.len() > GIVEN {
            // Only the first one is what was saved; keep it.
            let old = self.given.remove(1).unwrap();
            self.given[1].lost += old.lost;
        }
        self.drop_given();
        Next::Chunk(chunk)
    }

    /// What was read back from files is needed only until it was given. So
    /// are the files themselves without persistence, where no save follows.
    fn drop_given(&mut self) {
        let at = self.cursor_at;
        for part in self.parts.iter_mut().take_while(|p| p.end() <= at) {
            if let Body::File(_, bytes) = &mut part.body {
                *bytes = None;
            }
        }
        while self.keep == Keep::Memory {
            let gone = |p: &Part| p.end() <= at && !p.in_memory();
            let Some(i) = self.parts.iter().position(gone) else {
                break;
            };
            self.give_up(i);
        }
    }

    fn find(&self, raw: u64, out: u64) -> Option<usize> {
        self.given.iter().position(|g| (g.raw, g.out) == (raw, out))
    }

    /// The holder's own proof of a boundary, for a host that found it in
    /// its records. `None`: no host was given this one, or a later one has
    /// been saved.
    pub fn witness(&self, raw: u64, out: u64) -> Option<[u8; 32]> {
        self.find(raw, out).map(|i| self.given[i].digest)
    }

    /// A new host goes on from `point`; without one from the beginning,
    /// which is there only as long as nothing was saved.
    pub fn attach(&mut self, point: Option<Point>) -> bool {
        let point = point.unwrap_or_else(|| self.origin.clone());
        let Some(i) = self.find(point.raw, point.out) else {
            return false;
        };
        if point.verify(self.origin.birth()).is_err() || point.witness() != self.given[i].digest {
            return false;
        }
        self.given.truncate(i + 1);
        self.cursor_at = self.given[i].at;
        self.cursor = point;
        for part in &mut self.parts {
            if let Body::File(_, bytes) = &mut part.body {
                *bytes = None;
            }
        }
        true
    }

    /// A host has saved its history, its index and its record up to the end
    /// of a chunk (FR-87). True again for the same one: the answer to the
    /// first notice may have been lost.
    pub fn saved(&mut self, raw: u64, out: u64) -> bool {
        let Some(i) = self.find(raw, out) else {
            return false;
        };
        self.settled += self.given.drain(..i).map(|g| g.lost).sum::<u64>();
        self.settled += std::mem::take(&mut self.given[0].lost);
        self.released = self.given[0].at;
        while self.parts.front().is_some_and(|p| p.end() <= self.released) {
            // The last one can still grow.
            if self.parts.len() == 1 && self.parts[0].len < self.limits.part {
                break;
            }
            let part = self.parts.pop_front().unwrap();
            self.forget(&part);
        }
        while self.marks.front().is_some_and(|m| m.at < self.released) {
            self.marks.pop_front();
        }
        true
    }

    pub fn origin(&self) -> &Point {
        &self.origin
    }

    /// Unsaved, wherever it is.
    pub fn kept(&self) -> usize {
        self.unsaved(|_| true)
    }

    pub fn image(&self, id: u64) -> Option<Image> {
        self.images.get(id).cloned()
    }
}

#[cfg(test)]
mod tests;
