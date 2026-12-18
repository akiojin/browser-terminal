//! Lab-only transport for #291. Exactly one supervisor, one PTY and one
//! writing host per throwaway run. Nothing here is an external API.
use crate::pty::{EventSink, KillHandle, Pty, PtyBackend, PtyEvent, SpawnSpec};
use crate::update::process::ProcessId;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

pub const VERSION: u32 = 1;
pub fn enabled() -> bool {
    std::env::var_os("BT291_DIR").is_some()
}
pub fn dir() -> std::path::PathBuf {
    std::env::var_os("BT291_DIR")
        .expect("isolated lab dir")
        .into()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: String,
    pub binding: serde_json::Value,
    pub lock: Option<String>,
    pub start: u64,
    pub end: u64,
    pub digest: String,
    pub restore: bool,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Probe,
    Attach(Checkpoint, SpawnSpec),
    Lock(Option<String>),
    Read(u64),
    Write(String),
    Size(u16, u16),
    Close,
    Reaped,
}

#[derive(Serialize, Deserialize)]
pub struct Message {
    pub version: u32,
    pub secret: String,
    pub owner: ProcessId,
    pub generation: String,
    pub op: Request,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Reply {
    pub error: Option<String>,
    pub shell: u32,
    pub data: String,
    pub exit: bool,
    pub next: u64,
}

pub fn send(w: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let buf = serde_json::to_vec(value)?;
    w.write_all(&(buf.len() as u32).to_le_bytes())?;
    w.write_all(&buf)
}
pub fn receive<T: serde::de::DeserializeOwned>(r: &mut impl Read) -> io::Result<T> {
    let mut n = [0; 4];
    r.read_exact(&mut n)?;
    let n = u32::from_le_bytes(n) as usize;
    if n > 8 * 1024 * 1024 {
        return Err(io::Error::other("frame too large"));
    }
    let mut buf = vec![0; n];
    r.read_exact(&mut buf)?;
    Ok(serde_json::from_slice(&buf)?)
}

#[cfg(unix)]
fn connect() -> io::Result<std::os::unix::net::UnixStream> {
    let s = std::os::unix::net::UnixStream::connect(dir().join("socket"))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    Ok(s)
}
#[cfg(windows)]
pub fn pipe() -> io::Result<String> {
    let id = std::fs::read_to_string(dir().join("pipe-id"))?;
    Ok(format!(
        r"\\.\pipe\bt291-{}",
        uuid::Uuid::parse_str(&id).map_err(io::Error::other)?
    ))
}
#[cfg(windows)]
fn connect() -> io::Result<std::fs::File> {
    let name = pipe()?;
    for _ in 0..200 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&name)
        {
            Err(e) if e.raw_os_error() == Some(231) => std::thread::sleep(Duration::from_millis(5)),
            other => return other,
        }
    }
    Err(io::Error::other("busy pipe"))
}

// Fresh for each bt process, also checked against PID + birth time.
fn request(op: Request) -> io::Result<Reply> {
    static GENERATION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let m = Message {
        version: VERSION,
        secret: std::fs::read_to_string(dir().join("secret"))?,
        owner: ProcessId::current(),
        generation: GENERATION
            .get_or_init(|| uuid::Uuid::new_v4().to_string())
            .clone(),
        op,
    };
    let mut s = connect()?;
    send(&mut s, &m)?;
    let r: Reply = receive(&mut s)?;
    if let Some(reason) = r.error {
        return Err(io::Error::other(reason));
    }
    Ok(r)
}

pub fn probe() -> bool {
    request(Request::Probe).is_ok()
}
pub fn lock(revision: Option<String>) -> io::Result<()> {
    request(Request::Lock(revision)).map(drop)
}

struct Remote {
    pid: u32,
    stopped: Arc<AtomicBool>,
}
impl Drop for Remote {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
    }
}
impl Pty for Remote {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        request(Request::Write(B64.encode(data))).map(drop)
    }
    fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        request(Request::Size(cols, rows)).map(drop)
    }
    fn kill(&mut self) {
        (self.kill_handle())();
    }
    fn kill_handle(&self) -> KillHandle {
        let stopped = self.stopped.clone();
        Arc::new(move || {
            if !stopped.swap(true, Ordering::AcqRel) {
                std::thread::spawn(|| {
                    let _ = request(Request::Close);
                });
            }
        })
    }
    #[cfg(unix)]
    fn cwd_reader(&self) -> Option<crate::pty::CwdReader> {
        let pid = self.pid;
        Some(Arc::new(move || crate::pty::unix::process_cwd(pid as _)))
    }
    fn pid(&self) -> u32 {
        self.pid
    }
}

impl PtyBackend for Checkpoint {
    fn spawn(&self, spec: &SpawnSpec, sink: EventSink) -> io::Result<Box<dyn Pty>> {
        let cp = self.clone();
        let reply = request(Request::Attach(cp, spec.clone()))?;
        let mut pos = self.end;
        let flag = Arc::new(AtomicBool::new(false));
        let stopped = flag.clone();
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                let reply = match request(Request::Read(pos)) {
                    Ok(r) => r,
                    Err(e) => {
                        if !stopped.load(Ordering::Acquire) {
                            eprintln!("291: IPC lost; cannot claim the PTY exited: {e}");
                            std::process::exit(75);
                        }
                        return;
                    }
                };
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                let data = B64.decode(reply.data).expect("base64");
                if pos + data.len() as u64 != reply.next {
                    eprintln!("291: output offset mismatch");
                    std::process::exit(75);
                }
                pos = reply.next;
                if !data.is_empty() {
                    sink(PtyEvent::Output(data));
                } else if reply.exit {
                    stopped.store(true, Ordering::Release);
                    sink(PtyEvent::Exited);
                    let _ = request(Request::Reaped);
                    break;
                } else {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });
        Ok(Box::new(Remote {
            pid: reply.shell,
            stopped: flag,
        }))
    }
}
