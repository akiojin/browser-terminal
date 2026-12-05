//! Starting a successor, with the real product binary and real WMI
//! (Windows): the cases spike S2 measured, as tests.
//!
//! The "successor" is the product in `--self-record <file>` mode: it
//! writes what it finds about itself (rule B's record) and stays until
//! `<file>.go` appears. The "predecessor" is this test binary run as a
//! child, so that it can be put into a Job and killed.
#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use browser_terminal::update::job::OwnJob;
use browser_terminal::update::process::ProcessId;
use browser_terminal::update::spawn::{start_successor, SelfRecord, Spec, SELF_RECORD_ARG};
use browser_terminal::update::verdict::JOB_KILL_ON_CLOSE;

const PRODUCT: &str = env!("CARGO_BIN_EXE_browser-terminal");

/// A scratch directory with Japanese and a space in its path.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Scratch {
        let dir = std::env::temp_dir().join(format!("bt 後継 {}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn record_file(&self) -> PathBuf {
        self.0.join("self record.json")
    }

    fn spec(&self) -> Spec {
        Spec {
            program: PRODUCT.to_string(),
            args: vec![SELF_RECORD_ARG.to_string(), self.record_file().to_string_lossy().into_owned(), "日本語 引数".to_string()],
            env: vec![
                ("BT_TEST_MARK".to_string(), "値 with space".to_string()),
                ("SystemRoot".to_string(), std::env::var("SystemRoot").unwrap()),
                ("TEMP".to_string(), std::env::var("TEMP").unwrap()),
            ],
            current_dir: self.0.to_string_lossy().into_owned(),
        }
    }

    fn record(&self) -> SelfRecord {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(text) = std::fs::read(self.record_file()) {
                if let Ok(record) = serde_json::from_slice(&text) {
                    return record;
                }
            }
            assert!(Instant::now() < deadline, "the successor wrote no record");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Let the successor go, and wait until it is gone.
    fn release(&self, successor: ProcessId) {
        let mut go = self.record_file().into_os_string();
        go.push(".go");
        std::fs::write(&go, "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while successor.is_running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!successor.is_running(), "the successor did not leave");
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn stays_running(process: ProcessId, for_how_long: Duration) -> bool {
    let until = Instant::now() + for_how_long;
    while Instant::now() < until {
        if !process.is_running() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// The successor is not this process's child, has the spec's environment
/// and nothing else, no console, no window, and is in no Job.
#[test]
fn the_successor_is_nobodys_child_and_has_only_what_the_spec_gives_it() {
    let scratch = Scratch::new();
    let spec = scratch.spec();
    let answer = start_successor(Path::new(PRODUCT), &spec, &scratch.0.join("spec.json")).unwrap();
    let successor = answer.started.unwrap();
    let record = scratch.record();

    assert_eq!(record.process, successor);
    assert!(successor.is_running());
    // Its parent is the mediator — which is not this process, and has left.
    assert_eq!(record.parent_pid, Some(answer.mediator.pid));
    assert_ne!(answer.mediator.pid, std::process::id());
    let deadline = Instant::now() + Duration::from_secs(5);
    while answer.mediator.is_running() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!answer.mediator.is_running(), "the mediator stayed");

    // Exactly the spec's environment: neither this process's nor the WMI
    // provider host's. (Windows adds nothing by itself here.)
    let mut expected = spec.env.clone();
    expected.sort();
    assert_eq!(record.env, expected);
    assert_eq!(record.args, spec.args);
    assert_eq!(Path::new(&record.current_dir), scratch.0.as_path());

    assert!(!record.has_console, "the successor has a console");
    assert!(!record.console_window_visible);
    assert!(!record.job.in_job, "{:?}", record.job);

    // The spec and the answer are not left lying around.
    let left: Vec<String> = std::fs::read_dir(&scratch.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(left, ["self record.json"]);
    scratch.release(successor);
}

#[test]
fn a_program_that_cannot_be_started_is_reported_by_the_mediator() {
    let scratch = Scratch::new();
    let mut spec = scratch.spec();
    spec.program = scratch.0.join("no such program.exe").to_string_lossy().into_owned();
    let error = start_successor(Path::new(PRODUCT), &spec, &scratch.0.join("spec.json")).unwrap_err();
    assert!(error.to_string().contains("the mediator could not start the successor"), "{error}");
    assert!(error.to_string().contains("no such program.exe"), "{error}");
    assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 0);
}

#[test]
fn a_mediator_that_does_not_exist_is_refused_by_wmi() {
    let scratch = Scratch::new();
    let error = start_successor(&scratch.0.join("no mediator.exe"), &scratch.spec(), &scratch.0.join("spec.json")).unwrap_err();
    // Win32_Process.Create: 9 = path not found.
    assert!(error.to_string().contains("returned 9"), "{error}");
    assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 0);
}

// ----------------------------------------------- a predecessor held in a Job

/// Not a test of its own: the predecessor's side. Run as a child, it waits
/// for a line, starts the successor, prints its pid and creation time, and
/// then stays until it is killed.
#[test]
fn predecessor_child() {
    let Ok(dir) = std::env::var("BT_TEST_PREDECESSOR_DIR") else { return };
    let scratch = std::mem::ManuallyDrop::new(Scratch(PathBuf::from(dir)));
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let here = browser_terminal::update::job::ambient();
    match start_successor(Path::new(PRODUCT), &scratch.spec(), &scratch.0.join("spec.json")) {
        Ok(answer) => {
            let s = answer.started.unwrap();
            println!("\nSTARTED pid={} created={} pred_in_job={} pred_flags={:?}", s.pid, s.created, here.in_job, here.limit_flags);
        }
        Err(e) => println!("\nFAILED {e}"),
    }
    std::thread::sleep(Duration::from_secs(120));
}

struct Predecessor {
    child: Child,
    out: BufReader<std::process::ChildStdout>,
}

impl Predecessor {
    fn spawn(scratch: &Scratch) -> Predecessor {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "predecessor_child", "--nocapture", "--test-threads=1"])
            .env("BT_TEST_PREDECESSOR_DIR", &scratch.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Predecessor { child, out }
    }

    fn handle(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE
    }

    /// Tell it to start the successor; returns its report line.
    fn start(&mut self) -> String {
        self.child.stdin.as_mut().unwrap().write_all(b"start\n").unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(self.out.read_line(&mut line).unwrap(), 0, "the predecessor ended without a report");
            if line.starts_with("STARTED ") || line.starts_with("FAILED ") {
                return line.trim_end().to_string();
            }
        }
    }

    fn ended_within(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for Predecessor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn started(report: &str) -> ProcessId {
    assert!(report.starts_with("STARTED "), "{report}");
    let field = |name: &str| report.split_whitespace().find_map(|f| f.strip_prefix(name)).unwrap().parse::<u64>().unwrap();
    ProcessId { pid: field("pid=") as u32, created: field("created=") }
}

/// S2 r3 + r4, the Issue #68 event: the predecessor is in a Job that
/// kills on close and allows no breakaway — a Job it does not own. The
/// successor is outside that Job, and when the Job closes and takes the
/// predecessor down, the successor runs on.
#[test]
fn a_predecessor_in_a_kill_on_close_job_gets_its_successor_out_and_the_job_close_spares_it() {
    let scratch = Scratch::new();
    let job = OwnJob::create(JOB_KILL_ON_CLOSE).unwrap();
    let mut predecessor = Predecessor::spawn(&scratch);
    job.assign(predecessor.handle()).unwrap();
    let report = predecessor.start();
    // The precondition, in the predecessor's own words: it WAS in the Job.
    assert!(report.ends_with(&format!("pred_in_job=true pred_flags=Some({JOB_KILL_ON_CLOSE})")), "{report}");
    let successor = started(&report);
    let record = scratch.record();
    assert_eq!(record.process, successor);
    assert!(!record.job.in_job, "the successor inherited the Job: {:?}", record.job);
    assert!(!record.job.dies_with_a_foreign_job());
    assert_ne!(record.parent_pid, Some(predecessor.child.id()));

    // The Job's owner goes: the predecessor is taken down…
    drop(job);
    assert!(predecessor.ended_within(Duration::from_secs(5)), "the predecessor survived the Job");
    // …and the successor is not.
    assert!(stays_running(successor, Duration::from_secs(3)), "the successor died with the predecessor's Job");
    scratch.release(successor);
}

/// S2's tree kill: `taskkill /T` on the predecessor walks the parent-pid
/// tree. The successor is not in it.
#[test]
fn a_tree_kill_of_the_predecessor_does_not_reach_the_successor() {
    let scratch = Scratch::new();
    let mut predecessor = Predecessor::spawn(&scratch);
    let successor = started(&predecessor.start());
    scratch.record();

    let output = Command::new("taskkill").args(["/PID", &predecessor.child.id().to_string(), "/T", "/F"]).output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(predecessor.ended_within(Duration::from_secs(5)), "{text}");
    assert!(!text.contains(&format!("PID {} ", successor.pid)), "the tree kill named the successor: {text}");
    assert!(stays_running(successor, Duration::from_secs(3)), "the successor died in the tree kill");
    scratch.release(successor);
}

/// The predecessor simply ends (the ordinary handover).
#[test]
fn the_successor_outlives_a_predecessor_that_is_killed() {
    let scratch = Scratch::new();
    let mut predecessor = Predecessor::spawn(&scratch);
    let successor = started(&predecessor.start());
    scratch.record();
    predecessor.child.kill().unwrap();
    assert!(predecessor.ended_within(Duration::from_secs(5)));
    assert!(stays_running(successor, Duration::from_secs(3)));
    scratch.release(successor);
}
