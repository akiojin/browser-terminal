//! The POSIX PTY against real shells (Linux, macOS): `pty::unix` through
//! its public face, the way the coordinator uses it.
//!
//! These tests fork. They are a test binary of their own so that no other
//! test's open files (a lock file, say) are copied into a forked child for
//! the moment before it starts its program.
#![cfg(unix)]

use browser_terminal::pty::unix::UnixPtyBackend;
use browser_terminal::pty::{EventSink, PtyBackend, PtyEvent, SpawnSpec};
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

/// Collects a PTY's events on a channel.
fn collecting_sink() -> (EventSink, mpsc::Receiver<PtyEvent>) {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    (Box::new(move |ev| drop(tx.lock().unwrap().send(ev))), rx)
}

fn sh_spec(script: &str) -> SpawnSpec {
    SpawnSpec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: std::env::temp_dir(),
        unset: vec![], env: vec![("BT_PTY_TEST".into(), "from-env".into()), ("TERM".into(), "xterm-256color".into())],
        cols: 80,
        rows: 24,
    }
}

/// An interactive `sh` with a fixed prompt and no startup files.
fn interactive_spec() -> SpawnSpec {
    let mut spec = sh_spec("");
    spec.args = vec!["-i".into()];
    spec.env.push(("PS1".into(), "ready> ".into()));
    spec.env.push(("ENV".into(), "/dev/null".into()));
    spec
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The last part of some output, for a failure message.
fn tail(bytes: &[u8]) -> String {
    text(&bytes[bytes.len().saturating_sub(200)..])
}

/// Sends `SIGKILL` to a process when dropped — also when the test fails.
struct KillOnDrop(libc::pid_t);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        // SAFETY: a signal to a process this test started.
        unsafe { libc::kill(self.0, libc::SIGKILL) };
    }
}

/// Read events until `Exited`: (output, events after Exited). Panics at
/// the deadline.
fn read_to_exit(rx: &mpsc::Receiver<PtyEvent>, timeout: Duration) -> (Vec<u8>, usize) {
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    loop {
        // Looked at every time round: with output that never pauses the
        // channel always has something, and `recv_timeout` never times out.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            panic!("no Exited within {timeout:?}; {} bytes of output, ending {:?}", bytes.len(), tail(&bytes));
        }
        match rx.recv_timeout(left) {
            Ok(PtyEvent::Output(data)) => bytes.extend(data),
            Ok(PtyEvent::Kept(_) | PtyEvent::NotStarted(_) | PtyEvent::NotKept(_)) => unreachable!("its PTY is here"),
            Ok(PtyEvent::Exited) => {
                let after = rx.recv_timeout(Duration::from_millis(300)).is_ok() as usize;
                return (bytes, after);
            }
            Err(_) => panic!("no Exited within {timeout:?}; got {:?}", text(&bytes)),
        }
    }
}

/// Read output until it contains `needle`; the output so far.
fn read_until(rx: &mpsc::Receiver<PtyEvent>, seen: &mut Vec<u8>, needle: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !text(seen).contains(needle) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            panic!("no {needle:?} within {timeout:?}; {} bytes of output, ending {:?}", seen.len(), tail(seen));
        }
        match rx.recv_timeout(left) {
            Ok(PtyEvent::Output(data)) => seen.extend(data),
            other => panic!("waiting for {needle:?}: got {other:?} after {:?}", text(seen)),
        }
    }
}

const LONG: Duration = Duration::from_secs(20);

/// What a terminal that echoes the end-of-input character prints for
/// Ctrl+D (macOS does; Linux does not).
const EOF_ECHO: &str = "^D\u{8}\u{8}";

#[test]
fn output_arrives_and_the_stream_ends_with_one_exited() {
    let (sink, rx) = collecting_sink();
    let pty = UnixPtyBackend.spawn(&sh_spec("echo marker-$BT_PTY_TEST"), sink).unwrap();
    assert!(pty.pid() > 0);
    let (bytes, after_exit) = read_to_exit(&rx, LONG);
    // ONLCR: the terminal turns the newline into CR LF.
    assert_eq!(text(&bytes), "marker-from-env\r\n");
    assert_eq!(after_exit, 0, "events after Exited");
}

#[test]
fn a_shell_does_not_inherit_no_color() {
    // The server was started from a tool that sets NO_COLOR for its own
    // children: the shell must not see it. The variable has to be in the
    // spawning process's environment, and this process's environment is
    // shared with the tests running beside this one, so the test runs
    // itself again, alone, in a process that is started with it.
    const INNER: &str = "BT_TEST_STARTED_WITH_NO_COLOR";
    if std::env::var_os(INNER).is_none() {
        let again = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "a_shell_does_not_inherit_no_color", "--test-threads=1"])
            .env(INNER, "1")
            .env("NO_COLOR", "1")
            // (Neither what the launcher tells the product.)
            .env("BT_LAUNCHER_VERSION", "1")
            .output()
            .unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&again.stdout), String::from_utf8_lossy(&again.stderr));
        assert!(again.status.success() && said.contains("1 passed"), "{said}");
        return;
    }
    assert_eq!(std::env::var("NO_COLOR").as_deref(), Ok("1"), "the precondition of this test");
    let (sink, rx) = collecting_sink();
    let _pty = UnixPtyBackend.spawn(&sh_spec("echo \"marker-$BT_PTY_TEST-[${NO_COLOR-unset}${BT_LAUNCHER_VERSION-}]\""), sink).unwrap();
    let (bytes, _) = read_to_exit(&rx, LONG);
    assert_eq!(text(&bytes), "marker-from-env-[unset]\r\n");
}

#[test]
fn a_session_that_asks_for_no_color_gets_it() {
    let (sink, rx) = collecting_sink();
    // Quoted: `[asked]` bare is a pattern, and a file named `a` in the
    // working directory would be what `echo` prints.
    let mut spec = sh_spec("echo \"[${NO_COLOR-unset}]\"");
    spec.env.push(("NO_COLOR".into(), "asked".into()));
    let _pty = UnixPtyBackend.spawn(&spec, sink).unwrap();
    let (bytes, _) = read_to_exit(&rx, LONG);
    assert_eq!(text(&bytes), "[asked]\r\n");
}

#[test]
fn a_missing_program_is_an_error_not_a_session() {
    let (sink, rx) = collecting_sink();
    let mut spec = sh_spec("");
    spec.program = "/no/such/dir/shell".into();
    let err = UnixPtyBackend.spawn(&spec, sink).err().expect("spawn must fail");
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(err.to_string().contains("/no/such/dir/shell"), "the error names the program: {err}");
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "a failed spawn published an event");
}

#[test]
fn a_program_that_is_not_executable_is_an_error() {
    let dir = std::env::temp_dir().join(format!("bt-pty-noexec-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("not-a-program");
    std::fs::write(&file, "plain text").unwrap();
    let (sink, _rx) = collecting_sink();
    let mut spec = sh_spec("");
    spec.program = file.to_string_lossy().into_owned();
    let err = UnixPtyBackend.spawn(&spec, sink).err().expect("spawn must fail");
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_working_directory_that_is_gone_is_an_error() {
    // What the restore relies on: the failed start is reported, so the
    // session can be started again in the home directory.
    let (sink, _rx) = collecting_sink();
    let mut spec = sh_spec("echo never");
    spec.cwd = "/no/such/dir/for/bt".into();
    assert!(UnixPtyBackend.spawn(&spec, sink).is_err());
}

#[test]
fn a_shell_that_exits_at_once_still_ends_with_exited() {
    for script in ["exit 0", "exit 7", "kill -9 $$"] {
        let (sink, rx) = collecting_sink();
        let _pty = UnixPtyBackend.spawn(&sh_spec(script), sink).unwrap();
        let (bytes, after_exit) = read_to_exit(&rx, LONG);
        assert_eq!((text(&bytes).as_str(), after_exit), ("", 0), "{script}");
    }
}

#[test]
fn the_shell_starts_in_the_given_directory_as_a_session_leader_on_the_terminal() {
    let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap();
    let (sink, rx) = collecting_sink();
    // `ps -o` prints the session id / tty of the shell; `tty` fails
    // when stdin is not a terminal.
    let script = "pwd; tty >/dev/null && echo has-tty; echo sid=$(ps -o sess= -p $$ 2>/dev/null | tr -d ' ') pid=$$";
    let mut spec = sh_spec(script);
    spec.cwd = dir.clone();
    let pty = UnixPtyBackend.spawn(&spec, sink).unwrap();
    let pid = pty.pid();
    let out = text(&read_to_exit(&rx, LONG).0);
    let lines: Vec<&str> = out.split("\r\n").collect();
    assert_eq!(lines[0], dir.to_string_lossy(), "cwd, in {out:?}");
    assert_eq!(lines[1], "has-tty", "stdin is a terminal, in {out:?}");
    assert!(lines[2].ends_with(&format!("pid={pid}")), "the reported pid is the shell's, in {out:?}");
    // Linux reports the session id as a pid; macOS `ps` prints an
    // opaque value there, so only Linux is compared.
    if cfg!(target_os = "linux") {
        assert_eq!(lines[2], format!("sid={pid} pid={pid}"), "the shell leads its own session");
    }
}

#[test]
fn the_initial_size_and_a_resize_reach_the_terminal() {
    let (sink, rx) = collecting_sink();
    let mut spec = interactive_spec();
    (spec.cols, spec.rows) = (97, 31);
    let mut pty = UnixPtyBackend.spawn(&spec, sink).unwrap();
    let mut seen = Vec::new();
    read_until(&rx, &mut seen, "ready> ", LONG);
    pty.write(b"echo size=$(stty size)\n").unwrap();
    // The next prompt first: as it gets the terminal ready for a prompt,
    // the shell's line editor reads the window size and sets it again (to
    // make the kernel announce it) — a resize falling between the two is
    // undone by the shell, under any terminal.
    read_until(&rx, &mut seen, "size=31 97\r\nready> ", LONG);
    pty.resize(120, 40).unwrap();
    pty.write(b"echo again=$(stty size)\n").unwrap();
    read_until(&rx, &mut seen, "again=40 120", LONG);
}

#[test]
fn a_storm_of_resizes_leaves_the_last_size_and_a_working_shell() {
    let (sink, rx) = collecting_sink();
    let mut pty = UnixPtyBackend.spawn(&interactive_spec(), sink).unwrap();
    let mut seen = Vec::new();
    read_until(&rx, &mut seen, "ready> ", LONG);
    for i in 0..2000u16 {
        pty.resize(20 + i % 200, 5 + i % 60).unwrap();
    }
    pty.resize(111, 33).unwrap();
    pty.write(b"echo storm=$(stty size)\n").unwrap();
    read_until(&rx, &mut seen, "storm=33 111", LONG);
}

#[test]
fn japanese_goes_in_and_comes_back_byte_for_byte() {
    let (sink, rx) = collecting_sink();
    let mut pty = UnixPtyBackend.spawn(&sh_spec("cat"), sink).unwrap();
    let line = "日本語 テスト — ｶﾀｶﾅ 🍣";
    pty.write(format!("{line}\n").as_bytes()).unwrap();
    let mut seen = Vec::new();
    // Once echoed by the terminal, once printed by `cat`.
    read_until(&rx, &mut seen, &format!("{line}\r\n{line}\r\n"), LONG);
    pty.write(&[4]).unwrap(); // Ctrl+D: end of input
    let (rest, after_exit) = read_to_exit(&rx, LONG);
    // macOS echoes the end-of-input character (and erases it again).
    let rest = text(&rest).replace(EOF_ECHO, "");
    assert_eq!((rest.as_str(), after_exit), ("", 0));
}

#[test]
fn backspace_erases_a_whole_multibyte_character() {
    // IUTF8: the kernel's line editing removes the three bytes of the
    // character, so `cat` receives exactly "ab".
    let (sink, rx) = collecting_sink();
    let mut pty = UnixPtyBackend.spawn(&sh_spec("cat | od -An -c"), sink).unwrap();
    pty.write("a語".as_bytes()).unwrap();
    pty.write(&[0x7f]).unwrap();
    pty.write(b"b\n").unwrap();
    pty.write(&[4]).unwrap();
    let out = text(&read_to_exit(&rx, LONG).0);
    // After the echoed line: the dump (padded, on one or more lines).
    let dump: String =
        out.split_once("\r\n").map_or("", |(_, rest)| rest).replace(EOF_ECHO, "").split_whitespace().collect();
    assert_eq!(dump, "ab\\n", "what cat received, in {out:?}");
}

#[test]
fn a_large_output_arrives_complete_and_in_order() {
    // 200,000 numbered lines (about 1.4 MB), then the exit.
    let (sink, rx) = collecting_sink();
    let script = "i=0; while [ $i -lt 200000 ]; do echo $i; i=$((i+1)); done";
    let _pty = UnixPtyBackend.spawn(&sh_spec(script), sink).unwrap();
    let (bytes, after_exit) = read_to_exit(&rx, Duration::from_secs(120));
    let out = text(&bytes);
    let mut expected = 0u32;
    let mut at = 0usize;
    for line in out.split_terminator('\n') {
        // Every line ends in CR LF. macOS now and then writes the CR
        // twice (its terminal driver repeats it when the output queue
        // was full between the two bytes): nothing is lost, and a
        // terminal shows the same.
        let number = line.strip_suffix('\r').map(|l| if cfg!(target_os = "macos") { l.trim_end_matches('\r') } else { l });
        if number.and_then(|n| n.parse::<u32>().ok()) != Some(expected) {
            let around: String = out[at.saturating_sub(60)..].chars().take(200).collect();
            panic!("line {expected} is {line:?} (byte {at} of {}); around it: {around:?}", out.len());
        }
        at += line.len() + 1;
        expected += 1;
    }
    assert_eq!((expected, after_exit), (200_000, 0));
}

/// bt under `nohup`, or in the background of a script, ignores signals. Its
/// tabs' programs don't: Ctrl+C and the hangup have to end them. (The alarm
/// stands for all of them: nothing else in this process has a use for it.)
#[test]
fn a_shell_does_not_ignore_what_this_process_ignores() {
    // SAFETY: an ignored signal, in a process that never gets it.
    unsafe { libc::signal(libc::SIGALRM, libc::SIG_IGN) };
    let (sink, rx) = collecting_sink();
    let _pty = UnixPtyBackend.spawn(&sh_spec("kill -ALRM $$; echo it-goes-on"), sink).unwrap();
    let (bytes, _) = read_to_exit(&rx, Duration::from_secs(10));
    assert!(!text(&bytes).contains("it-goes-on"), "{}", tail(&bytes));
}

#[test]
fn output_written_right_before_the_exit_is_never_lost() {
    // The last thing the program does is write; it exits without
    // waiting for anybody to read. Repeated, because a lost tail would
    // be a race.
    let tail = "x".repeat(3000);
    for round in 0..200 {
        let (sink, rx) = collecting_sink();
        let script = format!("printf 'head-{round}-%s-tail' {tail}; exit 3");
        let _pty = UnixPtyBackend.spawn(&sh_spec(&script), sink).unwrap();
        let (bytes, after_exit) = read_to_exit(&rx, LONG);
        assert_eq!(text(&bytes), format!("head-{round}-{tail}-tail"), "round {round}");
        assert_eq!(after_exit, 0);
    }
}

#[test]
fn the_exit_is_reported_although_a_background_program_keeps_the_terminal() {
    // `sleep` inherits the terminal and outlives the shell: the stream
    // has no end of its own, and the exit must be reported anyway —
    // with the shell's last output.
    let (sink, rx) = collecting_sink();
    let started = Instant::now();
    let pty = UnixPtyBackend.spawn(&sh_spec("sleep 30 & echo shell-done"), sink).unwrap();
    let (bytes, after_exit) = read_to_exit(&rx, LONG);
    assert_eq!((text(&bytes).as_str(), after_exit), ("shell-done\r\n", 0));
    assert!(started.elapsed() < Duration::from_secs(10), "the exit waited for the background program");
    drop(pty);
}

#[test]
fn kill_ends_the_shell_and_the_stream() {
    let (sink, rx) = collecting_sink();
    let pty = UnixPtyBackend.spawn(&interactive_spec(), sink).unwrap();
    let mut seen = Vec::new();
    read_until(&rx, &mut seen, "ready> ", LONG);
    let started = Instant::now();
    (pty.kill_handle())();
    assert!(started.elapsed() < Duration::from_secs(1), "kill returned at once");
    let (_, after_exit) = read_to_exit(&rx, LONG);
    assert_eq!(after_exit, 0);
    // Killing again, after the shell has been reaped, touches nothing.
    (pty.kill_handle())();
}

#[test]
fn a_shell_that_ignores_the_hangup_is_killed_after_the_grace() {
    let (sink, rx) = collecting_sink();
    let pty = UnixPtyBackend.spawn(&sh_spec("trap '' HUP; echo armed; while :; do sleep 1; done"), sink).unwrap();
    let mut seen = Vec::new();
    read_until(&rx, &mut seen, "armed", LONG);
    let started = Instant::now();
    (pty.kill_handle())();
    let (_, after_exit) = read_to_exit(&rx, LONG);
    assert_eq!(after_exit, 0);
    assert!(started.elapsed() >= browser_terminal::pty::unix::KILL_GRACE, "ended by the hangup it ignores?");
}

#[test]
fn ending_waits_until_a_shell_that_ignores_the_hangup_is_gone() {
    // What the server does before its process exits: when this returns the
    // shell IS gone — nothing is left to a thread that would die with the
    // process.
    let (sink, rx) = collecting_sink();
    let pty = UnixPtyBackend.spawn(&sh_spec("trap '' HUP; echo armed; while :; do sleep 1; done"), sink).unwrap();
    let pid = pty.pid() as libc::pid_t;
    let mut seen = Vec::new();
    read_until(&rx, &mut seen, "armed", LONG);
    let started = Instant::now();
    (pty.end_handle())();
    assert!(started.elapsed() >= browser_terminal::pty::unix::KILL_GRACE, "ended by the hangup it ignores?");
    assert!(started.elapsed() < browser_terminal::pty::unix::KILL_GRACE + Duration::from_secs(5));
    // Reaped: the pid is no child of this process any more.
    let mut status = 0;
    // SAFETY: asks about a child of this process; reaps nothing that exists.
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) }, -1, "the shell was still there");
    let (_, after_exit) = read_to_exit(&rx, LONG);
    assert_eq!(after_exit, 0);
}

#[test]
fn ending_a_shell_that_obeys_the_hangup_does_not_wait_out_the_grace() {
    let (sink, rx) = collecting_sink();
    let pty = UnixPtyBackend.spawn(&sh_spec("echo up; sleep 300"), sink).unwrap();
    let mut seen = Vec::new();
    read_until(&rx, &mut seen, "up", LONG);
    let started = Instant::now();
    (pty.end_handle())();
    assert!(started.elapsed() < browser_terminal::pty::unix::KILL_GRACE, "waited {:?}", started.elapsed());
    read_to_exit(&rx, LONG);
}

#[test]
fn a_shell_that_closes_its_terminal_is_a_session_until_it_exits() {
    // The stream ends at once; the shell runs on for a second.
    let (sink, rx) = collecting_sink();
    let started = Instant::now();
    let _pty = UnixPtyBackend
        .spawn(&sh_spec("echo closing; exec 0</dev/null 1>/dev/null 2>&1; sleep 1"), sink)
        .unwrap();
    let (output, after_exit) = read_to_exit(&rx, LONG);
    assert!(text(&output).contains("closing"));
    assert_eq!(after_exit, 0);
    assert!(started.elapsed() >= Duration::from_secs(1), "Exited after {:?}, before the shell ended", started.elapsed());
}

/// The pid a script printed as `<name>=<pid>;`.
fn printed_pid(rx: &mpsc::Receiver<PtyEvent>, seen: &mut Vec<u8>, name: &str) -> libc::pid_t {
    let key = format!("{name}=");
    loop {
        let so_far = text(seen);
        if let Some(rest) = so_far.split(&key).nth(1) {
            if let Some((digits, _)) = rest.split_once(';') {
                return digits.parse().unwrap_or_else(|_| panic!("the pid in {so_far:?}"));
            }
        }
        let wanted = seen.len() + 1;
        let deadline = Instant::now() + LONG;
        while seen.len() < wanted {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(PtyEvent::Output(data)) => seen.extend(data),
                other => panic!("waiting for {key}: got {other:?} after {so_far:?}"),
            }
        }
    }
}

#[test]
fn the_exit_is_reported_although_a_background_program_never_stops_writing() {
    // The writer ignores the hangup and is not stopped by anything but
    // this test — after the exit has been reported (or the test failed).
    let (sink, rx) = collecting_sink();
    let _pty = UnixPtyBackend
        .spawn(&sh_spec("trap '' HUP; yes noise & echo \"writer=$!;\"; sleep 0.3; echo leaving"), sink)
        .unwrap();
    let mut seen = Vec::new();
    let _writer = KillOnDrop(printed_pid(&rx, &mut seen, "writer"));
    let started = Instant::now();
    let (output, _) = read_to_exit(&rx, Duration::from_secs(10));
    seen.extend(output);
    assert!(text(&seen).contains("leaving"));
    assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
}

#[test]
fn a_write_is_not_left_waiting_once_the_exit_has_been_reported() {
    // The shell is gone; a program it left behind holds the terminal and
    // reads nothing. Input far beyond what a terminal buffers must not
    // wait for room that never comes: the write returns (with an error,
    // or because the terminal went with the shell).
    let (sink, rx) = collecting_sink();
    let mut pty = UnixPtyBackend
        .spawn(&sh_spec("stty raw -echo; trap '' HUP; sleep 600 & echo \"holder=$!;\""), sink)
        .unwrap();
    let mut seen = Vec::new();
    let _holder = KillOnDrop(printed_pid(&rx, &mut seen, "holder"));
    read_to_exit(&rx, LONG);
    let (done, finished) = mpsc::channel();
    let writer = std::thread::spawn(move || {
        let result = pty.write(&vec![b'x'; 8 << 20]);
        let _ = done.send(result.is_ok());
        pty
    });
    // (Whether it is an error depends on the system: one drops the input
    // of a terminal whose session is gone, another refuses it.)
    finished.recv_timeout(LONG).expect("the write is still waiting");
    drop(writer.join().unwrap());
}

#[test]
fn kill_ends_a_shell_that_reads_nothing_while_writes_pile_up() {
    // A program that never reads its input, a worker fed far more than
    // a terminal buffers, and a kill that must not wait for any of it.
    let (sink, rx) = collecting_sink();
    let pty = UnixPtyBackend.spawn(&sh_spec("stty raw -echo; echo raw; sleep 300"), sink).unwrap();
    let mut seen = Vec::new();
    read_until(&rx, &mut seen, "raw", LONG);
    let worker = browser_terminal::pty::PtyWorker::start(pty);
    for _ in 0..64 {
        worker.send(browser_terminal::pty::PtyOp::Write(vec![b'x'; 1 << 20]));
    }
    std::thread::sleep(Duration::from_millis(500)); // the worker is in the middle of them
    let started = Instant::now();
    worker.kill();
    assert!(started.elapsed() < Duration::from_secs(1), "kill returned at once");
    let (_, after_exit) = read_to_exit(&rx, LONG);
    assert_eq!(after_exit, 0);
}

#[test]
fn dropping_the_pty_ends_the_shell() {
    let (sink, rx) = collecting_sink();
    let pty = UnixPtyBackend.spawn(&interactive_spec(), sink).unwrap();
    let mut seen = Vec::new();
    read_until(&rx, &mut seen, "ready> ", LONG);
    drop(pty);
    let (_, after_exit) = read_to_exit(&rx, LONG);
    assert_eq!(after_exit, 0);
}

#[test]
fn the_working_directory_is_read_back_from_the_os() {
    let (sink, rx) = collecting_sink();
    let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("bt-pty-cwd-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut pty = UnixPtyBackend.spawn(&interactive_spec(), sink).unwrap();
    let cwd = pty.cwd_reader().expect("this platform reads the cwd");
    let mut seen = Vec::new();
    read_until(&rx, &mut seen, "ready> ", LONG);
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        assert_eq!(cwd(), None);
        return;
    }
    assert_eq!(cwd(), Some(std::fs::canonicalize(std::env::temp_dir()).unwrap()));
    // The marker is typed in two pieces: the echo of the typed line
    // must not be taken for the command's output.
    pty.write(format!("cd '{}' && echo mo''ved\n", dir.display()).as_bytes()).unwrap();
    read_until(&rx, &mut seen, "moved\r\n", LONG);
    assert_eq!(cwd(), Some(dir.clone()));
    // After the exit there is no process to ask.
    pty.write(b"exit\n").unwrap();
    read_to_exit(&rx, LONG);
    assert_eq!(cwd(), None);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn no_session_inherits_another_sessions_terminal() {
    // The second shell lists its open descriptors: only 0, 1, 2 (and
    // what `ls` itself opens for the directory) — not the first
    // session's master, which would keep that session from ending, and
    // not a descriptor some other part of the process left inheritable
    // (planted here: a pipe without close-on-exec).
    let mut planted = [0; 2];
    // SAFETY: pipe writes two descriptors into the array.
    assert_eq!(unsafe { libc::pipe(planted.as_mut_ptr()) }, 0);
    let planted = planted.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    // Moved to numbers nothing else would have: a planted descriptor that
    // got through must not pass for one the listing itself opened.
    let planted = planted.map(|fd| {
        use std::os::fd::AsRawFd;
        // SAFETY: duplicates a descriptor this test owns (not close-on-exec).
        let high = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD, 200) };
        assert!(high >= 200, "F_DUPFD: {}", io::Error::last_os_error());
        // SAFETY: a new descriptor nobody else owns.
        unsafe { OwnedFd::from_raw_fd(high) }
    });
    let (sink_a, rx_a) = collecting_sink();
    let mut first = UnixPtyBackend.spawn(&interactive_spec(), sink_a).unwrap();
    let mut seen = Vec::new();
    read_until(&rx_a, &mut seen, "ready> ", LONG);
    let fd_dir = if cfg!(target_os = "linux") { "/proc/self/fd" } else { "/dev/fd" };
    let (sink_b, rx_b) = collecting_sink();
    let _second = UnixPtyBackend.spawn(&sh_spec(&format!("ls {fd_dir} | tr '\\n' ' '")), sink_b).unwrap();
    let listed = text(&read_to_exit(&rx_b, LONG).0);
    let fds: Vec<i32> = listed.split_whitespace().filter_map(|f| f.parse().ok()).collect();
    // The listing worked: the three standard descriptors are in it.
    assert!([0, 1, 2].iter().all(|fd| fds.contains(fd)), "the descriptors could not be listed: {listed:?}");
    {
        use std::os::fd::AsRawFd;
        for fd in &planted {
            assert!(!fds.contains(&fd.as_raw_fd()), "the planted descriptor {} was inherited: {listed:?}", fd.as_raw_fd());
        }
    }
    assert!(fds.iter().all(|&fd| fd <= 4), "inherited descriptors: {listed:?}");
    drop(planted);
    // And the first session does end when its shell exits.
    first.write(b"exit\n").unwrap();
    assert_eq!(read_to_exit(&rx_a, LONG).1, 0);
}

/// A script in a kept terminal. It prints `<pid>` for each process that it
/// starts beside the shell, and "all up" after the last.
fn kept(script: &str, pids: usize) -> (Box<dyn browser_terminal::pty::Pty>, browser_terminal::pty::EndAll, mpsc::Receiver<PtyEvent>, Vec<libc::pid_t>) {
    let (sink, rx) = collecting_sink();
    let (pty, end) = browser_terminal::pty::unix::retained(&sh_spec(script), sink).unwrap();
    let mut seen = Vec::new();
    read_until(&rx, &mut seen, "all up", LONG);
    let found: Vec<libc::pid_t> = text(&seen).split('<').skip(1).map(|s| s.split('>').next().unwrap().parse().unwrap()).collect();
    assert_eq!(found.len(), pids, "{}", text(&seen));
    (pty, end, rx, found)
}

/// Not that of a process that has ended and is not reaped: nothing in these
/// tests is started by the test itself but the shells.
fn runs(pid: libc::pid_t) -> bool {
    browser_terminal::update::process::created_at(pid as u32).is_some()
}

/// Ignores the hangup, in a session of its own: how the tools that run
/// other tools start them.
const APART: &str = "perl -MPOSIX -e '$SIG{HUP}=\"IGNORE\"; POSIX::setsid(); $|=1; print \"<$$>\"; sleep 600' &";

#[test]
fn ending_a_kept_terminal_ends_all_that_its_program_has_started() {
    // Beside the shell: one that ignores the hangup, one in a session of its
    // own, and one more with something in it whose parent has ended.
    let script = format!(
        "trap '' HUP; (trap '' HUP; exec sleep 600) & echo \"<$!>\"; {APART} \
         perl -MPOSIX -e 'POSIX::setsid(); $SIG{{HUP}}=\"IGNORE\"; $|=1; print \"<$$>\"; \
         if (!fork) {{ exit if fork; print \"<$$>\" }} sleep 600' & \
         sleep 1; echo all up; while :; do sleep 1; done"
    );
    // (No part of the terminal: another program of this user.)
    let mut other = std::process::Command::new("sleep").arg("600").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let _other = KillOnDrop(other.id() as libc::pid_t);
    let (pty, end, rx, pids) = kept(&script, 4);
    let _left: Vec<_> = pids.iter().map(|pid| KillOnDrop(*pid)).collect();
    assert!(pids.iter().all(|pid| runs(*pid)));
    let shell = pty.pid() as libc::pid_t;
    let started = Instant::now();
    assert_eq!(end().unwrap(), Vec::<u32>::new());
    assert!(started.elapsed() < browser_terminal::pty::unix::KILL_GRACE + Duration::from_secs(2));
    assert_eq!(pids.iter().filter(|pid| runs(**pid)).count(), 0, "{pids:?}");
    assert!(!runs(shell));
    read_to_exit(&rx, LONG);
    // Nothing is left to do for the second time.
    let again = Instant::now();
    end().unwrap();
    assert!(again.elapsed() < Duration::from_secs(1));
    assert!(other.try_wait().unwrap().is_none(), "another program was ended too");
    let _ = other.kill();
    let _ = other.wait();
}

/// BT-003 FR-90: the server that all the Codex of a user share is started by one
/// of them, which is still there. It is none of the tab, nor is what it runs.
/// The same with a program of its own is.
#[test]
fn the_server_that_other_tabs_use_stays() {
    let dir = std::env::temp_dir().join(format!("bt-shared-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // (bash takes the first word for its script, whatever it is called itself.)
    std::fs::write(dir.join("app-server"), "trap '' HUP\nsleep 600 &\necho \"<$$><$!>\"\n: > up$$\nwait\n").unwrap();
    let start = |listen: &str, up: usize| {
        format!("perl -MPOSIX -e 'if (!fork) {{ POSIX::setsid(); exec {{\"/bin/bash\"}} \"/x/codex\", \"app-server\", \"--listen\", \"{listen}\" }} sleep 600' & while [ $(ls | grep -c up) -lt {up} ]; do sleep 0.1; done; ")
    };
    let script = format!("cd '{}'; {}{}echo all up; while :; do sleep 1; done", dir.display(), start("unix://", 1), start("stdio://", 2));
    let (pty, end, _rx, pids) = kept(&script, 4);
    let _left: Vec<_> = pids.iter().map(|pid| KillOnDrop(*pid)).collect();
    assert_eq!(end().unwrap(), Vec::<u32>::new());
    assert!(!runs(pty.pid() as libc::pid_t));
    assert_eq!(pids.iter().map(|pid| runs(*pid)).collect::<Vec<_>>(), [true, true, false, false], "{pids:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The audit of #405, R1: it was not ended the first time (the system may
/// need long for one that waits for a disk). Each request goes at it again.
#[test]
fn what_was_not_ended_is_ended_when_it_is_asked_for_again() {
    use std::sync::atomic::{AtomicI32, Ordering};
    static STAYS: AtomicI32 = AtomicI32::new(0);
    let (sink, rx) = collecting_sink();
    let script = format!("{APART} sleep 1; echo all up; sleep 600");
    let may_be_ended = |pid| pid != STAYS.load(Ordering::SeqCst);
    let (_pty, end) = browser_terminal::pty::unix::retained_where(&sh_spec(&script), sink, may_be_ended).unwrap();
    let mut seen = Vec::new();
    read_until(&rx, &mut seen, "all up", LONG);
    let text = text(&seen);
    let pid: libc::pid_t = text.split('<').nth(1).unwrap().split('>').next().unwrap().parse().unwrap();
    let _left = KillOnDrop(pid);
    STAYS.store(pid, Ordering::SeqCst);
    for _ in 0..2 {
        let why = end().unwrap_err().to_string();
        assert!(why.ends_with(&format!("PID {pid}")), "{why}");
        assert!(runs(pid));
    }
    STAYS.store(0, Ordering::SeqCst);
    let started = Instant::now();
    assert_eq!(end().unwrap(), Vec::<u32>::new());
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(!runs(pid));
}

#[test]
fn what_obeys_the_hangup_may_finish_first() {
    // The session of its own hears nothing of the terminal: it is told.
    let dir = std::env::temp_dir().join(format!("bt-hup-{}", std::process::id()));
    let _ = std::fs::remove_file(&dir);
    // (Also where the shell itself ignores the hangup: recommendation 3.)
    let script = format!(
        "trap '' HUP; perl -MPOSIX -e 'POSIX::setsid(); $SIG{{HUP}}=sub {{ open F, \">\", \"{}\"; print F \"done\"; close F; exit }}; $|=1; print \"<$$>\"; sleep 600' & \
         sleep 1; echo all up; while :; do sleep 1; done",
        dir.display()
    );
    let (_pty, end, _rx, pids) = kept(&script, 1);
    let _left = KillOnDrop(pids[0]);
    let started = Instant::now();
    end().unwrap();
    assert!(started.elapsed() < browser_terminal::pty::unix::KILL_GRACE + Duration::from_secs(1), "waited {:?}", started.elapsed());
    assert_eq!(std::fs::read_to_string(&dir).unwrap(), "done");
    std::fs::remove_file(&dir).unwrap();
}

#[test]
fn what_was_left_running_on_purpose_outlives_a_shell_that_ends_by_itself() {
    let (_pty, end, rx, pids) = kept("(trap '' HUP; exec sleep 600 >/dev/null 2>&1 </dev/null) & echo \"<$!>\"; sleep 1; echo all up; exit 0", 1);
    let _left = KillOnDrop(pids[0]);
    read_to_exit(&rx, LONG);
    end().unwrap();
    assert!(runs(pids[0]));
}
