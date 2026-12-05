//! End to end, with nothing stood in for: the real launcher binaries
//! (`bt`, `btw.exe`), the real product binary in a slot, a real install
//! directory — the launch probe, starting the product through an entry,
//! the launcher replacement command (complete, cut off at every stage, and
//! while the old entry is running), and the housekeeping at the product's
//! start.
//!
//! Two builds of the launcher are needed, an old and a new one that say
//! which they are. They are built here, from the workspace's `launcher`
//! crate, with a different version compiled in each
//! (`BT_LAUNCHER_BUILD_VERSION`), into their own target directory.

use browser_terminal::install::{probe_entry, ProbeReport};
use bt_install::layout::{self, ENTRY_FILES};
use bt_install::selection::{self, Selection, Slot};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

const PRODUCT: &str = env!("CARGO_BIN_EXE_browser-terminal");
const L1: &str = "L1-test";
const L2: &str = "L2-test";
const BT: &str = if cfg!(windows) { "bt.exe" } else { "bt" };
const STAGES: [&str; 5] = ["before-rename", "after-rename", "mid-copy", "after-copy", "after-verify"];

/// The directory holding the entry binaries built as `version`.
fn launcher_build(version: &'static str) -> PathBuf {
    static BUILDS: OnceLock<Vec<(&'static str, PathBuf)>> = OnceLock::new();
    let builds = BUILDS.get_or_init(|| {
        [L1, L2]
            .into_iter()
            .map(|version| {
                // Next to the directory the product was built into.
                let target = Path::new(PRODUCT).parent().unwrap().parent().unwrap().join("launcher-test-builds").join(version);
                let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
                let built = Command::new(cargo)
                    .current_dir(env!("CARGO_MANIFEST_DIR"))
                    .args(["build", "--quiet", "-p", "bt-launcher", "--bin", "bt", "--bin", "btw", "--target-dir"])
                    .arg(&target)
                    .env("BT_LAUNCHER_BUILD_VERSION", version)
                    .output()
                    .expect("run cargo to build the launcher");
                assert!(built.status.success(), "building the launcher ({version}) failed:\n{}", String::from_utf8_lossy(&built.stderr));
                (version, target.join("debug"))
            })
            .collect()
    });
    builds.iter().find(|(v, _)| *v == version).unwrap().1.clone()
}

/// A real install: the entries of one launcher build, the product in slot
/// a, the record `a` / no previous. Removed on drop.
struct Install {
    dir: PathBuf,
}

impl Install {
    fn new() -> Install {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("bt 実機 install-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let install = Install { dir };
        for entry in ENTRY_FILES {
            fs::copy(launcher_build(L1).join(entry), install.dir.join(entry)).unwrap();
        }
        install.put_product(Slot::A);
        selection::write(&install.dir, &Selection::new(Slot::A, None).unwrap()).unwrap();
        install
    }

    fn put_product(&self, slot: Slot) {
        let path = layout::product_path(&self.dir, slot);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(PRODUCT, path).unwrap();
    }

    fn product(&self) -> PathBuf {
        layout::product_path(&self.dir, Slot::A)
    }

    fn probe(&self, entry: &str) -> Result<ProbeReport, String> {
        probe_entry(&self.dir.join(entry), Duration::from_secs(30))
    }

    /// The launcher version the entry reports, or why it does not start
    /// the product.
    fn version(&self, entry: &str) -> Result<String, String> {
        Ok(self.probe(entry)?.launch.expect("started by a launcher").launcher_version)
    }

    fn versions(&self) -> Vec<Result<String, String>> {
        ENTRY_FILES.iter().map(|entry| self.version(entry)).collect()
    }

    /// The names in the install directory that belong to the entries
    /// (`bt.exe`, `bt.exe.old`, …).
    fn entry_files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| ENTRY_FILES.iter().any(|entry| name.starts_with(entry)))
            .collect();
        names.sort();
        names
    }

    /// The replacement command, run by the product in slot a directly.
    fn replace(&self, new_builds: &Path, vars: &[(&str, &str)]) -> Output {
        Command::new(self.product())
            .arg("--replace-launcher")
            .arg(new_builds)
            .args(["--expect-launcher-version", L2])
            .envs(vars.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.join(layout::LAUNCHER_LOG)).unwrap_or_default()
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        for _ in 0..100 {
            if fs::remove_dir_all(&self.dir).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn all_entries() -> Vec<String> {
    let mut names: Vec<String> = ENTRY_FILES.iter().map(|s| s.to_string()).collect();
    names.sort();
    names
}

fn ok(versions: &[&str]) -> Vec<Result<String, String>> {
    versions.iter().map(|v| Ok(v.to_string())).collect()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// End the product process `pid` — only if the process of that number is
/// (still) the product: a number read from a log may have been given to
/// another process since.
fn kill_pid(pid: u32) {
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/F", "/FI", &format!("PID eq {pid}"), "/FI", &format!("IMAGENAME eq {}", layout::PRODUCT_FILE)])
        .output();
    #[cfg(unix)]
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).output();
}

// ------------------------------------------------------------ the launch probe

#[test]
fn every_entry_starts_the_real_product() {
    let install = Install::new();
    for entry in ENTRY_FILES {
        let report = install.probe(entry).unwrap_or_else(|why| panic!("{entry}: {why}"));
        assert_eq!(report.product_version, browser_terminal::VERSION);
        let launch = report.launch.unwrap();
        assert_eq!(launch.launcher_version, L1);
        assert_eq!(launch.entry, Path::new(entry).file_stem().unwrap().to_str().unwrap());
        assert_eq!((launch.slot.as_str(), launch.reason.as_str()), ("a", "confirmed"));
        assert!(install.log().contains(&format!(" id={} ", launch.id)), "the launch id is in the launcher's log");
    }
    // A probe started nothing and changed nothing: no config, no store —
    // just the launcher's own log.
    let mut names: Vec<String> = fs::read_dir(&install.dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    let mut expected = all_entries();
    expected.extend(["launcher.log".to_string(), "selection".to_string(), "slots".to_string()]);
    expected.sort();
    assert_eq!(names, expected);
}

#[test]
fn the_probe_answers_without_a_launcher_too_and_takes_exactly_one_value() {
    let dir = std::env::temp_dir().join(format!("bt-probe-direct-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("答え.txt");
    let mut direct = Command::new(PRODUCT);
    for name in ["BT_LAUNCHER_VERSION", "BT_LAUNCHER_ENTRY", "BT_LAUNCH_ID", "BT_LAUNCH_SLOT", "BT_LAUNCH_REASON"] {
        direct.env_remove(name);
    }
    let output = direct.arg("--launch-probe").arg(&file).output().unwrap();
    assert!(output.status.success());
    let answer = fs::read_to_string(&file).unwrap();
    assert_eq!(text(&output.stdout), answer);
    let report = ProbeReport::parse(&answer).unwrap();
    assert_eq!((report.product_version.as_str(), report.launch), (browser_terminal::VERSION, None));
    // Only the answer was written.
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

    let missing = Command::new(PRODUCT).arg("--launch-probe").output().unwrap();
    assert_eq!(missing.status.code(), Some(1));
    let extra = Command::new(PRODUCT).arg("--launch-probe").arg(&file).arg("more").output().unwrap();
    assert_eq!(extra.status.code(), Some(1));
    // Anywhere but first it is not the probe.
    let later = Command::new(PRODUCT).args(["--dev-trim-scrollback", "1", "--launch-probe", "x"]).output().unwrap();
    assert_eq!(later.status.code(), Some(1));
    assert!(text(&later.stderr).contains("unknown argument: --launch-probe"), "{}", text(&later.stderr));
    fs::remove_dir_all(&dir).unwrap();
}

// ------------------------------------------- the real product through the launcher

#[test]
fn the_product_runs_through_bt_with_its_stdio_and_exit_code() {
    let install = Install::new();
    let run = |program: &Path, args: &[&str], input: &str| {
        let mut child = Command::new(program).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        // A product that refuses its arguments ends without reading its
        // input: the pipe may be closed before everything is written.
        match child.stdin.take().unwrap().write_all(input.as_bytes()) {
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => panic!("writing the input: {e}"),
            _ => {}
        }
        child.wait_with_output().unwrap()
    };
    let input = "行1\r\n行2 日本語\r\n".repeat(50);
    // The same command, directly and through bt: the same bytes out, the
    // same exit code.
    for args in [&["--dev-trim-scrollback", "200"][..], &["--dev-trim-scrollback", "not-a-number"], &["--no-such-argument"]] {
        let direct = run(&install.product(), args, &input);
        let through = run(&install.dir.join(BT), args, &input);
        assert_eq!(through.status.code(), direct.status.code(), "{args:?}");
        assert_eq!(through.stdout, direct.stdout, "{args:?}");
        assert_eq!(text(&through.stderr), text(&direct.stderr), "{args:?}");
    }
    let trimmed = run(&install.dir.join(BT), &["--dev-trim-scrollback", "200"], &input);
    assert!(trimmed.status.success() && !trimmed.stdout.is_empty() && trimmed.stdout.len() <= 200);
    assert_eq!(run(&install.dir.join(BT), &["--no-such-argument"], "").status.code(), Some(1));
}

#[test]
fn a_confirmed_version_that_cannot_be_created_starts_the_previous_real_product() {
    let install = Install::new();
    install.put_product(Slot::B);
    selection::write(&install.dir, &Selection::new(Slot::B, Some(Slot::A)).unwrap()).unwrap();
    assert_eq!(install.probe(BT).unwrap().launch.unwrap().slot, "b");

    // Not a program any more.
    let confirmed = layout::product_path(&install.dir, Slot::B);
    fs::write(&confirmed, b"damaged beyond recognition
".repeat(1000)).unwrap();
    for entry in ENTRY_FILES {
        let launch = install.probe(entry).unwrap().launch.unwrap();
        assert_eq!(launch.slot, "a", "{entry}");
        assert!(launch.reason.starts_with("previous:confirmed-refused:os_error="), "{entry}: {}", launch.reason);
    }
    // The record still names b: nothing was "repaired" by starting a.
    assert_eq!(fs::read(install.dir.join("selection")).unwrap(), b"b\na\n");
}

// ---------------------------------------------------------------- replacement

#[test]
fn the_replace_command_replaces_every_entry() {
    let install = Install::new();
    assert_eq!(install.versions(), ok(&[L1; 2][..ENTRY_FILES.len()]));
    let output = install.replace(&launcher_build(L2), &[]);
    let stdout = text(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}\n{}", text(&output.stderr));
    for entry in ENTRY_FILES {
        assert!(stdout.contains(&format!("  {entry}: replaced (launcher v{L2})")), "{stdout}");
    }
    assert_eq!(install.versions(), ok(&[L2; 2][..ENTRY_FILES.len()]));
    // No entry was running: nothing is left over.
    assert_eq!(install.entry_files(), all_entries());

    // Again: nothing to do.
    let again = install.replace(&launcher_build(L2), &[]);
    assert_eq!(again.status.code(), Some(0));
    assert_eq!(text(&again.stdout).matches("already the new build").count(), ENTRY_FILES.len());
}

/// The usual way to reach the command is through `bt` itself — the entry
/// being replaced is then running.
#[test]
fn the_replace_command_works_through_the_entry_it_replaces() {
    let install = Install::new();
    let through_bt = |install: &Install| {
        Command::new(install.dir.join(BT))
            .arg("--replace-launcher")
            .arg(launcher_build(L2))
            .args(["--expect-launcher-version", L2])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let output = through_bt(&install);
    let stdout = text(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}\n{}", text(&output.stderr));
    assert_eq!(install.versions(), ok(&[L2; 2][..ENTRY_FILES.len()]));
    if cfg!(windows) {
        // The running bt.exe (L1) was renamed and replaced underneath
        // itself; its file cannot be removed while it runs. That is a
        // completed replacement, and it says so.
        assert!(stdout.contains(&format!("  bt.exe: replaced (launcher v{L2}); the old file is still in use")), "{stdout}");
        assert!(stdout.contains(&format!("  btw.exe: replaced (launcher v{L2})\n")), "{stdout}");
        assert_eq!(install.entry_files(), ["bt.exe", "bt.exe.old", "btw.exe"]);
        // The next run — through the new bt.exe — removes the leftover.
        let again = through_bt(&install);
        assert_eq!(again.status.code(), Some(0), "{}", text(&again.stderr));
        assert!(text(&again.stdout).contains("  bt.exe: an earlier replacement had completed; finished it"), "{}", text(&again.stdout));
    }
    assert_eq!(install.entry_files(), all_entries());
    assert_eq!(install.versions(), ok(&[L2; 2][..ENTRY_FILES.len()]));
}

/// A product started by the old `bt` keeps running, untouched, while `bt`
/// is replaced underneath it, and the old `bt` still passes on its result.
#[test]
fn an_entry_is_replaced_while_the_old_one_is_running_a_product() {
    let install = Install::new();
    let mut running = Command::new(install.dir.join(BT))
        .args(["--dev-trim-scrollback", "64"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // The product must be running (waiting for its input) before the
    // replacement starts. Windows: the launcher has logged that the
    // process exists. Linux: the process we started has become the product.
    // Elsewhere there is nothing to observe but the log line before the exec.
    let product_runs = || {
        if cfg!(windows) {
            return install.log().contains("phase=started");
        }
        match fs::read_link(format!("/proc/{}/exe", running.id())) {
            Ok(exe) => exe.ends_with(Path::new("slots").join("a").join(layout::PRODUCT_FILE)),
            Err(_) => !Path::new("/proc/self/exe").exists() && install.log().contains("phase=before"),
        }
    };
    wait_for("the old entry to start the product", product_runs);
    std::thread::sleep(Duration::from_millis(300));

    let output = install.replace(&launcher_build(L2), &[]);
    let stdout = text(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}\n{}", text(&output.stderr));
    assert_eq!(install.versions(), ok(&[L2; 2][..ENTRY_FILES.len()]));
    if cfg!(windows) {
        assert!(stdout.contains("bt.exe: replaced") && stdout.contains("the old file is still in use"), "{stdout}");
        assert_eq!(install.entry_files(), ["bt.exe", "bt.exe.old", "btw.exe"]);
    }

    // The old entry and its product finish their work as if nothing happened.
    running.stdin.take().unwrap().write_all(b"still here\n").unwrap();
    let finished = running.wait_with_output().unwrap();
    assert_eq!(finished.status.code(), Some(0));
    assert_eq!(text(&finished.stdout), "still here\n");

    // Now the old file can go: the next replacement run finishes it.
    assert_eq!(install.replace(&launcher_build(L2), &[]).status.code(), Some(0));
    assert_eq!(install.entry_files(), all_entries());
}

/// The replacement command's process ends at each stage, for each entry.
/// Whatever it leaves, an entry still starts the product (where there are
/// two), and running the command again ends with the new launcher
/// everywhere and nothing left over.
#[test]
#[cfg_attr(not(debug_assertions), ignore = "cutting the command off needs BT_DEBUG_SWAP_DIE_AT, which only debug builds have")]
fn a_replacement_killed_at_any_stage_leaves_a_working_entry_and_converges() {
    for entry in ENTRY_FILES {
        for stage in STAGES {
            let install = Install::new();
            let killed = install.replace(&launcher_build(L2), &[("BT_DEBUG_SWAP_DIE_AT", &format!("{entry}:{stage}"))]);
            assert_eq!(killed.status.code(), Some(99), "{entry} {stage}: {}", text(&killed.stderr));

            // What the files are (S4, check 2).
            let old = format!("{entry}.old");
            let mut expected = all_entries();
            match stage {
                "before-rename" => {}
                "after-rename" => {
                    expected.retain(|name| name != entry);
                    expected.push(old.clone());
                }
                _ => expected.push(old.clone()),
            }
            expected.sort();
            assert_eq!(install.entry_files(), expected, "{entry} {stage}");
            if stage != "before-rename" {
                assert_eq!(fs::read(install.dir.join(&old)).unwrap(), fs::read(launcher_build(L1).join(entry)).unwrap(), "{entry} {stage}: .old is the whole earlier build");
            }

            // Who still starts the product. Entries before this one in the
            // order were already replaced.
            let position = ENTRY_FILES.iter().position(|e| e == entry).unwrap();
            for (index, other) in ENTRY_FILES.iter().enumerate() {
                let version = install.version(other);
                if other != entry {
                    assert_eq!(version, Ok(if index < position { L2 } else { L1 }.to_string()), "{entry} {stage}: the other entry ({other})");
                    continue;
                }
                match stage {
                    "before-rename" => assert_eq!(version, Ok(L1.to_string()), "{entry} {stage}"),
                    // Missing, or half a program: the system refuses it
                    // outright — nothing half-starts.
                    "after-rename" | "mid-copy" => {
                        let why = version.unwrap_err();
                        assert!(why.starts_with("it cannot be started: "), "{entry} {stage}: {why}");
                    }
                    _ => assert_eq!(version, Ok(L2.to_string()), "{entry} {stage}"),
                }
            }

            // Run it again.
            let rerun = install.replace(&launcher_build(L2), &[]);
            assert_eq!(rerun.status.code(), Some(0), "{entry} {stage}: {}\n{}", text(&rerun.stdout), text(&rerun.stderr));
            assert_eq!(install.versions(), ok(&[L2; 2][..ENTRY_FILES.len()]), "{entry} {stage}");
            assert_eq!(install.entry_files(), all_entries(), "{entry} {stage}");
        }
    }
}

#[test]
fn a_new_build_that_is_not_a_program_is_taken_out_again() {
    let install = Install::new();
    let broken = install.dir.join("broken-builds");
    fs::create_dir_all(&broken).unwrap();
    for entry in ENTRY_FILES {
        let whole = fs::read(launcher_build(L2).join(entry)).unwrap();
        fs::write(broken.join(entry), &whole[..whole.len() / 2]).unwrap();
    }
    let output = install.replace(&broken, &[]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = text(&output.stderr);
    assert!(stderr.contains(&format!("  {}: NOT replaced: the new build did not start the product", ENTRY_FILES[0])), "{stderr}");
    assert!(stderr.contains("the earlier build is back in place"), "{stderr}");
    // Every entry is what it was, and works.
    assert_eq!(install.versions(), ok(&[L1; 2][..ENTRY_FILES.len()]));
    assert_eq!(install.entry_files(), all_entries());
}

#[test]
fn a_new_build_of_the_wrong_version_is_taken_out_again() {
    let install = Install::new();
    // The "new" builds are L1 again, but L2 is expected. (They differ from
    // what is installed only in what is asked of them.)
    let wrong = install.dir.join("wrong-builds");
    fs::create_dir_all(&wrong).unwrap();
    for entry in ENTRY_FILES {
        // A copy (it keeps the permission to execute), with bytes appended.
        fs::copy(launcher_build(L1).join(entry), wrong.join(entry)).unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(wrong.join(entry)).unwrap();
        file.write_all(b"\0padding so that the file is not byte-identical").unwrap();
    }
    let output = install.replace(&wrong, &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains(&format!("it reports launcher v{L1}, not v{L2}")), "{}", text(&output.stderr));
    assert_eq!(install.versions(), ok(&[L1; 2][..ENTRY_FILES.len()]));
    assert_eq!(install.entry_files(), all_entries());
}

/// The product itself, put where an entry should be, is not a launcher —
/// also when the command runs through a real launcher and so carries a
/// launcher's variables itself.
#[test]
fn the_product_in_an_entrys_place_is_not_taken_for_a_launcher() {
    let install = Install::new();
    let not_launchers = install.dir.join("not-launchers");
    fs::create_dir_all(&not_launchers).unwrap();
    for entry in ENTRY_FILES {
        fs::copy(PRODUCT, not_launchers.join(entry)).unwrap();
    }
    let output = Command::new(install.dir.join(BT)).arg("--replace-launcher").arg(&not_launchers).stdin(Stdio::null()).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", text(&output.stdout));
    let stderr = text(&output.stderr);
    assert!(stderr.contains("NOT replaced: the new build did not start the product"), "{stderr}");
    assert!(stderr.contains("the product answered, but not through a launcher"), "{stderr}");
    assert!(stderr.contains("the earlier build is back in place"), "{stderr}");
    assert_eq!(install.versions(), ok(&[L1; 2][..ENTRY_FILES.len()]));
    assert_eq!(install.entry_files(), all_entries());
}

/// Windows: a new build that is refused while someone is running it cannot
/// be removed. It is moved out of the entry's place all the same, and the
/// earlier build comes back — also a second time, while the first refused
/// build is still running. The leftovers go once nobody runs them.
#[cfg(windows)]
#[test]
fn a_refused_new_build_that_is_running_does_not_stay_in_place() {
    use browser_terminal::launcher_swap::{self, Stage, Swap, SwapError};
    use std::cell::RefCell;
    let install = Install::new();
    // "New" builds of the wrong version (L1 with other bytes).
    let wrong = install.dir.join("wrong-builds");
    fs::create_dir_all(&wrong).unwrap();
    for entry in ENTRY_FILES {
        fs::copy(launcher_build(L1).join(entry), wrong.join(entry)).unwrap();
        fs::OpenOptions::new().append(true).open(wrong.join(entry)).unwrap().write_all(b"\0other bytes").unwrap();
    }
    // Once the new bt.exe is in place — before it is checked — someone
    // starts it, and it keeps running.
    let running: RefCell<Vec<Child>> = RefCell::new(Vec::new());
    let at = |entry: &str, stage: Stage| {
        if entry == "bt.exe" && stage == Stage::AfterCopy {
            let child = Command::new(install.dir.join("bt.exe"))
                .args(["--dev-trim-scrollback", "8"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            running.borrow_mut().push(child);
        }
        true
    };
    let probe = |entry: &Path| probe_entry(entry, Duration::from_secs(30));
    let swap = Swap { install: &install.dir, new_builds: &wrong, entries: ENTRY_FILES, expect_version: Some(L2), probe: &probe, at: &at };
    let leftovers = [vec!["bt.exe", "bt.exe.rejected", "btw.exe"], vec!["bt.exe", "bt.exe.rejected", "bt.exe.rejected.1", "btw.exe"]];
    for expected in leftovers {
        let refused = launcher_swap::replace_entry(&swap, "bt.exe").unwrap_err();
        assert!(matches!(&refused, SwapError::NotVerified { restored: true, .. }), "{refused}");

        // The earlier build is the entry again, whole; the refused one is
        // aside, still running.
        assert_eq!(fs::read(install.dir.join("bt.exe")).unwrap(), fs::read(launcher_build(L1).join("bt.exe")).unwrap());
        assert_eq!(install.entry_files(), expected);
        assert_eq!(install.versions(), ok(&[L1, L1]));
        // Nothing for the recovery at a start to mistake for a finished
        // replacement: there is no .old (and no note of a refusal).
        assert!(launcher_swap::recover(&install.dir, ENTRY_FILES, &probe).unwrap().is_empty());
        assert_eq!(install.entry_files(), expected);
    }

    // Their users are done: the leftovers go at the next opportunity.
    for mut child in running.take() {
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }
    assert!(launcher_swap::recover(&install.dir, ENTRY_FILES, &probe).unwrap().is_empty());
    assert_eq!(install.entry_files(), all_entries());
}

#[test]
fn a_missing_new_build_refuses_before_anything_is_touched() {
    let install = Install::new();
    let incomplete = install.dir.join("incomplete-builds");
    fs::create_dir_all(&incomplete).unwrap();
    // Only the last entry's build is there.
    let last = ENTRY_FILES.last().unwrap();
    fs::copy(launcher_build(L2).join(last), incomplete.join(last)).unwrap();
    if ENTRY_FILES.len() > 1 {
        let output = install.replace(&incomplete, &[]);
        assert_eq!(output.status.code(), Some(1));
        assert!(text(&output.stderr).contains("cannot be used"), "{}", text(&output.stderr));
        assert_eq!(install.versions(), ok(&[L1; 2][..ENTRY_FILES.len()]));
    }
    let output = install.replace(&install.dir.join("no-such-directory"), &[]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(install.versions(), ok(&[L1; 2][..ENTRY_FILES.len()]));
    assert_eq!(install.entry_files(), all_entries());
}

#[test]
fn the_replace_command_needs_an_install() {
    // The product as built, outside any install.
    let output = Command::new(PRODUCT).arg("--replace-launcher").arg(launcher_build(L2)).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("works only from an installed copy"), "{}", text(&output.stderr));
    let alone = Command::new(PRODUCT).args(["--expect-launcher-version", "x", "--dev-trim-scrollback", "x"]).output().unwrap();
    assert_eq!(alone.status.code(), Some(1));
}

// ------------------------------------------------- housekeeping at the product's start

/// The real server, started through an entry, with its output read line by
/// line. Killed on drop.
struct Server {
    child: Child,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
    install_dir: PathBuf,
    /// The length of `launcher.log` when this server was started: what
    /// the launcher logged before that is about other processes.
    log_start: usize,
}

impl Server {
    fn start(install: &Install, entry: &str) -> Server {
        // A port that is free right now.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let config_dir = install.dir.join("config");
        fs::create_dir_all(&config_dir).unwrap();
        let config = config_dir.join("config.toml");
        fs::write(&config, format!("port = {port}\ntoken = \"test-token\"\nbind = \"127.0.0.1\"\n")).unwrap();
        let log_start = install.log().len();
        let mut child = Command::new(install.dir.join(entry))
            .arg("--config")
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (send, lines) = mpsc::channel();
        if let Some(stdout) = child.stdout.take() {
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if send.send(line).is_err() {
                        break;
                    }
                }
            });
        }
        Server { child, lines, seen: Vec::new(), install_dir: install.dir.clone(), log_start }
    }

    /// Read the output until a line contains `needle`.
    fn wait_for_line(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            if let Some(line) = self.seen.iter().find(|l| l.contains(needle)) {
                return line.clone();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => self.seen.push(line),
                Err(_) => panic!("no output line with {needle:?}; the output was:\n{}", self.seen.join("\n")),
            }
        }
    }

    /// The product this server's entry started, once the launcher has
    /// logged it (Windows; on Unix the entry becomes the product and
    /// nothing is logged). Only lines written since this server was
    /// started, by the entry process this server started, count.
    fn product_pid(&self) -> Option<u32> {
        let log = fs::read_to_string(self.install_dir.join(layout::LAUNCHER_LOG)).unwrap_or_default();
        let ours = format!(" pid={} ", self.child.id());
        log.get(self.log_start..)?.lines().filter(|l| l.contains(&ours)).find_map(|l| l.split("product_pid=").nth(1)?.trim().parse().ok())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Windows: the entry is a separate process (or gone already); the
        // product is the one the launcher logged. Unix: bt is the product.
        if cfg!(windows) {
            // The launcher logs the product right after creating it.
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.product_pid().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(25));
            }
            if let Some(pid) = self.product_pid() {
                kill_pid(pid);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn set_age(path: &Path, age: Duration) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - age).unwrap();
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "cutting the command off needs BT_DEBUG_SWAP_DIE_AT, which only debug builds have")]
fn the_product_says_how_it_was_launched_and_cleans_up_at_its_start() {
    let install = Install::new();
    // Left by interrupted writers of the record: one long ago, one just now.
    fs::write(install.dir.join("selection.tmp.4242"), b"b\n").unwrap();
    set_age(&install.dir.join("selection.tmp.4242"), Duration::from_secs(600));
    fs::write(install.dir.join("selection.tmp.4243"), b"b\n").unwrap();
    // A replacement of bt that was cut off after the new build was in place.
    let killed = install.replace(&launcher_build(L2), &[("BT_DEBUG_SWAP_DIE_AT", &format!("{BT}:after-copy"))]);
    assert_eq!(killed.status.code(), Some(99));
    assert!(install.dir.join(format!("{BT}.old")).exists());

    let mut server = Server::start(&install, BT);
    server.wait_for_line("listening on http://127.0.0.1:");
    assert_eq!(server.wait_for_line("launcher: "), format!("launcher: v{L2} (bt), slot a"));
    assert_eq!(server.wait_for_line("selection file"), "install: removed 1 leftover temporary selection file(s)");
    assert_eq!(
        server.wait_for_line(&format!("install: {BT}: ")),
        format!("install: {BT}: an interrupted replacement had completed; removed the old file")
    );
    assert!(!server.seen.iter().any(|l| l.contains("PREVIOUS")), "{:?}", server.seen);

    // The old temporary file and the leftover entry are gone; the young
    // temporary file (its writer may be alive) and the record stay.
    assert!(!install.dir.join("selection.tmp.4242").exists());
    assert!(install.dir.join("selection.tmp.4243").exists());
    assert_eq!(fs::read(install.dir.join("selection")).unwrap(), b"a\n\n");
    assert_eq!(install.entry_files(), all_entries());
    drop(server);
    assert_eq!(install.version(BT), Ok(L2.to_string()));
}

#[test]
fn a_product_started_from_the_previous_version_says_so() {
    let install = Install::new();
    // The record names b, where there is no product at all.
    selection::write(&install.dir, &Selection::new(Slot::B, Some(Slot::A)).unwrap()).unwrap();
    let mut server = Server::start(&install, BT);
    server.wait_for_line("listening on http://127.0.0.1:");
    assert_eq!(server.wait_for_line("launcher: "), format!("launcher: v{L1} (bt), slot a"));
    let warning = server.wait_for_line("WARNING: this is the PREVIOUS version");
    // The slot's directory does not exist: "path not found" (3) on Windows, ENOENT (2) elsewhere.
    let os_error = if cfg!(windows) { 3 } else { 2 };
    assert!(warning.contains("(slot a)") && warning.contains(&format!("(confirmed-refused:os_error={os_error})")), "{warning}");
    // Nothing to clean up: no housekeeping lines.
    std::thread::sleep(Duration::from_millis(500));
    while let Ok(line) = server.lines.try_recv() {
        server.seen.push(line);
    }
    assert!(!server.seen.iter().any(|l| l.starts_with("install: ")), "{:?}", server.seen);
    assert_eq!(fs::read(install.dir.join("selection")).unwrap(), b"b\na\n");
}

/// Windows: the console entry was left missing or half-copied by a killed
/// replacement. The product, started through the other entry, puts the
/// earlier launcher back.
#[cfg(windows)]
#[test]
#[cfg_attr(not(debug_assertions), ignore = "cutting the command off needs BT_DEBUG_SWAP_DIE_AT, which only debug builds have")]
fn a_product_started_through_the_other_entry_undoes_an_unfinished_replacement() {
    for stage in ["after-rename", "mid-copy"] {
        let install = Install::new();
        // btw.exe is replaced first and completes; bt.exe is cut off.
        let killed = install.replace(&launcher_build(L2), &[("BT_DEBUG_SWAP_DIE_AT", &format!("bt.exe:{stage}"))]);
        assert_eq!(killed.status.code(), Some(99));
        assert!(install.version("bt.exe").is_err(), "{stage}");
        assert_eq!(install.version("btw.exe"), Ok(L2.to_string()), "{stage}");

        let server = Server::start(&install, "btw.exe");
        wait_for("the product to put the earlier bt.exe back", || install.entry_files() == all_entries());
        wait_for("the product to be logged", || server.product_pid().is_some());
        drop(server);
        assert_eq!(install.versions(), [Ok(L2.to_string()), Ok(L1.to_string())], "{stage}: btw.exe, bt.exe");
        // …and the replacement can then be run to its end.
        assert_eq!(install.replace(&launcher_build(L2), &[]).status.code(), Some(0), "{stage}");
        assert_eq!(install.versions(), ok(&[L2, L2]), "{stage}");
    }
}

/// A product that starts while a replacement is running leaves its files
/// alone (they are not leftovers).
#[test]
#[cfg_attr(not(debug_assertions), ignore = "cutting the command off needs BT_DEBUG_SWAP_DIE_AT, which only debug builds have")]
fn a_product_starting_during_a_replacement_does_not_interfere() {
    let install = Install::new();
    let killed = install.replace(&launcher_build(L2), &[("BT_DEBUG_SWAP_DIE_AT", &format!("{BT}:after-copy"))]);
    assert_eq!(killed.status.code(), Some(99));
    let before = install.entry_files();
    // Stand in for the running replacement: hold its lock.
    let lock = fs::OpenOptions::new().write(true).open(install.dir.join("launcher-swap.lock")).unwrap();
    lock.try_lock().expect("the killed command's lock is free");

    let mut server = Server::start(&install, BT);
    assert_eq!(
        server.wait_for_line("install: launcher replacement"),
        "install: launcher replacement not checked: another launcher replacement is in progress"
    );
    assert_eq!(install.entry_files(), before);
    // The command itself refuses as well.
    let refused = install.replace(&launcher_build(L2), &[]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(text(&refused.stderr).contains("another launcher replacement is in progress"), "{}", text(&refused.stderr));
    assert_eq!(install.entry_files(), before);
}
