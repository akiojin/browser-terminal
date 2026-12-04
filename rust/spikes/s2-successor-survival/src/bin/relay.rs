//! relay <cell>: spawn successor.exe from this directory, record, exit.

use s2::{append, describe_error, identity, now_ms, spawn_sibling};

fn main() {
    let cell = std::env::args().nth(1).unwrap_or_else(|| "-".into());
    let result = match spawn_sibling("successor.exe", &cell, 0) {
        Ok(child) => format!("status=spawned child_pid={child}"),
        Err(e) => format!("status=error {}", describe_error(&e)),
    };
    append("relay.log", &format!("t={} cell={cell} {} {result}", now_ms(), identity()));
}
