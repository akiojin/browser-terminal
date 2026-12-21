use super::*;

#[cfg(windows)]
#[path = "handle_control.rs"]
mod handle_control;
use browser_terminal::pty::{self, PtyEvent, PtyWorker, SpawnSpec};
use browser_terminal::update::process::created_at;
use std::sync::{Arc, Mutex};

/// A real program under the test shell. No input, no user commands, no
/// startup files. A hard deadline also bounds a broken test's lifetime.
pub fn counter() -> ! {
    let mut out = io::stdout().lock();
    let mut probe_wire = env::var_os("BT_COMPARISON_WIRE").is_some();
    let mut emit = env::var_os("BT_COMPARISON_PICTURE").is_some();
    #[cfg(target_os = "macos")]
    let pressure = env::var("BT_COMPARISON_PRESSURE")
        .ok()
        .and_then(|s| s.parse::<usize>().ok());
    #[cfg(target_os = "macos")]
    let mut step = 0;
    #[cfg(target_os = "macos")]
    let blocks = pressure.is_some()
        && (Path::new("probe-reservations").is_file() || Path::new("probe-shared").is_file());
    #[cfg(target_os = "macos")]
    let steps = if Path::new("probe-broker").is_file() {
        10
    } else if !blocks {
        8
    } else if Path::new("cut-reserved").is_file() || Path::new("cut-writing").is_file() {
        10
    } else {
        9
    };
    #[cfg(target_os = "macos")]
    let mut preflight = Path::new("preflight").is_file();
    for n in 1..=3600 {
        #[cfg(target_os = "macos")]
        if preflight {
            if let Some(nonce) = challenge(Path::new(".")) {
                // A fixed helper, never an instruction from the driver.
                let reply = std::process::Command::new("/usr/bin/printf")
                    .args(["reply:%s;", &nonce])
                    .output()
                    .unwrap();
                if !reply.status.success() || out.write_all(&reply.stdout).is_err() {
                    break;
                }
                preflight = false;
            }
        }
        if probe_wire && Path::new("send-wire").is_file() {
            if wire::emit(&mut out).is_err() {
                break;
            }
            probe_wire = false;
        }
        #[cfg(target_os = "macos")]
        if let Some(seat) = pressure {
            if step < steps && Path::new(&format!("load-{step}")).is_file() {
                if pressure::emit(&mut out, seat, step, blocks).is_err() {
                    break;
                }
                step += 1;
            }
        }
        if emit && Path::new("send-first").is_file() {
            if picture::emit(&mut out).is_err() {
                break;
            }
            emit = false;
        }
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

#[cfg(target_os = "macos")]
fn challenge(dir: &Path) -> Option<String> {
    let value = fs::read_to_string(dir.join("challenge")).ok()?;
    Uuid::parse_str(&value).ok().map(|id| id.to_string())
}

#[derive(Default)]
struct Output {
    #[cfg(target_os = "macos")]
    trial: Option<confirm::Queue>,
    pending: Vec<u8>,
    shell_ready: bool,
    seq: u64,
    child: Option<ProcessId>,
    gaps: u64,
    bytes: u64,
    eof: bool,
    writing: Option<Instant>,
    tail: Vec<u8>,
}
impl Output {
    fn event(&mut self, event: PtyEvent) {
        let PtyEvent::Output(bytes) = event else {
            self.eof = true;
            return;
        };
        #[cfg(target_os = "macos")]
        if let Some(q) = &mut self.trial {
            q.push(&bytes);
        }
        self.bytes += bytes.len() as u64;
        self.tail.extend_from_slice(&bytes);
        const MARK: &[u8] = b"BT291_SHELL";
        self.shell_ready |= self.tail.windows(MARK.len()).any(|w| w == MARK);
        self.tail.drain(..self.tail.len().saturating_sub(256));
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

// Observe the real blocking call, not merely the length of its queue.
// The kill and EOF paths must remain independent of this write.
#[cfg(windows)]
struct Tracked(Box<dyn pty::Pty>, Arc<Mutex<Output>>);
#[cfg(windows)]
impl pty::Pty for Tracked {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.1.lock().unwrap().writing = Some(Instant::now());
        let result = self.0.write(data);
        self.1.lock().unwrap().writing = None;
        result
    }
    fn kill(&mut self) {
        self.0.kill();
    }
    fn kill_handle(&self) -> pty::KillHandle {
        self.0.kill_handle()
    }
    fn end_handle(&self) -> pty::EndHandle {
        self.0.end_handle()
    }
    fn pid(&self) -> u32 {
        self.0.pid()
    }
    fn resize(&mut self, c: u16, r: u16) -> io::Result<()> {
        self.0.resize(c, r)
    }
}

struct Seat {
    #[cfg(windows)]
    handles: pty::conpty::ComparisonHandles,
    birth: Uuid,
    shell: ProcessId,
    worker: Mutex<Option<PtyWorker>>,
    output: Arc<Mutex<Output>>,
    _images: Option<Images>,
    wire: Option<Arc<Mutex<wire::Capture>>>,
    capture: Option<Arc<Mutex<picture::Capture>>>,
}

impl Seat {
    fn start(
        dir: &Path,
        images: bool,
        _first: bool,
        #[cfg(target_os = "macos")] pressure: Option<(&Arc<Mutex<pressure::Area>>, usize)>,
    ) -> io::Result<Self> {
        let birth = Uuid::new_v4();
        let mut vars = vec![];
        let probe = dir.join("probe-images").is_file();
        let wire = (_first && dir.join("probe-wire").is_file())
            .then(|| {
                vars.push(("BT_COMPARISON_WIRE".into(), "1".into()));
                wire::Capture::new(dir, images).map(|c| Arc::new(Mutex::new(c)))
            })
            .transpose()?;
        #[cfg(target_os = "macos")]
        let meter = pressure
            .map(|(area, index)| {
                vars.push(("BT_COMPARISON_PRESSURE".to_owned(), index.to_string()));
                pressure::Meter::new(area, index, *birth.as_bytes(), images).map(Mutex::new)
            })
            .transpose()?;
        let capture = if _first && probe {
            vars.push(("BT_COMPARISON_PICTURE".to_owned(), "1".to_owned()));
            Some(Arc::new(Mutex::new(picture::Capture::open(
                dir,
                *birth.as_bytes(),
                images,
            )?)))
        } else {
            None
        };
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
                // Let the child inherit the same console. Avoid PowerShell's
                // command discovery and native output conversion.
                "[Console]::WriteLine('BT291_SHELL'); \
                 $p = New-Object System.Diagnostics.ProcessStartInfo; \
                 $p.FileName = $env:BT_COMPARISON_EXE; $p.Arguments = '--comparison-counter'; \
                 $p.UseShellExecute = $false; [Diagnostics.Process]::Start($p).WaitForExit()",
            ],
        );
        #[cfg(unix)]
        let (program, args) = (
            "/bin/sh".to_owned(),
            vec![
                "-c",
                r#"echo BT291_SHELL; "$BT_COMPARISON_EXE" --comparison-counter; exit $?"#,
            ],
        );
        let exe = env::current_exe()?.to_string_lossy().into_owned();
        // Windows PowerShell 5.1's .NET paths use ordinary drive syntax.
        #[cfg(windows)]
        let exe = exe
            .strip_prefix(r"\\?\")
            .filter(|s| s.as_bytes().get(1) == Some(&b':'))
            .unwrap_or(&exe)
            .to_owned();
        vars.push(("BT_COMPARISON_EXE".into(), exe));
        let spec = SpawnSpec {
            program,
            args: args.into_iter().map(str::to_owned).collect(),
            cwd: dir.into(),
            env: vars,
            unset: vec![],
            cols: 100,
            rows: 30,
        };
        let output = Arc::new(Mutex::new(Output::default()));
        #[cfg(target_os = "macos")]
        if _first && dir.join("probe-confirm").is_file() {
            output.lock().unwrap().trial = Some(confirm::Queue::default());
        }
        let sink = {
            let out = output.clone();
            let probe = wire.clone();
            let image = capture.clone();
            Box::new(move |e| {
                if let (Some(w), PtyEvent::Output(bytes)) = (&probe, &e) {
                    w.lock().unwrap().push(bytes);
                }
                if let (Some(c), PtyEvent::Output(bytes)) = (&image, &e) {
                    c.lock().unwrap().bytes(bytes);
                }
                #[cfg(target_os = "macos")]
                if let (Some(m), PtyEvent::Output(bytes)) = (&meter, &e) {
                    m.lock().unwrap().bytes(bytes);
                }
                out.lock().unwrap().event(e)
            })
        };
        #[cfg(unix)]
        let pty = pty::native_backend().spawn(&spec, sink)?;
        #[cfg(windows)]
        let (pty, handles) = pty::conpty::comparison_seat(&spec, sink)?;
        let pid = pty.pid();
        let shell = ProcessId {
            pid,
            created: created_at(pid).ok_or_else(|| io::Error::other("missing shell identity"))?,
        };
        #[cfg(windows)]
        let pty = Box::new(Tracked(pty, output.clone()));
        Ok(Self {
            #[cfg(windows)]
            handles,
            birth,
            shell,
            worker: Mutex::new(Some(PtyWorker::start(pty))),
            output,
            _images: (images && wire.is_none() && !probe && !dir.join("probe-pressure").is_file())
                .then(image_replay)
                .transpose()?,
            wire,
            capture,
        })
    }
    fn kill(&self) {
        if let Some(worker) = self.worker.lock().unwrap().as_ref() {
            worker.kill();
        }
    }
    // Return the original deadline so an observer cannot start another timeout.
    fn drain(&self) -> Option<Instant> {
        if let Some(worker) = self.worker.lock().unwrap().take() {
            worker.end();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let finished = {
                let out = self.output.lock().unwrap();
                out.eof && out.writing.is_none() && out.child.is_none_or(|p| !p.is_running())
            };
            if finished && !self.shell.is_running() {
                return Some(deadline);
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }
    fn snapshot(&self) -> Value {
        let out = self.output.lock().unwrap();
        let tail = b"\x1b[?9001l\x1b[?1004l";
        json!({"birth":self.birth,"shell":self.shell,"counter":out.child,"seq":out.seq,"shell_ready":out.shell_ready,
               "gaps":out.gaps,"bytes":out.bytes,"eof":out.eof,
               "writing_ms":out.writing.map_or(0,|t|t.elapsed().as_millis()),
               "tail":out.tail.windows(tail.len()).any(|s|s==tail)})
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
    let mut offset = None;
    let mut wire_offset = 0;
    #[cfg(target_os = "macos")]
    let mut confirm = seats[0].output.lock().unwrap().trial.is_some();
    loop {
        let (rss, handles) = os::resources()?;
        let rows: Vec<_> = seats.iter().map(Seat::snapshot).collect();
        write_frame(
            s,
            &json!({"run":plan.run,"holder":holder,"rss":rss,"handles":handles,
            "seats":rows,"image_replay":plan.images=="holder"}),
        )?;
        if let Some(w) = &seats[0].wire {
            let (packet, bytes) = w.lock().unwrap().packet(&mut wire_offset);
            write_frame(s, &packet)?;
            s.write_all(&bytes)?;
        }
        if let Some(c) = &seats[0].capture {
            picture::transfer(s, c, &mut offset)?;
        }
        #[cfg(target_os = "macos")]
        if confirm && rows[0]["seq"].as_u64().unwrap_or_default() >= 3 {
            let seat = &seats[0];
            let offer = seat
                .output
                .lock()
                .unwrap()
                .trial
                .as_mut()
                .unwrap()
                .offer(*seat.birth.as_bytes())?;
            write_frame(s, &offer)?;
            let receipt = frame(s)?;
            let released = seat
                .output
                .lock()
                .unwrap()
                .trial
                .as_mut()
                .unwrap()
                .accept(receipt)?;
            write_frame(s, &released)?;
            confirm = false;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

pub(super) fn run(dir: &Path, i: usize, plan: &Plan, mut ready: Value) -> io::Result<()> {
    #[cfg(windows)]
    let control_start = Instant::now();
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
    #[cfg(target_os = "macos")]
    let pressure = dir
        .join("probe-pressure")
        .is_file()
        .then(|| Arc::new(Mutex::new(pressure::Area::default())));
    #[cfg(target_os = "macos")]
    let mut shared = if plan.seats == 10 && dir.join("probe-shared").is_file() {
        Some(pressure::shared::Probe::attach(
            dir,
            plan,
            i,
            pressure.as_ref().unwrap(),
        )?)
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    let broker = plan.seats == 10 && dir.join("probe-broker").is_file();
    #[cfg(target_os = "macos")]
    let queue = if broker {
        pressure::broker::start(dir, plan, i, pressure.as_ref().unwrap())?
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    let mut budget = (plan.seats == 10 && shared.is_none() && !broker).then(|| {
        pressure::reservations::Probe::new(dir, i, plan.by_seat, pressure.as_ref().unwrap())
    });
    #[cfg(windows)]
    let checkpoint = |phase: &str| -> io::Result<()> {
        if i == 0 && dir.join("external-observation").is_file() {
            record(&dir.join(format!("waiting-{phase}")), &plan.run)?;
            let until = Instant::now() + Duration::from_secs(30);
            while !dir.join(format!("continue-{phase}")).is_file() {
                require(Instant::now() < until, "external sampler timeout")?;
                thread::sleep(Duration::from_millis(20));
            }
        }
        Ok(())
    };
    #[cfg(windows)]
    checkpoint("base")?;
    #[cfg(windows)]
    let control = i == 0 && !plan.by_seat && n == 2 && plan.images == "host"
        && dir.join("handle-control").is_file();
    #[cfg(windows)]
    if control {
        handle_control::checkpoint(dir, plan.run, "cycle-1-B", &[], &[])?;
    }
    let seats = (0..n)
        .map(|j| {
            let seat = Seat::start(
                dir,
                plan.images == "holder",
                i == 0 && j == 0,
                #[cfg(target_os = "macos")]
                pressure.as_ref().map(|area| (area, i + j)),
            )?;
            #[cfg(windows)]
            if j == 0 {
                if i == 0 && dir.join("external-observation").is_file() {
                    let h = &seat.handles;
                    record(
                        &dir.join("seat-owner.json"),
                        &json!({"run":plan.run,"holder":ProcessId::current(),"birth":seat.birth,
                            "shell":seat.shell,"roles":{"input":h.input,"output":h.output,
                            "shell":h.shell,"job":h.job}}),
                    )?;
                }
                checkpoint("first")?;
                if control {
                    handle_control::checkpoint(dir, plan.run, "cycle-1-F", std::slice::from_ref(&seat), &[])?;
                }
            }
            Ok(seat)
        })
        .collect::<io::Result<Vec<_>>>()?;
    // Never wait for an IPC read or a blocked PTY input to start draining.
    // The quit request is durable even if the host dies right after writing it.
    let seats = Arc::new(seats);
    let serving = seats.clone();
    let operation = plan.run;
    let measure_rss = plan.seats == 10;
    let plan = plan.clone();
    let root = dir.to_owned();
    let server = thread::spawn(move || {
        os::serve(plan.run, i, |s, pid| {
            let _ = stream(s, pid, &root, &plan, &serving);
        })
    });
    let end = Instant::now() + Duration::from_secs(300);
    let mut closed = false;
    #[cfg(windows)]
    let mut filled = false;
    let mut turn = 1;
    let operator = dir.join("operator").is_file();
    let mut next_sample = Instant::now();
    let mut complete = false;
    let quit = dir.join("quit");
    let pause = dir.join("pause-during-save");
    #[cfg(target_os = "macos")]
    let before_save = dir.join("pause-before-save");
    let mut wire_ended = false;
    #[cfg(target_os = "macos")]
    let mut preflight = i == 0 && dir.join("preflight").is_file();
    #[cfg(windows)]
    let control_result = if control {
        handle_control::run(dir, operation, &seats, control_start)
    } else {
        Ok(())
    };
    let reason = loop {
        #[cfg(windows)]
        if control_result.is_err() {
            break "control error";
        }
        #[cfg(target_os = "macos")]
        if preflight {
            if let Some(nonce) = challenge(dir) {
                let marker = format!("reply:{nonce};");
                let from = {
                    let output = seats[0].output.lock().unwrap();
                    output.child.filter(|_| {
                        output
                            .tail
                            .windows(marker.len())
                            .any(|w| w == marker.as_bytes())
                    })
                };
                if let Some(child) = from {
                    record(
                        &dir.join("answered.json"),
                        &json!({"reply":nonce,"from":child}),
                    )?;
                    preflight = false;
                }
            }
        }
        if !wire_ended
            && seats[0]
                .wire
                .as_ref()
                .is_some_and(|w| w.lock().unwrap().complete)
        {
            record(&dir.join("wire-ended"), &true)?;
            wire_ended = true;
        }
        #[cfg(target_os = "macos")]
        if let Some(q) = &queue {
            q.lock().unwrap().poll(dir)?;
        } else if let Some(probe) = &mut shared {
            probe.poll()?;
        } else if let Some(probe) = &mut budget {
            probe.poll()?;
        } else if let Some(area) = &pressure {
            let sample = area.lock().unwrap().sample();
            if let Some(sample) = sample {
                record(&dir.join("pressure.json"), &sample)?;
            }
        }
        if !complete
            && seats[0]
                .capture
                .as_ref()
                .is_some_and(|c| c.lock().unwrap().complete())
        {
            let capture = seats[0].capture.as_ref().unwrap().lock().unwrap();
            let stats = capture.stats(os::resources()?.0)?;
            drop(capture);
            record(&dir.join("wire-complete"), &stats)?;
            complete = true;
        }
        #[cfg(windows)]
        if i == 0 && !filled && !closed && dir.join("fill-first").is_file() {
            let worker = seats[0].worker.lock().unwrap();
            worker
                .as_ref()
                .unwrap()
                .send(pty::PtyOp::Write(vec![b'x'; 8 * 1024 * 1024]));
            filled = true;
        }
        if operator && Instant::now() >= next_sample {
            let rows: Vec<_> = seats.iter().map(Seat::snapshot).collect();
            record(
                &dir.join(format!("watch-{i}.json")),
                &json!({"holder":ProcessId::current(),"seats":rows}),
            )?;
            next_sample = Instant::now() + Duration::from_millis(300);
        }
        if turn <= 2 && dir.join(format!("sample-{turn}")).is_file() {
            let rows: Vec<_> = seats.iter().map(Seat::snapshot).collect();
            let rss = if measure_rss {
                Some(os::resources()?.0)
            } else {
                None
            };
            record(
                &dir.join(format!("away-{turn}-{i}.json")),
                &json!({"holder":ProcessId::current(),"seats":rows,"rss":rss}),
            )?;
            turn += 1;
        }
        if i == 0 && !closed && dir.join("close-first").is_file() {
            seats[0].kill();
            let Some(_deadline) = seats[0].drain() else {
                break "seat timeout";
            };
            let receipt = seats[0].snapshot();
            #[cfg(windows)]
            let receipt = if dir.join("external-observation").is_file() {
                // EOF can precede the waiter's notification. Publish both in
                // the existing receipt, without another fallible file write.
                let mut row = receipt;
                let returned = wait_for_console(_deadline, || {
                    seats[0].handles.console_closed.load(std::sync::atomic::Ordering::Acquire)
                });
                row["consoleClose"] = json!({"run":operation,"returned":returned});
                row
            } else {
                receipt
            };
            record(&dir.join("closed.json"), &receipt)?;
            closed = true;
            if seats.len() == 1 {
                break "close";
            }
        }
        // The fault tests defer the first read of Quit until the external
        // observer has witnessed the writer's death.
        let poll_quit = !pause.is_file();
        #[cfg(target_os = "macos")]
        let poll_quit = poll_quit && !before_save.is_file();
        if poll_quit && quit.is_file() {
            if operator || dir.join("during-save").is_file() {
                let writer: ProcessId = read(&quit)?;
                record(
                    &dir.join(format!("read-quit-{i}.json")),
                    &json!({"holder":ProcessId::current(),"writer":writer,
                            "writer_alive":writer.is_running()}),
                )?;
            }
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
        seat.kill();
    }
    let mut drained = true;
    for seat in seats.iter() {
        drained &= seat.drain().is_some();
    }
    let rows: Vec<_> = seats.iter().map(Seat::snapshot).collect();
    #[cfg(unix)]
    os::cleanup(operation, i);
    #[cfg(windows)]
    control_result?;
    if reason == "server error" {
        server
            .join()
            .map_err(|_| io::Error::other("IPC thread panicked"))??;
    }
    if reason == "abort" {
        return Ok(());
    }
    record(
        &dir.join(format!("ended-{i}.json")),
        &json!({"reason":reason,"drained":drained,"seats":rows}),
    )?;
    require(
        drained && matches!(reason, "quit" | "close"),
        "incomplete shutdown",
    )
}

#[cfg(windows)]
fn wait_for_console(deadline: Instant, mut returned: impl FnMut() -> bool) -> bool {
    while Instant::now() < deadline {
        if returned() {
            return true;
        }
        thread::sleep(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(10)));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(windows)]
    fn console_notification_can_follow_eof_but_must_share_the_deadline() {
        let mut checks = 0;
        assert!(wait_for_console(Instant::now() + Duration::from_secs(1), || {
            checks += 1;
            checks == 2
        }));
        assert_eq!(checks, 2);
        assert!(!wait_for_console(Instant::now(), || true));
        assert!(!wait_for_console(Instant::now() + Duration::from_millis(10), || false));
    }

    #[test]
    fn shell_progress_can_be_distinguished_from_counter_progress() {
        let mut out = Output::default();
        for b in b"\x1b[?9001hBT291_SHELL\r\n" {
            out.event(PtyEvent::Output(vec![*b]));
        }
        assert!(out.shell_ready);
        assert_eq!(out.seq, 0);
        let pid = std::process::id();
        for b in format!("@{pid}:00000001;\r\n@{pid}:00000003;").bytes() {
            out.event(PtyEvent::Output(vec![b]));
        }
        assert_eq!(out.child, Some(ProcessId::current()));
        assert_eq!((out.seq, out.gaps), (3, 1));
    }
}
