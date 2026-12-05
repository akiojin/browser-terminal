//! `btw.exe`: the GUI-subsystem launcher (no console window; what the Run
//! key points at). Windows only.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    bt_launcher::run(true);
    #[cfg(not(windows))]
    {
        eprintln!("btw exists on Windows only; use bt");
        std::process::exit(2);
    }
}
