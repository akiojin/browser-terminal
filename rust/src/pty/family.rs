//! Everything that a session's program has started, on Unix (BT-003 FR-90).
//!
//! The hangup of a terminal reaches its shell and what runs in front. What
//! ignores it, or has left the terminal's session (`setsid`, as the tools
//! that start other tools do), runs on. The system keeps no list of it, so
//! this finds it: by the session of the terminal, by who started whom, and
//! by the sessions of all that was found that way.
//!
//! What had cut itself off from all three before (a service that has gone to
//! the background by itself) cannot be told from any other program of the
//! user, and is left alone.
//!
//! So is the server that all the Codex of a user share. Whichever of them comes
//! first starts it, and is still there as its parent: it would end with the
//! tab of that one, and the work of all the other tabs with it.
use crate::update::process::created_at;
use std::collections::{HashMap, HashSet};
use std::io;

/// As a process is listed.
#[derive(Clone, Copy)]
struct Entry {
    pid: libc::pid_t,
    parent: libc::pid_t,
    session: libc::pid_t,
    /// Who may end it.
    user: libc::uid_t,
    /// A debugger has it, and is listed as its parent.
    traced: bool,
}

pub(crate) struct Family {
    shell: libc::pid_t,
    /// Every process found so far, and when it was created. (0: that may not
    /// be asked, as it belongs to another user. Such a number says nothing of
    /// a later look.)
    known: HashMap<libc::pid_t, u64>,
    sessions: HashSet<libc::pid_t>,
}

/// What of it still runs.
#[derive(Default)]
pub(crate) struct Left {
    /// Their process ids, and their sessions.
    pub ours: Vec<(libc::pid_t, libc::pid_t)>,
    /// Those of another user (`sudo`), which this one cannot end.
    pub others: Vec<libc::pid_t>,
}

impl Family {
    /// `shell` leads the session of its terminal. Call it while that is
    /// still a child of this process: its number is its own until then.
    pub fn of(shell: libc::pid_t) -> Family {
        Family {
            shell,
            known: HashMap::from([(shell, created_at(shell as u32).unwrap_or(0))]),
            sessions: HashSet::from([shell]),
        }
    }

    /// Look again. What was started since is found through what started it,
    /// also when that has ended, by its session.
    pub fn look(&mut self) -> io::Result<Left> {
        let mut all = processes()?;
        all.retain(|e| e.pid > 1 && e.pid != std::process::id() as libc::pid_t);
        let created: HashMap<_, _> = all
            .iter()
            .filter(|e| self.known.contains_key(&e.pid) || self.sessions.contains(&e.pid))
            .map(|e| (e.pid, created_at(e.pid as u32).unwrap_or(0)))
            .collect();
        // A number that another process has by now stands for nothing of ours.
        // (The number of a session is not given out while anything is in it.)
        self.known.retain(|pid, at| *at != 0 && created.get(pid).is_none_or(|now| now == at));
        self.sessions.retain(|id| created.get(id).is_none_or(|_| self.known.contains_key(id)));
        let shell = self.shell;
        let leads = |e: &&Entry| e.session == e.pid && e.pid != shell;
        // (One that was found before it had become the server is none of ours.)
        let servers: HashSet<_> = all.iter().filter(leads).map(|e| e.pid).filter(|pid| self.known.contains_key(pid) && serves_all(*pid)).collect();
        self.known.retain(|pid, _| !servers.contains(pid));
        self.sessions.retain(|id| !servers.contains(id));
        loop {
            let before = self.known.len();
            for e in &all {
                if self.known.contains_key(&e.pid) {
                    continue;
                }
                let at = || created_at(e.pid as u32).unwrap_or(0);
                // (One found before may have begun a session since, and ended.)
                if self.sessions.contains(&e.session) || self.known.contains_key(&e.session) {
                    self.known.insert(e.pid, at());
                } else if let Some(parent) = self.known.get(&e.parent) {
                    // Only what is certain to be a child of that very process.
                    // (What a debugger was attached to is none; what it has
                    // started ends with it.)
                    let at = at();
                    if *parent != 0 && !e.traced && (at == 0 || at >= *parent) && !(leads(&e) && serves_all(e.pid)) {
                        self.known.insert(e.pid, at);
                        if e.session == e.pid {
                            self.sessions.insert(e.session);
                        }
                    }
                }
            }
            if self.known.len() == before {
                break;
            }
        }
        // The next look may be long after this one. A number that neither a
        // process nor a session has any more can be anybody's by then.
        let taken: HashSet<_> = all.iter().flat_map(|e| [e.pid, e.session]).collect();
        self.known.retain(|pid, _| taken.contains(pid));
        self.sessions.retain(|id| taken.contains(id));
        // SAFETY: asks for a number only.
        let me = unsafe { libc::geteuid() };
        let mut left = Left::default();
        for e in all.iter().filter(|e| self.known.contains_key(&e.pid)) {
            match me == 0 || e.user == me {
                true => left.ours.push((e.pid, e.session)),
                false => left.others.push(e.pid),
            }
        }
        Ok(left)
    }

    /// Only what is still the process that was found.
    pub fn signal(&self, pid: libc::pid_t, signal: libc::c_int) {
        if self.known.get(&pid) == Some(&created_at(pid as u32).unwrap_or(0)) {
            // SAFETY: a process of this user, just seen.
            unsafe { libc::kill(pid, signal) };
        }
    }
}

/// Whether it is a server that the Codex of a user share, or what keeps that up
/// to date: `codex app-server … --listen unix://`, `codex app-server daemon
/// pid-update-loop` (codex-rs/app-server-daemon of 0.180.0). One that belongs to
/// a single program talks with it through its standard input.
fn serves_all(pid: libc::pid_t) -> bool {
    arguments(pid).is_some_and(|all| shared_server(&all))
}
fn shared_server(all: &[Vec<u8>]) -> bool {
    let [program, what, rest @ ..] = all else { return false };
    let name = program.rsplit(|b| *b == b'/').next().unwrap_or_default();
    let has = |two: [&str; 2]| rest.windows(2).any(|w| w[0] == two[0].as_bytes() && w[1] == two[1].as_bytes());
    name.starts_with(b"codex") && what == b"app-server" && (has(["--listen", "unix://"]) || has(["daemon", "pid-update-loop"]))
}

/// What a process of this user was started with, its name first.
#[cfg(not(target_os = "macos"))]
fn arguments(pid: libc::pid_t) -> Option<Vec<Vec<u8>>> {
    let all = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let all = all.strip_suffix(b"\0").unwrap_or(&all);
    Some(all.split(|b| *b == 0).map(<[u8]>::to_vec).collect())
}
#[cfg(target_os = "macos")]
fn arguments(pid: libc::pid_t) -> Option<Vec<Vec<u8>>> {
    // (As long as the arguments and the environment of a process can be.)
    let mut all = vec![0u8; 1024 * 1024];
    let mut size = all.len();
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: a name of three numbers, and a buffer of the size given.
    let done = unsafe { libc::sysctl(name.as_mut_ptr(), 3, all.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
    all.truncate(size);
    if done == 0 { arguments_in(&all) } else { None }
}
/// How many there are, the program's file, some zeros, and then each of them.
#[cfg(any(target_os = "macos", test))]
fn arguments_in(all: &[u8]) -> Option<Vec<Vec<u8>>> {
    let (count, rest) = all.split_first_chunk::<4>()?;
    let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
    let rest = &rest[rest.iter().position(|b| *b == 0)?..];
    let rest = &rest[rest.iter().position(|b| *b != 0)?..];
    let found: Vec<_> = rest.split(|b| *b == 0).take(count).map(<[u8]>::to_vec).collect();
    (found.len() == count).then_some(found)
}

/// Whether anything of the terminal session that this process began still
/// runs. The number is not given out again before that.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // (no holder there)
pub(crate) fn session_runs(leader: libc::pid_t) -> io::Result<bool> {
    if created_at(leader as u32).is_some() {
        return Ok(false);
    }
    Ok(processes()?.iter().any(|e| e.pid > 0 && e.session == leader))
}

/// (One that has ended and that nobody has asked about yet does nothing any
/// more, and is left out.)
#[cfg(target_os = "macos")]
fn processes() -> io::Result<Vec<Entry>> {
    // SAFETY: without a buffer the call only counts.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    // (Some may have been added since.)
    let mut pids = vec![0 as libc::pid_t; count as usize + 256];
    let size = std::mem::size_of_val(&pids[..]) as libc::c_int;
    // SAFETY: a buffer of the size given.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    pids.truncate(count as usize);
    Ok(pids.into_iter().filter_map(entry).collect())
}

/// Whether a debugger has the process, as the tests see it.
#[cfg(target_os = "macos")]
pub fn traced(pid: libc::pid_t) -> Option<bool> {
    entry(pid).map(|e| e.traced)
}

/// `sys/proc_info.h` (1 is a process of the system).
#[cfg(target_os = "macos")]
const PROC_FLAG_TRACED: u32 = 2;

#[cfg(target_os = "macos")]
fn entry(pid: libc::pid_t) -> Option<Entry> {
    // SAFETY: plain data, filled in by the call for its size; the other call
    // asks for a number only.
    unsafe {
        let mut info: libc::proc_bsdshortinfo = std::mem::zeroed();
        let size = std::mem::size_of_val(&info) as libc::c_int;
        let to = (&mut info as *mut libc::proc_bsdshortinfo).cast();
        // (The short form is given for the processes of others too.)
        let got = libc::proc_pidinfo(pid, libc::PROC_PIDT_SHORTBSDINFO, 0, to, size);
        (got == size && info.pbsi_status != libc::SZOMB).then(|| Entry {
            pid,
            parent: info.pbsi_ppid as libc::pid_t,
            session: libc::getsid(pid),
            user: info.pbsi_ruid,
            traced: info.pbsi_flags & PROC_FLAG_TRACED != 0,
        })
    }
}

#[cfg(not(target_os = "macos"))]
fn processes() -> io::Result<Vec<Entry>> {
    let all = std::fs::read_dir("/proc")?.flatten();
    Ok(all.filter_map(|e| entry(e.file_name().to_str()?.parse().ok()?)).collect())
}

#[cfg(not(target_os = "macos"))]
fn entry(pid: libc::pid_t) -> Option<Entry> {
    use std::os::unix::fs::MetadataExt;
    let path = format!("/proc/{pid}");
    let stat = std::fs::read_to_string(format!("{path}/stat")).ok()?;
    // (The name before it can hold anything.)
    let mut fields = stat[stat.rfind(')')? + 1..].split_ascii_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    let parent = fields.next()?.parse().ok()?;
    let session = fields.nth(1)?.parse().ok()?;
    Some(Entry { pid, parent, session, user: std::fs::metadata(path).ok()?.uid(), traced: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The second audit of #405, R2: a number is free once what had it has
    /// ended, and stands for nothing of ours from then on.
    #[test]
    fn what_has_ended_is_forgotten() {
        let start = || std::process::Command::new("sleep").arg("600").spawn().unwrap();
        let (mut stays, mut goes) = (start(), start());
        let mut family = Family::of(stays.id() as libc::pid_t);
        let pid = goes.id() as libc::pid_t;
        family.known.insert(pid, created_at(goes.id()).unwrap());
        family.sessions.insert(pid);
        assert_eq!(family.look().unwrap().ours.len(), 2);
        goes.kill().unwrap();
        goes.wait().unwrap();
        let left = family.look().unwrap().ours;
        let (known, sessions) = (family.known.len(), family.sessions.contains(&pid));
        stays.kill().unwrap();
        stays.wait().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!((known, sessions), (1, false));
    }

    #[test]
    fn the_server_that_all_share_is_told_by_how_it_was_started() {
        let told = |line: &str| shared_server(&line.split(' ').map(|w| w.as_bytes().to_vec()).collect::<Vec<_>>());
        for yes in [
            "/u/.codex/packages/app-server-daemon/current/bin/codex app-server --listen unix:// --managed-daemon",
            "/u/x/codex app-server --remote-control --listen unix://",
            "codex app-server daemon pid-update-loop",
        ] {
            assert!(told(yes), "{yes}");
        }
        for no in [
            "codex", "codex app-server", "codex app-server --listen stdio://", "codex exec app-server --listen unix://",
            "node app-server --listen unix://", "/codex/x app-server --listen unix://", "codex --listen unix://",
        ] {
            assert!(!told(no), "{no}");
        }
    }

    #[test]
    fn the_arguments_of_a_process_are_read() {
        let mut said = 3i32.to_ne_bytes().to_vec();
        said.extend(b"/x/codex\0\0\0\0codex\0app-server\0\0PATH=/bin\0");
        assert_eq!(arguments_in(&said).unwrap(), [&b"codex"[..], b"app-server", b""]);
        for short in [&said[..3], &said[..10], &said[..14], &said[..24]] {
            assert_eq!(arguments_in(short).filter(|all| all.len() == 3 && all[1] == b"app-server"), None);
        }
        let mut one = std::process::Command::new("sleep").arg("600").spawn().unwrap();
        // (It is this program until it has become the other.)
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut read = arguments(one.id() as libc::pid_t);
        while read.as_ref().is_none_or(|all| all[0] != b"sleep") && std::time::Instant::now() < until {
            read = arguments(one.id() as libc::pid_t);
        }
        one.kill().unwrap();
        one.wait().unwrap();
        assert_eq!(read.unwrap(), [b"sleep".to_vec(), b"600".to_vec()]);
    }

    /// The second audit of #405, R1: the flag is the one of the system's
    /// header. (That it is there for a traced process: `tests/traced.rs`.)
    #[cfg(target_os = "macos")]
    #[test]
    fn the_flag_of_a_traced_process_is_the_systems() {
        let sdk = std::process::Command::new("xcrun").arg("--show-sdk-path").output().unwrap();
        let sdk = String::from_utf8(sdk.stdout).unwrap();
        let header = std::fs::read_to_string(format!("{}/usr/include/sys/proc_info.h", sdk.trim())).unwrap();
        let value = header.lines().find_map(|line| {
            let mut words = line.strip_prefix("#define")?.split_whitespace();
            (words.next()? == "PROC_FLAG_TRACED").then(|| words.next())?
        });
        assert_eq!(value, Some(PROC_FLAG_TRACED.to_string().as_str()));
    }
}
