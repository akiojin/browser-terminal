//! Whether new terminals are kept (BT-001 FR-16). What an earlier host has
//! left is gone on with in any case (BT-003 FR-86).
//!
//! The version before this one can come back: by a rollback, or because the
//! launcher finds that this one does not start. If it knows nothing of kept
//! terminals it starts every shell a second time. So it is asked, in the file
//! that would be started, and its version number says nothing.
use crate::install::{self, LaunchInfo};
use crate::installer::progress::{self, Reached};
use bt_install::layout;
use bt_install::selection::{self, Selection};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use std::{fs, io};

/// It starts nothing and answers at once.
const ANSWERS: Duration = Duration::from_secs(5);

/// For one host. Asked again when the record names other versions.
#[derive(Default)]
pub struct Rollout {
    /// Held while the other version is asked. Who only wants to know what was
    /// found ([`Rollout::starts`]) does not wait for that.
    asking: Mutex<()>,
    /// With whether the switch from the Node version was under way.
    found: Mutex<Option<(Selection, bool, Result<(), String>)>>,
}

impl Rollout {
    pub fn may_start(&self) -> Result<(), String> {
        let (root, own) = install::current_install().ok_or("it is not installed")?;
        let _asking = self.asking.lock().unwrap();
        let selection = selection::read(&root).map_err(|e| {
            let why = format!("the versions installed cannot be told ({e})");
            if self.found.lock().unwrap().take().is_some() {
                crate::log_info!("terminals: new ones end with bt: {why}");
            }
            why
        })?;
        let switching = switching(&root);
        if let Some((of, then, answer)) = &*self.found.lock().unwrap() {
            if (of, *then) == (&selection, switching.is_err()) {
                return answer.clone();
            }
        }
        let answer = match selection.confirmed() == own {
            true => switching.clone().and_then(|()| conditions(&root, &selection)),
            false => Err("another version is the confirmed one".to_string()),
        };
        match &answer {
            Ok(()) => crate::log_info!("terminals: new ones are kept, and go on while bt restarts"),
            Err(why) => crate::log_info!("terminals: new ones end with bt: {why}"),
        }
        *self.found.lock().unwrap() = Some((selection, switching.is_err(), answer.clone()));
        answer
    }

    /// As it was found last.
    pub fn starts(&self) -> bool {
        matches!(&*self.found.lock().unwrap(), Some((_, _, Ok(()))))
    }
}

/// Until the switch from the Node version is through, the installer can go back
/// (BT-007 FR-11): it ends this server, and with it all that it has started.
fn switching(root: &Path) -> Result<(), String> {
    match progress::read(root) {
        Ok(Some(record)) if record.reached != Reached::Done => Err("the switch from the Node version is not through yet".to_string()),
        Ok(_) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

fn conditions(root: &Path, selection: &Selection) -> Result<(), String> {
    // Only a debug build can be told to: the other way stays, and is tested.
    if cfg!(debug_assertions) && std::env::var_os("BT_DEBUG_KEEP_TERMINALS").is_some_and(|v| v == "0") {
        return Err("a test has said so".to_string());
    }
    // The acceptance was made with the ways to start bt that people have.
    if !super::asked_for() && LaunchInfo::from_env().is_none() {
        return Err("bt was not started by its own entry".to_string());
    }
    let Some(previous) = selection.previous() else {
        return Ok(());
    };
    waits(&layout::product_path(root, previous))
        .map_err(|why| format!("the version before this one could come back, and {why}"))
}

/// Whether the product in this file looks for kept terminals before it
/// restores anything.
fn waits(product: &Path) -> Result<(), String> {
    let cannot = |e: io::Error| format!("cannot be asked ({e})");
    let before = digest(product).map_err(cannot)?;
    let report =
        install::ask_product(product, ANSWERS).map_err(|why| format!("does not answer ({why})"))?;
    if digest(product).map_err(cannot)? != before {
        return Err("was replaced meanwhile".to_string());
    }
    match report.waits_for_kept {
        true => Ok(()),
        false => Err("would start every shell a second time".to_string()),
    }
}

fn digest(path: &Path) -> io::Result<[u8; 32]> {
    let mut digest = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut digest)?;
    Ok(digest.finalize().into())
}
