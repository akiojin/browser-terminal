//! The full shutdown of a data area, as it stands on disk (BT-005 FR-21,
//! BT-003 FR-90). Files and decisions only: no transport, no process is
//! ended here.
//!
//! `pty-supervisor/quit/` holds:
//!
//! | File | Written by | Says |
//! |---|---|---|
//! | `request` | the writer, first | which starts of which seats are to end. **Its appearance is the acceptance.** |
//! | `saved` | the writer | the final save has been dealt with, and how |
//! | `<birth>` | that seat's holder, last | the seat is reclaimed, or what could not be |
//! | `left` | the writer, before it exits | what it could not confirm in its time |
//!
//! The request goes first when all of it is confirmed: from then on
//! nothing is asked of anybody, and what a crash leaves behind is litter.
//! As long as `quit/` is there, so is `pty-supervisor/`, and a restore is
//! deferred (BT-001 FR-17).
use crate::update::{journal::write_atomically, process::ProcessId};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;

const DIR: &str = "quit";
const REQUEST: &str = "request";
const SAVED: &str = "saved";
const LEFT: &str = "left";
const VERSION: u32 = 1;
/// Larger than a request for thousands of seats.
const MAX_FILE: u64 = 1024 * 1024;

/// How long the writer waits, from the end of the final save's handling,
/// for every seat to be reclaimed (the owner's decision of 2026-12-24).
pub const RECLAIM_WAIT: Duration = Duration::from_secs(15);
/// How long a holder that has seen the request waits for the writer to
/// deal with the final save. The specification names no figure. Longer
/// than a slow save, because the writer's own end is noticed at once and
/// this is only for one that hangs.
pub const SAVE_GRACE: Duration = Duration::from_secs(60);

/// (The `uuid` crate's own serde support is a feature of the lab only.)
mod text {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(id: &uuid::Uuid, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(id)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<uuid::Uuid, D::Error> {
        uuid::Uuid::try_parse(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

/// One start of one seat. The same seat started again is not it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub seat: String,
    #[serde(with = "text")]
    pub birth: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    version: u32,
    /// Tells this shutdown from any other: every other file names it.
    #[serde(with = "text")]
    pub id: Uuid,
    /// The writer's generation in this area, and its process.
    #[serde(with = "text")]
    pub epoch: Uuid,
    pub writer: ProcessId,
    pub targets: BTreeSet<Target>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Save {
    /// On disk.
    Done,
    /// Tried, and not (all) on disk.
    Failed,
    /// Nothing to save: persistence is off, or saves are stopped (BT-003 FR-35).
    NotKept,
}

/// Why a holder went ahead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// The writer has dealt with the final save.
    Saved,
    WriterGone,
    GraceOver,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The shell and its descendants are gone and their handles closed.
    /// The holder itself is gone when its process is.
    Reclaimed,
    /// Said by the holder, for the user.
    Unconfirmed(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reclaim {
    pub target: Target,
    pub holder: ProcessId,
    pub reason: Reason,
    pub outcome: Outcome,
    /// Output that no writer had confirmed as saved, given up with the seat.
    pub unsaved_bytes: u64,
}

/// Every file but the request: void unless it is about the request that is there.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct About<T> {
    #[serde(with = "text")]
    request: Uuid,
    what: T,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Accepted {
    New(Request),
    /// Asked before, by this writer or one before it. That one stands.
    Already(Request),
    /// Nothing is held: there is nothing to ask of anybody.
    NothingHeld,
}

/// What a holder does about the request it sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Its start is not in the request.
    NotMine,
    Wait,
    Reclaim(Reason),
}

/// The state of one target, for the user and for the next start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seat {
    Reclaimed(Reclaim),
    /// The holder says it is done, and its process is still there.
    Ending(Reclaim),
    /// The holder could not confirm it.
    Failed(Reclaim),
    /// No word of it.
    Silent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Standing {
    pub request: Request,
    /// `None`: the writer never got that far.
    pub saved: Option<Save>,
    pub seats: Vec<(Target, Seat)>,
    /// What the writer could not confirm before it exited, if it said so.
    pub left: Option<BTreeSet<Target>>,
}

impl Standing {
    pub fn open(&self) -> BTreeSet<Target> {
        let open = |seat: &Seat| !matches!(seat, Seat::Reclaimed(_));
        self.seats.iter().filter(|(_, seat)| open(seat)).map(|(target, _)| target.clone()).collect()
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("unverified shutdown record: {what}"))
}

fn dir(area: &Path) -> PathBuf {
    area.join(super::STATE).join(DIR)
}

/// `None` only when the file is positively not there.
fn load<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    // (Looked at before it is opened: neither a link nor a pipe is followed.)
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(m) if !m.is_file() || m.len() > MAX_FILE => return Err(invalid("not a record")),
        Ok(_) => {}
    }
    let file = match File::open(path) {
        // (Cleared in between.)
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE).read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map(Some).map_err(|_| invalid("not readable"))
}

fn save(path: &Path, value: &impl Serialize) -> io::Result<()> {
    write_atomically(path, &serde_json::to_vec(value)?)
}

/// A file about `request`; one about another request is as good as none.
fn about<T: DeserializeOwned>(path: &Path, request: &Request) -> io::Result<Option<T>> {
    Ok(load::<About<T>>(path)?.filter(|a| a.request == request.id).map(|a| a.what))
}

fn tell<T: Serialize>(area: &Path, name: &str, request: &Request, what: T) -> io::Result<()> {
    // Never bring back a directory that was cleared, and never answer a
    // request that is not the one there.
    if read(area)?.as_ref() != Some(request) {
        return Err(invalid("the request is not there any more"));
    }
    save(&dir(area).join(name), &About { request: request.id, what })
}

/// The request that is there. `Err`: something is, and it cannot be
/// relied on. The caller must neither end a seat for it nor go on as if
/// nothing had been asked.
pub fn read(area: &Path) -> io::Result<Option<Request>> {
    match fs::symlink_metadata(dir(area)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(m) if !m.is_dir() => return Err(invalid("not a directory")),
        Ok(_) => {}
    }
    let Some(request) = load::<Request>(&dir(area).join(REQUEST))? else { return Ok(None) };
    if request.version != VERSION || request.targets.is_empty() {
        return Err(invalid("another version"));
    }
    Ok(Some(request))
}

/// FR-21 step 1. The caller owns the data writer and has stopped creating
/// and taking over seats: `targets` is everything that is held. The final
/// save is no condition. On `Err` nothing was accepted: the caller says so
/// and ends the seats directly.
pub fn accept(area: &Path, epoch: Uuid, targets: BTreeSet<Target>) -> io::Result<Accepted> {
    if let Some(request) = read(area)? {
        return Ok(Accepted::Already(request));
    }
    if targets.is_empty() {
        return Ok(Accepted::NothingHeld);
    }
    let state = area.join(super::STATE);
    if !fs::symlink_metadata(&state)?.is_dir() {
        return Err(invalid("not a directory"));
    }
    sweep(area)?;
    let quit = dir(area);
    fs::create_dir(&quit)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&quit, fs::Permissions::from_mode(0o700))?;
    }
    let request = Request { version: VERSION, id: Uuid::new_v4(), epoch, writer: ProcessId::current(), targets };
    if let Err(e) = save(&quit.join(REQUEST), &request) {
        // The rename may have happened and only its flush failed: then the
        // holders see a request, and it was accepted.
        return match read(area) {
            Ok(Some(there)) if there == request => Ok(Accepted::New(request)),
            _ => {
                let _ = sweep(area);
                Err(e)
            }
        };
    }
    Ok(Accepted::New(request))
}

/// FR-21 step 2: the writer has dealt with the final save. It is said also
/// when the save failed: the seats do not live on for it.
pub fn saved(area: &Path, request: &Request, how: Save) -> io::Result<()> {
    tell(area, SAVED, request, how)
}

/// What the holder of `me` does. `seen_for`: since it first saw this
/// request, on a clock that a sleep of the machine does not matter to.
pub fn decide(request: &Request, me: &Target, saved: Option<Save>, writer_alive: bool, seen_for: Duration) -> Decision {
    if !request.targets.contains(me) {
        Decision::NotMine
    } else if saved.is_some() {
        Decision::Reclaim(Reason::Saved)
    } else if !writer_alive {
        Decision::Reclaim(Reason::WriterGone)
    } else if seen_for >= SAVE_GRACE {
        Decision::Reclaim(Reason::GraceOver)
    } else {
        Decision::Wait
    }
}

/// One holder's watch for the request. Polled for as long as the holder
/// lives, with or without a writer.
pub struct Watch {
    area: PathBuf,
    me: Target,
    seen: Option<(Uuid, Instant)>,
}

impl Watch {
    pub fn new(area: &Path, me: Target) -> Self {
        Self { area: area.to_owned(), me, seen: None }
    }

    /// `Err`: cannot be told now. Ask again; nothing ends for it.
    pub fn poll(&mut self) -> io::Result<Option<(Request, Reason)>> {
        self.poll_at(Instant::now())
    }

    fn poll_at(&mut self, now: Instant) -> io::Result<Option<(Request, Reason)>> {
        let Some(request) = read(&self.area)? else {
            self.seen = None;
            return Ok(None);
        };
        let since = match self.seen {
            Some((id, since)) if id == request.id => since,
            _ => now,
        };
        self.seen = Some((request.id, since));
        // An outcome of the save that cannot be read does not keep the seat
        // alive: the end of the writer or of the grace does as well.
        let saved = about(&dir(&self.area).join(SAVED), &request).unwrap_or(None);
        let alive = request.writer.is_running();
        Ok(match decide(&request, &self.me, saved, alive, now.saturating_duration_since(since)) {
            Decision::Reclaim(reason) => Some((request, reason)),
            Decision::NotMine | Decision::Wait => None,
        })
    }
}

/// The holder's last word on its seat, before it exits.
pub fn reclaimed(area: &Path, request: &Request, reclaim: &Reclaim) -> io::Result<()> {
    if !request.targets.contains(&reclaim.target) {
        return Err(invalid("not asked for"));
    }
    tell(area, &reclaim.target.birth.to_string(), request, reclaim)
}

/// Everything there is to know about the request that is there.
pub fn standing(area: &Path) -> io::Result<Option<Standing>> {
    let Some(request) = read(area)? else { return Ok(None) };
    let quit = dir(area);
    let seats = request
        .targets
        .iter()
        .map(|target| {
            let said = about::<Reclaim>(&quit.join(target.birth.to_string()), &request)?;
            let seat = match said {
                None => Seat::Silent,
                Some(r) if &r.target != target => return Err(invalid("about another seat")),
                Some(r) if r.outcome != Outcome::Reclaimed => Seat::Failed(r),
                Some(r) if r.holder.is_running() => Seat::Ending(r),
                Some(r) => Seat::Reclaimed(r),
            };
            Ok((target.clone(), seat))
        })
        .collect::<io::Result<_>>()?;
    Ok(Some(Standing { saved: about(&quit.join(SAVED), &request)?, left: about(&quit.join(LEFT), &request)?, seats, request }))
}

/// FR-21 steps 3 and 4: wait for every seat, at most `limit`, and record
/// what could not be confirmed by then. The seats go on ending without the
/// writer. Empty: all of it is confirmed.
pub fn wait(area: &Path, request: &Request, limit: Duration) -> io::Result<BTreeSet<Target>> {
    let deadline = Instant::now() + limit;
    loop {
        let open = match standing(area)? {
            Some(standing) if standing.request == *request => standing.open(),
            _ => return Err(invalid("the request is not there any more")),
        };
        let now = Instant::now();
        if open.is_empty() || now >= deadline {
            tell(area, LEFT, request, &open)?;
            return Ok(open);
        }
        std::thread::sleep(Duration::from_millis(50).min(deadline - now));
    }
}

/// Take the request away, if every seat of it is confirmed. `false`: not
/// yet; it stays, and so does the hold on the restore. Only for the data
/// writer, after what [`standing`] says has been shown or logged.
pub fn clear(area: &Path) -> io::Result<bool> {
    let Some(standing) = standing(area)? else {
        sweep(area)?;
        return Ok(true);
    };
    if !standing.open().is_empty() {
        return Ok(false);
    }
    fs::remove_file(dir(area).join(REQUEST))?;
    sweep(area)?;
    Ok(true)
}

/// What is left of a shutdown without its request: one that never was
/// accepted, or one that is over. Never touches a directory in which there
/// is a request, or anything this module does not know.
fn sweep(area: &Path) -> io::Result<()> {
    let quit = dir(area);
    if !quit.try_exists()? {
        return Ok(());
    }
    if read(area)?.is_some() || !fs::symlink_metadata(&quit)?.is_dir() {
        return Err(invalid("a request is there"));
    }
    for entry in fs::read_dir(&quit)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| invalid("an unknown file"))?;
        // (`write_atomically` leaves `<name>.tmp.<pid>` when it is cut off.)
        let base = name.split(".tmp.").next().unwrap_or(name);
        let known = [REQUEST, SAVED, LEFT].contains(&base) || Uuid::try_parse(base).is_ok();
        if !known || !entry.file_type()?.is_file() {
            return Err(invalid("an unknown file"));
        }
        fs::remove_file(entry.path())?;
    }
    fs::remove_dir(&quit)
}

#[cfg(test)]
mod tests;
