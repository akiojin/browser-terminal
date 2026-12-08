//! Starting a successor, with the real product binary (Linux, macOS):
//! what the successor must survive, as tests (BT-001 rule C, BT-002
//! NFR-2).
//!
//! On these systems nothing like a Job holds processes together; what
//! takes a successor down with its predecessor is the process group (a
//! kill of the group; a supervisor — launchd — that ends the group of the
//! job it started when that job's process ends) and the session (the
//! hang-up when its terminal goes). So the successor has a session of its
//! own, and its parent — the mediator — is gone at once.
//!
//! The "successor" is the product in `--self-record <file>` mode: it
//! writes what it finds about itself (rule B's record) and stays until
//! `<file>.go` appears. The "predecessor" is this test binary run as a
//! child, in a process group of its own, so that the group can be killed.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use browser_terminal::update::process::ProcessId;
use browser_terminal::update::spawn::{start_successor, SelfRecord, Spec, SELF_RECORD_ARG};

const PRODUCT: &str = env!("CARGO_BIN_EXE_browser-terminal");

/// A scratch directory with Japanese and a space in its path.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Scratch {
        // (Resolved: the successor reports its directory as the system
        // names it, and the temporary directory may be behind a link.)
        let temp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let dir = temp.join(format!("bt 後継 {}", uuid::Uuid::new_v4()));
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
            env: vec![("BT_TEST_MARK".to_string(), "値 with space".to_string()), ("HOME".to_string(), self.0.to_string_lossy().into_owned())],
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

/// One number `ps` knows about a process (`ppid`, `pgid`, `sess`).
fn ps(field: &str, pid: u32) -> Option<u32> {
    let output = Command::new("ps").args(["-o", &format!("{field}="), "-p", &pid.to_string()]).output().ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

fn own_group() -> u32 {
    ps("pgid", std::process::id()).unwrap()
}

/// The successor is nobody's child, leads a session of its own without a
/// terminal, and has the spec's environment and nothing else.
#[test]
fn the_successor_is_nobodys_child_and_has_only_what_the_spec_gives_it() {
    let scratch = Scratch::new();
    let spec = scratch.spec();
    let answer = start_successor(Path::new(PRODUCT), &spec, &scratch.0.join("spec.json")).unwrap();
    let successor = answer.started.unwrap();
    let record = scratch.record();

    assert_eq!(record.process, successor);
    assert!(successor.is_running());
    // The mediator is not this process, and has left…
    assert_ne!(answer.mediator.pid, std::process::id());
    let deadline = Instant::now() + Duration::from_secs(5);
    while answer.mediator.is_running() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!answer.mediator.is_running(), "the mediator stayed");
    // …so the successor, which the mediator started, is nobody's child
    // now: the system's first process took it over. (At its start it was
    // the mediator's, or already nobody's.)
    assert!(record.parent_pid == Some(answer.mediator.pid) || record.parent_pid == Some(1), "{record:?}");
    assert_eq!(ps("ppid", successor.pid), Some(1));

    // A session and a process group that are not this process's — the
    // mediator's own, which it made before it started anything — and no
    // terminal: a hang-up or a kill of this group is not the successor's.
    assert_eq!(record.session, Some(answer.mediator.pid), "{record:?}");
    assert_eq!(record.process_group, Some(answer.mediator.pid), "{record:?}");
    assert_ne!(record.process_group, Some(own_group()));
    assert!(!record.has_console, "the successor has a terminal");
    assert!(!record.job.in_job, "{:?}", record.job);

    // Exactly the spec's environment, not this process's.
    let mut expected = spec.env.clone();
    expected.sort();
    // (macOS: the system's own libraries add one name of their own to
    // every process that loads them.)
    let found: Vec<_> = record.env.iter().filter(|(name, _)| name != "__CF_USER_TEXT_ENCODING").cloned().collect();
    assert_eq!(found, expected);
    assert_eq!(record.args, spec.args);
    assert_eq!(Path::new(&record.current_dir), scratch.0.as_path());

    // The spec and the answer are not left lying around.
    let left: Vec<String> = std::fs::read_dir(&scratch.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(left, ["self record.json"]);
    scratch.release(successor);
}

#[test]
fn a_program_that_cannot_be_started_is_reported_by_the_mediator() {
    let scratch = Scratch::new();
    let mut spec = scratch.spec();
    spec.program = scratch.0.join("no such program").to_string_lossy().into_owned();
    let error = start_successor(Path::new(PRODUCT), &spec, &scratch.0.join("spec.json")).unwrap_err();
    assert!(error.to_string().contains("the mediator could not start the successor"), "{error}");
    assert!(error.to_string().contains("no such program"), "{error}");
    assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 0);
}

#[test]
fn a_mediator_that_does_not_exist_is_an_error_and_leaves_nothing() {
    let scratch = Scratch::new();
    let error = start_successor(&scratch.0.join("no mediator"), &scratch.spec(), &scratch.0.join("spec.json")).unwrap_err();
    assert!(error.to_string().contains("starting the mediator"), "{error}");
    assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 0);
}

// ------------------------------------- a predecessor that is ended with its group

/// Not a test of its own: the predecessor's side. Run as a child, it waits
/// for a line, starts the successor, prints its pid and creation time, and
/// then stays until it is killed.
#[test]
fn predecessor_child() {
    let Ok(dir) = std::env::var("BT_TEST_PREDECESSOR_DIR") else { return };
    let scratch = std::mem::ManuallyDrop::new(Scratch(PathBuf::from(dir)));
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    match start_successor(Path::new(PRODUCT), &scratch.spec(), &scratch.0.join("spec.json")) {
        Ok(answer) => {
            let s = answer.started.unwrap();
            println!("\nSTARTED pid={} created={} pred_group={}", s.pid, s.created, own_group());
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
    /// In a process group of its own (it leads it).
    fn spawn(scratch: &Scratch) -> Predecessor {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "predecessor_child", "--nocapture", "--test-threads=1"])
            .env("BT_TEST_PREDECESSOR_DIR", &scratch.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Predecessor { child, out }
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

/// The whole group of the predecessor is killed — what a supervisor does
/// with the job it started, and what "kill the tree" amounts to here. The
/// successor is not in that group, and runs on.
#[test]
fn a_kill_of_the_predecessors_group_spares_the_successor() {
    let scratch = Scratch::new();
    let mut predecessor = Predecessor::spawn(&scratch);
    let group = predecessor.child.id();
    let report = predecessor.start();
    // The precondition, in the predecessor's own words: it led that group.
    assert!(report.ends_with(&format!("pred_group={group}")), "{report}");
    let successor = started(&report);
    let record = scratch.record();
    assert_eq!(record.process, successor);
    assert_ne!(record.process_group, Some(group), "the successor is in the predecessor's group: {record:?}");
    assert_ne!(record.parent_pid, Some(group));

    let killed = Command::new("kill").args(["-KILL", "--", &format!("-{group}")]).status().unwrap();
    assert!(killed.success());
    assert!(predecessor.ended_within(Duration::from_secs(5)), "the predecessor survived the kill of its group");
    assert!(stays_running(successor, Duration::from_secs(3)), "the successor died with the predecessor's group");
    scratch.release(successor);
}

/// The predecessor simply ends, as it does after a handover: the
/// successor runs on, nobody's child.
#[test]
fn the_successor_outlives_a_predecessor_that_ends() {
    let scratch = Scratch::new();
    let mut predecessor = Predecessor::spawn(&scratch);
    let successor = started(&predecessor.start());
    let _ = scratch.record();
    let ended = Command::new("kill").args(["-TERM", &predecessor.child.id().to_string()]).status().unwrap();
    assert!(ended.success());
    assert!(predecessor.ended_within(Duration::from_secs(5)));
    assert!(stays_running(successor, Duration::from_secs(3)), "the successor ended with its predecessor");
    assert_eq!(ps("ppid", successor.pid), Some(1));
    scratch.release(successor);
}
