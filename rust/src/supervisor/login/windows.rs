//! A hidden top-level window of its own thread. A window for messages only
//! is not told of the end of a session, and a program that has loaded
//! user32 gets no console event for it either (SetConsoleCtrlHandler).
use super::{messages, messages::Meaning, Call, Event, Login};
use std::cell::RefCell;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, LocalFree, SetLastError, HWND, LPARAM, LRESULT, WPARAM,
    },
    Security::{
        Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenLogonSid, TOKEN_GROUPS,
        TOKEN_QUERY,
    },
    System::{
        LibraryLoader::GetModuleHandleW,
        RemoteDesktop::{
            ProcessIdToSessionId, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
            NOTIFY_FOR_THIS_SESSION,
        },
        Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy},
        StationsAndDesktops::{
            GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
        },
        Threading::{
            GetCurrentProcess, GetCurrentProcessId, OpenProcessToken, SetProcessShutdownParameters,
        },
    },
    UI::WindowsAndMessaging::*,
};

const _: () = assert!(
    messages::QUERY_END == WM_QUERYENDSESSION
        && messages::END == WM_ENDSESSION
        && messages::SESSION_CHANGE == WM_WTSSESSION_CHANGE
        && messages::CLOSE_APP == ENDSESSION_CLOSEAPP
        && messages::LOGOFF == ENDSESSION_LOGOFF
        && messages::SESSION_LOGOFF == WTS_SESSION_LOGOFF
        && messages::SESSION_TERMINATE == WTS_SESSION_TERMINATE
);
const NOT_YET: u32 = 1702; // RPC_S_INVALID_BINDING
const STOP: u32 = WM_APP + 1;
const VISIBLE_STATION: u32 = 1; // WSF_VISIBLE
/// Programs are asked and ended from the highest level down, each before
/// the next one is asked. Ordinary ones are at 0x280, and 0x100 to 0x1ff is
/// for the last ones. At the same level a program that is asked after us
/// could still cancel a sign-out that we were told was final.
const AFTER_THE_OTHERS: u32 = 0x100;

fn session() -> io::Result<u32> {
    let mut id = 0;
    // SAFETY: a writable out-pointer.
    match unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(id),
    }
}

// As the holder's pipe names it (`holder/windows.rs`).
fn logon_sid() -> io::Result<String> {
    // SAFETY: TOKEN_GROUPS and the SID it points to live in `data`, which
    // is aligned and outlives the conversion. LocalFree owns the text.
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut n = 0;
        GetTokenInformation(token, TokenLogonSid, null_mut(), 0, &mut n);
        let mut data = vec![0u64; (n as usize).div_ceil(8)];
        let ok = GetTokenInformation(token, TokenLogonSid, data.as_mut_ptr().cast(), n, &mut n);
        let err = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 {
            return Err(err);
        }
        if (n as usize) < size_of::<TOKEN_GROUPS>() {
            return Err(io::Error::other("no logon SID"));
        }
        let groups = &*data.as_ptr().cast::<TOKEN_GROUPS>();
        if groups.GroupCount != 1 {
            return Err(io::Error::other("expected one logon SID"));
        }
        let mut text = null_mut();
        if ConvertSidToStringSidW(groups.Groups[0].Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(sid)
    }
}

pub fn current() -> io::Result<Login> {
    Ok(Login {
        session: session()?,
        owner: logon_sid()?,
    })
}

/// Only a session with a screen is sent the messages: not a service, and
/// not a program started over SSH.
fn on_a_desktop() -> Result<(), String> {
    if session().map_err(|e| e.to_string())? == 0 {
        return Err("this is the session of the services, which has no login".into());
    }
    // SAFETY: the station is not owned by us; a buffer of the given size.
    let (ok, flags) = unsafe {
        let mut flags: USEROBJECTFLAGS = zeroed();
        let ok = GetUserObjectInformationW(
            GetProcessWindowStation(),
            UOI_FLAGS,
            (&mut flags as *mut USEROBJECTFLAGS).cast(),
            size_of::<USEROBJECTFLAGS>() as u32,
            null_mut(),
        );
        (ok, flags.dwFlags)
    };
    if ok == 0 {
        return Err(format!(
            "the window station: {}",
            io::Error::last_os_error()
        ));
    }
    if flags & VISIBLE_STATION == 0 {
        return Err("the window station has no screen".into());
    }
    Ok(())
}

/// "Ending the terminal sessions", should the system show it.
const REASON: &[u16] = &{
    let (text, mut wide) = (b"Ending the terminal sessions", [0u16; 29]);
    let mut i = 0;
    while i < text.len() {
        wide[i] = text[i] as u16;
        i += 1;
    }
    wide
};

struct Watched {
    session: u32,
    call: Call,
}
thread_local! {
    static WATCHED: RefCell<Option<Watched>> = const { RefCell::new(None) };
}

pub struct Stop {
    pub(super) window: usize,
}
impl Stop {
    pub fn stop(&self) {
        // SAFETY: a message to a window of this process, or to none. (Not
        // waited for: the callback may be what drops the watch.)
        unsafe { PostMessageW(self.window as HWND, STOP, 0, 0) };
    }
}

pub fn start(login: &Login, call: Call) -> Result<Stop, String> {
    on_a_desktop()?;
    // SAFETY: plain numbers.
    if unsafe { SetProcessShutdownParameters(AFTER_THE_OTHERS, 0) } == 0 {
        let e = io::Error::last_os_error();
        return Err(format!("the place in the order of a sign-out: {e}"));
    }
    open(login, call)
}

pub(super) fn open(login: &Login, call: Call) -> Result<Stop, String> {
    let (ready, opened) = mpsc::sync_channel(1);
    let session = login.session;
    thread::Builder::new()
        .name("login-end".into())
        .spawn(move || {
            WATCHED.set(Some(Watched {
                session,
                call: call.clone(),
            }));
            match create() {
                Err(why) => drop(ready.send(Err(why))),
                Ok(window) => {
                    let _ = ready.send(Ok(Stop {
                        window: window as usize,
                    }));
                    pump();
                    call.tell(Event::Lost("the window that hears of it is gone".into()));
                }
            }
        })
        .map_err(|e| e.to_string())?;
    opened.recv().map_err(|_| "its thread ended".to_owned())?
}

fn create() -> Result<HWND, String> {
    let failed = |what: &str| format!("{what}: {}", io::Error::last_os_error());
    let class: Vec<u16> = "bt-login-end\0".encode_utf16().collect();
    // SAFETY: the strings outlive the calls, the procedure is this
    // module's. A class that is registered already is the same one.
    unsafe {
        let module = GetModuleHandleW(null());
        let mut kind: WNDCLASSW = zeroed();
        kind.lpfnWndProc = Some(procedure);
        kind.hInstance = module;
        kind.lpszClassName = class.as_ptr();
        RegisterClassW(&kind);
        let window = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            WS_OVERLAPPED, // never shown
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            module,
            null(),
        );
        if window.is_null() {
            return Err(failed("the window that would hear of it"));
        }
        let why = if !register(window) {
            failed("the session's notifications")
        } else if GetSystemMetrics(SM_SHUTTINGDOWN) != 0 {
            // Asked only now, so that no end falls in between.
            "it is ending already".into()
        } else {
            return Ok(window);
        };
        DestroyWindow(window);
        Err(why)
    }
}

/// Right after a logon the service it needs may not run yet.
fn register(window: HWND) -> bool {
    for _ in 0..20 {
        // SAFETY: a window of this thread.
        unsafe {
            if WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) != 0 {
                return true;
            }
            if GetLastError() != NOT_YET {
                return false;
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    // SAFETY: a plain number, for the message.
    unsafe { SetLastError(NOT_YET) };
    false
}

fn pump() {
    // SAFETY: a message of this thread's own.
    unsafe {
        let mut message: MSG = zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // From our own `Stop`, which takes the call out first. Any program
        // on this desktop can send the number.
        STOP if WATCHED.with_borrow(|w| w.as_ref().is_some_and(|w| !w.call.is_taken())) => {
            return 0;
        }
        STOP => {
            DestroyWindow(window);
            return 0;
        }
        // Whoever closes all windows of a program must not blind it.
        WM_CLOSE => return 0,
        WM_DESTROY => {
            WTSUnRegisterSessionNotification(window);
            PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }
    let watched = WATCHED.with_borrow(|w| w.as_ref().map(|w| (w.session, w.call.clone())));
    let Some((session, call)) = watched else {
        return DefWindowProcW(window, message, wparam, lparam);
    };
    match messages::meaning(message, wparam, lparam, session) {
        Meaning::Other => DefWindowProcW(window, message, wparam, lparam),
        Meaning::Agree => {
            // It holds nothing up. A program without a visible window is
            // given 5 s for its end, and with a reason as long as others.
            ShutdownBlockReasonCreate(window, REASON.as_ptr());
            1
        }
        Meaning::Refuse => 0,
        Meaning::GoesOn => {
            if message == WM_ENDSESSION {
                ShutdownBlockReasonDestroy(window);
            }
            0
        }
        Meaning::Ended(how) => {
            // The system waits for this answer.
            call.tell(Event::Ended(how));
            0
        }
    }
}
