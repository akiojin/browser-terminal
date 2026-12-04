//! jp-print <std|raw> <id>: prints `[[JP<id>:日本語 テスト]] ocp=<N> icp=<N>` (the
//! console output / input code pages it sees) and exits.
//!   std = println! (Rust std: WriteConsoleW when stdout is a console)
//!   raw = the UTF-8 bytes written with WriteFile to the stdout handle, as a
//!         C program writing UTF-8 through the byte-oriented API would.
//! The `[[JP<id>:` / `]]` markers let the comparison find the exact bytes.

use std::ffi::c_void;

#[link(name = "kernel32")]
extern "system" {
    fn GetStdHandle(which: u32) -> *mut c_void;
    fn GetConsoleOutputCP() -> u32;
    fn GetConsoleCP() -> u32;
    fn WriteFile(h: *mut c_void, buf: *const u8, len: u32, written: *mut u32, overlapped: *mut c_void) -> i32;
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("std");
    let id = args.get(2).map(String::as_str).unwrap_or("");
    let (ocp, icp) = unsafe { (GetConsoleOutputCP(), GetConsoleCP()) };
    let line = format!("[[JP{id}:日本語 テスト]] ocp={ocp} icp={icp}\r\n");
    if mode == "raw" {
        let mut written = 0u32;
        unsafe {
            WriteFile(GetStdHandle(0xFFFF_FFF5), line.as_ptr(), line.len() as u32, &mut written, std::ptr::null_mut());
        }
    } else {
        print!("{line}");
    }
}