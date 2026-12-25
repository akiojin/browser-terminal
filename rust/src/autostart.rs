//! Start at login (BT-005 FR-8 – FR-11).
//!
//! The registration names the install's fixed entry and nothing else —
//! no script, no script host, no helper (NFR-1):
//!
//! * Windows: the `Run` key of the user holds the path of `btw.exe`, the
//!   launcher of the GUI subsystem (FR-9);
//! * macOS: a LaunchAgent of the user
//!   (`~/Library/LaunchAgents/com.browser-terminal.plist`) whose program
//!   is `<install>/bt`, run at load and not kept alive (FR-12). It is a
//!   file and nothing more: `launchctl` is not called, so turning the
//!   registration on starts nothing now and turning it off ends nothing
//!   that runs — as with the `Run` key, it is about the next login.
//!
//! The entry never moves and starts whatever version the install has
//! selected, so an update has no reason to touch the registration, and
//! does not (FR-8, AC-4): this module is called by the `autostart`
//! command and by the tray's "Start at login", by nothing else. A
//! candidate on trial calls neither (FR-11).
//!
//! Linux: not implemented yet; every call says so.

use std::path::{Path, PathBuf};

/// The registration's name — the value's name under the `Run` key
/// (Windows), the agent's label (macOS). It is the one the Node version
/// used, so that there is one registration at any time, never two.
pub const VALUE_NAME: &str = if cfg!(target_os = "macos") { "com.browser-terminal" } else { "browser-terminal" };
/// The user's `Run` key, under `HKEY_CURRENT_USER`.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Where the registration lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// Windows: the key under `HKEY_CURRENT_USER`. macOS: the directory
    /// the user's LaunchAgents are in.
    pub key: String,
    /// Windows: the value's name. macOS: the agent's label; its file is
    /// `<key>/<value>.plist`.
    pub value: String,
}

impl Place {
    /// The real one. A debug build can be pointed elsewhere
    /// (`BT_DEBUG_AUTOSTART_KEY`), so that tests never touch what the
    /// system reads at login.
    pub fn for_this_build() -> Place {
        let key = std::env::var("BT_DEBUG_AUTOSTART_KEY").ok().filter(|key| cfg!(debug_assertions) && !key.is_empty());
        let real = || {
            if cfg!(target_os = "macos") {
                crate::config::home_dir().join("Library").join("LaunchAgents").to_string_lossy().into_owned()
            } else {
                RUN_KEY.to_string()
            }
        };
        Place { key: key.unwrap_or_else(real), value: VALUE_NAME.to_string() }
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

/// The entry a login starts: `<install>\btw.exe` on Windows — the
/// launcher that opens no console —, `<install>/bt` elsewhere.
pub fn entry(install: &Path) -> PathBuf {
    install.join(if cfg!(windows) { "btw.exe" } else { "bt" })
}

/// What is registered for `install`: its entry, with no arguments — the
/// entry takes none. Windows: a command line, so the path is quoted (it
/// may hold spaces). macOS: the agent's one program argument, as it is.
pub fn command(install: &Path) -> String {
    if cfg!(windows) {
        format!("\"{}\"", entry(install).display())
    } else {
        entry(install).display().to_string()
    }
}

/// `Ok` when start at login can be registered for `install`: the entry is
/// there.
pub fn available(install: &Path) -> Result<(), String> {
    if !cfg!(any(windows, target_os = "macos")) {
        return Err("start at login is not implemented on this system yet".to_string());
    }
    let entry = entry(install);
    if !entry.is_file() {
        return Err(format!("the install has no {}", entry.display()));
    }
    // What is registered is text; a path that is none would be registered
    // as another path.
    if entry.to_str().is_none() {
        return Err(format!("{} cannot be written as text", entry.display()));
    }
    Ok(())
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

/// Whether the login starts the very program `program`: a loose copy that
/// was registered by hand (Issue #249) starts at login although it has no
/// fixed entry to register.
pub fn starts(place: &Place, program: &Path) -> bool {
    matches!(registry::read(place), Ok(Some(found)) if is_program(&found, program))
}

/// Whether the registered command `found` is `program` and nothing else.
fn is_program(found: &str, program: &Path) -> bool {
    let own = if cfg!(windows) { format!("\"{}\"", program.display()) } else { program.display().to_string() };
    same_command(found, &own) || (cfg!(windows) && same_command(found, &program.display().to_string()))
}

/// Whether `found` — what is registered — is `own`, this install's
/// entry. Windows compares paths without regard to case. Elsewhere the
/// registration is a path, and it is the entry when it is that file:
/// written the same, or leading to it (an install reached through a
/// link has more than one spelling — the launcher resolves its own).
fn same_command(found: &str, own: &str) -> bool {
    if cfg!(windows) {
        found.trim().eq_ignore_ascii_case(own.trim())
    } else {
        found == own || matches!((std::fs::canonicalize(found), std::fs::canonicalize(own)), (Ok(found), Ok(own)) if found == own)
    }
}

/// A LaunchAgent as text (macOS): written, and read back. Plain text
/// functions, so that every system's tests cover them.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) mod plist {
    fn escaped(text: &str) -> String {
        text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }

    fn unescaped(text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find('&') {
            out.push_str(&rest[..at]);
            rest = &rest[at..];
            let named = rest.find(';').and_then(|end| {
                let character = match &rest[1..end] {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    number => {
                        let number = number.strip_prefix('#')?;
                        let code = match number.strip_prefix('x') {
                            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                            None => number.parse().ok()?,
                        };
                        char::from_u32(code)?
                    }
                };
                Some((character, end + 1))
            });
            match named {
                Some((character, length)) => {
                    out.push(character);
                    rest = &rest[length..];
                }
                None => {
                    out.push('&');
                    rest = &rest[1..];
                }
            }
        }
        out + rest
    }

    /// The agent `label` that runs `program` — that alone, without
    /// arguments — when it is loaded, which is at login. It is not kept
    /// alive: a server that was stopped or quit stays so.
    pub fn agent(label: &str, program: &str) -> String {
        format!(
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                "<plist version=\"1.0\">\n",
                "<dict>\n",
                "\t<key>Label</key>\n",
                "\t<string>{label}</string>\n",
                "\t<key>ProgramArguments</key>\n",
                "\t<array>\n",
                "\t\t<string>{program}</string>\n",
                "\t</array>\n",
                "\t<key>RunAtLoad</key>\n",
                "\t<true/>\n",
                "</dict>\n",
                "</plist>\n",
            ),
            label = escaped(label),
            program = escaped(program),
        )
    }

    /// What follows `<key>name</key>`.
    fn after_key<'a>(text: &'a str, name: &str) -> Option<&'a str> {
        let key = format!("<key>{name}</key>");
        Some(text[text.find(&key)? + key.len()..].trim_start())
    }

    /// The `<string>` elements of `text`, in order.
    fn strings(mut text: &str) -> Vec<String> {
        let mut found = Vec::new();
        while let Some(start) = text.find("<string>") {
            let Some(length) = text[start + 8..].find("</string>") else { break };
            found.push(unescaped(&text[start + 8..start + 8 + length]));
            text = &text[start + 8 + length + 9..];
        }
        found
    }

    /// What the agent in `text` starts at login, as one line: the
    /// program alone when that is all there is — which is how this
    /// product registers an entry —, the whole command otherwise (an
    /// argument with a space in it quoted), and in words when it starts
    /// nothing at login or cannot be read here (the binary form).
    pub fn registered(text: &str) -> String {
        let arguments = after_key(text, "ProgramArguments")
            .and_then(|rest| rest.strip_prefix("<array>"))
            .and_then(|rest| rest.find("</array>").map(|end| strings(&rest[..end])))
            .or_else(|| after_key(text, "Program").filter(|rest| rest.starts_with("<string>")).map(|rest| strings(rest).into_iter().take(1).collect()))
            .filter(|arguments: &Vec<String>| !arguments.is_empty());
        let Some(arguments) = arguments else {
            return "(a LaunchAgent that names no program this product can read)".to_string();
        };
        let mut line = match arguments.as_slice() {
            [program] => program.clone(),
            several => several
                .iter()
                .enumerate()
                .map(|(index, argument)| if index > 0 && argument.contains(' ') { format!("\"{argument}\"") } else { argument.clone() })
                .collect::<Vec<_>>()
                .join(" "),
        };
        if !after_key(text, "RunAtLoad").is_some_and(|rest| rest.starts_with("<true/>")) {
            line.push_str(" (not run at load)");
        }
        line
    }
}

/// The registration as a file (macOS): the agent
/// `<place.key>/<place.value>.plist`. The same three operations as on
/// the registry, on what the agent starts.
#[cfg(target_os = "macos")]
pub mod registry {
    use super::{plist, Place};
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};

    /// The agent's file.
    pub fn file(place: &Place) -> PathBuf {
        Path::new(&place.key).join(format!("{}.plist", place.value))
    }

    fn failed(what: &str, file: &Path, e: std::io::Error) -> String {
        format!("{what} {}: {e}", file.display())
    }

    /// What the agent starts ([`plist::registered`]), if there is one.
    pub fn read(place: &Place) -> Result<Option<String>, String> {
        let file = file(place);
        match std::fs::read(&file) {
            Ok(bytes) => Ok(Some(plist::registered(&String::from_utf8_lossy(&bytes)))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failed("cannot read", &file, e)),
        }
    }

    /// Write the agent that starts `program`, in the place of whatever
    /// was there. The file appears whole or not at all, and only its
    /// owner can write it — the system takes no other.
    pub fn write(place: &Place, program: &str) -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;
        let file = file(place);
        // (A new account has no such directory.)
        std::fs::create_dir_all(&place.key).map_err(|e| failed("cannot create", Path::new(&place.key), e))?;
        let new = Path::new(&place.key).join(format!(".{}.plist.{}", place.value, std::process::id()));
        let written = std::fs::write(&new, plist::agent(&place.value, program))
            .and_then(|()| std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o644)))
            .and_then(|()| std::fs::rename(&new, &file));
        written.map_err(|e| {
            let _ = std::fs::remove_file(&new);
            failed("cannot write", &file, e)
        })
    }

    pub fn remove(place: &Place) -> Result<(), String> {
        let file = file(place);
        match std::fs::remove_file(&file) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(failed("cannot remove", &file, e)),
        }
    }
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

#[cfg(not(any(windows, target_os = "macos")))]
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
        let mut lines = vec![format!("autostart: {}", crate::install::why_this_is_not_installed())];
        // What the login starts is said all the same (Issue #249).
        if let Ok(Some(found)) = registry::read(place) {
            lines.push(format!("registered: {found}"));
        }
        return (lines, 1);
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

#[cfg(test)]
mod plist_tests {
    use super::plist::{agent, registered};

    /// FR-8, FR-12: the agent names the entry and nothing else — no
    /// script, no interpreter, no arguments — and is run at load.
    #[test]
    fn the_agent_names_the_entry_and_is_run_at_load() {
        let text = agent("com.browser-terminal", "/Users/someone/bt 自動起動/bt");
        assert!(text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC"), "{text}");
        assert!(text.contains("<key>Label</key>\n\t<string>com.browser-terminal</string>"), "{text}");
        assert!(text.contains("<key>ProgramArguments</key>\n\t<array>\n\t\t<string>/Users/someone/bt 自動起動/bt</string>\n\t</array>"), "{text}");
        assert!(text.contains("<key>RunAtLoad</key>\n\t<true/>"), "{text}");
        assert_eq!(text.matches("<string>").count(), 2, "the label and the entry, nothing else:\n{text}");
        // Not kept alive: a server that was stopped or quit stays so.
        assert!(!text.contains("KeepAlive"), "{text}");
        assert_eq!(registered(&text), "/Users/someone/bt 自動起動/bt");
    }

    #[test]
    fn what_xml_reserves_is_escaped_and_read_back() {
        let program = "/Users/a&b/<x>/\"q\"/it's/bt";
        let text = agent("com.browser-terminal", program);
        assert!(text.contains("<string>/Users/a&amp;b/&lt;x&gt;/\"q\"/it's/bt</string>"), "{text}");
        assert_eq!(registered(&text), program);
        // As other writers escape.
        let other = text.replace("\"q\"", "&quot;q&quot;").replace("it's", "it&apos;s").replace("/bt<", "/b&#116;<").replace("/Users", "&#x2F;Users");
        assert_eq!(registered(&other), program);
    }

    /// What the Node version registered: an interpreter and a script.
    #[test]
    fn another_programs_agent_reads_as_its_whole_command() {
        let node = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>com.browser-terminal</string>\n  <key>ProgramArguments</key>\n  <array>\n    <string>/usr/local/bin/node</string>\n    <string>/Users/someone/browser terminal/src/server.js</string>\n  </array>\n  <key>WorkingDirectory</key>\n  <string>/Users/someone</string>\n  <key>RunAtLoad</key>\n  <true/>\n</dict>\n</plist>\n";
        assert_eq!(registered(node), "/usr/local/bin/node \"/Users/someone/browser terminal/src/server.js\"");
        // `Program` instead of the array.
        let program = "<plist><dict><key>Label</key><string>x</string><key>Program</key><string>/opt/x/run</string><key>RunAtLoad</key><true/></dict></plist>";
        assert_eq!(registered(program), "/opt/x/run");
    }

    /// An agent that names the entry but is not run at load does not
    /// start at login: it is not this install's registration.
    #[test]
    fn an_agent_that_is_not_run_at_load_is_not_the_entry() {
        let text = agent("com.browser-terminal", "/i/bt");
        for changed in [text.replace("<true/>", "<false/>"), text.replace("\t<key>RunAtLoad</key>\n\t<true/>\n", "")] {
            assert_ne!(changed, text);
            assert_eq!(registered(&changed), "/i/bt (not run at load)");
        }
        let with_arguments = text.replace("</string>\n\t</array>", "</string>\n\t\t<string>--config</string>\n\t</array>");
        assert_eq!(registered(&with_arguments), "/i/bt --config");
    }

    #[test]
    fn a_file_that_is_no_agent_is_said_to_be_unreadable() {
        for text in ["", "bplist00\u{1}\u{2}", "<plist><dict><key>Label</key><string>x</string></dict></plist>", "<key>ProgramArguments</key><array>"] {
            assert_eq!(registered(text), "(a LaunchAgent that names no program this product can read)", "{text:?}");
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::*;

    /// A LaunchAgents directory of this test's own, and an install
    /// directory with an entry.
    struct Fixture {
        place: Place,
        dir: PathBuf,
        install: PathBuf,
    }

    impl Fixture {
        fn new() -> Fixture {
            let id = uuid::Uuid::new_v4().simple().to_string();
            // A path with spaces and Japanese, as an install may have.
            let dir = std::env::temp_dir().join(format!("bt 自動起動 {id}"));
            let install = dir.join("install");
            std::fs::create_dir_all(&install).unwrap();
            std::fs::write(entry(&install), b"entry").unwrap();
            // (The directory itself is not there yet: a new account has none.)
            let agents = dir.join("Library").join("LaunchAgents");
            Fixture { place: Place { key: agents.to_str().unwrap().to_string(), value: VALUE_NAME.to_string() }, dir, install }
        }

        fn file(&self) -> PathBuf {
            registry::file(&self.place)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The system's own reader, on the file as written.
    fn plutil(args: &[&str], file: &Path) -> (bool, String) {
        let output = std::process::Command::new("/usr/bin/plutil").args(args).arg(file).output().expect("plutil runs");
        (output.status.success(), String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// FR-8, FR-12: on writes the agent — `<install>/bt`, nothing after
    /// it — where the system looks at login, and off removes it again.
    #[test]
    fn on_registers_the_fixed_entry_and_off_removes_it() {
        let f = Fixture::new();
        assert_eq!(status(&f.place, &f.install), Ok(Status::Off));
        assert_eq!(set(&f.place, &f.install, true), Ok(Status::On));
        assert_eq!(f.file(), Path::new(&f.place.key).join("com.browser-terminal.plist"));
        let entry = format!("{}/bt", f.install.display());
        assert!(entry.contains("自動起動"));
        assert_eq!(registry::read(&f.place).unwrap().unwrap(), entry);
        // As the system reads it: a well-formed property list whose
        // program is the entry alone, under the label the file is named by.
        assert!(plutil(&["-lint"], &f.file()).0);
        assert_eq!(plutil(&["-extract", "ProgramArguments", "json", "-o", "-"], &f.file()).1, serde_json::json!([entry]).to_string().replace('/', "\\/"));
        assert_eq!(plutil(&["-extract", "Label", "raw", "-o", "-"], &f.file()).1, "com.browser-terminal");
        assert_eq!(plutil(&["-extract", "RunAtLoad", "raw", "-o", "-"], &f.file()).1, "true");
        // launchd takes no agent that others can write.
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(f.file()).unwrap().permissions().mode() & 0o777, 0o644);
        // Again: the same, and nothing else left in the directory.
        assert_eq!(set(&f.place, &f.install, true), Ok(Status::On));
        assert_eq!(std::fs::read_dir(&f.place.key).unwrap().count(), 1);
        assert_eq!(set(&f.place, &f.install, false), Ok(Status::Off));
        assert_eq!(registry::read(&f.place), Ok(None));
        assert!(!f.file().exists());
        assert_eq!(set(&f.place, &f.install, false), Ok(Status::Off));
    }

    #[test]
    fn another_programs_registration_is_reported_and_not_removed() {
        let f = Fixture::new();
        std::fs::create_dir_all(&f.place.key).unwrap();
        let node = plist::agent(VALUE_NAME, "/somewhere/else/bt").replace("</string>\n\t</array>", "</string>\n\t\t<string>server.js</string>\n\t</array>");
        std::fs::write(f.file(), &node).unwrap();
        assert_eq!(status(&f.place, &f.install), Ok(Status::Other("/somewhere/else/bt server.js".to_string())));
        assert!(set(&f.place, &f.install, false).unwrap_err().contains("left as it is"));
        assert_eq!(std::fs::read_to_string(f.file()).unwrap(), node);
        // Turning it on takes the name over: one registration, never two.
        assert_eq!(set(&f.place, &f.install, true), Ok(Status::On));
        // Another install's entry is not this install's.
        registry::write(&f.place, "/somewhere/else/bt").unwrap();
        assert_eq!(status(&f.place, &f.install), Ok(Status::Other("/somewhere/else/bt".to_string())));
        // A binary property list (what `plutil -convert binary1` leaves)
        // is somebody's registration too, and is not taken for nothing.
        registry::write(&f.place, &command(&f.install)).unwrap();
        assert!(plutil(&["-convert", "binary1"], &f.file()).0);
        assert!(matches!(status(&f.place, &f.install), Ok(Status::Other(_))));
    }

    /// An install reached through a link has two spellings; the entry
    /// registered under one is this install's under the other.
    #[test]
    fn the_entry_is_its_file_however_the_path_is_spelled() {
        let f = Fixture::new();
        let linked = f.dir.join("linked");
        std::os::unix::fs::symlink(&f.install, &linked).unwrap();
        assert_eq!(set(&f.place, &linked, true), Ok(Status::On));
        assert_eq!(registry::read(&f.place).unwrap().unwrap(), format!("{}/bt", linked.display()));
        assert_eq!(status(&f.place, &f.install), Ok(Status::On));
        assert_eq!(set(&f.place, &f.install, false), Ok(Status::Off));
        assert!(!f.file().exists());
        // A file of the same name elsewhere is another install's.
        let other = f.dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(entry(&other), b"entry").unwrap();
        assert_eq!(set(&f.place, &other, true), Ok(Status::On));
        assert!(matches!(status(&f.place, &f.install), Ok(Status::Other(_))));
    }

    #[test]
    fn without_the_entry_nothing_is_registered() {
        let f = Fixture::new();
        std::fs::remove_file(entry(&f.install)).unwrap();
        assert!(available(&f.install).unwrap_err().contains("/bt"));
        assert!(set(&f.place, &f.install, true).is_err());
        assert_eq!(registry::read(&f.place), Ok(None));
        assert!(!Path::new(&f.place.key).exists(), "nothing was created");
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
        registry::write(&f.place, "something else").unwrap();
        let (lines, code) = run(&[]);
        assert_eq!((lines[1].as_str(), code), ("registered: something else", 0));
        assert!(lines[0].starts_with("autostart: off ("));
    }

    #[test]
    fn the_real_place_is_the_users_launch_agents() {
        if std::env::var_os("BT_DEBUG_AUTOSTART_KEY").is_none() {
            let agents = crate::config::home_dir().join("Library").join("LaunchAgents");
            assert_eq!(Place::for_this_build(), Place { key: agents.to_str().unwrap().to_string(), value: "com.browser-terminal".to_string() });
        }
    }
}

#[cfg(test)]
mod program_tests {
    use super::*;

    /// Issue #249: a loose copy is what the login starts when it is the
    /// whole of what is registered.
    #[test]
    fn the_registered_program_is_told_from_others() {
        let program = std::env::current_exe().unwrap();
        let spelled = program.parent().unwrap().join("..").join(program.parent().unwrap().file_name().unwrap()).join(program.file_name().unwrap());
        let written = |path: &Path| if cfg!(windows) { format!("\"{}\"", path.display()) } else { path.display().to_string() };
        assert!(is_program(&written(&program), &program));
        if cfg!(unix) {
            assert!(is_program(&written(&spelled), &program), "another spelling of the same file");
        }
        for other in [format!("{} --config x", written(&program)), format!("{} (not run at load)", written(&program)), written(program.parent().unwrap()), String::new()] {
            assert!(!is_program(&other, &program), "{other}");
        }
    }
}
