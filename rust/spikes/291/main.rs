//! Sibling of the host, started by the experiment, never by a PTY session.
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use browser_terminal::{
    pty::{native_backend, PtyEvent, PtyOp, PtyWorker},
    spike291::*,
    update::process::{created_at, ProcessId},
};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    sync::{Arc, Mutex},
    time::Duration,
};

fn check(ok: bool, why: &str) -> io::Result<()> {
    ok.then_some(())
        .ok_or_else(|| io::Error::other(why.to_owned()))
}

// Keep the complete byte stream, not just what bt has yet to acknowledge,
// for independent comparison with the bt history after each attach.
struct Log {
    file: File,
    len: u64,
    exited: bool,
    failed: bool,
}
impl Log {
    fn event(&mut self, e: PtyEvent) {
        match e {
            PtyEvent::Exited => self.exited = true,
            PtyEvent::Output(bytes) if !self.failed => {
                if self
                    .file
                    .seek(SeekFrom::End(0))
                    .and_then(|_| self.file.write_all(&bytes))
                    .is_err()
                {
                    self.failed = true;
                } else {
                    self.len += bytes.len() as u64;
                }
            }
            _ => {}
        }
    }
    fn read(&mut self, from: u64, to: u64) -> io::Result<Vec<u8>> {
        check(
            !self.failed && from <= to && to <= self.len,
            "missing output",
        )?;
        self.file.seek(SeekFrom::Start(from))?;
        let mut buf = vec![0; (to - from) as usize];
        self.file.read_exact(&mut buf)?;
        Ok(buf)
    }
}

struct Seat {
    worker: PtyWorker,
    info: Checkpoint,
    host: ProcessId,
    epoch: String,
    birth: String,
}
struct Supervisor {
    log: Arc<Mutex<Log>>,
    seat: Option<Seat>,
    secret: String,
    done: bool,
}
impl Supervisor {
    fn dispatch(&mut self, m: Message) -> io::Result<Reply> {
        check(
            m.secret == self.secret && m.version == VERSION,
            "wrong domain or protocol version",
        )?;
        let mut r = Reply::default();
        match m.op {
            Request::Probe => return Ok(r),
            Request::Attach(args) => {
                let (info, mut spec) = *args;
                check(m.owner.is_running(), "host not running")?;
                if let Some(s) = self.seat.as_mut() {
                    check(!s.host.is_running(), "already owned")?;
                    check(
                        info.restore
                            && s.info.id == info.id
                            && s.info.binding == info.binding
                            && s.info.lock == info.lock,
                        "seat / profile / lock mismatch",
                    )?;
                    let data = self.log.lock().unwrap().read(info.start, info.end)?;
                    check(
                        format!("{:x}", Sha256::digest(&data)) == info.digest,
                        "checkpoint does not match the stream",
                    )?;
                    s.host = m.owner;
                    s.epoch = m.generation;
                    s.info = info;
                } else {
                    check(!info.restore && info.end == 0, "no existing shell")?;
                    spec.unset.push("BT291_DIR".into());
                    let log = self.log.clone();
                    let pty = native_backend()
                        .spawn(&spec, Box::new(move |e| log.lock().unwrap().event(e)))?;
                    self.seat = Some(Seat {
                        worker: PtyWorker::start(pty),
                        info,
                        host: m.owner,
                        epoch: m.generation,
                        birth: uuid::Uuid::new_v4().to_string(),
                    });
                }
                let s = self.seat.as_ref().unwrap();
                r.shell = s.worker.pid();
                println!(
                    "{}",
                    serde_json::json!({"attach":m.owner,"id":s.info.id,"generation":s.birth,"pid":r.shell,
                    "offset":s.info.end,"available":self.log.lock().unwrap().len})
                );
                return Ok(r);
            }
            _ => {}
        }
        let seat = self
            .seat
            .as_mut()
            .ok_or_else(|| io::Error::other("no seat"))?;
        check(
            seat.host == m.owner && seat.epoch == m.generation && seat.host.is_running(),
            "stale host",
        )?;
        match m.op {
            Request::Lock(revision) => seat.info.lock = revision,
            Request::Write(data) => seat
                .worker
                .send(PtyOp::Write(B64.decode(data).map_err(io::Error::other)?)),
            Request::Size(c, r) => seat.worker.send(PtyOp::Resize(c, r)),
            Request::Read(from) => {
                let mut log = self.log.lock().unwrap();
                r.next = log.len.min(from.saturating_add(65536));
                r.data = B64.encode(log.read(from, r.next)?);
                r.exit = log.exited && r.next == log.len;
            }
            Request::Close => {
                seat.worker.kill();
                seat.worker.end();
                for _ in 0..200 {
                    if self.log.lock().unwrap().exited {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                self.done = true;
                check(self.log.lock().unwrap().exited, "reader did not finish")?;
            }
            Request::Reaped => {
                check(self.log.lock().unwrap().exited, "still live")?;
                self.done = true;
            }
            _ => unreachable!(),
        }
        Ok(r)
    }
    fn connection(&mut self, s: &mut (impl Read + Write)) {
        let reply = receive(s)
            .and_then(|msg| self.dispatch(msg))
            .unwrap_or_else(|e| Reply {
                error: Some(e.to_string()),
                ..Default::default()
            });
        let _ = send(s, &reply);
    }
}
#[cfg(unix)]
fn serve(mut state: Supervisor) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    check(
        std::fs::metadata(dir())?.permissions().mode() & 0o077 == 0,
        "lab directory must be private",
    )?;
    let path = dir().join("socket");
    let listener = std::os::unix::net::UnixListener::bind(&path)?;
    println!("ready");
    while !state.done {
        let (mut s, _) = listener.accept()?;
        s.set_read_timeout(Some(Duration::from_secs(3)))?;
        s.set_write_timeout(Some(Duration::from_secs(3)))?;
        state.connection(&mut s);
    }
    std::fs::remove_file(path)
}

#[cfg(windows)]
fn serve(mut state: Supervisor) -> io::Result<()> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::{
        Foundation::{ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            FlushFileBuffers, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
        },
        System::Pipes::*,
    };
    eprintln!("ambient {:?}", browser_terminal::update::job::ambient());
    let _job = browser_terminal::update::job::own_the_process()?;
    let name: Vec<_> = pipe()?.encode_utf16().chain([0]).collect();
    // One local instance. The owning File lives through the last disconnect.
    unsafe {
        let h = CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS,
            1,
            131072,
            131072,
            1000,
            std::ptr::null(),
        );
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut file = File::from_raw_handle(h);
        println!("ready");
        while !state.done {
            if ConnectNamedPipe(h, std::ptr::null_mut()) == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
                    return Err(e);
                }
            }
            state.connection(&mut file);
            FlushFileBuffers(h);
            DisconnectNamedPipe(h);
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("identity") {
        for p in std::env::args().skip(2) {
            let pid = p.parse::<u32>().unwrap();
            println!(
                "{}",
                serde_json::json!([pid, created_at(pid).map(|v| v.to_string())])
            );
        }
        return Ok(());
    }
    let secret = std::fs::read_to_string(dir().join("secret"))?;
    check(secret.len() >= 32, "missing lab secret")?;
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(dir().join("stream"))?;
    let log = Arc::new(Mutex::new(Log {
        file,
        len: 0,
        exited: false,
        failed: false,
    }));
    serve(Supervisor {
        log,
        seat: None,
        secret,
        done: false,
    })
}
