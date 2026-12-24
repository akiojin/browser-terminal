//! The tray (BT-005): an icon with a menu, in the product's own process —
//! no helper process, no script (FR-1, FR-2, NFR-1).
//!
//! * [`model`] — the menu as data: the fixed items and what each says;
//! * [`Icon`] — the icon itself, on a thread of its own. It shows a
//!   state and reports which item was picked; it decides nothing and
//!   changes nothing (FR-4);
//! * [`service`] — what a picked item leads to: a request to the
//!   coordinator, the update host, the config file or the registration
//!   for start at login.
//!
//! Windows and macOS. They differ in where the icon lives: Windows gives
//! it a thread of its own; macOS has its user interface on the process's
//! first thread and nowhere else, so there the product moves to a second
//! thread and leaves the first to the icon ([`with_main_thread`]). The
//! model, the service and the native menu are the same code on both.
//! Linux: [`Icon::start`] says that there is none, and the product serves
//! without an icon.

pub mod desktop;
#[cfg(any(windows, target_os = "macos"))]
mod icon;
#[cfg(target_os = "macos")]
mod macos;
pub mod model;
pub mod service;

use model::{Item, ItemId, State};
use std::sync::mpsc;

/// `BT_NO_TRAY` (anything but empty or `0`) starts no icon — the switch
/// the Node version has; tests and scripts set it.
pub fn switched_off() -> bool {
    std::env::var("BT_NO_TRAY").is_ok_and(|value| !value.is_empty() && value != "0")
}

/// Run `product` — everything the process does — with the process's
/// first thread arranged as the system's user interface needs it. Call
/// it from `main`, on the first thread, once.
///
/// macOS: `product` runs on a second thread and the first is kept for
/// the icon ([`Icon::start`] puts it up there); the process ends when
/// `product` ends it, or when it returns. Elsewhere the icon needs no
/// thread in particular, and this is `product()`.
pub fn with_main_thread(product: impl FnOnce() + Send + 'static) {
    #[cfg(target_os = "macos")]
    macos::host(product);
    #[cfg(not(target_os = "macos"))]
    product();
}

// (On Linux there is no icon to send these to yet.)
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) enum ToIcon {
    Show(State),
    /// What the native menu holds right now, item by item, in its order.
    Read(mpsc::Sender<Vec<Item>>),
    /// The ids in the menu (the library's list), top to bottom, without the
    /// separators.
    ReadOrder(mpsc::Sender<Vec<String>>),
    /// The same of the submenu for developers; `None`: it is not in the menu.
    ReadDeveloper(mpsc::Sender<Option<Vec<Item>>>),
    Close,
}

/// The icon, for as long as this value lives (or until [`Icon::close`]).
pub struct Icon {
    to_icon: mpsc::Sender<ToIcon>,
    gone: Option<Gone>,
}

/// How the icon's end is waited for (each system has one of the two).
#[allow(dead_code)]
enum Gone {
    /// Its thread ends (Windows).
    Thread(std::thread::JoinHandle<()>),
    /// The first thread says so (macOS).
    Said(mpsc::Receiver<()>),
}

/// How long the first thread is given to take the icon down (macOS). It
/// answers within a moment, unless the menu is open — then when it
/// closes; a process that ends takes its icon with it either way.
#[cfg(target_os = "macos")]
const TAKEN_DOWN_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

impl Icon {
    /// Put the icon up, showing `state`. `picked` is called — on the
    /// icon's thread — with each item the user picks.
    ///
    /// macOS: the icon's thread is the process's first one, which
    /// [`with_main_thread`] keeps for it; without that, and while another
    /// icon is up, this is an error.
    pub fn start(state: &State, picked: impl Fn(ItemId) + Send + Sync + 'static) -> Result<Icon, String> {
        Icon::start_with(state, picked, || {})
    }

    /// As [`Icon::start`]; `opened` is called — on the icon's thread —
    /// whenever a click on the icon is about to open the menu.
    pub fn start_with(
        state: &State,
        picked: impl Fn(ItemId) + Send + Sync + 'static,
        opened: impl Fn() + Send + Sync + 'static,
    ) -> Result<Icon, String> {
        #[cfg(windows)]
        {
            let (to_icon, from_owner) = mpsc::channel();
            let (started_tx, started) = mpsc::channel();
            let state = state.clone();
            let thread = std::thread::Builder::new()
                .name("tray".to_string())
                .spawn(move || icon::run(state, Box::new(picked), Box::new(opened), from_owner, started_tx))
                .map_err(|e| format!("the tray thread could not be started: {e}"))?;
            match started.recv() {
                Ok(Ok(())) => Ok(Icon { to_icon, gone: Some(Gone::Thread(thread)) }),
                Ok(Err(why)) => Err(why),
                Err(_) => Err("the tray thread ended before the icon was up".to_string()),
            }
        }
        #[cfg(target_os = "macos")]
        {
            let (to_icon, from_owner) = mpsc::channel();
            let (started_tx, started) = mpsc::channel();
            let (gone_tx, gone) = mpsc::channel();
            macos::ask(macos::Wanted {
                state: state.clone(),
                picked: Box::new(picked),
                opened: Box::new(opened),
                from_owner,
                started: started_tx,
                gone: gone_tx,
            })?;
            match started.recv() {
                Ok(Ok(())) => Ok(Icon { to_icon, gone: Some(Gone::Said(gone)) }),
                Ok(Err(why)) => Err(why),
                Err(_) => Err("the first thread ended before the icon was up".to_string()),
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (state, picked, opened);
            Err("the tray is not implemented on this system yet".to_string())
        }
    }

    /// Show `state`: the items that differ are changed where they are.
    pub fn show(&self, state: &State) {
        let _ = self.to_icon.send(ToIcon::Show(state.clone()));
    }

    /// The native menu as it is now (for checks): `None` when the icon
    /// does not answer.
    pub fn read(&self) -> Option<Vec<Item>> {
        let (reply, answer) = mpsc::channel();
        self.to_icon.send(ToIcon::Read(reply)).ok()?;
        answer.recv_timeout(std::time::Duration::from_secs(5)).ok()
    }

    /// The ids of what is in the menu now, top to bottom — the submenu's
    /// among them —, from the menu library's own list, which it puts into
    /// the system's menu place by place (for checks).
    pub fn read_order(&self) -> Option<Vec<String>> {
        let (reply, answer) = mpsc::channel();
        self.to_icon.send(ToIcon::ReadOrder(reply)).ok()?;
        answer.recv_timeout(std::time::Duration::from_secs(5)).ok()
    }

    /// The native submenu for developers as it is now (for checks):
    /// `Some(None)` when it is not in the menu, `None` when the icon does
    /// not answer.
    pub fn read_developer(&self) -> Option<Option<Vec<Item>>> {
        let (reply, answer) = mpsc::channel();
        self.to_icon.send(ToIcon::ReadDeveloper(reply)).ok()?;
        answer.recv_timeout(std::time::Duration::from_secs(5)).ok()
    }

    /// Take the icon down and wait until it is gone: a process that ends
    /// with its icon still registered leaves it in the tray until the
    /// pointer passes over it.
    pub fn close(mut self) {
        self.take_down();
    }

    fn take_down(&mut self) {
        let _ = self.to_icon.send(ToIcon::Close);
        match self.gone.take() {
            Some(Gone::Thread(thread)) => {
                let _ = thread.join();
            }
            #[cfg(target_os = "macos")]
            Some(Gone::Said(gone)) => {
                let _ = gone.recv_timeout(TAKEN_DOWN_WITHIN);
            }
            #[cfg(not(target_os = "macos"))]
            Some(Gone::Said(_)) => {}
            None => {}
        }
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        self.take_down();
    }
}
