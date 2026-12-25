//! The product's side of the install (BT-001): how this process was
//! launched, the launch probe, and the housekeeping the launcher leaves to
//! the product.
//!
//! * The launcher tells the product how it was started through environment
//!   variables ([`LaunchInfo`]).
//! * `browser-terminal --launch-probe <file>` writes what it was told to
//!   that file and exits, starting nothing ([`answer_probe`]). The launcher
//!   interprets no arguments, so this is how an entry binary is checked
//!   without starting the product for real ([`probe_entry`]).
//! * At start the product removes what interrupted writers of the
//!   selection record left behind, and finishes an interrupted launcher
//!   replacement ([`startup_housekeeping`]). The launcher itself writes
//!   nothing but its log.

use crate::launcher_swap;
use bt_install::layout::{self, env as names};
use bt_install::selection::{self, Slot};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// What the launcher told this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchInfo {
    pub launcher_version: String,
    /// `bt` or `btw`.
    pub entry: String,
    pub id: String,
    pub slot: String,
    /// `confirmed`, or `previous:confirmed-refused:os_error=<n>`.
    pub reason: String,
}

impl LaunchInfo {
    /// From the environment; `None` when the process was not started by
    /// the launcher.
    pub fn from_env() -> Option<LaunchInfo> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Option<LaunchInfo> {
        let or_empty = |name| get(name).unwrap_or_default();
        Some(LaunchInfo {
            launcher_version: get(names::LAUNCHER_VERSION)?,
            entry: or_empty(names::LAUNCHER_ENTRY),
            id: or_empty(names::LAUNCH_ID),
            slot: or_empty(names::LAUNCH_SLOT),
            reason: or_empty(names::LAUNCH_REASON),
        })
    }

    /// Why the previous generation is running instead of the confirmed
    /// one, if that is the case (BT-001 FR-7, FR-8).
    pub fn previous_because(&self) -> Option<&str> {
        self.reason.strip_prefix(layout::REASON_PREVIOUS_PREFIX)
    }

    /// The lines for the startup output: the launcher's version (FR-9) and,
    /// for a start from the previous generation, the reason (FR-8).
    pub fn startup_lines(&self) -> Vec<String> {
        let mut lines = vec![format!("launcher: v{} ({}), slot {}", self.launcher_version, self.entry, self.slot)];
        if let Some(why) = self.previous_because() {
            lines.push(format!(
                "WARNING: this is the PREVIOUS version (slot {}): the confirmed version could not be started ({why}). \
                 The selection record is unchanged; the next start tries the confirmed version again.",
                self.slot
            ));
        }
        lines
    }
}

/// Why the running product applies no updates and has no "start at login"
/// of its own when it is a loose copy, and the way out (Issue #249): said
/// where its server starts, by `update` and by `autostart`. `registered`:
/// what the login starts — the installer moves a copy that serves only if
/// it is that and nothing else (BT-007 FR-30, FR-31).
pub fn why_not_installed(program: &Path, registered: Option<&str>) -> String {
    use crate::installer::registrations::{loose_registered, product_started};
    let is_this = |found: PathBuf| found == program || matches!((std::fs::canonicalize(&found), std::fs::canonicalize(program)), (Ok(a), Ok(b)) if a == b);
    let first = match registered {
        Some(command) if loose_registered(command).is_some_and(is_this) => "",
        Some(command) if product_started(command).is_some_and(is_this) => {
            "quit this browser-terminal, take its registration for the login away (the installer takes over only one that is the path of a file named browser-terminal and nothing else), then "
        }
        _ => "quit this browser-terminal (the login does not start it, so the installer does not stop it), then ",
    };
    format!(
        "not an installed copy: this program runs from {} and not from an install's slot (<install>/slots/<a|b|c>/{}), so it applies no updates \
         and cannot change start at login. To move it into an install that does, {first}run this in a terminal outside browser-terminal{}: \"{}\" install",
        program.display(),
        layout::PRODUCT_FILE,
        if cfg!(windows) { " (PowerShell: with & in front)" } else { "" },
        program.display()
    )
}

/// [`why_not_installed`] for the running product.
pub fn why_this_is_not_installed() -> String {
    use crate::autostart::{registry, Place};
    let program = std::env::current_exe().unwrap_or_else(|_| PathBuf::from(layout::PRODUCT_FILE));
    why_not_installed(&program, registry::read(&Place::for_this_build()).ok().flatten().as_deref())
}

/// The install directory and slot of the running product, if it runs from
/// an install (`<install>/slots/<slot>/browser-terminal`).
pub fn current_install() -> Option<(PathBuf, Slot)> {
    layout::install_of_product(&std::env::current_exe().ok()?)
}

// ---- the launch probe ----

/// What every product since the first one with a launch probe holds in its
/// file: the beginning of the report it answers with, and the name of the
/// launcher's variable it reads.
const CARRIED: [&[u8]; 2] = [b"probe=ok\nproduct_version=", names::LAUNCHER_VERSION.as_bytes()];

/// Whether the file `program` is a build of this product, by what it holds:
/// it is read, and NOT started. A name proves nothing; a program that does
/// not know `--launch-probe` may do anything when it is started with it, so
/// this is asked before a program outside an install is probed.
pub fn is_product_file(program: &Path) -> bool {
    // (A product is some megabytes; a file of another order is none.)
    const LARGEST: u64 = 256 * 1024 * 1024;
    let Ok(metadata) = std::fs::metadata(program) else { return false };
    if !metadata.is_file() || metadata.len() > LARGEST {
        return false;
    }
    let Ok(bytes) = std::fs::read(program) else { return false };
    CARRIED.iter().all(|text| bytes.windows(text.len()).any(|window| window == *text))
}

/// What a product started with `--launch-probe` answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub product_version: String,
    /// `None`: the product was not started by a launcher.
    pub launch: Option<LaunchInfo>,
    /// It looks for kept terminals before it restores anything, and starts
    /// nothing beside them (BT-001 FR-16). An answer without that line comes
    /// from a version that may not.
    pub waits_for_kept: bool,
}

const WAITS: &str = "kept_terminals=waits";

impl ProbeReport {
    pub fn to_text(&self) -> String {
        let empty = LaunchInfo { launcher_version: String::new(), entry: String::new(), id: String::new(), slot: String::new(), reason: String::new() };
        let launch = self.launch.as_ref().unwrap_or(&empty);
        format!(
            "probe=ok\nproduct_version={}\nlaunched={}\nlauncher_version={}\nlauncher_entry={}\nlaunch_id={}\nslot={}\nreason={}\n{}",
            self.product_version,
            if self.launch.is_some() { "launcher" } else { "direct" },
            launch.launcher_version,
            launch.entry,
            launch.id,
            launch.slot,
            launch.reason,
            if self.waits_for_kept { format!("{WAITS}\n") } else { String::new() }
        )
    }

    /// `None` unless the text is a complete report.
    pub fn parse(text: &str) -> Option<ProbeReport> {
        let mut lines = text.lines();
        if lines.next() != Some("probe=ok") || !text.ends_with('\n') {
            return None;
        }
        let mut field = |name: &str| Some(lines.next()?.strip_prefix(name)?.strip_prefix('=')?.to_string());
        let product_version = field("product_version")?;
        let launched = field("launched")?;
        let launch = LaunchInfo {
            launcher_version: field("launcher_version")?,
            entry: field("launcher_entry")?,
            id: field("launch_id")?,
            slot: field("slot")?,
            reason: field("reason")?,
        };
        let waits_for_kept = lines.next() == Some(WAITS);
        Some(ProbeReport { product_version, launch: (launched == "launcher").then_some(launch), waits_for_kept })
    }
}

/// `--launch-probe <file>`: write the report to `file` (whole or not at
/// all: a temporary file, then a rename) and to stdout. Starts nothing,
/// reads no config, changes nothing else.
pub fn answer_probe(file: &Path) -> std::io::Result<()> {
    // (The version this build calls itself: in a release build the crate's;
    // a debug build may carry another — `update::build::version`.)
    let report = ProbeReport { product_version: crate::update::build::version().to_string(), launch: LaunchInfo::from_env(), waits_for_kept: true };
    let text = report.to_text();
    let mut temp = file.as_os_str().to_owned();
    temp.push(format!(".{}.tmp", std::process::id()));
    std::fs::write(&temp, &text)?;
    if let Err(e) = std::fs::rename(&temp, file) {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    print!("{text}");
    Ok(())
}

/// How long [`probe_entry`] waits for an entry and for the report.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Start the product through the entry binary `entry` in probe mode and
/// return its report: proof that this entry reads the record and starts
/// the product. `Err` says why it did not (the entry cannot be started,
/// it ended with an error, no report came, or the report came through a
/// different entry).
///
/// A probe that times out ends the entry it started; a product that the
/// GUI entry started and that never answered is not tracked and is left to
/// end by itself (probe mode does nothing but write the answer and exit).
pub fn probe_entry(entry: &Path, timeout: Duration) -> Result<ProbeReport, String> {
    static N: AtomicUsize = AtomicUsize::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let unique = format!("bt-launch-probe-{}-{nanos}-{}.txt", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
    let report = std::env::temp_dir().join(unique);
    let result = probe_into(entry, &report, timeout).and_then(|answer| {
        let expected = entry.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        match &answer.launch {
            Some(launch) if launch.entry == expected => Ok(answer),
            Some(launch) => Err(format!("the product was started by the entry {:?}, not {expected:?}", launch.entry)),
            None => Err("the product answered, but not through a launcher".to_string()),
        }
    });
    let _ = std::fs::remove_file(&report);
    result
}

/// Start the product file `product` itself in probe mode — through no
/// entry — and return which version it says it is. This is how the
/// installer asks a version that is installed and not running what it is
/// (BT-007 FR-19): probe mode starts nothing and writes nothing but the
/// answer.
pub fn probe_product(product: &Path, timeout: Duration) -> Result<String, String> {
    ask_product(product, timeout).map(|answer| answer.product_version)
}

/// [`probe_product`], and all that it says.
pub fn ask_product(product: &Path, timeout: Duration) -> Result<ProbeReport, String> {
    static N: AtomicUsize = AtomicUsize::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let report = std::env::temp_dir().join(format!("bt-product-probe-{}-{nanos}-{}.txt", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let result = probe_into(product, &report, timeout);
    let _ = std::fs::remove_file(&report);
    result
}

fn probe_into(entry: &Path, report: &Path, timeout: Duration) -> Result<ProbeReport, String> {
    let mut command = Command::new(entry);
    command.arg(layout::PROBE_ARG).arg(report).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // What a launcher told THIS process must not reach the child: a real
    // launcher sets all of it afresh, and anything else that answers (the
    // product itself, put where an entry should be) must not look as if a
    // launcher had started it.
    for name in [names::LAUNCHER_VERSION, names::LAUNCHER_ENTRY, names::LAUNCH_ID, names::LAUNCH_SLOT, names::LAUNCH_REASON] {
        command.env_remove(name);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().map_err(|e| format!("it cannot be started: {e}"))?;
    let deadline = Instant::now() + timeout;
    // The console entry ends when the product has; the GUI entry at once.
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("it did not finish within {} s", timeout.as_secs()));
            }
            Err(e) => return Err(format!("it cannot be waited for: {e}")),
        }
    };
    if !status.success() {
        return Err(match status.code() {
            Some(code) => format!("it ended with exit code {code}"),
            None => "it was ended by a signal".to_string(),
        });
    }
    let answer = loop {
        if let Some(answer) = std::fs::read_to_string(report).ok().and_then(|text| ProbeReport::parse(&text)) {
            break answer;
        }
        if Instant::now() >= deadline {
            return Err(format!("it started, but the product did not answer within {} s", timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(answer)
}

// ---- housekeeping at start ----

/// A writer's temporary file younger than this is left alone: its writer
/// may be about to rename it (a write gives up after 1.8 s).
pub const TEMP_FILE_MIN_AGE: Duration = Duration::from_secs(60);

/// What the launcher leaves to the product, done once per start: remove
/// the temporary files of interrupted selection writes, and finish (or
/// undo) an interrupted launcher replacement. Returns the lines to show;
/// empty when there was nothing to do.
pub fn startup_housekeeping(install: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    match selection::sweep_temp_files(install, TEMP_FILE_MIN_AGE) {
        Ok(removed) if !removed.is_empty() => {
            lines.push(format!("install: removed {} leftover temporary selection file(s)", removed.len()))
        }
        Ok(_) => {}
        Err(e) => lines.push(format!("install: could not look for leftover temporary selection files: {e}")),
    }
    let probe = |entry: &Path| probe_entry(entry, PROBE_TIMEOUT);
    match launcher_swap::recover(install, layout::ENTRY_FILES, &probe) {
        Ok(recovered) => lines.extend(recovered.iter().map(|(entry, what)| format!("install: {entry}: {what}"))),
        Err(e) => lines.push(format!("install: launcher replacement not checked: {e}")),
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(reason: &str) -> LaunchInfo {
        LaunchInfo { launcher_version: "1.2.3".into(), entry: "bt".into(), id: "ab-1".into(), slot: "b".into(), reason: reason.into() }
    }

    #[test]
    fn launch_info_comes_from_the_launchers_variables() {
        let vars = [
            ("BT_LAUNCHER_VERSION", "1.2.3"),
            ("BT_LAUNCHER_ENTRY", "bt"),
            ("BT_LAUNCH_ID", "ab-1"),
            ("BT_LAUNCH_SLOT", "b"),
            ("BT_LAUNCH_REASON", "confirmed"),
        ];
        let get = |name: &str| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| v.to_string());
        assert_eq!(LaunchInfo::from_lookup(get), Some(info("confirmed")));
        // Not started by a launcher.
        assert_eq!(LaunchInfo::from_lookup(|_| None), None);
        assert_eq!(LaunchInfo::from_lookup(|name| (name == "BT_LAUNCH_SLOT").then(|| "a".to_string())), None);
    }

    #[test]
    fn a_start_from_the_previous_version_says_so_and_why() {
        let normal = info("confirmed");
        assert_eq!(normal.previous_because(), None);
        assert_eq!(normal.startup_lines(), ["launcher: v1.2.3 (bt), slot b"]);

        let fallback = info("previous:confirmed-refused:os_error=193");
        assert_eq!(fallback.previous_because(), Some("confirmed-refused:os_error=193"));
        let lines = fallback.startup_lines();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].starts_with("WARNING: this is the PREVIOUS version (slot b)"), "{}", lines[1]);
        assert!(lines[1].contains("(confirmed-refused:os_error=193)"), "{}", lines[1]);
    }

    /// Issue #249: a program outside an install is the product by what its
    /// file holds, not by its name — and it is not started to find out.
    #[test]
    fn a_product_file_is_known_by_what_it_holds() {
        let report = ProbeReport { product_version: "0.5.0".into(), launch: None, waits_for_kept: false }.to_text();
        assert!(report.as_bytes().starts_with(CARRIED[0]), "{report}");
        let dir = std::env::temp_dir().join(format!("bt-product-file-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(layout::PRODUCT_FILE);
        assert!(!is_product_file(&file), "nothing there");
        assert!(!is_product_file(&dir), "a directory");
        for (holds, product) in [
            (&b"#!/bin/sh\ntouch started\n"[..], false),
            (CARRIED[0], false),
            (CARRIED[1], false),
            (&[b"\0\x01".as_slice(), CARRIED[1], b"..", CARRIED[0], b"\0"].concat(), true),
        ] {
            std::fs::write(&file, holds).unwrap();
            assert_eq!(is_product_file(&file), product, "{:?}", String::from_utf8_lossy(holds));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_loose_copy_says_where_it_runs_from_and_the_way_into_an_install() {
        let said = why_not_installed(Path::new("/Users/x y/.local/share/browser-terminal/browser-terminal"), None);
        assert!(said.starts_with("not an installed copy"), "{said}");
        assert!(said.contains("applies no updates") && said.contains("start at login"), "{said}");
        assert!(said.ends_with("\"/Users/x y/.local/share/browser-terminal/browser-terminal\" install"), "{said}");
    }

    /// The installer refuses to stop a copy the login does not start, and one
    /// that is registered with more than its path: then to quit it comes
    /// first.
    #[test]
    fn the_way_out_a_loose_copy_names_is_one_the_installer_takes() {
        let dir = std::env::temp_dir().join(format!("bt loose {}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(layout::PRODUCT_FILE);
        std::fs::write(&file, CARRIED.concat()).unwrap();
        let path = file.display().to_string();
        let says = |registered: Option<&str>| {
            let said = why_not_installed(&file, registered);
            (said.contains("quit this browser-terminal"), said.contains("take its registration"))
        };
        assert_eq!(says(Some(&path)), (false, false));
        assert_eq!(says(Some(&format!("\"{path}\""))), (false, false));
        assert_eq!(says(None), (true, false));
        assert_eq!(says(Some("/elsewhere/bt")), (true, false));
        assert_eq!(says(Some(&format!("{path} --config x"))), (true, true));
        assert_eq!(says(Some(&format!("{path} (not run at load)"))), (true, true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_probe_report_round_trips() {
        for launch in [None, Some(info("confirmed")), Some(info("previous:confirmed-refused:os_error=2"))] {
            let waits_for_kept = launch.is_none();
            let report = ProbeReport { product_version: "0.5.0".into(), launch, waits_for_kept };
            assert_eq!(ProbeReport::parse(&report.to_text()), Some(report));
        }
    }

    #[test]
    fn an_incomplete_probe_report_is_not_a_report() {
        let text = ProbeReport { product_version: "0.5.0".into(), launch: Some(info("confirmed")), waits_for_kept: true }.to_text();
        // What a version before it answers is a report without the last line.
        let older = text.len() - "kept_terminals=waits\n".len();
        for cut in 0..text.len() {
            let read = ProbeReport::parse(&text[..cut]);
            assert!(read.is_none() || cut == older && !read.unwrap().waits_for_kept, "cut at {cut}");
        }
        assert!(ProbeReport::parse(&text[..older]).is_some());
        assert_eq!(ProbeReport::parse(""), None);
        assert_eq!(ProbeReport::parse("probe=no\n"), None);
        assert_eq!(ProbeReport::parse(&text.replace("slot=", "slit=")), None);
    }

    #[test]
    fn a_probe_of_something_that_is_not_an_entry_fails_with_the_reason() {
        let dir = std::env::temp_dir().join(format!("bt-probe-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = probe_entry(&dir.join(if cfg!(windows) { "bt.exe" } else { "bt" }), Duration::from_secs(5)).unwrap_err();
        assert!(missing.starts_with("it cannot be started: "), "{missing}");
        let garbage = dir.join(if cfg!(windows) { "btw.exe" } else { "btw" });
        std::fs::write(&garbage, b"not a program").unwrap();
        let broken = probe_entry(&garbage, Duration::from_secs(5)).unwrap_err();
        assert!(broken.starts_with("it cannot be started: "), "{broken}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_binary_outside_an_install_has_no_install() {
        // The test binary lives in target/…/deps.
        assert_eq!(current_install(), None);
    }
}
