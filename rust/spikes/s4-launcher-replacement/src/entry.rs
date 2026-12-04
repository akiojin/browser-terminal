// Shared source of both entry stubs (included by bin/bt.rs and bin/btw.rs,
// which define GUI). An entry does only this: append one line to entry.log
// (own file name, own launcher version, pid), then start
// slots\a\product-stub.exe with its arguments passed through and
// BT_LAUNCHER_VERSION set to its own version. The console entry waits and
// relays the exit code; the GUI entry spawns and leaves.

use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// Compiled in at build time: `LAUNCHER_VERSION=L2 cargo build` (default L1).
const VERSION: &str = match option_env!("LAUNCHER_VERSION") {
    Some(v) => v,
    None => "L1",
};
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn log(dir: &Path, line: String) {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("entry.log")) {
        let _ = f.write_all(format!("t={t} {line}\n").as_bytes());
    }
}

fn main() {
    let exe = std::env::current_exe().expect("current_exe");
    let dir = exe.parent().expect("exe directory").to_path_buf();
    let name = exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let me = format!("entry={name} version={VERSION} pid={}", std::process::id());
    log(&dir, format!("{me} phase=start"));
    let mut cmd = Command::new(dir.join("slots").join("a").join("product-stub.exe"));
    cmd.args(std::env::args_os().skip(1)).env("BT_LAUNCHER_VERSION", VERSION);
    if GUI {
        cmd.creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    }
    let code = match cmd.spawn() {
        Err(e) => {
            log(&dir, format!("{me} phase=spawn-error os_error={}", e.raw_os_error().unwrap_or(-1)));
            1
        }
        Ok(child) if GUI => {
            log(&dir, format!("{me} phase=spawned product_pid={}", child.id()));
            0
        }
        Ok(mut child) => {
            let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
            log(&dir, format!("{me} phase=product-exited code={code}"));
            code
        }
    };
    std::process::exit(code);
}