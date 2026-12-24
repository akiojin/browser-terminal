//! BT-002 FR-46. A trial has no Writer. Its caller supplies an inventory
//! and independent expected identities, never a directory to enumerate.
use super::*;
use crate::split::recovery_record::{Record, Seat as Expected, MAX_RECORD};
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
}

pub(super) fn reply(link: &mut transport::Link, request: &Request, raw: u64) -> io::Result<()> {
    send(
        link,
        &Answer {
            nonce: request.generation.nonce.clone(),
            holder: ProcessId::current(),
            birth: request.birth.clone(),
            protocol: PROTOCOL,
            version: build::version().into(),
            raw,
        },
    )
}

fn check_record(target: &Target) -> io::Result<u64> {
    // Interpret the existing v1 history record without opening history,
    // validating the actual tail, or acknowledging a single byte.
    let bytes = serde_json::to_vec(&target.record)?;
    require(
        bytes.len() as u64 <= MAX_RECORD,
        "oversized recovery record",
    )?;
    let r: Record =
        serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid recovery record"))?;
    require(r.version == 1, "unknown recovery version")?;
    require(
        r.seat == target.expected
            && r.seat.history_start.checked_add(r.out) == Some(r.history_end)
            && r.last_id < 1 << 52
            && r.tail_sha256.len() == 64
            && r.tail_sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "inconsistent recovery record",
    )?;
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
            seat: expected.id.clone(),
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
            && answer.raw >= raw
            && holder.is_running(),
        "incompatible holder reply",
    )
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
