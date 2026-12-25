//! The seats as an operator finds them, with or without a host (BT-006
//! FR-30). Looking changes nothing and takes no lock. Nothing is concluded
//! from silence: a seat is ended only by its holder, and only what a holder
//! says, or what the system says of a process, counts as known.
use super::{super::host::{said, NOT_SEEN}, super::shutdown, query::More, *};

/// All the holders together. One that is slow must not hide the others.
const LOOK: Duration = Duration::from_secs(5);
/// For a shell to be gone from the system after its end was read.
const GONE: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq)]
pub enum State {
    /// The holder answers.
    Held { raw: u64, more: More },
    /// Its process is there, and this is all there is to say.
    Silent(String),
    /// Its process is gone. What it had started was not looked for.
    Lost,
    /// It belongs to another login. Neither seen nor touched from here.
    Elsewhere,
    /// Ended and given up; only its files are left to remove.
    Released,
    /// The record itself cannot be used.
    Unknown(String),
    /// Not a seat, and nothing that a host puts there.
    Foreign,
}

#[derive(Debug, PartialEq)]
pub struct Found {
    /// As the entry is called, whatever that is.
    pub name: String,
    pub birth: Option<String>,
    pub version: Option<String>,
    pub started: Option<SystemTime>,
    pub holder: Option<ProcessId>,
    /// The host that the seat was last given to, while it runs.
    pub host: Option<ProcessId>,
    pub state: State,
}

/// `None`: no seat was ever kept here, or all are accounted for.
pub fn look(area: &Path) -> io::Result<Option<Vec<Found>>> {
    find(area, None)
}

/// Only this one, so that another seat's silence costs nothing.
pub fn look_at(area: &Path, seat: &str) -> io::Result<Option<Found>> {
    Ok(find(area, Some(seat))?.and_then(|mut found| found.pop()))
}

fn find(area: &Path, only: Option<&str>) -> io::Result<Option<Vec<Found>>> {
    let state = area.join(super::super::STATE);
    let mut names = Vec::new();
    match state.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        Ok(kind) => {
            require(kind.is_dir(), "the folder of the seats is not a folder")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                // The superuser could read it. It is still not theirs.
                // SAFETY: no arguments, and it cannot fail.
                let me = unsafe { libc::geteuid() };
                if kind.uid() != me {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
            }
            for entry in fs::read_dir(&state)? {
                let name = entry?.file_name();
                // Beside the seats: the recovery records, and the requests
                // to end all of them.
                let visitor = placement::visitor(&name.to_string_lossy());
                if name != super::super::RECORDS && name != shutdown::DIR && !visitor {
                    names.push(name);
                }
            }
        }
    }
    let kept = state.try_exists()?;
    let mut released = placement::receipts(area)?;
    if !kept && released.is_empty() {
        return Ok(None);
    }
    if let Some(only) = only {
        names.retain(|name| name == only);
        released.retain(|seat| seat == only);
    }
    names.sort();
    released.sort();
    let (tx, rx) = mpsc::channel();
    let deadline = Instant::now() + LOOK;
    let mut found = Vec::new();
    for (at, name) in names.iter().enumerate() {
        let name = name.to_string_lossy().into_owned();
        let mut one = Found::new(name.clone(), State::Silent("no answer in time".into()));
        let records = one.read(area);
        found.push(one);
        let (dir, intent, holder) = match records {
            Ok(records) => records,
            Err(e) => {
                found[at].state = if e.kind() == io::ErrorKind::PermissionDenied {
                    State::Elsewhere
                } else if seat_dir(area, &found[at].name).is_err() {
                    State::Foreign
                } else {
                    State::Unknown(e.to_string())
                };
                continue;
            }
        };
        let tx = tx.clone();
        thread::Builder::new()
            .name("holder-look".into())
            .spawn(move || {
                let _ = tx.send((at, question(&dir, &intent, holder, deadline)));
            })?;
    }
    drop(tx);
    while let Ok((at, state)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        found[at].state = state;
    }
    for seat in released {
        // Its release began after its end was confirmed. What is left of
        // its record says nothing else.
        match found.iter_mut().find(|one| one.name == seat) {
            Some(one) if matches!(one.state, State::Lost | State::Unknown(_)) => {
                one.state = State::Released;
            }
            Some(_) => {}
            None => found.push(Found::new(seat, State::Released)),
        }
    }
    Ok(Some(found))
}

fn question(dir: &Path, intent: &Intent, holder: ProcessId, deadline: Instant) -> State {
    if !holder.is_running() {
        // A process of somebody else may not be asked about at all: then
        // the channel says which of the two it is.
        let link = intent
            .endpoint()
            .and_then(|endpoint| transport::connect(endpoint, holder.pid));
        return match link {
            Ok(_) => State::Silent("its process cannot be identified".into()),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => State::Elsewhere,
            Err(_) => gone(dir, intent),
        };
    }
    match query::ask(&intent.area, dir, intent, holder, deadline) {
        Ok((raw, more)) => State::Held { raw, more },
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => State::Elsewhere,
        Err(_) if !holder.is_running() => gone(dir, intent),
        Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => State::Silent("no answer in time".into()),
        Err(e) => State::Silent(e.to_string()),
    }
}

/// Of a holder that is not there any more: one that ended for a quit has said
/// so (BT-005 FR-21).
fn gone(dir: &Path, intent: &Intent) -> State {
    let said = load::<Status>(&dir.join(FINISHED));
    match said.is_ok_and(|said| said.exited && said.birth == intent.birth) {
        true => State::Released,
        false => State::Lost,
    }
}

impl Found {
    fn new(name: String, state: State) -> Self {
        Self {
            name,
            birth: None,
            version: None,
            started: None,
            holder: None,
            host: None,
            state,
        }
    }

    /// What the files say, as far as they can be read.
    fn read(&mut self, area: &Path) -> io::Result<(PathBuf, Intent, ProcessId)> {
        let dir = seat_dir(area, &self.name).map_err(|_| io::Error::other("not a seat"))?;
        require(dir.symlink_metadata()?.is_dir(), "not a seat")?;
        let path = dir.join("intent");
        let note: serde_json::Value = load(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("its start was not recorded: {e}")))?;
        let text = |key: &str| note[key].as_str().map(str::to_owned);
        self.birth = text("birth");
        self.version = text("version");
        self.started = path.metadata().and_then(|m| m.modified()).ok();
        require(
            note["protocol"] == PROTOCOL,
            "kept by a version that this one cannot ask",
        )?;
        let intent: Intent = serde_json::from_value(note)?;
        intent.check(&dir)?;
        let holder = identity(&dir)?;
        self.holder = Some(holder);
        self.host = load::<Option<Generation>>(&dir.join("generation"))
            .ok()
            .flatten()
            .map(|g| g.host)
            .filter(ProcessId::is_running);
        Ok((dir, intent, holder))
    }
}

/// What is known after a seat was told to end.
#[derive(Debug)]
pub struct Ended {
    pub shell: ProcessId,
    /// The system does not know the shell any more. The holder says that
    /// it has ended either way.
    pub gone: bool,
}

/// End all of them, and their holders, on the operator's word (BT-005
/// FR-21). The request is on disk before anything ends, so a holder that
/// this process does not reach any more can still act on it, and the next
/// host knows that these tabs are to be opened again. There is nothing to
/// save here: what no host had taken is given up.
///
/// The caller owns the area.
pub fn quit(writer: &Writer, found: &[Found], persist: bool, tell: &mut dyn FnMut(String)) -> io::Result<Quit> {
    let host = Controller::new(writer)?;
    let area = host.area;
    let mut targets = Vec::new();
    let mut unreachable = Vec::new();
    for one in found {
        match target(one) {
            // Nobody is there to act on a request. If nothing of it runs any
            // more that can be seen from here, as the next host would.
            Some(target) if one.state == State::Lost => {
                // (On record first, for an earlier quit that was about it.)
                let gone = look_after(&host, &target).and_then(|()| host.over(&target, true));
                match gone {
                    Ok(_) => forget(area, target.birth),
                    Err(_) => unreachable.push(target.seat),
                }
            }
            Some(target) => targets.push(target),
            None => unreachable.push(one.name.clone()),
        }
    }
    // Where it cannot be recorded they are ended all the same (FR-21).
    let accepted = shutdown::accept(area, host.epoch, targets.clone());
    let asked = accepted.as_deref().unwrap_or_default();
    for request in asked {
        // On an error the holders go on when this process has ended.
        let _ = shutdown::saved(area, request, shutdown::Save::NotKept, &Default::default());
    }
    let open = Mutex::new(Vec::new());
    // One that hangs must not keep the others.
    thread::scope(|scope| {
        for target in &targets {
            let (host, open) = (&host, &open);
            scope.spawn(move || {
                let birth = target.birth.to_string();
                if host.stop(&target.seat, &birth).is_err() {
                    open.lock().unwrap().push(target.clone());
                    return;
                }
                let _ = shutdown::gone(area, target.birth, "ended by the operator's quit");
                forget(area, target.birth);
            });
        }
    });
    let mut open = open.into_inner().unwrap();
    if !open.is_empty() && !asked.is_empty() {
        // A holder can still say it for itself.
        let _ = shutdown::wait(area, asked, shutdown::RECLAIM_WAIT);
    }
    let settled = settle(&host, persist, tell);
    open.retain(|target| !cleared(area, target).unwrap_or(false));
    let mut open: Vec<_> = open.into_iter().map(|target| target.seat).collect();
    open.append(&mut unreachable);
    open.sort();
    Ok(Quit {
        open,
        recorded: accepted.map(drop),
        held: !settled,
    })
}

/// Whether a quit is not settled yet. Whatever is left of one counts, also
/// without its request: no host restores anything beside it.
pub fn unsettled(area: &Path) -> bool {
    let quit = area.join(super::super::STATE).join(shutdown::DIR);
    !matches!(quit.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

/// The starts that a quit which is not settled is about.
pub fn asked(area: &Path) -> Vec<String> {
    let requests = shutdown::requests(area).unwrap_or_default().readable;
    let targets = requests.into_iter().flat_map(|request| request.targets);
    targets.map(|target| target.birth.to_string()).collect()
}

/// The recovery record of a start of which nothing is left, and the states of
/// its terminal (they hold what its screen showed).
fn forget(area: &Path, birth: Uuid) {
    let records = area.join(super::super::STATE).join(super::super::RECORDS);
    let _ = fs::remove_file(records.join(format!("{birth}.json")));
    super::super::terminal::file::forget(&records, birth.into_bytes(), None);
    let _ = fs::remove_dir(records);
}

/// Clear the requests of which every seat is confirmed, also those that an
/// earlier writer did not get to clear. `false`: one is left, or it cannot
/// be told. `tell`: what the person is to know of one, before it is cleared:
/// the next host does not hear of it any more (BT-005 FR-21).
fn settle(host: &Controller, persist: bool, tell: &mut dyn FnMut(String)) -> bool {
    let area = host.area;
    let requests = shutdown::requests(area).unwrap_or_default().readable;
    // What a server's quit has saved is not lost for a later one.
    let saved: Vec<_> = requests
        .iter()
        .map(|request| shutdown::standing(area, request))
        .filter(|standing| standing.saved == shutdown::Word::Is(shutdown::Save::Done))
        .flat_map(|standing| standing.covered)
        .collect();
    let mut told = Vec::new();
    for request in requests {
        for target in shutdown::standing(area, &request).open() {
            // Its holder ended it and could not say so there, or whoever
            // cleared its place away was cut off.
            let _ = look_after(host, &target);
        }
        // The places go first: without the request a tab whose place is there
        // would count as one that ended.
        let mut standing = shutdown::standing(area, &request);
        let open = standing.open();
        let mut left = !open.is_empty();
        for target in request.targets.iter().filter(|target| !open.contains(target)) {
            match host.over(target, true) {
                Ok(_) => forget(area, target.birth),
                Err(_) => left = true,
            }
        }
        if left {
            continue;
        }
        for (target, seat) in &mut standing.seats {
            if let shutdown::Seat::Reclaimed(reclaim) = seat {
                if saved.contains(&target.birth.to_string()) {
                    reclaim.unsaved_bytes = 0;
                }
            }
        }
        for note in said(&standing, persist) {
            if !told.contains(&note) {
                tell(note.clone());
                told.push(note);
            }
        }
        let _ = shutdown::clear(area, &request);
    }
    let _ = forget_all(area);
    placement::forget_visitors(&area.join(super::super::STATE).join(shutdown::DIR));
    let _ = shutdown::sweep(area);
    !unsettled(area)
}

/// See for ourselves that a seat is over whose holder does not run, and put
/// it on record before what is left of it goes: nobody could see it later.
/// (No quit has to be about it.)
fn look_after(host: &Controller, target: &shutdown::Target) -> io::Result<()> {
    if target.holder.is_running() {
        return Err(io::Error::other("its holder runs"));
    }
    let evidence = match host.is_over(target)? {
        held::Over::Said => NOT_SEEN,
        held::Over::Seen => shutdown::LOST,
    };
    let _ = shutdown::gone(host.area, target.birth, evidence);
    Ok(())
}

/// Nothing is left of the seat: no folder, no release that has begun, and
/// not its holder.
fn cleared(area: &Path, target: &shutdown::Target) -> io::Result<bool> {
    let place = seat_dir(area, &target.seat)?.symlink_metadata();
    let none = matches!(place, Err(e) if e.kind() == io::ErrorKind::NotFound);
    Ok(none && !placement::receipts(area)?.contains(&target.seat) && !target.holder.is_running())
}

/// A server that ended while it cleared a seat away can have left the
/// recovery record or a terminal state. Where no seat is left at all they are
/// about nothing.
fn forget_all(area: &Path) -> io::Result<()> {
    let state = area.join(super::super::STATE);
    let records = state.join(super::super::RECORDS);
    for entry in fs::read_dir(&state)? {
        let name = entry?.file_name();
        let visitor = placement::visitor(&name.to_string_lossy());
        if name != super::super::RECORDS && name != shutdown::DIR && !visitor {
            return Ok(());
        }
    }
    for entry in fs::read_dir(&records)? {
        let entry = entry?;
        let name = entry.file_name();
        // (Both kinds begin with the start they belong to.)
        let birth = name.to_str().and_then(|name| name.split_once('.'));
        if birth.is_some_and(|(birth, _)| Uuid::parse_str(birth).is_ok()) && entry.file_type()?.is_file() {
            fs::remove_file(entry.path())?;
        }
    }
    fs::remove_dir(records)
}

/// The same where there is no seat any more. The caller owns the area.
pub fn settle_requests(writer: &Writer, persist: bool, tell: &mut dyn FnMut(String)) -> io::Result<bool> {
    Ok(settle(&Controller::new(writer)?, persist, tell))
}

fn target(one: &Found) -> Option<shutdown::Target> {
    Some(shutdown::Target {
        seat: one.name.clone(),
        birth: Uuid::parse_str(one.birth.as_deref()?).ok()?,
        holder: one.holder?,
    })
}

/// Whether there is a holder on record that can be told to end. A seat of
/// which that cannot be read is still there, whatever has become of it.
pub fn reachable(one: &Found) -> bool {
    target(one).is_some()
}

#[derive(Debug)]
pub struct Quit {
    /// The seats whose end is not confirmed.
    pub open: Vec<String>,
    /// Whether the request was on disk. If not, nobody goes on with it.
    pub recorded: io::Result<()>,
    /// A request is left: the next host restores nothing before its seats
    /// are accounted for.
    pub held: bool,
}

/// The lock of its tab as the host noted it beside the seat (BT-010 FR-18).
/// `None`: none was.
pub fn kept_lock(area: &Path, seat: &str) -> io::Result<Option<Option<crate::session_lock::Lock>>> {
    match load(&seat_dir(area, seat)?.join(left::LOCK)) {
        Ok(lock) => Ok(Some(lock)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// End the program of exactly this birth. The holder stays: it has the last
/// output, and the end itself, for the next host (BT-003 FR-86, FR-90).
/// The caller owns the area, and has checked who may do this.
pub fn end(writer: &Writer, seat: &str, birth: &str) -> io::Result<Ended> {
    let host = Controller::new(writer)?;
    let dir = seat_dir(host.area, seat)?;
    let intent: Intent = load(&dir.join("intent"))?;
    require(intent.birth == birth, "seat was replaced")?;
    // Nobody else can start or replace a seat while this writer lives.
    let done = host.end(seat)?;
    require(done.exited && done.birth == birth, "unconfirmed end")?;
    let deadline = Instant::now() + GONE;
    while done.shell.is_running() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    Ok(Ended {
        shell: done.shell,
        gone: !done.shell.is_running(),
    })
}

