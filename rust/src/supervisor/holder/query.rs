//! BT-002 FR-46. A trial has no Writer. Its caller supplies an inventory
//! and independent expected identities, never a directory to enumerate.
use super::*;
use crate::split::recovery_record::{Record, Seat as Expected, MAX_RECORD};
use std::collections::HashSet;

#[derive(Deserialize)]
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

fn exchange(area: &Path, expected: &Expected, raw: u64) -> io::Result<()> {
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
    let mut link = transport::connect(intent.endpoint()?, holder.pid)?;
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
                        Ok(raw) if exchange(&area, &target.expected, raw).is_err() => {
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
