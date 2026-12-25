//! BT-008 FR-17/18. The driver starts only the fixed entry. In particular,
//! it cannot rescue the experiment by starting a holder of its own.
use super::*;

fn external_windows_trial() -> bool {
    cfg!(windows) && std::env::var("BT291_EXTERNAL").as_deref() == Ok("yes")
}

// Called in the actual test process, before creating a World, opening a
// prepared installation or touching a pipe. Do not serialize its environment.
fn check_driver() {
    if !external_windows_trial() {
        return;
    }
    let r = browser_terminal::update::spawn::SelfRecord::take();
    println!(
        "BT291_DRIVER {}",
        json!({"process":r.process,"parent":r.parent_pid,"console":r.has_console,"ambient":r.job})
    );
    assert_eq!(std::env::var("BT291_DISPOSABLE").as_deref(), Ok("yes"));
    let expected = std::env::var("BT291_PARENT")
        .unwrap()
        .parse::<u32>()
        .unwrap();
    assert_eq!(r.parent_pid, Some(expected), "unexpected driver parent");
    assert_eq!(r.parent_running, Some(true));
    assert_ne!(r.process.created, 0);
    assert!(
        !r.job.in_job && r.job.limit_flags.is_none(),
        "driver in Job or query failed"
    );
}

#[path = "operator_test.rs"]
mod operator_test;

#[cfg(target_os = "macos")]
#[path = "preflight_test.rs"]
mod preflight_test;

struct Lab {
    world: World,
    dir: PathBuf,
    run: String,
    seats: usize,
    by_seat: bool,
}

impl Lab {
    fn new(by_seat: bool, seats: usize, images: &str) -> Self {
        let world = World::new();
        let run = uuid::Uuid::new_v4().to_string();
        let dir = world.config_dir.join(&run);
        fs::create_dir(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            dir.join("plan.json"),
            json!({
                "run":run,"by_seat":by_seat,"seats":seats,"images":images
            })
            .to_string(),
        )
        .unwrap();
        Self {
            world,
            dir,
            run,
            seats,
            by_seat,
        }
    }

    fn count(&self) -> usize {
        if self.by_seat {
            self.seats
        } else {
            1
        }
    }

    fn launch(&self) -> Host {
        self.world.start_host(&[
            ("BT_DEBUG_SUPERVISOR_RUN", &self.run),
            ("BT_DEBUG_TRAY_PICKS", self.world.picks().to_str().unwrap()),
        ])
    }

    fn read(&self, name: &str) -> Option<Value> {
        serde_json::from_slice(&fs::read(self.dir.join(name)).ok()?).ok()
    }

    fn sample(&self, pid: u32, first: usize) -> Vec<Value> {
        let until = Instant::now() + Duration::from_secs(if cfg!(windows) { 45 } else { 15 });
        loop {
            let mut records = Vec::new();
            let mut last = None;
            for i in first..self.count() {
                let Some(row) = self.read(&format!("link-{i}.json")) else {
                    break;
                };
                if row["host"]["pid"] != pid
                    || !row["seats"].as_array().is_some_and(|seats| {
                        !seats.is_empty()
                            && seats.iter().all(|s| s["seq"].as_u64().unwrap_or(0) >= 3)
                    })
                {
                    last = Some(row);
                    break;
                }
                records.push(row);
            }
            let i = first + records.len();
            if i == self.count() {
                let mut host = self.read(&format!("host-{pid}.json")).unwrap();
                assert_eq!(host["process"]["pid"], pid);
                host["exe"] = json!("<install>/slots/<slot>/browser-terminal");
                for (i, row) in (first..self.count()).zip(&records) {
                    let mut ready = self.read(&format!("ready-{i}.json")).unwrap();
                    assert!(ready["exe"].as_str().unwrap().contains("holders"));
                    ready["exe"] = json!("<install>/holders/<digest>/browser-terminal");
                    let result = self.read(&format!("result-{i}.json")).unwrap();
                    let intent = self.read(&format!("intent-{i}.json")).unwrap();
                    assert_eq!(result["started"], row["holder"]);
                    assert_eq!(row["host"], host["process"]);
                    assert_eq!(intent["run"], row["run"]);
                    // Whitelist only observations, never upload the fixture,
                    // its launch environment, its IPC key or the config.
                    println!(
                        "BT291_TRACE {}",
                        json!({"host":host,"intent":intent,"relay":result["mediator"],
                        "ready":ready,"sample":row})
                    );
                }
                if external_windows_trial() && std::env::var("BT291_ROUTE").as_deref() != Ok("job")
                {
                    assert_eq!(host["ambient"]["in_job"], false, "unexpected host Job");
                    assert_eq!(host["ambient"].get("limit_flags"), Some(&Value::Null));
                }
                return records;
            }
            let exited = last.as_ref().is_some_and(|r| {
                r["host"]["pid"] == pid
                    && r["seats"].as_array().is_some_and(|seats| {
                        seats
                            .iter()
                            .any(|s| s["eof"] == true && s["seq"].as_u64().unwrap_or(0) < 3)
                    })
            });
            assert!(
                !exited && Instant::now() < until && !self.dir.join("error.json").exists(),
                "missing counter for host {pid} holder {i}, host recorded {}, relay recorded {}, ready {}, error {:?}, disconnect {:?}, last sample {last:?}",
                self.dir.join(format!("host-{pid}.json")).exists(),
                self.dir.join(format!("result-{i}.json")).exists(),
                self.dir.join(format!("ready-{i}.json")).exists(),
                self.read("error.json"), self.read(&format!("disconnected-{i}.json"))
            );
            std::thread::sleep(Duration::from_millis(80));
        }
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        // A failed assertion must also release the independent processes.
        let _ = fs::write(self.dir.join("abort"), []);
        // SIGKILL leaves the Unix socket behind. Remove only this run's
        // private endpoints, without recursively deleting any directory.
        #[cfg(target_os = "macos")]
        for i in (0..self.count()).chain([100]) {
            let path = PathBuf::from(format!("/tmp/bt291-{}-{i}", self.run));
            let _ = fs::remove_file(path.join("socket"));
            let _ = fs::remove_dir(path);
        }
    }
}

fn identity(v: &Value) -> ProcessId {
    serde_json::from_value(v.clone()).unwrap()
}

fn check_progress(before: &[Value], after: &[Value]) {
    assert_eq!(before.len(), after.len());
    for (a, b) in before.iter().zip(after) {
        assert_eq!(a["holder"], b["holder"]);
        assert_eq!(
            a["seats"].as_array().unwrap().len(),
            b["seats"].as_array().unwrap().len()
        );
        for (x, y) in a["seats"]
            .as_array()
            .unwrap()
            .iter()
            .zip(b["seats"].as_array().unwrap())
        {
            assert_eq!(x["shell"], y["shell"]);
            assert_eq!(x["birth"], y["birth"]);
            assert_eq!(x["counter"], y["counter"]);
            assert_eq!(y["gaps"], 0);
            assert!(identity(&y["counter"]).is_running());
            assert!(identity(&y["shell"]).is_running());
            assert!(
                x["seq"].as_u64().unwrap() < y["seq"].as_u64().unwrap(),
                "{x} -> {y}"
            );
        }
    }
}

fn stopped(rows: &[Value]) -> bool {
    rows.iter().all(|r| {
        !identity(&r["holder"]).is_running()
            && r["seats"].as_array().unwrap().iter().all(|s| {
                !identity(&s["shell"]).is_running() && !identity(&s["counter"]).is_running()
            })
    })
}

#[test]
fn comparison_fixed_entry() {
    for seats in [1, 3] {
        for by_seat in [true, false] {
            for images in ["host", "holder"] {
                let lab = Lab::new(by_seat, seats, images);
                let mut host = lab.launch();
                let pid = lab.world.wait_serving(OLD);
                let rows = lab.sample(pid, 0);
                let mut rss = 0;
                let mut handles = 0;
                let mut n = 0;
                for (i, r) in rows.iter().enumerate() {
                    let result = lab.read(&format!("result-{i}.json")).unwrap();
                    let ready = lab.read(&format!("ready-{i}.json")).unwrap();
                    let intent = lab.read(&format!("intent-{i}.json")).unwrap();
                    assert_eq!(intent["host"]["pid"], pid);
                    assert_eq!(result["started"], r["holder"]);
                    assert_eq!(ready["process"], r["holder"]);
                    assert_eq!(ready["console"], false);
                    assert_eq!(ready["digest"], intent["digest"]);
                    assert_ne!(ready["parent"], pid);
                    assert!(!identity(&result["mediator"]).is_running());
                    assert!(ready["exe"].as_str().unwrap().contains("holders"));
                    for seat in r["seats"].as_array().unwrap() {
                        assert_eq!(seat["shell_ready"], true);
                        assert_eq!(seat["gaps"], 0);
                        assert!(identity(&seat["counter"]).is_running());
                    }
                    assert_eq!(r["images"], images);
                    assert_eq!(r["image_replay"], true);
                    rss += r["rss"].as_u64().unwrap();
                    handles += r["handles"].as_u64().unwrap();
                    n += r["seats"].as_array().unwrap().len();
                }
                assert_eq!(n, seats);
                assert!(rss > 0 && handles > 0);
                let t = Instant::now();
                lab.world.pick("quit");
                wait_for(
                    "all PTYs and holders to exit",
                    Duration::from_secs(20),
                    || stopped(&rows),
                );
                let elapsed = t.elapsed().as_millis();
                assert_eq!(
                    host.exit_code(Duration::from_secs(20)),
                    Some(0),
                    "{}",
                    host.output()
                );
                for i in 0..rows.len() {
                    let receipt = lab.read(&format!("ended-{i}.json")).unwrap();
                    assert_eq!(receipt["reason"], "quit");
                    assert_eq!(receipt["drained"], true);
                }
                println!(
                    "BT291 {}",
                    json!({"by_seat":by_seat,"seats":seats,"images":images,"holders":rows.len(),"connections":rows.len(),"rss_bytes":rss,"handles":handles,"quit_ms":elapsed})
                );
            }
        }
    }
}

#[test]
fn comparison_one_holder_loss() {
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 3, "host");
        let mut host = lab.launch();
        let pid = lab.world.wait_serving(OLD);
        let rows = lab.sample(pid, 0);
        let target = identity(&rows[0]["holder"]);
        let image = browser_terminal::update::process::image_path(target.pid).unwrap();
        assert!(image
            .canonicalize()
            .unwrap()
            .starts_with(lab.world.install.canonicalize().unwrap().join("holders")));
        assert!(target.kill());
        wait_for("lost PTYs to disappear", Duration::from_secs(15), || {
            stopped(&rows[..1])
        });
        // A sample comes by way of the holder, its host and a file: on a busy
        // machine a new one can take longer than any fixed wait.
        wait_for("the survivors to advance", Duration::from_secs(10), || {
            rows.iter().enumerate().skip(1).all(|(i, old)| {
                let Some(now) = lab.read(&format!("link-{i}.json")) else {
                    return false;
                };
                let seq = |row: &Value, seat: usize| row["seats"][seat]["seq"].as_u64();
                let seats = old["seats"].as_array().unwrap().len();
                (0..seats).all(|seat| seq(&now, seat) > seq(old, seat))
            })
        });
        check_progress(&rows[1..], &lab.sample(pid, 1));
        assert_eq!(lab.world.who().unwrap().1, pid);
        let lost = rows[0]["seats"].as_array().unwrap().len();
        assert_eq!(lost, if by_seat { 1 } else { 3 });
        println!(
            "BT291 {}",
            json!({"by_seat":by_seat,"lost":lost,"continued":3-lost})
        );
        lab.world.pick("quit");
        assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0));
        wait_for("survivors to exit", Duration::from_secs(15), || {
            stopped(&rows)
        });
    }
}

#[test]
fn comparison_rebind_and_updates() {
    check_driver();
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 2, "holder");
        let mut initial = lab.launch();
        let pid = lab.world.wait_serving(OLD);
        let mut rows = lab.sample(pid, 0);
        // Disappear without asking any holder to stop. The subsequent
        // fixed entry must actually acquire the writer lock AND the port.
        assert!(identity(&rows[0]["host"]).kill());
        initial.child.wait().unwrap();
        while_absent(&lab, &rows);
        let _host = lab.launch();
        let mut previous = lab.world.wait_serving(OLD);
        assert_ne!(pid, previous);
        let now = lab.sample(previous, 0);
        check_progress(&rows, &now);
        rows = now;
        for (version, slot) in [("0.5.1", Slot::B), ("0.5.2", Slot::C)] {
            lab.world.releases.publish(version, Wrong::Nothing);
            let (code, answer) = lab.world.apply();
            assert_eq!(code, 202, "{answer}");
            let next = lab.world.wait_serving(version);
            assert_ne!(next, previous);
            assert_eq!(lab.world.selection().0, slot);
            let now = lab.sample(next, 0);
            check_progress(&rows, &now);
            rows = now;
            previous = next;
        }
        // A is free again. Exercise the actual operation Windows refuses
        // on an in-use executable, even when the third update is not run.
        let a = layout::product_path(&lab.world.install, Slot::A);
        if a.exists() {
            fs::remove_file(&a).unwrap();
        }
        fs::create_dir_all(a.parent().unwrap()).unwrap();
        place_product(&a, &versioned("0.5.3"));
        lab.world.pick("quit");
        wait_for(
            "the second successor and all holders to end",
            Duration::from_secs(20),
            || stopped(&rows) && lab.world.who().is_none(),
        );
        println!(
            "BT291 {}",
            json!({"by_seat":by_seat,"rebound":true,"commits":2,"reused":"a"})
        );
    }
}

#[test]
fn comparison_refuses_a_damaged_copy_before_start() {
    let lab = Lab::new(true, 1, "host");
    let source = layout::product_path(&lab.world.install, Slot::A);
    let digest = sha256_hex(&fs::read(source).unwrap());
    let copy = lab
        .world
        .install
        .join("holders")
        .join(digest)
        .join(layout::PRODUCT_FILE);
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fs::write(&copy, b"damaged").unwrap();
    let mut host = lab.launch();
    lab.world.wait_serving(OLD);
    assert_eq!(
        lab.read("error.json"),
        Some(json!("holder digest mismatch"))
    );
    assert_eq!(fs::read(copy).unwrap(), b"damaged");
    assert!(!lab.dir.join("intent-0.json").exists());
    lab.world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0));
}

#[test]
fn comparison_close_one_seat_during_output() {
    close_one(false);
}

#[cfg(windows)]
#[test]
fn comparison_close_one_seat_with_a_blocked_write() {
    close_one(true);
}

// Operator runs only. The observer runs outside the holder and has no
// control channel. Its observations never replace the original assertions.
#[cfg(windows)]
fn external_sample(lab: &Lab, phase: &str) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("spikes/291/seat-sample.ps1");
    let output = std::process::Command::new("pwsh.exe")
        .args(["-NoProfile", "-NonInteractive", "-File"])
        .arg(script)
        .arg(phase)
        .current_dir(&lab.dir)
        .output()
        .unwrap();
    if output.status.code() == Some(73) {
        println!("BT291_MISSING {}", json!({"run":lab.run,"phase":phase,"cause":"pss"}));
    }
    assert!(output.status.success(), "external sample failed: {phase}");
    let row: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(row["run"], lab.run);
    assert_eq!(row["phase"], phase);
    if lab.dir.join("handle-control").is_file() {
        println!("BT291_CONTROL {row}");
    } else {
        println!("BT291_SEAT {row}");
    }
}

fn close_one(blocked: bool) {
    check_driver();
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 2, "host");
        #[cfg(windows)]
        let observe = std::env::var("BT291_EXTERNAL").as_deref() == Ok("yes")
            && std::env::var("BT291_DISPOSABLE").as_deref() == Ok("yes");
        #[cfg(windows)]
        if observe {
            println!("BT291_MEASURE {}", json!({"run":lab.run,"by_seat":by_seat,"blocked":blocked}));
            fs::write(lab.dir.join("external-observation"), []).unwrap();
        }
        let mut host = lab.launch();
        #[cfg(windows)]
        if observe {
            for phase in ["base", "first"] {
                wait_for(phase, Duration::from_secs(45), || {
                    lab.dir.join(format!("waiting-{phase}")).is_file()
                });
                external_sample(&lab, phase);
                fs::write(lab.dir.join(format!("continue-{phase}")), []).unwrap();
            }
        }
        let pid = lab.world.wait_serving(OLD);
        let before = lab.sample(pid, 0);
        let ended = &before[0]["seats"][0];
        let unaffected = if by_seat {
            &before[1]["seats"][0]
        } else {
            &before[0]["seats"][1]
        };
        if blocked {
            fs::write(lab.dir.join("fill-first"), []).unwrap();
            wait_for(
                "one blocked write observed for at least 250ms",
                Duration::from_secs(15),
                || {
                    lab.read("link-0.json")
                        .is_some_and(|v| v["seats"][0]["writing_ms"].as_u64().unwrap_or(0) >= 250)
                },
            );
        }
        #[cfg(windows)]
        if observe {
            external_sample(&lab, "before");
        }
        fs::write(lab.dir.join("close-first"), []).unwrap();
        wait_for(
            "EOF and release of the first seat",
            Duration::from_secs(15),
            || lab.dir.join("closed.json").exists(),
        );
        let receipt = lab.read("closed.json").unwrap();
        assert_eq!(receipt["birth"], ended["birth"]);
        assert_eq!(receipt["eof"], true);
        assert_eq!(receipt["writing_ms"], 0);
        assert_eq!(receipt["gaps"], 0);
        assert!(!identity(&ended["shell"]).is_running());
        assert!(!identity(&ended["counter"]).is_running());
        #[cfg(windows)]
        assert_eq!(receipt["tail"], true, "missing final ConPTY bytes");
        wait_for(
            "the second counter to advance",
            Duration::from_secs(10),
            || {
                let Some(link) = lab.read(if by_seat {
                    "link-1.json"
                } else {
                    "link-0.json"
                }) else {
                    return false;
                };
                let second = &link["seats"][if by_seat { 0 } else { 1 }];
                second["birth"] == unaffected["birth"]
                    && second["counter"] == unaffected["counter"]
                    && second["gaps"] == 0
                    && second["seq"].as_u64() > unaffected["seq"].as_u64()
            },
        );
        #[cfg(windows)]
        if observe {
            std::thread::sleep(Duration::from_secs(1));
            external_sample(&lab, "after");
        }
        lab.world.pick("quit");
        assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0));
        wait_for("the rest to end", Duration::from_secs(20), || {
            stopped(&before)
        });
    }
}

#[cfg(windows)]
#[test]
#[ignore = "Windows final control only"]
fn comparison_final_cycles() {
    assert!(external_windows_trial());
    check_driver();
    let mode = std::env::var("BT291_CYCLE").unwrap();
    assert!(matches!(mode.as_str(), "output" | "blocked"));
    let lab = Lab::new(false, 2, "host");
    fs::write(lab.dir.join("handle-control"), &lab.run).unwrap();
    fs::write(lab.dir.join("cycle-mode"), &mode).unwrap();
    println!("BT291_CYCLE {}", json!({"run":lab.run,"mode":mode}));
    let mut host = lab.launch();
    for cycle in 1..=10 {
        for label in ["B", "F", "P", "A", "E"] {
            let phase = format!("cycle-{cycle}-{label}");
            wait_for(&phase, Duration::from_secs(45), || {
                lab.dir.join(format!("waiting-{phase}")).is_file()
            });
            external_sample(&lab, &phase);
            fs::write(lab.dir.join(format!("continue-{phase}")), []).unwrap();
        }
    }
    let holder = identity(&lab.read("ready-0.json").unwrap()["process"]);
    lab.world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0));
    wait_for("control holder exit", Duration::from_secs(20), || !holder.is_running());
    let end = lab.read("ended-0.json").unwrap();
    assert_eq!(end["reason"], "quit");
    assert_eq!(end["drained"], true);
}

// Triggered only after the actual host is gone. The next host has not
// even been launched yet. Both samples must come from the existing PTYs.
fn while_absent(lab: &Lab, rows: &[Value]) {
    assert!(!identity(&rows[0]["host"]).is_running());
    let first = away_sample(lab, 1);
    std::thread::sleep(Duration::from_millis(700));
    let second = away_sample(lab, 2);
    check_progress(&first, &second);
    println!("BT291_AWAY {}", json!({"first":first,"second":second}));
    assert!(lab.world.who().is_none());
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "uses the logged-in user's GUI launchd domain with a temporary, uniquely labelled job"]
fn comparison_launch_agent_group() {
    struct Agent(String);
    impl Drop for Agent {
        fn drop(&mut self) {
            let _ = Command::new("launchctl")
                .args(["bootout", &self.0])
                .output();
        }
    }
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 2, "host");
        let world = &lab.world;
        let name = format!("com.browser-terminal.comparison.{}", lab.run);
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        let file = lab.dir.join("agent.plist");
        let mut vars: BTreeMap<_, _> = world.env().into_iter().collect();
        vars.insert("BT_DEBUG_SUPERVISOR_RUN".into(), lab.run.clone());
        vars.insert(
            "BT_DEBUG_TRAY_PICKS".into(),
            world.picks().to_string_lossy().into_owned(),
        );
        vars.insert(
            "TMPDIR".into(),
            std::env::temp_dir().to_string_lossy().into_owned(),
        );
        let launch = json!({"Label":name,"RunAtLoad":true,"ProgramArguments":[world.install.join(CONSOLE_ENTRY),"--config",world.config],
            "WorkingDirectory":world.root,"EnvironmentVariables":vars});
        fs::write(&file, launch.to_string()).unwrap();
        assert!(Command::new("plutil")
            .args(["-convert", "xml1"])
            .arg(&file)
            .status()
            .unwrap()
            .success());
        let ran = Command::new("launchctl")
            .args(["bootstrap", &domain])
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "{}",
            String::from_utf8_lossy(&ran.stderr)
        );
        let agent = Agent(format!("{domain}/{name}"));
        let pid = world.wait_serving(OLD);
        let before = lab.sample(pid, 0);
        let process = identity(&before[0]["host"]);
        let group = unsafe { libc::getpgid(pid as i32) };
        assert_eq!(
            group, pid as i32,
            "only the dedicated group leader can be targeted"
        );
        assert!(group > 1 && group != unsafe { libc::getpgrp() } && process.is_running());
        for (i, r) in before.iter().enumerate() {
            let ready = lab.read(&format!("ready-{i}.json")).unwrap();
            assert_eq!(ready["process"], r["holder"]);
            assert_ne!(ready["group"], group);
        }
        assert_eq!(unsafe { libc::killpg(group, libc::SIGKILL) }, 0);
        wait_for(
            "launchd's test host to exit",
            Duration::from_secs(15),
            || !process.is_running(),
        );
        drop(agent);
        while_absent(&lab, &before);
        let mut after = lab.launch();
        check_progress(&before, &lab.sample(world.wait_serving(OLD), 0));
        world.pick("quit");
        assert_eq!(after.exit_code(Duration::from_secs(20)), Some(0));
        wait_for("agent holders", Duration::from_secs(15), || {
            stopped(&before)
        });
        println!(
            "BT291 {}",
            json!({"by_seat":by_seat,"launch_agent":true,"group_killed":true,"continued":2})
        );
    }
}

/// BT-008 FR-18.1. The test owns this *outer* Job. The PowerShell wrapper
/// waits at ReadLine until it has been assigned, before starting bt.
#[cfg(windows)]
#[test]
fn comparison_external_job_and_process_tree() {
    use browser_terminal::update::{job::OwnJob, verdict::JOB_KILL_ON_CLOSE};
    use std::os::windows::io::AsRawHandle;
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 2, "host");
        let w = &lab.world;
        let outer = OwnJob::create(JOB_KILL_ON_CLOSE).unwrap();
        let mut wrapper=Command::new("powershell.exe")
            .args(["-NoProfile","-NoLogo","-NonInteractive","-Command",
                "if ([Console]::ReadLine() -eq 'run') { & $env:BT_TEST_ENTRY --config $env:BT_TEST_CONFIG }"])
            .envs(w.env()).env("BT_DEBUG_SUPERVISOR_RUN",&lab.run)
            .env("BT_TEST_ENTRY",w.install.join(CONSOLE_ENTRY))
            .env("BT_TEST_CONFIG",&w.config)
            .stdin(Stdio::piped()).spawn().unwrap();
        outer.assign(wrapper.as_raw_handle()).unwrap();
        writeln!(wrapper.stdin.take().unwrap(), "run").unwrap();
        let pid = w.wait_serving(OLD);
        let before = lab.sample(pid, 0);
        let host = lab.read(&format!("host-{pid}.json")).unwrap();
        assert_eq!(host["ambient"]["in_job"], true);
        drop(outer);
        let _ = wrapper.wait();
        w.wait_nobody_answers();
        while_absent(&lab, &before);
        let mut next = lab.launch();
        let new_pid = w.wait_serving(OLD);
        let resumed = lab.sample(new_pid, 0);
        check_progress(&before, &resumed);
        let process = identity(&resumed[0]["host"]);
        assert!(process.is_running() && process.pid == new_pid);
        assert_eq!(
            browser_terminal::update::process::image_path(new_pid)
                .unwrap()
                .canonicalize()
                .unwrap(),
            layout::product_path(&w.install, Slot::A)
                .canonicalize()
                .unwrap()
        );
        let killed = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &new_pid.to_string()])
            .output()
            .unwrap();
        assert!(killed.status.success(), "{killed:?}");
        let _ = next.child.wait();
        assert!(!process.is_running());
        std::thread::sleep(Duration::from_millis(700));
        let mut final_host = lab.launch();
        check_progress(&resumed, &lab.sample(w.wait_serving(OLD), 0));
        w.pick("quit");
        assert_eq!(final_host.exit_code(Duration::from_secs(20)), Some(0));
        wait_for("all outside the test Job", Duration::from_secs(15), || {
            stopped(&resumed)
        });
        println!(
            "BT291 {}",
            json!({"by_seat":by_seat,"external_job":true,"ambient":host["ambient"],"tree":true})
        );
    }
}

#[test]
fn comparison_stop_start_and_quit_while_stopped() {
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 2, "host");
        let mut host = lab.launch();
        let pid = lab.world.wait_serving(OLD);
        let before = lab.sample(pid, 0);
        lab.world.pick("stop");
        lab.world.wait_nobody_answers();
        assert!(!lab.dir.join("quit").exists());
        let mid = away_sample(&lab, 1);
        std::thread::sleep(Duration::from_millis(700));
        check_progress(&mid, &away_sample(&lab, 2));
        lab.world.pick("start");
        assert_eq!(lab.world.wait_serving(OLD), pid);
        check_progress(&before, &lab.sample(pid, 0));
        lab.world.pick("stop");
        lab.world.wait_nobody_answers();
        lab.world.pick("quit");
        assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0));
        wait_for(
            "Quit from the paused tray to release every PTY",
            Duration::from_secs(12),
            || stopped(&before),
        );
        for i in 0..lab.count() {
            let end = lab.read(&format!("ended-{i}.json")).unwrap();
            assert_eq!(end["reason"], "quit");
            assert_eq!(end["drained"], true);
        }
    }
}

// Exercise the boundary before coordinator.shutdown() can start the
// final save. Delay the holders' first read until the writer is dead.
#[cfg(target_os = "macos")]
#[test]
fn comparison_quit_survives_loss_before_final_save() {
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 2, "host");
        fs::write(lab.dir.join("pause-before-save"), []).unwrap();
        let mut host = lab.launch();
        let pid = lab.world.wait_serving(OLD);
        let before = lab.sample(pid, 0);
        let writer = &before[0]["host"];
        assert!(!lab.dir.join("quit").exists());
        lab.world.pick("quit");
        wait_for(
            "host at final save boundary",
            Duration::from_secs(10),
            || lab.read("before-save").is_some() || !identity(writer).is_running(),
        );
        assert_eq!(lab.read("before-save").as_ref(), Some(writer));
        assert_eq!(lab.read("quit").as_ref(), Some(writer));
        assert!(identity(writer).kill());
        host.child.wait().unwrap();
        assert!(!identity(writer).is_running());
        for row in &before {
            assert!(identity(&row["holder"]).is_running());
        }
        fs::remove_file(lab.dir.join("pause-before-save")).unwrap();
        wait_for("read Quit after host loss", Duration::from_secs(15), || {
            stopped(&before)
        });
        assert_eq!(lab.read("quit").as_ref(), Some(writer));
        for i in 0..lab.count() {
            let end = lab.read(&format!("ended-{i}.json")).unwrap();
            assert_eq!(end["reason"], "quit");
            assert_eq!(end["drained"], true);
        }
        println!(
            "BT291_QUIT {}",
            json!({"by_seat":by_seat,"record_before_save":true,"host_gone_before_read":true,"drained":2})
        );
    }
}

#[cfg(target_os = "macos")]
#[path = "picture_test.rs"]
mod picture_test;

#[cfg(target_os = "macos")]
#[path = "reservations_test.rs"]
mod reservations_test;

fn away_sample(lab: &Lab, turn: usize) -> Vec<Value> {
    fs::write(lab.dir.join(format!("sample-{turn}")), []).unwrap();
    let mut out = Vec::new();
    for i in 0..lab.count() {
        let name = format!("away-{turn}-{i}.json");
        wait_for(
            "output evidence in the host's absence",
            Duration::from_secs(5),
            || lab.read(&name).is_some(),
        );
        out.push(lab.read(&name).unwrap());
    }
    out
}

// Measure a seat, then an entire in-process area. No host or IPC reader
// exists while the writers cross each boundary one byte at a time.
#[cfg(target_os = "macos")]
#[test]
fn comparison_away_memory_limits() {
    const S: u64 = 8 * 1024 * 1024;
    // (retained, oldest bytes lost from seat 0, seat just written)
    let stages = [
        (S - 1, 0, 0),
        (S, 0, 0),
        (S, 1, 0),
        (8 * S - 1, 1, 7),
        (8 * S, 1, 7),
        (8 * S, 2, 8),
        (8 * S, 3, 8),
        (8 * S, S + 1, 8),
    ];
    for extract in ["host", "holder"] {
        for by_seat in [true, false] {
            let seats = if by_seat { 1 } else { 9 };
            let lab = Lab::new(by_seat, seats, extract);
            fs::write(lab.dir.join("probe-pressure"), []).unwrap();
            let mut host = lab.launch();
            let pid = lab.world.wait_serving(OLD);
            let before = lab.sample(pid, 0);
            assert_eq!(before[0]["seats"].as_array().unwrap().len(), seats);
            assert!(identity(&before[0]["host"]).kill());
            host.child.wait().unwrap();
            assert!(lab.world.who().is_none());
            for (step, &(kept, lost, last)) in stages
                .iter()
                .take(if by_seat { 3 } else { stages.len() })
                .enumerate()
            {
                fs::write(lab.dir.join(format!("load-{step}")), []).unwrap();
                wait_for(
                    "memory sample without a host",
                    Duration::from_secs(20),
                    || {
                        lab.read("pressure.json")
                            .is_some_and(|v| v["read"].as_u64() >= Some(kept + lost))
                    },
                );
                let p = lab.read("pressure.json").unwrap();
                assert_eq!(p["read"], kept + lost);
                assert_eq!(p["pending"], kept);
                assert_eq!(p["lost"], lost);
                assert_eq!(
                    p["gap"],
                    if lost == 0 {
                        Value::Null
                    } else {
                        json!([0, lost])
                    }
                );
                if step == 7 {
                    // No further sample bytes on seat 0. It must be
                    // possible to report the loss before any next write.
                    assert_eq!(p["notice"], json!([0, S + 1]));
                    assert_eq!(p["seats"][0], 0);
                    assert!(p["oldest_correct"].is_null());
                } else {
                    assert_eq!(p["oldest_correct"], true);
                }
                assert_eq!(p["seats"][0], (kept + lost).min(S + 1) - lost);
                assert_eq!(
                    p["seats"][last].as_u64(),
                    Some(match step {
                        3 => S - 1,
                        4 => S,
                        5 => 1,
                        6 => 2,
                        7 => S,
                        _ => kept,
                    })
                );
                assert!(lab.world.who().is_none());
                println!(
                    "BT291_LIMIT {}",
                    json!({"extract":extract,"by_seat":by_seat,"step":step,"sample":p})
                );
            }
            let mut next = lab.launch();
            let now = lab.sample(lab.world.wait_serving(OLD), 0);
            check_progress(&before, &now);
            lab.world.pick("quit");
            assert_eq!(next.exit_code(Duration::from_secs(20)), Some(0));
            wait_for("limit workers", Duration::from_secs(20), || {
                stopped(&before)
            });
        }
    }
}

// The PTY is the measurement boundary. In particular, a ConPTY may
// consume OSC 1337 instead of forwarding it to either image extractor.
#[test]
fn comparison_platform_image_wire() {
    #[cfg(windows)]
    {
        let ver = Command::new("cmd.exe")
            .args(["/d", "/c", "ver"])
            .output()
            .unwrap();
        assert!(ver.status.success());
        println!(
            "BT291_WIRE_OS {}",
            String::from_utf8_lossy(&ver.stdout).trim()
        );
    }
    for by_seat in [true, false] {
        for extract in ["host", "holder"] {
            let lab = Lab::new(by_seat, 1, extract);
            let mark = |s: &str| fs::write(lab.dir.join(s), []).unwrap();
            mark("probe-wire");
            let mut host = lab.launch();
            let pid = lab.world.wait_serving(OLD);
            let before = lab.sample(pid, 0);
            mark("send-wire");
            wait_for(
                "inline image split at the source",
                Duration::from_secs(8),
                || lab.dir.join("wire-half").is_file(),
            );
            wait_for(
                "text before image reaches PTY reader",
                Duration::from_secs(8),
                || {
                    lab.read("link-0.json")
                        .is_some_and(|v| v["wire"]["started"] == true)
                },
            );
            // Let the renderer deliver the first half if it forwards partial OSCs.
            std::thread::sleep(Duration::from_millis(350));
            let mid = lab.read("link-0.json").unwrap();
            assert_ne!(mid["wire"]["complete"], true);
            #[cfg(target_os = "macos")]
            assert_eq!(mid["wire"]["osc_prefix"], true);
            assert!(identity(&before[0]["host"]).kill());
            host.child.wait().unwrap();
            assert!(lab.world.who().is_none());
            mark("finish-wire");
            wait_for(
                "text after image reaches the unattended PTY reader",
                Duration::from_secs(10),
                || lab.dir.join("wire-ended").is_file(),
            );
            assert!(lab.world.who().is_none());
            let mut next = lab.launch();
            let after = lab.sample(lab.world.wait_serving(OLD), 0);
            check_progress(&before, &after);
            let w = &after[0]["wire"];
            assert_eq!(w["complete"], true);
            assert_eq!(
                &w["extractor"],
                if extract == "holder" {
                    &after[0]["holder"]["pid"]
                } else {
                    &after[0]["host"]["pid"]
                }
            );
            assert_eq!(w["duplicate"], false);
            // A missing OSC is a negative transport measurement. A full
            // sequence that a decoder fails to extract is a test failure.
            if cfg!(target_os = "macos") || w["intact"] == true {
                assert_eq!(w["intact"], true);
                assert_eq!(w["pixels"], true);
                assert_eq!(w["references"], 1);
            }
            println!(
                "BT291_WIRE {}",
                json!({"os":std::env::consts::OS,"by_seat":by_seat,"extract":extract,
                "before":mid["wire"],"after":w})
            );
            lab.world.pick("quit");
            assert_eq!(next.exit_code(Duration::from_secs(20)), Some(0));
            wait_for("wire workers", Duration::from_secs(15), || stopped(&before));
        }
    }
}

// The portable transport probe must see the same workload as the macOS
// extraction tests, including both terminators and output without a host.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "extra control for the ConPTY measurement"
)]
fn comparison_large_image_wire() {
    const M: usize = 8 * 1024 * 1024;
    for (fault, text) in [
        ("host", 0),
        ("none", 0),
        ("holder", 0),
        ("host", 65537),
        ("host", M - 4096),
        ("host", M + 65537),
    ] {
        for by_seat in [true, false] {
            for extract in ["host", "holder"] {
                large_wire(fault, text, by_seat, extract, false);
            }
        }
    }
}

// One actual restart per placement and layout. Compare five cuts on the
// same renderer sample, so a change in ConPTY framing cannot bias a pair.
#[test]
fn comparison_renderer_cuts() {
    for by_seat in [true, false] {
        for extract in ["host", "holder"] {
            large_wire("host", 0, by_seat, extract, true);
        }
    }
}

fn large_wire(fault: &str, text: usize, by_seat: bool, extract: &str, screen: bool) {
    let lab = Lab::new(by_seat, 2, extract);
    let mark = |s: &str| fs::write(lab.dir.join(s), []).unwrap();
    mark("probe-wire");
    if screen {
        mark("probe-screen");
    }
    fs::write(lab.dir.join("probe-large"), text.to_string()).unwrap();
    let mut host = lab.launch();
    let pid = lab.world.wait_serving(OLD);
    let before = lab.sample(pid, 0);
    mark("send-wire");
    wait_for(
        "large image split at source",
        Duration::from_secs(20),
        || lab.dir.join("wire-half").is_file(),
    );
    wait_for("first printable sentinel", Duration::from_secs(10), || {
        lab.read("link-0.json")
            .is_some_and(|r| r["wire"]["started"] == true)
    });
    std::thread::sleep(Duration::from_millis(600));
    let mid = lab.read("link-0.json").unwrap();
    let p = &mid["wire"];
    assert_eq!(p["large"], true);
    assert_eq!(p["complete"], false);
    if cfg!(target_os = "macos") {
        assert_eq!(p["prefix"], true);
        assert_eq!(p["references"], 1);
    }
    let mut final_sample = Value::Null;
    if fault == "holder" {
        let target = identity(&before[0]["holder"]);
        let exe = browser_terminal::update::process::image_path(target.pid).unwrap();
        assert!(exe
            .canonicalize()
            .unwrap()
            .starts_with(lab.world.install.canonicalize().unwrap().join("holders")));
        assert!(target.kill());
        wait_for("holder and its children", Duration::from_secs(25), || {
            stopped(&before[..1])
        });
        wait_for("lost wire signalled", Duration::from_secs(10), || {
            lab.read("disconnected-0.json").is_some()
        });
        assert_eq!(lab.world.who().unwrap().1, pid);
        check_progress(&before[1..], &lab.sample(pid, 1));
    } else {
        if fault == "host" {
            assert!(identity(&before[0]["host"]).kill());
            host.child.wait().unwrap();
            assert!(lab.world.who().is_none());
        }
        mark("finish-wire");
        wait_for("end of real PTY output", Duration::from_secs(60), || {
            lab.dir.join("wire-ended").is_file()
        });
        if fault == "host" {
            assert!(lab.world.who().is_none());
            host = lab.launch();
        }
        let owner = lab.world.wait_serving(OLD);
        wait_for("completed extraction", Duration::from_secs(25), || {
            assert!(
                lab.read("disconnected-0.json").is_none(),
                "image transport disconnected: {:?}",
                lab.read("disconnected-0.json")
            );
            lab.read("link-0.json").is_some_and(|r| {
                r["host"]["pid"] == owner
                    && r["wire"]["complete"] == true
                    && r["seats"][0]["seq"].as_u64() > before[0]["seats"][0]["seq"].as_u64()
            })
        });
        let after = lab.sample(owner, 0);
        check_progress(&before, &after);
        let w = &after[0]["wire"];
        assert_eq!(
            &w["extractor"],
            if extract == "holder" {
                &after[0]["holder"]["pid"]
            } else {
                &after[0]["host"]["pid"]
            }
        );
        if screen {
            assert_eq!(w["pixels"], true);
            assert_eq!(w["references"], 3);
            let report = &w["screen"];
            for case in ["image", "reference", "csi", "utf8", "text"] {
                let cut = &report[case];
                assert_eq!(cut["measured"], true, "{case} {report}");
                assert_eq!(cut["remaining"], 0);
                assert_eq!(cut["last"], if extract == "host" { 2 } else { 3 });
                assert!(cut["view_equal"].is_boolean());
                assert!(cut["cursor_equal"].is_boolean());
                assert!(cut["modes_equal"].is_boolean());
                if cfg!(target_os = "macos") {
                    assert_eq!(cut["view_equal"], true);
                    assert_eq!(cut["cursor_equal"], true);
                    assert_eq!(cut["modes_equal"], matches!(case, "image" | "reference"));
                }
            }
            assert_eq!(report["utf8"]["skipped"], 2);
            assert_eq!(report["text"]["skipped"], 0);
        } else if cfg!(target_os = "macos") {
            assert_eq!(w["intact"], true);
        }
        if w["images_intact"] == true || w["intact"] == true {
            assert_eq!(w["pixels"], true);
            assert_eq!(w["references"], 3);
        }
        assert_eq!(w["duplicate"], false);
        final_sample = w.clone();
    }
    println!(
        "{} {}",
        if screen {
            "BT291_RENDER"
        } else {
            "BT291_LARGE"
        },
        json!({"os":std::env::consts::OS,"by_seat":by_seat,"extract":extract,
        "fault":fault,"text":text,"before":p,"after":final_sample})
    );
    lab.world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(25)), Some(0));
    wait_for("large wire workers", Duration::from_secs(20), || {
        stopped(&before)
    });
}

#[path = "observed_test.rs"]
mod observed_test;
#[path = "picture_input.rs"]
#[cfg_attr(windows, allow(dead_code))]
mod picture_input;

#[cfg(target_os = "macos")]
#[path = "confirm_test.rs"]
mod confirm_test;

#[path = "../../tests/support/query.rs"]
mod query;

use browser_terminal::supervisor::holder::{transport, Status};

// A failing assertion must not strand an independent holder.
struct Cleanup<'a>(&'a Status);
impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        self.0.holder.kill();
        self.0.shell.kill();
        #[cfg(target_os = "macos")]
        if let Ok(id) = self.0.birth.parse() {
            use browser_terminal::supervisor::holder::transport;
            transport::cleanup(transport::Endpoint::Seat(id));
            transport::cleanup(transport::Endpoint::Output(id));
        }
    }
}

// #330: the real entry and update pipeline drive the product controller.
// The comparison plan itself must never supply a replacement PTY.
#[test]
fn product_holder_survives_host_loss_and_two_committed_updates() {
    let lab = Lab::new(true, 1, "holder");
    fs::write(lab.dir.join("product-holder"), []).unwrap();
    let sample = |version| {
        let pid = lab.world.wait_serving(version);
        let v = lab.read(&format!("seat-{pid}.json")).unwrap_or_else(|| {
            panic!("host {pid} failed to attach: {:?}", lab.read("error.json"))
        });
        let seat: Status = serde_json::from_value(v).unwrap();
        assert!(seat.holder.is_running() && seat.shell.is_running() && !seat.exited);
        (pid, seat)
    };
    let mut initial = lab.launch();
    let (pid, first) = sample(OLD);
    let _cleanup = Cleanup(&first);
    let targets = json!([query::target("a1000001", &first)]);
    fs::write(lab.dir.join("targets.json"), targets.to_string()).unwrap();
    let original = (&first.birth, first.holder, first.shell);
    let host = ProcessId {
        pid,
        created: browser_terminal::update::process::created_at(pid).unwrap(),
    };
    assert!(host.kill());
    initial.child.wait().unwrap();
    let _second = lab.launch();
    let (mut last_pid, mut previous) = sample(OLD);
    assert_ne!(last_pid, pid);
    assert_eq!(original, (&previous.birth, previous.holder, previous.shell));
    assert!(previous.bytes > first.bytes);

    // A candidate with an unreadable recovery version must never get
    // Ready, even though the incumbent can still operate the same seat.
    let generation = || lab.read("pty-supervisor/a1000001/generation").unwrap();
    let before_refusal = generation();
    let mut incompatible = targets.clone();
    incompatible[0]["record"]["version"] = json!(99);
    fs::write(lab.dir.join("targets.json"), incompatible.to_string()).unwrap();
    lab.world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = lab.world.apply();
    assert_eq!(code, 202, "{answer}");
    wait_for("incompatible candidate refused", Duration::from_secs(60), || {
        lab.world.trial_log().contains("unknown recovery version")
            && lab.world.who() == Some((OLD.to_string(), last_pid))
    });
    assert_eq!(lab.world.selection(), (Slot::A, None));
    assert_ne!(generation(), before_refusal, "old writer did not reacquire");
    let (_, resumed) = sample(OLD);
    assert_eq!(original, (&resumed.birth, resumed.holder, resumed.shell));
    assert!(resumed.bytes > previous.bytes);
    previous = resumed;
    fs::write(lab.dir.join("targets.json"), targets.to_string()).unwrap();
    for (version, slot) in [("0.5.1", Slot::B), ("0.5.2", Slot::C)] {
        lab.world.releases.publish(version, Wrong::Nothing);
        let (code, answer) = lab.world.apply();
        assert_eq!(code, 202, "{answer}");
        let (next, seat) = sample(version);
        assert_eq!(generation()["host"]["pid"], next);
        assert_eq!(lab.read(&format!("detached-{last_pid}.json")), Some(json!(first.birth)));
        assert_eq!(lab.world.selection().0, slot);
        assert_ne!(next, last_pid);
        assert_eq!(original, (&seat.birth, seat.holder, seat.shell));
        assert!(seat.bytes > previous.bytes);
        previous = seat;
        last_pid = next;
    }
    let slot = layout::product_path(&lab.world.install, Slot::A);
    if slot.exists() {
        fs::remove_file(&slot).unwrap();
    }
    fs::create_dir_all(slot.parent().unwrap()).unwrap();
    place_product(&slot, &versioned("0.5.3"));
    assert!(first.holder.is_running() && first.shell.is_running());
    lab.world.pick("quit");
    wait_for("holder and shell to drain and quit", Duration::from_secs(30), || {
        lab.world.who().is_none() && !first.holder.is_running() && !first.shell.is_running()
            && !lab.dir.join("pty-supervisor").exists()
    });
    assert_eq!(fs::read_dir(lab.world.install.join("holders")).unwrap().count(), 0);
}

// The writer lock without the seats is a hold (BT-001 FR-17): the page and
// its list answer, but there is no session, no update and no shell. Quit
// must leave the seat to a later host. Returns once that process is gone.
// `started`: the entry this test started, which it has to reap itself.
fn assert_held_then_quit(lab: &Lab, started: Option<&mut Host>, version: &str, seat: &Status) {
    let pid = lab.world.wait_serving(version);
    let host = ProcessId {
        pid,
        created: browser_terminal::update::process::created_at(pid).unwrap(),
    };
    let reply = lab.world.post("/api/sessions", json!({}));
    assert_eq!(
        reply.status, 503,
        "service opened without the seat: {:?}", lab.read("error.json")
    );
    assert_eq!(lab.world.post("/update/apply", json!({})).status, 503);
    assert!(lab.read(&format!("seat-{pid}.json")).is_none());
    assert!(lab.read("error.json").is_some());
    assert_eq!(lab.world.shell_starts(), 0);
    lab.world.pick("quit");
    if let Some(started) = started {
        assert_eq!(started.exit_code(Duration::from_secs(30)), Some(0), "{}", started.output());
    }
    wait_for("the held host to end", Duration::from_secs(30), || !host.is_running());
    // A new process reads the picks from the start of the file.
    fs::remove_file(lab.world.picks()).unwrap();
    assert_eq!(lab.read("pty-supervisor/a1000001/generation"), Some(Value::Null));
    assert!(seat.holder.is_running() && seat.shell.is_running());
}

// The refusal comes after the predecessor has left. The confirmed version
// is started again by the candidate, as an ordinary start (BT-002 FR-31),
// and has to reacquire the seat before it may serve (FR-47).
#[test]
fn product_holder_rollback_after_predecessor_exit_holds_until_reacquired() {
    let lab = Lab::new(true, 1, "holder");
    fs::write(lab.dir.join("product-holder"), []).unwrap();
    let mut initial = lab.launch();
    let pid = lab.world.wait_serving(OLD);
    let first: Status =
        serde_json::from_value(lab.read(&format!("seat-{pid}.json")).unwrap()).unwrap();
    let _cleanup = Cleanup(&first);
    let targets = json!([query::target("a1000001", &first)]);
    let path = lab.dir.join("targets.json");
    fs::write(&path, targets.to_string()).unwrap();
    lab.world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = lab.world.apply();
    assert_eq!(code, 202, "{answer}");
    // The candidate has passed its first check. It looks again only once
    // the predecessor is gone, right before Commit.
    wait_for("candidate on trial", Duration::from_secs(60), || {
        lab.world.trial_log().contains("on trial as")
    });
    let mut incompatible = targets.clone();
    incompatible[0]["record"]["version"] = json!(99);
    fs::write(&path, incompatible.to_string()).unwrap();
    assert_eq!(initial.exit_code(Duration::from_secs(60)), Some(0));
    wait_for("the confirmed version to come back", Duration::from_secs(60), || {
        lab.world.trial_log().contains("the confirmed version answers again")
    });
    assert!(lab.world.trial_log().contains("changed inventory"), "{}", lab.world.trial_log());
    assert_eq!(lab.world.selection(), (Slot::A, None), "unsafe Commit");
    assert_held_then_quit(&lab, None, OLD, &first);

    fs::write(&path, targets.to_string()).unwrap();
    let _recovered = lab.launch();
    let next = lab.world.wait_serving(OLD);
    let same_seat = || {
        let seat: Status =
            serde_json::from_value(lab.read(&format!("seat-{next}.json")).unwrap()).unwrap();
        assert_eq!((&first.birth, first.shell, first.holder),
                   (&seat.birth, seat.shell, seat.holder));
        assert_eq!(lab.read("pty-supervisor/a1000001/generation").unwrap()["host"]["pid"], next);
    };
    same_seat();
    // The tray's Stop and Start keep the owner; that is not a takeover.
    lab.world.pick("stop");
    lab.world.wait_nobody_answers();
    fs::remove_file(lab.dir.join(format!("seat-{next}.json"))).unwrap();
    lab.world.pick("start");
    assert_eq!(lab.world.wait_serving(OLD), next);
    same_seat();
    assert_eq!(lab.world.post("/api/sessions", json!({})).status, 200);
    lab.world.pick("quit");
    wait_for("recovered seat to stop", Duration::from_secs(30), || {
        !first.holder.is_running() && !first.shell.is_running()
    });
}

// A successful read-only trial is not authority to adopt a different
// inventory. Commit stands even when the new host cannot serve.
#[test]
fn product_holder_changed_after_commit_keeps_service_closed() {
    let lab = Lab::new(true, 1, "holder");
    fs::write(lab.dir.join("product-holder"), []).unwrap();
    let gate = lab.world.root.join("wait after commit");
    fs::write(&gate, []).unwrap();
    let mut initial = lab.world.start_host(&[
        ("BT_DEBUG_SUPERVISOR_RUN", &lab.run),
        ("BT_DEBUG_UPDATE_WAIT_AFTER_COMMIT", gate.to_str().unwrap()),
    ]);
    let pid = lab.world.wait_serving(OLD);
    let first: Status =
        serde_json::from_value(lab.read(&format!("seat-{pid}.json")).unwrap()).unwrap();
    let _cleanup = Cleanup(&first);
    let targets = json!([query::target("a1000001", &first)]);
    let path = lab.dir.join("targets.json");
    fs::write(&path, targets.to_string()).unwrap();
    lab.world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = lab.world.apply();
    assert_eq!(code, 202, "{answer}");
    assert_eq!(initial.exit_code(Duration::from_secs(60)), Some(0));
    wait_for("candidate after Commit", Duration::from_secs(30), || {
        lab.world.trial_log().contains("waiting after commit")
    });
    let generation = || lab.read("pty-supervisor/a1000001/generation");
    assert_eq!(generation(), Some(Value::Null));
    let mut changed = targets.clone();
    changed[0]["expected"]["assignment"] = json!("replacement");
    changed[0]["record"]["seat"]["assignment"] = json!("replacement");
    fs::write(&path, changed.to_string()).unwrap();
    fs::remove_file(gate).unwrap();
    wait_for("takeover refused", Duration::from_secs(30), || {
        lab.world.trial_log().contains("holder takeover failed") && lab.world.who().is_none()
    });
    assert_eq!(generation(), Some(Value::Null));
    assert_eq!(lab.world.selection(), (Slot::B, Some(Slot::A)));
    assert!(first.holder.is_running() && first.shell.is_running());
    assert_eq!(lab.world.shell_starts(), 0);
    // Nor does an ordinary restart of the committed version open service
    // while the seat cannot be verified.
    let mut incompatible = targets.clone();
    incompatible[0]["record"]["version"] = json!(99);
    fs::write(&path, incompatible.to_string()).unwrap();
    let mut held = lab.launch();
    assert_held_then_quit(&lab, Some(&mut held), "0.5.1", &first);
    assert_eq!(lab.world.selection(), (Slot::B, Some(Slot::A)));
    fs::write(path, targets.to_string()).unwrap();
    let _recovered = lab.launch();
    let next = lab.world.wait_serving("0.5.1");
    let restored: Status =
        serde_json::from_value(lab.read(&format!("seat-{next}.json")).unwrap()).unwrap();
    assert_eq!((&first.birth, first.shell, first.holder),
               (&restored.birth, restored.shell, restored.holder));
    lab.world.pick("quit");
    wait_for("recovered seat to stop", Duration::from_secs(30), || {
        !first.holder.is_running() && !first.shell.is_running()
    });
}

/// Issue #400: the server serves again after an update that was not applied,
/// and is stopped then. The port and the open connections go at once, also
/// those of the handover, and the terminals stay.
#[test]
fn product_holder_stop_after_an_update_that_was_not_applied() {
    let world = World::new();
    let picks = world.picks();
    let (host, before) = world.host_with_two_tabs(&[
        ("BT_DEBUG_KEEP_TERMINALS", "1"),
        ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap()),
        ("BT_DEBUG_UPDATE_DIE_AT", "candidate:ready"),
    ]);
    let open = || {
        let mut browser = TcpStream::connect(world.address()).unwrap();
        browser.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        write!(browser, "GET /version HTTP/1.1\r\nHost: {}\r\n\r\n", world.address()).unwrap();
        assert!(browser.read(&mut [0; 4096]).unwrap() > 0);
        browser
    };
    let ends = |mut browser: TcpStream| while browser.read(&mut [0; 4096]).expect("it is still open") > 0 {};
    // (A test that fails leaves nothing running either.)
    struct Ends(Vec<PathBuf>);
    impl Drop for Ends {
        fn drop(&mut self) {
            for startup in &self.0 {
                let startup = fs::read(startup).unwrap_or_default();
                let startup = serde_json::from_slice::<Value>(&startup).unwrap_or_default();
                if let Ok(holder) = serde_json::from_value::<ProcessId>(startup["process"].clone()) {
                    holder.kill();
                }
            }
        }
    }
    let seats = world.config_dir.join("pty-supervisor");
    let _ends = Ends(before.iter().map(|tab| seats.join(&tab.0).join("startup")).collect());
    let first = open();
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    wait_for("the old version to resume", Duration::from_secs(90), || {
        host.output().contains("update: service resumed as")
    });
    ends(first);
    world.wait_serving(OLD);
    let second = open();
    let from = Instant::now();
    world.pick("stop");
    wait_for("the stop", Duration::from_secs(30), || host.output().contains("the tray stays"));
    assert!(from.elapsed() < Duration::from_secs(5), "{:?}", from.elapsed());
    ends(second);
    world.pick("start");
    world.wait_serving(OLD);
    let after = world.sessions();
    assert_eq!(after, before);
    let mut host = host;
    world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
}

fn restart_command(lab: &Lab) -> (String, i32) {
    let out = Command::new(lab.world.install.join(CONSOLE_ENTRY))
        .args(["restart", "--config"])
        .arg(&lab.world.config)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).concat();
    (text, out.status.code().unwrap())
}

// BT-006 AC-33, BT-004 FR-28. Only the host is replaced: the same version,
// the same selection, the same seat, and no request to end it.
#[test]
fn product_holder_explicit_restart_replaces_only_the_host() {
    let lab = Lab::new(true, 1, "holder");
    fs::write(lab.dir.join("product-holder"), []).unwrap();
    let sample = || -> (u32, Status) {
        let pid = lab.world.wait_serving(OLD);
        let v = lab.read(&format!("seat-{pid}.json")).unwrap_or_else(|| panic!("host {pid} failed to attach: {:?}", lab.read("error.json")));
        (pid, serde_json::from_value(v).unwrap())
    };
    let mut initial = lab.launch();
    let (pid, first) = sample();
    let _cleanup = Cleanup(&first);
    let targets = json!([query::target("a1000001", &first)]);
    fs::write(lab.dir.join("targets.json"), targets.to_string()).unwrap();
    // A tab of the page, which is not a kept seat here: it comes back.
    assert_eq!(lab.world.post("/api/sessions", json!({ "name": "tab" })).status, 200);
    let selection = lab.world.selection();

    // Nobody but who has the token.
    let refused = local::request(&lab.world.address(), "POST", "/restart", "wrong", Some(b"{}"), Duration::from_secs(5)).unwrap();
    assert_eq!(refused.status, 401);

    // Nor is a server that refuses the token one that does not run.
    let config = fs::read_to_string(&lab.world.config).unwrap();
    fs::write(&lab.world.config, config.replace(&lab.world.token, "another-token-0123456789abcdef")).unwrap();
    let (said, code) = restart_command(&lab);
    assert!(code == 1 && said.contains("does not accept the token"), "{said}");
    // A successor that could not serve says why, and this host goes on.
    fs::write(&lab.world.config, "port = 'none'").unwrap();
    assert_eq!(lab.world.post("/restart", json!({})).status, 202);
    wait_for("the reason", Duration::from_secs(60), || {
        let reply = lab.world.request("GET", "/restart", None).ok();
        reply.and_then(|r| r.json()).is_some_and(|v| v["error"].as_str().is_some_and(|why| why.contains("the successor cannot take over: the config")))
    });
    assert_eq!(lab.world.wait_serving(OLD), pid);
    fs::write(&lab.world.config, config).unwrap();

    let (said, code) = restart_command(&lab);
    assert_eq!(code, 0, "{said}\n{}", initial.output());
    let (next, seat) = sample();
    assert_ne!(next, pid);
    assert!(said.contains(&format!("PID {pid} has handed over to PID {next}")), "{said}");
    assert_eq!((&first.birth, first.holder, first.shell), (&seat.birth, seat.holder, seat.shell));
    assert!(seat.bytes > first.bytes && !seat.exited);
    assert_eq!(initial.exit_code(Duration::from_secs(30)), Some(0), "{}", initial.output());
    assert_eq!(lab.world.selection(), selection);
    assert_eq!(lab.read("pty-supervisor/a1000001/generation").unwrap()["host"]["pid"], next);
    assert_eq!(lab.read(&format!("detached-{pid}.json")), Some(json!(first.birth)));
    assert_eq!(lab.world.sessions().len(), 1);
    // The next one is the host of the install, with nothing left over.
    assert_eq!(lab.world.get("/update/status").json().unwrap()["host"], true);
    for left in ["restart.json", "restart.ready.json", "restart.quit.json", "restart.spec.json"] {
        assert!(!lab.world.install.join("update").join(left).exists(), "{left}");
    }

    // And once more, from a host that came by a restart.
    let (said, code) = restart_command(&lab);
    assert_eq!(code, 0, "{said}");
    let (last, seat) = sample();
    assert!(last != next && last != pid && seat.shell == first.shell && first.shell.is_running());
    lab.world.pick("quit");
    wait_for("holder and shell to quit", Duration::from_secs(30), || lab.world.who().is_none() && !first.holder.is_running() && !first.shell.is_running());
}

// A successor that ends before its word: the host stays, with its seat.
#[test]
fn product_holder_failed_restart_keeps_the_host_and_the_seat() {
    let lab = Lab::new(true, 1, "holder");
    fs::write(lab.dir.join("product-holder"), []).unwrap();
    let _initial = lab.world.start_host(&[
        ("BT_DEBUG_SUPERVISOR_RUN", &lab.run),
        ("BT_DEBUG_TRAY_PICKS", lab.world.picks().to_str().unwrap()),
        ("BT_DEBUG_UPDATE_DIE_AT", "successor:before-ready"),
    ]);
    let pid = lab.world.wait_serving(OLD);
    let first: Status = serde_json::from_value(lab.read(&format!("seat-{pid}.json")).unwrap()).unwrap();
    let _cleanup = Cleanup(&first);
    let targets = json!([query::target("a1000001", &first)]);
    fs::write(lab.dir.join("targets.json"), targets.to_string()).unwrap();
    let (said, code) = restart_command(&lab);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("NOT restarted: the successor ended before it could take over") && said.contains(&format!("goes on as before (PID {pid})")), "{said}");
    assert_eq!(lab.world.wait_serving(OLD), pid);
    assert_eq!(lab.world.post("/api/sessions", json!({})).status, 200);
    assert!(first.holder.is_running() && first.shell.is_running());
    assert_eq!(lab.read("pty-supervisor/a1000001/generation").unwrap()["host"]["pid"], pid);
    lab.world.pick("quit");
    wait_for("holder and shell to quit", Duration::from_secs(30), || lab.world.who().is_none() && !first.holder.is_running() && !first.shell.is_running());
}

// BT-005 FR-19 to 21: whoever ends everything while the host hands over is
// heard, by the one that has the seats next.
#[cfg(unix)]
#[test]
fn product_holder_quit_during_a_restart_ends_the_seat_too() {
    quit_during_a_restart(false);
}

// `pkill` asks every process of that name: the successor is one too.
#[cfg(unix)]
#[test]
fn product_holder_quit_that_reaches_the_successor_ends_the_seat_too() {
    quit_during_a_restart(true);
}

#[cfg(unix)]
fn quit_during_a_restart(successor: bool) {
    let lab = Lab::new(true, 1, "holder");
    fs::write(lab.dir.join("product-holder"), []).unwrap();
    let mut initial = lab.launch();
    let pid = lab.world.wait_serving(OLD);
    let first: Status = serde_json::from_value(lab.read(&format!("seat-{pid}.json")).unwrap()).unwrap();
    let _cleanup = Cleanup(&first);
    fs::write(lab.dir.join("targets.json"), json!([query::target("a1000001", &first)]).to_string()).unwrap();
    let update = lab.world.install.join("update");
    let (address, order) = (lab.world.address(), update.join("restart.json"));
    let reply = local::request(&address, "POST", "/restart", &lab.world.token, Some(b"{}"), Duration::from_secs(60)).unwrap();
    assert_eq!(reply.status, 202);
    let deadline = Instant::now() + Duration::from_secs(20);
    // The successor's word goes when the predecessor has read it.
    let asked = loop {
        assert!(Instant::now() < deadline, "{}", initial.output());
        if !successor && order.exists() {
            break pid as i32;
        }
        let word = fs::read(update.join("restart.ready.json")).ok().and_then(|word| serde_json::from_slice::<Value>(&word).ok());
        if let Some(word) = word {
            break word["process"]["pid"].as_i64().unwrap() as i32;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    // SAFETY: the host that this test started, or the one that it started.
    assert_eq!(unsafe { libc::kill(asked, libc::SIGTERM) }, 0);
    assert_eq!(initial.exit_code(Duration::from_secs(30)), Some(0), "{}", initial.output());
    wait_for("holder and shell to quit", Duration::from_secs(30), || lab.world.who().is_none() && !first.holder.is_running() && !first.shell.is_running());
    wait_for("the notes to go", Duration::from_secs(10), || !order.exists() && !update.join("restart.quit.json").exists());
}

// Stands in for a holder built from another version: a process of its own
// for the candidate, at the end of the real channel. As the product's holder
// does, it hangs up on a request in a protocol that it does not speak.
struct OtherHolder {
    status: Status,
    speaks: Arc<AtomicUsize>,
    asked: Arc<Mutex<Vec<(u64, Value)>>>,
    serving: Option<std::thread::JoinHandle<()>>,
}
impl OtherHolder {
    fn endpoint(&self) -> transport::Endpoint {
        transport::Endpoint::Seat(self.status.birth.parse().unwrap())
    }
    fn start(lab: &Lab, common: u64) -> Self {
        use transport::{serve, Endpoint};
        const VERSION: &str = "0.4.0";
        let me = ProcessId::current();
        let birth = uuid::Uuid::new_v4();
        let area = lab.dir.canonicalize().unwrap();
        let dir = area.join("pty-supervisor").join("a1000001");
        fs::create_dir_all(&dir).unwrap();
        let save = |name: &str, v: Value| fs::write(dir.join(name), v.to_string()).unwrap();
        save("intent", json!({
            "area":area,"seat":"a1000001","birth":birth,"host":me,"slot":"a",
            "launcher":null,"digest":"0".repeat(64),"version":VERSION,"protocol":common,"args":[],
            "boot":browser_terminal::supervisor::identity::boot().unwrap()
        }));
        save("result", json!({"mediator":me,"started":me,"error":null}));
        save("secret", json!("secret"));
        let status = Status { holder: me, shell: me, birth: birth.to_string(), bytes: 0, ready: None, exited: false };
        fs::write(lab.dir.join("targets.json"), json!([query::target("a1000001", &status)]).to_string()).unwrap();
        fs::write(lab.dir.join("product-holder"), []).unwrap();
        let speaks = Arc::new(AtomicUsize::new(0));
        let asked: Arc<Mutex<Vec<(u64, Value)>>> = Arc::default();
        let (spoken, log) = (speaks.clone(), asked.clone());
        let serving = std::thread::spawn(move || {
            serve(Endpoint::Seat(birth), |link, _| {
                let mut size = [0; 4];
                if link.read_exact(&mut size).is_err() {
                    return false;
                }
                let mut data = vec![0; u32::from_le_bytes(size) as usize];
                if data.is_empty() {
                    return true;
                }
                link.read_exact(&mut data).unwrap();
                let request: Value = serde_json::from_slice(&data).unwrap();
                let protocol = request["protocol"].as_u64().unwrap();
                log.lock().unwrap().push((protocol, request["action"].clone()));
                if protocol != spoken.load(Ordering::SeqCst) as u64 {
                    return false;
                }
                let answer = json!({
                    "nonce":request["generation"]["nonce"],"holder":me,"birth":birth,
                    "protocol":protocol,"version":VERSION,"raw":0
                })
                .to_string();
                link.write_all(&(answer.len() as u32).to_le_bytes()).unwrap();
                link.write_all(answer.as_bytes()).unwrap();
                let _ = link.read_exact(&mut [0]);
                false
            })
            .unwrap();
        });
        let holder = Self { status, speaks, asked, serving: Some(serving) };
        // An unfinished message: it is there, and has noted nothing.
        wait_for("the other holder", Duration::from_secs(10), || {
            transport::connect(holder.endpoint(), me.pid).is_ok()
        });
        holder
    }
    fn speak(&self, protocol: u64) {
        self.speaks.store(protocol as usize, Ordering::SeqCst);
        self.asked.lock().unwrap().clear();
    }
    /// Requests reached it, all of the candidate's version, and none of them
    /// takes, ends or consumes anything (AC-13).
    fn assert_only_queried(&self, common: u64) {
        let asked = self.asked.lock().unwrap();
        assert!(!asked.is_empty(), "never asked");
        for (protocol, action) in asked.iter() {
            assert_eq!((*protocol, action), (common, &json!({"Query":{"seat":"a1000001"}})));
        }
    }
}
impl Drop for OtherHolder {
    fn drop(&mut self) {
        // An empty message ends the server.
        let until = Instant::now() + Duration::from_secs(10);
        while self.serving.as_ref().is_some_and(|s| !s.is_finished()) && Instant::now() < until {
            if let Ok(mut link) = transport::connect(self.endpoint(), std::process::id()) {
                // Closed at once, it could pass for a peer that has gone.
                let _ = link.write_all(&[0; 4]);
                let _ = link.read_exact(&mut [0]);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        #[cfg(target_os = "macos")]
        transport::cleanup(self.endpoint());
    }
}

// #355, #356 (BT-002 FR-46/47, AC-13). The records stay good all along.
// Only asking the holder tells that there is no common version, and the
// candidate has to ask again right before Commit.
#[test]
fn product_holder_of_another_version_is_refused_before_ready_and_before_commit() {
    let lab = Lab::new(true, 1, "holder");
    let world = &lab.world;
    let binary = versioned("0.5.1");
    let sha = sha256_hex(&binary);
    let product = layout::product_path(&world.install, Slot::B);
    fs::create_dir_all(product.parent().unwrap()).unwrap();
    place_product(&product, &binary);
    let said = Command::new(&product).arg("--holder-capabilities").output().unwrap();
    let said = String::from_utf8(said.stdout).unwrap();
    let common: u64 = said.trim().rsplit(' ').next().unwrap().parse().unwrap();
    let holder = OtherHolder::start(&lab, common);
    let generation = lab.dir.join("pty-supervisor/a1000001/generation");
    let refused = || {
        world.trial_log().matches("a1000001: incompatible or unavailable holder").count()
    };
    let mut stub = Command::new(stub_shell()).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    let predecessor = ProcessId { pid: stub.id(), created: browser_terminal::update::process::created_at(stub.id()).unwrap() };
    // Dropped before `stub`: a candidate that sees its predecessor gone
    // starts the confirmed version, which nobody would end.
    struct Killed(Child);
    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let start = || {
        Killed(
            candidate(world, "other-holder", &sha, predecessor)
                .env("BT_DEBUG_SUPERVISOR_RUN", &lab.run)
                .env("BT_DEBUG_TRAY_PICKS", world.picks())
                .spawn()
                .unwrap(),
        )
    };
    let ended = |child: &mut Child| {
        wait_for("the candidate to end", Duration::from_secs(60), || child.try_wait().unwrap().is_some());
        assert!(!child.wait().unwrap().success(), "{}", world.trial_log());
    };

    // No common version from the start: no trial at all.
    holder.speak(common + 1);
    ended(&mut start().0);
    holder.assert_only_queried(common);
    assert_eq!(refused(), 1, "{}", world.trial_log());
    assert_eq!(world.selection(), (Slot::A, None));

    // The same records, and a holder that answers: on trial.
    holder.speak(common);
    let mut second = start();
    wait_for("candidate on trial", Duration::from_secs(60), || world.who().is_some_and(|(_, pid)| pid == second.0.id()));
    let ready = world.get("/trial").json().unwrap();
    holder.assert_only_queried(common);

    // After Ready, no common version any more.
    holder.speak(common + 1);
    permit_candidate(world, "other-holder", &sha, &ready, predecessor);
    drop(stub.stdin.take());
    stub.wait().unwrap();
    wait_for("the candidate to decide", Duration::from_secs(60), || {
        second.0.try_wait().unwrap().is_some() || world.selection().0 == Slot::B
    });
    assert_eq!(world.selection(), (Slot::A, None), "unsafe Commit");
    ended(&mut second.0);
    assert_eq!(refused(), 2, "{}", world.trial_log());
    holder.assert_only_queried(common);
    assert!(!generation.exists());
    // The confirmed version is back, and holds: it has no seat either.
    let (version, pid) = world.who().unwrap();
    assert_eq!(version, OLD);
    let back = ProcessId { pid, created: browser_terminal::update::process::created_at(pid).unwrap() };
    assert_eq!(world.post("/api/sessions", json!({})).status, 503);
    holder.assert_only_queried(common);
    assert!(!generation.exists());
    assert_eq!(world.shell_starts(), 0);
    world.pick("quit");
    wait_for("the held host to end", Duration::from_secs(30), || !back.is_running());
    // Nor did it take or end the seat on its way out.
    holder.assert_only_queried(common);
    assert!(!generation.exists());
    assert_eq!(world.selection(), (Slot::A, None));
}
