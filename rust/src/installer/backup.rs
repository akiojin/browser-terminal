//! A copy of the store outside the config directory (BT-007 FR-10, 3;
//! FR-18; FR-21): every file of it, as it is, before the Node version is
//! stopped, before going back to it, and before another version of this
//! product takes over.
//!
//! The store is `sessions.json` and its `.bak` (format 1: what the Node
//! version writes, and what this product started from) and, since BT-003
//! version 10, `sessions.index.json`, its `.bak` and the files of
//! `history/`. A copy without the index and the histories would hold the
//! sessions as they were when this product first started here, and none
//! of what was saved since.
//!
//! The copy goes into a directory of its own that this call creates: an
//! earlier copy is never written over, and nothing is written into the
//! config directory (FR-17).

use crate::{split, store};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum BackupError {
    /// The place for the copy is the config directory or below it.
    InsideConfigDir(PathBuf),
    /// The place for the copy is there already and holds something.
    Occupied(PathBuf),
    Io { what: &'static str, path: PathBuf, error: io::Error },
    /// The copy does not read back as the original — the original was
    /// written meanwhile, or the copy went wrong.
    Differs(PathBuf),
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackupError::InsideConfigDir(path) => write!(f, "{} is inside the config directory; the copy has to be kept outside of it", path.display()),
            BackupError::Occupied(path) => write!(f, "{} exists and is not empty; an earlier copy is not written over", path.display()),
            BackupError::Io { what, path, error } => write!(f, "{what} {}: {error}", path.display()),
            BackupError::Differs(path) => write!(f, "the copy {} is not what the store holds (was the store written meanwhile?)", path.display()),
        }
    }
}

/// What was copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    pub dir: PathBuf,
    /// The copies, by their path in `dir` (`/` between the parts). Empty:
    /// there was no store to copy.
    pub files: Vec<String>,
}

impl Backup {
    /// What was copied, in a line: the files by name, the histories by
    /// their number (there is one for every session, open or past).
    pub fn summary(&self) -> String {
        let (histories, others): (Vec<&String>, Vec<&String>) = self.files.iter().partition(|name| name.contains('/'));
        let mut parts: Vec<String> = others.into_iter().cloned().collect();
        if !histories.is_empty() {
            parts.push(format!("{} history file(s)", histories.len()));
        }
        parts.join(", ")
    }
}

/// `path` with everything that exists of it resolved (links, case, short
/// names) and its `..` taken out, so that two spellings of one place
/// compare equal — also where the place, or a directory on the way to it,
/// does not exist yet.
fn resolved(path: &Path) -> io::Result<PathBuf> {
    use std::path::Component;
    let mut real = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        match component {
            Component::ParentDir => {
                real.pop();
            }
            Component::CurDir => {}
            Component::Normal(name) => {
                real.push(name);
                // As far as it exists, the system says what it really is.
                if let Ok(found) = fs::canonicalize(&real) {
                    real = found;
                }
            }
            root => real.push(root),
        }
    }
    Ok(real)
}

fn same_bytes(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (fs::File::open(a)?, fs::File::open(b)?);
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut x, mut y) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(b.read(&mut y)? == 0);
        }
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

/// The files of the store of `config_dir` that are there: each with its
/// name in a copy (`/` between the parts). Of `history/` the files in it
/// — a directory or a link there is not a history, and is not followed.
fn store_files(config_dir: &Path) -> io::Result<Vec<(PathBuf, String)>> {
    let store = store::store_path(config_dir);
    let mut files = Vec::new();
    for original in [store.clone(), store::backup_path(&store), split::index_path(&store), split::index_backup_path(&store)] {
        if original.is_file() {
            let name = original.file_name().expect("the store has a name").to_string_lossy().into_owned();
            files.push((original, name));
        }
    }
    let history = split::history_dir(&store);
    let entries = match fs::read_dir(&history) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(files),
        Err(e) => return Err(e),
    };
    let dir = history.file_name().expect("the history directory has a name").to_string_lossy().into_owned();
    let mut histories = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            histories.push((entry.path(), format!("{dir}/{}", entry.file_name().to_string_lossy())));
        }
    }
    histories.sort();
    files.extend(histories);
    Ok(files)
}

/// The stamp of the store of `config_dir` — what [`super::quiet`] waits
/// on: when any file of it was last written, and how long they are
/// together. `None` in it: there is no store. A save of the split layout
/// may write nothing but a history file; one that is replaced, added or
/// removed changes the length, the time, or both.
pub fn stamp(config_dir: &Path) -> io::Result<super::quiet::Stamp> {
    let mut seen: Option<(std::time::SystemTime, u64)> = None;
    for (file, _) in store_files(config_dir)? {
        let meta = match fs::metadata(&file) {
            Ok(meta) => meta,
            // (Gone between the listing and here: the next look differs.)
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let (written, len) = (meta.modified()?, meta.len());
        seen = Some(match seen {
            Some((latest, total)) => (latest.max(written), total + len),
            None => (written, len),
        });
    }
    Ok(super::quiet::Stamp(seen))
}

/// Copy the store of `config_dir` — every file of it — into the new
/// directory `into`. Each copy is flushed and read back against its
/// original.
pub fn take(config_dir: &Path, into: &Path) -> Result<Backup, BackupError> {
    let io = |what: &'static str, path: &Path| {
        let path = path.to_path_buf();
        move |error| BackupError::Io { what, path, error }
    };
    let config_real = resolved(config_dir).map_err(io("cannot resolve", config_dir))?;
    let into_real = resolved(into).map_err(io("cannot resolve", into))?;
    if into_real.starts_with(&config_real) {
        return Err(BackupError::InsideConfigDir(into.to_path_buf()));
    }
    match fs::read_dir(into) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(BackupError::Occupied(into.to_path_buf()));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(into).map_err(io("cannot create", into))?,
        Err(e) => return Err(io("cannot look into", into)(e)),
    }

    let mut files = Vec::new();
    for (original, name) in store_files(config_dir).map_err(io("cannot look into the store of", config_dir))? {
        let copy = name.split('/').fold(into.to_path_buf(), |path, part| path.join(part));
        if let Some(parent) = copy.parent() {
            fs::create_dir_all(parent).map_err(io("cannot create", parent))?;
        }
        fs::copy(&original, &copy).map_err(io("cannot copy", &original))?;
        // (Flushing takes a handle that may write.)
        fs::OpenOptions::new().write(true).open(&copy).and_then(|file| file.sync_all()).map_err(io("cannot flush", &copy))?;
        if !same_bytes(&original, &copy).map_err(io("cannot read back", &copy))? {
            return Err(BackupError::Differs(copy));
        }
        files.push(name);
    }
    Ok(Backup { dir: into.to_path_buf(), files })
}

#[cfg(test)]
mod tests {
    use super::super::testing::Scratch;
    use super::*;

    fn config_with_store(root: &Path) -> PathBuf {
        let config = root.join("設定 dir");
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("config.toml"), "port = 1\n").unwrap();
        fs::write(config.join("sessions.json"), br#"{"version":1,"sessions":[{"id":"s1"}]}"#).unwrap();
        fs::write(config.join("sessions.json.bak"), br#"{"version":1,"sessions":[]}"#).unwrap();
        config
    }

    fn listing(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut found: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| (entry.file_name().to_string_lossy().into_owned(), fs::read(entry.path()).unwrap_or_default()))
            .collect();
        found.sort();
        found
    }

    #[test]
    fn the_store_and_its_bak_are_copied_byte_for_byte_and_nothing_else_is() {
        let root = Scratch::new("backup");
        let config = config_with_store(root.path());
        let before = listing(&config);
        let into = root.path().join("控え").join("before-stop");

        let backup = take(&config, &into).unwrap();
        assert_eq!(backup.files, ["sessions.json", "sessions.json.bak"]);
        assert_eq!(
            listing(&into),
            [
                ("sessions.json".to_string(), fs::read(config.join("sessions.json")).unwrap()),
                ("sessions.json.bak".to_string(), fs::read(config.join("sessions.json.bak")).unwrap()),
            ]
        );
        assert_eq!(listing(&config), before, "the config directory is as it was");
    }

    /// A config directory whose store was written by the product in the
    /// split layout (BT-003 FR-43), after it started from a `sessions.json`
    /// of format 1: two open tabs, one past session, saved twice (so that
    /// the index has a `.bak` and one history was appended to).
    fn config_with_split_store(root: &Path) -> PathBuf {
        use crate::split::{OpenSave, Snapshot, V1Stamp, Writer};
        use std::sync::atomic::AtomicU64;
        use std::sync::Arc;
        let config = root.join("設定 split");
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("config.toml"), "port = 1\n").unwrap();
        let one = br#"{"version":1,"sessions":[],"past_sessions":[]}"#;
        fs::write(config.join("sessions.json"), one).unwrap();
        let stamp = V1Stamp::of(one, &fs::metadata(config.join("sessions.json")).unwrap());
        let open = |id: &str, from: u64, bytes: &[u8]| OpenSave { binding: None, profile: None, pinned: false, color: None, untouched: false,
            id: id.into(),
            name: format!("tab {id}"),
            user_name: None,
            subtitle: None,
            lock: None,
            cwd: String::new(),
            created_at: "2026-12-05T09:00:00.000+09:00".into(),
            alive: true,
            start: 0,
            from,
            bytes: bytes.to_vec(),
            alt_entry: None,
            held_end: None,
            marks: Vec::new(),
            adopt: None,
        };
        let past = Arc::new(store::PastRecord { binding: None, profile: None,
            id: "cccc3333".into(),
            name: "closed".into(),
            user_name: None,
            subtitle: None,
            lock: None,
            cwd: String::new(),
            created_at: "2026-12-04T09:00:00.000+09:00".into(),
            last_active_at: None,
            closed_at: "2026-12-05T10:00:00.000+09:00".into(),
            scrollback: b"PS> closed long ago\r\n".to_vec(),
            on_disk: None,
            closed: None,
        });
        let mut writer = Writer::new(&store::store_path(&config), Some(stamp), Arc::new(AtomicU64::new(0)));
        writer.save(&Snapshot { groups: vec![], open: vec![open("aaaa1111", 0, b"PS> one\r\n"), open("bbbb2222", 0, b"\x1b[?1049hfull screen")], past: vec![past.clone()], ..Default::default() }).unwrap();
        writer.save(&Snapshot { groups: vec![], open: vec![open("aaaa1111", 9, b"PS> two\r\n"), open("bbbb2222", 20, b"")], past: vec![past], ..Default::default() }).unwrap();
        config
    }

    /// Every file below `dir`, by its path from there (`/` between the
    /// parts), with its bytes.
    fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
        fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, Vec<u8>)>) {
            for entry in fs::read_dir(dir).unwrap().map(|entry| entry.unwrap()) {
                let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
                if entry.path().is_dir() {
                    walk(&entry.path(), &format!("{name}/"), out);
                } else {
                    out.push((name, fs::read(entry.path()).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, "", &mut out);
        out.sort();
        out
    }

    /// BT-007 FR-10, FR-18, FR-21 with BT-003 FR-43: the store is the
    /// index, its `.bak` and the history files as well. All of it is in
    /// the copy — and the copy, put where a store goes, is read as the
    /// sessions and histories the store held.
    #[test]
    fn the_index_and_the_histories_are_copied_and_the_copy_restores_the_sessions() {
        let root = Scratch::new("backup-split");
        let config = config_with_split_store(root.path());
        let before = tree(&config);
        let held = store::read_store(&store::store_path(&config));
        assert_eq!(held.plan.sessions.len(), 2);
        let into = root.path().join("控え").join("before-upgrade");

        let backup = take(&config, &into).unwrap();
        assert_eq!(
            backup.files,
            ["sessions.json", "sessions.index.json", "sessions.index.json.bak", "history/open-aaaa1111.log", "history/open-bbbb2222.log", "history/past-cccc3333.log"]
        );
        // Byte for byte what the config directory holds of the store —
        // and nothing else of it (the config is not a part of the store).
        let store_files: Vec<_> = before.iter().filter(|(name, _)| name != "config.toml").cloned().collect();
        assert_eq!(tree(&into), store_files);
        assert_eq!(tree(&config), before, "the config directory is as it was");

        // Put back: the files of the copy, in a config directory that has
        // no store. What is read there is what the store held.
        let restored = root.path().join("戻した先");
        for (name, bytes) in tree(&into) {
            let path = restored.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let read = store::read_store(&store::store_path(&restored));
        assert!(read.failure.is_none() && read.problems.is_empty(), "{:?} {:?}", read.failure, read.problems);
        assert_eq!(read.layout, store::Layout::Split, "the copy was read as a store of format 1");
        let history = |reading: &store::StoreReading| reading.plan.sessions.iter().map(|s| (s.id.clone(), s.name.clone(), s.scrollback.clone())).collect::<Vec<_>>();
        assert_eq!(history(&read), history(&held));
        assert_eq!(history(&read)[0].2, b"PS> one\r\nPS> two\r\n");
        assert_eq!(read.plan.past.iter().map(|p| (p.id.clone(), p.history().unwrap())).collect::<Vec<_>>(), [("cccc3333".to_string(), b"PS> closed long ago\r\n".to_vec())]);
    }

    /// A history file that is not one of a session's (`history/` holds
    /// nothing else, but anything may be put there) is not followed out of
    /// the config directory, and a directory there is not copied.
    #[test]
    fn of_history_only_the_files_in_it_are_copied() {
        let root = Scratch::new("backup-history");
        let config = config_with_split_store(root.path());
        fs::create_dir(config.join("history").join("a directory")).unwrap();
        fs::write(config.join("history").join("a directory").join("inside"), b"x").unwrap();
        let backup = take(&config, &root.path().join("copy")).unwrap();
        assert_eq!(backup.files.iter().filter(|name| name.starts_with("history/")).count(), 3, "{:?}", backup.files);
        assert!(!root.path().join("copy").join("history").join("a directory").exists());
    }

    /// The stamp the installer waits on (FR-10, 2) is of the whole store:
    /// a save that only appends to a history file changes it.
    #[test]
    fn the_stamp_of_the_store_changes_with_any_file_of_it() {
        let root = Scratch::new("backup-stamp");
        let config = config_with_split_store(root.path());
        let first = stamp(&config).unwrap();
        assert_eq!(stamp(&config).unwrap(), first);
        let mut file = fs::OpenOptions::new().append(true).open(config.join("history").join("open-aaaa1111.log")).unwrap();
        std::io::Write::write_all(&mut file, b"more").unwrap();
        drop(file);
        let second = stamp(&config).unwrap();
        assert_ne!(second, first, "an append to a history file was not seen");
        fs::remove_file(config.join("history").join("past-cccc3333.log")).unwrap();
        assert_ne!(stamp(&config).unwrap(), second, "a history file that went away was not seen");
        // No store at all: a stamp as well, and the same one each time.
        let empty = root.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(stamp(&empty).unwrap(), stamp(&empty).unwrap());
        assert_eq!(stamp(&empty).unwrap(), crate::installer::quiet::Stamp(None));
    }

    /// How long the copy of a large store takes, and how much it holds
    /// (Issue #124). Not a check: it prints. `BT_BACKUP_MB` is the size of
    /// the histories (100 by default), in eight open tabs — one holding
    /// nine tenths of it — and 400 past sessions.
    #[test]
    #[ignore = "a measurement: cargo test --release --lib -- --ignored the_copy_of_a_large_store --nocapture"]
    fn the_copy_of_a_large_store() {
        use crate::split::{OpenSave, Snapshot, Writer};
        use std::sync::atomic::AtomicU64;
        use std::sync::Arc;
        use std::time::Instant;
        let mb: usize = std::env::var("BT_BACKUP_MB").ok().and_then(|mb| mb.parse().ok()).unwrap_or(100);
        let root = Scratch::new("backup-large");
        let config = root.path().join("config");
        fs::create_dir_all(&config).unwrap();
        let total = mb * 1024 * 1024;
        let line = b"PS> a line of output that is about as long as lines are, and no longer\r\n";
        let filled = |len: usize| line.iter().copied().cycle().take(len).collect::<Vec<u8>>();
        let open = |i: usize, len: usize| OpenSave { binding: None, profile: None, pinned: false, color: None, untouched: false,
            id: format!("open{i:04}"),
            name: format!("tab {i}"),
            user_name: None,
            subtitle: None,
            lock: None,
            cwd: String::new(),
            created_at: String::new(),
            alive: true,
            start: 0,
            from: 0,
            bytes: filled(len),
            alt_entry: None,
            held_end: None,
            marks: Vec::new(),
            adopt: None,
        };
        let past = |i: usize, len: usize| {
            Arc::new(store::PastRecord { binding: None, profile: None,
                id: format!("past{i:04}"),
                name: format!("closed {i}"),
                user_name: None,
                subtitle: None,
                lock: None,
                cwd: String::new(),
                created_at: String::new(),
                last_active_at: None,
                closed_at: "2026-12-05T10:00:00.000+09:00".into(),
                scrollback: filled(len),
                on_disk: None,
                closed: None,
            })
        };
        let small = total / 10 / 407;
        let snapshot = Snapshot {
            groups: vec![],
            open: (0..8).map(|i| open(i, if i == 0 { total - total / 10 } else { small })).collect(),
            past: (0..400).map(|i| past(i, small)).collect(),
            ..Default::default()
        };
        let mut writer = Writer::new(&store::store_path(&config), None, Arc::new(AtomicU64::new(0)));
        writer.save(&snapshot).unwrap();
        writer.save(&Snapshot { groups: vec![], open: snapshot.open.iter().map(|o| OpenSave { from: o.bytes.len() as u64, bytes: Vec::new(), ..o.clone() }).collect(), past: snapshot.past.clone(), ..Default::default() }).unwrap();
        drop(snapshot);

        let size = |dir: &Path| tree(dir).iter().map(|(_, bytes)| bytes.len() as u64).sum::<u64>();
        let stamped = Instant::now();
        let first = stamp(&config).unwrap();
        let stamp_ms = stamped.elapsed().as_secs_f64() * 1000.0;
        let mut runs = Vec::new();
        for run in 0..3 {
            let into = root.path().join(format!("copy-{run}"));
            let started = Instant::now();
            let backup = take(&config, &into).unwrap();
            runs.push(started.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(backup.files.len(), 2 + 408);
            assert_eq!(size(&into), size(&config));
        }
        assert_eq!(stamp(&config).unwrap(), first);
        println!(
            "the copy of a store of {mb} MB of history (8 open tabs, 400 past sessions, {} files, {:.1} MB): {:.0} / {:.0} / {:.0} ms; one look at its stamp: {stamp_ms:.1} ms; the copy holds {:.1} MB",
            2 + 408,
            size(&config) as f64 / 1048576.0,
            runs[0],
            runs[1],
            runs[2],
            size(&root.path().join("copy-0")) as f64 / 1048576.0
        );
    }

    #[test]
    fn a_store_without_bak_and_no_store_at_all_are_both_fine() {
        let root = Scratch::new("backup-partial");
        let config = config_with_store(root.path());
        fs::remove_file(config.join("sessions.json.bak")).unwrap();
        assert_eq!(take(&config, &root.path().join("one")).unwrap().files, ["sessions.json"]);
        fs::remove_file(config.join("sessions.json")).unwrap();
        let none = take(&config, &root.path().join("none")).unwrap();
        assert!(none.files.is_empty());
        assert!(listing(&none.dir).is_empty());
    }

    #[test]
    fn a_place_inside_the_config_directory_is_refused_however_it_is_spelled() {
        let root = Scratch::new("backup-inside");
        let config = config_with_store(root.path());
        let before = listing(&config);
        for inside in [config.clone(), config.join("backup"), config.join("a").join("..").join("b"), root.path().join("x").join("..").join("設定 dir").join("c")] {
            let refused = take(&config, &inside).unwrap_err();
            assert!(matches!(refused, BackupError::InsideConfigDir(_)), "{inside:?}: {refused}");
        }
        assert_eq!(listing(&config), before);
        // A sibling whose name merely begins like the config directory's is outside.
        take(&config, &root.path().join("設定 dir 2")).unwrap();
    }

    /// A link into the config directory is the config directory.
    #[cfg(unix)]
    #[test]
    fn a_link_into_the_config_directory_is_refused() {
        let root = Scratch::new("backup-link");
        let config = config_with_store(root.path());
        let link = root.path().join("elsewhere");
        std::os::unix::fs::symlink(&config, &link).unwrap();
        let refused = take(&config, &link.join("copy")).unwrap_err();
        assert!(matches!(refused, BackupError::InsideConfigDir(_)), "{refused}");
    }

    #[test]
    fn an_earlier_copy_is_never_written_over() {
        let root = Scratch::new("backup-twice");
        let config = config_with_store(root.path());
        let into = root.path().join("keep");
        take(&config, &into).unwrap();
        let first = listing(&into);
        fs::write(config.join("sessions.json"), b"{\"version\":1,\"sessions\":[],\"later\":true}").unwrap();
        let refused = take(&config, &into).unwrap_err();
        assert!(matches!(refused, BackupError::Occupied(_)), "{refused}");
        assert_eq!(listing(&into), first);
        // An empty directory that is already there is taken.
        let empty = root.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(take(&config, &empty).unwrap().files.len(), 2);
    }
}
