//! One-shot PTY helper for the FR-18 seat route, built only by routes_test.
use std::{
    env, fs, io,
    process::{self, Command, Stdio},
};
fn main() {
    let exe = env::current_exe().unwrap();
    let root = exe.parent().unwrap();
    let session = env::var("BROWSER_TERMINAL_SESSION").unwrap();
    let pid = process::id();
    fs::write(root.join("requester"), format!("{session} {pid}")).unwrap();
    println!("ready {session}");
    let mut line = String::new();
    io::stdin().read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "update");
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
    // Only accept one fresh challenge. Never interpret it as a command.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(180));
        process::exit(1);
    });
    line.clear();
    io::stdin().read_line(&mut line).unwrap();
    let probe = line.trim();
    assert!(probe.len() == 12 && probe.bytes().all(|b| b.is_ascii_hexdigit()));
    println!("alive {session} {pid} {probe}");
    // Stay until the outer product explicitly shuts its PTY down.
    std::thread::sleep(std::time::Duration::from_secs(180));
}
