//! Installing, and the switch from the Node version (BT-007).
//!
//! The installer is the product itself: [`run`] is `browser-terminal
//! install`, a first install or the switch — one procedure of seven steps
//! (FR-9). Its pieces, each on its own:
//!
//! * [`embedded`] — the launcher's entries, carried inside the product;
//! * [`place`] — step 2: the entries, the product in a slot, the
//!   selection record. Files only; nothing is started but the launch probe;
//! * [`progress`] — the record of how far a switch got and of how things
//!   were when it began, and what follows from it: where a run that was
//!   cut off goes on (FR-9, FR-12), and what a failure puts back (FR-11);
//! * [`node`] — the Node version, from outside: its command line and what
//!   its `status` says (FR-6);
//! * [`session`] — whether stopping that server would cut off this
//!   installer (FR-9, FR-10);
//! * [`quiet`] — "the store has stopped changing" (FR-10, 2);
//! * [`backup`] — a copy of the store outside the config directory
//!   (FR-10, 3; FR-18).
//! * [`probe`] — step 3: the Rust version started for a look at the store,
//!   changing nothing;
//! * [`registrations`] — what is registered for the login, looked at
//!   directly, in every form the Node version can have used;
//! * [`upgrade`] — an install of another version of the Rust product:
//!   what the installer finds there and says (FR-19 – FR-26);
//! * [`loose`] — a copy of the Rust product in no install, which the login
//!   starts directly: moved into one (FR-30 – FR-32).
//!
//! Nothing here changes the Node version's files (FR-17) or writes into
//! the config directory.

pub mod backup;
pub mod embedded;
pub mod loose;
pub mod node;
pub mod place;
pub mod probe;
pub mod progress;
pub mod quiet;
pub mod registrations;
pub mod run;
mod session;
pub mod upgrade;

#[cfg(test)]
pub(crate) mod testing {
    use std::path::{Path, PathBuf};

    /// A directory of this test's own — the name holds a space and
    /// Japanese, as an install path may. Removed on drop.
    pub struct Scratch(pub PathBuf);

    impl Scratch {
        pub fn new(what: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("bt 導入 {what}-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
