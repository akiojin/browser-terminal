//! What a save brought of a tab and could not put into its history, for tabs
//! whose PTY a holder keeps (BT-003 FR-87). The session's memory has let go of
//! it, and the holder may not have all of it any more: it stays here until the
//! next save, which brings it again.
use super::recovery::Retained;
use super::{file_name, Closed, OpenSave, Snapshot, Writer};
use crate::scrollback::MAX_UNSAVED_BYTES;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// By the session's id. Entries go once their history is written.
#[derive(Debug, Default)]
pub struct Unwritten(HashMap<String, Entry>);

#[derive(Debug, Default)]
struct Entry {
    save: Option<OpenSave>,
    /// See [`Retained::lost_to`].
    lost_to: Option<u64>,
}

/// The last save of the tab `id`, whether it is open, was closed, or was
/// closed and opened again since.
fn save_of<'a>(snapshot: &'a mut Snapshot, id: &str) -> Option<&'a mut OpenSave> {
    if let Some(at) = snapshot.open.iter().position(|open| open.id == id) {
        return Some(&mut snapshot.open[at]);
    }
    let is = |closed: &Option<Closed>| closed.as_ref().is_some_and(|c| c.last.id == id);
    if let Some(at) = snapshot.past.iter().position(|past| is(&past.closed)) {
        let past = Arc::make_mut(&mut snapshot.past[at]);
        return past.closed.as_mut().map(|closed| &mut closed.last);
    }
    let adopts = snapshot.open.iter_mut().filter_map(|o| o.adopt.as_mut());
    let adopt = Arc::make_mut(adopts.into_iter().find(|a| is(&a.closed))?);
    adopt.closed.as_mut().map(|closed| &mut closed.last)
}

impl Unwritten {
    /// `snapshot` brings what was left over as well.
    pub fn join(&mut self, writer: &mut Writer, snapshot: &mut Snapshot, places: &mut [Retained]) {
        self.0.retain(|id, entry| {
            let Some(save) = save_of(snapshot, id) else {
                return false; // (the tab is gone, and its history with it)
            };
            if let Some(earlier) = &entry.save {
                save.take_over(earlier);
            }
            let place = places.iter_mut().find(|place| place.seat.id == *id);
            if place.is_none() {
                writer.mend(id, save.from);
            }
            // The session was asked for all it has, and this is it: what is
            // still missing in front of it is nowhere any more.
            if save.from <= save.start {
                entry.lost_to = entry.lost_to.max(Some(save.from));
            }
            if let Some(place) = place {
                place.lost_to = entry.lost_to;
            }
            true
        });
    }

    /// After the save. `left_out`: whose history was not written; `retained`:
    /// the tabs this is for; `settled`: those that have their receipt. Answers
    /// how many bytes of whom had to be given up.
    pub fn keep(
        &mut self,
        snapshot: &mut Snapshot,
        left_out: &HashSet<String>,
        retained: &HashSet<String>,
        settled: &HashSet<String>,
    ) -> Vec<(String, u64)> {
        let mut lost = Vec::new();
        for id in retained {
            if !left_out.contains(id) {
                match self.0.get_mut(id) {
                    // (Until then the hole has to be accounted for.)
                    Some(entry) if !settled.contains(id) => entry.save = None,
                    _ => drop(self.0.remove(id)),
                }
                continue;
            }
            let Some(save) = save_of(snapshot, id) else {
                continue;
            };
            let entry = self.0.entry(id.clone()).or_default();
            entry.save = if save.bytes.len() > MAX_UNSAVED_BYTES {
                lost.push((id.clone(), save.bytes.len() as u64));
                None
            } else {
                Some(save.clone())
            };
        }
        lost
    }
}

impl Writer {
    /// Whether the last save got as far as its index.
    pub fn indexed(&self) -> bool {
        self.indexed
    }

    /// Whether what is behind the last good byte of a history may never have
    /// got to the disk.
    #[cfg(test)]
    pub fn doubts(&self, id: &str) -> bool {
        let name = file_name("open", id);
        self.suspect.contains_key(&name) || self.unread.contains(&name)
    }

    /// Whose history the last save did not write as the snapshot has it, by
    /// the sessions' ids.
    pub fn left_out(&mut self, snapshot: &Snapshot, retained: &HashSet<String>) -> HashSet<String> {
        let mut out = HashSet::new();
        for open in &snapshot.open {
            let name = file_name("open", &open.id);
            let end = self.state(&name).map(|state| state.origin + state.len);
            // (An empty history has no file.)
            let there = end.unwrap_or(open.start) == open.end();
            let doubted = self.suspect.contains_key(&name) || self.unread.contains(&name);
            let bad = retained.contains(&open.id) && doubted;
            if !there || bad || self.failed.contains(&name) {
                out.insert(open.id.clone());
            }
        }
        for past in &snapshot.past {
            if past.closed.is_some() && !self.past.contains(&file_name("past", &past.id)) {
                out.insert(past.id.clone());
            }
        }
        out
    }
}
