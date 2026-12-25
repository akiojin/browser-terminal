//! The full shutdown of a data area, as it stands on disk (BT-005 FR-21,
//! BT-003 FR-90). Files and decisions only: no transport, no process is
//! ended here.
//!
//! Every request has a directory of its own, `pty-supervisor/quit/<id>/`:
//!
//! | File | Written by | Says |
//! |---|---|---|
//! | `request` | the writer, first | which starts of which seats are to end. **Its appearance is the acceptance.** It never changes |
//! | `saved` | the writer that asked | the final save has been dealt with, and how |
//! | `<birth>` | that seat's holder, last | the seat is reclaimed, or what could not be |
//! | `<birth>.gone` | any later writer | it saw for itself that all of the seat is gone |
//! | `left` | the writer that asked, before it exits | what it could not confirm in its time |
//!
//! A writer never touches the request of one before it. Where that is still
//! open, it asks for all that is held once more, itself, and has its own
//! results. What is said of a seat is said to every request that names it.
//!
//! A request goes when all of it is confirmed, and its `request` file goes
//! first: from then on nothing is asked of anybody, and what a crash
//! leaves behind is litter. As long as `quit/` is there, so is
//! `pty-supervisor/`, and a restore is deferred (BT-001 FR-17).
//!
//! **The format outlives a version.** A holder reads what a newer host
//! wrote: `request` (its targets too, but not a [`ProcessId`]) and `saved`
//! may gain fields that an old holder can do without, and nothing else about
//! them may change for as long as a holder that reads version 1 can be alive.
use crate::update::{journal::write_atomically, process::ProcessId};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(super) const DIR: &str = "quit";
const REQUEST: &str = "request";
const SAVED: &str = "saved";
const LEFT: &str = "left";
const GONE: &str = ".gone";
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
/// The most that one round of a wait counts for. Some systems' clocks go
/// on while the machine sleeps: nobody has had that time.
const ROUND: Duration = Duration::from_secs(2);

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

/// One start of one seat, and the process that holds it. The same seat
/// started again is not it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub seat: String,
    #[serde(with = "text")]
    pub birth: Uuid,
    pub holder: ProcessId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    version: u32,
    #[serde(with = "text")]
    pub id: Uuid,
    /// The shutdown it belongs to (see [`accept`]), and the writer's process.
    #[serde(with = "text")]
    pub epoch: Uuid,
    pub writer: ProcessId,
    pub targets: Vec<Target>,
}
impl Request {
    fn target(&self, birth: Uuid) -> Option<&Target> {
        self.targets.iter().find(|t| t.birth == birth)
    }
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

#[derive(Serialize, Deserialize)]
struct Saved {
    how: Save,
    /// The starts (`birth`) that it has: of any other the holder alone had
    /// what came last.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    of: BTreeSet<String>,
}

/// Why a holder went ahead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// The writer has dealt with the final save.
    Saved,
    WriterGone,
    GraceOver,
    /// It was told so directly.
    Asked,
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

/// A holder's last word on its seat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reclaim {
    pub reason: Reason,
    pub outcome: Outcome,
    /// Output that no writer had confirmed as saved, given up with the seat.
    pub unsaved_bytes: u64,
    /// What the user had started as somebody else, and that runs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub others: Option<String>,
}

/// A writer's word on a seat whose holder left none, or an open one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gone {
    pub by: ProcessId,
    /// How it saw that the shell and its descendants are gone, for the record.
    pub evidence: String,
}

/// What a file says. That it could not be read just now is not that it is
/// not there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Word<T> {
    None,
    Unreadable,
    Is(T),
}

/// The state of one target, for the user and for the next start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seat {
    Reclaimed(Reclaim),
    /// Confirmed by a writer, not by its holder.
    Gone(Gone),
    /// The holder says it is done, and its process is still there.
    Ending(Reclaim),
    /// The holder could not confirm it. It may yet.
    Failed(Reclaim),
    /// No word of it, and its holder is (still) there.
    Silent,
    /// No word of it, and its holder is gone. Its shell may not be.
    Lost,
    Unreadable,
}
impl Seat {
    pub fn confirmed(&self) -> bool {
        matches!(self, Seat::Reclaimed(_) | Seat::Gone(_))
    }
    /// Whether time alone can still change it.
    fn moving(&self) -> bool {
        !self.confirmed() && *self != Seat::Lost
    }
}

/// All that is known about one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Standing {
    pub request: Request,
    /// `None`: the writer never got that far.
    pub saved: Word<Save>,
    /// The starts that this save has.
    pub covered: BTreeSet<String>,
    pub seats: Vec<(Target, Seat)>,
    /// The starts (`birth`) the writer could not confirm before it exited,
    /// if it said so.
    pub left: Word<BTreeSet<String>>,
}
impl Standing {
    pub fn open(&self) -> Vec<Target> {
        self.seats.iter().filter(|(_, seat)| !seat.confirmed()).map(|(target, _)| target.clone()).collect()
    }
}

/// The requests of an area. A caller that restores or cleans up must heed
/// `unreadable`: something is asked there that nobody can tell.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Requests {
    pub readable: Vec<Request>,
    pub unreadable: Vec<Uuid>,
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("unverified shutdown record: {what}"))
}

fn quit(area: &Path) -> PathBuf {
    area.join(super::STATE).join(DIR)
}

fn dir(area: &Path, id: Uuid) -> PathBuf {
    quit(area).join(id.to_string())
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

fn word<T: DeserializeOwned>(path: &Path) -> Word<T> {
    match load(path) {
        Ok(None) => Word::None,
        Ok(Some(what)) => Word::Is(what),
        Err(_) => Word::Unreadable,
    }
}

fn save(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    patiently(|| write_atomically(path, &bytes))
}

/// Windows refuses to replace or remove a file for as long as somebody has
/// it open: the other side that is looking, a virus scanner.
fn patiently(mut act: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mut tries = if cfg!(windows) { 40 } else { 1 };
    loop {
        tries -= 1;
        match act() {
            Err(e) if tries > 0 && e.kind() != io::ErrorKind::NotFound => std::thread::sleep(Duration::from_millis(25)),
            other => return other,
        }
    }
}

/// What the one data writer does to the requests of its area, it does one
/// after the other: Ctrl+C and the tray's Quit can come together, and while
/// the next start is still clearing up.
fn turn() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Never brings back a request that was cleared.
fn tell(area: &Path, name: &str, request: &Request, what: &impl Serialize) -> io::Result<()> {
    if load(&dir(area, request.id).join(REQUEST))?.as_ref() != Some(request) {
        return Err(invalid("the request is not there any more"));
    }
    save(&dir(area, request.id).join(name), what)
}

fn directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
        Ok(m) if m.is_dir() => Ok(true),
        Ok(_) => Err(invalid("not a directory")),
    }
}

/// The directories of requests, with or without one in them. Anything else
/// in `quit/` is not this module's, and is left alone.
fn ids(area: &Path) -> io::Result<Vec<Uuid>> {
    let mut ids = Vec::new();
    // (Both looked at: a link in place of either leads somewhere else.)
    if directory(&area.join(super::STATE))? && directory(&quit(area))? {
        for entry in fs::read_dir(quit(area))? {
            let entry = entry?;
            let id = entry.file_name().to_str().and_then(|name| Uuid::try_parse(name).ok());
            // (By the name it was given, and no other spelling of it.)
            ids.extend(id.filter(|id| entry.file_name() == id.to_string().as_str()));
        }
    }
    ids.sort();
    Ok(ids)
}

/// Every request that is there.
pub fn requests(area: &Path) -> io::Result<Requests> {
    let mut found = Requests::default();
    for id in ids(area)? {
        let there = directory(&dir(area, id)).and_then(|_| load::<Request>(&dir(area, id).join(REQUEST)));
        match there {
            Ok(None) => {}
            Ok(Some(r)) if r.version == VERSION && r.id == id && !r.targets.is_empty() => found.readable.push(r),
            _ => found.unreadable.push(id),
        }
    }
    Ok(found)
}

/// FR-21 step 1. The caller owns the data writer and has stopped creating
/// and taking over seats: `targets` is everything that is held. The final
/// save is no condition. `epoch` tells one shutdown of this process from
/// the next: two ways to quit at once use the same. Returned: its requests
/// about them, normally one. Asking again for the same changes nothing; no
/// target, no request. On `Err` nothing new was accepted: the caller says so and ends
/// the seats directly.
pub fn accept(area: &Path, epoch: Uuid, targets: Vec<Target>) -> io::Result<Vec<Request>> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let writer = ProcessId::current();
    if writer.created == 0 || targets.iter().any(|t| t.holder.created == 0) {
        // It would read as a process that is gone.
        return Err(invalid("a process without a time of its start"));
    }
    if !directory(&area.join(super::STATE))? {
        return Err(invalid("no state of any holder"));
    }
    let _turn = turn();
    let found = requests(area)?.readable;
    let mut asked = found.clone();
    asked.retain(|r| r.writer == writer && r.epoch == epoch && r.targets.iter().any(|t| targets.contains(t)));
    let new: Vec<_> = targets.into_iter().filter(|t| !asked.iter().any(|r| r.targets.contains(t))).collect();
    if new.is_empty() {
        return Ok(asked);
    }
    let request = Request { version: VERSION, id: Uuid::new_v4(), epoch, writer, targets: new };
    let own = dir(area, request.id);
    if !directory(&quit(area))? {
        private(&quit(area))?;
    }
    private(&own)?;
    if let Err(e) = save(&own.join(REQUEST), &request) {
        let _ = fs::remove_dir(&own);
        return Err(e);
    }
    // A holder that has said its word to an older request may be gone before
    // it sees this one. (It looks for this one after its word: see `tell_all`.)
    for older in &found {
        carry(area, older, &request);
    }
    asked.push(request);
    Ok(asked)
}

/// What is final about a start in one request, for another that names it. Not what a holder could not confirm: it may be saying
/// more this very moment. What is not carried over can still be seen by a
/// writer.
fn carry(area: &Path, from: &Request, to: &Request) {
    for target in to.targets.iter().filter(|t| from.targets.contains(t)) {
        let (holders, writers) = (target.birth.to_string(), format!("{}{GONE}", target.birth));
        let (from, to) = (dir(area, from.id), dir(area, to.id));
        if let Word::Is(said @ Reclaim { outcome: Outcome::Reclaimed, .. }) = word(&from.join(&holders)) {
            let _ = save(&to.join(&holders), &said);
        }
        if let Word::Is(said) = word::<Gone>(&from.join(&writers)) {
            let _ = save(&to.join(&writers), &said);
        }
    }
}

/// Have every request that names a start know what is final about it: a
/// word can have reached one of them and not the other. Only for the data
/// writer.
pub fn share(area: &Path) -> io::Result<()> {
    let _turn = turn();
    let found = requests(area)?.readable;
    for (from, to) in found.iter().flat_map(|a| found.iter().map(move |b| (a, b))).filter(|(a, b)| a.id != b.id) {
        if !standing(area, to).open().is_empty() {
            carry(area, from, to);
        }
    }
    Ok(())
}

fn private(path: &Path) -> io::Result<()> {
    fs::create_dir(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        File::open(path.parent().ok_or_else(|| invalid("no directory"))?)?.sync_all()?;
    }
    Ok(())
}

/// FR-21 step 2: the writer that asked has dealt with the final save. It is
/// said also when the save failed: the seats do not live on for it. `of`: the
/// starts whose tabs it has. On
/// `Err` they go on when this process ends: there is nothing to wait for.
pub fn saved(area: &Path, request: &Request, how: Save, of: &BTreeSet<Uuid>) -> io::Result<()> {
    own(request)?;
    let _turn = turn();
    tell(area, SAVED, request, &Saved { how, of: of.iter().map(Uuid::to_string).collect() })
}

/// (What an earlier writer said, or did not get to say, stays so.)
fn own(request: &Request) -> io::Result<()> {
    if request.writer == ProcessId::current() { Ok(()) } else { Err(invalid("another writer's request")) }
}

/// Adds up the time that was really there to be used.
#[derive(Default)]
struct Waited {
    total: Duration,
    last: Option<Instant>,
}
impl Waited {
    fn at(&mut self, now: Instant) -> Duration {
        if let Some(last) = self.last.replace(now) {
            self.total += now.saturating_duration_since(last).min(ROUND);
        }
        self.total
    }
}

/// One holder's watch for requests about its start. Polled for as long as
/// the holder lives, with or without a writer, about once a second.
pub struct Watch {
    area: PathBuf,
    birth: Uuid,
    seen: BTreeMap<Uuid, Waited>,
}

impl Watch {
    pub fn new(area: &Path, birth: Uuid) -> Self {
        Self { area: area.to_owned(), birth, seen: BTreeMap::new() }
    }

    /// `Some`: the seat is to be reclaimed now, for that reason. `Err`:
    /// cannot be told now. Ask again; nothing ends for it.
    pub fn poll(&mut self) -> io::Result<Option<Reason>> {
        self.poll_at(Instant::now())
    }

    fn poll_at(&mut self, now: Instant) -> io::Result<Option<Reason>> {
        let found = requests(&self.area)?;
        let mine: Vec<_> = found.readable.iter().filter(|r| r.target(self.birth).is_some()).collect();
        if mine.is_empty() && !found.unreadable.is_empty() {
            return Err(invalid("a request that cannot be read"));
        }
        for request in mine {
            let waited = self.seen.entry(request.id).or_default().at(now);
            // A word on the save that cannot be read does not keep the seat
            // alive: the end of the writer or of the grace does as well.
            if let Word::Is(_) = word::<Saved>(&dir(&self.area, request.id).join(SAVED)) {
                return Ok(Some(Reason::Saved));
            } else if !request.writer.is_running() {
                return Ok(Some(Reason::WriterGone));
            } else if waited >= SAVE_GRACE {
                return Ok(Some(Reason::GraceOver));
            }
        }
        Ok(None)
    }
}

/// Whether a request names it. (Where that cannot be read: it may.)
pub fn asked(area: &Path, birth: Uuid) -> bool {
    let named = |found: Requests| !found.unreadable.is_empty() || found.readable.iter().any(|r| r.target(birth).is_some());
    requests(area).map_or(true, named)
}

/// The last word of the holder of `birth`, which this process is, before it
/// exits. `Err`: it is not (everywhere) on record. Worth trying again for a
/// while, but nothing to live on for: a writer can see for itself.
pub fn reclaimed(area: &Path, birth: Uuid, reclaim: &Reclaim) -> io::Result<()> {
    reclaimed_by(ProcessId::current(), area, birth, reclaim)
}

/// (By name only where a holder is made up.)
pub(super) fn reclaimed_by(me: ProcessId, area: &Path, birth: Uuid, reclaim: &Reclaim) -> io::Result<()> {
    tell_all(area, birth, &birth.to_string(), reclaim, |target| {
        if target.holder == me { Ok(()) } else { Err(invalid("another process holds it")) }
    })
}

/// The evidence where the holder had no time to say how much output it still
/// had.
pub const LOST: &str = "its holder was lost, and nothing of it runs any more";

/// The data writer has seen for itself that the shell and all descendants
/// of this start are gone (BT-003 FR-86), where the holder could not say so
/// any more: it was ended with the system, or its disk was full. That the
/// holder is gone is checked here.
pub fn gone(area: &Path, birth: Uuid, evidence: &str) -> io::Result<()> {
    if evidence.is_empty() {
        return Err(invalid("no evidence"));
    }
    let _turn = turn();
    let what = Gone { by: ProcessId::current(), evidence: evidence.to_owned() };
    tell_all(area, birth, &format!("{birth}{GONE}"), &what, |target| {
        if target.holder.is_running() { Err(invalid("its holder is running")) } else { Ok(()) }
    })
}

/// To every request that names this start, one that comes meanwhile too.
fn tell_all(area: &Path, birth: Uuid, name: &str, what: &impl Serialize, allowed: impl Fn(&Target) -> io::Result<()>) -> io::Result<()> {
    let mut told = BTreeSet::new();
    let mut failed = Ok(());
    loop {
        let found = requests(area)?;
        let before = told.len();
        for request in &found.readable {
            let Some(target) = request.target(birth) else { continue };
            if told.insert(request.id) {
                failed = failed.and(allowed(target).and_then(|_| tell(area, name, request, what)));
            }
        }
        if told.len() > before {
            continue;
        }
        return match failed {
            Ok(()) if told.is_empty() => Err(invalid("not asked for")),
            Ok(()) if !found.unreadable.is_empty() => Err(invalid("a request that cannot be read")),
            other => other,
        };
    }
}

/// Everything there is to know about a request. What cannot be read is said
/// to be so and hides nothing else.
pub fn standing(area: &Path, request: &Request) -> Standing {
    let at = dir(area, request.id);
    let seat = |target: &Target| {
        // (Asked first: what one that is gone has said is all it will say.)
        let running = target.holder.is_running();
        let birth = target.birth;
        match (word::<Gone>(&at.join(format!("{birth}{GONE}"))), word::<Reclaim>(&at.join(birth.to_string()))) {
            (_, Word::Is(r)) if r.outcome == Outcome::Reclaimed && !running => Seat::Reclaimed(r),
            (Word::Is(g), _) if !running => Seat::Gone(g),
            (_, Word::Is(r)) if r.outcome == Outcome::Reclaimed => Seat::Ending(r),
            (_, Word::Is(r)) => Seat::Failed(r),
            (Word::Unreadable, _) | (_, Word::Unreadable) => Seat::Unreadable,
            _ if running => Seat::Silent,
            _ => Seat::Lost,
        }
    };
    let (saved, covered) = match word::<Saved>(&at.join(SAVED)) {
        Word::Is(saved) => (Word::Is(saved.how), saved.of),
        Word::None => (Word::None, BTreeSet::new()),
        Word::Unreadable => (Word::Unreadable, BTreeSet::new()),
    };
    Standing {
        saved,
        covered,
        seats: request.targets.iter().map(|t| (t.clone(), seat(t))).collect(),
        left: word(&at.join(LEFT)),
        request: request.clone(),
    }
}

/// FR-21 steps 3 and 4: wait for every seat of these requests of this
/// process, at most `limit`, and record what could not be confirmed by
/// then. The seats go on ending without the writer. Returned: how each
/// stands, whatever happened to the record, and what became of that.
pub fn wait(area: &Path, requests: &[Request], limit: Duration) -> (Vec<Standing>, io::Result<()>) {
    let deadline = Instant::now() + limit;
    loop {
        let now: Vec<_> = requests.iter().map(|r| standing(area, r)).collect();
        if Instant::now() < deadline && now.iter().flat_map(|s| &s.seats).any(|(_, seat)| seat.moving()) {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        let _turn = turn();
        let mut recorded = Ok(());
        for s in &now {
            let open: BTreeSet<_> = s.open().iter().map(|t| t.birth.to_string()).collect();
            recorded = recorded.and(own(&s.request).and_then(|_| tell(area, LEFT, &s.request, &open)));
        }
        return (now, recorded);
    }
}

/// Take a request away, if every seat of it is confirmed; [`sweep`] is next.
/// `false`: not yet; it stays, and so does the hold on the restore. Only for
/// the data writer, after what [`standing`] says has been shown or logged.
pub fn clear(area: &Path, request: &Request) -> io::Result<bool> {
    let _turn = turn();
    let file = dir(area, request.id).join(REQUEST);
    match load::<Request>(&file)? {
        None => return Ok(true),
        Some(there) if there != *request => return Err(invalid("another request")),
        Some(_) if !standing(area, request).open().is_empty() => return Ok(false),
        Some(_) => {}
    }
    remove(&file, fs::remove_file)?;
    Ok(true)
}

/// What is left of shutdowns without their request: one that was never
/// accepted, or one that is over. Then `quit/` itself, and the state, if
/// nothing else is in them. Only for the data writer, and not while it
/// creates seats. Never touches a request, or what this module does not know.
pub fn sweep(area: &Path) -> io::Result<()> {
    let _turn = turn();
    for id in ids(area)? {
        let own = dir(area, id);
        // (Only where there positively is none.)
        let none = matches!(fs::symlink_metadata(own.join(REQUEST)), Err(e) if e.kind() == io::ErrorKind::NotFound);
        if !directory(&own)? || !none {
            continue;
        }
        for entry in fs::read_dir(&own)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().unwrap_or_default();
            // (`write_atomically` leaves `<name>.tmp.<pid>` when it is cut off.)
            let base = name.split(".tmp.").next().unwrap_or_default();
            let birth = base.strip_suffix(GONE).unwrap_or(base);
            let known = name != REQUEST && ([REQUEST, SAVED, LEFT].contains(&base) || Uuid::try_parse(birth).is_ok());
            if known && entry.file_type()?.is_file() {
                remove(&entry.path(), fs::remove_file)?;
            }
        }
        remove_if_empty(&own)?;
    }
    remove_if_empty(&quit(area))?;
    remove_if_empty(&area.join(super::STATE))
}

fn remove_if_empty(dir: &Path) -> io::Result<()> {
    if directory(dir)? && fs::read_dir(dir)?.next().is_none() {
        remove(dir, fs::remove_dir)?;
    }
    Ok(())
}

fn remove(path: &Path, how: fn(PathBuf) -> io::Result<()>) -> io::Result<()> {
    match patiently(|| how(path.to_owned())) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(io::Error::new(e.kind(), format!("removing {}: {e}", path.display()))),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests;
