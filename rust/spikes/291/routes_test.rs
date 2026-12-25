//! FR-18 item 1. Each run owns exactly one route, ending and PTY layout.
use super::*;

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum Source {
    Control,
    Operator,
}

fn initial_via(source: Source, route: &str) -> &'static str {
    match (source, route) {
        (Source::Control, "login" | "explorer") => "driver-no-args",
        (Source::Operator, "login") => "operator-login",
        (Source::Operator, "explorer") => "operator-explorer",
        (_, "job") => "job-wrapper",
        (_, "inside" | "console") => "driver-console",
        _ => unreachable!("unknown route"),
    }
}

#[test]
fn comparison_route_distinguishes_operator_and_driver() {
    for route in ["login", "explorer"] {
        assert_eq!(initial_via(Source::Control, route), "driver-no-args");
        assert_eq!(
            initial_via(Source::Operator, route),
            format!("operator-{route}")
        );
    }
    assert_eq!(initial_via(Source::Control, "job"), "job-wrapper");
    assert_eq!(initial_via(Source::Operator, "inside"), "driver-console");
}

// One libtest case per cell, so an assertion failure does not hide the
// outcome of later routes. Neither GUI control registers or logs in.
#[cfg(windows)]
mod comparison_route_matrix {
    macro_rules! route {
        ($route:ident) => {
            mod $route {
                use super::super::control_trial;

                #[test]
                fn seat_update() {
                    control_trial(stringify!($route), "update", true);
                }
                #[test]
                fn area_update() {
                    control_trial(stringify!($route), "update", false);
                }
                #[test]
                fn seat_kill() {
                    control_trial(stringify!($route), "kill", true);
                }
                #[test]
                fn area_kill() {
                    control_trial(stringify!($route), "kill", false);
                }
                #[test]
                fn seat_tree() {
                    control_trial(stringify!($route), "tree", true);
                }
                #[test]
                fn area_tree() {
                    control_trial(stringify!($route), "tree", false);
                }
            }
        };
    }
    route!(console);
    route!(explorer);
    route!(login);
    route!(job);
    route!(inside);
}

#[cfg(target_os = "macos")]
#[test]
fn comparison_route_prepared_signed_update() {
    control_trial("explorer", "update", false);
}

#[cfg(target_os = "macos")]
#[test]
fn comparison_route_prepared_restart() {
    control_trial("login", "kill", true);
}

#[cfg(target_os = "macos")]
#[test]
fn comparison_route_from_another_pty() {
    control_trial("inside", "update", true);
    control_trial("inside", "kill", false);
}

#[cfg(target_os = "macos")]
#[test]
fn comparison_route_console() {
    control_trial("console", "update", false);
    control_trial("console", "kill", true);
}

fn control_trial(route: &str, end: &str, by_seat: bool) {
    match route {
        "login" | "explorer" => prepared_control(route, end, by_seat),
        #[cfg(windows)]
        "job" => run_job(&operator_lab(by_seat), end, Source::Control),
        "console" | "inside" => console_trial(route, end, by_seat, Source::Control),
        _ => unreachable!("unsupported route"),
    }
}

pub(super) fn prepare(lab: &Lab, route: &str, end: &str) {
    assert!(matches!(route, "explorer" | "login"));
    fs::write(
        lab.dir.join("route.json"),
        json!({"route":route,"end":end}).to_string(),
    )
    .unwrap();
    prepare_login(lab);
}

fn prepared_control(route: &str, end: &str, by_seat: bool) {
    // A fresh observer joins the prepared entry without the preparing
    // process or its original release server. This is not a real logon.
    let run = {
        let lab = operator_lab(by_seat);
        prepare(&lab, route, end);
        lab.run.clone()
    };
    let lab = reopen(&run, by_seat, route, end);
    let mut entry = launch_prepared(&lab);
    let writer = join_prepared(&lab);
    assert_eq!(lab.world.wait_serving(OLD), writer.pid);
    let trial = exercise(&lab, route, end, Source::Control, None);
    assert_eq!(trial["source"], "control");
    assert_eq!(trial["initial"]["via"], "driver-no-args");
    assert_eq!(trial["initial"]["process"], json!(writer));
    assert_eq!(
        trial["successor"]["via"],
        if end == "update" {
            "updater-relay"
        } else {
            "driver-no-args"
        }
    );
    assert_eq!(trial["successor"]["process"], trial["new"]);
    let status = entry.wait().unwrap();
    if end == "update" {
        assert!(status.success());
    }
}

fn launch_prepared(lab: &Lab) -> Child {
    let home = lab.world.root.join("unused");
    fs::create_dir_all(&home).unwrap();
    Command::new(autostart::entry(&lab.world.install))
        .env_remove("BT_DEBUG_SUPERVISOR_RUN")
        .env_remove("BT_DEBUG_UPDATE_API")
        .env_remove("BT_DEBUG_UPDATE_KEYS")
        .env_remove("BT_DEBUG_TRAY_PICKS")
        .env("HOME", &home)
        .env("APPDATA", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn console_trial(route: &str, end: &str, by_seat: bool, source: Source) {
    let lab = operator_lab(by_seat);
    let mut host = start_console(&lab, route, end);
    let trial = exercise(&lab, route, end, source, None);
    assert_eq!(trial["initial"]["via"], "driver-console");
    let normal = end == "update";
    assert_eq!(
        trial["phase"],
        if normal {
            "handover"
        } else if route == "inside" {
            "quiescing"
        } else {
            "serving"
        }
    );
    assert_eq!(
        trial["successor"]["via"],
        if normal {
            "updater-relay"
        } else {
            "driver-console"
        }
    );
    let status = host.child.wait().unwrap();
    if normal {
        assert!(status.success());
    }
}

fn reopen(run: &str, by_seat: bool, route: &str, end: &str) -> Lab {
    assert_eq!(uuid::Uuid::parse_str(run).unwrap().to_string(), run);
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("bt 更新 e2e-login-{run}"));
    let config_dir = root.join("config dir");
    let install = root.join("install");
    let config = config_dir.join("config.toml");
    let dir = config_dir.join(run);
    let product = layout::product_path(&install, Slot::A);
    for path in [&root, &config_dir, &install, &config, &dir, &product] {
        assert!(
            path.canonicalize().is_ok_and(|real| &real == path),
            "unexpected fixture path"
        );
    }
    let read =
        |name: &str| serde_json::from_slice::<Value>(&fs::read(dir.join(name)).unwrap()).unwrap();
    assert_eq!(
        read("plan.json"),
        json!({"run":run,"by_seat":by_seat,"seats":2,"images":"host"})
    );
    assert_eq!(read("route.json"), json!({"route":route,"end":end}));
    assert!(dir.join("operator").is_file() && !dir.join("service.json").exists());
    assert!(
        fs::read(&product).unwrap() == versioned(OLD),
        "fixture build changed"
    );
    let cfg = browser_terminal::config::load_existing(&config)
        .unwrap()
        .cfg;
    assert!(cfg.bind == "127.0.0.1" && cfg.port != 0 && uuid::Uuid::parse_str(&cfg.token).is_ok());
    let world = World {
        count: root.join("shell starts.txt"),
        root,
        config_dir,
        install,
        config,
        port: cfg.port,
        token: cfg.token,
        releases: Releases::start(),
        seen: Mutex::default(),
        said: Mutex::default(),
    };
    Lab {
        world,
        dir,
        run: run.to_owned(),
        by_seat,
        seats: 2,
    }
}

fn join_prepared(lab: &Lab) -> ProcessId {
    wait_for("the prepared GUI entry", Duration::from_secs(30), || {
        lab.read("awaiting-driver").is_some()
    });
    let writer = identity(&lab.read("awaiting-driver").unwrap());
    let w = &lab.world;
    verify_writer(w, writer);
    let port: u16 = w
        .releases
        .base
        .strip_prefix("http://127.0.0.1:")
        .unwrap()
        .parse()
        .unwrap();
    let service = json!({"run":lab.run,"writer":writer,"port":port,
        "public_key":hex(&signing_key(KEY).verifying_key().to_bytes())});
    browser_terminal::update::journal::write_atomically(
        &lab.dir.join("service.json"),
        &serde_json::to_vec(&service).unwrap(),
    )
    .unwrap();
    writer
}

fn start_console(lab: &Lab, route: &str, end: &str) -> Host {
    let gate = lab.dir.join("hold-commit");
    let picks = lab.world.picks();
    let mut extra = vec![
        ("BT_DEBUG_SUPERVISOR_RUN", lab.run.as_str()),
        ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap()),
        ("BT_DEBUG_UPDATE_WAIT_AFTER_COMMIT", gate.to_str().unwrap()),
    ];
    if route == "inside" && end != "update" {
        extra.push(("BT_DEBUG_UPDATE_PAUSE_SAVED", "1"));
    }
    lab.world.start_host(&extra)
}

// The requester is a distinct disposable bt with its own real PTY. Its
// shell has one fixed action and never interprets a driver-provided command.
struct Requester {
    world: World,
    host: Host,
    outer: ProcessId,
    shell: ProcessId,
    session: String,
}

impl Requester {
    fn start(lab: &Lab) -> Self {
        let shell = lab.world.root.join(format!("route-shell{EXE}"));
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        assert!(Command::new(rustc)
            .args(["--edition=2021", "spikes/291/route_shell.rs", "-o"])
            .arg(&shell)
            .status()
            .unwrap()
            .success());
        let mut world = World::with_shell(Some(shell));
        rotate_token(&mut world);
        let host = world.start_host(&[("BT_DEBUG_TRAY_PICKS", world.picks().to_str().unwrap())]);
        let pid = world.wait_serving(OLD);
        let outer = ProcessId {
            pid,
            created: browser_terminal::update::process::created_at(pid).unwrap(),
        };
        verify_writer(&world, outer);
        let session = world.create_session("requester");
        wait_for("requester shell ready", Duration::from_secs(15), || {
            world
                .transcript(&session)
                .contains(&format!("ready {session}"))
        });
        let started = fs::read_to_string(lab.world.root.join("requester")).unwrap();
        let (id, pid) = started.split_once(' ').unwrap();
        assert_eq!(id, session);
        let pid: u32 = pid.parse().unwrap();
        let shell = ProcessId {
            pid,
            created: browser_terminal::update::process::created_at(pid).unwrap(),
        };
        let requester = Self {
            world,
            host,
            outer,
            shell,
            session,
        };
        requester.witness(lab, "before");
        assert_eq!(
            requester
                .world
                .exec_line(&requester.session, "update")
                .status,
            200
        );
        wait_for("the PTY to start the CLI", Duration::from_secs(15), || {
            requester
                .world
                .transcript(&requester.session)
                .contains(&format!("requesting {} {}", requester.session, shell.pid))
        });
        requester
    }

    fn check_alive(&self) {
        assert!(self.outer.is_running() && self.shell.is_running());
        assert_eq!(self.world.who(), Some((OLD.to_owned(), self.outer.pid)));
        let tabs = self.world.sessions();
        assert_eq!(tabs.len(), 1);
        assert!(tabs[0].0 == self.session && tabs[0].2);
    }

    fn witness(&self, lab: &Lab, phase: &str) {
        self.check_alive();
        println!(
            "BT291_REQUEST {}",
            json!({"run":lab.run,"phase":phase,"session":self.session,
            "outer":self.outer,"shell":self.shell,"answered":phase=="after"})
        );
    }

    fn finish(mut self, lab: &Lab, normal: bool) {
        wait_for(
            "the requester to observe CLI exit",
            Duration::from_secs(45),
            || {
                self.world
                    .transcript(&self.session)
                    .contains("cli-finished")
            },
        );
        if normal {
            assert!(self
                .world
                .transcript(&self.session)
                .contains("cli-finished true"));
        }
        self.check_alive();
        // A transcript can outlive the original shell. A new question
        // must be answered by this very shell after the target changed.
        let challenge = uuid::Uuid::new_v4().simple().to_string();
        let probe = &challenge[..12];
        assert_eq!(self.world.exec_line(&self.session, probe).status, 200);
        let answer = format!("alive {} {} {probe}", self.session, self.shell.pid);
        wait_for(
            "same requester to answer after reconnect",
            Duration::from_secs(10),
            || self.world.transcript(&self.session).contains(&answer),
        );
        self.witness(lab, "after");
        self.world.pick("quit");
        assert_eq!(self.host.exit_code(Duration::from_secs(20)), Some(0));
        wait_for("requester cleanup", Duration::from_secs(10), || {
            !self.outer.is_running() && !self.shell.is_running()
        });
    }
}

// Ambient membership can belong to the CI runner or another enclosing
// Job. Query the exact wrapper Job while it and the process are live.
fn launch_record(
    lab: &Lab,
    process: ProcessId,
    via: &str,
    in_job: Option<&dyn Fn(ProcessId) -> bool>,
) -> Value {
    let host = lab.read(&format!("host-{}.json", process.pid)).unwrap();
    assert_eq!(host["process"], json!(process));
    assert!(process.is_running());
    let member = in_job.map(|check| check(process));
    assert!(process.is_running());
    if let Some(inside) = member.filter(|_| external_windows_trial()) {
        assert_eq!(host["ambient"]["in_job"], inside);
        let flags = if inside { json!(8192) } else { Value::Null };
        assert_eq!(host["ambient"].get("limit_flags"), Some(&flags));
    }
    json!({"via":via,"process":process,"parent":host["parent"],"ambient":host["ambient"],
        "test_job":member,"console":host["console"],"slot":host["slot"]})
}

fn exercise(
    lab: &Lab,
    route: &str,
    end: &str,
    source: Source,
    in_job: Option<&dyn Fn(ProcessId) -> bool>,
) -> Value {
    let w = &lab.world;
    assert_eq!(in_job.is_some(), route == "job");
    println!(
        "BT291_ROUTE_START {}",
        json!({"run":lab.run,"by_seat":lab.by_seat,"route":route,"end":end,"source":source})
    );
    let pid = w.wait_serving(OLD);
    let before = lab.sample(pid, 0);
    let writer = identity(&before[0]["host"]);
    verify_writer(w, writer);
    let start = launch_record(lab, writer, initial_via(source, route), in_job);
    if external_windows_trial() {
        assert_eq!(start["console"], !matches!(route, "explorer" | "login"));
    }
    let initial = next_sample(lab, &before);
    let normal = end == "update";
    let gate = lab.dir.join("hold-commit");
    if normal {
        fs::write(&gate, []).unwrap();
    }
    if normal || route == "inside" {
        w.releases.publish("0.5.1", Wrong::Nothing);
    }
    let requester = (route == "inside").then(|| Requester::start(lab));
    let phase;
    if normal {
        if requester.is_none() {
            assert!(w.cli(&["apply", "--now"], &[]).status.success());
        }
        wait_for(
            "committed successor before taking ownership",
            Duration::from_secs(90),
            || !writer.is_running() && w.trial_log().contains("waiting after commit"),
        );
        assert_eq!(w.selection().0, Slot::B);
        phase = "handover";
    } else {
        if requester.is_some() {
            wait_for("CLI reached quiescing", Duration::from_secs(90), || {
                w.get("/update/status").json().unwrap()["latest"]["phase"] == "quiescing"
                    && w.get("/sessions").status == 503
            });
            phase = "quiescing";
        } else {
            assert_eq!(w.get("/sessions").status, 200);
            phase = "serving";
        }
        verify_writer(w, writer);
        match end {
            "kill" => assert!(writer.kill()),
            #[cfg(windows)]
            "tree" => kill_tree(writer),
            _ => panic!("expected kill or tree"),
        }
        assert!(!writer.is_running());
        assert_eq!(w.selection().0, Slot::A);
        w.wait_nobody_answers();
    }
    // Discard any sample in flight when the predecessor exited. Neither
    // the committed candidate nor a fresh fixed entry has reconnected.
    if let Some(outer) = &requester {
        outer.witness(lab, "away");
    }
    let boundary = next_sample(lab, &initial);
    let first = next_sample(lab, &boundary);
    let second = next_sample(lab, &first);
    for i in 0..lab.count() {
        assert_eq!(
            lab.read(&format!("link-{i}.json")).unwrap()["host"],
            before[0]["host"]
        );
    }
    println!(
        "BT291_AWAY {}",
        json!({"run":lab.run,"first":first,"second":second})
    );
    next_sample(lab, &second);
    let mut gui = None;
    let (mut restarted, via) = if normal {
        fs::remove_file(gate).unwrap();
        (None, "updater-relay")
    } else if matches!(route, "explorer" | "login") {
        // Archive both sides of the first rendezvous. The no-argument
        // entry must supply a new writer identity to obtain the service.
        for name in ["awaiting-driver", "service.json"] {
            fs::rename(lab.dir.join(name), lab.dir.join(format!("previous-{name}"))).unwrap();
        }
        gui = Some(launch_prepared(lab));
        let writer = join_prepared(lab);
        assert_eq!(w.wait_serving(OLD), writer.pid);
        (None, "driver-no-args")
    } else {
        (Some(lab.launch()), "driver-console")
    };
    let next = w.wait_serving(if normal { "0.5.1" } else { OLD });
    let after = lab.sample(next, 0);
    assert_ne!(before[0]["host"], after[0]["host"]);
    let successor = launch_record(lab, identity(&after[0]["host"]), via, in_job);
    check_progress(&second, &after);
    assert_eq!(w.selection().0, if normal { Slot::B } else { Slot::A });
    if normal {
        w.wait_headline("updated to 0.5.1");
    }
    if let Some(requester) = requester {
        requester.finish(lab, normal);
    }
    w.pick("quit");
    assert_quit(lab, &after);
    wait_for("successor exit", Duration::from_secs(20), || {
        !identity(&after[0]["host"]).is_running()
    });
    if let Some(mut entry) = gui {
        assert!(entry.wait().unwrap().success());
    }
    if let Some(host) = &mut restarted {
        assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0));
    }
    let trial = json!({"run":lab.run,"by_seat":lab.by_seat,"route":route,"end":end,
        "source":source,"phase":phase,"initial":start,"successor":successor,
        "old":writer,"new":after[0]["host"],"continued":lab.seats,"away_samples":2});
    println!("BT291_ROUTE {trial}");
    trial
}

#[cfg(windows)]
fn process_handle(process: ProcessId) -> std::os::windows::io::OwnedHandle {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION};
    // SAFETY: own the returned non-null handle. Re-check the creation
    // time after opening and keep the handle until the operation ends.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION, 0, process.pid) };
    assert!(!raw.is_null());
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    assert!(process.is_running());
    handle
}

#[cfg(windows)]
fn kill_tree(writer: ProcessId) {
    let _pin = process_handle(writer);
    let tool = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/taskkill.exe");
    let killed = Command::new(tool)
        .args(["/F", "/T", "/PID", &writer.pid.to_string()])
        .output()
        .unwrap();
    assert!(killed.status.success(), "taskkill failed");
    wait_for("tree root gone", Duration::from_secs(10), || {
        !writer.is_running()
    });
}

#[cfg(windows)]
fn run_job(lab: &Lab, end: &str, source: Source) {
    use browser_terminal::update::{job::OwnJob, verdict::JOB_KILL_ON_CLOSE};
    use std::os::windows::io::AsRawHandle;
    let w = &lab.world;
    let outer = OwnJob::create(JOB_KILL_ON_CLOSE).unwrap();
    let script = "if ([Console]::ReadLine() -eq 'run') { & $env:BT_TEST_ENTRY --config $env:BT_TEST_CONFIG }";
    let mut wrapper = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NoLogo",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .envs(w.env())
        .env("BT_DEBUG_SUPERVISOR_RUN", &lab.run)
        .env("BT_DEBUG_TRAY_PICKS", w.picks())
        .env(
            "BT_DEBUG_UPDATE_WAIT_AFTER_COMMIT",
            lab.dir.join("hold-commit"),
        )
        .env("BT_TEST_ENTRY", w.install.join(CONSOLE_ENTRY))
        .env("BT_TEST_CONFIG", &w.config)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    outer.assign(wrapper.as_raw_handle()).unwrap();
    assert!(outer.contains(wrapper.as_raw_handle()));
    writeln!(wrapper.stdin.take().unwrap(), "run").unwrap();
    let pid = w.wait_serving(OLD);
    let rows = lab.sample(pid, 0);
    let in_job = |p| {
        outer
            .comparison_membership(process_handle(p).as_raw_handle())
            .expect("unknown wrapper Job membership")
    };
    assert!(in_job(identity(&rows[0]["host"])));
    assert_eq!(
        lab.read(&format!("host-{pid}.json")).unwrap()["ambient"]["in_job"],
        true
    );
    assert!(rows.iter().all(|r| !in_job(identity(&r["holder"]))));
    println!(
        "BT291_JOB {}",
        json!({"run":lab.run,"wrapper":wrapper.id(),"host_in_job":true,
        "holders_in_job":false,"limit":JOB_KILL_ON_CLOSE})
    );
    // Keep the outer Job open. In particular the tree case must target
    // the original product, not a restarted product outside this Job.
    let trial = exercise(lab, "job", end, source, Some(&in_job));
    assert_eq!(trial["initial"]["test_job"], true);
    assert_eq!(trial["successor"]["test_job"], false);
    wrapper.wait().unwrap();
    drop(outer);
}

#[cfg(windows)]
pub(super) fn selection_from_env() -> (String, String) {
    let route = std::env::var("BT291_ROUTE").expect("select a route");
    let end = std::env::var("BT291_END").expect("select an ending");
    assert!(matches!(
        route.as_str(),
        "console" | "job" | "inside" | "login" | "explorer"
    ));
    assert!(matches!(end.as_str(), "update" | "kill" | "tree"));
    (route, end)
}

#[cfg(windows)]
#[test]
#[ignore = "one FR-18 cell, disposable Windows logon only"]
fn operator_route() {
    check_driver();
    let by_seat = super::manual::layout_by_seat();
    let (route, end) = selection_from_env();
    match route.as_str() {
        "login" | "explorer" => {
            let run = std::env::var("BT291_RUN").expect("provide the prepared trial id");
            // This directory belongs to the human operator. Never let
            // World::drop remove a registered install or its evidence.
            let lab = std::mem::ManuallyDrop::new(reopen(&run, by_seat, &route, &end));
            let writer = join_prepared(&lab);
            // If an assertion fails, request cleanup even though this
            // prepared install intentionally has no visible tray.
            struct Cleanup<'a>(&'a Lab);
            impl Drop for Cleanup<'_> {
                fn drop(&mut self) {
                    if std::thread::panicking() {
                        let _ = fs::write(self.0.world.picks(), b"quit\n");
                        let _ = fs::write(self.0.dir.join("abort"), []);
                    }
                }
            }
            let _cleanup = Cleanup(&lab);
            assert_eq!(lab.world.wait_serving(OLD), writer.pid);
            exercise(&lab, &route, &end, Source::Operator, None);
        }
        "job" => run_job(&operator_lab(by_seat), &end, Source::Operator),
        "console" | "inside" => console_trial(&route, &end, by_seat, Source::Operator),
        _ => unreachable!(),
    }
}
