//! External observer for the disposable FR-18 fixtures.
use super::*;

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
        let lab = Lab::new(by_seat, 2, "host");
        fs::write(lab.dir.join("operator"), []).unwrap();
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

fn kill_writer(lab: &Lab, before: &[Value]) {
    let writer = identity(&before[0]["host"]);
    let exe = browser_terminal::update::process::image_path(writer.pid).unwrap();
    assert_eq!(
        exe.canonicalize().unwrap(),
        layout::product_path(&lab.world.install, Slot::A)
            .canonicalize()
            .unwrap()
    );
    assert!(writer.kill());
}

#[test]
fn comparison_loss_during_final_save() {
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 2, "host");
        let gate = lab.dir.join("pause-during-save");
        fs::write(&gate, []).unwrap();
        let mut host = lab.launch();
        let before = lab.sample(lab.world.wait_serving(OLD), 0);
        let writer = &before[0]["host"];
        let tmp = lab.world.config_dir.join("sessions.index.json.tmp");
        let index = lab.world.config_dir.join("sessions.index.json");
        assert!(lab.read("during-save").is_none());
        assert!(lab.read("quit").is_none());
        lab.world.pick("quit");
        wait_for("final index prepared", Duration::from_secs(20), || {
            lab.read("during-save").is_some() || !identity(writer).is_running()
        });
        assert_eq!(lab.read("during-save").as_ref(), Some(writer));
        assert_eq!(lab.read("quit").as_ref(), Some(writer));
        let old = fs::read(&index).ok();
        let pending = fs::read(&tmp).unwrap();
        assert!(serde_json::from_slice::<Value>(&pending).unwrap()["sessions"].is_array());
        kill_writer(&lab, &before);
        host.child.wait().unwrap();
        assert_eq!(fs::read(&index).ok(), old);
        assert_eq!(fs::read(&tmp).unwrap(), pending);
        for (i, r) in before.iter().enumerate() {
            assert!(identity(&r["holder"]).is_running());
            assert!(!lab.dir.join(format!("ended-{i}.json")).exists());
        }
        fs::remove_file(gate).unwrap();
        assert_quit(&lab, &before);
        println!(
            "BT291_SAVE {}",
            json!({"by_seat":by_seat,"temporary_index":true,
            "host_gone_before_swap":true,"quit_before_drain":true,"drained":2})
        );
    }
}
