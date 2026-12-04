//! S0 spike: both-sides launch records (DESIGN.md §4.2 rule B, §10.1 S0).
//!
//! Modes:
//!   s0 spawn <logdir>          spawner: intent -> spawn self as child -> result
//!   s0 spawn-missing <logdir>  spawner: intent -> spawn a missing target -> result(error)
//!   s0 child <logdir> <exec>   child: write self record, exit 0
//!
//! Records are append-only `key=value` lines in <logdir>/launch-record.log.
//! Std-only: the frozen launcher lives under the same constraint.

use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::process::{Child, Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Process start time from /proc/<pid>/stat field 22 (clock ticks since boot).
/// Combined with the PID it identifies one process instance; PIDs get reused,
/// (PID, start time) pairs effectively do not. Linux-only in this spike; the
/// README lists the Windows/macOS equivalents the real-machine runs must use.
fn start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Field 3.. follow the parenthesised comm, which may contain spaces.
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // fields[0] is field 3 (state); starttime is field 22 -> index 19.
    fields.get(19)?.parse().ok()
}

fn append_line(logdir: &str, line: &str) {
    let path = format!("{logdir}/launch-record.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

fn exec_id() -> String {
    format!("{}-{}", std::process::id(), now_ms())
}

fn spawn_child(logdir: &str, target: &str, exec: &str) -> std::io::Result<Child> {
    Command::new(target)
        .args(["child", logdir, exec])
        .spawn()
}

fn run_spawner(logdir: &str, missing: bool) -> ExitCode {
    std::fs::create_dir_all(logdir).ok();
    let exec = exec_id();
    let target = if missing {
        "/nonexistent/bt-spike-target".to_string()
    } else {
        env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    append_line(
        logdir,
        &format!(
            "side=spawner phase=intent exec={exec} t={} target={target}",
            now_ms()
        ),
    );
    match spawn_child(logdir, &target, &exec) {
        Ok(mut child) => {
            let pid = child.id();
            let st = start_time(pid).map(|v| v.to_string()).unwrap_or_else(|| "?".into());
            append_line(
                logdir,
                &format!(
                    "side=spawner phase=result exec={exec} t={} pid={pid} starttime={st} status=spawned",
                    now_ms()
                ),
            );
            let _ = child.wait();
            println!("spawned pid={pid} starttime={st} exec={exec}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            append_line(
                logdir,
                &format!(
                    "side=spawner phase=result exec={exec} t={} status=error error={}",
                    now_ms(),
                    e.raw_os_error().map(|c| c.to_string()).unwrap_or_else(|| e.kind().to_string())
                ),
            );
            println!("spawn failed (recorded): {e}");
            ExitCode::SUCCESS // the spike's subject is the record, not the launch
        }
    }
}

fn run_child(logdir: &str, exec: &str) -> ExitCode {
    let pid = std::process::id();
    let ppid = {
        // /proc/self/stat field 4, same parsing as start_time.
        std::fs::read_to_string("/proc/self/stat")
            .ok()
            .and_then(|s| {
                let after = s.rsplit_once(')')?.1;
                after.split_whitespace().nth(1)?.parse::<u32>().ok()
            })
            .unwrap_or(0)
    };
    let st = start_time(pid).map(|v| v.to_string()).unwrap_or_else(|| "?".into());
    let exe = env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    append_line(
        logdir,
        &format!(
            "side=child phase=self exec={exec} t={} pid={pid} ppid={ppid} starttime={st} exe={exe}",
            now_ms()
        ),
    );
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("spawn") if args.len() == 3 => run_spawner(&args[2], false),
        Some("spawn-missing") if args.len() == 3 => run_spawner(&args[2], true),
        Some("child") if args.len() == 4 => run_child(&args[2], &args[3]),
        _ => {
            eprintln!("usage: s0 spawn <logdir> | s0 spawn-missing <logdir> | s0 child <logdir> <exec>");
            ExitCode::FAILURE
        }
    }
}
