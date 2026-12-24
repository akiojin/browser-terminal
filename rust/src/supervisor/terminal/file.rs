//! The terminal state beside a seat's recovery record (BT-003 FR-87, BT-009
//! FR-51). One file per place: `<birth>.<raw>-<out>.state`. It is on disk
//! before the record that names the place, and the one before it goes after
//! that. So whatever step the host dies at, the record that counts has its
//! state. The record itself stays as it is.
use super::{Reason, State, STATE_MAX};
use crate::supervisor::replay::Birth;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const FILE_VERSION: u32 = 1;
/// The first line: everything but the state.
const HEAD_MAX: usize = 64 * 1024;

/// The place of a recovery record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub birth: Birth,
    pub raw: u64,
    pub out: u64,
}

/// What happened to the terminal, and is not in the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum What {
    /// Another size from here on.
    Size(u16, u16),
    /// A new program begins below what there was: that went into the history.
    Below,
    /// The person had it reset: the screen was thrown away.
    Reset,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// In the tab's stream.
    pub at: u64,
    pub what: What,
}
/// So many of the newest are kept. (A screenful of output later they make no
/// difference.)
pub const STEPS_MAX: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terminal {
    /// The state, and its place in the tab's stream; or why there is none.
    pub state: Result<(u64, State), Reason>,
    pub about: About,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct About {
    /// The size before the first of `steps`, and as it is.
    pub first: (u16, u16),
    pub size: (u16, u16),
    pub steps: Vec<Step>,
    pub title: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    version: u32,
    key: Key,
    about: About,
    at: u64,
    /// Of the state that follows. None follows: why.
    sha256: Option<String>,
    unknown: Option<String>,
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn prefix(birth: Birth) -> String {
    format!("{}.", uuid::Uuid::from_bytes(birth))
}
fn path(dir: &Path, key: Key) -> PathBuf {
    dir.join(format!("{}{}-{}.state", prefix(key.birth), key.raw, key.out))
}

/// Before the record of the same place.
pub fn write(dir: &Path, key: Key, terminal: &Terminal) -> io::Result<()> {
    let state = match &terminal.state {
        Ok((at, state)) => state.encode().map(|bytes| (*at, bytes)),
        Err(reason) => Err(super::Unknown { reason: *reason }),
    };
    let head = Head {
        version: FILE_VERSION,
        key,
        about: terminal.about.clone(),
        at: state.as_ref().map_or(0, |s| s.0),
        sha256: state.as_ref().ok().map(|s| sha256(&s.1)),
        unknown: state.as_ref().err().map(|e| e.reason.id().to_owned()),
    };
    let mut bytes = serde_json::to_vec(&head)?;
    bytes.push(b'\n');
    if let Ok((_, state)) = state {
        bytes.extend(state);
    }
    let path = path(dir, key);
    let tmp = path.with_extension("state.tmp");
    let _ = fs::remove_file(&tmp);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let done = (|| {
        let mut file = options.open(&tmp)?;
        // (Not synced: when the computer goes down the PTY goes with it.)
        file.write_all(&bytes)?;
        drop(file);
        fs::rename(&tmp, &path)
    })();
    if done.is_err() {
        let _ = fs::remove_file(tmp);
    }
    done
}

/// What was written for the place of the record that was restored.
pub fn read(dir: &Path, key: Key) -> Result<Terminal, Reason> {
    const NO: Reason = Reason::Damaged;
    let path = path(dir, key);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Reason::NoRecord),
        Ok(m) if m.is_file() => {}
        _ => return Err(NO),
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|f| {
            f.take((HEAD_MAX + STATE_MAX + 2) as u64)
                .read_to_end(&mut bytes)
        })
        .map_err(|_| NO)?;
    let end = bytes.iter().take(HEAD_MAX).position(|&b| b == b'\n');
    let (head, state) = bytes.split_at(end.ok_or(NO)?);
    let state = &state[1..];
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    let version: Version = serde_json::from_slice(head).map_err(|_| NO)?;
    if version.version != FILE_VERSION {
        return Err(Reason::UnknownVersion);
    }
    let head: Head = serde_json::from_slice(head).map_err(|_| NO)?;
    let state = match (head.sha256, head.unknown) {
        (Some(digest), None) if digest == sha256(state) => {
            State::decode(state).map(|state| (head.at, state)).map_err(|e| e.reason)
        }
        (None, Some(why)) if state.is_empty() => Err(Reason::named(&why).unwrap_or(NO)),
        _ => Err(NO),
    };
    let sizes = [head.about.first, head.about.size];
    let sound = head.key == key
        && head.about.steps.len() <= STEPS_MAX
        && head.about.steps.is_sorted_by_key(|s| s.at)
        && sizes.iter().all(|s| s.0 > 0 && s.1 > 0);
    if !sound {
        return Err(NO);
    }
    Ok(Terminal {
        state,
        about: head.about,
    })
}

/// Those of the same PTY go, but for `keep`.
pub fn forget(dir: &Path, birth: Birth, keep: Option<Key>) {
    let (prefix, keep) = (prefix(birth), keep.map(|key| path(dir, key)));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let ours = name.to_str().is_some_and(|n| {
            n.starts_with(&prefix) && (n.ends_with(".state") || n.ends_with(".state.tmp"))
        });
        if ours && Some(entry.path()) != keep {
            let _ = fs::remove_file(entry.path());
        }
    }
}
