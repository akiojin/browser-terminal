//! What `supervisor …` does ([`super::cli`]). While a host runs, it alone
//! may touch the seats, so it is asked. Without one, this process takes the
//! place of the writer for as long as the command needs (BT-001 FR-17).
use super::{
    cli::{Answer, EXIT_FAILED, EXIT_UNSURE},
    holder::absent::{self, Found, State},
    secret, Writer,
};
use crate::{
    audit,
    config::Config,
    coordinator::{now_rfc3339, SESSION_ID_ENV},
    install,
    session_lock::Lock,
    store,
    update::{local, lock as install_lock},
};
use std::{
    io::{self, Write},
    path::Path,
    thread,
    time::{Duration, Instant, SystemTime},
};

const NONE: &str = "no session is kept apart from the server here";
const OTHERS: &str = "Programs that left the terminal, or ignore that it is gone, are not looked for: they may go on running";
const HELD: &str = "A quit is not settled: no session is restored before all that it was about are accounted for";
const NOT_YOURS: &str = "the sessions kept here belong to another user or login. They are neither shown nor ended from here";

fn failed(why: impl Into<String>) -> Answer {
    (vec![why.into()], EXIT_FAILED)
}

fn cannot_look(e: &io::Error) -> Answer {
    match e.kind() {
        io::ErrorKind::PermissionDenied => failed(NOT_YOURS),
        _ => failed(format!("the kept sessions cannot be looked at: {e}")),
    }
}

/// A name for people. It came from a page or a program: no control characters.
fn plain(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(120).collect()
}

/// The same of a sentence, which may be longer.
fn plain_line(line: &str) -> String {
    line.chars().filter(|c| !c.is_control()).collect()
}

fn span(time: Duration) -> String {
    let minutes = time.as_secs() / 60;
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, 0) => "less than a minute".into(),
        (0, 0, m) => format!("{m} min"),
        (0, h, m) => format!("{h} h {m} min"),
        (d, h, _) => format!("{d} d {h} h"),
    }
}

pub(super) fn list(cfg: &Config, area: &Path) -> Answer {
    let found = match absent::look(area) {
        Ok(None) => return (vec![NONE.into()], 0),
        Ok(Some(found)) => found,
        Err(e) => return cannot_look(&e),
    };
    // Only for the names. A store that cannot be read has none to give.
    let reading = cfg.persist_sessions.then(|| store::read_store(&store::store_path(area)));
    let name = |id: &str| {
        let session = reading.as_ref()?.plan.sessions.iter().find(|s| s.id == id)?;
        Some(plain(session.user_name.as_ref().unwrap_or(&session.name)))
    };
    let (mut lines, mut code) = report(&found, name, SystemTime::now());
    if absent::unsettled(area) {
        lines.push(format!("NOT CONFIRMED: {HELD}. `supervisor quit` looks at it again"));
        code = EXIT_UNSURE;
    }
    (lines, code)
}

fn report(found: &[Found], name: impl Fn(&str) -> Option<String>, now: SystemTime) -> Answer {
    let (elsewhere, here): (Vec<_>, Vec<_>) = found.iter().partition(|f| f.state == State::Elsewhere);
    let mut lines = Vec::new();
    let mut sure = elsewhere.is_empty();
    match here.iter().filter(|f| f.state != State::Foreign).count() {
        0 if !elsewhere.is_empty() => {}
        0 => lines.push("no session is listed, but the folder that marks kept sessions is there".into()),
        n => lines.push(format!("sessions kept apart from the server: {n}")),
    }
    for one in here {
        let title = name(&one.name).map_or_else(String::new, |name| format!("  {name}"));
        lines.push(format!("{}{title}", plain(&one.name)));
        let mut say = |line: String| lines.push(format!("  {line}"));
        match &one.state {
            State::Held { raw, more } => {
                say(match more.exited {
                    Some(true) => "ended; its last output waits for the server".into(),
                    Some(false) => "running".into(),
                    None => "kept; its holder does not say whether the program still runs".into(),
                });
                say(match (one.host, more.away_ms) {
                    (Some(host), _) => format!("the server has it (PID {})", host.pid),
                    (None, Some(ms)) => format!("without a server for {}", span(Duration::from_millis(ms))),
                    (None, None) => "without a server; since when is not recorded".into(),
                });
                say(match more.lost {
                    Some(0) => format!("output: {raw} bytes, none lost"),
                    Some(lost) => format!("output: {raw} bytes, {lost} of them LOST"),
                    None => format!("output: {raw} bytes; whether some was lost is not said"),
                });
            }
            State::Silent(why) => {
                sure = false;
                say(format!("NOT CONFIRMED: its holder runs and did not answer ({why})"));
            }
            State::Lost => {
                sure = false;
                say("NOT CONFIRMED: its holder is gone. Programs that it had started may still run".into());
            }
            State::Released => say("ended; the server still has to remove its record".into()),
            State::Unknown(why) => {
                sure = false;
                say(format!("NOT CONFIRMED: {why}"));
            }
            State::Foreign => say("not a session, and not made by this product. While it is there, no session is restored".into()),
            State::Elsewhere => unreachable!("not shown"),
        }
        if let Some(started) = one.started {
            let age = now.duration_since(started).unwrap_or_default();
            let at = chrono::DateTime::<chrono::Local>::from(started).format("%Y-%m-%d %H:%M");
            say(format!("started {at}, {} ago", span(age)));
        }
        if let Some(birth) = &one.birth {
            say(format!("start number {}", plain(birth)));
        }
    }
    if !elsewhere.is_empty() {
        lines.push(format!("sessions of another login, neither shown nor ended from here: {}", elsewhere.len()));
    }
    (lines, if sure { 0 } else { EXIT_UNSURE })
}

/// The lock of a seat without a server: what the store says of it, and what
/// the server had noted beside its terminal. Where the two do not name the
/// same, or one cannot be read, it is locked, and nobody has a key for it
/// here (BT-010 FR-18).
#[derive(Debug)]
enum Known {
    Open,
    Locked(Lock),
    Unknown(&'static str),
}

/// `None`: it is not among the saved sessions.
fn stored_lock(cfg: &Config, area: &Path, seat: &str) -> Result<Option<Option<Lock>>, &'static str> {
    if !cfg.persist_sessions {
        return Ok(None);
    }
    let reading = store::read_store(&store::store_path(area));
    // The generation before it may be from before the lock.
    // The same for the file of an older version, where the index is gone or
    // that file is newer: such a version knows nothing of kept sessions.
    let older = reading.source == store::Source::Backup || reading.layout == store::Layout::One || reading.split_set_aside;
    if reading.failure.is_some() || older {
        return Err("the saved sessions cannot be read as they were last saved");
    }
    let open = reading.plan.sessions.into_iter().filter(|s| s.id == seat).map(|s| s.lock);
    let past = reading.plan.past.into_iter().filter(|s| s.id == seat).map(|s| s.lock);
    Ok(open.chain(past).next())
}

fn lock_of(cfg: &Config, area: &Path, seat: &str) -> Known {
    let stored = match stored_lock(cfg, area, seat) {
        Ok(stored) => stored,
        Err(why) => return Known::Unknown(why),
    };
    let Ok(kept) = absent::kept_lock(area, seat) else {
        return Known::Unknown("the lock that was noted beside its terminal cannot be read");
    };
    match (kept, stored) {
        (None, None) => Known::Unknown("it is not among the saved sessions"),
        (None | Some(None), Some(None)) | (Some(None), None) => Known::Open,
        (None, Some(Some(lock))) => Known::Locked(lock),
        (Some(Some(kept)), Some(Some(stored))) if kept.agrees(&stored) => Known::Locked(kept),
        _ => Known::Unknown("the saved session and the note beside its terminal do not name the same lock"),
    }
}

impl Known {
    /// As the server decides it: an open session takes no key.
    fn allows(&self, key: Option<&str>) -> Result<(), String> {
        match self {
            Known::Open if key.is_none() => Ok(()),
            Known::Locked(lock) if lock.accepts(key) => Ok(()),
            Known::Open => Err("the session was unlocked meanwhile; nothing was ended. Run the command again".into()),
            Known::Locked(_) => Err("the session is locked, and that is not its operation key; nothing was ended".into()),
            Known::Unknown(why) => Err(format!(
                "whether the session is locked cannot be told: {why}. Nothing was ended. Start the server and close it there, or use `supervisor quit` to end all"
            )),
        }
    }
}

fn ask_key(why: &str) -> Result<String, Answer> {
    secret::read(&format!("{why}\r\nOperation key (not shown): "))
        .map_err(|_| failed("the session is locked, and no operation key was given on a terminal; nothing was ended"))
}

/// The server that this config belongs to, if it answers.
fn host(cfg: &Config) -> Option<u64> {
    let reply = local::request(&local::address(&cfg.bind, cfg.port), "GET", "/version", &cfg.token, None, Duration::from_secs(3)).ok()?;
    reply.json().filter(|v| reply.status == 200 && v["name"] == "browser-terminal")?["pid"].as_u64()
}

fn one(area: &Path, seat: &str) -> Result<Found, Answer> {
    let one = absent::look_at(area, seat).map_err(|e| cannot_look(&e))?;
    let one = one.ok_or_else(|| failed(format!("no kept session has the id {seat}; `supervisor list` shows them")))?;
    let why = match &one.state {
        State::Held { more, .. } if more.exited == Some(true) => {
            return Err((vec![format!("{seat} has ended already; its last output waits for the server")], 0));
        }
        State::Held { .. } if one.birth.is_some() => return Ok(one),
        State::Elsewhere => return Err(failed(NOT_YOURS)),
        State::Released => return Err((vec![format!("{seat} has ended already; the server still has to remove its record")], 0)),
        State::Silent(why) => format!("its holder runs and did not answer ({why})"),
        State::Lost => "its holder is gone. Programs that it had started may still run".into(),
        State::Unknown(why) => why.clone(),
        State::Foreign => "it is not a session".into(),
        State::Held { .. } => "its start number is not recorded".into(),
    };
    Err(failed(format!("{seat} was NOT ended: {why}")))
}

/// This command must not be among what it ends: nobody would hear how it went.
fn inside(seat: &str) -> bool {
    std::env::var(SESSION_ID_ENV).is_ok_and(|own| own.eq_ignore_ascii_case(seat))
}

pub(super) fn stop(cfg: &Config, area: &Path, seat: &str) -> Answer {
    if inside(seat) {
        return failed("this command runs inside that session. Type `exit` there, or run the command elsewhere");
    }
    let result = one(area, seat).and_then(|found| match host(cfg) {
        // One of another folder can have a tab of the same id.
        Some(pid) if found.host.map(|host| u64::from(host.pid)) != Some(pid) => Err(failed(format!(
            "the server that answers (PID {pid}) does not have this session; nothing was ended. It may hold its restore, or belong to another data folder"
        ))),
        Some(_) => through_host(cfg, area, &found),
        None => alone(cfg, area, &found),
    });
    result.unwrap_or_else(|answer| answer)
}

fn same(area: &Path, before: &Found) -> Result<(), Answer> {
    let now = one(area, &before.name)?;
    if (&now.birth, now.holder) == (&before.birth, before.holder) {
        return Ok(());
    }
    Err(failed(format!("{} was started again meanwhile; nothing was ended", before.name)))
}

/// The running host closes the tab: with its checks, its record and its
/// audit line, as for a tab that is closed in a page.
fn through_host(cfg: &Config, area: &Path, found: &Found) -> Result<Answer, Answer> {
    let seat = &found.name;
    let close = |key: Option<&str>| {
        local::request_with(
            &local::address(&cfg.bind, cfg.port),
            "POST",
            &format!("/sessions/{seat}/close"),
            &cfg.token,
            key,
            None,
            Duration::from_secs(30),
        )
        .map_err(|e| failed(format!("the server stopped answering ({e}); whether {seat} has ended is not known")))
    };
    same(area, found)?;
    let mut reply = close(None)?;
    if reply.status == 409 && reply.json().is_some_and(|v| v["code"] == "locked") {
        let key = ask_key(&format!("{seat} is locked."))?;
        same(area, found)?;
        reply = close(Some(&key))?;
    }
    match reply.status {
        200 => {}
        404 => return Err(failed(format!("the server has no tab {seat}; it was NOT ended"))),
        409 => return Err(failed("the session is locked, and that is not its operation key; nothing was ended")),
        503 => return Err(failed("the server takes no sessions now: it starts, updates or holds its restore. Nothing was ended")),
        code => return Err(failed(format!("the server refused (HTTP {code}); nothing was ended"))),
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    let left = || found.holder.is_some_and(|holder| holder.is_running());
    while left() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    if left() {
        return Err(failed(format!("the server closed {seat}, but its holder still runs: its end is NOT confirmed")));
    }
    Ok((vec![format!("{seat} has ended; the server closed its tab")], 0))
}

/// Own the area. A trial of an update must not find it taken when it has
/// committed, and one that has begun must not be disturbed: the trial lock
/// is held from before the writer's until this process has that.
fn own(area: &Path) -> Result<Writer, Answer> {
    let trial = match install::current_install() {
        Some((dir, _)) => match install_lock::begin_trial(&dir) {
            Ok(Some(held)) => held,
            Ok(None) => return Err(failed("an update is being tried; nothing was ended. Try again when it is over")),
            Err(e) => return Err(failed(format!("cannot tell whether an update is being tried: {e}"))),
        },
        None => return Err(failed("this works only from an installed copy")),
    };
    let writer = Writer::default();
    writer.acquire(area).map_err(|why| {
        failed(format!("nothing was ended: {why} If its server is stopped, use Start server or Quit in the menu of its tray icon."))
    })?;
    drop(trial);
    Ok(writer)
}

/// One line at the end of the file, written at once: of the writer, or of
/// one that did not become it.
fn record(cfg: &Config, area: &Path, seat: &str, line: &str) {
    let path = audit::audit_log_path(area, cfg.audit_log.as_deref());
    let entry = audit::format_entry(&now_rfc3339(), seat, "cli", line);
    let written = std::fs::OpenOptions::new().create(true).append(true).open(path).and_then(|mut file| file.write_all(entry.as_bytes()));
    if let Err(e) = written {
        eprintln!("the audit log could not be written: {e}");
    }
}

fn alone(cfg: &Config, area: &Path, found: &Found) -> Result<Answer, Answer> {
    let (seat, birth) = (&found.name, found.birth.as_deref().unwrap_or_default());
    // Asked before the area is taken: a server must be able to start while
    // somebody looks for a key.
    let key = match lock_of(cfg, area, seat) {
        Known::Locked(lock) => Some(ask_key(&format!("{seat} is locked by {}.", plain(&lock.info.owner)))?),
        Known::Open => None,
        unknown => return Err(failed(unknown.allows(None).unwrap_err())),
    };
    let writer = own(area)?;
    // All of it once more, now that nobody can change it.
    same(area, found)?;
    // Its end would not be the server's to show: that quit is about it.
    if absent::asked(area).iter().any(|asked| asked == birth) {
        return Err(failed(format!("a quit that {seat} is part of is not settled; nothing was ended. Run `supervisor quit` again")));
    }
    if let Err(why) = lock_of(cfg, area, seat).allows(key.as_deref()) {
        record(cfg, area, seat, "lock denied supervisor stop");
        return Err(failed(why));
    }
    record(cfg, area, seat, &format!("supervisor stop without a server: asked for (start number {birth})"));
    match absent::end(&writer, seat, birth) {
        Ok(ended) if ended.gone => {
            record(cfg, area, seat, "supervisor stop: the program has ended");
            Ok((
                vec![
                    format!("{seat} has ended: its program (PID {}) is gone", ended.shell.pid),
                    "Its last output is kept for the server, which then moves the tab to Past sessions.".into(),
                    OTHERS.into(),
                ],
                0,
            ))
        }
        Ok(ended) => {
            record(cfg, area, seat, "supervisor stop: the program is still there");
            Err(failed(format!("{seat} was told to end, but its program (PID {}) is still there: its end is NOT confirmed", ended.shell.pid)))
        }
        Err(e) => {
            record(cfg, area, seat, "supervisor stop: not confirmed");
            Err(failed(format!("the end of {seat} is NOT confirmed: {e}. `supervisor list` shows what is known")))
        }
    }
}

/// Only without a server. One that runs is ended where that is not a
/// request that anybody with the token can make: this would end locked
/// sessions too (BT-010 FR-19).
pub(super) fn quit(cfg: &Config, area: &Path) -> Answer {
    quit_all(cfg, area).unwrap_or_else(|answer| answer)
}

fn quit_all(cfg: &Config, area: &Path) -> Result<Answer, Answer> {
    if let Some(pid) = host(cfg) {
        return Err(failed(format!(
            "the server runs (PID {pid}), and ends its sessions itself: use Quit in the menu of its tray icon, or Ctrl+C where it was started. Nothing was ended"
        )));
    }
    let look = || {
        let found = absent::look(area).map_err(|e| cannot_look(&e))?.unwrap_or_default();
        if found.iter().any(|f| f.state == State::Elsewhere) {
            return Err(failed(format!("{NOT_YOURS}. Nothing was ended")));
        }
        Ok(to_end(area, found))
    };
    let found = look()?;
    let within = found.iter().filter(|f| absent::reachable(f)).count();
    let (mut settled, mut notes) = (false, Vec::new());
    if within == 0 && absent::unsettled(area) {
        // An earlier quit was cut off when all had ended.
        (settled, notes) = settle(cfg, area, &own(area)?);
        if !settled && found.is_empty() {
            notes.push(HELD.into());
            return Ok((notes, EXIT_FAILED));
        }
    }
    if found.is_empty() {
        let (mut lines, code) = list(cfg, area);
        if settled {
            lines.push("an earlier quit is confirmed now: all that it was about have ended".into());
            lines.append(&mut notes);
        } else if lines[0] != NONE {
            lines.push("nothing had to be ended".into());
        }
        return Ok((lines, code));
    }
    if found.iter().any(|f| inside(&f.name)) {
        notes.push("this command runs inside one of those sessions. Run it elsewhere; nothing was ended".into());
        return Err((notes, EXIT_FAILED));
    }
    if within == 0 {
        let mut lines = list(cfg, area).0;
        lines.append(&mut notes);
        lines.push("nothing was ended: none of them can be told to end from here".into());
        return Err((lines, EXIT_FAILED));
    }
    for line in list(cfg, area).0 {
        println!("{line}");
    }
    println!();
    println!("{within} will be ended, the locked ones too. Output that no server has saved is lost.");
    if within < found.len() {
        println!("{} cannot be told to end from here, and will be left as they are.", found.len() - within);
    }
    println!("{OTHERS}.");
    println!("Their tabs stay open tabs, and get a new shell when the server starts. What had ended before is left to the server, with its last output.");
    if !confirmed() {
        return Err(failed("nothing was ended: this has to be confirmed on a terminal"));
    }
    let writer = own(area)?;
    let ids = |found: &[Found]| found.iter().map(|f| (f.name.clone(), f.birth.clone(), f.holder)).collect::<Vec<_>>();
    let now = look()?;
    if ids(&now) != ids(&found) {
        return Err(failed("the sessions are not those that were listed any more; nothing was ended. Run the command again"));
    }
    record(cfg, area, "server", &format!("supervisor quit without a server: asked for, {} sessions", now.len()));
    Ok(end_all(cfg, area, &writer, &now))
}

/// What a quit is about. One that has ended is not: its holder has the last
/// output and the end, which the next host shows once (BT-003 FR-86). But
/// one that an earlier quit is about would keep that from being settled.
fn to_end(area: &Path, found: Vec<Found>) -> Vec<Found> {
    let asked = absent::asked(area);
    let over = |f: &Found| match &f.state {
        State::Released | State::Foreign => true,
        State::Held { more, .. } => more.exited == Some(true) && !f.birth.as_ref().is_some_and(|birth| asked.contains(birth)),
        _ => false,
    };
    found.into_iter().filter(|f| !over(f)).collect()
}

/// What was lost by a quit. The next server does not hear of it any more, so
/// it is on record at once: whoever prints it may have no reader.
fn known<'a>(cfg: &'a Config, area: &'a Path, notes: &'a mut Vec<String>) -> impl FnMut(String) + 'a {
    move |note| {
        let note = format!("quit: {}", plain_line(&note));
        record(cfg, area, "server", &note);
        notes.push(note);
    }
}

fn settle(cfg: &Config, area: &Path, writer: &Writer) -> (bool, Vec<String>) {
    let mut notes = Vec::new();
    let settled = absent::settle_requests(writer, cfg.persist_sessions, &mut known(cfg, area, &mut notes)).unwrap_or(false);
    record(cfg, area, "server", if settled { "supervisor quit: an earlier one is settled" } else { "supervisor quit: an earlier one is not settled" });
    (settled, notes)
}

fn end_all(cfg: &Config, area: &Path, writer: &Writer, found: &[Found]) -> Answer {
    let mut notes = Vec::new();
    let quit = match absent::quit(writer, found, cfg.persist_sessions, &mut known(cfg, area, &mut notes)) {
        Ok(quit) => quit,
        Err(e) => return failed(format!("nothing was ended: {e}")),
    };
    let mut lines = Vec::new();
    if let Err(e) = &quit.recorded {
        lines.push(format!("The request could not be recorded ({e}); they were told to end directly."));
    }
    lines.push(format!("ended: {}", found.len() - quit.open.len()));
    lines.append(&mut notes);
    let again = format!("{HELD}. Run `supervisor quit` again");
    if quit.open.is_empty() {
        if quit.held {
            // An earlier one, which was about others too.
            record(cfg, area, "server", "supervisor quit: all have ended, but a quit is not settled");
            lines.push(again);
            return (lines, EXIT_FAILED);
        }
        record(cfg, area, "server", "supervisor quit: all have ended");
        return (lines, 0);
    }
    let left = quit.open.iter().map(|seat| plain(seat)).collect::<Vec<_>>().join(", ");
    record(cfg, area, "server", &format!("supervisor quit: not confirmed: {left}"));
    lines.push(format!("NOT confirmed to have ended: {left}; `supervisor list` shows what is known"));
    lines.push(if quit.held { again } else { "The server looks at each again when it starts".into() });
    (lines, EXIT_FAILED)
}

/// A quit that reached the server only after it had surrendered its seats
/// for a restart: its successor ends them, and does not serve (BT-005
/// FR-20). It was asked for there, so nothing is asked here.
pub(super) fn quit_after(cfg: &Config, area: &Path) -> Answer {
    let answer = quit_unasked(cfg, area);
    if answer.1 != 0 {
        // Nobody reads what this process prints.
        record(cfg, area, "server", &format!("quit during a restart: {}", answer.0.join(" ")));
    }
    answer
}

fn quit_unasked(cfg: &Config, area: &Path) -> Answer {
    let writer = Writer::default();
    let deadline = Instant::now() + Duration::from_secs(20);
    // The one before it is gone, its locks perhaps a moment later.
    while let Err(why) = writer.acquire(area) {
        if Instant::now() > deadline {
            return failed(format!("nothing was ended: {why}"));
        }
        thread::sleep(Duration::from_millis(50));
    }
    let found = match absent::look(area) {
        Ok(found) => found.unwrap_or_default(),
        Err(e) => return cannot_look(&e),
    };
    let found = to_end(area, found);
    if found.is_empty() {
        if absent::unsettled(area) && !settle(cfg, area, &writer).0 {
            return failed(HELD);
        }
        return (vec!["nothing had to be ended".into()], 0);
    }
    if found.iter().any(|f| f.state == State::Elsewhere) {
        return failed(format!("{NOT_YOURS}. Nothing was ended"));
    }
    record(cfg, area, "server", &format!("quit during a restart: asked for, {} sessions", found.len()));
    end_all(cfg, area, &writer, &found)
}

fn confirmed() -> bool {
    use std::io::IsTerminal;
    let mut line = String::new();
    io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && write!(io::stdout(), "Type QUIT to confirm: ").and_then(|_| io::stdout().flush()).is_ok()
        && io::stdin().read_line(&mut line).is_ok()
        && line.trim() == "QUIT"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::holder::query::More;
    use crate::update::process::ProcessId;

    fn found(name: &str, state: State) -> Found {
        Found { name: name.into(), birth: Some("b".into()), version: None, started: None, holder: None, host: None, state }
    }
    fn held(more: More) -> State {
        State::Held { raw: 70, more }
    }

    #[test]
    fn a_list_says_what_is_known_and_marks_what_is_not() {
        let away = More { exited: Some(false), lost: Some(12), away_ms: Some(65 * 60_000) };
        let seats = [found("a1000001", held(away)), found("b2000002", held(More::default()))];
        let (lines, code) = report(&seats, |id| (id == "a1000001").then(|| "build".into()), SystemTime::now());
        let all = lines.join("\n");
        assert_eq!(code, 0, "{all}");
        assert!(all.contains("a1000001  build\n  running\n  without a server for 1 h 5 min\n  output: 70 bytes, 12 of them LOST"), "{all}");
        assert!(all.contains("does not say whether the program still runs") && all.contains("since when is not recorded") && all.contains("whether some was lost is not said"), "{all}");

        let mut attached = found("a1000001", held(More { exited: Some(true), lost: Some(0), away_ms: None }));
        attached.host = Some(ProcessId { pid: 7, created: 1 });
        let all = report(&[attached], |_| None, SystemTime::now()).0.join("\n");
        assert!(all.contains("ended; its last output waits") && all.contains("the server has it (PID 7)") && all.contains("none lost"), "{all}");

        for state in [State::Silent("late".into()), State::Lost, State::Unknown("not a seat".into())] {
            let (lines, code) = report(&[found("x\u{1b}[2J", state)], |_| None, SystemTime::now());
            let all = lines.join("\n");
            assert!(code == EXIT_UNSURE && all.contains("NOT CONFIRMED") && !all.contains('\u{1b}'), "{all}");
        }
    }

    /// Issue #291, BT-006 AC-32: nothing of a seat of another login, not even its id.
    #[test]
    fn a_seat_of_another_login_is_counted_and_not_shown() {
        let seats = [found("a1000001", State::Elsewhere), found("b2000002", State::Elsewhere)];
        let (lines, code) = report(&seats, |_| Some("secret name".into()), SystemTime::now());
        let all = lines.join("\n");
        assert_eq!(code, EXIT_UNSURE);
        assert!(all.ends_with(": 2") && !all.contains("a1000001") && !all.contains("secret"), "{all}");
    }

    #[test]
    fn what_was_put_there_by_somebody_else_is_no_session_and_no_doubt() {
        let (lines, code) = report(&[found("notes", State::Foreign)], |_| None, SystemTime::now());
        assert!(code == 0 && lines.join("\n").contains("not a session"), "{lines:?}");
    }

    /// BT-010 FR-18: the store says it as it was last saved, or not at all.
    #[test]
    fn a_lock_is_not_taken_from_an_older_or_a_missing_store() {
        let area = std::env::temp_dir().join(format!("bt-lock-of-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&area).unwrap();
        let mut cfg = crate::config::parse_config("token = 't'").unwrap();
        let store = store::store_path(&area);
        let (index, backup) = (crate::split::index_path(&store), crate::split::index_backup_path(&store));
        let write = |path: &Path, lock: Option<&Lock>, past: bool| {
            let mut session = serde_json::json!({ "id": "a1000001", "name": "shell-1", "created_at": "2026-12-24T00:00:00Z",
                "closed_at": "2026-12-24T00:00:00Z", "alive": true, "history": { "file": "x.log", "from": 0, "start": 0, "end": 0, "bytes": 0 } });
            if let Some(lock) = lock {
                session["lock"] = serde_json::to_value(lock).unwrap();
            }
            let (open, past) = if past { (vec![], vec![session]) } else { (vec![session], vec![]) };
            let index = serde_json::json!({ "version": 3, "migrated_from": null, "tab_order": true, "groups": [], "sessions": open, "past_sessions": past });
            std::fs::write(path, index.to_string()).unwrap();
        };
        let known = |cfg: &Config| lock_of(cfg, &area, "a1000001");
        assert!(matches!(known(&cfg), Known::Unknown(_)), "no store");
        let (lock, _) = Lock::issue("me".into());
        write(&index, None, false);
        assert!(matches!(known(&cfg), Known::Open));
        write(&index, Some(&lock), true);
        assert!(matches!(known(&cfg), Known::Locked(_)), "closed, and not gone yet");
        // The save that brings the lock is cut off between its two renames.
        write(&backup, None, false);
        write(&index, Some(&lock), false);
        assert!(matches!(known(&cfg), Known::Locked(_)));
        std::fs::remove_file(&index).unwrap();
        assert!(matches!(known(&cfg), Known::Unknown(_)), "an older generation");
        std::fs::remove_file(&backup).unwrap();
        let old = |lock| store::Record {
            id: "a1000001".into(),
            name: "shell-1".into(),
            user_name: None,
            subtitle: None,
            lock,
            cwd: String::new(),
            created_at: "2026-12-24T00:00:00Z".into(),
            alive: true,
            scrollback: vec![],
        };
        store::save_store(&store, &[old(None)]).unwrap();
        assert!(matches!(known(&cfg), Known::Unknown(_)), "the file of an older version");
        std::fs::remove_file(&store).unwrap();
        std::fs::write(&index, "{").unwrap();
        assert!(matches!(known(&cfg), Known::Unknown(_)), "unreadable");
        write(&index, None, false);
        assert!(matches!(lock_of(&cfg, &area, "b2000002"), Known::Unknown(_)), "not saved, and no note");
        // BT-010 FR-18: the note beside the terminal has to name the same.
        let seat = area.join("pty-supervisor/a1000001");
        std::fs::create_dir_all(&seat).unwrap();
        let note = |lock: Option<&Lock>| std::fs::write(seat.join("lock"), serde_json::to_vec(&lock).unwrap()).unwrap();
        write(&index, Some(&lock), false);
        note(Some(&lock));
        assert!(matches!(known(&cfg), Known::Locked(_)));
        note(Some(&Lock::issue("me".into()).0));
        assert!(matches!(known(&cfg), Known::Unknown(_)), "another key");
        note(None);
        assert!(matches!(known(&cfg), Known::Unknown(_)), "unlocked, or not yet saved");
        write(&index, None, false);
        assert!(matches!(known(&cfg), Known::Open));
        note(Some(&lock));
        assert!(matches!(known(&cfg), Known::Unknown(_)), "locked since it was saved");
        // A tab that the server had not saved yet.
        let new = |lock: Option<&Lock>| {
            let seat = area.join("pty-supervisor/b2000002");
            std::fs::create_dir_all(&seat).unwrap();
            std::fs::write(seat.join("lock"), serde_json::to_vec(&lock).unwrap()).unwrap();
            lock_of(&cfg, &area, "b2000002")
        };
        assert!(matches!(new(None), Known::Open));
        assert!(matches!(new(Some(&lock)), Known::Unknown(_)), "nobody knows whom its key was given to");
        std::fs::write(seat.join("lock"), "{").unwrap();
        assert!(matches!(known(&cfg), Known::Unknown(_)), "unreadable note");
        std::fs::remove_dir_all(area.join("pty-supervisor")).unwrap();
        cfg.persist_sessions = false;
        assert!(matches!(known(&cfg), Known::Unknown(_)), "not saved");
        std::fs::remove_dir_all(&area).unwrap();
    }

    #[test]
    fn an_unknown_lock_is_a_lock_and_a_key_fits_only_its_own() {
        let (lock, key) = Lock::issue("me".into());
        let other = Lock::issue("me".into()).1;
        assert!(Known::Open.allows(None).is_ok());
        assert!(Known::Open.allows(Some(&key)).is_err());
        let locked = Known::Locked(lock);
        assert!(locked.allows(Some(&key)).is_ok());
        for wrong in [None, Some(other.as_str()), Some("")] {
            let said = locked.allows(wrong).unwrap_err();
            assert!(!said.contains(&other), "{said}");
        }
        assert!(Known::Unknown("x").allows(None).is_err() && Known::Unknown("x").allows(Some(&key)).is_err());
    }
}
