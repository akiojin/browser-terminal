//! The icon's place on macOS: the process's first thread.
//!
//! The system's user interface — the menu bar, an icon in it, its menu —
//! answers on the thread a process starts with and on no other, and the
//! events (a click, the menu) are handed out by a loop that has to run
//! there. So the arrangement is turned around from the one on Windows,
//! where the icon is given a thread of its own: here the PRODUCT — the
//! server, its runtime, everything `main` does — is given a second
//! thread ([`host`]), and the first one belongs to the icon.
//!
//! While no icon is wanted, the first thread only waits: a process that
//! shows none (a candidate on trial, `BT_NO_TRAY`, `tray_enabled =
//! false`, one of the command modes) never becomes an application of the
//! desktop and makes no connection to it. With the first icon it becomes
//! one — an accessory: no Dock icon, no menu bar of its own — and runs
//! the event loop until the icon is taken down.

use super::icon::{Up, LOOK_EVERY_MS};
use super::model::{ItemId, State};
use super::ToIcon;
use objc2::rc::autoreleasepool;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEventMask};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode};
use std::sync::{mpsc, Mutex};

/// An icon to put up, as [`super::Icon::start`] asks for it.
pub(super) struct Wanted {
    pub state: State,
    pub picked: Box<dyn Fn(ItemId) + Send + Sync>,
    /// Called when a click on the icon is about to open the menu.
    pub opened: Box<dyn Fn() + Send + Sync>,
    pub from_owner: mpsc::Receiver<ToIcon>,
    pub started: mpsc::Sender<Result<(), String>>,
    /// Said when the icon is gone from the menu bar.
    pub gone: mpsc::Sender<()>,
}

enum ToFirstThread {
    Icon(Wanted),
    /// The product's thread has ended without ending the process.
    Ended { panicked: bool },
}

/// The way to the first thread, once [`host`] waits there.
static FIRST_THREAD: Mutex<Option<mpsc::Sender<ToFirstThread>>> = Mutex::new(None);

/// Ask the first thread for an icon. An error when nobody waits there.
pub(super) fn ask(wanted: Wanted) -> Result<(), String> {
    let nobody = || "the tray needs the process's first thread, and nobody waits there (tray::with_main_thread)".to_string();
    let first_thread = FIRST_THREAD.lock().unwrap();
    first_thread.as_ref().ok_or_else(nobody)?.send(ToFirstThread::Icon(wanted)).map_err(|_| nobody())
}

/// Says that the product's thread is over, however it ended.
struct Ending(mpsc::Sender<ToFirstThread>);

impl Drop for Ending {
    fn drop(&mut self) {
        let _ = self.0.send(ToFirstThread::Ended { panicked: std::thread::panicking() });
    }
}

/// Run `product` on a second thread and give this one — the first — to
/// the icon. The process ends when `product` ends it; if `product`
/// returns, with 0, and if it panics, as a panic of `main` would (101).
pub(super) fn host(product: impl FnOnce() + Send + 'static) -> ! {
    let Some(first) = MainThreadMarker::new() else {
        // Not the first thread: there is nothing to give. The product
        // runs here, and an icon it asks for is refused with the reason.
        product();
        std::process::exit(0);
    };
    let (to_first, wanted) = mpsc::channel();
    *FIRST_THREAD.lock().unwrap() = Some(to_first.clone());
    let ending = Ending(to_first);
    let product = std::thread::Builder::new().name("product".to_string()).spawn(move || {
        let _ending = ending;
        product();
    });
    if let Err(e) = product {
        eprintln!("the product's thread could not be started: {e}");
        std::process::exit(1);
    }
    let ended = |panicked: bool| -> ! { std::process::exit(if panicked { 101 } else { 0 }) };
    loop {
        match wanted.recv() {
            Ok(ToFirstThread::Icon(icon)) => {
                if let Some(panicked) = show(first, icon, &wanted) {
                    ended(panicked);
                }
            }
            Ok(ToFirstThread::Ended { panicked }) => ended(panicked),
            Err(_) => ended(false),
        }
    }
}

/// Put `wanted` up and run the system's event loop until it is taken
/// down. `Some`: the product's thread ended meanwhile (and how).
fn show(first: MainThreadMarker, wanted: Wanted, others: &mpsc::Receiver<ToFirstThread>) -> Option<bool> {
    let Wanted { state, picked, opened, from_owner, started, gone } = wanted;
    let app = NSApplication::sharedApplication(first);
    // An accessory: in the menu bar, not in the Dock, never in front.
    // (Both calls are for the first icon; again, they change nothing.)
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();
    let mut up = match Up::put_up(&state, picked, opened) {
        Ok(up) => up,
        Err(why) => {
            let _ = started.send(Err(why));
            return None;
        }
    };
    let _ = started.send(Ok(()));
    let mut product_ended = None;
    // The loop wakes for the system's events (a click, the menu) and,
    // while there are none, at this pace — then it looks for a state.
    // (While the menu is open the system runs a loop of its own inside
    // `sendEvent`: a state sent meanwhile is shown when the menu closes.)
    while product_ended.is_none() {
        autoreleasepool(|_| {
            let until = NSDate::dateWithTimeIntervalSinceNow(f64::from(LOOK_EVERY_MS) / 1000.0);
            // SAFETY: the run loop mode is a constant of the system's.
            let mode = unsafe { NSDefaultRunLoopMode };
            if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&until), mode, true) {
                app.sendEvent(&event);
            }
        });
        if !up.follow(&from_owner) {
            break;
        }
        // One icon at a time; and the product may be over.
        match others.try_recv() {
            Ok(ToFirstThread::Icon(second)) => {
                let _ = second.started.send(Err("the tray icon is already up".to_string()));
            }
            Ok(ToFirstThread::Ended { panicked }) => product_ended = Some(panicked),
            Err(mpsc::TryRecvError::Disconnected) => product_ended = Some(false),
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    // Dropping the icon removes it from the menu bar.
    autoreleasepool(|_| drop(up));
    let _ = gone.send(());
    product_ended
}
