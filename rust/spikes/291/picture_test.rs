//! BT-008 FR-17: crash the process which actually has a partial OSC.
use super::*;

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
            for fault in ["none", "host", "extractor"] {
                if extract == "host" && fault == "extractor" {
                    continue;
                }
                measure(by_seat, extract, fault);
            }
        }
    }
}

fn measure(by_seat: bool, extract: &str, fault: &str) {
    let lab = Lab::new(by_seat, 2, extract);
    let mark = |name: &str| fs::write(lab.dir.join(name), []).unwrap();
    mark("probe-images");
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
    assert_eq!(mid["picture"]["last_id"], first["picture"]["last_id"]);
    assert_eq!(mid["picture"]["raw_safe"], first["picture"]["raw_safe"]);
    assert_eq!(mid["picture"]["out"], first["picture"]["out"]);
    if fault == "extractor" {
        let target = identity(&before[0]["holder"]);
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
        assert_eq!(p["exact"], true);
        assert_eq!(p["pixels_ok"], true);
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
        check_progress(&before, &lab.sample(pid, 0));
        println!(
            "BT291_IMAGE {}",
            json!({"by_seat":by_seat,"extract":extract,"fault":fault,"before_rss":[baseline["picture"]["host_rss"],baseline["rss"]],"after_rss":[p["host_rss"],end["rss"]],"picture":p})
        );
    }
    lab.world.pick("quit");
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0));
    wait_for("image workers", Duration::from_secs(15), || {
        stopped(&before)
    });
}
