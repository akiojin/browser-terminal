//! Staging (BT-002 FR-5, FR-6): the new version's binary is fetched into a
//! free slot — a slot the selection record names neither as `confirmed`
//! nor as `previous` — and checked against the signed manifest's size and
//! SHA-256. Anything that does not match is removed and refused.
//!
//! What staging never does: write to a slot the record names (the running
//! version and the way back stay untouched whatever happens here), copy
//! the running binary, start anything, or touch the selection record.
//!
//! A staging that is cut off leaves at most files in a free slot, which
//! nothing ever starts; the next staging clears them.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use bt_install::layout;
use bt_install::selection::{self, Selection, Slot};
use sha2::{Digest, Sha256};

use super::manifest::{hex, Artifact};

/// The directory for the updater's own files, beside the slots. (Not in
/// the config directory: a trial start must leave that byte-identical.)
pub const UPDATE_DIR: &str = "update";
pub const STAGE_LOCK: &str = "stage.lock";
/// The name a download has until it is verified.
pub const PART_SUFFIX: &str = ".part";

/// Where bytes come from. `fetch` writes the body of `url` to `out` and
/// must stop with an error rather than deliver more than `limit` bytes.
pub trait Download {
    fn fetch(&self, url: &str, limit: u64, out: &mut dyn Write) -> Result<(), String>;
}

/// A verified binary in a free slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    pub slot: Slot,
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
    /// The selection record as it was when the slot was chosen.
    pub selection: Selection,
}

#[derive(Debug)]
pub enum StageError {
    /// Another staging is running in this install.
    Busy,
    /// The selection record cannot be read: without it no slot is known
    /// to be free.
    Selection(selection::ReadError),
    /// The record names every slot (it never does; refused all the same).
    NoFreeSlot,
    Io { step: &'static str, error: io::Error },
    Download(String),
    /// Fewer or more bytes than the manifest says.
    WrongSize { expected: u64, got: u64 },
    WrongHash { expected: String, got: String },
    /// The selection record came to name the slot while it was being
    /// filled. The files are left alone: they may be someone's version now.
    SlotTaken(Slot),
    /// A test stopped the staging at this point (see [`Point`]).
    Stopped,
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StageError::Busy => f.write_str("another update is being staged"),
            StageError::Selection(e) => write!(f, "the selection record cannot be read: {e}"),
            StageError::NoFreeSlot => f.write_str("there is no free slot"),
            StageError::Io { step, error } => write!(f, "{step}: {error}"),
            StageError::Download(why) => write!(f, "the download failed: {why}"),
            StageError::WrongSize { expected, got } => write!(f, "the download is {got} bytes, the signed manifest says {expected}"),
            StageError::WrongHash { expected, got } => write!(f, "the download's SHA-256 is {got}, the signed manifest says {expected}"),
            StageError::SlotTaken(slot) => write!(f, "slot {} was selected while it was being filled", slot.name()),
            StageError::Stopped => f.write_str("stopped"),
        }
    }
}

/// Where a staging can be cut off (fault injection, BT-008 FR-16-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Point {
    /// The slot is cleared; nothing is fetched yet.
    SlotCleared,
    /// Part of the download is on disk.
    MidDownload,
    /// The whole download is on disk under its `.part` name, not checked.
    Downloaded,
    /// Checked, still under its `.part` name.
    Verified,
    /// In place under the product's name.
    InPlace,
}

/// Counts and hashes what goes through it; refuses to pass `limit`.
struct Checked<'a, W: Write> {
    out: W,
    hash: Sha256,
    written: u64,
    limit: u64,
    at: &'a dyn Fn(Point) -> bool,
    cut: bool,
}

impl<W: Write> Write for Checked<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.written + data.len() as u64 > self.limit {
            return Err(io::Error::other("more bytes than the signed manifest says"));
        }
        self.out.write_all(data)?;
        self.hash.update(data);
        let before = self.written;
        self.written += data.len() as u64;
        // (Once, when the download passes its middle.)
        if before < self.limit / 2 && self.written >= self.limit / 2 && !(self.at)(Point::MidDownload) {
            self.cut = true;
            return Err(io::Error::other("stopped"));
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Stage `artifact` from `url` into a free slot of `install`.
/// `at` is asked at every [`Point`]; `false` stops there, leaving the
/// files as they are (what a kill at that moment leaves).
pub fn stage(install: &Path, artifact: &Artifact, url: &str, download: &dyn Download, at: &dyn Fn(Point) -> bool) -> Result<Staged, StageError> {
    let io_at = |step: &'static str| move |error: io::Error| StageError::Io { step, error };
    let update_dir = install.join(UPDATE_DIR);
    fs::create_dir_all(&update_dir).map_err(io_at("creating the update directory"))?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(update_dir.join(STAGE_LOCK)).map_err(io_at("opening the staging lock"))?;
    if lock.try_lock().is_err() {
        return Err(StageError::Busy);
    }

    let selection = selection::read(install).map_err(StageError::Selection)?;
    let slot = *selection.free_slots().first().ok_or(StageError::NoFreeSlot)?;
    let path = layout::product_path(install, slot);
    let slot_dir = path.parent().expect("a product path has a slot directory").to_path_buf();
    let part = with_suffix(&path, PART_SUFFIX);

    // Whatever an earlier, unfinished staging left in this free slot goes.
    match fs::remove_dir_all(&slot_dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io_at("clearing the free slot")(e)),
        _ => {}
    }
    fs::create_dir_all(&slot_dir).map_err(io_at("creating the slot"))?;
    let stop = |point: Point| if at(point) { Ok(()) } else { Err(StageError::Stopped) };
    stop(Point::SlotCleared)?;

    // From here on a refusal removes what was fetched.
    let refuse = |error: StageError| {
        let _ = fs::remove_file(&part);
        let _ = fs::remove_file(&path);
        error
    };
    let file = fs::File::create(&part).map_err(io_at("creating the download file"))?;
    let mut checked = Checked { out: file, hash: Sha256::new(), written: 0, limit: artifact.size, at, cut: false };
    let fetched = download.fetch(url, artifact.size, &mut checked);
    if checked.cut {
        return Err(StageError::Stopped);
    }
    let Checked { out: file, hash, written, .. } = checked;
    if let Err(why) = fetched {
        return Err(refuse(StageError::Download(why)));
    }
    file.sync_all().map_err(io_at("flushing the download")).map_err(&refuse)?;
    drop(file);
    stop(Point::Downloaded)?;

    if written != artifact.size {
        return Err(refuse(StageError::WrongSize { expected: artifact.size, got: written }));
    }
    let got = hex(&hash.finalize());
    if got != artifact.sha256 {
        return Err(refuse(StageError::WrongHash { expected: artifact.sha256.clone(), got }));
    }
    stop(Point::Verified)?;

    make_executable(&part).map_err(io_at("marking the binary executable")).map_err(&refuse)?;
    fs::rename(&part, &path).map_err(io_at("putting the binary in place")).map_err(&refuse)?;
    if let Ok(dir) = fs::File::open(&slot_dir) {
        let _ = dir.sync_all();
    }
    stop(Point::InPlace)?;

    // The slot must still be free: a record that names it now belongs to
    // someone else's update.
    let now = selection::read(install).map_err(StageError::Selection)?;
    if !now.free_slots().contains(&slot) {
        return Err(StageError::SlotTaken(slot));
    }
    Ok(Staged { slot, path, size: artifact.size, sha256: artifact.sha256.clone(), selection })
}

/// Whether the file at `path` is still exactly the staged binary — asked
/// again right before it is started.
pub fn still_matches(path: &Path, size: u64, sha256: &str) -> io::Result<bool> {
    let mut file = fs::File::open(path)?;
    if file.metadata()?.len() != size {
        return Ok(false);
    }
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(hex(&hash.finalize()) == sha256)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(unix)]
fn make_executable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Downloads from memory, in small pieces; counts what was asked for.
    #[derive(Default)]
    pub struct Memory {
        pub bodies: HashMap<String, Vec<u8>>,
        pub asked: Mutex<Vec<String>>,
        /// Break the connection after this many bytes.
        pub breaks_after: Option<usize>,
    }

    impl Memory {
        pub fn with(url: &str, body: &[u8]) -> Memory {
            Memory { bodies: HashMap::from([(url.to_string(), body.to_vec())]), ..Memory::default() }
        }
    }

    impl Download for Memory {
        fn fetch(&self, url: &str, _limit: u64, out: &mut dyn Write) -> Result<(), String> {
            self.asked.lock().unwrap().push(url.to_string());
            let body = self.bodies.get(url).ok_or_else(|| format!("404 {url}"))?;
            let end = self.breaks_after.unwrap_or(body.len()).min(body.len());
            for piece in body[..end].chunks(7) {
                out.write_all(piece).map_err(|e| e.to_string())?;
            }
            if end < body.len() { Err("connection reset".into()) } else { Ok(()) }
        }
    }

    pub fn sha256_hex(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    pub fn artifact_for(body: &[u8]) -> Artifact {
        Artifact {
            name: "browser-terminal-0.5.1-x86_64-pc-windows-msvc.exe".into(),
            os: "windows".into(),
            arch: "x86_64".into(),
            target: "x86_64-pc-windows-msvc".into(),
            size: body.len() as u64,
            sha256: sha256_hex(body),
        }
    }

    /// A temporary install: slots a (confirmed) and b (previous) hold
    /// "versions"; c is free.
    pub struct Install(pub PathBuf);

    impl Install {
        pub fn new() -> Install {
            let dir = std::env::temp_dir().join(format!("bt-update-test-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            let install = Install(dir);
            for (slot, content) in [(Slot::A, "version in a"), (Slot::B, "version in b")] {
                let path = layout::product_path(&install.0, slot);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
            selection::write(&install.0, &Selection::new(Slot::A, Some(Slot::B)).unwrap()).unwrap();
            install
        }

        /// Every file below the install, relative, with its content —
        /// except the updater's lock file.
        pub fn files(&self) -> Vec<(String, Vec<u8>)> {
            fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, Vec<u8>)>) {
                for entry in fs::read_dir(dir).unwrap().flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        walk(&path, root, out);
                    } else {
                        let name = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                        out.push((name, fs::read(&path).unwrap()));
                    }
                }
            }
            let mut out = Vec::new();
            walk(&self.0, &self.0, &mut out);
            out.retain(|(name, _)| !name.ends_with(".lock"));
            out.sort();
            out
        }

        pub fn names(&self) -> Vec<String> {
            self.files().into_iter().map(|(name, _)| name).collect()
        }
    }

    impl Drop for Install {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    const URL: &str = "https://example.invalid/browser-terminal.exe";
    const PRODUCT: &str = layout::PRODUCT_FILE;

    fn body() -> Vec<u8> {
        (0..5000u32).flat_map(|n| n.to_le_bytes()).collect()
    }

    fn go(install: &Install, artifact: &Artifact, download: &Memory) -> Result<Staged, StageError> {
        stage(&install.0, artifact, URL, download, &|_| true)
    }

    /// The untouched install: both versions and the record.
    fn untouched() -> Vec<(String, Vec<u8>)> {
        vec![
            ("selection".to_string(), b"a\nb\n".to_vec()),
            (format!("slots/a/{PRODUCT}"), b"version in a".to_vec()),
            (format!("slots/b/{PRODUCT}"), b"version in b".to_vec()),
        ]
    }

    #[test]
    fn a_verified_download_lands_in_the_free_slot_and_nothing_else_changes() {
        let install = Install::new();
        let body = body();
        let staged = go(&install, &artifact_for(&body), &Memory::with(URL, &body)).unwrap();
        assert_eq!(staged.slot, Slot::C);
        assert_eq!(staged.path, layout::product_path(&install.0, Slot::C));
        assert_eq!(staged.selection, Selection::new(Slot::A, Some(Slot::B)).unwrap());
        assert_eq!((staged.size, staged.sha256.as_str()), (body.len() as u64, sha256_hex(&body).as_str()));

        let mut expected = untouched();
        expected.push((format!("slots/c/{PRODUCT}"), body.clone()));
        assert_eq!(install.files(), expected);
        assert!(still_matches(&staged.path, staged.size, &staged.sha256).unwrap());
    }

    #[test]
    fn the_free_slot_is_the_one_the_record_does_not_name() {
        for (confirmed, previous, free) in [(Slot::A, Some(Slot::B), Slot::C), (Slot::C, Some(Slot::A), Slot::B), (Slot::B, Some(Slot::C), Slot::A), (Slot::B, None, Slot::A)] {
            let install = Install::new();
            selection::write(&install.0, &Selection::new(confirmed, previous).unwrap()).unwrap();
            let before: Vec<_> = install.files().into_iter().filter(|(name, _)| !name.starts_with(&format!("slots/{}/", free.name()))).collect();
            let body = body();
            let staged = go(&install, &artifact_for(&body), &Memory::with(URL, &body)).unwrap();
            assert_eq!(staged.slot, free);
            let after: Vec<_> = install.files().into_iter().filter(|(name, _)| !name.starts_with(&format!("slots/{}/", free.name()))).collect();
            assert_eq!(after, before);
        }
    }

    /// AC-2: a download cut short, a download with other content, one
    /// that is longer, one that fails — each is refused, and nothing of it
    /// stays.
    #[test]
    fn a_download_that_does_not_match_the_manifest_is_removed_and_refused() {
        let body = body();
        let artifact = artifact_for(&body);

        let install = Install::new();
        let truncated = &body[..body.len() - 1];
        let error = go(&install, &artifact, &Memory::with(URL, truncated)).unwrap_err();
        assert!(matches!(error, StageError::WrongSize { expected, got } if expected == body.len() as u64 && got == truncated.len() as u64), "{error}");
        assert_eq!(install.files(), untouched());

        let install = Install::new();
        let mut flipped = body.clone();
        flipped[1234] ^= 1;
        let error = go(&install, &artifact, &Memory::with(URL, &flipped)).unwrap_err();
        assert!(matches!(&error, StageError::WrongHash { expected, got } if *expected == artifact.sha256 && *got == sha256_hex(&flipped)), "{error}");
        assert_eq!(install.files(), untouched());

        // One byte too many: stopped at the limit, never written out whole.
        let install = Install::new();
        let mut longer = body.clone();
        longer.push(0);
        let error = go(&install, &artifact, &Memory::with(URL, &longer)).unwrap_err();
        assert!(matches!(&error, StageError::Download(why) if why.contains("more bytes than the signed manifest says")), "{error}");
        assert_eq!(install.files(), untouched());

        let install = Install::new();
        let error = go(&install, &artifact, &Memory { breaks_after: Some(3000), ..Memory::with(URL, &body) }).unwrap_err();
        assert!(matches!(&error, StageError::Download(why) if why == "connection reset"), "{error}");
        assert_eq!(install.files(), untouched());

        let install = Install::new();
        let error = go(&install, &artifact, &Memory::default()).unwrap_err();
        assert!(matches!(&error, StageError::Download(why) if why.starts_with("404")), "{error}");
        assert_eq!(install.files(), untouched());

        // An empty answer.
        let install = Install::new();
        let error = go(&install, &artifact, &Memory::with(URL, b"")).unwrap_err();
        assert!(matches!(error, StageError::WrongSize { got: 0, .. }), "{error}");
        assert_eq!(install.files(), untouched());
    }

    /// BT-008 FR-16-1: the stager is killed while placing the candidate.
    /// Whatever the moment, the record and both named slots are as before;
    /// what is left lies in the free slot, and the next staging starts
    /// clean and succeeds.
    #[test]
    fn a_staging_cut_off_at_any_point_leaves_the_named_slots_alone_and_the_next_one_succeeds() {
        let body = body();
        let artifact = artifact_for(&body);
        let leftovers = [
            (Point::SlotCleared, vec![]),
            (Point::MidDownload, vec![format!("slots/c/{PRODUCT}.part")]),
            (Point::Downloaded, vec![format!("slots/c/{PRODUCT}.part")]),
            (Point::Verified, vec![format!("slots/c/{PRODUCT}.part")]),
            (Point::InPlace, vec![format!("slots/c/{PRODUCT}")]),
        ];
        for (point, left) in leftovers {
            let install = Install::new();
            let error = stage(&install.0, &artifact, URL, &Memory::with(URL, &body), &|at| at != point).unwrap_err();
            assert!(matches!(error, StageError::Stopped), "{point:?}: {error}");
            let named: Vec<_> = install.files().into_iter().filter(|(name, _)| !name.starts_with("slots/c/")).collect();
            assert_eq!(named, untouched(), "{point:?}");
            let in_free: Vec<String> = install.names().into_iter().filter(|name| name.starts_with("slots/c/")).collect();
            assert_eq!(in_free, left, "{point:?}");
            if point == Point::MidDownload {
                let partial = fs::read(install.0.join(&left[0])).unwrap();
                assert!(!partial.is_empty() && partial.len() < body.len(), "{}", partial.len());
            }

            let staged = go(&install, &artifact, &Memory::with(URL, &body)).unwrap();
            let mut expected = untouched();
            expected.push((format!("slots/c/{PRODUCT}"), body.clone()));
            assert_eq!(install.files(), expected, "{point:?}");
            assert_eq!(staged.slot, Slot::C);
        }
    }

    /// Leftovers of another version in the free slot (an update that was
    /// rolled back, a trial that failed) do not survive into the new one.
    #[test]
    fn the_free_slot_is_emptied_first() {
        let install = Install::new();
        let slot_c = install.0.join("slots").join("c");
        fs::create_dir_all(slot_c.join("extra")).unwrap();
        fs::write(slot_c.join(PRODUCT), "an older candidate").unwrap();
        fs::write(slot_c.join("extra").join("file"), "x").unwrap();
        let body = body();
        go(&install, &artifact_for(&body), &Memory::with(URL, &body)).unwrap();
        let mut expected = untouched();
        expected.push((format!("slots/c/{PRODUCT}"), body));
        assert_eq!(install.files(), expected);
    }

    #[test]
    fn without_a_readable_record_nothing_is_staged() {
        let body = body();
        let install = Install::new();
        fs::write(install.0.join("selection"), "a\na\n").unwrap();
        let before = install.files();
        let download = Memory::with(URL, &body);
        let error = go(&install, &artifact_for(&body), &download).unwrap_err();
        assert!(matches!(error, StageError::Selection(_)), "{error}");
        assert_eq!(install.files(), before);
        assert!(download.asked.lock().unwrap().is_empty());

        let install = Install::new();
        fs::remove_file(install.0.join("selection")).unwrap();
        let error = go(&install, &artifact_for(&body), &download).unwrap_err();
        assert!(matches!(error, StageError::Selection(_)), "{error}");
        assert!(download.asked.lock().unwrap().is_empty());
    }

    /// BT-008 FR-16-8 (in part): two stagings at once — one works, the
    /// other is told so and touches nothing.
    #[test]
    fn a_second_staging_at_the_same_time_is_refused() {
        struct Nested<'a> {
            install: &'a Install,
            inner: Memory,
            second: std::cell::RefCell<Option<StageError>>,
        }
        impl Download for Nested<'_> {
            fn fetch(&self, url: &str, limit: u64, out: &mut dyn Write) -> Result<(), String> {
                // While the first staging downloads, a second one starts.
                let body = self.inner.bodies[url].clone();
                let second = stage(&self.install.0, &artifact_for(&body), url, &Memory::with(url, &body), &|_| true).unwrap_err();
                *self.second.borrow_mut() = Some(second);
                self.inner.fetch(url, limit, out)
            }
        }
        let install = Install::new();
        let body = body();
        let download = Nested { install: &install, inner: Memory::with(URL, &body), second: Default::default() };
        let staged = stage(&install.0, &artifact_for(&body), URL, &download, &|_| true).unwrap();
        assert!(matches!(download.second.take(), Some(StageError::Busy)));
        assert!(still_matches(&staged.path, staged.size, &staged.sha256).unwrap());
    }

    /// The record came to name the slot during the download (another
    /// update committed): the staging fails and leaves the slot alone.
    #[test]
    fn a_slot_that_was_selected_meanwhile_is_not_ours() {
        struct Committing<'a>(&'a Install, Memory);
        impl Download for Committing<'_> {
            fn fetch(&self, url: &str, limit: u64, out: &mut dyn Write) -> Result<(), String> {
                selection::write(&self.0 .0, &Selection::new(Slot::C, Some(Slot::A)).unwrap()).unwrap();
                self.1.fetch(url, limit, out)
            }
        }
        let install = Install::new();
        let body = body();
        let error = stage(&install.0, &artifact_for(&body), URL, &Committing(&install, Memory::with(URL, &body)), &|_| true).unwrap_err();
        assert!(matches!(error, StageError::SlotTaken(Slot::C)), "{error}");
        assert!(layout::product_path(&install.0, Slot::C).exists());
    }

    #[test]
    fn a_staged_binary_that_changed_no_longer_matches() {
        let install = Install::new();
        let body = body();
        let staged = go(&install, &artifact_for(&body), &Memory::with(URL, &body)).unwrap();
        let mut changed = body.clone();
        changed[0] ^= 0xff;
        fs::write(&staged.path, &changed).unwrap();
        assert!(!still_matches(&staged.path, staged.size, &staged.sha256).unwrap());
        fs::write(&staged.path, &body[..10]).unwrap();
        assert!(!still_matches(&staged.path, staged.size, &staged.sha256).unwrap());
        fs::remove_file(&staged.path).unwrap();
        assert!(still_matches(&staged.path, staged.size, &staged.sha256).is_err());
    }
}
