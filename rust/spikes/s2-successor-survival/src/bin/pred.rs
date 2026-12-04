//! pred <direct|relay|breakaway> <exit|wait> <cell>: the predecessor. Records
//! its plan, spawns the successor chain, records the result, then either
//! exits on its own after 5 s (`exit`) or waits until it is killed (`wait`).

use s2::{append, describe_error, identity, now_ms, spawn_sibling};
use std::thread;
use std::time::Duration;

const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let plan = match a.get(1).map(String::as_str) {
        Some("direct") => Some(("successor.exe", 0)),
        Some("relay") => Some(("relay.exe", 0)),
        Some("breakaway") => Some(("successor.exe", CREATE_BREAKAWAY_FROM_JOB)),
        _ => None,
    };
    let mode_ok = matches!(a.get(2).map(String::as_str), Some("exit" | "wait"));
    let (Some((target, flags)), true, 4) = (plan, mode_ok, a.len()) else {
        eprintln!("usage: pred <direct|relay|breakaway> <exit|wait> <cell>");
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
    let result = match spawn_sibling(target, cell, flags) {
        Ok(child) => format!("status=spawned child_pid={child}"),
        Err(e) => format!("status=error {}", describe_error(&e)),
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
