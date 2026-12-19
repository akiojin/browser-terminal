//! One-shot PTY helper for the FR-18 seat route, built only by routes_test.
use std::{
    env, fs, io,
    process::{self, Command, Stdio},
};
fn main() {
    let exe = env::current_exe().unwrap();
    let root = exe.parent().unwrap();
    let session = env::var("BROWSER_TERMINAL_SESSION").unwrap();
    println!("ready {session}");
    let mut line = String::new();
    io::stdin().read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "update");
    let pid = process::id();
    fs::write(root.join("requester"), format!("{session} {pid}")).unwrap();
    println!("requesting {session} {pid}");
    let cli = root
        .join("install")
        .join(format!("bt{}", env::consts::EXE_SUFFIX));
    let status = Command::new(cli)
        .args(["update", "apply", "--now", "--config"])
        .arg(root.join("config dir/config.toml"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    println!("cli-finished {}", status.success());
    // Keep the requesting session open for the external observer.
    std::thread::sleep(std::time::Duration::from_secs(180));
}
