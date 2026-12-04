//! pred <direct|relay|breakaway|wmi> <exit|wait> <cell>: the predecessor. Records
//! its plan, spawns the successor chain, records the result, then either
//! exits on its own after 5 s (`exit`) or waits until it is killed (`wait`).

use s2::{append, describe_error, identity, now_ms, spawn_sibling};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let plan = match a.get(1).map(String::as_str) {
        Some("direct") => Some(("successor.exe", 0)),
        Some("relay") => Some(("relay.exe", 0)),
        Some("breakaway") => Some(("successor.exe", CREATE_BREAKAWAY_FROM_JOB)),
        Some("wmi") => Some(("successor.exe(wmi)", 0)),
        _ => None,
    };
    let mode_ok = matches!(a.get(2).map(String::as_str), Some("exit" | "wait"));
    let (Some((target, flags)), true, 4) = (plan, mode_ok, a.len()) else {
        eprintln!("usage: pred <direct|relay|breakaway|wmi> <exit|wait> <cell>");
        std::process::exit(2);
    };
    let (method, mode, cell) = (&a[1], &a[2], &a[3]);
    append(
        "pred.log",
        &format!(
            "t={} cell={cell} phase=plan method={method} mode={mode} target={target} creation_flags={flags:#x} {}",
            now_ms(),
            identity()
        ),
    );
    let result = if method == "wmi" {
        wmi_spawn(cell)
    } else {
        match spawn_sibling(target, cell, flags) {
            Ok(child) => format!("status=spawned child_pid={child}"),
            Err(e) => format!("status=error {}", describe_error(&e)),
        }
    };
    append("pred.log", &format!("t={} cell={cell} phase=result {result}", now_ms()));
    if mode == "exit" {
        thread::sleep(Duration::from_secs(5));
        append("pred.log", &format!("t={} cell={cell} phase=exit", now_ms()));
        return;
    }
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

/// Ask WMI (Win32_Process Create) to start successor.exe, through a short-lived
/// Windows PowerShell helper that is itself a normal child of pred. The WMI
/// provider host, not pred, becomes the successor's parent.
fn wmi_spawn(cell: &str) -> String {
    let Ok(exe) = std::env::current_exe() else { return "status=error no_current_exe".into() };
    let succ = exe.with_file_name("successor.exe");
    let dir = succ.parent().map(|p| p.display().to_string()).unwrap_or_default();
    let script = format!(
        "$q=[char]34; $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments \
         @{{ CommandLine = $q + '{}' + $q + ' {cell}'; CurrentDirectory = '{dir}' }}; \
         'wmi_return=' + $r.ReturnValue + ' child_pid=' + $r.ProcessId",
        succ.display()
    );
    let helper = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .output();
    match helper {
        Ok(o) => {
            let out = String::from_utf8_lossy(&o.stdout);
            format!("status=wmi helper_exit={} {}", o.status.code().unwrap_or(-1), out.trim())
        }
        Err(e) => format!("status=error {}", describe_error(&e)),
    }
}
