use super::*;
use browser_terminal::pty::{self, PtyEvent, PtyWorker, SpawnSpec};
use browser_terminal::update::process::created_at;
use std::sync::{Arc, Mutex};

/// A real program under the test shell. No input, no user commands, no
/// startup files. A hard deadline also bounds a broken test's lifetime.
pub fn counter() -> ! {
    let mut out = io::stdout().lock();
    for n in 1..=3600 {
        if writeln!(out, "@{}:{n:08};", std::process::id())
            .and_then(|_| out.flush())
            .is_err()
        {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    std::process::exit(0)
}

#[derive(Default)]
struct Output {
    pending: Vec<u8>,
    seq: u64,
    child: Option<ProcessId>,
    gaps: u64,
    bytes: u64,
    eof: bool,
}
impl Output {
    fn event(&mut self, event: PtyEvent) {
        let PtyEvent::Output(bytes) = event else {
            self.eof = true;
            return;
        };
        self.bytes += bytes.len() as u64;
        // PTY reads may split any digit. Ignore terminal setup, cursor
        // commands and CR/LF. Only complete counter records advance seq.
        for byte in bytes {
            match byte {
                b'@' => self.pending = vec![byte],
                b'0'..=b'9' | b':' if !self.pending.is_empty() && self.pending.len() < 24 => {
                    self.pending.push(byte)
                }
                b';' if !self.pending.is_empty() => {
                    let text = std::str::from_utf8(&self.pending[1..]).unwrap();
                    if let Some((pid, n)) = text
                        .split_once(':')
                        .and_then(|(p, n)| Some((p.parse::<u32>().ok()?, n.parse::<u64>().ok()?)))
                    {
                        let child = self.child.get_or_insert_with(|| ProcessId {
                            pid,
                            created: created_at(pid).unwrap_or(0),
                        });
                        if child.pid != pid || n != self.seq + 1 {
                            self.gaps += 1;
                        }
                        self.seq = n;
                    }
                    self.pending.clear();
                }
                _ => self.pending.clear(),
            }
        }
    }
}

struct Seat {
    birth: Uuid,
    shell: ProcessId,
    worker: PtyWorker,
    output: Arc<Mutex<Output>>,
    _images: Option<Images>,
}

impl Seat {
    fn start(dir: &Path, images: bool) -> io::Result<Self> {
        #[cfg(windows)]
        let (program, args) = (
            format!(
                r"{}\System32\WindowsPowerShell\v1.0\powershell.exe",
                env::var("SystemRoot").map_err(io::Error::other)?
            ),
            vec![
                "-NoProfile",
                "-NoLogo",
                "-NonInteractive",
                "-Command",
                "& $env:BT_COMPARISON_EXE --comparison-counter",
            ],
        );
        #[cfg(unix)]
        let (program, args) = (
            "/bin/sh".to_owned(),
            vec![
                "-c",
                r#""$BT_COMPARISON_EXE" --comparison-counter; exit $?"#,
            ],
        );
        let spec = SpawnSpec {
            program,
            args: args.into_iter().map(str::to_owned).collect(),
            cwd: dir.into(),
            env: vec![(
                "BT_COMPARISON_EXE".into(),
                env::current_exe()?.to_string_lossy().into_owned(),
            )],
            unset: vec![],
            cols: 100,
            rows: 30,
        };
        let output = Arc::new(Mutex::new(Output::default()));
        let sink = {
            let out = output.clone();
            Box::new(move |e| out.lock().unwrap().event(e))
        };
        #[cfg(unix)]
        let pty = pty::native_backend().spawn(&spec, sink)?;
        #[cfg(windows)]
        let pty = pty::conpty::comparison_seat(&spec, sink)?;
        let pid = pty.pid();
        let shell = ProcessId {
            pid,
            created: created_at(pid).ok_or_else(|| io::Error::other("missing shell identity"))?,
        };
        Ok(Self {
            birth: Uuid::new_v4(),
            shell,
            worker: PtyWorker::start(pty),
            output,
            _images: images.then(image_replay).transpose()?,
        })
    }
    fn snapshot(&self) -> Value {
        let out = self.output.lock().unwrap();
        json!({"birth":self.birth,"shell":self.shell,"counter":out.child,"seq":out.seq,"gaps":out.gaps,"bytes":out.bytes,"eof":out.eof})
    }
}

fn stream(s: &mut os::Link, peer: u32, dir: &Path, plan: &Plan, seats: &[Seat]) -> io::Result<()> {
    let hello: Hello = frame(s)?;
    let owner: ProcessId = read(&dir.parent().unwrap().join("bt-writer.json"))?;
    let key: String = read(&dir.join("pty-supervisor/key"))?;
    let holder = ProcessId::current();
    require(
        hello.version == PROTOCOL
            && hello.run == plan.run
            && hello.key == key
            && hello.holder == holder
            && owner == hello.owner
            && owner.pid == peer
            && owner.is_running(),
        "wrong comparison owner",
    )?;
    loop {
        let (rss, handles) = os::resources()?;
        let rows: Vec<_> = seats.iter().map(Seat::snapshot).collect();
        write_frame(
            s,
            &json!({"run":plan.run,"holder":holder,"rss":rss,"handles":handles,
            "seats":rows,"image_replay":plan.images=="holder"}),
        )?;
        thread::sleep(Duration::from_millis(100));
    }
}

pub(super) fn run(dir: &Path, i: usize, plan: &Plan, mut ready: Value) -> io::Result<()> {
    let intent: Value = read(&dir.join(format!("intent-{i}.json")))?;
    let digest = hash(&env::current_exe()?)?;
    require(
        intent["digest"] == digest
            && intent["version"] == build::version()
            && intent["protocol"] == PROTOCOL
            && intent["run"] == json!(plan.run),
        "wrong executable or plan",
    )?;
    ready["digest"] = json!(digest);
    ready["version"] = json!(build::version());
    ready["protocol"] = json!(PROTOCOL);
    ready["slot"] = intent["slot"].clone();
    record(&dir.join(format!("ready-{i}.json")), &ready)?;
    let n = if plan.by_seat { 1 } else { plan.seats };
    let seats = (0..n)
        .map(|_| Seat::start(dir, plan.images == "holder"))
        .collect::<io::Result<Vec<_>>>()?;
    // Never wait for an IPC read or a blocked PTY input to start draining.
    // The quit request is durable even if the host dies right after writing it.
    let seats = Arc::new(seats);
    let serving = seats.clone();
    #[cfg(unix)]
    let operation = plan.run;
    let plan = plan.clone();
    let root = dir.to_owned();
    let server = thread::spawn(move || {
        os::serve(plan.run, i, |s, pid| {
            let _ = stream(s, pid, &root, &plan, &serving);
        })
    });
    let end = Instant::now() + Duration::from_secs(300);
    let reason = loop {
        if dir.join("quit").is_file() {
            break "quit";
        }
        if dir.join("abort").exists() || !dir.exists() {
            break "abort";
        }
        if server.is_finished() {
            break "server error";
        }
        if Instant::now() > end {
            break "timeout";
        }
        thread::sleep(Duration::from_millis(20));
    };
    for seat in seats.iter() {
        seat.worker.kill();
    }
    for seat in seats.iter() {
        seat.worker.end();
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let drained = loop {
        if seats.iter().all(|s| s.output.lock().unwrap().eof) {
            break true;
        }
        if Instant::now() > deadline {
            break false;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let rows: Vec<_> = seats.iter().map(Seat::snapshot).collect();
    #[cfg(unix)]
    os::cleanup(operation, i);
    record(
        &dir.join(format!("ended-{i}.json")),
        &json!({"reason":reason,"drained":drained,"seats":rows}),
    )?;
    require(drained && reason == "quit", "incomplete shutdown")
}
