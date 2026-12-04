// S1 spike: GUI-subsystem entry. Spawns the stub product hidden and exits.
#![windows_subsystem = "windows"]

use std::io::Write;
use std::os::windows::process::CommandExt;
use std::process::{exit, Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn main() {
    let exe = std::env::current_exe().expect("current_exe");
    let dir = exe.parent().expect("exe dir").to_path_buf();
    let spawned = Command::new(dir.join("bt-console.exe"))
        .arg("--stub")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    match spawned {
        Ok(_child) => exit(0), // do not wait: the stub outlives this process
        Err(e) => {
            // No console to report to; leave a note next to the exe.
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("bt-gui-error.log"))
            {
                let _ = writeln!(f, "spawn failed: {e}");
            }
            exit(1);
        }
    }
}
