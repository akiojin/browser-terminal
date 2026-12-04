//! product-stub.exe: appends one line to product.log in the install root
//! (two levels above slots\a\), prints `product ok`, exits 0.
//! Test arguments: `--sleep <seconds>` before exiting, `--exit <code>`.
//! Any other argument (e.g. `--tag <id>`) is only logged.

use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).and_then(|v| v.parse::<u64>().ok());
    let version = std::env::var("BT_LAUNCHER_VERSION").unwrap_or_else(|_| "(unset)".into());
    let exe = std::env::current_exe().expect("current_exe");
    let root = exe.ancestors().nth(3).expect("install root").to_path_buf();
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let line = format!("t={t} pid={} launcher_version={version} args={}\n", std::process::id(), args.join(" "));
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(root.join("product.log")) {
        let _ = f.write_all(line.as_bytes());
    }
    println!("product ok");
    if let Some(secs) = value("--sleep") {
        std::thread::sleep(Duration::from_secs(secs));
    }
    std::process::exit(value("--exit").unwrap_or(0) as i32);
}