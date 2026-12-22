//! External observer for the disposable FR-18 fixtures.
use super::*;

#[path = "routes_test.rs"]
mod routes_test;

fn operator_lab(by_seat: bool) -> Lab {
    let mut lab = Lab::new(by_seat, 2, "host");
    fs::write(lab.dir.join("operator"), []).unwrap();
    rotate_token(&mut lab.world);
    lab
}

fn rotate_token(w: &mut World) {
    // The operator may leave the loopback fixture running for several minutes.
    let token = uuid::Uuid::new_v4().simple().to_string();
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace(&w.token, &token);
    fs::write(&w.config, cfg).unwrap();
    w.token = token;
}

// Keep the prepared install out of the driver's PID-based directory, which
// another test can reuse after logoff. No logon registration is made here.
fn prepare_login(lab: &Lab) -> PathBuf {
    let root = std::env::temp_dir().join(format!("bt 更新 e2e-login-{}", lab.run));
    fs::create_dir(&root).unwrap();
    fs::rename(&lab.world.config_dir, root.join("config dir")).unwrap();
    fs::rename(&lab.world.install, root.join("install")).unwrap();
    root
}

#[test]
fn comparison_isolated_entry_without_arguments() {
    let mut lab = operator_lab(true);
    let root = prepare_login(&lab);
    let w = &mut lab.world;
    fs::remove_dir(&w.root).unwrap();
    w.root = root;
    w.install = w.root.join("install");
    w.config_dir = w.root.join("config dir");
    w.config = w.config_dir.join("config.toml");
    w.count = w.root.join("shell starts.txt");
    lab.dir = w.config_dir.join(&lab.run);
    // If detection regresses, even the default config must be isolated.
    let home = w.root.join("unused");
    fs::create_dir(&home).unwrap();
    let mut entry = Command::new(autostart::entry(&w.install))
        .envs(w.env())
        .env_remove("BT_DEBUG_SUPERVISOR_RUN")
        .env("BT_DEBUG_TRAY_PICKS", w.picks())
        .env("HOME", &home)
        .env("APPDATA", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let first = lab.sample(lab.world.wait_serving(OLD), 0);
    next_sample(&lab, &first);
    lab.world.pick("quit");
    assert_quit(&lab, &first);
    assert!(entry.wait().unwrap().success());
    println!(
        "BT291_ENTRY {}",
        json!({"fixed":true,"arguments":0,"logon":false})
    );
}

fn watch(lab: &Lab) -> Option<Vec<Value>> {
    (0..lab.count())
        .map(|i| lab.read(&format!("watch-{i}.json")))
        .collect()
}

fn next_sample(lab: &Lab, prev: &[Value]) -> Vec<Value> {
    let mut sample = None;
    wait_for("independent progress", Duration::from_secs(10), || {
        sample = watch(lab);
        sample.as_ref().is_some_and(|rows| {
            rows.iter().zip(prev).all(|(r, p)| {
                r["seats"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .zip(p["seats"].as_array().unwrap())
                    .all(|(new, old)| new["seq"].as_u64() > old["seq"].as_u64())
            })
        })
    });
    let rows = sample.unwrap();
    check_progress(prev, &rows);
    rows
}

// Only a denial from the open itself counts. A successful open still
// needs the identity of the expected server for the positive control.
fn pipe_status(open: Result<u32, i32>, expected: u32) -> &'static str {
    match open {
        Ok(pid) if pid == expected => "connected",
        Ok(_) => "wrong-server",
        Err(5) => "denied",
        Err(2) => "absent",
        Err(231) => "busy",
        Err(121) => "timeout",
        Err(_) => "unknown",
    }
}

#[cfg(windows)]
fn open_pipe(run: uuid::Uuid, expected: u32) -> &'static str {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    let result = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!(r"\\.\pipe\bt291-{run}-0"));
    match result {
        Ok(file) => {
            let mut pid = 0;
            // SAFETY: the client handle remains open and pid is writable.
            if unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut pid) } == 0 {
                return "unverified";
            }
            pipe_status(Ok(pid), expected)
        }
        Err(e) => pipe_status(Err(e.raw_os_error().unwrap_or(-1)), expected),
    }
}

#[cfg(windows)]
fn control(lab: &Lab, holder: ProcessId, phase: &str) {
    let run = uuid::Uuid::parse_str(&lab.run).unwrap();
    wait_for("same-logon open", Duration::from_secs(10), || {
        assert!(holder.is_running());
        let status = open_pipe(run, holder.pid);
        if status == "busy" {
            return false;
        }
        println!(
            "BT291_PIPE {}",
            json!({"run":run,"phase":phase,"status":status,"holder":holder})
        );
        assert_eq!(status, "connected");
        assert!(holder.is_running());
        true
    });
}

#[test]
fn comparison_operator_watch_outlives_host() {
    for by_seat in [true, false] {
        let lab = operator_lab(by_seat);
        let mut host = lab.launch();
        let first = lab.sample(lab.world.wait_serving(OLD), 0);
        let before = next_sample(&lab, &first);
        kill_writer(&lab, &first);
        host.child.wait().unwrap();
        assert!(lab.world.who().is_none());
        // Discard the sample that may have been in flight at process exit.
        let boundary = next_sample(&lab, &before);
        let away = next_sample(&lab, &boundary);
        let later = next_sample(&lab, &away);
        #[cfg(windows)]
        {
            let expected = identity(&first[0]["holder"]);
            control(&lab, expected, "before");
            assert_eq!(open_pipe(uuid::Uuid::new_v4(), expected.pid), "absent");
            control(&lab, expected, "after");
        }
        // The first frame after a fast reconnect can still carry the last
        // counter. Witness another advance before allowing reconnection.
        next_sample(&lab, &later);
        let mut successor = lab.launch();
        let current = lab.sample(lab.world.wait_serving(OLD), 0);
        check_progress(&later, &current);
        assert_ne!(first[0]["host"], current[0]["host"]);
        lab.world.pick("quit");
        assert_quit(&lab, &current);
        successor.child.wait().unwrap();
        println!(
            "BT291_WATCH {}",
            json!({"by_seat":by_seat,"away_samples":2,"continued":2})
        );
    }
}

#[test]
fn comparison_only_access_denied_counts_as_denial() {
    for (result, expected) in [
        (Err(5), "denied"),
        (Err(2), "absent"),
        (Err(231), "busy"),
        (Err(121), "timeout"),
        (Err(0), "unknown"),
        (Ok(22), "wrong-server"),
        (Ok(33), "connected"),
    ] {
        assert_eq!(pipe_status(result, 33), expected);
    }
}

fn assert_quit(lab: &Lab, before: &[Value]) {
    wait_for(
        "all holders, shells and children gone",
        Duration::from_secs(25),
        || stopped(before),
    );
    assert_eq!(lab.read("quit").as_ref(), Some(&before[0]["host"]));
    for (i, start) in before.iter().enumerate() {
        let read = lab
            .read(&format!("read-quit-{i}.json"))
            .expect("missing read witness");
        assert_eq!(read["writer"], before[0]["host"]);
        assert_eq!(read["holder"], start["holder"]);
        assert!(read["writer_alive"].is_boolean());
        if lab.dir.join("during-save").is_file() {
            assert_eq!(read["writer_alive"], false);
        }
        let receipt = lab
            .read(&format!("ended-{i}.json"))
            .expect("missing receipt");
        assert_eq!(receipt["reason"], "quit");
        assert_eq!(receipt["drained"], true);
        let seats = receipt["seats"].as_array().unwrap();
        assert_eq!(seats.len(), start["seats"].as_array().unwrap().len());
        for (seat, prior) in seats.iter().zip(start["seats"].as_array().unwrap()) {
            assert_eq!(seat["birth"], prior["birth"]);
            assert_eq!(seat["eof"], true);
        }
    }
}

fn verify_writer(w: &World, writer: ProcessId) {
    let exe = browser_terminal::update::process::image_path(writer.pid).unwrap();
    assert!(
        exe.canonicalize().unwrap()
            == layout::product_path(&w.install, Slot::A)
                .canonicalize()
                .unwrap()
    );
    assert!(writer.is_running());
}

fn kill_writer(lab: &Lab, before: &[Value]) {
    let writer = identity(&before[0]["host"]);
    verify_writer(&lab.world, writer);
    assert!(writer.kill());
}

#[test]
fn comparison_loss_during_final_save() {
    check_driver();
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 2, "host");
        let gate = lab.dir.join("pause-during-save");
        fs::write(&gate, []).unwrap();
        let mut host = lab.launch();
        let before = lab.sample(lab.world.wait_serving(OLD), 0);
        let writer = &before[0]["host"];
        let tmp = lab.world.config_dir.join("sessions.index.json.tmp");
        let index = lab.world.config_dir.join("sessions.index.json");
        let w = &lab.world;
        let id = w.create_session("committed");
        w.type_line(&id, "saved-before-cut");
        let saved = w.stored();
        assert_eq!(saved.len(), 1);
        assert!(String::from_utf8_lossy(&saved[&id]).contains("got: saved-before-cut"));
        let old = fs::read(&index).unwrap();
        let tabs = w.sessions();
        fs::write(lab.dir.join("defer-until-quit"), []).unwrap();
        w.type_line(&id, "after-index");
        let extra = w.create_session("temporary-only");
        w.type_line(&extra, "only-in-temp");
        assert!(fs::read(&index).unwrap() == old, "premature save");
        assert!(lab.read("during-save").is_none());
        assert!(lab.read("quit").is_none());
        lab.world.pick("quit");
        wait_for("final index prepared", Duration::from_secs(20), || {
            lab.read("during-save").is_some() || !identity(writer).is_running()
        });
        assert_eq!(lab.read("during-save").as_ref(), Some(writer));
        assert_eq!(lab.read("quit").as_ref(), Some(writer));
        let pending = fs::read(&tmp).unwrap();
        let next: Value = serde_json::from_slice(&pending).unwrap();
        let open = next["sessions"].as_array().unwrap();
        assert_eq!(open.len(), 2);
        assert!(open.iter().any(|s| s["id"] == extra));
        let appended =
            fs::read(w.config_dir.join("history").join(format!("open-{id}.log"))).unwrap();
        assert!(appended[16..].starts_with(&saved[&id]));
        assert!(String::from_utf8_lossy(&appended[16 + saved[&id].len()..])
            .contains("got: after-index"));
        kill_writer(&lab, &before);
        host.child.wait().unwrap();
        assert!(fs::read(&index).unwrap() == old);
        assert!(fs::read(&tmp).unwrap() == pending);
        for (i, r) in before.iter().enumerate() {
            assert!(identity(&r["holder"]).is_running());
            assert!(!lab.dir.join(format!("ended-{i}.json")).exists());
        }
        fs::remove_file(gate).unwrap();
        assert_quit(&lab, &before);
        // Leave both indexes untouched. Only reset the simulated tray menu.
        fs::remove_file(w.picks()).unwrap();
        let picks = w.picks();
        let mut extra = vec![("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap())];
        if external_windows_trial() {
            extra.push(("BT291_RESTORE_CONTEXT", "yes"));
        }
        let mut successor = w.start_host(&extra);
        let restored_pid = w.wait_serving(OLD);
        if external_windows_trial() {
            wait_for("restore context", Duration::from_secs(5), || {
                successor
                    .output()
                    .lines()
                    .any(|s| s.starts_with("BT291_RESTORE_CONTEXT "))
            });
            let line = successor.output();
            let record = line
                .lines()
                .find_map(|s| s.strip_prefix("BT291_RESTORE_CONTEXT "))
                .unwrap();
            let context: Value = serde_json::from_str(record).unwrap();
            println!("BT291_RESTORE {}", json!({"run":lab.run,"context":context}));
            assert_eq!(context["process"]["pid"], restored_pid);
            assert_eq!(context["ambient"]["in_job"], false);
            assert_eq!(context["ambient"].get("limit_flags"), Some(&Value::Null));
        }
        assert_eq!(w.sessions(), tabs);
        assert_eq!(w.tab_order(), [id.clone()]);
        w.type_line(&id, "next-save");
        let transcript = w.transcript(&id);
        for line in ["saved-before-cut", "after-index", "next-save"] {
            assert_eq!(
                transcript.matches(&format!("got: {line}")).count(),
                1,
                "{line}"
            );
        }
        w.pick("quit");
        assert_eq!(successor.exit_code(Duration::from_secs(30)), Some(0));
        let after = w.stored();
        assert_eq!(after.len(), 1);
        assert!(after[&id].starts_with(&appended[16..]));
        let text = String::from_utf8_lossy(&after[&id]);
        assert_eq!(text.matches("session restored after restart").count(), 1);
        assert_eq!(text.matches("got: next-save").count(), 1);
        assert!(!tmp.exists());
        println!(
            "BT291_RESTART {}",
            json!({"by_seat":by_seat,"committed":1,
            "pending":2,"restored":1,"appended_once":true,"resaved":true,"tmp_removed":true})
        );
        println!(
            "BT291_SAVE {}",
            json!({"by_seat":by_seat,"temporary_index":true,
            "host_gone_before_swap":true,"quit_before_drain":true,"drained":2})
        );
    }
}

fn window_result(event: bool, quit: bool, reads: &[Option<bool>], in_time: bool) -> &'static str {
    if !event {
        "no-close-event"
    } else if !quit {
        "no-quit"
    } else if reads.contains(&Some(false)) {
        "host-gone-at-read"
    } else if reads.is_empty() || reads.contains(&None) {
        "read-unconfirmed"
    } else if !in_time {
        "grace-incomplete"
    } else {
        "within-grace"
    }
}

#[test]
fn comparison_window_requires_live_reader_and_completion() {
    let both = [Some(true); 2];
    assert_eq!(window_result(false, true, &both, true), "no-close-event");
    assert_eq!(window_result(true, false, &both, true), "no-quit");
    assert_eq!(
        window_result(true, true, &[None], false),
        "read-unconfirmed"
    );
    assert_eq!(
        window_result(true, true, &[Some(true), Some(false)], false),
        "host-gone-at-read"
    );
    assert_eq!(window_result(true, true, &both, false), "grace-incomplete");
    assert_eq!(window_result(true, true, &both, true), "within-grace");
}

#[cfg(windows)]
mod manual {
    use super::*;
    use std::{env, os::windows::process::CommandExt, sync::mpsc, thread};

    pub(super) fn layout_by_seat() -> bool {
        assert_eq!(env::var("BT291_DISPOSABLE").as_deref(), Ok("yes"));
        match env::var("BT291_LAYOUT").as_deref() {
            Ok("seat") => true,
            Ok("area") => false,
            _ => panic!("select seat or area"),
        }
    }

    // No request is sent to a process during the wait. Keep taking samples
    // even when the other logon has the foreground and the host is gone.
    fn observe(lab: &Lab, mut until: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(180);
        while !until() {
            assert!(Instant::now() < deadline, "operator timeout, no result");
            if let Some(rows) = watch(lab) {
                println!("BT291_OPERATOR {}", json!({"run":lab.run,"rows":rows}));
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    #[test]
    #[ignore = "prepare only, in a disposable Windows test logon"]
    fn prepare_login_entry() {
        check_driver();
        let lab = operator_lab(layout_by_seat());
        let (route, end) = routes_test::selection_from_env();
        routes_test::prepare(&lab, &route, &end);
        println!(
            "BT291_PREPARED {}",
            json!({"run":lab.run,"by_seat":lab.by_seat,"route":route,"end":end})
        );
    }

    fn arm_matches(input: &str, run: &str) -> bool {
        input.trim_end_matches(['\r', '\n']) == format!("arm {run}")
    }

    #[test]
    fn window_arm_is_bound_to_one_run() {
        assert!(arm_matches("arm this-run\r\n", "this-run"));
        for wrong in ["", "arm", "arm other-run", "done", " arm this-run"] {
            assert!(!arm_matches(wrong, "this-run"));
        }
    }

    fn confirm_window(lab: &Lab, entry: &mut Child, writer: ProcessId) {
        verify_writer(&lab.world, writer);
        println!(
            "BT291_WINDOW_READY {}",
            json!({"run":lab.run,"entry":entry.id(),"host":writer,"close_now":false})
        );
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut input = String::new();
            if std::io::stdin().read_line(&mut input).is_ok() {
                let _ = tx.send(input);
            }
        });
        let input = rx.recv_timeout(Duration::from_secs(60)).expect("window not confirmed");
        assert!(arm_matches(&input, &lab.run), "wrong window confirmation");
        assert!(entry.try_wait().unwrap().is_none());
        verify_writer(&lab.world, writer);
        assert!(lab.read("window-closed").is_none() && lab.read("quit").is_none());
    }

    // A free port is not an identity. Require evidence from this private
    // install before making even the first request to its loopback API.
    fn window_writer(lab: &Lab, entry: &Child) -> ProcessId {
        let mut link = None;
        wait_for("window link", Duration::from_secs(45), || {
            link = lab.read("link-0.json");
            link.is_some()
        });
        let row = link.unwrap();
        assert_eq!(row["run"], lab.run);
        let writer = identity(&row["host"]);
        verify_writer(&lab.world, writer);
        let host = lab.read(&format!("host-{}.json", writer.pid)).unwrap();
        assert_eq!(host["process"], row["host"]);
        assert_eq!(host["parent"], entry.id());
        assert_eq!(host["ambient"]["in_job"], false);
        assert_eq!(host["ambient"].get("limit_flags"), Some(&Value::Null));
        writer
    }

    #[test]
    #[ignore = "requires a person to close the separate test console"]
    fn close_console() {
        check_driver();
        use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;
        let visible = env::var_os("BT291_VISIBLE_WINDOW").is_some();
        if visible {
            assert!(visible_window_trial(), "wrong visible window invocation");
            assert!(external_windows_trial());
            let root = target_dir();
            let base = root.parent().unwrap();
            assert_eq!(root.file_name().unwrap(), "build");
            assert_eq!(env::temp_dir().canonicalize().unwrap(), base.join("temp").canonicalize().unwrap());
            for (key, name) in [("USERPROFILE", "home"), ("APPDATA", "roaming"), ("LOCALAPPDATA", "local")] {
                assert_eq!(PathBuf::from(env::var_os(key).unwrap()), base.join(name));
            }
        }
        let lab = operator_lab(layout_by_seat());
        let w = &lab.world;
        let mut launch = Command::new(w.install.join(CONSOLE_ENTRY));
        launch
            .arg("--config")
            .arg(&w.config)
            .envs(w.env());
        if visible {
            launch.env("BT_DEBUG_AUTOSTART_KEY", "BT291-window-no-registry");
        }
        let mut entry = launch
            .env("BT_DEBUG_SUPERVISOR_RUN", &lab.run)
            .env_remove("BT_DEBUG_TRAY_PICKS")
            .env_remove("BT_DEBUG_UPDATE_DIE_AT")
            .creation_flags(CREATE_NEW_CONSOLE)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let expected = visible.then(|| window_writer(&lab, &entry));
        let pid = w.wait_serving(OLD);
        let first = lab.sample(pid, 0);
        let writer = identity(&first[0]["host"]);
        if let Some(expected) = expected {
            assert_eq!(writer, expected);
        }
        assert_eq!(
            lab.read(&format!("host-{pid}.json")).unwrap()["console"],
            true
        );
        next_sample(&lab, &first);
        assert!(lab.read("quit").is_none());
        if visible {
            confirm_window(&lab, &mut entry, writer);
        }
        println!(
            "BT291_WINDOW {}",
            json!({"run":lab.run,"entry":entry.id(),"host":writer,"close_now":true})
        );
        observe(&lab, || {
            lab.read("window-closed").is_some() || !writer.is_running()
        });
        // Wait only to collect evidence. Late receipts cannot replace the
        // dying writer's own record that the holders had already exited.
        let deadline = Instant::now() + Duration::from_secs(25);
        while (writer.is_running() || !stopped(&first)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        let matches_writer = |name| lab.read(name).as_ref() == Some(&first[0]["host"]);
        let reads: Vec<_> = (0..lab.count())
            .map(|i| {
                let row = lab.read(&format!("read-quit-{i}.json"))?;
                (row["writer"] == first[0]["host"] && row["holder"] == first[i]["holder"])
                    .then(|| row["writer_alive"].as_bool())
                    .flatten()
            })
            .collect();
        let drained: Vec<_> = (0..lab.count())
            .map(|i| {
                lab.read(&format!("ended-{i}.json"))
                    .is_some_and(|r| r["drained"] == true && r["reason"] == "quit")
            })
            .collect();
        let event = matches_writer("window-closed");
        let quit = matches_writer("quit");
        let in_time = matches_writer("grace-complete");
        let status = window_result(event, quit, &reads, in_time);
        println!(
            "BT291_WINDOW {}",
            json!({"run":lab.run,"writer":writer,"close_event":event,
            "quit":quit,"alive_at_read":reads,"drained":drained,"grace_complete":in_time,
            "writer_alive":writer.is_running(),"all_gone":stopped(&first),"status":status})
        );
        assert_eq!(status, "within-grace");
        assert_quit(&lab, &first);
        wait_for("host and launcher exit", Duration::from_secs(20), || {
            !writer.is_running() && entry.try_wait().unwrap().is_some()
        });
        println!(
            "BT291_WINDOW {}",
            json!({"close_event":true,"drained":lab.seats,"by_seat":lab.by_seat})
        );
    }

    #[test]
    #[ignore = "requires two disposable logons on the same Windows machine"]
    fn wait_for_second_logon() {
        check_driver();
        let lab = operator_lab(layout_by_seat());
        let mut host = lab.launch();
        let first = lab.sample(lab.world.wait_serving(OLD), 0);
        let holder = identity(&first[0]["holder"]);
        // Only one pipe instance. Free it by ending the host alone.
        kill_writer(&lab, &first);
        host.child.wait().unwrap();
        let before = next_sample(&lab, &first);
        control(&lab, holder, "before");
        println!("Use the second logon now. Return here and type done.");
        let (send, recv) = mpsc::channel();
        thread::spawn(move || {
            let mut answer = String::new();
            let _ = std::io::stdin().read_line(&mut answer);
            let _ = send.send(answer.trim() == "done");
        });
        observe(&lab, || match recv.try_recv() {
            Ok(true) => true,
            Err(mpsc::TryRecvError::Empty) => false,
            _ => panic!("operator input unavailable, no result"),
        });
        control(&lab, holder, "after");
        next_sample(&lab, &before);
        let mut successor = lab.launch();
        let current = lab.sample(lab.world.wait_serving(OLD), 0);
        check_progress(&before, &current);
        lab.world.pick("quit");
        assert_quit(&lab, &current);
        successor.child.wait().unwrap();
    }

    #[test]
    #[ignore = "run by the operator in the second logon, open only"]
    fn second_logon_open() {
        check_driver();
        assert_eq!(env::var("BT291_DISPOSABLE").as_deref(), Ok("yes"));
        let run = uuid::Uuid::parse_str(&env::var("BT291_RUN").unwrap()).unwrap();
        let expected = env::var("BT291_HOLDER_PID")
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let status = open_pipe(run, expected);
        println!(
            "BT291_PIPE {}",
            json!({"run":run,"phase":"second","expected":expected,"status":status})
        );
        assert_eq!(status, "denied");
    }
}
