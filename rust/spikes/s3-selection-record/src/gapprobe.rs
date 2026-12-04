//! gapprobe: S3 follow-up. Finds where the "file not found" window of the
//! POSIX-semantics rename comes from. All timestamps are raw
//! QueryPerformanceCounter ticks, so they compare across processes.
//!
//!   gapprobe writer <dir> <seconds> <pace_ms> <posix|movefileex>
//!       Flip `selection` (temp + flush + rename) until the time is up; log
//!       every rename call as "i t_before t_after os_error" to writer.log.
//!   gapprobe observe <dir> <open|attr|dir> <stopfile> <outfile>
//!       Tight loop over one way of looking at `selection`:
//!         open = open + read + validate content (what `selrec read` does)
//!         attr = GetFileAttributesW (no handle kept)
//!         dir  = FindFirstFileW on the name (directory lookup; never opens the file)
//!       Every run of consecutive failures is logged as one episode.
//!   gapprobe correlate <dir> <episode files...>
//!       Match every episode against the writer's rename calls.

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[link(name = "kernel32")]
extern "system" {
    fn QueryPerformanceCounter(t: *mut i64) -> i32;
    fn QueryPerformanceFrequency(f: *mut i64) -> i32;
    fn SetFileInformationByHandle(h: *mut c_void, class: i32, info: *mut c_void, len: u32) -> i32;
    fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    fn GetFileAttributesW(path: *const u16) -> u32;
    fn FindFirstFileW(path: *const u16, data: *mut c_void) -> isize;
    fn FindClose(h: isize) -> i32;
}

fn qpc() -> i64 {
    let mut t = 0;
    unsafe { QueryPerformanceCounter(&mut t) };
    t
}

fn freq() -> i64 {
    let mut f = 0;
    unsafe { QueryPerformanceFrequency(&mut f) };
    f
}

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn last_error() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
}

/// Same call as selrec's SELREC_RENAME=posix path. Returns 0 or the OS error.
fn rename_posix(tmp: &Path, target: &Path) -> i32 {
    let f = match OpenOptions::new().access_mode(0x0001_0000).share_mode(7).open(tmp) {
        Ok(f) => f,
        Err(e) => return e.raw_os_error().unwrap_or(-1),
    };
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    let mut buf = vec![0u64; (20 + name.len() * 2 + 2) / 8 + 1];
    let p = buf.as_mut_ptr() as *mut u8;
    unsafe {
        *(p as *mut u32) = 0x1 | 0x2;
        *(p.add(16) as *mut u32) = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr() as *const u8, p.add(20), name.len() * 2);
        if SetFileInformationByHandle(f.as_raw_handle() as *mut _, 22, p as *mut _, (buf.len() * 8) as u32) != 0 {
            0
        } else {
            last_error()
        }
    }
}

fn writer(dir: &Path, seconds: u64, pace_ms: u64, posix: bool) {
    let target = std::path::absolute(dir.join("selection")).expect("absolute path");
    let tmp = target.with_file_name(format!("selection.tmp.{}", std::process::id()));
    let (wtmp, wtarget) = (wide(&tmp), wide(&target));
    let mut log: Vec<(i64, i64, i32)> = Vec::new();
    let end = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < end {
        let content: &[u8] = if log.len() % 2 == 0 { b"c\na\n" } else { b"a\nb\n" };
        let mut f = File::create(&tmp).expect("create temp");
        f.write_all(content).expect("write temp");
        f.sync_all().expect("flush temp");
        drop(f);
        let t0 = qpc();
        let err = if posix {
            rename_posix(&tmp, &target)
        } else if unsafe { MoveFileExW(wtmp.as_ptr(), wtarget.as_ptr(), 0x1 | 0x8) } != 0 {
            0
        } else {
            last_error()
        };
        log.push((t0, qpc(), err));
        if pace_ms > 0 {
            std::thread::sleep(Duration::from_millis(pace_ms));
        }
    }
    let mut out = String::new();
    for (i, (t0, t1, err)) in log.iter().enumerate() {
        out.push_str(&format!("{i} {t0} {t1} {err}\n"));
    }
    fs::write(dir.join("writer.log"), out).expect("write writer.log");
    let mut dur: Vec<i64> = log.iter().map(|r| (r.1 - r.0) * 1_000_000 / freq()).collect();
    dur.sort();
    let pct = |p: usize| dur.get(dur.len() * p / 1000).copied().unwrap_or(0);
    println!(
        "renames={} failed={} rename_us p50={} p99={} p99.9={} max={} qpc_freq={}",
        log.len(),
        log.iter().filter(|r| r.2 != 0).count(),
        pct(500),
        pct(990),
        pct(999),
        dur.last().copied().unwrap_or(0),
        freq()
    );
}

/// One look at the record. Ok, or (stage, os_error).
fn look(kind: &str, path: &Path, wpath: &[u16], find_data: &mut [u32; 160]) -> Result<(), (&'static str, i32)> {
    match kind {
        "open" => {
            let mut f = File::open(path).map_err(|e| ("open", e.raw_os_error().unwrap_or(-1)))?;
            let mut bytes = Vec::with_capacity(16);
            f.read_to_end(&mut bytes).map_err(|e| ("read", e.raw_os_error().unwrap_or(-1)))?;
            if bytes == b"a\nb\n" || bytes == b"c\na\n" { Ok(()) } else { Err(("content", bytes.len() as i32)) }
        }
        "attr" => {
            if unsafe { GetFileAttributesW(wpath.as_ptr()) } != u32::MAX { Ok(()) } else { Err(("attr", last_error())) }
        }
        _ => {
            let h = unsafe { FindFirstFileW(wpath.as_ptr(), find_data.as_mut_ptr() as *mut c_void) };
            if h == -1 {
                return Err(("dir", last_error()));
            }
            unsafe { FindClose(h) };
            Ok(())
        }
    }
}

fn observe(dir: &Path, kind: &str, stop: &Path, outfile: &Path) {
    let path = dir.join("selection");
    let wpath = wide(&path);
    let mut find_data = [0u32; 160];
    let mut out = String::new();
    let (mut calls, mut episodes) = (0u64, 0u64);
    let mut last_ok_end = qpc();
    // Open episode: (stage, first code, last code, failures, first_fail_start, last_fail_end)
    let mut ep: Option<(&str, i32, i32, u64, i64, i64)> = None;
    while calls % 64 != 0 || !stop.exists() {
        let ts = qpc();
        let res = look(kind, &path, &wpath, &mut find_data);
        let te = qpc();
        calls += 1;
        match (res, &mut ep) {
            (Ok(()), None) => last_ok_end = te,
            (Ok(()), Some(e)) => {
                out.push_str(&format!("E {kind} {} {} {} {} {last_ok_end} {} {} {te}\n", e.0, e.1, e.2, e.3, e.4, e.5));
                episodes += 1;
                ep = None;
                last_ok_end = te;
            }
            (Err((stage, code)), None) => ep = Some((stage, code, code, 1, ts, te)),
            (Err((_, code)), Some(e)) => {
                e.2 = code;
                e.3 += 1;
                e.5 = te;
            }
        }
    }
    out.push_str(&format!("S {kind} calls={calls} episodes={episodes} open_at_stop={}\n", ep.is_some()));
    fs::write(outfile, &out).expect("write observer output");
    println!("{kind} calls={calls} episodes={episodes}");
}

fn correlate(dir: &Path, files: &[String]) {
    let us = |ticks: i64| ticks * 1_000_000 / freq();
    let text = fs::read_to_string(dir.join("writer.log")).expect("read writer.log");
    let renames: Vec<(i64, i64)> = text
        .lines()
        .filter_map(|l| {
            let v: Vec<i64> = l.split(' ').filter_map(|x| x.parse().ok()).collect();
            (v.len() == 4).then(|| (v[1], v[2]))
        })
        .collect();
    for file in files {
        for line in fs::read_to_string(file).expect("read episodes").lines().filter(|l| l.starts_with("E ")) {
            let p: Vec<&str> = line.split(' ').collect();
            let n = |i: usize| p[i].parse::<i64>().unwrap_or(0);
            let (last_ok, first_fail, last_fail, first_ok) = (n(6), n(7), n(8), n(9));
            // Renames in progress at any time during the failing calls / during the whole uncertain span.
            let inner: Vec<&(i64, i64)> = renames.iter().filter(|r| r.0 <= last_fail && r.1 >= first_fail).collect();
            let outer = renames.iter().filter(|r| r.0 <= first_ok && r.1 >= last_ok).count();
            let single = inner.iter().find(|r| r.0 <= first_fail && r.1 >= last_fail);
            let relation = match (single, inner.first()) {
                (Some(r), _) => format!(
                    "inside-one-rename rename_us={} fail_began_us_after_rename_start={} rename_ended_us_after_last_fail={}",
                    us(r.1 - r.0),
                    us(first_fail - r.0),
                    us(r.1 - last_fail)
                ),
                (None, Some(r)) => format!("overlaps-rename-partly first_overlap_rename_us={}", us(r.1 - r.0)),
                (None, None) => "no-rename-in-progress".to_string(),
            };
            println!(
                "kind={} stage={} code_first={} code_last={} failures={} fail_span_us={} uncertain_span_us={} renames_during_fail={} renames_during_uncertain={} {relation}",
                p[1], p[2], p[3], p[4], p[5],
                us(last_fail - first_fail),
                us(first_ok - last_ok),
                inner.len(),
                outer
            );
        }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let arg = |i: usize| a.get(i).map(String::as_str).expect("missing argument; see the file header");
    let dir = PathBuf::from(arg(2));
    match arg(1) {
        "writer" => writer(&dir, arg(3).parse().expect("seconds"), arg(4).parse().expect("pace_ms"), arg(5) == "posix"),
        "observe" => observe(&dir, arg(3), Path::new(arg(4)), Path::new(arg(5))),
        "correlate" => correlate(&dir, &a[3..]),
        _ => panic!("unknown subcommand; see the file header"),
    }
}
