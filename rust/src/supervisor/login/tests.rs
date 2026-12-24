use super::listing::{look, Entry, Listing, Seen, Track, CONFIRM, PATIENCE};
use super::messages::{self, meaning, Meaning};
use super::*;
use std::sync::mpsc;
use std::time::Duration;

const OURS: u32 = 3;

#[test]
fn only_a_confirmed_end_of_this_session_is_an_end() {
    let says =
        |message, wparam, lparam: u32| meaning(message, wparam, lparam as i32 as isize, OURS);
    let (ask, end) = (messages::QUERY_END, messages::END);
    let (close, logoff) = (messages::CLOSE_APP, messages::LOGOFF);
    let critical = 0x4000_0000;

    // Being asked is not the end: another program can still refuse.
    for flags in [0, logoff, critical, logoff | critical, logoff | close] {
        assert_eq!(says(ask, 0, flags), Meaning::Agree, "{flags:#x}");
        assert_eq!(
            says(end, 0, flags),
            Meaning::GoesOn,
            "cancelled, {flags:#x}"
        );
    }
    assert_eq!(says(end, 1, logoff), Meaning::Ended(How::SignOut));
    assert_eq!(
        says(end, 1, logoff | critical),
        Meaning::Ended(How::SignOut)
    );
    assert_eq!(says(end, 1, logoff | close), Meaning::Ended(How::SignOut));
    assert_eq!(says(end, 1, 0), Meaning::Ended(How::Shutdown));
    assert_eq!(says(end, 1, critical), Meaning::Ended(How::Shutdown));
    // The mask is not sign-extended everywhere.
    assert_eq!(
        meaning(end, 1, logoff as isize, OURS),
        Meaning::Ended(How::SignOut)
    );

    // The Restart Manager wants this program closed, not the login.
    for flags in [close, close | critical] {
        assert_eq!(says(ask, 0, flags), Meaning::Refuse);
        assert_eq!(says(end, 1, flags), Meaning::GoesOn);
    }
    assert_eq!(says(0x0010, 0, 0), Meaning::Other); // WM_CLOSE
}

#[test]
fn a_lock_a_disconnect_or_another_session_is_no_end() {
    let change = messages::SESSION_CHANGE;
    for what in 0..=0x20usize {
        let ends = [messages::SESSION_LOGOFF, messages::SESSION_TERMINATE].contains(&(what as u32));
        let expected = if ends {
            Meaning::Ended(How::Gone)
        } else {
            Meaning::GoesOn
        };
        assert_eq!(
            meaning(change, what, OURS as isize, OURS),
            expected,
            "{what:#x}"
        );
        assert_eq!(
            meaning(change, what, OURS as isize + 1, OURS),
            Meaning::GoesOn,
            "{what:#x}"
        );
    }
}

fn mac() -> Login {
    Login {
        session: 100_004,
        owner: "501".into(),
    }
}
fn entry(session: i64, user: i64) -> Entry {
    Entry {
        session: Some(session),
        user: Some(user),
    }
}

#[test]
fn a_login_is_found_among_the_ones_on_the_screens() {
    let see = |list: Listing, screen: bool| look(&list, &mac(), || screen);
    let logins = Listing::Logins;
    // Switched to another user, whose own login comes and goes.
    let two = vec![entry(100_004, 501), entry(100_020, 502)];
    assert_eq!(see(logins(two), false), Seen::Here);
    assert_eq!(see(logins(vec![entry(100_004, 501)]), false), Seen::Here);

    // The other one is what is left. A new login of the same user is
    // another login, and a login window may take over the session.
    assert_eq!(see(logins(vec![entry(100_020, 502)]), true), Seen::Gone);
    assert_eq!(see(logins(vec![entry(100_030, 501)]), true), Seen::Gone);
    assert_eq!(see(logins(vec![entry(100_004, 0)]), true), Seen::Gone);
    assert_eq!(see(logins(vec![]), false), Seen::Gone);
    assert_eq!(see(Listing::None, false), Seen::Gone);

    // What cannot be told is not an end.
    let unsure = |seen: Seen| assert!(matches!(seen, Seen::Unsure(_)), "{seen:?}");
    unsure(see(logins(vec![]), true));
    unsure(see(Listing::None, true));
    unsure(see(Listing::Unreadable("?".into()), false));
    unsure(see(
        logins(vec![Entry {
            session: Some(100_004),
            user: None,
        }]),
        false,
    ));
    unsure(see(
        logins(vec![
            entry(100_020, 502),
            Entry {
                session: None,
                user: Some(501),
            },
        ]),
        false,
    ));
}

#[test]
fn an_end_is_confirmed_and_a_broken_list_is_no_end() {
    let ms = Duration::from_millis;
    let unsure = || Seen::Unsure("?".into());
    let mut track = Track::default();
    assert_eq!(track.next(Seen::Here, ms(0)), None);
    // Gone for a moment, while the list is being replaced.
    assert_eq!(track.next(Seen::Gone, ms(10)), None);
    assert_eq!(track.next(Seen::Gone, ms(20)), None);
    assert!(!track.settled());
    assert_eq!(track.next(Seen::Here, ms(500)), None);
    assert!(track.settled());
    // An unreadable list in between starts the confirmation again.
    assert_eq!(track.next(Seen::Gone, ms(2_000)), None);
    assert_eq!(track.next(unsure(), ms(2_500)), None);
    assert_eq!(track.next(Seen::Gone, ms(3_100)), None);
    let end = ms(3_100) + CONFIRM;
    assert_eq!(track.next(Seen::Gone, end - ms(1)), None);
    assert_eq!(track.next(Seen::Gone, end), Some(Event::Ended(How::Gone)));

    let mut track = Track::default();
    assert_eq!(track.next(unsure(), ms(5)), None);
    assert_eq!(track.next(unsure(), PATIENCE), None);
    assert_eq!(
        track.next(unsure(), PATIENCE + ms(5)),
        Some(Event::Lost("?".into()))
    );

    // What could be read in between was a reading: the wait starts again.
    let mut track = Track::default();
    assert_eq!(track.next(unsure(), ms(5)), None);
    assert_eq!(track.next(Seen::Gone, PATIENCE), None);
    assert_eq!(track.next(unsure(), PATIENCE + ms(5)), None);
    assert_eq!(track.next(unsure(), PATIENCE + PATIENCE), None);
}

/// Taken out by the drop, whichever thread asks next.
#[test]
fn a_dropped_watch_begins_no_call() {
    let (tx, events) = mpsc::channel();
    let call = Call(Arc::new(Mutex::new(Some(Box::new(move |e| {
        tx.send(e).unwrap()
    })))));
    let other = call.clone();
    drop(call.take());
    other.tell(Event::Ended(How::Gone));
    assert_eq!(events.recv(), Err(mpsc::RecvError));
}

#[test]
fn one_event_at_most() {
    let count = |events: mpsc::Receiver<Event>| events.try_iter().count();
    let (tx, events) = mpsc::channel();
    let call = Call(Arc::new(Mutex::new(Some(Box::new(move |e| {
        tx.send(e).unwrap()
    })))));
    call.clone().tell(Event::Ended(How::SignOut));
    call.tell(Event::Lost("?".into()));
    assert_eq!(count(events), 1);
}

/// What this machine's own login is. On a machine without one the reason
/// is what counts. CI prints it.
#[test]
fn this_login_can_be_watched_or_it_is_said_why_not() {
    let (tx, events) = mpsc::channel();
    let login = match Login::current() {
        Ok(login) => login,
        Err(e) => {
            println!("LOGIN: none: {e}");
            #[cfg(any(windows, target_os = "macos"))]
            panic!("{e}");
            #[cfg(not(any(windows, target_os = "macos")))]
            return;
        }
    };
    println!("LOGIN: {login}");
    let saved = serde_json::to_string(&login).unwrap();
    assert_eq!(serde_json::from_str::<Login>(&saved).unwrap(), login);
    #[cfg(target_os = "macos")]
    println!(
        "LOGIN: flags {:#x}, on screen {}, {:?}",
        os::flags().unwrap(),
        os::on_screen(),
        os::Store::open().unwrap().read()
    );

    // Not this process's login: refused before anything is asked.
    let other = Login {
        session: login.session + 1,
        ..login.clone()
    };
    assert!(watch(&other, |_| panic!()).is_err());

    let watch = watch(&login, move |e| tx.send(e).unwrap());
    #[cfg(windows)]
    if watch.is_ok() {
        use windows_sys::Win32::System::Threading::GetProcessShutdownParameters;
        let (mut level, mut flags) = (0, 0);
        // SAFETY: writable out-pointers.
        assert_ne!(
            unsafe { GetProcessShutdownParameters(&mut level, &mut flags) },
            0
        );
        assert_eq!(level, 0x100, "asked after the ordinary programs");
    }
    match watch {
        Err(why) => {
            println!("LOGIN: {why}");
            assert!(!why.0.is_empty());
        }
        Ok(watch) => {
            println!("LOGIN: watched");
            std::thread::sleep(Duration::from_secs(3));
            assert!(events.try_recv().is_err(), "it has not ended");
            drop(watch);
            assert_eq!(
                events.recv(),
                Err(mpsc::RecvError),
                "dropped without a call"
            );
        }
    }
}

/// The store has no such login, or this is not a Mac with a screen.
#[cfg(target_os = "macos")]
#[test]
fn a_login_that_is_not_on_the_list_is_not_watched() {
    let own = Login::current().unwrap();
    let gone = Login { session: 7, ..own };
    let why = start(&gone, |_| panic!("never watched")).err().unwrap();
    println!("LOGIN: {why}");
}

/// The real messages, sent to the real window by this process itself.
#[cfg(windows)]
#[test]
fn the_hidden_window_answers_as_the_system_expects() {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    let login = Login::current().unwrap();
    let open = || {
        let (tx, events) = mpsc::channel();
        let call = Call(Arc::new(Mutex::new(Some(Box::new(move |e| {
            tx.send(e).unwrap()
        })))));
        let os = os::open(&login, call.clone()).unwrap();
        (Watch { call, os }, events)
    };
    let (watch, events) = open();
    let window = watch.os.window as windows_sys::Win32::Foundation::HWND;
    // SAFETY: a window of this process; it answers on its own thread.
    let send = |message, wparam, lparam: u32| unsafe {
        assert_ne!(IsWindow(window), 0);
        SendMessageW(window, message, wparam, lparam as i32 as isize)
    };
    // SAFETY: plain queries.
    unsafe {
        assert_eq!(IsWindowVisible(window), 0);
        assert!(
            GetAncestor(window, GA_PARENT) == GetDesktopWindow(),
            "not for messages only"
        );
    }
    assert_eq!(send(WM_QUERYENDSESSION, 0, ENDSESSION_LOGOFF), 1);
    assert_eq!(send(WM_ENDSESSION, 0, ENDSESSION_LOGOFF), 0); // cancelled
    assert_eq!(send(WM_QUERYENDSESSION, 0, ENDSESSION_CLOSEAPP), 0);
    assert_eq!(send(WM_ENDSESSION, 1, ENDSESSION_CLOSEAPP), 0);
    assert_eq!(send(WM_CLOSE, 0, 0), 0);
    // The number of our own stop, from someone else.
    assert_eq!(send(WM_APP + 1, 0, 0), 0);
    let own = login.session;
    for what in [
        WTS_SESSION_LOCK,
        WTS_SESSION_UNLOCK,
        WTS_REMOTE_DISCONNECT,
        WTS_REMOTE_CONNECT,
    ] {
        send(WM_WTSSESSION_CHANGE, what as usize, own);
    }
    for what in [WTS_CONSOLE_DISCONNECT, WTS_CONSOLE_CONNECT] {
        send(WM_WTSSESSION_CHANGE, what as usize, own);
    }
    send(WM_WTSSESSION_CHANGE, WTS_SESSION_LOGOFF as usize, own + 1);
    assert!(events.try_recv().is_err());

    // The answer comes after the callback, not before.
    assert_eq!(send(WM_QUERYENDSESSION, 0, ENDSESSION_LOGOFF), 1);
    assert_eq!(send(WM_ENDSESSION, 1, ENDSESSION_LOGOFF), 0);
    assert_eq!(events.try_recv(), Ok(Event::Ended(How::SignOut)));
    send(WM_ENDSESSION, 1, 0);
    send(WM_WTSSESSION_CHANGE, WTS_SESSION_LOGOFF as usize, own);
    assert!(events.try_recv().is_err(), "once");
    drop(watch);

    let (watch, events) = open();
    let window = watch.os.window as windows_sys::Win32::Foundation::HWND;
    drop(watch);
    assert_eq!(
        events.recv(),
        Err(mpsc::RecvError),
        "dropped without a call"
    );
    // SAFETY: a plain query.
    let there = || unsafe { IsWindow(window) != 0 };
    (0..200)
        .take_while(|_| there())
        .for_each(|_| std::thread::sleep(Duration::from_millis(10)));
    assert!(!there(), "the thread ended with its window");

    // Its window taken away: said, and not taken for the end.
    let (watch, events) = open();
    // SAFETY: WM_DESTROY is what a destroyed window is sent.
    unsafe { SendMessageW(watch.os.window as _, WM_DESTROY, 0, 0) };
    let lost = events.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(lost, Event::Lost(_)), "{lost:?}");
}

/// For a person at a real machine (bt-requests/login-end-steps-*.md).
/// Leaves a process behind that watches this login as a holder would, and
/// writes what it hears to the file named by BT_LOGIN_LOG. It touches
/// nothing else, and ends by itself after the end, or a day.
#[cfg(any(windows, target_os = "macos"))]
#[test]
#[ignore = "leaves a process behind that watches this login"]
fn lab_watch_this_login() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let path = std::env::var_os("BT_LOGIN_LOG").expect("BT_LOGIN_LOG names the file to write");
    if std::env::var_os("BT_LOGIN_WATCHER").is_none() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["lab_watch_this_login", "--ignored", "--nocapture"])
            .env("BT_LOGIN_WATCHER", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // As `update::spawn` detaches a holder: no console, a group or a
        // session of its own.
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0200);
        #[cfg(unix)]
        // SAFETY: only setsid is called between fork and exec.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut command, || match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        println!("watching as PID {}", command.spawn().unwrap().id());
        return;
    }

    let log = move |what: &str| {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let line = format!("{now} PID {} {what}\n", std::process::id());
        let mut file = std::fs::File::options()
            .append(true)
            .create(true)
            .open(&path)
            .unwrap();
        file.write_all(line.as_bytes()).unwrap();
        let _ = file.sync_data();
    };
    let login = Login::current().unwrap();
    log(&login.to_string());
    let (over, end) = mpsc::channel();
    let heard = log.clone();
    let watch = watch(&login, move |event| {
        heard(&format!("{event:?}"));
        // How long the system lets it go on.
        for i in 1..=120 {
            std::thread::sleep(Duration::from_millis(250));
            heard(&format!("still running {} ms after", i * 250));
        }
        let _ = over.send(());
    });
    match &watch {
        Ok(_) => log("watching"),
        Err(why) => return log(&why.to_string()),
    }
    #[cfg(target_os = "macos")]
    {
        // Every change of the list, so that a real end can be read later.
        let store = os::Store::open().unwrap();
        let mut last = None;
        for _ in 0..24 * 60 * 60 {
            let now = (store.read(), os::on_screen());
            if last.as_ref() != Some(&now) {
                log(&format!("on screen {}, {:?}", now.1, now.0));
                last = Some(now);
            }
            if end.recv_timeout(Duration::from_secs(1)).is_ok() {
                return;
            }
        }
    }
    #[cfg(windows)]
    let _ = end.recv_timeout(Duration::from_secs(24 * 60 * 60));
}
