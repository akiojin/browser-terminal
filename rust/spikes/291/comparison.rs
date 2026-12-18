//! BT-008 FR-17/18. The driver starts only the fixed entry. In particular,
//! it cannot rescue the experiment by starting a holder of its own.
use super::*;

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
        let until = Instant::now() + Duration::from_secs(if cfg!(windows) { 90 } else { 15 });
        loop {
            let records: Vec<_> = (first..self.count())
                .filter_map(|i| self.read(&format!("link-{i}.json")))
                .filter(|r| {
                    r["host"]["pid"] == pid
                        && r["seats"].as_array().is_some_and(|s| {
                            !s.is_empty() && s.iter().all(|v| v["seq"].as_u64().unwrap_or(0) >= 3)
                        })
                })
                .collect();
            if records.len() == self.count() - first {
                return records;
            }
            assert!(
                Instant::now() < until,
                "no verified holder connection for host {pid}, got {records:?}, log {:?}",
                self.read("error.json")
                    .or_else(|| self.read("disconnected-0.json"))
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
        for i in 0..self.count() {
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
        std::thread::sleep(Duration::from_millis(600));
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
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 2, "holder");
        let mut initial = lab.launch();
        let pid = lab.world.wait_serving(OLD);
        let mut rows = lab.sample(pid, 0);
        // Disappear without asking any holder to stop. The subsequent
        // fixed entry must actually acquire the writer lock AND the port.
        assert!(identity(&rows[0]["host"]).kill());
        initial.child.wait().unwrap();
        std::thread::sleep(Duration::from_millis(600));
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
