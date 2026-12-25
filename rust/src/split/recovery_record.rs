//! BT-003 FR-87. The record v1, and what holds for every one of them: the
//! host that restores and the trial that only asks (BT-002 FR-46) must not
//! differ in what they take for a record. Decoding grants no ownership.
use crate::update::process::ProcessId;
use serde::{Deserialize, Serialize};

pub(crate) const MAX_RECORD: u64 = 16 * 1024;

/// Independent evidence from the current owner. A seat may predate the
/// current PTY: its converted byte zero need not be history byte zero.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seat {
    pub area: [u8; 16],
    pub boot: [u8; 16],
    pub holder: ProcessId,
    pub id: String,
    pub birth: [u8; 16],
    pub assignment: serde_json::Value,
    pub launch_revision: Option<String>,
    pub lock_revision: Option<String>,
    pub history_start: u64,
}

impl Seat {
    /// Every part of the identity is there. Zeros and `null` stand for
    /// something that was never found out, and match nothing.
    pub(crate) fn known(&self) -> bool {
        !self.id.is_empty()
            && self.area != [0; 16]
            && self.boot != [0; 16]
            && self.birth != [0; 16]
            && self.holder.pid != 0
            && self.holder.created != 0
            && (self.assignment == 0 || self.assignment.as_str().is_some_and(|s| !s.is_empty()))
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) version: u8,
    pub(crate) seat: Seat,
    pub(crate) history_end: u64,
    pub(crate) raw: u64,
    pub(crate) out: u64,
    pub(crate) last_id: u64,
    pub(crate) tail_sha256: String,
}

impl Record {
    /// A record v1 that can be true. Whether it is, only the history, the
    /// index and the holder can say.
    pub(crate) fn read(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() as u64 > MAX_RECORD {
            return Err("oversized recovery record");
        }
        let record: Self = serde_json::from_slice(bytes).map_err(|_| "invalid recovery record")?;
        if record.version != 1 {
            return Err("unknown recovery version");
        }
        record
            .sound()
            .then_some(record)
            .ok_or("inconsistent recovery record")
    }

    fn sound(&self) -> bool {
        self.seat.known()
            && self.seat.history_start.checked_add(self.out) == Some(self.history_end)
            && self.last_id < 1 << 52
            && self.tail_sha256.len() == 64
            && self
                .tail_sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }
}
