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
/// The second line: everything but the state.
const HEAD_MAX: usize = 64 * 1024;
const SEAL_MAX: usize = 1024;
/// No window has so many cells: a page would run out of memory.
const CELLS_MAX: usize = 16 * 1024 * 1024;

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

/// The first line. `sha256`: of all that follows it.
#[derive(Serialize, Deserialize)]
struct Seal {
    version: u32,
    #[serde(default)]
    sha256: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    key: Key,
    about: About,
    at: u64,
    /// Why no state follows.
    unknown: Option<String>,
}
/// A line, and what follows it.
fn line(bytes: &[u8], most: usize) -> Option<(&[u8], &[u8])> {
    let end = bytes.iter().take(most).position(|&b| b == b'\n')?;
    Some((&bytes[..end], &bytes[end + 1..]))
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
        key,
        about: terminal.about.clone(),
        at: state.as_ref().map_or(0, |s| s.0),
        unknown: state.as_ref().err().map(|e| e.reason.id().to_owned()),
    };
    let mut sealed = serde_json::to_vec(&head)?;
    sealed.push(b'\n');
    if let Ok((_, state)) = state {
        sealed.extend(state);
    }
    let seal = Seal {
        version: FILE_VERSION,
        sha256: sha256(&sealed),
    };
    let mut bytes = serde_json::to_vec(&seal)?;
    bytes.push(b'\n');
    bytes.extend(sealed);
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
            f.take((SEAL_MAX + HEAD_MAX + STATE_MAX) as u64)
                .read_to_end(&mut bytes)
        })
        .map_err(|_| NO)?;
    let (seal, sealed) = line(&bytes, SEAL_MAX).ok_or(NO)?;
    let seal: Seal = serde_json::from_slice(seal).map_err(|_| NO)?;
    if seal.version != FILE_VERSION {
        return Err(Reason::UnknownVersion);
    }
    if seal.sha256 != sha256(sealed) {
        return Err(NO);
    }
    let (head, state) = line(sealed, HEAD_MAX).ok_or(NO)?;
    let mut head: Head = serde_json::from_slice(head).map_err(|_| NO)?;
    let state = match head.unknown {
        None => State::decode(state).map(|state| (head.at, state)).map_err(|e| e.reason),
        Some(why) if state.is_empty() => Err(Reason::named(&why).unwrap_or(NO)),
        Some(_) => Err(NO),
    };
    let about = &mut head.about;
    about.title = crate::title::clean(about.title.as_bytes());
    let steps = about.steps.iter().filter_map(|step| match step.what {
        What::Size(cols, rows) => Some((cols, rows)),
        What::Below | What::Reset => None,
    });
    let mut sizes = steps.chain([about.first, about.size]);
    let sound = head.key == key
        && about.steps.len() <= STEPS_MAX
        && about.steps.is_sorted_by_key(|s| s.at)
        && sizes.all(|s| s.0 > 0 && s.1 > 0 && usize::from(s.0) * usize::from(s.1) <= CELLS_MAX);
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
