//! selrec: S3 spike for the selection record (BT-001 FR-5/FR-6). Std-only,
//! Windows-only. The record is the file `selection` in <dir>: line 1 is the
//! confirmed slot, line 2 the previous slot (`-`, empty or absent = none).
//!
//!   selrec write <dir> <confirmed> <previous|->
//!   selrec read <dir>
//!   selrec decide <dir>            (slot directories are <dir>/slots/<slot>)
//!   selrec flip <dir> <count>      (check 1 writer: a/b <-> c/a via `write`)
//!   selrec readloop <dir> <stop>   (check 1 reader: `read` until <stop> exists)

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[link(name = "kernel32")]
extern "system" {
    fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    fn SetFileInformationByHandle(h: *mut std::ffi::c_void, class: i32, info: *mut std::ffi::c_void, len: u32) -> i32;
}
const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

/// Retry policy. A retry happens only on ERROR_ACCESS_DENIED (5),
/// ERROR_SHARING_VIOLATION (32) or ERROR_LOCK_VIOLATION (33). The sleep before
/// retry n is BACKOFF_MS[n]. `write` uses all 10 (1800 ms in total), `read`
/// the first 8 (1300 ms in total). After the cap the error is surfaced.
const BACKOFF_MS: [u64; 10] = [20, 40, 80, 160, 250, 250, 250, 250, 250, 250];
const READ_RETRIES: usize = 8;
/// With SELREC_REREAD=1, `read` re-reads a "file not found" after these waits
/// (17 ms in total) before concluding there is no record.
const NOTFOUND_REREAD_MS: [u64; 3] = [2, 5, 10];
static NOTFOUND_REREADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn transient(code: Option<i32>) -> bool {
    matches!(code, Some(5 | 32 | 33))
}

#[derive(Clone, Copy, PartialEq)]
struct Record {
    confirmed: char,
    previous: Option<char>,
}

enum ReadErr {
    NoRecord,
    Malformed(&'static str),
    Io(i32),
}

impl ReadErr {
    fn text(&self) -> String {
        match self {
            ReadErr::NoRecord => "no-record".into(),
            ReadErr::Malformed(why) => format!("malformed:{why}"),
            ReadErr::Io(code) => format!("io:os_error={code}"),
        }
    }
}

fn slot(s: &str) -> Option<char> {
    match s {
        "a" => Some('a'),
        "b" => Some('b'),
        "c" => Some('c'),
        _ => None,
    }
}

/// Strict parse: nothing is trimmed except a CR before LF, nothing is guessed.
fn parse(bytes: &[u8]) -> Result<Record, ReadErr> {
    let text = std::str::from_utf8(bytes).map_err(|_| ReadErr::Malformed("non-utf8"))?;
    let mut lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    while lines.len() > 2 && lines.last() == Some(&"") {
        lines.pop();
    }
    if lines.len() > 2 {
        return Err(ReadErr::Malformed("extra-lines"));
    }
    let confirmed = slot(lines[0]).ok_or(ReadErr::Malformed("unknown-slot"))?;
    let previous = match lines.get(1).copied() {
        None | Some("") | Some("-") => None,
        Some(p) => Some(slot(p).ok_or(ReadErr::Malformed("unknown-slot"))?),
    };
    if previous == Some(confirmed) {
        return Err(ReadErr::Malformed("confirmed-equals-previous"));
    }
    Ok(Record { confirmed, previous })
}

/// Read and parse the record; returns the result and the retries used.
fn read_record(dir: &Path) -> (Result<Record, ReadErr>, usize) {
    let mut retries = 0;
    let mut rereads = 0;
    // SELREC_REREAD: "1" = 2/5/10 ms (17 ms), "long" = the read backoff (8 waits, 1300 ms).
    let nf_waits: &[u64] = match std::env::var("SELREC_REREAD").as_deref() {
        Ok("1") => &NOTFOUND_REREAD_MS,
        Ok("long") => &BACKOFF_MS[..READ_RETRIES],
        _ => &[],
    };
    loop {
        match fs::read(dir.join("selection")) {
            Ok(bytes) => return (parse(&bytes), retries),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && rereads < nf_waits.len() => {
                sleep(Duration::from_millis(nf_waits[rereads]));
                rereads += 1;
                NOTFOUND_REREADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Err(ReadErr::NoRecord), retries),
            Err(e) if transient(e.raw_os_error()) && retries < READ_RETRIES => {
                sleep(Duration::from_millis(BACKOFF_MS[retries]));
                retries += 1;
            }
            Err(e) => return (Err(ReadErr::Io(e.raw_os_error().unwrap_or(-1))), retries),
        }
    }
}

/// Alternative rename, chosen with SELREC_RENAME=posix: FileRenameInfoEx (22)
/// with REPLACE_IF_EXISTS (0x1) | POSIX_SEMANTICS (0x2) on a DELETE handle to
/// the temp file. FILE_RENAME_INFO: Flags@0, RootDirectory@8 (null),
/// FileNameLength@16 (bytes), FileName@20. Returns the OS error on failure.
fn rename_posix(tmp: &Path, target: &Path) -> Result<(), Option<i32>> {
    let f = OpenOptions::new().access_mode(0x0001_0000).share_mode(7).open(tmp).map_err(|e| e.raw_os_error())?;
    let full = std::path::absolute(target).map_err(|e| e.raw_os_error())?;
    let name: Vec<u16> = full.as_os_str().encode_wide().collect();
    let mut buf = vec![0u64; (20 + name.len() * 2 + 2) / 8 + 1];
    let p = buf.as_mut_ptr() as *mut u8;
    unsafe {
        *(p as *mut u32) = 0x1 | 0x2;
        *(p.add(16) as *mut u32) = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr() as *const u8, p.add(20), name.len() * 2);
        if SetFileInformationByHandle(f.as_raw_handle() as *mut _, 22, p as *mut _, (buf.len() * 8) as u32) != 0 {
            return Ok(());
        }
        Err(std::io::Error::last_os_error().raw_os_error())
    }
}

fn posix_mode() -> bool {
    std::env::var("SELREC_RENAME").as_deref() == Ok("posix")
}

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

/// The product procedure: full content to a temp file in the same directory,
/// flush to disk, then one rename over `selection`. The existing record is
/// never opened for writing. Returns the retries used, or the recorded error.
fn write_record(dir: &Path, rec: Record) -> Result<usize, String> {
    let target = dir.join("selection");
    let tmp: PathBuf = dir.join(format!("selection.tmp.{}", std::process::id()));
    let prev = rec.previous.map(String::from).unwrap_or_else(|| "-".into());
    let content = format!("{}\n{}\n", rec.confirmed, prev);
    let staged = File::create(&tmp).and_then(|mut f| {
        pause_at(dir, "staged-empty");
        f.write_all(content.as_bytes())?;
        pause_at(dir, "staged-written");
        f.sync_all()
    });
    if let Err(e) = staged {
        let _ = fs::remove_file(&tmp);
        return Err(record_error(dir, rec, &format!("stage os_error={}", e.raw_os_error().unwrap_or(-1)), 0, 0));
    }
    pause_at(dir, "staged-flushed");
    let (from, to) = (wide(&tmp), wide(&target));
    let started = Instant::now();
    let mut retries = 0;
    loop {
        let res = if posix_mode() {
            rename_posix(&tmp, &target)
        } else if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) } != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().raw_os_error())
        };
        if res.is_ok() {
            pause_at(dir, "renamed");
            return Ok(retries);
        }
        let code = res.err().flatten();
        if transient(code) && retries < BACKOFF_MS.len() {
            sleep(Duration::from_millis(BACKOFF_MS[retries]));
            retries += 1;
            continue;
        }
        let _ = fs::remove_file(&tmp);
        let what = format!("rename os_error={}", code.unwrap_or(-1));
        return Err(record_error(dir, rec, &what, retries, started.elapsed().as_millis()));
    }
}

/// Test hook for check 2b: when SELREC_PAUSE_AT names this stage, create
/// <dir>/paused and wait there to be killed. Unset in every other check.
fn pause_at(dir: &Path, stage: &str) {
    if std::env::var("SELREC_PAUSE_AT").as_deref() == Ok(stage) {
        let _ = fs::write(dir.join("paused"), stage);
        sleep(Duration::from_secs(60));
    }
}

/// Append the failure to <dir>/selrec-error.log (never read as a decision input).
fn record_error(dir: &Path, rec: Record, what: &str, retries: usize, waited_ms: u128) -> String {
    let prev = rec.previous.map(String::from).unwrap_or_else(|| "-".into());
    let line = format!(
        "t={} pid={} op=write want={}/{} {what} retries={retries} waited_ms={waited_ms}",
        now_ms(),
        std::process::id(),
        rec.confirmed,
        prev
    );
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(dir.join("selrec-error.log")) {
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
    line
}

/// The launcher's pure decision from the record and which slots exist.
fn decide(record: &Result<Record, ReadErr>, exists: &dyn Fn(char) -> bool) -> String {
    let rec = match record {
        Ok(r) => r,
        Err(e) => return format!("error {}", e.text()),
    };
    if exists(rec.confirmed) {
        return format!("boot confirmed {}", rec.confirmed);
    }
    match rec.previous {
        Some(p) if exists(p) => format!("boot previous {p} reason=confirmed-missing"),
        Some(_) => "error confirmed-and-previous-missing".into(),
        None => "error confirmed-missing-no-previous".into(),
    }
}

fn show(rec: &Record) -> String {
    let prev = rec.previous.map(String::from).unwrap_or_else(|| "none".into());
    format!("confirmed={}\nprevious={prev}", rec.confirmed)
}

fn usage() -> ! {
    eprintln!("usage: selrec write <dir> <a|b|c> <a|b|c|-> | read <dir> | decide <dir> | flip <dir> <n> | readloop <dir> <stopfile>");
    std::process::exit(2);
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let arg = |i: usize| a.get(i).map(String::as_str).unwrap_or_else(|| usage());
    let dir = PathBuf::from(arg(2));
    match arg(1) {
        "write" => {
            let confirmed = slot(arg(3)).unwrap_or_else(|| usage());
            let previous = if arg(4) == "-" { None } else { Some(slot(arg(4)).unwrap_or_else(|| usage())) };
            if previous == Some(confirmed) {
                usage();
            }
            match write_record(&dir, Record { confirmed, previous }) {
                Ok(retries) => println!("written retries={retries} rename={}", if posix_mode() { "posix" } else { "movefileex" }),
                Err(line) => {
                    eprintln!("error write-failed {line}");
                    std::process::exit(1);
                }
            }
        }
        "read" => match read_record(&dir) {
            (Ok(rec), retries) => println!("{}\nread_retries={retries}", show(&rec)),
            (Err(e), retries) => {
                println!("error {}\nread_retries={retries}", e.text());
                std::process::exit(match e {
                    ReadErr::NoRecord => 3,
                    ReadErr::Malformed(_) => 4,
                    ReadErr::Io(_) => 5,
                });
            }
        },
        "decide" => {
            let (record, _) = read_record(&dir);
            let out = decide(&record, &|s| dir.join("slots").join(s.to_string()).is_dir());
            println!("{out}");
            std::process::exit(if out.starts_with("boot") { 0 } else { 1 });
        }
        "flip" => {
            let n: usize = arg(3).parse().unwrap_or_else(|_| usage());
            let states = [Record { confirmed: 'a', previous: Some('b') }, Record { confirmed: 'c', previous: Some('a') }];
            let (mut ok, mut failed, mut retries, mut max_retries) = (0, 0, 0, 0);
            for i in 0..n {
                match write_record(&dir, states[(i + 1) % 2]) {
                    Ok(r) => {
                        ok += 1;
                        retries += r;
                        max_retries = max_retries.max(r);
                    }
                    Err(_) => failed += 1,
                }
            }
            let mode = if posix_mode() { "posix" } else { "movefileex" };
            println!("flips={n} ok={ok} failed={failed} retries_total={retries} max_retries_one_write={max_retries} rename={mode}");
        }
        "readloop" => {
            let stop = PathBuf::from(arg(3));
            let (mut total, mut ab, mut ca, mut other_valid, mut recovered, mut max_nf) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
            let (mut no_record, mut malformed, mut io, mut retries, mut retried_reads) = (0u64, 0u64, 0u64, 0u64, 0u64);
            while total % 16 != 0 || !stop.exists() {
                let nf_before = NOTFOUND_REREADS.load(std::sync::atomic::Ordering::Relaxed);
                let (res, r) = read_record(&dir);
                let nf = NOTFOUND_REREADS.load(std::sync::atomic::Ordering::Relaxed) - nf_before;
                recovered += (res.is_ok() && nf > 0) as u64;
                max_nf = max_nf.max(nf);
                total += 1;
                retries += r as u64;
                retried_reads += (r > 0) as u64;
                let anomaly = match &res {
                    Ok(rec) if rec.confirmed == 'a' && rec.previous == Some('b') => { ab += 1; None }
                    Ok(rec) if rec.confirmed == 'c' && rec.previous == Some('a') => { ca += 1; None }
                    Ok(rec) => { other_valid += 1; Some(show(rec).replace('\n', " ")) }
                    Err(ReadErr::NoRecord) => { no_record += 1; Some("no-record".into()) }
                    Err(e @ ReadErr::Malformed(_)) => { malformed += 1; Some(e.text()) }
                    Err(e) => { io += 1; Some(e.text()) }
                };
                if let Some(what) = anomaly {
                    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(dir.join("readloop-anomalies.log")) {
                        let _ = f.write_all(format!("t={} read={total} {what} retries={r}\n", now_ms()).as_bytes());
                    }
                }
            }
            println!(
                "reads={total} state_a_b={ab} state_c_a={ca} other_valid={other_valid} no_record={no_record} \
                 malformed={malformed} io_error={io} retries_total={retries} reads_with_retry={retried_reads} \
                 notfound_rereads={} reads_recovered_by_reread={recovered} max_rereads_one_read={max_nf}",
                NOTFOUND_REREADS.load(std::sync::atomic::Ordering::Relaxed)
            );
        }
        _ => usage(),
    }
}
