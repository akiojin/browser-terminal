//! The end of the login this process belongs to (BT-005 FR-22, #291).
//!
//! A holder outlives its host, so no one tells it that the user signed
//! out. It has to notice that by itself, and must not take a lock, sleep,
//! a disconnected remote desktop or the end of another login for it. Where
//! the end cannot be noticed this says so, and nothing may be retained
//! there. Holders call this only where their host says so.
//!
//! What a message or a list of logins means is decided by plain functions
//! in this file. The modules below only ask the system.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex};

#[cfg(target_os = "macos")]
#[path = "login/mac.rs"]
mod os;
#[cfg(windows)]
#[path = "login/windows.rs"]
mod os;
#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    use super::*;
    const WHY: &str = "the end of a login cannot be noticed on this system";
    pub struct Stop;
    impl Stop {
        pub fn stop(&self) {}
    }
    pub fn current() -> io::Result<Login> {
        Err(io::Error::new(io::ErrorKind::Unsupported, WHY))
    }
    pub fn start(_: &Login, _: Call) -> Result<Stop, String> {
        Err(WHY.into())
    }
    pub fn is_ending() -> bool {
        false
    }
    pub fn is_former(_: &Login) -> bool {
        false
    }
}
#[path = "login/ending.rs"]
pub mod ending;
#[cfg(test)]
#[path = "login/tests.rs"]
mod tests;

/// Unique until the machine restarts: compare the boot as well before
/// trusting a login that was read from a file (BT-003 FR-87).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Login {
    /// Windows: the session id. macOS: the audit session id.
    pub session: u32,
    /// Windows: the logon SID, which is new at every logon even where the
    /// session id is used again. macOS: the user id.
    pub owner: String,
}
impl Login {
    /// The login this process belongs to. It can exist where its end can
    /// not be noticed (SSH, a service): only [`watch`] tells.
    pub fn current() -> io::Result<Login> {
        os::current()
    }
}
impl fmt::Display for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "login session {} of {}", self.session, self.owner)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum How {
    /// The system announced that the user is signing out.
    SignOut,
    /// The system announced that it is shutting down or restarting.
    Shutdown,
    /// The system no longer has this login.
    Gone,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Ended(How),
    /// The watch itself broke. The login may well go on: never reap for
    /// this, but the end will not be noticed any more.
    Lost(String),
}

/// The system has begun to end this login, as far as can be asked. (On macOS
/// it cannot.) The end can still be called off.
pub fn is_ending() -> bool {
    os::is_ending()
}

/// macOS: `login`, which is the one of a holder, was there before the one of
/// this process, and is ending. A user has one login on the screens at a time,
/// but holders hear of the end of the old one only about 11 s after a logout,
/// and the user can be back by then. `false` where that cannot be said.
pub fn is_former(login: &Login) -> bool {
    os::is_former(login)
}

/// There is no watch: retention must not be enabled here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unwatchable(pub String);
impl fmt::Display for Unwatchable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the end of this login cannot be noticed: {}", self.0)
    }
}
impl std::error::Error for Unwatchable {}

type Callback = Box<dyn FnOnce(Event) + Send>;
/// Whoever takes the callback out first decides: one event, or none.
#[derive(Clone)]
struct Call(Arc<Mutex<Option<Callback>>>);
impl Call {
    fn take(&self) -> Option<Callback> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
    #[cfg(windows)]
    fn is_taken(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_none()
    }
    fn tell(&self, event: Event) {
        // (Not called under the lock: the callback may drop the watch.)
        if let Some(call) = self.take() {
            call(event);
        }
    }
}

/// Dropped, it begins no call any more. A call that has begun on the
/// watching thread goes on, and can still run when `drop` has returned.
pub struct Watch {
    call: Call,
    os: os::Stop,
}
impl Drop for Watch {
    fn drop(&mut self) {
        self.call.take();
        self.os.stop();
    }
}

/// Call `on_end` once, on a thread of its own, when `login` (the one this
/// process belongs to) ends. That can be before this returns. On Windows
/// the process may be ended by the system as soon as the callback returns,
/// and about 5 s after it began (as documented, not measured): reap inside
/// it, not after it. It must not panic: on Windows that aborts the process.
///
/// On Windows this also moves the whole process behind the ordinary
/// programs in the order of a sign-out: they are asked, and can still
/// cancel it, before this one is told of an end. And right after a logon
/// this can take 5 s, until the service it needs runs.
pub fn watch(
    login: &Login,
    on_end: impl FnOnce(Event) + Send + 'static,
) -> Result<Watch, Unwatchable> {
    let now = Login::current().map_err(|e| Unwatchable(e.to_string()))?;
    if now != *login {
        return Err(Unwatchable(format!(
            "this process belongs to {now}, not to {login}"
        )));
    }
    start(login, on_end)
}

fn start(login: &Login, on_end: impl FnOnce(Event) + Send + 'static) -> Result<Watch, Unwatchable> {
    let call = Call(Arc::new(Mutex::new(Some(Box::new(on_end)))));
    match os::start(login, call.clone()) {
        Ok(os) => Ok(Watch { call, os }),
        Err(why) => {
            call.take();
            Err(Unwatchable(why))
        }
    }
}

/// Windows: what a message to the hidden window means.
#[cfg(any(windows, test))]
mod messages {
    use super::How;

    pub const QUERY_END: u32 = 0x0011; // WM_QUERYENDSESSION
    pub const END: u32 = 0x0016; // WM_ENDSESSION
    pub const SESSION_CHANGE: u32 = 0x02b1; // WM_WTSSESSION_CHANGE
    pub const CLOSE_APP: u32 = 0x1; // ENDSESSION_CLOSEAPP
    pub const LOGOFF: u32 = 0x8000_0000; // ENDSESSION_LOGOFF
    pub const SESSION_LOGOFF: u32 = 0x6; // WTS_SESSION_LOGOFF
    pub const SESSION_TERMINATE: u32 = 0xb; // WTS_SESSION_TERMINATE

    #[derive(Debug, PartialEq, Eq)]
    pub enum Meaning {
        /// Not about the login: the system's own handling.
        Other,
        /// About a login, and not the end of this one.
        GoesOn,
        /// The login may be about to end. Agree; another program can
        /// still stop it.
        Agree,
        /// Only this program is asked to close.
        Refuse,
        Ended(How),
    }

    pub fn meaning(message: u32, wparam: usize, lparam: isize, session: u32) -> Meaning {
        // A bit mask in the low half; its top bit may be sign-extended.
        let flags = lparam as u32;
        // The Restart Manager closes programs whose files are to be
        // replaced, with the very same messages. The login goes on then,
        // unless the mask says that it does not.
        let only_us = flags & CLOSE_APP != 0 && flags & LOGOFF == 0;
        match message {
            QUERY_END if only_us => Meaning::Refuse,
            QUERY_END => Meaning::Agree,
            END if wparam == 0 || only_us => Meaning::GoesOn,
            END if flags & LOGOFF != 0 => Meaning::Ended(How::SignOut),
            END => Meaning::Ended(How::Shutdown),
            SESSION_CHANGE
                if flags == session
                    && [SESSION_LOGOFF, SESSION_TERMINATE].contains(&(wparam as u32)) =>
            {
                Meaning::Ended(How::Gone)
            }
            // Lock, unlock, connect, disconnect, and all of other logins.
            SESSION_CHANGE => Meaning::GoesOn,
            _ => Meaning::Other,
        }
    }
}

/// macOS: what the list of the logins on this Mac's screens means.
#[cfg(any(target_os = "macos", test))]
mod listing {
    use super::{Event, How, Login};
    use std::time::Duration;

    /// The list is replaced as a whole at every change. Do not take one
    /// reading without this login for its end.
    pub const CONFIRM: Duration = Duration::from_secs(1);
    /// How long a list that cannot be read is waited for.
    pub const PATIENCE: Duration = Duration::from_secs(30);

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Entry {
        pub session: Option<i64>,
        pub user: Option<i64>,
    }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Listing {
        Logins(Vec<Entry>),
        /// The store answers, and has no such list.
        None,
        Unreadable(String),
    }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Seen {
        Here,
        Gone,
        Unsure(String),
    }

    /// `on_screen`: whether this process still has a window server
    /// session. An empty store can also mean that its server was started
    /// again and has forgotten all of its values.
    pub fn look(listing: &Listing, login: &Login, on_screen: impl FnOnce() -> bool) -> Seen {
        let unsure = |why: &str| Seen::Unsure(why.into());
        let entries = match listing {
            Listing::Unreadable(why) => return Seen::Unsure(why.clone()),
            Listing::None => &[][..],
            Listing::Logins(entries) => entries,
        };
        if let Some(own) = entries
            .iter()
            .find(|e| e.session == Some(login.session.into()))
        {
            return match own.user {
                Some(user) if user.to_string() == login.owner => Seen::Here,
                Some(_) => Seen::Gone, // (the login window has it now)
                None => unsure("the login is listed without its user"),
            };
        }
        if entries.iter().any(|e| e.session.is_none()) {
            return unsure("a login is listed without its session");
        }
        if entries.is_empty() && on_screen() {
            return unsure("no login is listed, but this one still has its screen");
        }
        Seen::Gone
    }

    #[derive(Default)]
    pub struct Track {
        gone: Option<Duration>,
        unsure: Option<Duration>,
    }
    impl Track {
        /// `now` on any clock that only goes forward.
        pub fn next(&mut self, seen: Seen, now: Duration) -> Option<Event> {
            let since = |first: &mut Option<Duration>| now - *first.get_or_insert(now);
            match seen {
                Seen::Here => *self = Self::default(),
                Seen::Gone => {
                    self.unsure = None;
                    if since(&mut self.gone) >= CONFIRM {
                        return Some(Event::Ended(How::Gone));
                    }
                }
                Seen::Unsure(why) => {
                    self.gone = None;
                    if since(&mut self.unsure) >= PATIENCE {
                        return Some(Event::Lost(why));
                    }
                }
            }
            None
        }
        pub fn settled(&self) -> bool {
            self.gone.is_none() && self.unsure.is_none()
        }
    }
}
