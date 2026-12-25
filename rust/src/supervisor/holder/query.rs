//! BT-002 FR-46. A trial has no Writer. Its caller supplies an inventory
//! and independent expected identities, never a directory to enumerate.
use super::*;
use crate::split::recovery_record::{Record, Seat as Expected};
use crate::supervisor::STATE;
use std::collections::HashSet;

#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub expected: Expected,
    pub record: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    nonce: String,
    holder: ProcessId,
    birth: String,
    protocol: u32,
    version: String,
    raw: u64,
    #[serde(default, flatten)]
    more: More,
}

/// What a listing shows as well (BT-006 FR-30). A holder that leaves one
/// out has not said it, and nobody fills it in with a guess.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct More {
    /// The program has ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exited: Option<bool>,
    /// Bytes of output that no history will hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lost: Option<u64>,
    /// How long there has been no writer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub away_ms: Option<u64>,
}

pub(super) fn reply(
    link: &mut transport::Link,
    request: &Request,
    raw: u64,
    more: More,
) -> io::Result<()> {
    send(
        link,
        &Answer {
            nonce: request.generation.nonce.clone(),
            holder: ProcessId::current(),
            birth: request.birth.clone(),
            protocol: PROTOCOL,
            version: build::version().into(),
            raw,
            more,
        },
    )
}

fn check_record(target: &Target) -> io::Result<u64> {
    // Interpret the existing v1 history record without opening history,
    // validating the actual tail, or acknowledging a single byte.
    let r = Record::read(&serde_json::to_vec(&target.record)?).map_err(io::Error::other)?;
    require(r.seat == target.expected, "another seat's recovery record")?;
    Ok(r.raw)
}

fn transient(error: &io::Error) -> bool {
    #[cfg(windows)]
    if error.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_PIPE_BUSY as i32) {
        return true;
    }
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

// A writer may still own the single pipe instance before Ready. Only
// retry opening it, never replay a request or retry a peer mismatch.
pub(super) fn connect_until<T>(
    deadline: Instant,
    mut connect: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    while Instant::now() < deadline {
        match connect() {
            Err(e) if transient(&e) => thread::sleep(
                Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())),
            ),
            result => return result,
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

fn exchange(area: &Path, expected: &Expected, raw: u64, deadline: Instant) -> io::Result<()> {
    let dir = seat_dir(area, &expected.id)?;
    let intent: Intent = load(&dir.join("intent"))?;
    intent.check(&dir)?;
    require(
        expected.holder == identity(&dir)?
            && Uuid::from_bytes(expected.birth).to_string() == intent.birth,
        "unexpected holder or PTY",
    )?;
    let (seen, _) = ask(area, &dir, &intent, expected.holder, deadline)?;
    require(seen >= raw, "incompatible holder reply")
}

/// The question itself: how much the program has written, and what else the
/// holder says. Needs no writer, and changes nothing on either side.
pub(super) fn ask(
    area: &Path,
    dir: &Path,
    intent: &Intent,
    holder: ProcessId,
    deadline: Instant,
) -> io::Result<(u64, More)> {
    require(holder.is_running(), "unexpected holder or PTY")?;
    let request = Request {
        generation: Generation {
            host: ProcessId::current(),
            nonce: Uuid::new_v4().to_string(),
        },
        holder,
        area: area.to_owned(),
        birth: intent.birth.clone(),
        protocol: PROTOCOL,
        secret: load(&dir.join("secret"))?,
        action: Action::Query {
            seat: intent.seat.clone(),
        },
        aside: false,
    };
    let endpoint = intent.endpoint()?;
    let mut link = connect_until(deadline, || {
        require(holder.is_running(), "holder changed")?;
        transport::connect(endpoint, holder.pid)
    })?;
    require(holder.is_running(), "holder changed")?;
    send(&mut link, &request)?;
    let answer: Answer = receive(&mut link)?;
    link.write_all(&[1])?;
    require(
        answer.nonce == request.generation.nonce
            && answer.holder == holder
            && answer.birth == intent.birth
            && answer.protocol == PROTOCOL
            && answer.version == intent.version
            && holder.is_running(),
        "incompatible holder reply",
    )?;
    Ok((answer.raw, answer.more))
}

/// For all of them together.
const LIMIT: Duration = Duration::from_secs(5);
const BLOCKED: &str = "update blocked; keep the seats and restart with a compatible version";

/// Whether this version can go on with everything that is kept there. Nothing
/// is changed, and what the predecessor holds for good is no hindrance: only
/// a holder that runs has to answer.
///
/// The error names every terminal that is the reason: the predecessor tells
/// it to a person.
pub fn check_left(area: &Path) -> Result<(), String> {
    let mut waiting =
        seats(area).map_err(|e| format!("the kept terminals cannot be told ({e})"))?;
    let deadline = Instant::now() + LIMIT;
    let (tx, rx) = mpsc::channel();
    // Side by side, so each has the whole time. (One that is stuck cannot be
    // ended: it is left behind.)
    for seat in waiting.clone() {
        let (area, tx) = (area.to_owned(), tx.clone());
        thread::spawn(move || {
            let answer = check_seat(&area, &seat, deadline);
            let _ = tx.send((seat, answer));
        });
    }
    let mut failures = vec![];
    while !waiting.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok((seat, answer)) = rx.recv_timeout(left) else {
            break;
        };
        waiting.retain(|other| *other != seat);
        if let Err(e) = answer {
            failures.push(format!("terminal {seat}: {}", left::said(&e)));
        }
    }
    let silent = waiting.iter();
    failures.extend(silent.map(|seat| format!("terminal {seat}: {}", left::SILENT)));
    match failures.is_empty() {
        true => Ok(()),
        false => Err(failures.join(", ")),
    }
}

/// Whether the next host would go on with any of it: with something unknown
/// among the seats it restores none.
pub fn check_place(area: &Path) -> Result<(), String> {
    seats(area).map(drop).map_err(|e| format!("the kept terminals cannot be told ({e})"))
}

pub(super) fn seats(area: &Path) -> io::Result<Vec<String>> {
    let state = area.join(STATE);
    match state.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e),
        Ok(there) => require(there.is_dir(), "their place is no directory")?,
    }
    let mut seats = vec![];
    for entry in fs::read_dir(&state)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // (A quit that is not over holds the restore by itself.)
        let ours = [super::super::RECORDS, super::super::shutdown::DIR].contains(&name.as_str());
        if ours || placement::visitor(&name) {
            continue;
        }
        let known = seat_dir(area, &name).is_ok() && entry.file_type()?.is_dir();
        if !known {
            let why = format!("something unknown is among them: \"{name}\" in {STATE}");
            return Err(io::Error::other(why));
        }
        seats.push(name);
    }
    Ok(seats)
}

fn check_seat(area: &Path, seat: &str, deadline: Instant) -> io::Result<()> {
    let dir = seat_dir(area, seat)?;
    let intent: Intent = match load(&dir.join("intent")) {
        // (Nothing was started without it.)
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        intent => intent?,
    };
    intent.check(&dir)?;
    if intent.boot != super::super::identity::boot()? {
        return Ok(());
    }
    let holder = identity(&dir)?;
    if !holder.is_running() {
        return Ok(());
    }
    let records = area
        .join(STATE)
        .join(super::super::RECORDS)
        .join(format!("{}.json", intent.birth));
    let raw = match fs::read(records) {
        // (Nothing of it has been saved yet.)
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        record => {
            let record = Record::read(&record?).map_err(io::Error::other)?;
            require(
                record.seat.id == seat
                    && record.seat.holder == holder
                    && Uuid::from_bytes(record.seat.birth).to_string() == intent.birth,
                "another seat's recovery record",
            )?;
            record.raw
        }
    };
    let (seen, _) = ask(area, &dir, &intent, holder, deadline)?;
    require(seen >= raw, "incompatible holder reply")
}

/// The caller must supply the complete inventory. An empty list means
/// positively no targets; discovery failures must be supplied as Err.
/// The deadline covers the whole inventory, including a stuck connect or
/// synchronous named-pipe read. On timeout the trial must exit before Commit.
pub fn check(area: &Path, inventory: io::Result<Vec<Target>>) -> Result<(), String> {
    let targets = inventory.map_err(|_| format!("holder inventory unavailable: {BLOCKED}"))?;
    let area = area.to_owned();
    within(move |deadline| {
        let mut seen = HashSet::new();
        let mut failures = Vec::new();
        for (index, target) in targets.iter().enumerate() {
            if Instant::now() >= deadline {
                break;
            }
            let id = &target.expected.id;
            let reason = if seat_dir(&area, id).is_err() || !seen.insert(id) {
                Some(format!("invalid or duplicate target #{}", index + 1))
            } else {
                match check_record(target) {
                    Err(e) => Some(format!("{id}: {e}")),
                    // Never echo data read from the peer or secret files.
                    Ok(raw) if exchange(&area, &target.expected, raw, deadline).is_err() => {
                        Some(format!("{id}: incompatible or unavailable holder"))
                    }
                    Ok(_) => None,
                }
            };
            if let Some(reason) = reason {
                failures.push(reason);
            }
        }
        failures
    })
}

/// A connection or a read that is stuck cannot be ended: it is left behind.
fn within(work: impl FnOnce(Instant) -> Vec<String> + Send + 'static) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    let deadline = Instant::now() + LIMIT;
    thread::Builder::new()
        .name("holder-query".into())
        .spawn(move || {
            let failures = work(deadline);
            if Instant::now() < deadline {
                let _ = tx.send(failures);
            }
        })
        .map_err(|_| format!("cannot start holder query: {BLOCKED}"))?;
    let failures = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| format!("holder query incomplete or timed out: {BLOCKED}"))?;
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("{}: {BLOCKED}", failures.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record that this lets through and a restore refuses would commit an
    /// update whose seats cannot be gone on with (#357).
    #[test]
    fn a_record_is_checked_as_the_restore_checks_it() {
        let target = |change: fn(&mut serde_json::Value)| {
            let mut record = serde_json::json!({
                "version": 1,
                "seat": {
                    "area": vec![1u8; 16], "boot": vec![2u8; 16],
                    "holder": {"pid": 42, "created": 123},
                    "id": "seat-7", "birth": vec![3u8; 16], "assignment": 0,
                    "launch_revision": null, "lock_revision": null, "history_start": 5
                },
                "history_end": 7, "raw": 9, "out": 2, "last_id": 0,
                "tail_sha256": "ab".repeat(32)
            });
            change(&mut record);
            Target {
                expected: serde_json::from_value(record["seat"].clone()).unwrap(),
                record,
            }
        };
        assert_eq!(check_record(&target(|_| {})).unwrap(), 9);
        for change in [
            (|r| {
                r["seat"]["area"] = vec![0u8; 16].into();
                r["seat"]["boot"] = vec![0u8; 16].into();
            }) as fn(&mut serde_json::Value),
            |r| r["seat"]["assignment"] = serde_json::Value::Null,
            |r| r["seat"]["assignment"] = 7.into(),
            |r| r["tail_sha256"] = "AB".repeat(32).into(),
            |r| r["version"] = 2.into(),
        ] {
            assert!(check_record(&target(change)).is_err());
        }
        let mut other = target(|_| {});
        other.expected.birth = [4; 16];
        assert!(check_record(&other).is_err());
    }

    /// BT-002 AC-13: what is a reason not to commit, and what is none.
    #[test]
    fn only_what_may_run_has_to_be_understood() {
        let area = env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&area).unwrap();
        let area = area.canonicalize().unwrap();
        check_left(&area).unwrap();
        let dir = seat_dir(&area, "a1000001").unwrap();
        fs::create_dir_all(&dir).unwrap();
        // (Nothing was started yet.)
        check_left(&area).unwrap();
        // What a quit has put beside the seats.
        fs::create_dir(area.join(STATE).join(super::super::super::shutdown::DIR)).unwrap();
        check_left(&area).unwrap();
        let intent = |protocol, boot| {
            let intent = Intent {
                area: area.clone(),
                seat: "a1000001".into(),
                birth: Uuid::new_v4().to_string(),
                host: ProcessId::current(),
                boot,
                slot: "a".into(),
                launcher: None,
                digest: "0".repeat(64),
                version: build::version().into(),
                protocol,
                args: vec![],
                watch_login: false,
            };
            save(&dir.join("intent"), &intent).unwrap();
        };
        let boot = super::super::super::identity::boot().unwrap();
        let refused = |why: &str| {
            let error = check_left(&area).unwrap_err();
            assert!(error.contains(why), "{error}");
        };
        intent(PROTOCOL + 1, boot);
        refused("incompatible holder record");
        // Its holder may run, and cannot be asked.
        intent(PROTOCOL, boot);
        refused("a1000001");
        // Of another start of the computer nothing runs.
        intent(PROTOCOL, [7; 16]);
        check_left(&area).unwrap();
        intent(PROTOCOL, boot);
        let holder = |id: ProcessId| {
            let result = spawn::RelayResult {
                mediator: id,
                started: Some(id),
                error: None,
            };
            save(&dir.join("result"), &result).unwrap();
        };
        holder(ProcessId {
            pid: u32::MAX,
            created: 1,
        });
        check_left(&area).unwrap();
        // One that runs, and is none.
        save(&dir.join("secret"), &String::new()).unwrap();
        holder(ProcessId::current());
        refused("a1000001");
        fs::remove_dir_all(&dir).unwrap();
        fs::write(dir.parent().unwrap().join(".DS_Store"), b"").unwrap();
        check_left(&area).unwrap();
        assert!(dir.parent().unwrap().join(".DS_Store").exists());
        fs::write(dir.parent().unwrap().join("what is this"), b"").unwrap();
        refused("cannot be told");
        fs::remove_dir_all(area).unwrap();
    }

    #[test]
    fn busy_connection_retries_only_until_the_inventory_deadline() {
        #[cfg(windows)]
        let busy =
            || io::Error::from_raw_os_error(windows_sys::Win32::Foundation::ERROR_PIPE_BUSY as i32);
        #[cfg(not(windows))]
        let busy = || io::Error::from(io::ErrorKind::WouldBlock);
        let mut calls = 0;
        connect_until(Instant::now() + Duration::from_secs(1), || {
            calls += 1;
            if calls == 1 {
                Err(busy())
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(calls, 2);
        let deadline = Instant::now() + Duration::from_millis(40);
        let stuck = connect_until(deadline, || Err::<(), _>(busy()));
        assert_eq!(stuck.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(Instant::now() >= deadline);
        let expired = connect_until(deadline, || Ok(()));
        assert_eq!(expired.unwrap_err().kind(), io::ErrorKind::TimedOut);
        let mut attempts = 0;
        let bad = connect_until(Instant::now() + Duration::from_secs(1), || {
            attempts += 1;
            Err::<(), _>(io::Error::other("unexpected peer"))
        });
        assert_eq!(bad.unwrap_err().to_string(), "unexpected peer");
        assert_eq!(attempts, 1);
    }
}
