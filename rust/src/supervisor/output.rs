//! What a seat wrote and no host has saved yet (BT-003 FR-88/89).
//!
//! The holder reads the PTY whether or not a host is there. The images are
//! lifted out here, once; what follows from then on is the history as it
//! will be saved. A host takes it in chunks. Each chunk ends where another
//! host could go on, and the holder keeps the proof of every such end until
//! a host says that it has saved that far. Only that releases the bytes.
//!
//! Three counts, never to be mixed up:
//! * `raw`: read from the PTY. It never goes back or skips, so it names a
//!   boundary whatever was lost before it.
//! * `at`: after the images became references, including what was lost.
//! * `out`: what the history of this PTY holds up to there.
//!
//! In memory only. This grants no input and says nothing about the state
//! of the terminal at a boundary (BT-009 FR-51).
use super::replay::{Birth, Loss, Notice, Point};
use crate::image::{Image, Images};
use crate::scrollback::cut::Head;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// The most unsaved output of one seat that is kept in memory (owner's
/// decision of 2026-12-24, #291). What arrives counts, not what was sent.
pub const MEMORY: usize = 8 * 1024 * 1024;
/// A chunk is no longer than this, unless a single control string is.
pub const CHUNK: usize = 256 * 1024;
/// Boundaries closer together than this are not all remembered.
const SPACING: u64 = 16 * 1024;
/// Without a save (persistence off) the ends of chunks would pile up.
const GIVEN: usize = 4096;
/// The string terminator. The chunk before a loss can end inside a sequence
/// or a character, whose rest is gone: it must not swallow what follows.
/// Without one open, a terminal ignores it.
const CLOSED: &[u8] = b"\x1b\\";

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
#[derive(Serialize, Deserialize)]
pub struct Chunk {
    pub after: Point,
    pub loss: Option<Loss>,
    pub proof: [u8; 32],
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

#[derive(Default)]
struct Seek {
    /// The parser's state at `at`.
    head: Head,
    at: u64,
    found: Option<u64>,
}

pub struct Output {
    limit: usize,
    images: Images,
    raw: u64,
    bytes: VecDeque<u8>,
    /// `at` of the first byte kept.
    start: u64,
    /// The parser's state at `start`.
    head: Head,
    /// The search for a place to go on after a loss. It follows the output
    /// once, however often it is asked for.
    seek: Seek,
    marks: VecDeque<Mark>,
    origin: Point,
    /// The end of the last chunk, where the next one begins.
    cursor: Point,
    cursor_at: u64,
    /// Oldest first. The first one is what a host saved last.
    given: VecDeque<Given>,
    settled: u64,
    finished: bool,
}

impl Output {
    /// `last_id`: the images of this PTY are numbered after it.
    pub fn new(birth: Birth, last_id: u64, limit: usize) -> Self {
        let origin = Point::origin(birth, last_id);
        Self {
            limit,
            images: Images::numbered_after(last_id),
            raw: 0,
            bytes: VecDeque::new(),
            start: 0,
            head: Head::default(),
            seek: Seek::default(),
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
        }
    }

    fn end(&self) -> u64 {
        self.start + self.bytes.len() as u64
    }

    fn drop_front(&mut self, n: usize) {
        self.head.consume(self.bytes.drain(..n));
        self.start += n as u64;
        while self.marks.front().is_some_and(|m| m.at < self.start) {
            self.marks.pop_front();
        }
    }

    /// Never refuses: the reader of the PTY must not stop (FR-88).
    pub fn push(&mut self, read: &[u8]) {
        self.raw += read.len() as u64;
        self.bytes.extend(self.images.lift(read));
        let over = self.bytes.len().saturating_sub(self.limit);
        self.drop_front(over);
        self.mark();
    }

    /// The stream is over. A sequence it left open is none, as when the
    /// shell of a tab is started again, so its last bytes can be given.
    pub fn finish(&mut self) {
        self.images.restart();
        self.mark();
        self.finished = true;
    }

    /// The host has been given the last byte there will be.
    pub fn over(&self) -> bool {
        self.finished && self.marks.back().is_none_or(|m| m.raw <= self.cursor.raw)
    }

    fn mark(&mut self) {
        let Some(last_id) = self.images.boundary() else {
            return;
        };
        let at = self.end();
        let n = self.marks.len();
        if self.marks.back().is_some_and(|m| m.at == at)
            || (n >= 2 && at - self.marks[n - 2].at < SPACING)
        {
            self.marks.pop_back();
        }
        self.marks.push_back(Mark {
            at,
            raw: self.raw,
            last_id,
        });
    }

    /// The first place from `start` on where a sequence or a character can
    /// begin. A program that has ended inside a control string leaves no
    /// other place than the end.
    fn resume(&mut self) -> Option<u64> {
        if let Some(found) = self.seek.found.filter(|&at| at >= self.start) {
            return Some(found);
        }
        if self.seek.at < self.start {
            self.seek.at = self.start;
            self.seek.head = self.head.clone();
        }
        let skip = (self.seek.at - self.start) as usize;
        for &b in self.bytes.range(skip..) {
            if self.seek.head.starts(b) {
                self.seek.found = Some(self.seek.at);
                return self.seek.found;
            }
            self.seek.head.consume([b].into_iter());
            self.seek.at += 1;
        }
        // Not kept as found: the next byte can still belong to this one.
        (self.finished || self.seek.head.complete()).then_some(self.seek.at)
    }

    /// Lost after the last chunk, as far as it is known. `resume` is unknown
    /// while the output that remains begins inside a sequence.
    pub fn notice(&mut self) -> Option<Notice> {
        let (from, evicted_to) = (self.cursor_at, self.start);
        (evicted_to > from).then(|| Notice {
            from,
            evicted_to,
            resume: self.resume(),
        })
    }

    /// Bytes that no history will ever hold, up to now.
    pub fn lost(&self) -> u64 {
        self.settled
            + self.given.iter().map(|g| g.lost).sum::<u64>()
            + self.start.saturating_sub(self.cursor_at)
    }

    /// What follows the cursor, if any of it can be given yet.
    pub fn next(&mut self, max: usize) -> Option<Chunk> {
        let loss = if self.start > self.cursor_at {
            Some(Loss {
                from: self.cursor_at,
                evicted_to: self.start,
                resume: self.resume()?,
            })
        } else {
            None
        };
        let from = loss.map_or(self.cursor_at, |l| l.resume);
        let mut to = None;
        for m in &self.marks {
            if m.at < from || m.raw <= self.cursor.raw {
                continue;
            }
            if to.is_some() && m.at - from > max as u64 {
                break;
            }
            to = Some(m);
        }
        let to = to?;
        let range = (from - self.start) as usize..(to.at - self.start) as usize;
        let closed = if loss.is_some() { CLOSED } else { &[] };
        let bytes: Vec<u8> = closed
            .iter()
            .chain(self.bytes.range(range))
            .copied()
            .collect();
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
        Some(chunk)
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
        let n = self.given[0].at.saturating_sub(self.start);
        self.drop_front(n as usize);
        true
    }

    pub fn kept(&self) -> usize {
        self.bytes.len()
    }

    pub fn image(&self, id: u64) -> Option<Image> {
        self.images.get(id).cloned()
    }
}

#[cfg(test)]
mod tests;
