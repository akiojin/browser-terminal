//! BT-008 FR-17: crash the process which actually has a partial OSC.
use super::*;

#[path = "picture_input.rs"]
mod picture_input;

fn picture(lab: &Lab, pid: u32, phase: &str) -> Value {
    let mut last = None;
    let until = Instant::now() + Duration::from_secs(12);
    loop {
        if let Some(link) = lab.read("link-0.json") {
            if link["host"]["pid"] == pid && link["picture"]["phase"] == phase {
                return link;
            }
            last = Some(link["picture"].clone());
        }
        assert!(
            Instant::now() < until,
            "missing image phase {phase}, last={last:?}, disconnect={:?}",
            lab.read("disconnected-0.json")
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn comparison_image_extraction() {
    for by_seat in [true, false] {
        for extract in ["host", "holder"] {
            for fault in ["none", "host", "holder"] {
                measure(by_seat, extract, fault);
            }
        }
    }
}

fn measure(by_seat: bool, extract: &str, fault: &str) {
    let lab = Lab::new(by_seat, 2, extract);
    let mark = |name: &str| fs::write(lab.dir.join(name), []).unwrap();
    let guide = picture_input::input().0;
    fs::write(
        lab.dir.join("probe-images"),
        serde_json::to_vec(&guide).unwrap(),
    )
    .unwrap();
    let mut host = lab.launch();
    let mut pid = lab.world.wait_serving(OLD);
    let before = lab.sample(pid, 0);
    let baseline = picture(&lab, pid, "idle");
    mark("send-first");
    let first = picture(&lab, pid, "first");
    assert_eq!(first["picture"]["cached"], 1);
    mark("send-half");
    let mid = picture(&lab, pid, "partial");
    assert_eq!(mid["picture"]["partial"], true);
    assert_eq!(mid["picture"]["seen"], guide.half);
    assert_eq!(first["picture"]["raw_safe"], guide.first);
    assert_eq!(
        mid["picture"]["extractor_pid"],
        if extract == "host" {
            json!(pid)
        } else {
            before[0]["holder"]["pid"].clone()
        }
    );
    assert_eq!(mid["picture"]["last_id"], first["picture"]["last_id"]);
    assert_eq!(mid["picture"]["raw_safe"], first["picture"]["raw_safe"]);
    assert_eq!(mid["picture"]["out"], first["picture"]["out"]);
    if fault == "holder" {
        let target = identity(&before[0]["holder"]);
        let exe = browser_terminal::update::process::image_path(target.pid).unwrap();
        assert!(exe
            .canonicalize()
            .unwrap()
            .starts_with(lab.world.install.canonicalize().unwrap().join("holders")));
        assert!(target.kill());
        wait_for("lost holder descendants", Duration::from_secs(15), || {
            stopped(&before[..1])
        });
        wait_for("loss signalled", Duration::from_secs(8), || {
            lab.read("disconnected-0.json").is_some()
        });
        assert_eq!(lab.world.who().unwrap().1, pid);
        check_progress(&before[1..], &lab.sample(pid, 1));
        assert_eq!(
            lab.read("link-0.json").unwrap()["picture"]["phase"],
            "partial"
        );
        println!(
            "BT291_IMAGE {}",
            json!({"by_seat":by_seat,"extract":extract,"fault":fault,"lost":before[0]["seats"].as_array().unwrap().len(),"complete":false})
        );
    } else {
        if fault == "host" {
            assert!(identity(&before[0]["host"]).kill());
            host.child.wait().unwrap();
            assert!(lab.world.who().is_none());
        }
        mark("send-rest");
        if fault == "host" {
            wait_for(
                "complete OSC read before launching successor",
                Duration::from_secs(8),
                || lab.dir.join("wire-complete").exists(),
            );
            assert!(lab.world.who().is_none());
            host = lab.launch();
            let next = lab.world.wait_serving(OLD);
            assert_ne!(pid, next);
            pid = next;
        }
        let end = picture(&lab, pid, "complete");
        let p = &end["picture"];
        assert_eq!(p["origin"], first["picture"]["origin"]);
        assert_eq!(
            p["last_id"].as_u64().unwrap(),
            p["origin"].as_u64().unwrap() + 3
        );
        assert_eq!(
            p["cached"],
            if fault == "host" && extract == "host" {
                2
            } else {
                3
            }
        );
        assert_eq!(p["raw_safe"], guide.end);
        assert_eq!(p["exact"], true);
        let mut terminal = Command::new("node")
            .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spikes/291/screen.cjs"))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(
            terminal.stdin.take().unwrap(),
            &json!({
                "digest":p["digest"],"origin":p["origin"],"boundary":first["picture"]["out"]
            }),
        )
        .unwrap();
        assert!(
            terminal.wait().unwrap().success(),
            "replayed screen mismatch"
        );
        let expected_raw = if extract == "holder" {
            0
        } else if fault == "host" {
            guide.end - guide.first
        } else {
            guide.end
        };
        assert_eq!(p["raw_transferred"], expected_raw);
        assert_eq!(p["pixels_ok"], true);
        assert_eq!(p["missing_first"], fault == "host" && extract == "host");
        assert_eq!(p["partial"], false);
        assert!(p["raw_safe"].as_u64().unwrap() > p["out"].as_u64().unwrap());
        assert_eq!(p["lost"], 0);
        assert_eq!(
            p["resumed_from"],
            if fault == "host" {
                first["picture"]["out"].clone()
            } else {
                json!(0)
            }
        );
        wait_for(
            "counter output after the last image",
            Duration::from_secs(5),
            || {
                lab.read("link-0.json").is_some_and(|v| {
                    v["seats"][0]["seq"].as_u64() > before[0]["seats"][0]["seq"].as_u64()
                })
            },
        );
        check_progress(&before, &lab.sample(pid, 0));
        println!(
            "BT291_IMAGE {}",
            json!({"by_seat":by_seat,"extract":extract,"fault":fault,"mid_rss":[mid["picture"]["host_rss"],mid["rss"]],"before_rss":[baseline["picture"]["host_rss"],baseline["rss"]],"after_rss":[p["host_rss"],end["rss"]],"picture":p})
        );
    }
    lab.world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0));
    wait_for("image workers", Duration::from_secs(15), || {
        stopped(&before)
    });
}

// A corrupt position from a real connection cannot authorize either a
// fresh shell or an acknowledgement. The holder must still have the bytes
// when a subsequent owner retries with the original record.
#[test]
fn comparison_wrong_picture_position_holds() {
    let lab = Lab::new(true, 1, "host");
    fs::write(
        lab.dir.join("probe-images"),
        serde_json::to_vec(&picture_input::input().0).unwrap(),
    )
    .unwrap();
    let mut host = lab.launch();
    let pid = lab.world.wait_serving(OLD);
    let before = lab.sample(pid, 0);
    fs::write(lab.dir.join("send-first"), []).unwrap();
    let first = picture(&lab, pid, "first");
    assert!(identity(&before[0]["host"]).kill());
    host.child.wait().unwrap();
    fs::write(lab.dir.join("send-half"), []).unwrap();
    fs::write(lab.dir.join("send-rest"), []).unwrap();
    wait_for("wire frame", Duration::from_secs(5), || {
        lab.dir.join("wire-complete").exists()
    });
    fs::write(lab.dir.join("bad-position"), []).unwrap();
    let mut bad = lab.launch();
    let pid = lab.world.wait_serving(OLD);
    wait_for(
        "hold instead of joining an invalid position",
        Duration::from_secs(5),
        || {
            lab.read("held-0.json").is_some_and(|r| {
                r["host"]["pid"] == pid && r["reason"] == "unverifiable PTY output position"
            })
        },
    );
    assert_eq!(lab.read("link-0.json").unwrap()["host"], before[0]["host"]);
    assert!(identity(&lab.read("held-0.json").unwrap()["host"]).kill());
    bad.child.wait().unwrap();
    fs::remove_file(lab.dir.join("bad-position")).unwrap();
    let mut again = lab.launch();
    let pid = lab.world.wait_serving(OLD);
    let now = picture(&lab, pid, "complete");
    assert_eq!(now["picture"]["resumed_from"], first["picture"]["out"]);
    assert_eq!(now["picture"]["exact"], true);
    check_progress(&before, &[now]);
    lab.world.pick("quit");
    assert_eq!(again.exit_code(Duration::from_secs(20)), Some(0));
    wait_for("quit after retry", Duration::from_secs(10), || {
        stopped(&before)
    });
}
