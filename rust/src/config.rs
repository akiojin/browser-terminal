//! `config.toml` — same file, same directory and same lenient reading as the
//! Node server (`loadOrCreateConfig` in `src/server.js`; BT-006 FR-1..FR-4,
//! FR-12). A value of the wrong type falls back to its default instead of
//! failing the start; only invalid TOML and an empty token are errors.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 17337;
pub const DEFAULT_BIND: &str = "127.0.0.1";
pub const DEFAULT_SCROLLBACK: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub port: u16,
    pub token: String,
    pub bind: String,
    pub machine_label: Option<String>,
    pub shell: Option<String>,
    pub scrollback_bytes: usize,
    /// The agent API (`/api/*`) answers only when this is on.
    pub api_enabled: bool,
    /// Mirror the sessions to `sessions.json` and restore them at start.
    pub persist_sessions: bool,
    /// Where the audit log goes instead of `audit.log` in the config dir.
    pub audit_log: Option<String>,
    /// `update_channel = "rc"` opts in to release candidates (BT-002
    /// FR-2); anything else is the stable channel.
    pub update_channel: Option<String>,
    /// `tray_enabled = false` starts no tray icon (BT-005); anything else,
    /// and no key at all, starts one.
    pub tray_enabled: bool,
    /// `[[profiles]]`: the shells a new tab can be opened with besides
    /// the one of `shell` (BT-006 FR-28).
    pub profiles: Vec<ProfileConfig>,
    /// `experiments = ["<id>", …]`: the names as they are written, known
    /// or not. What is on is [`crate::experiments`]'s to say.
    pub experiments: Vec<String>,
}

/// One `[[profiles]]` table: a shell with a name.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileConfig {
    pub name: String,
    pub program: String,
    /// `None`: not written — the program gets what this product gives
    /// that shell. Written, they are passed as they are.
    pub args: Option<Vec<String>>,
    pub cwd: Option<String>,
}

/// The longest name a profile can have, in characters.
pub const MAX_PROFILE_NAME: usize = 64;

/// The profiles of a config: each `[[profiles]]` table that has a name and
/// a program. One that is malformed is left out alone, and the first of a
/// name is the one of that name.
fn parse_profiles(value: Option<&toml::Value>) -> Vec<ProfileConfig> {
    let Some(toml::Value::Array(tables)) = value else { return Vec::new() };
    let mut profiles: Vec<ProfileConfig> = Vec::new();
    for table in tables {
        let toml::Value::Table(table) = table else { continue };
        let text = |key: &str| match table.get(key) {
            Some(toml::Value::String(s)) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
            _ => None,
        };
        let (Some(name), Some(program)) = (text("name"), text("program")) else { continue };
        if name.chars().count() > MAX_PROFILE_NAME || name.chars().any(char::is_control) || profiles.iter().any(|p| p.name == name) {
            continue;
        }
        let args = match table.get("args") {
            None => None,
            Some(toml::Value::Array(items)) => {
                let strings: Vec<String> = items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
                if strings.len() != items.len() {
                    continue;
                }
                Some(strings)
            }
            Some(_) => continue,
        };
        profiles.push(ProfileConfig { name, program, args, cwd: text("cwd") });
    }
    profiles
}

/// The names in `experiments`; `None`: it is not a list of names.
fn experiment_names(value: &toml::Value) -> Option<Vec<String>> {
    value.as_array()?.iter().map(|name| name.as_str().map(str::to_string)).collect()
}

impl Config {
    /// "Developer mode" of the tray: the release-candidate channel is on
    /// (BT-005 FR-23). Everything that is there for developers only asks
    /// this and nothing else.
    pub fn developer_mode(&self) -> bool {
        self.update_channel.as_deref() == Some("rc")
    }
}

#[derive(Debug)]
pub struct Loaded {
    pub cfg: Config,
    /// The directory holding `config.toml` (the config directory).
    pub dir: PathBuf,
    /// True when the file did not exist and was created by this call.
    pub created: bool,
}

/// The config path the Node server uses on this platform.
pub fn default_config_path() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("AppData").join("Roaming"))
    } else if cfg!(target_os = "macos") {
        home_dir().join("Library").join("Application Support")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".config"))
    };
    base.join("browser-terminal").join("config.toml")
}

/// The user's home directory (the start cwd of a new session).
pub fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Parse the text of a config file.
pub fn parse_config(text: &str) -> Result<Config, String> {
    let raw: toml::Table = text.parse().map_err(|e| format!("invalid TOML: {e}"))?;
    let string = |key: &str| -> Option<String> {
        match raw.get(key)? {
            toml::Value::String(s) => Some(s.clone()),
            // Node does String(value): a bare number or boolean still reads.
            toml::Value::Integer(i) => Some(i.to_string()),
            toml::Value::Float(f) => Some(f.to_string()),
            toml::Value::Boolean(b) => Some(b.to_string()),
            _ => None,
        }
    };
    let port = match raw.get("port") {
        Some(toml::Value::Integer(i)) if (1..=65535).contains(i) => *i as u16,
        _ => DEFAULT_PORT,
    };
    let scrollback_bytes = match raw.get("scrollback_bytes") {
        Some(toml::Value::Integer(i)) if *i >= 0 => *i as usize,
        Some(toml::Value::Float(f)) if f.is_finite() && *f >= 0.0 => *f as usize,
        _ => DEFAULT_SCROLLBACK,
    };
    let cfg = Config {
        port,
        token: string("token").unwrap_or_default(),
        bind: match raw.get("bind") {
            Some(toml::Value::String(s)) if !s.is_empty() => s.clone(),
            _ => DEFAULT_BIND.to_string(),
        },
        machine_label: string("machine_label"),
        shell: string("shell").filter(|s| !s.is_empty()),
        scrollback_bytes,
        // Only a literal `true` switches the API on.
        api_enabled: raw.get("api_enabled") == Some(&toml::Value::Boolean(true)),
        // On unless the key is there and is anything but `true`.
        persist_sessions: raw.get("persist_sessions").is_none_or(|v| v == &toml::Value::Boolean(true)),
        audit_log: string("audit_log").filter(|s| !s.is_empty()),
        update_channel: string("update_channel").filter(|s| !s.is_empty()),
        tray_enabled: raw.get("tray_enabled") != Some(&toml::Value::Boolean(false)),
        profiles: parse_profiles(raw.get("profiles")),
        experiments: raw.get("experiments").and_then(experiment_names).unwrap_or_default(),
    };
    if cfg.token.is_empty() {
        return Err("config has an empty token".to_string());
    }
    Ok(cfg)
}

/// The keys of a config. (`idle_timeout_minutes` is the Node server's: it
/// is written into every new config and read by nobody.)
const KEYS: &[&str] = &[
    "port", "token", "bind", "machine_label", "shell", "scrollback_bytes", "api_enabled", "persist_sessions", "audit_log",
    "update_channel", "tray_enabled", "profiles", "experiments", "idle_timeout_minutes",
];

/// How many keys in the text of a config are none of its keys. Only how
/// many: nobody knows what they hold.
pub fn unknown_keys(text: &str) -> usize {
    text.parse::<toml::Table>().map_or(0, |raw| raw.keys().filter(|key| !KEYS.contains(&key.as_str())).count())
}

/// Two UUIDs without dashes, as the Node server generates it.
fn generate_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

/// Write a freshly created config. It holds the token, so on POSIX it is
/// readable by its owner only, as the Node server writes it (mode 0600).
fn write_new_private(path: &Path, text: &str) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    options.open(path)?.write_all(text.as_bytes())
}

/// The comment at the end of a line `key = value`, with the space before
/// it; empty when there is none.
fn comment_of(line: &str) -> &str {
    // (A `#` can be in a string: the comment is where the line reads
    // without the rest.)
    let at = line.match_indices('#').map(|(at, _)| at).find(|&at| line[..at].parse::<toml::Table>().is_ok());
    at.map_or("", |at| line[line[..at].trim_end().len()..].trim_end())
}

/// `text` — a config file — with the line of `key` saying `value`, or
/// with no such line. Every other line stays as it is, byte for byte.
fn with_root_key(text: &str, key: &str, value: Option<&str>) -> String {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let is_key = |line: &str| line.trim_start().strip_prefix(key).is_some_and(|rest| rest.trim_start().starts_with('='));
    let is_table = |line: &str| line.trim_start().starts_with('[');
    let mut wanted = value.map(|value| format!("{key} = {value}"));
    let mut out = String::new();
    // The key belongs to the root table: before the first `[table]`.
    let mut in_root = true;
    for line in text.split_inclusive('\n') {
        if in_root && is_table(line) {
            if let Some(wanted) = wanted.take() {
                out.push_str(&format!("{wanted}{eol}"));
            }
            in_root = false;
        }
        if in_root && is_key(line) {
            if let Some(wanted) = wanted.take() {
                out.push_str(&format!("{wanted}{}{eol}", comment_of(line)));
            }
            continue;
        }
        out.push_str(line);
    }
    if let Some(wanted) = wanted {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(&format!("{wanted}{eol}"));
    }
    out
}

/// Change the line of `key` in the config file at `path`. `change` is
/// given what the file says and answers with the value the key is to
/// have, or `None` for no such key. The file is replaced only by a text
/// that reads as the same config with exactly that change; otherwise it
/// is left.
fn set_root_key(path: &Path, key: &str, change: impl FnOnce(&toml::Table) -> Result<Option<toml::Value>, String>) -> Result<(), String> {
    // One change at a time: each is made to what the one before wrote.
    static CHANGING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = CHANGING.lock().unwrap();
    let text = fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    // (What is wrong with a config quotes the config: not repeated here.)
    let invalid = || format!("{} is not a valid config; it was not changed", path.display());
    parse_config(&text).map_err(|_| invalid())?;
    let mut table: toml::Table = text.parse().map_err(|_| invalid())?;
    let value = change(&table)?;
    if table.get(key) == value.as_ref() {
        return Ok(());
    }
    let changed = with_root_key(&text, key, value.as_ref().map(toml::Value::to_string).as_deref());
    match value {
        Some(value) => table.insert(key.to_string(), value),
        None => table.remove(key),
    };
    // (As texts: a `nan` somewhere in the file is not equal to itself.)
    if changed.parse::<toml::Table>().map(|table| table.to_string()).ok() != Some(table.to_string()) {
        return Err(format!("the config could not be changed line by line; set {key} in the file by hand"));
    }
    let temporary = path.with_extension("toml.new");
    write_new_private(&temporary, &changed)
        .and_then(|()| fs::rename(&temporary, path))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Switch the release-candidate channel in the config file at `path` on
/// (`update_channel = "rc"`) or off (no such key).
pub fn set_update_channel(path: &Path, rc: bool) -> Result<(), String> {
    set_root_key(path, "update_channel", |_| Ok(rc.then(|| "rc".into())))
}

/// Switch the experiment `id` in the config file at `path` on (its name
/// is in `experiments`) or off (it is not; no name left: no such key).
/// The other names stay, also those this version does not know.
pub fn set_experiment(path: &Path, id: &str, on: bool) -> Result<(), String> {
    set_root_key(path, "experiments", |table| {
        let mut names = match table.get("experiments") {
            None => Vec::new(),
            Some(value) => experiment_names(value).ok_or("experiments in the config is not a list of names; the file was not changed")?,
        };
        if !on {
            names.retain(|name| name != id);
        } else if !names.iter().any(|name| name == id) {
            names.push(id.to_string());
        }
        Ok((!names.is_empty()).then(|| names.into()))
    })
}

/// Read the config, creating it (with a fresh token, in the Node server's
/// layout) when it does not exist yet.
///
/// Creating the file is normal-start behaviour only: a candidate in trial
/// mode must neither create nor change it (BT-003 FR-14, BT-006 FR-16).
/// Trial mode is not part of this slice; when it lands it must call a
/// read-only variant of this function.
pub fn load_or_create(path: &Path) -> Result<Loaded, String> {
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    match fs::read_to_string(path) {
        Ok(text) => Ok(Loaded { cfg: parse_config(&text)?, dir, created: false }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let cfg = Config {
                port: DEFAULT_PORT,
                token: generate_token(),
                bind: DEFAULT_BIND.to_string(),
                machine_label: None,
                shell: None,
                scrollback_bytes: DEFAULT_SCROLLBACK,
                api_enabled: false,
                persist_sessions: true,
                audit_log: None,
                update_channel: None,
                tray_enabled: true,
                profiles: Vec::new(),
                experiments: Vec::new(),
            };
            let text = format!(
                "port = {}\ntoken = \"{}\"\nbind = \"{}\"\napi_enabled = false\ntray_enabled = true\n\
                 persist_sessions = true\nscrollback_bytes = {}\nidle_timeout_minutes = 0\n",
                cfg.port, cfg.token, cfg.bind, cfg.scrollback_bytes
            );
            write_new_private(path, &text).map_err(|e| e.to_string())?;
            Ok(Loaded { cfg, dir, created: true })
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Read the config without creating or changing anything: a candidate on
/// trial (BT-002 FR-18). A config that is not there is an error — the
/// trial then never reports ready.
pub fn load_existing(path: &Path) -> Result<Loaded, LoadError> {
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let text = fs::read_to_string(path).map_err(|e| LoadError::Unreadable(e.to_string()))?;
    Ok(Loaded { cfg: parse_config(&text).map_err(LoadError::Invalid)?, dir, created: false })
}

/// Why [`load_existing`] has no config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// The file could not be read. The reason is the system's: it says
    /// nothing of what the file holds.
    Unreadable(String),
    /// The file was read and is not a config. The reason QUOTES THE FILE —
    /// the parser shows the line it stumbled over, and that line can be
    /// the one with the token. For a person at a console; never for a
    /// file that stays (see [`LoadError::without_content`]).
    Invalid(String),
}

impl LoadError {
    /// The reason with nothing of the file's content in it: what may be
    /// written to a log that is kept.
    pub fn without_content(&self) -> String {
        match self {
            LoadError::Unreadable(why) => format!("it cannot be read: {why}"),
            LoadError::Invalid(_) => {
                "it is not a valid config (what is wrong with it quotes the file and is not written here)".to_string()
            }
        }
    }
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Unreadable(why) | LoadError::Invalid(why) => f.write_str(why),
        }
    }
}

/// The name sent in the session hello: `machine_label` when set
/// to something non-blank, else the OS hostname (BT-006 FR-28).
pub fn resolve_machine_label(cfg: &Config) -> String {
    match cfg.machine_label.as_deref().map(str::trim) {
        Some(label) if !label.is_empty() => label.to_string(),
        _ => gethostname::gethostname().to_string_lossy().into_owned(),
    }
}

/// The Node server's token check: an `Authorization` header equal to
/// `Bearer <token>` or to the bare token, or a `token` query parameter
/// equal to the token.
pub fn authorized(cfg: &Config, authorization: Option<&str>, query_token: Option<&str>) -> bool {
    if let Some(h) = authorization {
        if h.strip_prefix("Bearer ") == Some(cfg.token.as_str()) || h == cfg.token {
            return true;
        }
    }
    query_token == Some(cfg.token.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tray_is_on_unless_the_config_says_false() {
        let tray = |extra: &str| parse_config(&format!("token = \"t\"\n{extra}")).unwrap().tray_enabled;
        assert!(tray(""));
        assert!(tray("tray_enabled = true\n"));
        assert!(!tray("tray_enabled = false\n"));
    }

    /// The tray's "Developer mode": one line comes or goes, the rest of
    /// the file — comments, tables, line endings — stays.
    #[test]
    fn the_channel_is_switched_by_one_line() {
        let channel_line = |text: &str, rc: bool| with_root_key(text, "update_channel", rc.then_some("\"rc\""));
        let plain = "# mine\nport = 18000\ntoken = \"t\"\n";
        let on = channel_line(plain, true);
        assert_eq!(on, "# mine\nport = 18000\ntoken = \"t\"\nupdate_channel = \"rc\"\n");
        assert_eq!(channel_line(&on, true), on);
        assert_eq!(channel_line(&on, false), plain);
        assert_eq!(channel_line(plain, false), plain);
        // An existing value is replaced where it stands.
        assert_eq!(channel_line("update_channel=\"stable\"\ntoken = \"t\"\n", true), "update_channel = \"rc\"\ntoken = \"t\"\n");
        // Before the first table, never inside it; a table's own key of
        // that name is not the root's.
        let tabled = "token = \"t\"\r\n\r\n[other]\r\nupdate_channel = \"x\"\r\n";
        let on = channel_line(tabled, true);
        assert_eq!(on, "token = \"t\"\r\n\r\nupdate_channel = \"rc\"\r\n[other]\r\nupdate_channel = \"x\"\r\n");
        assert_eq!(parse_config(&on).unwrap().update_channel.as_deref(), Some("rc"));
        assert_eq!(channel_line(&on, false), tabled);
        // No newline at the end.
        assert_eq!(channel_line("token = \"t\"", true), "token = \"t\"\nupdate_channel = \"rc\"\n");
    }

    /// BT-006 FR-13, FR-35: the line of the experiments comes, changes
    /// and goes; everything else in the file stays, byte for byte.
    #[test]
    fn an_experiment_is_switched_by_one_line() {
        let dir = std::env::temp_dir().join(format!("bt-config-experiments-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let set = |text: &str, id: &str, on: bool| {
            fs::write(&path, text).unwrap();
            let answer = set_experiment(&path, id, on);
            assert!(!path.with_extension("toml.new").exists());
            answer.map(|()| fs::read_to_string(&path).unwrap())
        };
        // Comments, CRLF, a table with a key of that name, no newline at the end.
        let plain = "# mine\r\ntoken = \"t\" # the token\r\n\r\n[other]\r\nexperiments = [\"x\"]\r\nlast = 1";
        let on = set(plain, "sample", true).unwrap();
        assert_eq!(on, "# mine\r\ntoken = \"t\" # the token\r\n\r\nexperiments = [\"sample\"]\r\n[other]\r\nexperiments = [\"x\"]\r\nlast = 1");
        assert_eq!(parse_config(&on).unwrap().experiments, ["sample"]);
        assert_eq!(set(&on, "sample", true).unwrap(), on);
        assert_eq!(set(&on, "sample", false).unwrap(), plain);
        assert_eq!(set(plain, "sample", false).unwrap(), plain);
        assert_eq!(set("token = \"t\"", "sample", true).unwrap(), "token = \"t\"\nexperiments = [\"sample\"]\n");
        // A line that is there is changed where it stands. The names this
        // version does not know stay, and so does the line's own comment.
        for (line, on, off) in [
            ("experiments=[]", "experiments = [\"sample\"]", None),
            ("  experiments = ['old']", "experiments = [\"old\", \"sample\"]", Some("experiments = [\"old\"]")),
            ("experiments\t= [ \"a#b\", ] # mine", "experiments = [\"a#b\", \"sample\"] # mine", Some("experiments = [\"a#b\"] # mine")),
        ] {
            let file = |line: &str| format!("{line}\ntoken = \"t\"\n# end\n");
            assert_eq!(set(&file(line), "sample", true).unwrap(), file(on), "{line}");
            let off = off.map_or("token = \"t\"\n# end\n".to_string(), file);
            assert_eq!(set(&file(on), "sample", false).unwrap(), off, "{line}");
        }
        // What this way of changing a line would damage is left alone:
        // several lines, a quoted key, something else than names, a line
        // that is inside a text.
        for text in [
            "experiments = [\n  \"old\", # why\n]\ntoken = \"t\"\n",
            "\"experiments\" = [\"old\"]\ntoken = \"t\"\n",
            "experiments = \"old\"\ntoken = \"t\"\n",
            "experiments = [\"old\", 1]\ntoken = \"t\"\n",
            "experiments.old = true\ntoken = \"t\"\n",
            "token = \"t\"\nmore = [\n  [1],\n]\n",
            "token = \"t\"\nnote = \"\"\"\nexperiments = [\"old\"]\n\"\"\"\n",
            "token = \"s3cret\" trailing\n",
        ] {
            let why = set(text, "sample", true).unwrap_err();
            assert!(!why.contains("s3cret"), "{why}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        // A text that only looks like the key, beside the key: neither is touched.
        let both = "token = \"t\"\nnote = \"\"\"\nexperiments = [\"sample\"]\n\"\"\"\nexperiments = [\"sample\"]\n";
        set(both, "sample", false).unwrap_err();
        assert_eq!(fs::read_to_string(&path).unwrap(), both);
        // Nothing to change: nothing is written, whatever the spelling.
        let spread = "experiments = [\n  \"sample\",\n]\ntoken = \"t\"\n";
        assert_eq!(set(spread, "sample", true).unwrap(), spread);
        assert_eq!(set("token = \"t\"\nx = nan\n", "sample", true).unwrap(), "token = \"t\"\nx = nan\nexperiments = [\"sample\"]\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_channel_is_written_only_into_a_config_that_reads() {
        let dir = std::env::temp_dir().join(format!("bt-config-channel-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, "port = 18000\ntoken = \"t\"\n").unwrap();
        set_update_channel(&path, true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "port = 18000\ntoken = \"t\"\nupdate_channel = \"rc\"\n");
        set_update_channel(&path, false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "port = 18000\ntoken = \"t\"\n");
        // A file that does not read is left alone, and the reason quotes
        // nothing of it.
        let broken = "token = \"s3cret\" trailing\n";
        fs::write(&path, broken).unwrap();
        let why = set_update_channel(&path, true).unwrap_err();
        assert!(why.contains("not a valid config") && !why.contains("s3cret"), "{why}");
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
        assert!(!path.with_extension("toml.new").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The parser quotes the line it could not read — with the token, if
    /// that is the line. What goes to a kept log quotes nothing.
    #[test]
    fn a_config_that_cannot_be_used_is_reported_without_its_content_for_a_log() {
        let dir = std::env::temp_dir().join(format!("bt-config-load-error-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let secret = "s3cret-token-0123456789";
        let broken = [
            format!("port = 18000\ntoken = \"{secret}\" trailing\n"),
            format!("port = 18000\ntoken = \"{secret}\nbind = \"127.0.0.1\"\n"),
            format!("token = \"{secret}\"\n[unclosed\n"),
            format!("token = \"{secret}\"\ntoken = \"{secret}\"\n"),
        ];
        for text in &broken {
            fs::write(&path, text).unwrap();
            let error = load_existing(&path).unwrap_err();
            assert!(matches!(error, LoadError::Invalid(_)), "{text:?}: {error:?}");
            let logged = error.without_content();
            assert!(!logged.contains(secret) && !logged.contains("token"), "{text:?}: {logged}");
            assert!(logged.starts_with("it is not a valid config"), "{logged}");
        }
        // The premise: the full reason does quote the file.
        fs::write(&path, &broken[0]).unwrap();
        assert!(load_existing(&path).unwrap_err().to_string().contains(secret));

        fs::remove_file(&path).unwrap();
        let missing = load_existing(&path).unwrap_err();
        assert!(matches!(missing, LoadError::Unreadable(_)), "{missing:?}");
        assert!(missing.without_content().starts_with("it cannot be read: "), "{missing:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn profiles_are_read_and_one_that_is_malformed_is_left_out_alone() {
        // BT-006 FR-28.
        let cfg = parse_config(
            r#"
token = "t"
shell = "pwsh"

[[profiles]]
name = "cmd"
program = "cmd.exe"

[[profiles]]
name = " Ubuntu "
program = "wsl.exe"
args = ["-d", "Ubuntu"]
cwd = "C:\\work"

[[profiles]]
name = "no program"

[[profiles]]
program = "no-name.exe"

[[profiles]]
name = ""
program = "empty-name.exe"

[[profiles]]
name = "bad args"
program = "x.exe"
args = ["a", 1]

[[profiles]]
name = "args not a list"
program = "x.exe"
args = "-l"

[[profiles]]
name = "cmd"
program = "second-of-the-name.exe"

[[profiles]]
name = "empty args"
program = "python3"
args = []
cwd = 5
"#,
        )
        .unwrap();
        let p = |name: &str, program: &str, args: Option<&[&str]>, cwd: Option<&str>| ProfileConfig {
            name: name.into(),
            program: program.into(),
            args: args.map(|a| a.iter().map(|s| s.to_string()).collect()),
            cwd: cwd.map(str::to_string),
        };
        assert_eq!(
            cfg.profiles,
            [
                p("cmd", "cmd.exe", None, None),
                p("Ubuntu", "wsl.exe", Some(&["-d", "Ubuntu"]), Some("C:\\work")),
                p("empty args", "python3", Some(&[]), None),
            ]
        );
        assert_eq!(cfg.shell.as_deref(), Some("pwsh"), "the shell of + is as before");
        // None, or something that is no list of tables: no profiles, and the config is read.
        assert_eq!(parse_config("token = \"t\"\n").unwrap().profiles, []);
        assert_eq!(parse_config("token = \"t\"\nprofiles = \"cmd\"\n").unwrap().profiles, []);
        assert_eq!(parse_config("token = \"t\"\nprofiles = [1, \"x\"]\n").unwrap().profiles, []);
        // A name is a line of at most 64 characters.
        let long = format!("token = \"t\"\n[[profiles]]\nname = \"{}\"\nprogram = \"x\"\n[[profiles]]\nname = \"a\\nb\"\nprogram = \"x\"\n", "n".repeat(65));
        assert_eq!(parse_config(&long).unwrap().profiles, []);
    }

    #[test]
    fn reads_a_node_written_config() {
        let cfg = parse_config(
            "port = 18000\ntoken = \"abc\"\nbind = \"127.0.0.1\"\napi_enabled = false\n\
             tray_enabled = true\npersist_sessions = true\nscrollback_bytes = 4096\nidle_timeout_minutes = 0\n",
        )
        .unwrap();
        assert_eq!(cfg.port, 18000);
        assert_eq!(cfg.token, "abc");
        assert_eq!(cfg.bind, "127.0.0.1");
        assert_eq!(cfg.scrollback_bytes, 4096);
        assert_eq!(cfg.shell, None);
    }

    #[test]
    fn missing_keys_take_the_defaults() {
        let cfg = parse_config("token = \"t\"\n").unwrap();
        assert_eq!(cfg.port, DEFAULT_PORT);
        assert_eq!(cfg.bind, DEFAULT_BIND);
        assert_eq!(cfg.scrollback_bytes, DEFAULT_SCROLLBACK);
        assert!(!cfg.api_enabled);
        assert!(cfg.persist_sessions);
        assert_eq!(cfg.audit_log, None);
    }

    #[test]
    fn the_switches_need_a_literal_true() {
        let cfg =
            parse_config("token = \"t\"\napi_enabled = true\npersist_sessions = false\naudit_log = \"a.log\"\n").unwrap();
        assert!(cfg.api_enabled);
        assert!(!cfg.persist_sessions);
        assert_eq!(cfg.audit_log.as_deref(), Some("a.log"));
        // Anything but `true` is off — for persist_sessions too, once the
        // key is present (`raw.persist_sessions === true`).
        let cfg = parse_config("token = \"t\"\napi_enabled = \"true\"\npersist_sessions = 1\n").unwrap();
        assert!(!cfg.api_enabled);
        assert!(!cfg.persist_sessions);
    }

    #[test]
    fn mistyped_values_fall_back_to_defaults() {
        // BT-006 AC-2: the start survives, the value drops to its default.
        let cfg = parse_config(
            "token = \"t\"\nport = \"not a port\"\nscrollback_bytes = \"big\"\nbind = 5\nshell = [1]\n",
        )
        .unwrap();
        assert_eq!(cfg.port, DEFAULT_PORT);
        assert_eq!(cfg.scrollback_bytes, DEFAULT_SCROLLBACK);
        assert_eq!(cfg.bind, DEFAULT_BIND);
        assert_eq!(cfg.shell, None);
        assert_eq!(parse_config("token = \"t\"\nport = 70000\n").unwrap().port, DEFAULT_PORT);
    }

    #[test]
    fn a_numeric_token_reads_as_its_text() {
        assert_eq!(parse_config("token = 12345\n").unwrap().token, "12345");
    }

    #[test]
    fn empty_or_missing_token_is_an_error() {
        assert_eq!(parse_config("port = 1\n").unwrap_err(), "config has an empty token");
        assert_eq!(parse_config("token = \"\"\n").unwrap_err(), "config has an empty token");
    }

    #[test]
    fn invalid_toml_is_an_error() {
        assert!(parse_config("token = \n").unwrap_err().starts_with("invalid TOML"));
    }

    #[test]
    fn token_check_matches_the_node_server() {
        let cfg = parse_config("token = \"secret\"\n").unwrap();
        assert!(authorized(&cfg, Some("Bearer secret"), None));
        assert!(authorized(&cfg, Some("secret"), None));
        assert!(authorized(&cfg, None, Some("secret")));
        assert!(authorized(&cfg, Some("Bearer wrong"), Some("secret")));
        assert!(!authorized(&cfg, Some("Bearer wrong"), None));
        assert!(!authorized(&cfg, Some("bearer secret"), None));
        assert!(!authorized(&cfg, None, Some("")));
        assert!(!authorized(&cfg, None, None));
    }

    #[test]
    fn machine_label_overrides_the_hostname() {
        let mut cfg = parse_config("token = \"t\"\nmachine_label = \"  desk  \"\n").unwrap();
        assert_eq!(resolve_machine_label(&cfg), "desk");
        cfg.machine_label = Some("   ".into());
        assert_eq!(resolve_machine_label(&cfg), gethostname::gethostname().to_string_lossy());
    }

    #[test]
    fn creates_a_missing_config_that_reads_back() {
        let dir = std::env::temp_dir().join(format!("bt-config-test-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("config.toml");
        let first = load_or_create(&path).unwrap();
        assert!(first.created);
        assert_eq!(first.cfg.token.len(), 64);
        let second = load_or_create(&path).unwrap();
        assert!(!second.created);
        assert_eq!(second.cfg, first.cfg);
        assert_eq!(second.dir, dir);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_created_config_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("bt-config-test-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("config.toml");
        load_or_create(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }
}
