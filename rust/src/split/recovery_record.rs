//! BT-003 FR-87. Shared wire types only. Decoding grants no ownership.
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
