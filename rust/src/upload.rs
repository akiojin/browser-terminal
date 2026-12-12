//! Files dropped on a tab are written into the directory its session is
//! in (BT-003 FR-75).
//!
//! A file is written to a temporary file beside its place and put there
//! when it is whole: one that stops half way leaves nothing, and a file
//! that is replaced is the old one until the new one is whole. Nothing is
//! replaced unless that was asked for.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The most bytes of one file.
pub const UPLOAD_MAX: u64 = 1024 * 1024 * 1024;
/// The most bytes of a file's name.
const NAME_MAX: usize = 255;

/// Why a file was not written.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The name is not a file's name here.
    Name,
    /// There is a file of that name, and replacing it was not asked for.
    Exists,
    /// There is a directory of that name.
    IsDirectory,
    /// The session's directory is not there.
    NoDirectory,
    /// It is more than a file may be.
    TooBig,
    Io(String),
}

impl Refusal {
    /// The word a page is told.
    pub fn word(&self) -> &'static str {
        match self {
            Refusal::Name => "name",
            Refusal::Exists => "exists",
            Refusal::IsDirectory => "directory",
            Refusal::NoDirectory => "no-directory",
            Refusal::TooBig => "too-big",
            Refusal::Io(_) => "failed",
        }
    }
}

/// Whether `name` can be the name of a file that is written: a name and
/// not a path. On Windows (`windows`) also not what Windows cannot have
/// as a name. A name is refused, never changed.
pub fn name_ok(name: &str, windows: bool) -> bool {
    if name.is_empty() || name.len() > NAME_MAX || name == "." || name == ".." {
        return false;
    }
    if name.chars().any(|c| c == '/' || c == '\\' || c.is_control()) {
        return false;
    }
    if !windows {
        return true;
    }
    if name.chars().any(|c| "<>:\"|?*".contains(c)) || name.ends_with('.') || name.ends_with(' ') {
        return false;
    }
    // (A device's name is one with any extension: "nul.tar.gz" is NUL.)
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| c.is_ascii_digit() && c != '0'));
    !device
}

/// Of `names`: those there is something of that name for in `dir`, and
/// those that cannot be names.
pub fn check(dir: &Path, names: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut there, mut none) = (Vec::new(), Vec::new());
    for name in names {
        if !name_ok(name, cfg!(windows)) {
            none.push(name.clone());
        } else if dir.join(name).symlink_metadata().is_ok() {
            there.push(name.clone());
        }
    }
    (there, none)
}

/// A file on its way into a directory.
#[derive(Debug)]
pub struct Upload {
    target: PathBuf,
    temp: PathBuf,
    file: Option<File>,
    replace: bool,
    written: u64,
    most: u64,
    /// It became more than it may be: it is not put in its place.
    over: bool,
}

/// A name for a temporary file that no other upload of this server has.
fn temp_name() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!(".bt-upload-{:x}-{:x}-{:x}", std::process::id(), now, NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

impl Upload {
    /// Begins `name` in `dir`. `replace`: a file of that name is replaced
    /// when this one is whole. `most`: the most bytes it may be.
    pub fn begin(dir: &Path, name: &str, replace: bool, most: u64) -> Result<Upload, Refusal> {
        if !name_ok(name, cfg!(windows)) {
            return Err(Refusal::Name);
        }
        if !dir.is_dir() {
            return Err(Refusal::NoDirectory);
        }
        let target = dir.join(name);
        match target.symlink_metadata() {
            Ok(there) if there.is_dir() => return Err(Refusal::IsDirectory),
            Ok(_) if !replace => return Err(Refusal::Exists),
            _ => {}
        }
        let temp = dir.join(temp_name());
        let file = fs::OpenOptions::new().write(true).create_new(true).open(&temp).map_err(|e| Refusal::Io(e.to_string()))?;
        Ok(Upload { target, temp, file: Some(file), replace, written: 0, most, over: false })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Refusal> {
        if self.over || self.written + bytes.len() as u64 > self.most {
            self.over = true;
            self.discard();
            return Err(Refusal::TooBig);
        }
        let Some(file) = self.file.as_mut() else { return Err(Refusal::Io("the file is closed".into())) };
        if let Err(e) = file.write_all(bytes) {
            self.discard();
            return Err(Refusal::Io(e.to_string()));
        }
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// The file is whole: it is put in its place. The bytes it has.
    pub fn finish(mut self) -> Result<u64, Refusal> {
        if self.over {
            return Err(Refusal::TooBig);
        }
        let Some(file) = self.file.take() else { return Err(Refusal::Io("the file is closed".into())) };
        let closed = file.sync_all();
        drop(file); // (closed before it is moved: Windows moves no open file)
        let placed = closed.map_err(|e| Refusal::Io(e.to_string())).and_then(|()| self.place());
        self.discard();
        placed.map(|()| self.written)
    }

    fn place(&self) -> Result<(), Refusal> {
        let failed = |e: io::Error| Refusal::Io(e.to_string());
        if self.replace {
            return fs::rename(&self.temp, &self.target).map_err(failed);
        }
        // Not over a file that came meanwhile: a second name for the
        // temporary file is made only where there is none.
        match fs::hard_link(&self.temp, &self.target) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(Refusal::Exists),
            // (A file system without such names.)
            Err(_) => place_without_links(&self.temp, &self.target),
        }
    }

    /// The temporary file goes (if it is still there).
    fn discard(&mut self) {
        self.file = None;
        if !self.temp.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.temp);
            self.temp = PathBuf::new();
        }
    }
}

/// `temp` is put at `target` where no second name can be made for a
/// file (a file system without hard links), and still never over a file
/// that is there: the name is taken first — made new, which only one can
/// do — and the file is then moved onto the name it took. (Looking
/// whether the name is free and moving afterwards are two steps: a file
/// that came between them would be replaced.)
fn place_without_links(temp: &Path, target: &Path) -> Result<(), Refusal> {
    match fs::OpenOptions::new().write(true).create_new(true).open(target) {
        Ok(taken) => drop(taken),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(Refusal::Exists),
        // (A directory of that name, on Windows: "access denied".)
        Err(_) if target.symlink_metadata().is_ok() => return Err(Refusal::Exists),
        Err(e) => return Err(Refusal::Io(e.to_string())),
    }
    fs::rename(temp, target).map_err(|e| {
        let _ = fs::remove_file(target); // (the empty file that took the name)
        Refusal::Io(e.to_string())
    })
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.discard();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bt-upload-test-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// What is in `dir`, by name.
    fn listed(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_name_is_a_files_name_and_not_a_path() {
        for name in ["a.txt", "日本語 ファイル.png", ".env", "a b", "a..b", "-rf", &"x".repeat(255)] {
            assert!(name_ok(name, false) && name_ok(name, true), "{name:?}");
        }
        for name in ["", ".", "..", "a/b", "/a", "a\\b", "..\\a", "a\0b", "a\nb", "a\x7fb", &"x".repeat(256), &"あ".repeat(86)] {
            assert!(!name_ok(name, false) && !name_ok(name, true), "{name:?}");
        }
        // What Windows cannot have as a name is one elsewhere.
        for name in ["a:b", "a:$DATA", "CON", "con.txt", "NUL", "nul.tar.gz", "COM1.log", "LPT9", "a.", "a ", "a<b", "a>b", "a|b", "a?b", "a*b", "a\"b"] {
            assert!(!name_ok(name, true), "{name:?} on Windows");
            assert!(name_ok(name, false), "{name:?} elsewhere");
        }
        for name in ["CONSOLE", "COM10", "icon", "a.CON"] {
            assert!(name_ok(name, true), "{name:?} on Windows");
        }
    }

    #[test]
    fn a_file_is_written_whole_and_leaves_nothing_else() {
        let dir = dir("whole");
        let mut upload = Upload::begin(&dir, "a.bin", false, 100).unwrap();
        upload.write(b"hello ").unwrap();
        assert!(!dir.join("a.bin").exists(), "not there before it is whole");
        upload.write(b"world").unwrap();
        assert_eq!(upload.finish(), Ok(11));
        assert_eq!(fs::read(dir.join("a.bin")).unwrap(), b"hello world");
        assert_eq!(listed(&dir), ["a.bin"]);
        // An empty file is a file.
        assert_eq!(Upload::begin(&dir, "empty", false, 100).unwrap().finish(), Ok(0));
        assert_eq!(fs::read(dir.join("empty")).unwrap(), b"");
    }

    #[test]
    fn a_file_that_is_there_is_replaced_only_when_asked_and_only_by_a_whole_one() {
        let dir = dir("replace");
        fs::write(dir.join("a.txt"), "old").unwrap();
        assert_eq!(Upload::begin(&dir, "a.txt", false, 100).unwrap_err(), Refusal::Exists);
        assert_eq!((fs::read_to_string(dir.join("a.txt")).unwrap(), listed(&dir)), ("old".to_string(), vec!["a.txt".to_string()]));
        let mut upload = Upload::begin(&dir, "a.txt", true, 100).unwrap();
        upload.write(b"new one").unwrap();
        assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "old", "the old one until the new one is whole");
        assert_eq!(upload.finish(), Ok(7));
        assert_eq!((fs::read_to_string(dir.join("a.txt")).unwrap(), listed(&dir)), ("new one".to_string(), vec!["a.txt".to_string()]));
        // One that stops half way: the old one stays, and nothing else.
        let mut upload = Upload::begin(&dir, "a.txt", true, 100).unwrap();
        upload.write(b"half").unwrap();
        drop(upload);
        assert_eq!((fs::read_to_string(dir.join("a.txt")).unwrap(), listed(&dir)), ("new one".to_string(), vec!["a.txt".to_string()]));
    }

    #[test]
    fn what_cannot_be_written_is_refused_and_leaves_nothing() {
        let dir = dir("refused");
        // More than it may be.
        let mut upload = Upload::begin(&dir, "big", false, 10).unwrap();
        upload.write(b"123456").unwrap();
        assert_eq!(upload.write(b"78901"), Err(Refusal::TooBig));
        assert_eq!(upload.finish(), Err(Refusal::TooBig), "once refused, it is not put there");
        assert!(listed(&dir).is_empty());
        // (Exactly as much as it may be is written.)
        let mut upload = Upload::begin(&dir, "fits", false, 10).unwrap();
        upload.write(b"1234567890").unwrap();
        assert_eq!(upload.finish(), Ok(10));
        // A name that is none; a directory of that name; a directory that is not there.
        assert_eq!(Upload::begin(&dir, "../up", true, 10).unwrap_err(), Refusal::Name);
        fs::create_dir(dir.join("sub")).unwrap();
        assert_eq!(Upload::begin(&dir, "sub", true, 10).unwrap_err(), Refusal::IsDirectory);
        assert_eq!(Upload::begin(&dir.join("gone"), "a", false, 10).unwrap_err(), Refusal::NoDirectory);
        assert_eq!(Upload::begin(&dir.join("fits"), "a", false, 10).unwrap_err(), Refusal::NoDirectory, "a file is no directory");
        // A file of that name that came while this one was on its way is not replaced.
        let mut upload = Upload::begin(&dir, "late", false, 10).unwrap();
        upload.write(b"mine").unwrap();
        fs::write(dir.join("late"), "theirs").unwrap();
        assert_eq!(upload.finish(), Err(Refusal::Exists));
        assert_eq!(fs::read_to_string(dir.join("late")).unwrap(), "theirs");
        assert_eq!(listed(&dir), ["fits", "late", "sub"]);
    }

    #[test]
    fn the_names_that_are_there_and_those_that_are_none_are_told_before_anything_is_sent() {
        let dir = dir("check");
        fs::write(dir.join("a.txt"), "x").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        let names: Vec<String> = ["a.txt", "b.txt", "sub", "x/y", ""].iter().map(|s| s.to_string()).collect();
        assert_eq!(check(&dir, &names), (vec!["a.txt".to_string(), "sub".to_string()], vec!["x/y".to_string(), String::new()]));
    }

    #[test]
    fn where_a_second_name_cannot_be_made_a_file_that_is_there_is_still_not_replaced() {
        // (PR #228, review.) The way a file is put in its place on a file
        // system without hard links: the name is taken first — only if it
        // is free — and the file is moved onto the name it took.
        let dir = dir("nolinks");
        let (temp, target) = (dir.join("coming.tmp"), dir.join("a.txt"));
        fs::write(&temp, "new").unwrap();
        fs::write(&target, "old").unwrap();
        assert_eq!(place_without_links(&temp, &target), Err(Refusal::Exists));
        assert_eq!((fs::read_to_string(&target).unwrap(), fs::read_to_string(&temp).unwrap()), ("old".to_string(), "new".to_string()));
        // Free: it is there, whole, and the temporary file is gone.
        fs::remove_file(&target).unwrap();
        assert_eq!(place_without_links(&temp, &target), Ok(()));
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(listed(&dir), ["a.txt"]);
        // A directory of that name is no free name either.
        fs::write(&temp, "new").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        assert_eq!(place_without_links(&temp, &dir.join("sub")), Err(Refusal::Exists));
        let _ = fs::remove_dir_all(&dir);
    }

}
