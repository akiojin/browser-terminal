//! BT-010. Only Info crosses the listing boundary. A lock has no expiry.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use crate::coordinator::{now_rfc3339, SessionInfo};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub owner: String,
    pub last_operation_at: String,
    // Public confirmation version, independent of the secret key.
    pub revision: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lock {
    #[serde(flatten)]
    pub info: Info,
    key_hash: String,
}

impl Lock {
    pub fn issue(owner: String) -> (Self, String) {
        let key = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        let info = Info {
            owner, last_operation_at: now_rfc3339(),
            revision: uuid::Uuid::new_v4().to_string(),
        };
        (Self { info, key_hash: Self::hash(&key) }, key)
    }

    fn hash(key: &str) -> String {
        format!("{:x}", Sha256::digest(key.as_bytes()))
    }

    /// The same key opens both.
    pub fn agrees(&self, other: &Self) -> bool {
        self.info.revision == other.info.revision && self.key_hash == other.key_hash
    }

    pub fn accepts(&self, key: Option<&str>) -> bool {
        key.is_some_and(|k| Self::hash(k) == self.key_hash)
    }
}

/// The page opts into the running check. The agent must opt out explicitly
/// and prove it owns a current lock, even if the shell is idle.
#[derive(Clone, Copy)]
pub enum Close {
    Ui { unless_running: bool },
    Api { close_running: bool },
}

pub enum Action {
    Acquire { owner: String, api: bool },
    Takeover { owner: String, reason: String, revision: String },
    Release { api: bool },
    Rename { name: Option<Option<String>>, subtitle: Option<Option<String>>, api: bool },
    Kill(bool),
    Close(Close),
    Reopen { api: bool },
    DeletePast,
}

impl Action {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Acquire { .. } => "acquire",
            Self::Takeover { .. } => "takeover",
            Self::Release { .. } => "release",
            Self::Rename { .. } => "rename",
            Self::Kill(_) => "kill",
            Self::Close(_) => "close",
            Self::Reopen { .. } => "reopen",
            Self::DeletePast => "delete-past",
        }
    }
}

pub enum Outcome {
    Key(String, String),
    Info(SessionInfo),
    Done,
}

#[derive(Debug)]
pub enum Denied {
    Locked,
    Missing,
    Updating,
    Running,
    Shell(String),
}
