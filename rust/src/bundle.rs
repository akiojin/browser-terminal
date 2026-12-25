//! The diagnostics a developer writes from the tray: one JSON file with
//! what is needed for a first look at a failure (BT-005 FR-26, BT-006
//! FR-34; Issue #224).
//!
//! The file is made to be handed to somebody else, so what may be in it is
//! an allowlist. Nothing is copied whole: every field is taken by name
//! from something already read ([`Collected`]), and what is not named here
//! is not in the file. Three things keep a secret out:
//!
//! 1. What holds secrets is not collected: the text of the config, the
//!    arguments of profiles, the managed profiles, the audit log, what a
//!    terminal showed, the environment. (The managed profiles are read
//!    only for 2 and 3.)
//! 2. Every text that comes from outside this program — a log line, a
//!    name, a path — has the known secrets taken out of it
//!    ([`Secrets::take_out`]).
//! 3. The finished bytes are searched for the secrets once more
//!    ([`Secrets::found_in`]). If one is there, nothing is written.
//!
//! Collecting reads files and is for a thread that may wait; assembling is
//! a pure function.

use crate::config::{self, Config};
use crate::coordinator::{now_rfc3339, SessionInfo};
use crate::update::build;
use crate::update::journal::{Journal, Run};
use crate::diagnostics::{self, Diagnostics};
use crate::{applog, install, profiles, pty};
use bt_install::selection::{self, Selection, Slot};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// How much of the end of the log goes into the file.
pub const LOG_BYTES: usize = 256 * 1024;

const INCLUDED: &[&str] = &[
    "product: the version, the update channel, the commit and the target it was built for.",
    "server: whether it serves, how long the process has run, its memory, the size of the store, and how many pages are connected.",
    "sessions: id, name, state, working directory, and whether each open tab is locked.",
    "config: the settings named there, one by one. Of a shell profile: its name, its program and how many arguments it has.",
    "system: the operating system and its version.",
    "install: where it is, which version slots are in use, the launcher's version, and how the last update ended.",
    "log: the end of the product's own log (logs/bt.log), 256 KiB at the most.",
    "Paths and names are as they are on this machine: they can hold a user's or a project's name.",
];

const LEFT_OUT: &[&str] = &[
    "The access token, and the value of every setting that is not named under config: of keys this version does not know, only how many there are.",
    "The arguments of shell profiles: they can hold secrets.",
    "The profiles managed in the page (profiles.json) and their environment values.",
    "The audit log: it holds what was typed.",
    "What the terminals showed or show: histories, titles, past sessions.",
    "The keys of session locks and the names of who holds them.",
    "Environment variables, and anything about signing keys.",
];

/// What a secret that was taken out leaves.
const TAKEN_OUT: &str = "<redacted>";

/// Whether the text at `place` of the file is a constant of this build,
/// whatever it was made from.
fn own_words(place: &str) -> bool {
    ["/contents/", "/product/", "/server/", "/config/in_effect_after_a_restart/"].iter().any(|own| place.starts_with(own))
        || ["/config/settings/update_channel", "/install/last_update/phase", "/install/last_update/update", "/install/last_update/service", "/install/last_update/recovery"]
            .contains(&place)
        || (place.starts_with("/sessions/") && place.ends_with("/state"))
}

/// Everything the file is made from.
pub struct Collected {
    pub at: String,
    pub config_file: PathBuf,
    /// What the config file says now, and how many keys in it are not
    /// known; or why it cannot be used, in words that quote nothing of it.
    pub config: Result<(Config, usize), String>,
    /// What the running server was started with.
    pub running: Option<Config>,
    /// The program a new tab starts.
    pub shell: String,
    pub server: Server,
    pub measured: Diagnostics,
    pub system: Option<String>,
    pub install: Option<Install>,
    pub log: Vec<String>,
    /// `profiles.json` could be read, or is not there: its private values
    /// are among the [`Secrets`].
    pub private_values_known: bool,
}

/// What the server says of its sessions.
pub enum Server {
    Serving(Vec<SessionInfo>),
    /// It serves the page, but the restore is on hold (BT-003 FR-86).
    RestorePending,
    /// It was asked and said nothing.
    Silent,
    Stopped,
}

pub struct Install {
    pub dir: PathBuf,
    pub slot: Option<Slot>,
    pub selection: Result<Selection, String>,
    pub launch: Option<install::LaunchInfo>,
    pub last_update: Result<Option<Run>, String>,
}

/// The values the file must not hold.
#[derive(Default)]
pub struct Secrets {
    /// The token of the config file, and that of the running server.
    tokens: Vec<String>,
    /// The private values of the managed profiles (BT-011 FR-4), a line
    /// each: the log has no line breaks in a line.
    private: Vec<String>,
}

impl Secrets {
    pub fn new(tokens: impl IntoIterator<Item = String>, private: impl IntoIterator<Item = String>) -> Secrets {
        // The longest first: one that holds another goes as a whole.
        let sorted = |mut values: Vec<String>| {
            values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            values.dedup();
            values
        };
        // A private value is private because that is the default, not
        // because it is a secret: `1`, `dev`. A short one is not looked
        // for. Taking it out would take every text apart and, by the
        // gaps, say what it is; and nothing here reads an environment.
        let lines = private.into_iter().flat_map(|value| value.lines().map(str::to_string).collect::<Vec<_>>());
        Secrets {
            tokens: sorted(tokens.into_iter().filter(|token| !token.is_empty()).collect()),
            private: sorted(lines.filter(|line| line.len() >= applog::SHORTEST_SECRET).collect()),
        }
    }

    /// What can be said of the token once [`Secrets::found_in`] has found
    /// nothing.
    fn about_the_token(&self) -> &'static str {
        if self.tokens.iter().all(|token| token.len() >= applog::SHORTEST_SECRET) {
            "The access token, before this file was written: it is not in it."
        } else {
            "The access token is shorter than 8 characters: it was taken out where it stands as a word of its own, and only there. Set a longer one before you give this file to anybody."
        }
    }

    /// `text` — from outside this program — without them.
    ///
    /// A token shorter than [`applog::SHORTEST_SECRET`] is part of many
    /// words, so it is taken out only where it stands as a word of its
    /// own. (The log itself leaves such a token alone; this file goes
    /// further.)
    pub fn take_out(&self, text: &str) -> String {
        // (What is left in their place could itself be somebody's value:
        // it is written when all of them are out.)
        let gap = |text: String| text.replace(TAKEN_OUT, "\0");
        let out = self.tokens.iter().chain(&self.private).fold(gap(text.to_string()), |text, secret| {
            gap(if secret.len() < applog::SHORTEST_SECRET {
                without_word(&without_word(&text, secret), &form_encoded(secret))
            } else {
                applog::without_secret(&text, secret)
            })
        });
        out.replace('\0', TAKEN_OUT)
    }

    /// The last look, at the finished file: which kind of secret is in it
    /// and where, or `None`. This is not expected to find anything; it is
    /// there for a field somebody adds without [`Secrets::take_out`], and
    /// for a spelling that function does not know.
    ///
    /// * A token is looked for everywhere in the bytes. A short one would
    ///   be found by chance in any text: there a whole value that IS the
    ///   token counts.
    /// * A private value is often an ordinary word (`production`, a target
    ///   triple). In what this build says of itself ([`own_words`]) it
    ///   says nothing, and must not make the export impossible for good:
    ///   it is not looked for there.
    pub fn found_in(&self, file: &[u8]) -> Option<String> {
        let Ok(value) = serde_json::from_slice::<Value>(file) else { return Some("it could not be read back and looked at".to_string()) };
        for (place, text) in texts(&value) {
            let short = |token: &String| token.len() < applog::SHORTEST_SECRET && text == token;
            if self.tokens.iter().any(|token| short(token) || holds(text.as_bytes(), token)) {
                return Some(format!("the token is in it, at {place}"));
            }
            if own_words(&place) {
                continue;
            }
            // (`redacted` can be somebody's value too.)
            let text = text.replace(TAKEN_OUT, "\0");
            if self.private.iter().any(|value| holds(text.as_bytes(), value)) {
                return Some(format!("a private value of a managed profile is in it, at {place}"));
            }
        }
        self.tokens.iter().any(|token| holds(file, token)).then(|| "the token is in it".to_string())
    }
}

/// Every text value in `value`, and where it is.
fn texts(value: &Value) -> Vec<(String, &str)> {
    fn walk<'a>(value: &'a Value, place: &str, out: &mut Vec<(String, &'a str)>) {
        match value {
            Value::String(text) => out.push((place.to_string(), text)),
            Value::Array(items) => items.iter().enumerate().for_each(|(at, item)| walk(item, &format!("{place}/{at}"), out)),
            // (The names of the fields are all this module's own.)
            Value::Object(fields) => fields.iter().for_each(|(name, field)| walk(field, &format!("{place}/{name}"), out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, "", &mut out);
    out
}

/// Whether `secret`, long enough to be looked for, is in `bytes`: as it
/// is, as JSON writes it, or percent-encoded, whoever did that.
fn holds(bytes: &[u8], secret: &str) -> bool {
    if secret.len() < applog::SHORTEST_SECRET {
        return false;
    }
    let quoted = json!(secret).to_string();
    let spellings = [secret, &quoted[1..quoted.len() - 1], &form_encoded(secret)].map(|spelling| spelling.as_bytes().to_vec());
    let found = |bytes: &[u8]| spellings.iter().any(|spelling| bytes.windows(spelling.len()).any(|part| part == spelling));
    found(bytes) || (bytes.contains(&b'%') && found(&percent_decoded(bytes)))
}

fn form_encoded(text: &str) -> String {
    form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

/// `bytes` with every `%XX` decoded; a `%` that begins none stays.
fn percent_decoded(bytes: &[u8]) -> Vec<u8> {
    let digit = |at: usize| bytes.get(at).and_then(|&b| (b as char).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match (bytes[at], digit(at + 1), digit(at + 2)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                at += 3;
            }
            (byte, ..) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    out
}

/// `text` without `word`, where it stands between characters that are no
/// letters and no digits.
fn without_word(text: &str, word: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = 0;
    for (at, _) in text.match_indices(word) {
        let (before, after) = (text[..at].chars().next_back(), text[at + word.len()..].chars().next());
        if !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric) {
            out.push_str(&text[rest..at]);
            out.push_str(TAKEN_OUT);
            rest = at + word.len();
        }
    }
    out.push_str(&text[rest..]);
    out
}

/// The settings that may be said, by name. A setting that is not here is
/// not in the file.
fn settings(cfg: &Config, secrets: &Secrets) -> Value {
    let text = |text: &str| secrets.take_out(text);
    json!({
        "port": cfg.port,
        "bind": text(&cfg.bind),
        "api_enabled": cfg.api_enabled,
        "persist_sessions": cfg.persist_sessions,
        "scrollback_bytes": cfg.scrollback_bytes,
        "update_channel": channel(cfg),
        // (`"RC"` is the stable channel, and somebody wonders why.)
        "update_channel_is_neither": cfg.update_channel.as_deref().is_some_and(|channel| !["rc", "stable"].contains(&channel)),
        "tray_enabled": cfg.tray_enabled,
        // (Those that are on, by this version's own names.)
        "experiments": crate::experiments::on(cfg),
        "audit_log_is_set": cfg.audit_log.is_some(),
        "machine_label_is_set": cfg.machine_label.is_some(),
        "shell": cfg.shell.as_deref().map(text),
        "profiles": cfg.profiles.iter().map(|profile| json!({
            "name": text(&profile.name),
            "program": text(&profile.program),
            // How many, never which. `null`: the product's own.
            "args": profile.args.as_ref().map(Vec::len),
        })).collect::<Vec<_>>(),
    })
}

/// (Not the text of the key: anything but `rc` is the stable channel.)
fn channel(cfg: &Config) -> &'static str {
    if cfg.developer_mode() { "rc" } else { "stable" }
}

fn session(info: &SessionInfo, secrets: &Secrets) -> Value {
    let state = if info.restarting {
        "restarting"
    } else if info.binding.profile_pending {
        "pending"
    } else if info.alive {
        "alive"
    } else if info.held.is_some() {
        "held"
    } else {
        "exited"
    };
    json!({
        "id": secrets.take_out(&info.id),
        "name": secrets.take_out(info.user_name.as_ref().unwrap_or(&info.name)),
        "state": state,
        "pending_reason": info.binding.profile_pending_reason.as_deref().map(|why| secrets.take_out(why)),
        "cwd": secrets.take_out(&info.cwd),
        "locked": info.lock.is_some(),
    })
}

fn install_json(install: &Install, secrets: &Secrets) -> Value {
    let text = |text: &str| secrets.take_out(text);
    let slot = |slot: Slot| slot.name();
    json!({
        "dir": text(&install.dir.to_string_lossy()),
        "running_slot": install.slot.map(slot),
        "selection": match &install.selection {
            Ok(selection) => json!({ "confirmed": slot(selection.confirmed()), "previous": selection.previous().map(slot) }),
            Err(why) => json!(text(why)),
        },
        // `null`: not started through the launcher.
        "launcher": install.launch.as_ref().map(|launch| json!({
            "version": text(&launch.launcher_version),
            "entry": text(&launch.entry),
            "reason": text(&launch.reason),
        })),
        "last_update": match &install.last_update {
            Ok(None) => Value::Null,
            // (Not `detail`: it is words, and quotes what went wrong.)
            Ok(Some(run)) => json!({
                "from_version": text(&run.from_version),
                "to_version": text(&run.to_version),
                "started_at_ms": run.started_at_ms,
                "phase": run.phase,
                "update": run.update_outcome,
                "service": run.service_outcome,
                "recovery": run.recovery_outcome,
            }),
            Err(why) => json!(text(why)),
        },
    })
}

/// How the server and its process are doing: numbers, and `null` for one
/// that is not known (BT-005 FR-25).
fn server_json(state: &str, measured: &Diagnostics) -> Value {
    let (clients, store) = match measured.serving {
        diagnostics::Serving::Now { clients, store, .. } => (Some(clients), Some(store)),
        _ => (None, None),
    };
    json!({
        "state": state,
        "uptime_seconds": measured.uptime.map(|passed| passed.as_secs()),
        "memory_resident_bytes": measured.memory.map(|memory| memory.resident),
        "memory_private_bytes": measured.memory.and_then(|memory| memory.private),
        "store_bytes": match store {
            Some(diagnostics::StoreSize::Bytes(bytes)) => Some(bytes),
            _ => None,
        },
        "connected_clients": clients,
    })
}

/// The file's content. Pure: everything it says is in `from`.
pub fn assemble(from: &Collected, secrets: &Secrets) -> Value {
    let text = |text: &str| secrets.take_out(text);
    let in_file = from.config.as_ref().ok().map(|(cfg, _)| cfg);
    let shown = in_file.or(from.running.as_ref()).map(|cfg| settings(cfg, secrets));
    // What the file says is in effect after a restart — but for the
    // channel and the experiments, which are switched while the server runs.
    let not_in_effect: Vec<&str> = match (&shown, &from.running) {
        (Some(Value::Object(shown)), Some(running)) => {
            let running = settings(running, secrets);
            let differs = |(name, value): &(&String, &Value)| !(name.starts_with("update_channel") || *name == "experiments") && running[name.as_str()] != **value;
            shown.iter().filter(differs).map(|(name, _)| name.as_str()).collect()
        }
        _ => Vec::new(),
    };
    let (server, sessions) = match &from.server {
        Server::Serving(list) => ("serving", json!(list.iter().map(|info| session(info, secrets)).collect::<Vec<_>>())),
        Server::RestorePending => ("restore pending", json!("restore pending: the tabs are on hold")),
        Server::Silent => ("not answering", json!("the server did not say")),
        Server::Stopped => ("stopped", json!("server stopped")),
    };
    json!({
        "contents": {
            "included": INCLUDED,
            "left_out": LEFT_OUT,
            "searched_for": [
                secrets.about_the_token(),
                if from.private_values_known {
                    "The private values of the managed profiles, line by line: no line of 8 characters or more is in it, except where one is the same as a word this program itself writes (a name, a state, its own version). Shorter ones were not looked for."
                } else {
                    "NOT the private values of the managed profiles: profiles.json could not be read. (Nothing here is taken from it.)"
                },
            ],
        },
        "written_at": from.at,
        "product": {
            "version": build::version(),
            "channel": in_file.or(from.running.as_ref()).map(channel),
            "commit": crate::BUILD_COMMIT,
            "target": build::TARGET,
            "debug_build": cfg!(debug_assertions),
        },
        "server": server_json(server, &from.measured),
        "sessions": sessions,
        "config": {
            "file": text(&from.config_file.to_string_lossy()),
            "error": from.config.as_ref().err().map(|why| text(why)),
            "settings": shown,
            "in_effect_after_a_restart": not_in_effect,
            "unknown_keys": from.config.as_ref().ok().map(|(_, unknown)| unknown),
            "new_tabs_start": text(&from.shell),
        },
        "system": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "version": from.system.as_deref().map(text),
        },
        // `null`: not an installed copy.
        "install": from.install.as_ref().map(|install| install_json(install, secrets)),
        "log": from.log.iter().map(|line| text(line)).collect::<Vec<_>>(),
    })
}

/// What the export needs of the running product; the rest is read.
pub struct Asked {
    pub config_file: PathBuf,
    /// The config the server runs with, while it serves.
    pub running: Option<Config>,
    pub server: Server,
    /// What the product measures about itself (BT-005 FR-25).
    pub measured: Diagnostics,
    pub install: Option<PathBuf>,
}

/// `<config directory>/diagnostics`.
pub fn dir(config_dir: &Path) -> PathBuf {
    config_dir.join("diagnostics")
}

/// Write the file and say where it is. BLOCKS: reads and writes files.
/// The reason of a failure holds nothing that must not be said either.
pub fn export(asked: Asked) -> Result<PathBuf, String> {
    // What was said so far is to be in the file.
    applog::flush();
    let config_file = std::path::absolute(&asked.config_file).unwrap_or(asked.config_file);
    let config_dir = config_file.parent().unwrap_or(Path::new(".")).to_path_buf();
    let config = config::load_existing(&config_file).map_err(|e| e.without_content()).map(|loaded| {
        let text = std::fs::read_to_string(&config_file).unwrap_or_default();
        (loaded.cfg, config::unknown_keys(&text))
    });
    let known: Vec<&Config> = asked.running.iter().chain(config.iter().map(|(cfg, _)| cfg)).collect();
    let Some(used) = known.first() else {
        // Without the token nobody can say that the log does not hold it.
        return Err(format!("the config cannot be used: {}", config.err().unwrap_or_default()));
    };
    let shell = pty::shell_command(used.shell.as_deref()).program;
    let private = profiles::private_values(&config_dir.join("profiles.json"));
    let secrets = Secrets::new(known.iter().map(|cfg| cfg.token.clone()), private.iter().flatten().cloned());
    let collected = Collected {
        at: now_rfc3339(),
        shell,
        config,
        running: asked.running,
        private_values_known: private.is_ok(),
        server: asked.server,
        measured: asked.measured,
        system: system_version(),
        install: asked.install.map(|dir| Install {
            slot: install::current_install().map(|(_, slot)| slot),
            selection: selection::read(&dir).map_err(|e| e.to_string()),
            launch: install::LaunchInfo::from_env(),
            last_update: Journal::last_run(&dir),
            dir,
        }),
        log: applog::tail(&config_dir, LOG_BYTES),
        config_file,
    };
    let name = format!("bt-diagnostics-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
    write_checked(&dir(&config_dir), &name, &assemble(&collected, &secrets), &secrets)
}

/// The last look, and the file: whole or not at all, in the place of no
/// other.
fn write_checked(dir: &Path, name: &str, content: &Value, secrets: &Secrets) -> Result<PathBuf, String> {
    let mut bytes = serde_json::to_vec_pretty(content).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    if let Some(why) = secrets.found_in(&bytes) {
        return Err(format!("nothing was written: {why}"));
    }
    write_new(dir, name, &bytes).map_err(|e| format!("the file could not be written into {}: {e}", dir.display()))
}

/// Write `<dir>/<name>.json`, or `<name>-2.json` and so on while there is
/// one of that name.
fn write_new(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    // Two picks can come at once: they must not take the same name.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        builder.mode(0o700);
        options.mode(0o600);
    }
    builder.create(dir)?;
    let mut path = dir.join(format!("{name}.json"));
    let mut n = 1;
    while std::fs::symlink_metadata(&path).is_ok() {
        n += 1;
        path = dir.join(format!("{name}-{n}.json"));
    }
    let temporary = dir.join(format!("{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let written = options.open(&temporary).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, &path)
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map(|()| path)
}

/// The version of Windows, as its registry has it. (The functions that
/// are asked for it answer an older one to a program without a manifest.)
#[cfg(windows)]
fn system_version() -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, name) = (wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"), wide("CurrentBuildNumber"));
    let mut buffer = [0u16; 64];
    let mut bytes = std::mem::size_of_val(&buffer) as u32;
    // SAFETY: terminated names; the buffer is `bytes` bytes long, and
    // everything outlives the call.
    let code = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buffer.as_mut_ptr().cast(), &mut bytes)
    };
    let units = (bytes as usize / 2).min(buffer.len());
    (code == 0).then(|| format!("build {}", String::from_utf16_lossy(&buffer[..units]).trim_end_matches('\0')))
}

/// The version of macOS, from the file the system says it in.
#[cfg(target_os = "macos")]
fn system_version() -> Option<String> {
    let plist = std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist").ok()?;
    let value = |key: &str| {
        let after = plist.split_once(&format!("<key>{key}</key>"))?.1.split_once("<string>")?.1;
        Some(after.split_once("</string>")?.0.to_string())
    };
    Some(format!("{} ({})", value("ProductVersion")?, value("ProductBuildVersion")?))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn system_version() -> Option<String> {
    let text = std::fs::read_to_string("/etc/os-release").ok()?;
    text.lines().find_map(|line| line.strip_prefix("PRETTY_NAME=")).map(|name| name.trim_matches('"').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::runtime::Binding;

    const TOKEN: &str = "s3cret/token+0123456789";

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Dir {
            let dir = std::env::temp_dir().join(format!("bt 診断-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(dir.join("logs")).unwrap();
            Dir(dir)
        }
        fn write(&self, name: &str, text: &str) {
            std::fs::write(self.0.join(name), text).unwrap();
        }
        fn asked(&self, server: Server) -> Asked {
            Asked { config_file: self.0.join("config.toml"), running: None, server, measured: Diagnostics::default(), install: None }
        }
        /// The files in the diagnostics directory.
        fn files(&self) -> Vec<String> {
            let Ok(entries) = std::fs::read_dir(dir(&self.0)) else { return Vec::new() };
            let mut names: Vec<String> = entries.map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn info(id: &str, name: &str, cwd: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            name: "shell-1".into(),
            user_name: Some(name.into()),
            subtitle: Some("subtitle-marker".into()),
            lock: None,
            created_at: "T".into(),
            alive: true,
            held: None,
            input_held: None,
            saved: None,
            cwd: cwd.into(),
            unseen: false,
            bell: false,
            profile: None,
            title: "title-marker".into(),
            pinned: false,
            color: None,
            group: "g".into(),
            binding: Binding::default(),
            restarting: false,
            cast_revision: None,
            run: "run-marker".into(),
            kept: false,
        }
    }

    fn secrets(token: &str, private: &[&str]) -> Secrets {
        Secrets::new([token.to_string()], private.iter().map(|value| value.to_string()))
    }

    /// A file with a config of only a token, nothing else.
    fn plain() -> Collected {
        Collected {
            at: "T".into(),
            config_file: PathBuf::from("config.toml"),
            config: Ok((config::parse_config("token = \"t\"").unwrap(), 0)),
            running: None,
            shell: "sh".into(),
            server: Server::Stopped,
            measured: Diagnostics::default(),
            system: None,
            install: None,
            log: Vec::new(),
            private_values_known: true,
        }
    }

    /// Issue #224: what the config, the managed profiles and the log hold
    /// of secrets is not in the file; what a first look needs is.
    #[test]
    fn the_file_says_what_is_needed_and_holds_no_secret() {
        let d = Dir::new();
        d.write(
            "config.toml",
            &format!(
                "port = 18000\ntoken = \"{TOKEN}\"\nupdate_channel = \"rc\"\nmachine_label = \"label-marker\"\naudit_log = \"audit-marker\"\n\
                 api_key = \"unknown-marker-1\"\n[[profiles]]\nname = \"本番\"\nprogram = \"ssh\"\nargs = [\"-o\", \"password=arg-marker\"]\ncwd = \"profile-cwd-marker\"\n\
                 [other]\npassword = \"unknown-marker-2\"\n"
            ),
        );
        let managed = serde_json::json!({ "version": 1, "revision": 1, "profiles": [{
            "id": "p1", "name": "managed-name-marker", "launch_revision": "r", "program": "managed-program-marker", "args": ["managed-arg-marker"], "cwd": null,
            "env": [{ "name": "ENV_NAME_MARKER", "value": "private-value-marker", "mode": "private" },
                    { "name": "KEY", "value": "-----BEGIN KEY-----\nmultiline-marker", "mode": "private" },
                    { "name": "REGION", "value": "visible-value-marker", "mode": "visible" }], "unset": [] }] });
        d.write("profiles.json", &managed.to_string());
        d.write("audit.log", "typed-marker\n");
        d.write(
            "logs/bt.log",
            &format!("T\tINFO\tGET /?token={TOKEN}\nT\tINFO\tGET /?token=s3cret%2Ftoken%2B0123456789\nT\tINFO\tx private-value-marker y multiline-marker z\nT\tWARN\t最後の行\n"),
        );
        let mut locked = info("bbbb2222", "席 2", "/srv/private-value-marker/x");
        locked.lock = Some(crate::session_lock::Lock::issue("owner-marker".into()).0.info);
        locked.alive = false;
        locked.held = Some("why".into());
        let mut pending = info("cccc3333", "三", "C:\\作業");
        pending.binding.profile_pending = true;
        pending.binding.profile_pending_reason = Some("spawn_failed".into());
        let path = export(d.asked(Server::Serving(vec![info("aaaa1111", "作業 1", "/home/利用者/仕事"), locked, pending]))).unwrap();

        assert_eq!(path.parent(), Some(dir(&d.0).as_path()));
        assert_eq!(d.files(), [path.file_name().unwrap().to_string_lossy()], "one file and nothing beside it");
        let text = std::fs::read_to_string(&path).unwrap();
        for secret in [TOKEN, "s3cret", "marker", "ENV_NAME", "BEGIN KEY"] {
            assert!(!text.contains(secret), "{secret} is in the file:\n{text}");
        }
        let file: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(file["product"]["version"], build::version());
        assert_eq!(file["product"]["channel"], "rc");
        assert_eq!(file["server"]["state"], "serving");
        assert_eq!(
            file["sessions"],
            json!([
                { "id": "aaaa1111", "name": "作業 1", "state": "alive", "pending_reason": null, "cwd": "/home/利用者/仕事", "locked": false },
                { "id": "bbbb2222", "name": "席 2", "state": "held", "pending_reason": null, "cwd": "/srv/<redacted>/x", "locked": true },
                { "id": "cccc3333", "name": "三", "state": "pending", "pending_reason": "spawn_failed", "cwd": "C:\\作業", "locked": false },
            ])
        );
        let config = &file["config"];
        assert_eq!((&config["settings"]["port"], &config["unknown_keys"], &config["error"]), (&json!(18000), &json!(2), &Value::Null));
        assert_eq!((&config["settings"]["machine_label_is_set"], &config["settings"]["audit_log_is_set"]), (&json!(true), &json!(true)));
        assert_eq!(config["settings"]["profiles"], json!([{ "name": "本番", "program": "ssh", "args": 2 }]));
        // The config's keys, and no other: a new one is added here by hand.
        let keys: Vec<&String> = config["settings"].as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["port", "bind", "api_enabled", "persist_sessions", "scrollback_bytes", "update_channel", "update_channel_is_neither", "tray_enabled", "experiments", "audit_log_is_set", "machine_label_is_set", "shell", "profiles"]
        );
        assert_eq!(
            file["log"],
            json!(["T\tINFO\tGET /?token=<redacted>", "T\tINFO\tGET /?token=<redacted>", "T\tINFO\tx <redacted> y <redacted> z", "T\tWARN\t最後の行"])
        );
        // The file says what is in it and what is not, before all else.
        assert_eq!(file.as_object().unwrap().keys().next().unwrap(), "contents");
        assert_eq!(file["contents"]["included"].as_array().unwrap().len(), INCLUDED.len());
        assert_eq!(file["contents"]["left_out"].as_array().unwrap().len(), LEFT_OUT.len());
        // Every part of the file is one the list of contents names.
        for part in file.as_object().unwrap().keys().filter(|part| !["contents", "written_at"].contains(&part.as_str())) {
            assert!(INCLUDED.iter().any(|line| line.starts_with(&format!("{part}: "))), "{part} is not named in the contents");
        }
    }

    #[test]
    fn what_is_measured_is_there_as_numbers_and_what_is_not_known_is_null() {
        use diagnostics::{Memory, Serving, StoreSize};
        let mut from = plain();
        let unknown = assemble(&from, &secrets("t", &[]));
        assert_eq!(
            unknown["server"],
            json!({ "state": "stopped", "uptime_seconds": null, "memory_resident_bytes": null, "memory_private_bytes": null, "store_bytes": null, "connected_clients": null })
        );
        from.server = Server::Serving(Vec::new());
        from.measured = Diagnostics {
            uptime: Some(std::time::Duration::from_millis(61_500)),
            memory: Some(Memory { resident: 10, private: Some(20) }),
            serving: Serving::Now { sessions: None, clients: 2, store: StoreSize::Bytes(30) },
        };
        assert_eq!(
            assemble(&from, &secrets("t", &[]))["server"],
            json!({ "state": "serving", "uptime_seconds": 61, "memory_resident_bytes": 10, "memory_private_bytes": 20, "store_bytes": 30, "connected_clients": 2 })
        );
    }

    #[test]
    fn a_secret_left_in_the_file_is_a_reason_to_write_none() {
        let d = Dir::new();
        let token = "s3cret/\"token\"+0123";
        let secrets = secrets(token, &["private value/1", "production", "1"]);
        let refused = |content: Value| {
            let why = write_checked(&dir(&d.0), "x", &content, &secrets).unwrap_err();
            assert!(!why.contains("s3cret") && !why.contains("value/1") && !why.contains("production"), "the reason quotes it: {why}");
            assert!(d.files().is_empty(), "{:?}", d.files());
            why
        };
        for spelling in [token, "s3cret%2F%22token%22%2B0123", "s3cret%2f%22token%22%2b0123", "s3cret/\\\"token\\\"+0123"] {
            assert_eq!(refused(json!({ "a": [0, { "b": format!("x{spelling}y") }] })), "nothing was written: the token is in it, at /a/1/b");
        }
        // (Also where only a field's name holds it.)
        assert_eq!(refused(json!({ token: 1 })), "nothing was written: the token is in it");
        for spelling in ["private value/1", "private+value%2F1", "private%20value%2f1"] {
            assert_eq!(refused(json!({ "log": [spelling] })), "nothing was written: a private value of a managed profile is in it, at /log/0");
        }
        // An ordinary word is one in what this build says of itself.
        refused(json!({ "log": ["a production server"] }));
        write_checked(&dir(&d.0), "x", &json!({ "contents": { "left_out": ["a production server"] }, "log": ["1"] }), &secrets).unwrap();
        assert_eq!(d.files(), ["x.json"]);
        // Bytes that cannot be looked at are not good ones.
        assert!(secrets.found_in(b"{").is_some());
    }

    /// A short token is part of many words: it is taken out as a word, and
    /// only a whole value that is the token stops the export.
    #[test]
    fn a_short_token_is_taken_out_as_a_word() {
        let short = secrets("ab1", &[]);
        assert_eq!(short.take_out("GET /?token=ab1&x cab1 ab12 'ab1' ab1"), "GET /?token=<redacted>&x cab1 ab12 '<redacted>' <redacted>");
        assert_eq!(secrets("a/b", &[]).take_out("?token=a%2Fb a/b"), "?token=<redacted> <redacted>");
        assert_eq!(secrets("17337", &[]).take_out("listening on 127.0.0.1:17337"), "listening on 127.0.0.1:<redacted>");
        assert_eq!(secrets("", &["", "1", "dev"]).take_out("dev 1"), "dev 1");
        assert!(short.found_in(b"{\"a\":\"cab1\"}").is_none());
        assert!(short.found_in(b"{\"a\":\"ab1\"}").is_some());
        // A whole file of such a one: port and token the same digits.
        let mut from = plain();
        from.config = Ok((config::parse_config("port = 18000\ntoken = 18000").unwrap(), 0));
        from.log = vec!["listening on 127.0.0.1:18000".into()];
        let secrets = secrets("18000", &[]);
        let file = assemble(&from, &secrets);
        // (What is not promised is said.)
        assert!(file["contents"]["searched_for"][0].as_str().unwrap().contains("shorter than 8 characters"));
        assert_eq!((&file["config"]["settings"]["port"], &file["log"][0]), (&json!(18000), &json!("listening on 127.0.0.1:<redacted>")));
        assert_eq!(secrets.found_in(&serde_json::to_vec(&file).unwrap()), None);
    }

    /// Private values that are ordinary words do not stop the export.
    #[test]
    fn a_private_value_that_is_a_word_of_this_program_does_not_stop_the_export() {
        let secrets = secrets(TOKEN, &["terminals", build::TARGET, "/srv/project", "restarting", "redacted", "scrollback_bytes", "not_needed", "checking"]);
        let mut from = plain();
        let mut restarting = info("aaaa1111", "a", "/srv/project");
        restarting.restarting = true;
        from.server = Server::Serving(vec![restarting]);
        from.running = Some(config::parse_config("token = \"t\"\nscrollback_bytes = 1").unwrap());
        from.install = Some(Install {
            dir: "/i".into(),
            slot: None,
            selection: Err("none".into()),
            launch: None,
            last_update: Ok(Some(Run::new("r", "1.0.0", "1.0.1", 1))),
        });
        let file = assemble(&from, &secrets);
        assert_eq!((&file["sessions"][0]["cwd"], &file["product"]["target"]), (&json!("<redacted>"), &json!(build::TARGET)));
        // (Such a word is in the file, and the file says so.)
        assert!(file["contents"]["searched_for"][1].as_str().unwrap().contains("except where one is the same as a word this program itself writes"));
        assert_eq!(secrets.found_in(&serde_json::to_vec(&file).unwrap()), None);
    }

    #[test]
    fn a_stopped_server_and_a_config_that_changed_are_said() {
        let file = assemble(&plain(), &Secrets::default());
        assert_eq!((&file["server"]["state"], &file["sessions"], &file["install"]), (&json!("stopped"), &json!("server stopped"), &Value::Null));
        for (server, state) in [(Server::RestorePending, "restore pending"), (Server::Silent, "not answering")] {
            assert_eq!(assemble(&Collected { server, ..plain() }, &Secrets::default())["server"]["state"], state);
        }
        // The file was edited while the server runs: what it says, and what
        // of that is not in effect. The channel is, as it is switched.
        let mut from = plain();
        from.config = Ok((config::parse_config("token = \"t\"\nport = 1\napi_enabled = true\nupdate_channel = \"rc\"").unwrap(), 0));
        from.running = Some(config::parse_config("token = \"t\"\nport = 2").unwrap());
        let file = assemble(&from, &Secrets::default());
        assert_eq!((&file["config"]["settings"]["port"], &file["product"]["channel"]), (&json!(1), &json!("rc")));
        assert_eq!(file["config"]["in_effect_after_a_restart"], json!(["port", "api_enabled"]));
        // It cannot be read any more: what the server runs with is said.
        from.config = Err("it is not a valid config".into());
        let file = assemble(&from, &Secrets::default());
        assert_eq!((&file["config"]["settings"]["port"], &file["config"]["error"]), (&json!(2), &json!("it is not a valid config")));
        assert_eq!(file["config"]["unknown_keys"], Value::Null);
    }

    /// A config that cannot be used: with a server, whose token is known,
    /// the file is written and quotes nothing; without one, nothing is.
    #[test]
    fn without_a_token_to_look_for_nothing_is_written() {
        let d = Dir::new();
        d.write("config.toml", "token = \"broken-marker\" trailing\n");
        d.write("profiles.json", "{ broken-private-marker");
        let why = export(d.asked(Server::Stopped)).unwrap_err();
        assert!(why.starts_with("the config cannot be used: it is not a valid config") && !why.contains("marker"), "{why}");
        assert!(d.files().is_empty());
        let running = Some(config::parse_config(&format!("token = \"{TOKEN}\"")).unwrap());
        let path = export(Asked { running, ..d.asked(Server::Serving(Vec::new())) }).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(!text.contains("marker"), "{text}");
        assert!(text.contains("NOT the private values"), "a check that was not made is said: {text}");
        // (And what cannot be read is left as it is.)
        assert_eq!(std::fs::read_to_string(d.0.join("profiles.json")).unwrap(), "{ broken-private-marker");
    }

    #[test]
    fn the_install_is_said_and_its_update_record_is_only_read() {
        let mut from = plain();
        let mut run = Run::new("r1", "0.5.6", "0.5.7", 5);
        run.detail = Some("detail-marker".into());
        from.install = Some(Install {
            dir: PathBuf::from("/opt/bt"),
            slot: Some(Slot::B),
            selection: Ok(Selection::new(Slot::B, Some(Slot::A)).unwrap()),
            launch: Some(install::LaunchInfo { launcher_version: "0.5.0".into(), entry: "bt".into(), id: "id-marker".into(), slot: "b".into(), reason: "confirmed".into() }),
            last_update: Ok(Some(run)),
        });
        let file = assemble(&from, &Secrets::default());
        assert_eq!(
            file["install"],
            json!({
                "dir": "/opt/bt", "running_slot": "b", "selection": { "confirmed": "b", "previous": "a" },
                "launcher": { "version": "0.5.0", "entry": "bt", "reason": "confirmed" },
                "last_update": { "from_version": "0.5.6", "to_version": "0.5.7", "started_at_ms": 5, "phase": "checking", "update": "pending", "service": "pending", "recovery": "not_needed" },
            })
        );
        // A record that is not understood stays (an updater would move it).
        let d = Dir::new();
        let record = Journal::path_in(&d.0);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        assert_eq!(Journal::last_run(&d.0), Ok(None));
        std::fs::write(&record, "{\"format\":99}").unwrap();
        assert!(Journal::last_run(&d.0).is_err());
        assert_eq!(std::fs::read_to_string(&record).unwrap(), "{\"format\":99}");
    }

    #[test]
    fn a_file_is_never_written_over() {
        let d = Dir::new();
        for (text, expected) in [("1", "x.json"), ("2", "x-2.json"), ("3", "x-3.json")] {
            assert_eq!(write_new(&dir(&d.0), "x", text.as_bytes()).unwrap(), dir(&d.0).join(expected));
        }
        assert_eq!(d.files(), ["x-2.json", "x-3.json", "x.json"]);
        assert_eq!(std::fs::read_to_string(dir(&d.0).join("x.json")).unwrap(), "1");
        // It cannot be written: said, and nothing is left behind.
        std::fs::write(d.0.join("in the way"), "").unwrap();
        assert!(write_new(&d.0.join("in the way"), "x", b"1").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_its_owners_only() {
        use std::os::unix::fs::PermissionsExt;
        let d = Dir::new();
        let path = write_new(&dir(&d.0), "x", b"1").unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir(&d.0)), mode(&path)), (0o700, 0o600));
    }
}
