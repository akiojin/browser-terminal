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
//! Windows only so far; elsewhere [`Icon::start`] says so and the product
//! serves without an icon.

pub mod desktop;
#[cfg(windows)]
mod icon;
pub mod model;
pub mod service;

use model::{Item, ItemId, State};
use std::sync::mpsc;

/// `BT_NO_TRAY` (anything but empty or `0`) starts no icon — the switch
/// the Node version has; tests and scripts set it.
pub fn switched_off() -> bool {
    std::env::var("BT_NO_TRAY").is_ok_and(|value| !value.is_empty() && value != "0")
}

// (Elsewhere than on Windows there is no icon to send these to yet.)
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum ToIcon {
    Show(State),
    /// What the native menu holds right now, item by item, in its order.
    Read(mpsc::Sender<Vec<Item>>),
    Close,
}

/// The icon, for as long as this value lives (or until [`Icon::close`]).
pub struct Icon {
    to_icon: mpsc::Sender<ToIcon>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Icon {
    /// Put the icon up, showing `state`. `picked` is called — on the
    /// icon's thread — with each item the user picks.
    pub fn start(state: &State, picked: impl Fn(ItemId) + Send + Sync + 'static) -> Result<Icon, String> {
        #[cfg(windows)]
        {
            let (to_icon, from_owner) = mpsc::channel();
            let (started_tx, started) = mpsc::channel();
            let state = state.clone();
            let thread = std::thread::Builder::new()
                .name("tray".to_string())
                .spawn(move || icon::run(state, Box::new(picked), from_owner, started_tx))
                .map_err(|e| format!("the tray thread could not be started: {e}"))?;
            match started.recv() {
                Ok(Ok(())) => Ok(Icon { to_icon, thread: Some(thread) }),
                Ok(Err(why)) => Err(why),
                Err(_) => Err("the tray thread ended before the icon was up".to_string()),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (state, picked);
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

    /// Take the icon down and wait until it is gone: a process that ends
    /// with its icon still registered leaves it in the tray until the
    /// pointer passes over it.
    pub fn close(mut self) {
        self.take_down();
    }

    fn take_down(&mut self) {
        let _ = self.to_icon.send(ToIcon::Close);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        self.take_down();
    }
}
