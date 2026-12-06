//! Start at login (BT-005 FR-8 – FR-11).
//!
//! The registration names the install's fixed entry and nothing else:
//! on Windows the `Run` key of the user holds the path of `btw.exe`, the
//! launcher of the GUI subsystem — no script, no script host, no helper
//! (NFR-1). The entry never moves and starts whatever version the install
//! has selected, so an update has no reason to touch the registration,
//! and does not (FR-8, AC-4): this module is called by the `autostart`
//! command and by the tray's "Start at login", by nothing else. A
//! candidate on trial calls neither (FR-11).
//!
//! Other systems: not implemented yet (the platform order is Windows
//! first); every call says so.

use std::path::{Path, PathBuf};

/// The value's name under the `Run` key — the one the Node version used,
/// so that there is one registration at any time, never two.
pub const VALUE_NAME: &str = "browser-terminal";
/// The user's `Run` key, under `HKEY_CURRENT_USER`.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Where the registration lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The key under `HKEY_CURRENT_USER`.
    pub key: String,
    pub value: String,
}

impl Place {
    /// The real one. A debug build can be pointed elsewhere
    /// (`BT_DEBUG_AUTOSTART_KEY`), so that tests never touch the key the
    /// system reads at login.
    pub fn for_this_build() -> Place {
        let key = std::env::var("BT_DEBUG_AUTOSTART_KEY").ok().filter(|key| cfg!(debug_assertions) && !key.is_empty());
        Place { key: key.unwrap_or_else(|| RUN_KEY.to_string()), value: VALUE_NAME.to_string() }
    }
}

/// What is registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Nothing.
    Off,
    /// This install's entry.
    On,
    /// Something else under the same name (another install, or the Node
    /// version's script): this install does not start at login.
    Other(String),
}

impl Status {
    /// As the command line prints it.
    pub fn word(&self) -> &'static str {
        match self {
            Status::Off => "off",
            Status::On => "on",
            Status::Other(_) => "off (another program is registered under this name)",
        }
    }
}

/// The entry a login starts: `<install>\btw.exe`.
pub fn entry(install: &Path) -> PathBuf {
    install.join("btw.exe")
}

/// The command line registered for `install`: its entry, quoted (the path
/// may hold spaces), with no arguments — the entry takes none.
pub fn command(install: &Path) -> String {
    format!("\"{}\"", entry(install).display())
}

/// `Ok` when start at login can be registered for `install`: the entry is
/// there.
pub fn available(install: &Path) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("start at login is not implemented on this system yet".to_string());
    }
    let entry = entry(install);
    if entry.is_file() {
        Ok(())
    } else {
        Err(format!("the install has no {}", entry.display()))
    }
}

/// What is registered at `place`, seen from `install`.
pub fn status(place: &Place, install: &Path) -> Result<Status, String> {
    Ok(match registry::read(place)? {
        None => Status::Off,
        Some(found) if same_command(&found, &command(install)) => Status::On,
        Some(found) => Status::Other(found),
    })
}

/// Register (`on`) or remove the registration. Removing leaves another
/// program's registration alone and says so.
pub fn set(place: &Place, install: &Path, on: bool) -> Result<Status, String> {
    if on {
        available(install)?;
        registry::write(place, &command(install))?;
    } else {
        match status(place, install)? {
            Status::On => registry::remove(place)?,
            Status::Off => {}
            Status::Other(found) => {
                return Err(format!("{:?} is registered under this name, not this install; it was left as it is", found))
            }
        }
    }
    status(place, install)
}

/// Windows compares paths without regard to case.
fn same_command(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

#[cfg(windows)]
pub mod registry {
    //! The three registry operations, on a value under `HKEY_CURRENT_USER`.
    use super::Place;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegGetValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn failed(what: &str, place: &Place, code: u32) -> String {
        format!("{what} HKCU\\{} [{}]: {}", place.key, place.value, std::io::Error::from_raw_os_error(code as i32))
    }

    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the handle is owned and closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn open(place: &Place, access: u32) -> Result<Key, String> {
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: pointers to locals that outlive the call; the key
        // handle is owned by the returned value.
        let code = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide(&place.key).as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                access,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        if code == ERROR_SUCCESS {
            Ok(Key(key))
        } else {
            Err(failed("cannot open", place, code))
        }
    }

    /// The value, if there is one.
    ///
    /// Reading opens nothing for writing and creates nothing: a key that
    /// is not there holds no value.
    pub fn read(place: &Place) -> Result<Option<String>, String> {
        let name = wide(&place.value);
        let mut buffer = vec![0u16; 2048];
        let mut bytes = (buffer.len() * 2) as u32;
        // SAFETY: terminated names; the buffer is `bytes` bytes long and
        // stays alive.
        let code = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                wide(&place.key).as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        match code {
            ERROR_SUCCESS => {
                let units = (bytes as usize / 2).min(buffer.len());
                let text = String::from_utf16_lossy(&buffer[..units]);
                Ok(Some(text.trim_end_matches('\0').to_string()))
            }
            ERROR_FILE_NOT_FOUND => Ok(None),
            code => Err(failed("cannot read", place, code)),
        }
    }

    pub fn write(place: &Place, text: &str) -> Result<(), String> {
        let key = open(place, KEY_WRITE)?;
        let data = wide(text);
        // SAFETY: `data` is `len * 2` bytes long, with its terminator.
        let code = unsafe { RegSetValueExW(key.0, wide(&place.value).as_ptr(), 0, REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32) };
        if code == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(failed("cannot write", place, code))
        }
    }

    pub fn remove(place: &Place) -> Result<(), String> {
        let key = open(place, KEY_WRITE)?;
        // SAFETY: a valid key and a terminated name.
        match unsafe { RegDeleteValueW(key.0, wide(&place.value).as_ptr()) } {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
            code => Err(failed("cannot remove", place, code)),
        }
    }

    /// Remove a whole key with everything under it — for tests, which make
    /// keys of their own.
    pub fn remove_key(key: &str) {
        // SAFETY: a terminated name under a predefined key.
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(key).as_ptr()) };
    }
}

#[cfg(not(windows))]
pub mod registry {
    use super::Place;

    const NOT_YET: &str = "start at login is not implemented on this system yet";

    pub fn read(_place: &Place) -> Result<Option<String>, String> {
        Err(NOT_YET.to_string())
    }

    pub fn write(_place: &Place, _text: &str) -> Result<(), String> {
        Err(NOT_YET.to_string())
    }

    pub fn remove(_place: &Place) -> Result<(), String> {
        Err(NOT_YET.to_string())
    }
}

/// `browser-terminal autostart [on|off]` (FR-10): without a word, say
/// what is registered; with one, change it and say what is registered
/// then. Returns the lines and the exit code.
pub fn run_command(args: &[String], install: Option<&Path>, place: &Place) -> (Vec<String>, i32) {
    let wanted = match args {
        [] => None,
        [word] if word == "on" => Some(true),
        [word] if word == "off" => Some(false),
        [word] if word == "status" => None,
        _ => return (vec!["usage: browser-terminal autostart [on|off]".to_string()], 2),
    };
    let Some(install) = install else {
        let line = "autostart: not an installed copy — there is no fixed entry to register (<install>/slots/<a|b|c>/browser-terminal)";
        return (vec![line.to_string()], 1);
    };
    let result = match wanted {
        Some(on) => set(place, install, on),
        None => status(place, install),
    };
    match result {
        Ok(status) => {
            let mut lines = vec![format!("autostart: {}", status.word())];
            if let Status::Other(found) = &status {
                lines.push(format!("registered: {found}"));
            }
            (lines, 0)
        }
        Err(why) => (vec![format!("autostart: {why}")], 1),
    }
}

/// `autostart …` as the first argument: answer it and exit.
pub fn answer_autostart_command() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("autostart") {
        return;
    }
    let install = crate::install::current_install().map(|(dir, _)| dir);
    let (lines, code) = run_command(&args[1..], install.as_deref(), &Place::for_this_build());
    for line in lines {
        if code == 0 {
            println!("{line}");
        } else {
            eprintln!("{line}");
        }
    }
    std::process::exit(code);
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// A key of this test's own, and an install directory with an entry.
    struct Fixture {
        place: Place,
        root: String,
        install: PathBuf,
    }

    impl Fixture {
        fn new() -> Fixture {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let root = format!(r"Software\browser-terminal-test-{id}");
            // A path with spaces and Japanese, as an install may have.
            let install = std::env::temp_dir().join(format!("bt 自動起動 {id}"));
            std::fs::create_dir_all(&install).unwrap();
            std::fs::write(entry(&install), b"entry").unwrap();
            Fixture { place: Place { key: format!(r"{root}\Run"), value: VALUE_NAME.to_string() }, root, install }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            registry::remove_key(&self.root);
            let _ = std::fs::remove_dir_all(&self.install);
        }
    }

    /// FR-8, FR-9: on registers the entry — `btw.exe`, quoted, nothing
    /// after it — and off removes it again.
    #[test]
    fn on_registers_the_fixed_entry_and_off_removes_it() {
        let f = Fixture::new();
        assert_eq!(status(&f.place, &f.install), Ok(Status::Off));
        assert_eq!(set(&f.place, &f.install, true), Ok(Status::On));
        let registered = registry::read(&f.place).unwrap().unwrap();
        assert_eq!(registered, format!("\"{}\\btw.exe\"", f.install.display()));
        assert!(registered.contains("自動起動"), "{registered}");
        // Nothing but the entry: no script host, no script, no arguments.
        assert!(registered.starts_with('"') && registered.ends_with("btw.exe\""));
        // Again: the same.
        assert_eq!(set(&f.place, &f.install, true), Ok(Status::On));
        assert_eq!(set(&f.place, &f.install, false), Ok(Status::Off));
        assert_eq!(registry::read(&f.place), Ok(None));
        assert_eq!(set(&f.place, &f.install, false), Ok(Status::Off));
    }

    #[test]
    fn another_programs_registration_is_reported_and_not_removed() {
        let f = Fixture::new();
        let node = r#"wscript.exe "C:\Users\someone\AppData\Roaming\browser-terminal\start-browser-terminal.vbs""#;
        registry::write(&f.place, node).unwrap();
        assert_eq!(status(&f.place, &f.install), Ok(Status::Other(node.to_string())));
        assert!(set(&f.place, &f.install, false).unwrap_err().contains("left as it is"));
        assert_eq!(registry::read(&f.place), Ok(Some(node.to_string())));
        // Turning it on takes the name over: one registration, never two.
        assert_eq!(set(&f.place, &f.install, true), Ok(Status::On));
        // The same entry written in another case is this install's.
        registry::write(&f.place, &command(&f.install).to_uppercase()).unwrap();
        assert_eq!(status(&f.place, &f.install), Ok(Status::On));
    }

    #[test]
    fn without_the_entry_nothing_is_registered() {
        let f = Fixture::new();
        std::fs::remove_file(entry(&f.install)).unwrap();
        assert!(available(&f.install).unwrap_err().contains("btw.exe"));
        assert!(set(&f.place, &f.install, true).is_err());
        assert_eq!(registry::read(&f.place), Ok(None));
    }

    /// FR-10: the command.
    #[test]
    fn the_command_says_what_is_registered() {
        let f = Fixture::new();
        let run = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            run_command(&args, Some(&f.install), &f.place)
        };
        assert_eq!(run(&[]), (vec!["autostart: off".to_string()], 0));
        assert_eq!(run(&["on"]), (vec!["autostart: on".to_string()], 0));
        assert_eq!(run(&["status"]), (vec!["autostart: on".to_string()], 0));
        assert_eq!(run(&["off"]), (vec!["autostart: off".to_string()], 0));
        assert_eq!(run(&["maybe"]).1, 2);
        assert_eq!(run(&["on", "off"]).1, 2);
        registry::write(&f.place, "something else").unwrap();
        let (lines, code) = run(&[]);
        assert_eq!((lines[1].as_str(), code), ("registered: something else", 0));
        assert!(lines[0].starts_with("autostart: off ("));
        // Not an installed copy: there is no entry to register.
        let (lines, code) = run_command(&["on".to_string()], None, &f.place);
        assert_eq!(code, 1);
        assert!(lines[0].contains("not an installed copy"), "{lines:?}");
    }

    #[test]
    fn the_real_place_is_the_users_run_key() {
        // (The debug override is read from the environment: not set here.)
        if std::env::var_os("BT_DEBUG_AUTOSTART_KEY").is_none() {
            assert_eq!(Place::for_this_build(), Place { key: RUN_KEY.to_string(), value: "browser-terminal".to_string() });
        }
    }
}
