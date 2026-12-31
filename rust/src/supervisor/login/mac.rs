//! The dynamic store lists every login on this Mac's screens by its audit
//! session, also the ones switched away from. The audit session itself
//! tells its end only when its last process has gone, and the holder is
//! one of them.
use super::{listing, listing::*, Call, Login};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use std::{io, mem, thread};

type Ref = *const c_void;
const UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8
const SINT64: isize = 4; // kCFNumberSInt64Type
const NO_KEY: c_int = 1004; // kSCStatusNoKey
const FINISHED: i32 = 1; // kCFRunLoopRunFinished: no source is left

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFTypeArrayCallBacks: c_void;
    static kCFRunLoopDefaultMode: Ref;
    fn CFRelease(of: Ref);
    fn CFGetTypeID(of: Ref) -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFStringCreateWithCString(allocator: Ref, text: *const c_char, encoding: u32) -> Ref;
    fn CFArrayCreate(allocator: Ref, values: *const Ref, n: isize, calls: *const c_void) -> Ref;
    fn CFArrayGetCount(array: Ref) -> isize;
    fn CFArrayGetValueAtIndex(array: Ref, i: isize) -> Ref;
    fn CFDictionaryGetValue(dictionary: Ref, key: Ref) -> Ref;
    fn CFNumberGetValue(number: Ref, kind: isize, value: *mut c_void) -> u8;
    fn CFRunLoopGetCurrent() -> Ref;
    fn CFRunLoopAddSource(run_loop: Ref, source: Ref, mode: Ref);
    fn CFRunLoopRunInMode(mode: Ref, seconds: f64, once: u8) -> i32;
    fn CFRunLoopStop(run_loop: Ref);
    fn CFRunLoopSourceInvalidate(source: Ref);
}
#[link(name = "SystemConfiguration", kind = "framework")]
extern "C" {
    fn SCDynamicStoreCreate(
        allocator: Ref,
        name: Ref,
        changed: extern "C" fn(Ref, Ref, *mut c_void),
        context: *mut c_void,
    ) -> Ref;
    fn SCDynamicStoreCreateRunLoopSource(allocator: Ref, store: Ref, order: isize) -> Ref;
    fn SCDynamicStoreSetNotificationKeys(store: Ref, keys: Ref, patterns: Ref) -> u8;
    fn SCDynamicStoreCopyValue(store: Ref, key: Ref) -> Ref;
    fn SCError() -> c_int;
}
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSessionCopyCurrentDictionary() -> Ref;
}

/// A reference this code owns.
struct Owned(Ref);
impl Owned {
    fn new(of: Ref) -> Option<Owned> {
        (!of.is_null()).then_some(Owned(of))
    }
    fn text(text: &CStr) -> Owned {
        // SAFETY: nul-terminated ASCII.
        Owned(unsafe { CFStringCreateWithCString(null(), text.as_ptr(), UTF8) })
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: owned, and released once.
        unsafe { CFRelease(self.0) }
    }
}

/// `struct auditinfo_addr` of <bsm/audit.h>.
#[repr(C)]
struct AuditInfo {
    user: u32,
    mask: [u32; 2],
    terminal: [u32; 6],
    session: i32,
    flags: u64,
}
fn audit() -> io::Result<AuditInfo> {
    extern "C" {
        fn getaudit_addr(info: *mut AuditInfo, length: c_int) -> c_int;
    }
    // SAFETY: plain integers, and the size of the buffer.
    unsafe {
        let mut info: AuditInfo = mem::zeroed();
        match getaudit_addr(&mut info, mem::size_of::<AuditInfo>() as c_int) {
            0 => Ok(info),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

pub fn is_ending() -> bool {
    false
}

pub fn is_former(login: &Login) -> bool {
    let own = current();
    // (SSH, or a service, comes beside a login and not after it.)
    own.is_ok_and(|own| own.owner == login.owner && own.session != login.session) && on_screen()
}

pub fn current() -> io::Result<Login> {
    match audit()?.session {
        n if n > 0 => Ok(Login {
            session: n as u32,
            // SAFETY: a plain query.
            owner: unsafe { libc::getuid() }.to_string(),
        }),
        _ => Err(io::Error::other("this process belongs to no audit session")),
    }
}

/// The flags of the audit session (AU_SESSION_FLAG_*), for a person to read.
#[cfg(test)]
pub(super) fn flags() -> io::Result<u64> {
    audit().map(|a| a.flags)
}

pub(super) fn on_screen() -> bool {
    // SAFETY: a plain query; null outside of a window server session.
    Owned::new(unsafe { CGSessionCopyCurrentDictionary() }).is_some()
}

extern "C" fn changed(_: Ref, _: Ref, _: *mut c_void) {} // (it only ends the wait)

pub(super) struct Store {
    source: Owned,
    store: Owned,
    key: Owned,
}
impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: a live source.
        unsafe { CFRunLoopSourceInvalidate(self.source.0) }
    }
}
impl Store {
    /// Changes wake this thread's run loop from here on.
    pub(super) fn open() -> Result<Store, String> {
        // SAFETY: every reference is checked and owned until the end.
        unsafe {
            let failed = |what: &str| format!("{what} (error {})", SCError());
            let name = Owned::text(c"bt-login-end");
            let key = Owned::text(c"State:/Users/ConsoleUser");
            let store = Owned::new(SCDynamicStoreCreate(null(), name.0, changed, null_mut()))
                .ok_or_else(|| failed("the system's store of logins"))?;
            let keys = Owned(CFArrayCreate(null(), &key.0, 1, &kCFTypeArrayCallBacks));
            if SCDynamicStoreSetNotificationKeys(store.0, keys.0, null()) == 0 {
                return Err(failed("the store's notifications"));
            }
            let source = Owned::new(SCDynamicStoreCreateRunLoopSource(null(), store.0, 0))
                .ok_or_else(|| failed("the store's notifications"))?;
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source.0, kCFRunLoopDefaultMode);
            Ok(Store { source, store, key })
        }
    }

    pub(super) fn read(&self) -> Listing {
        // SAFETY: types are checked before use. What is inside of `value`
        // is borrowed from it.
        unsafe {
            let Some(value) = Owned::new(SCDynamicStoreCopyValue(self.store.0, self.key.0)) else {
                return match SCError() {
                    NO_KEY => Listing::None,
                    e => Listing::Unreadable(format!("the store of logins (error {e})")),
                };
            };
            let odd = || Listing::Unreadable("the store lists logins in an unknown way".into());
            if CFGetTypeID(value.0) != CFDictionaryGetTypeID() {
                return odd();
            }
            let list = CFDictionaryGetValue(value.0, Owned::text(c"SessionInfo").0);
            if list.is_null() || CFGetTypeID(list) != CFArrayGetTypeID() {
                return odd();
            }
            let (session, user) = (
                Owned::text(c"kCGSSessionAuditIDKey"),
                Owned::text(c"kCGSSessionUserIDKey"),
            );
            let number = |of: Ref, key: &Owned| {
                let n = CFDictionaryGetValue(of, key.0);
                let mut value = 0i64;
                (!n.is_null()
                    && CFGetTypeID(n) == CFNumberGetTypeID()
                    && CFNumberGetValue(n, SINT64, (&mut value as *mut i64).cast()) != 0)
                    .then_some(value)
            };
            let mut entries = Vec::new();
            for i in 0..CFArrayGetCount(list) {
                let entry = CFArrayGetValueAtIndex(list, i);
                if entry.is_null() || CFGetTypeID(entry) != CFDictionaryGetTypeID() {
                    return odd();
                }
                entries.push(Entry {
                    session: number(entry, &session),
                    user: number(entry, &user),
                });
            }
            Listing::Logins(entries)
        }
    }
}

pub struct Stop {
    stopped: Arc<AtomicBool>,
    run_loop: usize,
}
impl Drop for Stop {
    fn drop(&mut self) {
        // SAFETY: kept for this by the thread.
        unsafe { CFRelease(self.run_loop as Ref) }
    }
}
impl Stop {
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        // SAFETY: retained. If the thread is just about to wait, it finds
        // out at its next look: it has no one to call any more.
        unsafe { CFRunLoopStop(self.run_loop as Ref) };
    }
}

pub fn start(login: &Login, call: Call) -> Result<Stop, String> {
    let (ready, opened) = mpsc::sync_channel(1);
    let login = login.clone();
    thread::Builder::new()
        .name("login-end".into())
        .spawn(move || match first(&login) {
            Err(why) => drop(ready.send(Err(why))),
            Ok(store) => {
                extern "C" {
                    fn CFRetain(of: Ref) -> Ref;
                }
                let stopped = Arc::new(AtomicBool::new(false));
                // SAFETY: this thread's own run loop, released by Stop.
                let run_loop = unsafe { CFRetain(CFRunLoopGetCurrent()) } as usize;
                let _ = ready.send(Ok(Stop {
                    stopped: stopped.clone(),
                    run_loop,
                }));
                follow(store, &login, &stopped, call);
            }
        })
        .map_err(|e| e.to_string())?;
    opened.recv().map_err(|_| "its thread ended".to_owned())?
}

/// The login has to be on the list to begin with. SSH, a daemon, or a
/// program that has outlived its login is not.
fn first(login: &Login) -> Result<Store, String> {
    // It is what tells an empty list from an end later on.
    if !on_screen() {
        return Err("this process has no session with the window server".into());
    }
    let store = Store::open()?;
    let deadline = Instant::now() + listing::CONFIRM;
    loop {
        let why = match listing::look(&store.read(), login, on_screen) {
            Seen::Here => return Ok(store),
            Seen::Gone => "it is not a login on this Mac's screen, or is over".into(),
            Seen::Unsure(why) => why,
        };
        if Instant::now() >= deadline {
            return Err(why);
        }
        thread::sleep(AGAIN);
    }
}

const AGAIN: Duration = Duration::from_millis(500);
/// A change that no one told us of (the store's server was restarted).
const ANYWAY: Duration = Duration::from_secs(30);

fn follow(mut store: Store, login: &Login, stopped: &AtomicBool, call: Call) {
    let (begun, mut track) = (Instant::now(), Track::default());
    while !stopped.load(Ordering::SeqCst) {
        // Read first: a change may have come before the run loop runs.
        let seen = listing::look(&store.read(), login, on_screen);
        if let Some(event) = track.next(seen, begun.elapsed()) {
            return call.tell(event);
        }
        let wait = if track.settled() { ANYWAY } else { AGAIN };
        // SAFETY: this thread's run loop, with the store's source.
        if unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, wait.as_secs_f64(), 1) } == FINISHED {
            thread::sleep(AGAIN);
            if let Ok(again) = Store::open() {
                store = again;
            }
        }
    }
}
