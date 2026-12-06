//! End-to-end tests of the launcher: the real `bt` (and `btw.exe`) binaries
//! in a real install layout, starting a real program from the slots — the
//! stand-in product `tests/stub/product_stub.rs`, which reports what it was
//! given and can be told to exit with a code, to crash, or to wait.

// Some helpers serve the Windows-only tests.
#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

use bt_install::layout::{self, exit};
use bt_install::selection::{self, Selection, Slot};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const BT: &str = env!("CARGO_BIN_EXE_bt");
#[cfg(windows)]
const BTW: &str = env!("CARGO_BIN_EXE_btw");
const BT_FILE: &str = if cfg!(windows) { "bt.exe" } else { "bt" };

fn stub() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_product-stub"))
}

/// An install directory (non-ASCII and a space in its path), removed on drop.
struct Install {
    dir: PathBuf,
    report: PathBuf,
}

/// One start of the stand-in product, as it reported it.
#[derive(Debug, Clone)]
struct Started {
    pid: u32,
    exe: String,
    args: Vec<String>,
    vars: HashMap<String, String>,
    ctrl_c_ignored: String,
}

impl Started {
    fn var(&self, name: &str) -> &str {
        self.vars.get(name).map(String::as_str).unwrap_or("(absent)")
    }

    fn slot(&self) -> &str {
        self.var("BT_LAUNCH_SLOT")
    }
}

impl Install {
    /// With the stand-in product in `slots` and, if given, a record.
    fn new(slots: &[Slot], record: Option<(Slot, Option<Slot>)>) -> Install {
        static N: AtomicUsize = AtomicUsize::new(0);
        let unique = format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(format!("bt 入口 試験-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        copy_program(Path::new(BT), &dir.join(BT_FILE));
        #[cfg(windows)]
        fs::copy(BTW, dir.join("btw.exe")).unwrap();
        let install = Install { report: std::env::temp_dir().join(format!("bt-stub-report-{unique}.txt")), dir };
        let _ = fs::remove_file(&install.report);
        for slot in slots {
            install.put_product(*slot);
        }
        if let Some((confirmed, previous)) = record {
            install.select(confirmed, previous);
        }
        install
    }

    fn put_product(&self, slot: Slot) {
        let path = layout::product_path(&self.dir, slot);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        copy_program(&stub(), &path);
    }

    fn select(&self, confirmed: Slot, previous: Option<Slot>) {
        selection::write(&self.dir, &Selection::new(confirmed, previous).unwrap()).unwrap();
    }

    fn bt(&self) -> Command {
        let mut command = Command::new(self.dir.join(BT_FILE));
        command.env("STUB_REPORT", &self.report);
        for name in ["STUB_STDOUT", "STUB_STDERR", "STUB_ECHO_STDIN", "STUB_SLEEP_MS", "STUB_ABORT", "STUB_EXIT"] {
            command.env_remove(name);
        }
        command
    }

    fn run(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        self.bt().args(args).envs(vars.iter().copied()).stdin(Stdio::null()).output().unwrap()
    }

    /// Every start the stand-in has reported completely (a report still
    /// being written — no `end` line yet — is not listed).
    fn started(&self) -> Vec<Started> {
        let text = fs::read_to_string(&self.report).unwrap_or_default();
        let complete = text.rfind("end\n").map(|at| &text[..at]).unwrap_or("");
        let mut all: Vec<Started> = Vec::new();
        for line in complete.lines() {
            if let Some(pid) = line.strip_prefix("launch pid=") {
                all.push(Started { pid: pid.parse().unwrap(), exe: String::new(), args: vec![], vars: HashMap::new(), ctrl_c_ignored: String::new() });
                continue;
            }
            let Some(last) = all.last_mut() else { continue };
            if let Some(exe) = line.strip_prefix("exe=") {
                last.exe = exe.to_string();
            } else if let Some(arg) = line.strip_prefix("arg=") {
                last.args.push(arg.to_string());
            } else if let Some(flag) = line.strip_prefix("ctrl_c_ignored=") {
                last.ctrl_c_ignored = flag.to_string();
            } else if let Some((name, value)) = line.split_once('=') {
                if name.starts_with("BT_") {
                    last.vars.insert(name.to_string(), value.to_string());
                }
            }
        }
        all
    }

    fn woke(&self) -> usize {
        fs::read_to_string(&self.report).unwrap_or_default().lines().filter(|l| l.starts_with("woke pid=")).count()
    }

    fn log(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join(layout::LAUNCHER_LOG)).unwrap_or_default().lines().map(str::to_string).collect()
    }

    fn record_bytes(&self) -> Option<Vec<u8>> {
        fs::read(self.dir.join(selection::FILE_NAME)).ok()
    }

    /// The files directly in the install directory.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.report);
        // A product started by btw may still hold its file for a moment.
        for _ in 0..50 {
            if fs::remove_dir_all(&self.dir).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("an exit code")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// What the stand-in reports for an argument: Rust's debug form.
fn quoted(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| format!("{a:?}")).collect()
}

fn base_files() -> Vec<String> {
    let mut names = vec![BT_FILE.to_string(), layout::LAUNCHER_LOG.to_string(), selection::FILE_NAME.to_string(), layout::SLOTS_DIR.to_string()];
    if cfg!(windows) {
        names.push("btw.exe".to_string());
    }
    names.sort();
    names
}

// ---------------------------------------------------------------- confirmed

#[test]
fn the_confirmed_version_is_started_and_told_how() {
    let install = Install::new(&[Slot::A, Slot::B, Slot::C], Some((Slot::B, Some(Slot::A))));
    let output = install.run(&["hello"], &[("STUB_STDOUT", "to stdout"), ("STUB_STDERR", "to stderr")]);
    assert_eq!(code(&output), 0);
    // stdout and stderr are the product's, and only the product's.
    assert_eq!(text(&output.stdout), "to stdout");
    assert_eq!(text(&output.stderr), "to stderr");

    let started = install.started();
    assert_eq!(started.len(), 1, "{started:?}");
    let product = &started[0];
    assert!(Path::new(&product.exe).ends_with(Path::new("slots").join("b").join(layout::PRODUCT_FILE)), "{}", product.exe);
    assert_eq!(product.slot(), "b");
    assert_eq!(product.var("BT_LAUNCH_REASON"), "confirmed");
    assert_eq!(product.var("BT_LAUNCHER_ENTRY"), "bt");
    assert_eq!(product.var("BT_LAUNCHER_VERSION"), bt_launcher::VERSION);
    let id = product.var("BT_LAUNCH_ID").to_string();
    assert!(id.len() >= 3 && id.contains('-'), "{id}");

    // The trace: one line before, and on Windows one after the start and
    // one for the exit. Every line carries the launch id the product got.
    let log = install.log();
    let expected: &[&str] = if cfg!(windows) { &["phase=before", "phase=started", "phase=exited"] } else { &["phase=before"] };
    assert_eq!(log.len(), expected.len(), "{log:?}");
    for (line, phase) in log.iter().zip(expected) {
        assert!(line.contains(phase) && line.contains(&format!(" id={id} ")), "{line}");
        assert!(line.contains(&format!(" launcher={} entry=bt pid=", bt_launcher::VERSION)), "{line}");
        assert!(line.contains(" slot=b"), "{line}");
        // RFC 3339 UTC with milliseconds.
        let time = line.split(' ').next().unwrap();
        assert!(time.len() == 24 && time.ends_with('Z') && &time[10..11] == "T", "{time}");
    }
    assert!(log[0].ends_with("phase=before slot=b reason=confirmed"), "{}", log[0]);
    if cfg!(windows) {
        assert!(log[1].ends_with(&format!("product_pid={}", product.pid)), "{}", log[1]);
        assert!(log[2].ends_with("code=0"), "{}", log[2]);
    }
}

#[test]
fn a_record_without_a_previous_version_starts_the_confirmed_one() {
    let install = Install::new(&[Slot::C], Some((Slot::C, None)));
    assert_eq!(code(&install.run(&[], &[])), 0);
    assert_eq!(install.started()[0].slot(), "c");
}

#[test]
fn the_launcher_writes_nothing_but_its_log() {
    let install = Install::new(&[Slot::A, Slot::B], Some((Slot::A, Some(Slot::B))));
    let record = install.record_bytes();
    for _ in 0..3 {
        assert_eq!(code(&install.run(&["x"], &[("STUB_EXIT", "3")])), 3);
    }
    assert_eq!(install.files(), base_files());
    assert_eq!(install.record_bytes(), record);
    let slots: Vec<_> = fs::read_dir(install.dir.join("slots")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(slots.len(), 2);
}

// ------------------------------------------------------- arguments and codes

#[test]
fn arguments_pass_through_untouched() {
    let install = Install::new(&[Slot::A], Some((Slot::A, None)));
    let cases: &[&[&str]] = &[
        &[],
        &["plain"],
        &["日本語 テスト", "秦泉寺", "絵文字🙂", "ｶﾅ"],
        &["with space", "", "tab\there", "a\"quote", "back\\slash\\", "trailing\\\\", "\"", "%PATH%", "$HOME", "a&b|c>d", "*.rs", "'single'"],
        // Nothing is interpreted: these are the product's arguments.
        &["--help", "--version", "-h", "/?", "--launch-probe", "--config", "x", "--", "--", "-"],
        &[&"long".repeat(2000)],
    ];
    for args in cases {
        let before = install.started().len();
        assert_eq!(code(&install.run(args, &[])), 0);
        let started = install.started();
        assert_eq!(started.len(), before + 1);
        assert_eq!(started[before].args, quoted(args), "{args:?}");
    }
    // The trace never holds the arguments.
    let log = install.log().join("\n");
    for needle in ["日本語", "plain", "--help", "quote", "long"] {
        assert!(!log.contains(needle), "the log holds an argument ({needle})");
    }
}

#[test]
fn the_exit_code_passes_through_untouched() {
    let install = Install::new(&[Slot::A, Slot::B], Some((Slot::A, Some(Slot::B))));
    let mut codes: Vec<u32> = vec![0, 1, 2, 7, 42, 125, 126, 127, 255];
    if cfg!(windows) {
        // Windows exit codes are 32 bits wide.
        codes.extend([256, 0x4000_0000, 0xC000_0005, 0xFFFF_FFFF]);
    }
    for expected in codes {
        let before = install.started().len();
        let output = install.run(&[], &[("STUB_EXIT", &expected.to_string())]);
        assert_eq!(code(&output) as u32, expected);
        // One start, of slot a — whatever the code; b is never tried.
        let started = install.started();
        assert_eq!(started.len(), before + 1, "exit {expected}: {started:?}");
        assert_eq!(started[before].slot(), "a", "exit {expected}");
    }
}

#[test]
fn stdin_reaches_the_product() {
    let install = Install::new(&[Slot::A], Some((Slot::A, None)));
    let mut child =
        install.bt().env("STUB_ECHO_STDIN", "1").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let sent = "一行目\nsecond line\n".repeat(500);
    child.stdin.take().unwrap().write_all(sent.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(code(&output), 0);
    assert_eq!(text(&output.stdout), sent);
}

// ------------------------------------------------------- the previous version

/// What "the system refused to create the process" looks like, per case:
/// the file is gone, or it is not a program.
fn break_product(install: &Install, slot: Slot, how: &str) {
    let path = layout::product_path(&install.dir, slot);
    match how {
        "missing" => fs::remove_file(&path).unwrap(),
        "slot-missing" => fs::remove_dir_all(path.parent().unwrap()).unwrap(),
        "empty" => fs::write(&path, b"").unwrap(),
        "truncated" => {
            let bytes = fs::read(&path).unwrap();
            fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        }
        "garbage" => fs::write(&path, b"this is not a program\n".repeat(100)).unwrap(),
        "directory" => {
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
        }
        #[cfg(unix)]
        "not-executable" => {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        other => panic!("{other}"),
    }
}

/// Half a program is refused by Windows (193). A Unix kernel can accept
/// it — the headers are there — and the process then dies on its own:
/// that is a crash after the start, not a refusal, and by design not a
/// reason to start another version. So it is in this list on Windows only.
fn refusals() -> Vec<&'static str> {
    let mut all = vec!["missing", "slot-missing", "empty", "garbage", "directory"];
    all.push(if cfg!(windows) { "truncated" } else { "not-executable" });
    all
}

#[test]
fn a_refused_confirmed_version_starts_the_previous_one_with_the_reason() {
    for how in refusals() {
        let install = Install::new(&[Slot::A, Slot::B, Slot::C], Some((Slot::C, Some(Slot::A))));
        break_product(&install, Slot::C, how);
        let record = install.record_bytes();

        let output = install.run(&["引数", "two"], &[("STUB_EXIT", "9"), ("STUB_STDOUT", "previous ran")]);
        assert_eq!(code(&output), 9, "{how}: {}", text(&output.stderr));
        assert_eq!(text(&output.stdout), "previous ran", "{how}");
        // The previous version's own output only: the launcher says nothing
        // on a console that the product now owns.
        assert_eq!(text(&output.stderr), "", "{how}");

        let started = install.started();
        assert_eq!(started.len(), 1, "{how}: {started:?}");
        assert_eq!(started[0].slot(), "a", "{how}");
        assert_eq!(started[0].args, quoted(&["引数", "two"]), "{how}");
        let reason = started[0].var("BT_LAUNCH_REASON");
        let os_error = reason.strip_prefix("previous:confirmed-refused:os_error=").unwrap_or_else(|| panic!("{how}: {reason}"));
        assert!(os_error.parse::<i32>().unwrap() > 0, "{how}: {reason}");

        // The record is not touched: the next start tries the confirmed
        // version again.
        assert_eq!(install.record_bytes(), record, "{how}");
        assert_eq!(install.files(), base_files(), "{how}");

        let log = install.log();
        assert!(log[0].ends_with("phase=before slot=c reason=confirmed"), "{how}: {log:?}");
        assert!(log[1].ends_with(&format!("phase=refused slot=c os_error={os_error}")), "{how}: {log:?}");
        assert!(log[2].ends_with(&format!("phase=before slot=a reason={reason}")), "{how}: {log:?}");

        // Repaired, the confirmed version is what starts — nothing remembered.
        if how != "slot-missing" && how != "directory" {
            install.put_product(Slot::C);
            assert_eq!(code(&install.run(&[], &[])), 0, "{how}");
            let last = install.started().pop().unwrap();
            assert_eq!((last.slot(), last.var("BT_LAUNCH_REASON")), ("c", "confirmed"), "{how}");
        }
    }
}

#[test]
fn the_refusal_is_reported_with_the_systems_error_code() {
    let install = Install::new(&[Slot::A, Slot::B], Some((Slot::A, Some(Slot::B))));
    break_product(&install, Slot::A, "missing");
    install.run(&[], &[]);
    let missing = install.started()[0].var("BT_LAUNCH_REASON").to_string();
    assert_eq!(missing, "previous:confirmed-refused:os_error=2");

    // A program cut in half: ERROR_BAD_EXE_FORMAT (193). Text where a
    // program should be: ENOEXEC (8) — and it is not handed to a shell.
    install.put_product(Slot::A);
    break_product(&install, Slot::A, if cfg!(windows) { "truncated" } else { "garbage" });
    install.run(&[], &[]);
    let damaged = install.started()[1].var("BT_LAUNCH_REASON").to_string();
    let expected = if cfg!(windows) { 193 } else { 8 };
    assert_eq!(damaged, format!("previous:confirmed-refused:os_error={expected}"));
}

#[test]
fn without_a_previous_version_a_refused_start_is_a_clear_error() {
    for how in refusals() {
        let install = Install::new(&[Slot::A, Slot::B, Slot::C], Some((Slot::B, None)));
        break_product(&install, Slot::B, how);
        let record = install.record_bytes();
        let output = install.run(&["x"], &[("STUB_STDOUT", "must not run")]);
        assert_eq!(code(&output), exit::NOTHING_STARTED, "{how}");
        assert_eq!(text(&output.stdout), "", "{how}");
        let stderr = text(&output.stderr);
        assert!(stderr.starts_with("bt: the system refused to start browser-terminal (slot b: "), "{how}: {stderr}");
        assert!(stderr.trim_end().ends_with("; there is no previous version"), "{how}: {stderr}");
        // Slots a and c hold working programs. Neither is named by the
        // record, so neither is started: nothing is guessed.
        assert!(install.started().is_empty(), "{how}");
        assert_eq!(install.record_bytes(), record, "{how}");
        let log = install.log();
        assert_eq!(log.len(), 3, "{how}: {log:?}");
        assert!(log[2].ends_with("phase=nothing-started"), "{how}: {log:?}");
    }
}

#[test]
fn when_both_versions_are_refused_nothing_starts() {
    let install = Install::new(&[Slot::A, Slot::B, Slot::C], Some((Slot::A, Some(Slot::B))));
    break_product(&install, Slot::A, "garbage");
    break_product(&install, Slot::B, "missing");
    let output = install.run(&[], &[]);
    assert_eq!(code(&output), exit::NOTHING_STARTED);
    let stderr = text(&output.stderr);
    assert!(stderr.contains("slot a: ") && stderr.contains("; slot b: "), "{stderr}");
    assert!(!stderr.contains("no previous version"), "{stderr}");
    // The free slot c is not a fallback.
    assert!(install.started().is_empty());
    let log = install.log();
    let phases: Vec<&str> = log.iter().map(|l| l.split(" phase=").nth(1).unwrap().split(' ').next().unwrap()).collect();
    assert_eq!(phases, ["before", "refused", "before", "refused", "nothing-started"]);
}

// ----------------------------------------------- never a second start (AC-3)

/// The exit code of the stand-in when it ends abnormally, run directly.
fn abort_code() -> Option<i32> {
    let status = Command::new(stub()).env("STUB_ABORT", "1").env_remove("STUB_REPORT").stderr(Stdio::null()).status().unwrap();
    status.code()
}

#[test]
fn a_version_that_crashes_after_starting_is_not_replaced_by_the_previous_one() {
    let install = Install::new(&[Slot::A, Slot::B], Some((Slot::A, Some(Slot::B))));
    let record = install.record_bytes();
    let output = install.run(&["do-it-once"], &[("STUB_ABORT", "1")]);
    // Unix: bt became the product, so the caller sees the signal itself.
    // Windows: bt passes the crash's exit code on.
    assert!(!output.status.success());
    assert_eq!(output.status.code(), abort_code());

    let started = install.started();
    assert_eq!(started.len(), 1, "the arguments ran more than once: {started:?}");
    assert_eq!(started[0].slot(), "a");
    assert_eq!(install.record_bytes(), record);
    assert!(!install.log().iter().any(|l| l.contains("slot=b")), "{:?}", install.log());
}

#[test]
fn a_version_that_exits_non_zero_is_not_replaced_by_the_previous_one() {
    let install = Install::new(&[Slot::A, Slot::B], Some((Slot::A, Some(Slot::B))));
    for failing in ["1", "2", "101", "126", "127"] {
        let before = install.started().len();
        let output = install.run(&[], &[("STUB_EXIT", failing)]);
        assert_eq!(code(&output).to_string(), failing);
        let started = install.started();
        assert_eq!(started.len(), before + 1, "exit {failing}");
        assert_eq!(started[before].slot(), "a");
    }
}

// ------------------------------------------------------------- record errors

#[test]
fn a_malformed_record_starts_nothing() {
    let cases: &[(&[u8], &str)] = &[
        (b"", "malformed:empty"),
        (b"a", "malformed:unterminated"),
        (b"a\nb", "malformed:unterminated"),
        (b"a\n", "malformed:line-count=1"),
        (b"a\nb\nc\n", "malformed:line-count=3"),
        (b"x\nb\n", "malformed:unknown-slot"),
        (b"a\nd\n", "malformed:unknown-slot"),
        (b"a\r\nb\r\n", "malformed:unknown-slot"),
        (b"a\na\n", "malformed:confirmed-equals-previous"),
        (b"\xff\xfe\n\n", "malformed:not-utf8"),
    ];
    for (bytes, why) in cases {
        let install = Install::new(&[Slot::A, Slot::B, Slot::C], None);
        fs::write(install.dir.join(selection::FILE_NAME), bytes).unwrap();
        let output = install.run(&["x"], &[("STUB_STDOUT", "must not run")]);
        assert_eq!(code(&output), exit::NO_SELECTION, "{why}");
        assert_eq!(text(&output.stdout), "");
        let stderr = text(&output.stderr);
        assert!(stderr.starts_with("bt: cannot use the selection record in "), "{stderr}");
        assert!(stderr.trim_end().ends_with(&format!("({why}); nothing was started")), "{why}: {stderr}");
        assert!(install.started().is_empty(), "{why}");
        // The bad record stays exactly as it is, for whoever repairs it.
        assert_eq!(install.record_bytes().as_deref(), Some(*bytes));
        let log = install.log();
        assert_eq!(log.len(), 1);
        assert!(log[0].ends_with(&format!("phase=no-selection error={why}")), "{:?}", log);
        assert_eq!(install.files(), base_files());
    }
}

#[test]
fn a_missing_record_starts_nothing() {
    let install = Install::new(&[Slot::A, Slot::B, Slot::C], None);
    let output = install.run(&[], &[]);
    assert_eq!(code(&output), exit::NO_SELECTION);
    assert!(text(&output.stderr).contains("(no-record); nothing was started"), "{}", text(&output.stderr));
    assert!(install.started().is_empty());
    assert!(install.log()[0].ends_with("phase=no-selection error=no-record"));
    assert_eq!(install.record_bytes(), None);
    // A leftover temporary file of an interrupted writer is not a record.
    fs::write(install.dir.join("selection.tmp.4242"), b"a\n\n").unwrap();
    assert_eq!(code(&install.run(&[], &[])), exit::NO_SELECTION);
    assert!(install.started().is_empty());
}

#[cfg(windows)]
#[test]
fn a_record_held_by_someone_else_is_an_error_not_a_guess() {
    use std::os::windows::fs::OpenOptionsExt;
    let install = Install::new(&[Slot::A, Slot::B], Some((Slot::A, Some(Slot::B))));
    let held = fs::OpenOptions::new().read(true).share_mode(0).open(install.dir.join(selection::FILE_NAME)).unwrap();
    let started = Instant::now();
    let output = install.run(&[], &[]);
    assert_eq!(code(&output), exit::NO_SELECTION);
    assert!(started.elapsed() >= Duration::from_millis(1300));
    assert!(text(&output.stderr).contains("(io:os_error=32)"), "{}", text(&output.stderr));
    assert!(install.started().is_empty());
    // Released, the same launcher starts the confirmed version.
    drop(held);
    assert_eq!(code(&install.run(&[], &[])), 0);
    assert_eq!(install.started()[0].slot(), "a");
}

/// The record is being replaced over and over while launchers start: every
/// start reads one whole record and starts what it names.
#[test]
fn launches_during_commits_always_start_a_selected_version() {
    let install = Install::new(&[Slot::A, Slot::B, Slot::C], Some((Slot::A, Some(Slot::B))));
    let dir = install.dir.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flips = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let flipping = {
        let (stop, flips) = (stop.clone(), flips.clone());
        std::thread::spawn(move || {
            let states = [Selection::new(Slot::C, Some(Slot::A)).unwrap(), Selection::new(Slot::A, Some(Slot::B)).unwrap()];
            while !stop.load(Ordering::Relaxed) {
                let n = flips.load(Ordering::Relaxed);
                selection::write(&dir, &states[n % 2]).expect("commit");
                flips.store(n + 1, Ordering::Relaxed);
            }
        })
    };
    // At least 40 launches, and on until the record has been replaced
    // often enough under them (a launch is much faster than a commit
    // where the launcher becomes the product).
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut launches = 0;
    while launches < 40 || (flips.load(Ordering::Relaxed) <= 40 && Instant::now() < deadline) {
        let output = install.run(&[], &[]);
        assert_eq!(code(&output), 0, "launch {launches}: {}", text(&output.stderr));
        launches += 1;
    }
    stop.store(true, Ordering::Relaxed);
    flipping.join().unwrap();
    let flips = flips.load(Ordering::Relaxed);
    assert!(flips > 40, "{flips} commits during {launches} launches");
    let started = install.started();
    assert_eq!(started.len(), launches);
    for product in &started {
        assert!(matches!(product.slot(), "a" | "c"), "{product:?}");
        assert_eq!(product.var("BT_LAUNCH_REASON"), "confirmed");
    }
    assert!(!install.log().iter().any(|l| l.contains("phase=refused") || l.contains("phase=no-selection")));
}

// ------------------------------------------------------------------- Ctrl+C

/// A parent that ignores Ctrl+C hands that to its children. Started
/// directly, the stand-in is born ignoring it (the control); started
/// through the launcher, it is not (Issue #74).
#[test]
fn the_inherited_ctrl_c_ignore_is_cleared() {
    fn ignoring(command: &mut Command) -> &mut Command {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // A new process group starts with Ctrl+C ignored.
            command.creation_flags(0x0000_0200);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            extern "C" {
                fn signal(signal: std::ffi::c_int, handler: usize) -> usize;
            }
            // SIGINT to SIG_IGN in the child, before it becomes the program.
            unsafe {
                command.pre_exec(|| {
                    signal(2, 1);
                    Ok(())
                });
            }
        }
        command
    }
    let install = Install::new(&[Slot::A, Slot::B], Some((Slot::A, Some(Slot::B))));

    // Control: the stand-in itself, from the same kind of parent.
    let mut direct = Command::new(stub());
    direct.env("STUB_REPORT", &install.report);
    assert!(ignoring(&mut direct).status().unwrap().success());
    assert_eq!(install.started()[0].ctrl_c_ignored, "1", "the control must be born ignoring Ctrl+C");

    // Through the launcher.
    assert!(ignoring(&mut install.bt()).status().unwrap().success());
    let through = &install.started()[1];
    assert_eq!(through.slot(), "a");
    assert_eq!(through.ctrl_c_ignored, "0");

    // Also for the previous version, after a refusal.
    break_product(&install, Slot::A, "missing");
    assert!(ignoring(&mut install.bt()).status().unwrap().success());
    let previous = &install.started()[2];
    assert_eq!((previous.slot(), previous.ctrl_c_ignored.as_str()), ("b", "0"));
}

/// The behaviour that the cleared flag is for (Issue #74), with a real
/// Ctrl+C in a real console: the shell that starts `bt.exe` ignores Ctrl+C;
/// the product must still get the key, and `bt.exe` must stay until the
/// product has ended and pass its exit code on.
#[cfg(windows)]
#[test]
fn ctrl_c_reaches_the_product_and_bt_passes_its_exit_code_on() {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000; // a console of its own, without a window

    fn wait_for_start(install: &Install) -> Started {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(product) = install.started().pop() {
                return product;
            }
            assert!(Instant::now() < deadline, "the product did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn press_ctrl_c_in_the_console_of(pid: u32) {
        let sender = Command::new(stub()).args(["--stub-send-ctrl-c", &pid.to_string()]).env_remove("STUB_REPORT").output().unwrap();
        assert!(sender.status.success(), "{}", text(&sender.stderr));
    }
    fn run_from_a_shell_that_ignores_ctrl_c(install: &Install, program: &Path) -> std::process::Child {
        Command::new(stub())
            .arg("--stub-run-ignoring-ctrl-c")
            .arg(program)
            .env("STUB_REPORT", &install.report)
            .env("STUB_ON_CTRL_C_EXIT", "33")
            .env("STUB_SLEEP_MS", "6000")
            .env("STUB_EXIT", "44")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .spawn()
            .unwrap()
    }

    // Control: without the launcher, the product inherits "ignore" and the
    // key does nothing — it runs to its own end.
    let install = Install::new(&[Slot::A], Some((Slot::A, None)));
    let mut shell = run_from_a_shell_that_ignores_ctrl_c(&install, &layout::product_path(&install.dir, Slot::A));
    let product = wait_for_start(&install);
    assert_eq!(product.ctrl_c_ignored, "1");
    press_ctrl_c_in_the_console_of(product.pid);
    assert_eq!(shell.wait().unwrap().code(), Some(44), "the control ignores the key and ends by itself");
    assert_eq!(install.woke(), 1);

    // Through bt.exe: the key ends the product at once, and its exit code
    // comes back through bt.exe (which the key did not end).
    let install = Install::new(&[Slot::A], Some((Slot::A, None)));
    let started = Instant::now();
    let mut shell = run_from_a_shell_that_ignores_ctrl_c(&install, &install.dir.join(BT_FILE));
    let product = wait_for_start(&install);
    assert_eq!(product.ctrl_c_ignored, "0");
    press_ctrl_c_in_the_console_of(product.pid);
    assert_eq!(shell.wait().unwrap().code(), Some(33));
    assert!(started.elapsed() < Duration::from_millis(5000), "{:?}", started.elapsed());
    assert_eq!(install.woke(), 0, "the product ended on the key, not by itself");
    let log = install.log();
    assert!(log.last().unwrap().ends_with("phase=exited slot=a code=33"), "{log:?}");
}

// ------------------------------------------------------------ getting out of the way

/// Unix: `bt` does not start a child and wait — it becomes the product.
#[cfg(unix)]
#[test]
fn bt_becomes_the_product() {
    let install = Install::new(&[Slot::A], Some((Slot::A, None)));
    let child = install.bt().spawn().unwrap();
    let pid = child.id();
    assert!(child.wait_with_output().unwrap().status.success());
    assert_eq!(install.started()[0].pid, pid);
}

/// Unix: the entry on the PATH may be a link to the install's `bt`.
#[cfg(unix)]
#[test]
fn bt_started_through_a_link_finds_its_install() {
    let install = Install::new(&[Slot::A], Some((Slot::A, None)));
    let elsewhere = std::env::temp_dir().join(format!("bt-link-dir-{}", std::process::id()));
    fs::create_dir_all(&elsewhere).unwrap();
    let link = elsewhere.join("bt");
    let _ = fs::remove_file(&link);
    std::os::unix::fs::symlink(install.dir.join("bt"), &link).unwrap();
    let status = Command::new(&link).env("STUB_REPORT", &install.report).status().unwrap();
    fs::remove_dir_all(&elsewhere).unwrap();
    assert!(status.success());
    assert_eq!(install.started()[0].slot(), "a");
}

/// Windows: `bt.exe` is a separate process that waits for the product.
#[cfg(windows)]
#[test]
fn bt_waits_for_the_product() {
    let install = Install::new(&[Slot::A], Some((Slot::A, None)));
    let started = Instant::now();
    let child = install.bt().env("STUB_SLEEP_MS", "700").env("STUB_EXIT", "5").spawn().unwrap();
    let pid = child.id();
    let output = child.wait_with_output().unwrap();
    assert_eq!(code(&output), 5);
    assert!(started.elapsed() >= Duration::from_millis(700));
    assert_ne!(install.started()[0].pid, pid);
    assert_eq!(install.woke(), 1);
}

#[cfg(windows)]
mod btw {
    use super::*;

    fn btw(install: &Install) -> Command {
        let mut command = Command::new(install.dir.join("btw.exe"));
        command.env("STUB_REPORT", &install.report);
        command
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn btw_starts_the_product_and_leaves() {
        let install = Install::new(&[Slot::A, Slot::B], Some((Slot::B, Some(Slot::A))));
        let started = Instant::now();
        let output = btw(&install).args(["日本語 引数", "--flag"]).env("STUB_SLEEP_MS", "2500").env("STUB_EXIT", "9").output().unwrap();
        // It left at once, with 0 — long before the product ended, and
        // whatever the product's exit code will be.
        assert_eq!(code(&output), 0);
        assert!(started.elapsed() < Duration::from_millis(2000), "{:?}", started.elapsed());
        // `output()` reads both pipes to their end: it returned, so the
        // product does not hold the pipes btw.exe was given.
        assert!(output.stdout.is_empty() && output.stderr.is_empty());

        wait_for("the product's report", || install.started().len() == 1);
        let product = &install.started()[0];
        assert_eq!(product.slot(), "b");
        assert_eq!(product.var("BT_LAUNCHER_ENTRY"), "btw");
        assert_eq!(product.var("BT_LAUNCH_REASON"), "confirmed");
        assert_eq!(product.args, quoted(&["日本語 引数", "--flag"]));
        assert_eq!(install.woke(), 0, "the product is still running");
        // The product outlives the launcher that started it.
        wait_for("the product to finish on its own", || install.woke() == 1);

        let log = install.log();
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log[0].contains(" entry=btw ") && log[0].ends_with("phase=before slot=b reason=confirmed"), "{log:?}");
        assert!(log[1].ends_with(&format!("phase=started slot=b product_pid={}", product.pid)), "{log:?}");
    }

    #[test]
    fn btw_starts_the_previous_version_only_when_the_confirmed_one_is_refused() {
        let install = Install::new(&[Slot::A, Slot::B], Some((Slot::A, Some(Slot::B))));
        break_product(&install, Slot::A, "truncated");
        assert_eq!(code(&btw(&install).output().unwrap()), 0);
        wait_for("the product's report", || install.started().len() == 1);
        let product = &install.started()[0];
        assert_eq!(product.slot(), "b");
        assert_eq!(product.var("BT_LAUNCH_REASON"), "previous:confirmed-refused:os_error=193");

        // A confirmed version that starts and then crashes: one start.
        install.put_product(Slot::A);
        assert_eq!(code(&btw(&install).env("STUB_ABORT", "1").output().unwrap()), 0);
        wait_for("the product's report", || install.started().len() == 2);
        std::thread::sleep(Duration::from_millis(500));
        let started = install.started();
        assert_eq!(started.len(), 2);
        assert_eq!(started[1].slot(), "a");
    }

    #[test]
    fn btw_reports_what_it_could_not_do_in_the_log_and_its_exit_code() {
        let install = Install::new(&[Slot::A], None);
        assert_eq!(code(&btw(&install).output().unwrap()), exit::NO_SELECTION);
        assert!(install.log()[0].contains(" entry=btw ") && install.log()[0].ends_with("phase=no-selection error=no-record"));

        install.select(Slot::C, None);
        assert_eq!(code(&btw(&install).output().unwrap()), exit::NOTHING_STARTED);
        assert!(install.log().last().unwrap().ends_with("phase=nothing-started"));
        assert!(install.started().is_empty());
    }

    #[test]
    fn the_product_started_by_btw_is_not_born_ignoring_ctrl_c() {
        use std::os::windows::process::CommandExt;
        let install = Install::new(&[Slot::A], Some((Slot::A, None)));
        assert_eq!(code(&btw(&install).creation_flags(0x0000_0200).output().unwrap()), 0);
        wait_for("the product's report", || install.started().len() == 1);
        assert_eq!(install.started()[0].ctrl_c_ignored, "0");
    }
}

// ------------------------------------------------- what the launcher is made of

fn manifest_dependencies(manifest: &Path) -> Vec<String> {
    let text = fs::read_to_string(manifest).unwrap();
    let mut inside = false;
    let mut names = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line.contains("dependencies");
        } else if inside && !line.is_empty() && !line.starts_with('#') {
            names.push(line.split('=').next().unwrap().trim().to_string());
        }
    }
    names
}

#[test]
fn the_launcher_depends_on_std_and_the_shared_std_only_crate() {
    let launcher = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_eq!(manifest_dependencies(&launcher.join("Cargo.toml")), ["bt-install"]);
    assert!(manifest_dependencies(&launcher.join("../install/Cargo.toml")).is_empty());
}

#[test]
fn the_launcher_stays_small() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut lines = 0;
    for file in [src.join("lib.rs"), src.join("bin/bt.rs"), src.join("bin/btw.rs")] {
        lines += fs::read_to_string(file).unwrap().lines().count();
    }
    assert!(lines <= 300, "the launcher is {lines} lines; BT-001 FR-1 asks for about 300 at most");
}

/// Copy a program that is about to be started. On Unix through `cp`: a
/// handle open for writing to such a file must never exist in this
/// process, which runs tests on several threads — a child another test
/// forks meanwhile inherits it until its exec, and starting the program
/// fails with "text file busy" (seen on CI as a confirmed version refused
/// with os_error=26).
fn copy_program(from: &Path, to: &Path) {
    #[cfg(unix)]
    {
        // A new file, not new contents of the old one: `cp` onto a file
        // that exists keeps that file's mode — a product made
        // not-executable would stay so after it is "put" again.
        let _ = fs::remove_file(to);
        assert!(Command::new("cp").arg(from).arg(to).status().unwrap().success(), "cp {} {}", from.display(), to.display());
    }
    #[cfg(not(unix))]
    fs::copy(from, to).unwrap();
}
