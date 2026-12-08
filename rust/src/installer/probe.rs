//! Step 3 of the switch (BT-007 FR-9, AC-4): the Rust version, started
//! for a look and nothing else, while the Node version goes on serving.
//!
//! `browser-terminal --switch-probe <report file>` reads the config (and
//! never creates one), reads the store the Node version wrote and says
//! what a start would restore from it, checks that a console can be
//! started, binds a port — and ends. The port is one the system picks on
//! the loopback (`127.0.0.1:0`): the real port is the Node version's until
//! step 4, and whether the Rust version gets it is what step 5 finds out.
//! Nothing in the config directory is created, changed or moved; no shell
//! of the user's is started; no session is restored. The report goes to
//! the file the installer names, outside the config directory.

use crate::config;
use crate::store;
use crate::update::trial;
use crate::update::verdict::StoreReport;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, Instant};

pub const ARG: &str = "--switch-probe";
pub const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub version: String,
    /// The loopback port that was bound for the look.
    pub port: u16,
    pub store: StoreReport,
    /// The names of the sessions a start would restore, in store order.
    pub sessions: Vec<String>,
    /// A console could be started.
    pub pty_ok: bool,
}

impl Report {
    /// `Err`: why the switch does not go on with this.
    pub fn acceptable(&self) -> Result<(), String> {
        if let StoreReport::NeedsSettingAside { why } = &self.store {
            return Err(format!("the Rust version cannot read the store the Node version wrote ({why}); it was left as it is"));
        }
        if !self.pty_ok {
            return Err("the Rust version could not start a console on this machine".to_string());
        }
        Ok(())
    }
}

/// Take the look. Changes nothing.
pub fn look(config_file: &Path) -> Result<Report, String> {
    let loaded = config::load_existing(config_file).map_err(|e| format!("the config {}: {}", config_file.display(), e.without_content()))?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| format!("no port could be bound on the loopback: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let reading = loaded.cfg.persist_sessions.then(|| store::read_store(&store::store_path(&loaded.dir)));
    let sessions = reading
        .as_ref()
        .map(|reading| reading.plan.sessions.iter().map(|session| session.user_name.clone().unwrap_or_else(|| session.name.clone())).collect())
        .unwrap_or_default();
    let pty_ok = trial::pty_probe(crate::pty::native_backend().as_ref(), Duration::from_secs(10));
    Ok(Report { version: crate::update::build::version().to_string(), port, store: trial::store_report(reading.as_ref()), sessions, pty_ok })
}

/// `--switch-probe <file>` as the only arguments: look, write the report
/// to `file` (whole or not at all) and end — 0 with a report, 1 without.
pub fn answer_switch_probe() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(ARG)) {
        return;
    }
    let (Some(file), None) = (args.next(), args.next()) else {
        eprintln!("{ARG} needs the report file and nothing else");
        std::process::exit(2);
    };
    let done = look(&config::default_config_path()).and_then(|report| {
        let bytes = serde_json::to_vec_pretty(&report).expect("a report is plain data");
        crate::update::journal::write_atomically(Path::new(&file), &bytes).map_err(|e| format!("the report cannot be written: {e}"))
    });
    match done {
        Ok(()) => std::process::exit(0),
        Err(why) => {
            eprintln!("{why}");
            std::process::exit(1);
        }
    }
}

/// Start `product` for the look and return its report.
pub fn run(product: &Path, timeout: Duration) -> Result<Report, String> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let file = std::env::temp_dir().join(format!("bt-switch-probe-{}-{nanos}.json", std::process::id()));
    let result = run_into(product, &file, timeout);
    let _ = std::fs::remove_file(&file);
    result
}

fn run_into(product: &Path, file: &Path, timeout: Duration) -> Result<Report, String> {
    let mut command = std::process::Command::new(product);
    command.arg(ARG).arg(file).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    let mut child = command.spawn().map_err(|e| format!("{} cannot be started: {e}", product.display()))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("the Rust version did not finish its look within {} s", timeout.as_secs()));
            }
            Err(e) => return Err(format!("the Rust version cannot be waited for: {e}")),
        }
    };
    if !status.success() {
        let mut said = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut stderr, &mut said);
        }
        return Err(format!("the Rust version's look failed: {}", said.trim()));
    }
    let bytes = std::fs::read(file).map_err(|e| format!("the Rust version left no report: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("the Rust version's report is not understood: {e}"))
}

#[cfg(test)]
mod tests {
    use super::super::testing::Scratch;
    use super::*;

    fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>, std::time::SystemTime)> {
        let mut found: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| (entry.file_name().to_string_lossy().into_owned(), std::fs::read(entry.path()).unwrap(), entry.metadata().unwrap().modified().unwrap()))
            .collect();
        found.sort();
        found
    }

    fn config_dir(root: &Path, store: Option<&str>) -> std::path::PathBuf {
        let dir = root.join("設定 dir");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), "port = 17999\ntoken = \"probe-test-token-0123456789\"\npersist_sessions = true\n").unwrap();
        if let Some(store) = store {
            std::fs::write(dir.join("sessions.json"), store).unwrap();
        }
        dir
    }

    /// AC-4: the plan comes from the store the Node version wrote, and the
    /// config directory is byte for byte (and time for time) what it was.
    #[test]
    fn the_look_reports_the_plan_and_changes_nothing() {
        let root = Scratch::new("probe");
        let store = r#"{"version":1,"sessions":[{"id":"a1","name":"one","user_name":"build","cwd":"C:\\","alive":true,"scrollback":""},{"id":"b2","name":"two","cwd":"C:\\","alive":true,"scrollback":""}]}"#;
        let dir = config_dir(root.path(), Some(store));
        let before = snapshot(&dir);
        let report = look(&dir.join("config.toml")).unwrap();
        assert_eq!(report.store, StoreReport::Readable { sessions: 2 });
        assert_eq!(report.sessions, ["build", "two"]);
        assert!(report.pty_ok);
        assert_ne!(report.port, 0);
        assert_ne!(report.port, 17999, "the configured port is not the one bound");
        report.acceptable().unwrap();
        assert_eq!(snapshot(&dir), before);
    }

    #[test]
    fn no_store_is_a_first_start_and_a_damaged_one_stops_the_switch_untouched() {
        let root = Scratch::new("probe-stores");
        let dir = config_dir(root.path(), None);
        let absent = look(&dir.join("config.toml")).unwrap();
        assert_eq!((absent.store.clone(), absent.sessions.len()), (StoreReport::Absent, 0));
        absent.acceptable().unwrap();

        std::fs::write(dir.join("sessions.json"), b"{ not json").unwrap();
        let before = snapshot(&dir);
        let damaged = look(&dir.join("config.toml")).unwrap();
        assert!(matches!(damaged.store, StoreReport::NeedsSettingAside { .. }), "{damaged:?}");
        assert!(damaged.acceptable().unwrap_err().contains("left as it is"));
        assert_eq!(snapshot(&dir), before, "nothing was moved aside");
    }

    #[test]
    fn without_a_config_there_is_no_look_and_none_is_created() {
        let root = Scratch::new("probe-no-config");
        let dir = root.path().join("empty");
        std::fs::create_dir_all(&dir).unwrap();
        let refused = look(&dir.join("config.toml")).unwrap_err();
        assert!(refused.contains("cannot be read"), "{refused}");
        assert!(snapshot(&dir).is_empty());
        // A config that does not parse: the reason quotes nothing of it.
        std::fs::write(dir.join("config.toml"), "token = \"secret-secret-secret-1234\"\nport = \n").unwrap();
        let invalid = look(&dir.join("config.toml")).unwrap_err();
        assert!(!invalid.contains("secret"), "{invalid}");
    }
}
