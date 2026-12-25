//! The record of a switch (BT-007 FR-9, FR-11, FR-12): how things were
//! when it began, and how far it got. From the record and from what is
//! the case now follows what a run does next — so a run that was cut off
//! anywhere, and run again, ends where an uninterrupted one does.
//!
//! The record is written before each step that changes something outside
//! the install directory, and — FR-9 step 6 — before the registrations
//! for the login are touched. It lives in the install directory
//! (`<install>/switch.json`); nothing is written into the config
//! directory (FR-17). It holds paths and states, nothing secret.
//!
//! How things were at the beginning is recorded before the stop and kept: a
//! run that goes on after the Node version was stopped would otherwise find
//! it "not running" and, on a failure, leave it stopped. It is looked at
//! again only where nothing was stopped yet or the Node version serves (again)
//! (FR-34): then what is seen IS the state to go back to.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "switch.json";
pub const FORMAT: u64 = 1;

/// How far a switch got. The order is the order of the steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reached {
    /// Step 1 passed: nothing has been changed.
    Checked,
    /// Step 2: the entries, the slot and the selection record are there.
    Placed,
    /// Step 3: the Rust version read the store and gave its plan.
    Planned,
    /// Step 4 is under way: from here on the Node version may be gone.
    StoppingNode,
    /// Step 4: the Node version is gone and the port is free.
    NodeStopped,
    /// Step 5: the Rust version is Ready and Stable on the real port.
    Serving,
    /// Step 6 is under way: the registrations for the login are being
    /// changed. There is no way back from here, only on.
    Switching,
    /// Step 7: confirmed. The switch is complete.
    Done,
}

/// How things were when the switch began (step 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Initial {
    /// The Node version's tree.
    pub node_tree: PathBuf,
    pub config: PathBuf,
    /// The Node version was serving.
    pub node_running: bool,
    /// The Node version was registered for the login.
    pub node_registered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub format: u64,
    pub started_ms: u64,
    pub updated_ms: u64,
    pub initial: Initial,
    pub reached: Reached,
    /// Where the store was copied to before the Node version was stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<PathBuf>,
}

impl Record {
    pub fn begin(initial: Initial, now_ms: u64) -> Record {
        Record { format: FORMAT, started_ms: now_ms, updated_ms: now_ms, initial, reached: Reached::Checked, backup: None }
    }

    /// The record at a later step. It never goes back: a run that goes
    /// over an earlier step again leaves the record where it was.
    pub fn at(&self, reached: Reached, now_ms: u64) -> Record {
        Record { reached: self.reached.max(reached), updated_ms: now_ms, ..self.clone() }
    }
}

pub fn path_in(install: &Path) -> PathBuf {
    install.join(FILE_NAME)
}

/// Why a record that is there is not used.
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    /// Not a record of this format. The installer stops: it does not
    /// begin anew over a switch it cannot read.
    NotUnderstood(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Io(e) => write!(f, "the record of the switch cannot be read: {e}"),
            ReadError::NotUnderstood(why) => write!(f, "the record of the switch is not understood: {why}"),
        }
    }
}

/// The record of the switch in `install`; `None` when none was begun.
pub fn read(install: &Path) -> Result<Option<Record>, ReadError> {
    let bytes = match std::fs::read(path_in(install)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ReadError::Io(e)),
    };
    let record: Record = serde_json::from_slice(&bytes).map_err(|e| ReadError::NotUnderstood(e.to_string()))?;
    if record.format != FORMAT {
        return Err(ReadError::NotUnderstood(format!("format {}", record.format)));
    }
    Ok(Some(record))
}

/// Write the record: the old one or the new one, never a torn one, and
/// on disk when this returns.
pub fn write(install: &Path, record: &Record) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(record).expect("a record is plain data");
    crate::update::journal::write_atomically(&path_in(install), &bytes)
}

/// What is the case now, as far as the next step depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    /// The Node version answers on the port.
    pub node_running: bool,
    /// The Rust version of this install serves on the port.
    pub rust_serving: bool,
    /// A registration of the Node version for the login is left, in any
    /// of its forms.
    pub node_registered: bool,
    /// The fixed entry is registered for the login.
    pub entry_registered: bool,
}

/// What a run does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Step 2.
    Place,
    /// Step 3.
    Plan,
    /// Step 4, with everything FR-10 puts before it (consent, the wait
    /// for the store to rest, the copy).
    StopNode,
    /// Step 5: start the Rust version and see it Ready and Stable.
    StartRust,
    /// Step 6, first half: remove the Node version's registrations, all
    /// forms, and see that none is left.
    UnregisterNode,
    /// Step 6, second half: register the fixed entry.
    RegisterEntry,
    /// Step 7.
    Confirm,
    /// The switch is complete; there is nothing to do.
    Nothing,
}

/// The next step of a switch that got as far as `reached`, given what is
/// the case now.
///
/// Up to step 3 nothing outside the install directory was changed, and
/// the steps can simply be gone through again. From step 4 on it is what
/// is seen that decides — the record only says that the Node version was
/// (or is being) given up:
///
/// * the Rust version is started whenever it does not serve (a machine
///   that went down in the middle of step 6 comes back with neither
///   running: FR-9 step 6, AC-13), and nothing of step 6 is done before
///   it is Ready and Stable;
/// * the Node version's registration goes before the entry's comes, so
///   that both are never registered (FR-12).
pub fn next(reached: Reached, seen: Seen) -> Next {
    match reached {
        Reached::Checked => Next::Place,
        Reached::Placed => Next::Plan,
        Reached::Planned => Next::StopNode,
        Reached::Done => Next::Nothing,
        Reached::StoppingNode | Reached::NodeStopped | Reached::Serving | Reached::Switching => {
            if seen.node_running {
                // Only possible before step 5 has passed: the stop did
                // not take effect, or was never given.
                Next::StopNode
            } else if !seen.rust_serving {
                Next::StartRust
            } else if seen.node_registered {
                Next::UnregisterNode
            } else if !seen.entry_registered {
                Next::RegisterEntry
            } else {
                Next::Confirm
            }
        }
    }
}

/// What a failed run does about the Node version (FR-11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeAfterFailure {
    /// It ran when the switch began: see that it answers, and start it
    /// with its own `start` if it does not.
    EnsureRunning,
    /// It did not run when the switch began: it is not started.
    LeaveStopped,
}

/// What a failure leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnFailure {
    /// Back to how things were: a Rust version that was started is ended,
    /// the Node version is brought back to its state at the beginning.
    /// The files that were placed stay.
    Undo(NodeAfterFailure),
    /// Step 6 was begun: the registrations may already name the Rust
    /// version, and the Rust version serves. Nothing is undone; the run
    /// stops with the record as it is, and running it again goes on.
    GoOn,
}

/// What a failure after `record.reached` leads to. (A failure of step 1
/// leaves no record: nothing was changed, nothing is put back.)
pub fn on_failure(record: &Record) -> OnFailure {
    if record.reached >= Reached::Switching {
        OnFailure::GoOn
    } else if record.initial.node_running {
        OnFailure::Undo(NodeAfterFailure::EnsureRunning)
    } else {
        OnFailure::Undo(NodeAfterFailure::LeaveStopped)
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::Scratch;
    use super::*;

    const ALL: [Reached; 8] = [
        Reached::Checked,
        Reached::Placed,
        Reached::Planned,
        Reached::StoppingNode,
        Reached::NodeStopped,
        Reached::Serving,
        Reached::Switching,
        Reached::Done,
    ];

    fn initial(node_running: bool, node_registered: bool) -> Initial {
        Initial { node_tree: "D:/src/browser terminal".into(), config: "D:/設定/config.toml".into(), node_running, node_registered }
    }

    fn seen(node_running: bool, rust_serving: bool, node_registered: bool, entry_registered: bool) -> Seen {
        Seen { node_running, rust_serving, node_registered, entry_registered }
    }

    #[test]
    fn the_record_round_trips_and_no_record_is_no_switch() {
        let dir = Scratch::new("progress");
        assert_eq!(read(dir.path()).unwrap(), None);
        let mut record = Record::begin(initial(true, true), 1_000);
        write(dir.path(), &record).unwrap();
        assert_eq!(read(dir.path()).unwrap(), Some(record.clone()));
        record = record.at(Reached::StoppingNode, 2_000);
        record.backup = Some("D:/控え/before-stop".into());
        write(dir.path(), &record).unwrap();
        let back = read(dir.path()).unwrap().unwrap();
        assert_eq!(back, record);
        assert_eq!((back.started_ms, back.updated_ms, back.reached), (1_000, 2_000, Reached::StoppingNode));
        // Only the record is in the directory: no temporary file is left.
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, [std::ffi::OsString::from(FILE_NAME)]);
    }

    #[test]
    fn the_steps_are_written_by_name_and_keep_their_order() {
        let text = serde_json::to_string(&Record::begin(initial(false, false), 1).at(Reached::NodeStopped, 2)).unwrap();
        assert!(text.contains(r#""reached":"node-stopped""#), "{text}");
        assert!(!text.contains("backup"), "{text}");
        assert!(ALL.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn a_record_never_goes_back_and_keeps_how_things_were() {
        let record = Record::begin(initial(true, false), 1).at(Reached::Serving, 5);
        let again = record.at(Reached::Placed, 9);
        assert_eq!((again.reached, again.updated_ms, again.started_ms), (Reached::Serving, 9, 1));
        assert_eq!(again.initial, record.initial);
    }

    #[test]
    fn a_record_that_is_not_understood_stops_the_installer() {
        let dir = Scratch::new("progress-bad");
        let good = serde_json::to_value(Record::begin(initial(true, true), 1)).unwrap();
        let mut other_format = good.clone();
        other_format["format"] = 2.into();
        let mut unknown_step = good.clone();
        unknown_step["reached"] = "halfway".into();
        let mut extra = good.clone();
        extra["surprise"] = true.into();
        for bytes in [b"".to_vec(), b"{".to_vec(), other_format.to_string().into_bytes(), unknown_step.to_string().into_bytes(), extra.to_string().into_bytes()] {
            std::fs::write(path_in(dir.path()), &bytes).unwrap();
            let error = read(dir.path()).unwrap_err();
            assert!(matches!(error, ReadError::NotUnderstood(_)), "{}: {error}", String::from_utf8_lossy(&bytes));
        }
    }

    #[test]
    fn up_to_the_plan_the_steps_follow_each_other_whatever_is_seen() {
        for bits in 0..16u8 {
            let seen = seen(bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0);
            assert_eq!(next(Reached::Checked, seen), Next::Place);
            assert_eq!(next(Reached::Placed, seen), Next::Plan);
            assert_eq!(next(Reached::Planned, seen), Next::StopNode);
            assert_eq!(next(Reached::Done, seen), Next::Nothing);
        }
    }

    /// An uninterrupted run, a run killed right after each step and run
    /// again (AC-13), and the machine going down in the middle of step 6.
    #[test]
    fn from_the_stop_on_what_is_seen_decides() {
        for reached in [Reached::StoppingNode, Reached::NodeStopped, Reached::Serving, Reached::Switching] {
            // The stop did not take effect.
            assert_eq!(next(reached, seen(true, false, true, false)), Next::StopNode, "{reached:?}");
            // Node gone, Rust not up yet — also after a power loss in step 6.
            assert_eq!(next(reached, seen(false, false, true, false)), Next::StartRust, "{reached:?}");
            assert_eq!(next(reached, seen(false, false, false, false)), Next::StartRust, "{reached:?}");
            assert_eq!(next(reached, seen(false, false, false, true)), Next::StartRust, "{reached:?}");
            // Rust serves: the registrations, Node's first.
            assert_eq!(next(reached, seen(false, true, true, false)), Next::UnregisterNode, "{reached:?}");
            assert_eq!(next(reached, seen(false, true, false, false)), Next::RegisterEntry, "{reached:?}");
            assert_eq!(next(reached, seen(false, true, false, true)), Next::Confirm, "{reached:?}");
        }
    }

    /// FR-12, AC-6: at no point does a run register the entry while a
    /// registration of the Node version is left, and none of step 6 is
    /// done while the Rust version does not serve.
    #[test]
    fn both_are_never_registered_and_nothing_is_switched_before_rust_serves() {
        for reached in ALL {
            for bits in 0..16u8 {
                let seen = seen(bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0);
                let step = next(reached, seen);
                if step == Next::RegisterEntry {
                    assert!(!seen.node_registered, "{reached:?} {seen:?}");
                }
                if matches!(step, Next::UnregisterNode | Next::RegisterEntry | Next::Confirm) {
                    assert!(seen.rust_serving && !seen.node_running, "{reached:?} {seen:?}");
                    assert!(reached >= Reached::StoppingNode, "{reached:?}");
                }
            }
        }
    }

    /// Following `next` from any state, doing what it says, ends at
    /// Confirm with the entry registered and no Node registration.
    #[test]
    fn a_run_from_any_point_ends_in_the_same_state() {
        for reached in [Reached::StoppingNode, Reached::NodeStopped, Reached::Serving, Reached::Switching] {
            for bits in 0..16u8 {
                let mut now = seen(bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0);
                let mut steps = Vec::new();
                loop {
                    let step = next(reached, now);
                    steps.push(step);
                    match step {
                        Next::StopNode => now.node_running = false,
                        Next::StartRust => now.rust_serving = true,
                        Next::UnregisterNode => now.node_registered = false,
                        Next::RegisterEntry => now.entry_registered = true,
                        Next::Confirm => break,
                        other => panic!("{other:?} from {reached:?}"),
                    }
                    assert!(steps.len() <= 4, "{steps:?}");
                }
                assert_eq!(now, seen(false, true, false, true), "{reached:?} {bits}: {steps:?}");
            }
        }
    }

    /// FR-11, AC-5.
    #[test]
    fn a_failure_before_the_registrations_puts_the_node_version_back_as_it_was() {
        for reached in [Reached::Checked, Reached::Placed, Reached::Planned, Reached::StoppingNode, Reached::NodeStopped, Reached::Serving] {
            let ran = Record::begin(initial(true, true), 1).at(reached, 2);
            assert_eq!(on_failure(&ran), OnFailure::Undo(NodeAfterFailure::EnsureRunning), "{reached:?}");
            let stood = Record::begin(initial(false, true), 1).at(reached, 2);
            assert_eq!(on_failure(&stood), OnFailure::Undo(NodeAfterFailure::LeaveStopped), "{reached:?}");
        }
        for reached in [Reached::Switching, Reached::Done] {
            for running in [true, false] {
                assert_eq!(on_failure(&Record::begin(initial(running, true), 1).at(reached, 2)), OnFailure::GoOn);
            }
        }
    }
}
