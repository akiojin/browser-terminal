//! BT-002 FR-46. A trial has no Writer. Its caller supplies an inventory
//! and independent expected identities, never a directory to enumerate.
use super::*;
use crate::split::recovery_record::{Record, Seat as Expected};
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
    let holder = identity(&dir)?;
    require(
        expected.holder == holder
            && holder.is_running()
            && Uuid::from_bytes(expected.birth).to_string() == intent.birth,
        "unexpected holder or PTY",
    )?;
    let (seen, _) = ask(&dir, &intent, holder, deadline)?;
    require(seen >= raw, "incompatible holder reply")
}

/// The question itself: how much the program has written, and what else the
/// holder says. Needs no writer, and changes nothing on either side.
pub(super) fn ask(
    dir: &Path,
    intent: &Intent,
    holder: ProcessId,
    deadline: Instant,
) -> io::Result<(u64, More)> {
    let request = Request {
        generation: Generation {
            host: ProcessId::current(),
            nonce: Uuid::new_v4().to_string(),
        },
        holder,
        area: intent.area.clone(),
        birth: intent.birth.clone(),
        protocol: PROTOCOL,
        secret: load(&dir.join("secret"))?,
        action: Action::Query {
            seat: intent.seat.clone(),
        },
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

const BLOCKED: &str = "update blocked; keep the seats and restart with a compatible version";

/// The caller must supply the complete inventory. An empty list means
/// positively no targets; discovery failures must be supplied as Err.
/// The deadline covers the whole inventory, including a stuck connect or
/// synchronous named-pipe read. On timeout the trial must exit before Commit.
pub fn check(area: &Path, inventory: io::Result<Vec<Target>>) -> Result<(), String> {
    let targets = inventory.map_err(|_| format!("holder inventory unavailable: {BLOCKED}"))?;
    let area = area.to_owned();
    let (tx, rx) = mpsc::channel();
    let deadline = Instant::now() + Duration::from_secs(5);
    thread::Builder::new()
        .name("holder-query".into())
        .spawn(move || {
            let mut seen = HashSet::new();
            let mut failures = Vec::new();
            for (index, target) in targets.iter().enumerate() {
                if Instant::now() >= deadline {
                    return;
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
            let _ = tx.send(failures);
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
