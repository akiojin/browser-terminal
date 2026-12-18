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

fn check_screen(p: &Value, boundary: &Value, text: usize) {
    let mut terminal = Command::new("node")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spikes/291/screen.cjs"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    serde_json::to_writer(
        terminal.stdin.take().unwrap(),
        &json!({
            "digest":p["digest"],"origin":p["origin"],"boundary":boundary,"text":text
        }),
    )
    .unwrap();
    assert!(
        terminal.wait().unwrap().success(),
        "replayed screen mismatch"
    );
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
        check_screen(p, &first["picture"]["out"], 0);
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

// Same mixed stream in both placements. The first image is committed,
// the second has started and the third is emitted entirely without a host.
#[test]
fn comparison_absent_output() {
    const SEAT: usize = 8 * 1024 * 1024;
    for text in [SEAT - 4096, 64 * 1024 + 1, SEAT + 65537] {
        for by_seat in [true, false] {
            for extract in ["host", "holder"] {
                absent_output(by_seat, extract, text, SEAT);
            }
        }
    }
}

fn absent_output(by_seat: bool, extract: &str, text: usize, limit: usize) {
    use sha2::{Digest, Sha256};
    let lab = Lab::new(by_seat, 2, extract);
    let mut guide = picture_input::input().0;
    guide.end += text;
    guide.text = text;
    let mark = |name: &str| fs::write(lab.dir.join(name), []).unwrap();
    fs::write(
        lab.dir.join("probe-images"),
        serde_json::to_vec(&guide).unwrap(),
    )
    .unwrap();
    let mut host = lab.launch();
    let pid = lab.world.wait_serving(OLD);
    let before = lab.sample(pid, 0);
    mark("send-first");
    let first = picture(&lab, pid, "first");
    mark("send-half");
    let mid = picture(&lab, pid, "partial");
    let committed = &first["picture"];
    assert_eq!(mid["picture"]["raw_safe"], guide.first);
    assert_eq!(mid["picture"]["out"], committed["out"]);
    assert!(identity(&before[0]["host"]).kill());
    host.child.wait().unwrap();
    assert!(lab.world.who().is_none());
    mark("send-rest");
    wait_for(
        "drain mixed output without a host",
        Duration::from_secs(30),
        || lab.dir.join("wire-complete").exists(),
    );
    let away = lab.read("wire-complete").unwrap();
    assert!(lab.world.who().is_none());
    let mut next = lab.launch();
    let new_pid = lab.world.wait_serving(OLD);
    assert_ne!(pid, new_pid);
    let origin = committed["origin"].as_u64().unwrap();
    let reference = |i: u64| {
        format!(
            "\x1b]7373;bt;image;{};256;256;auto;auto;1;0\x07",
            origin + i
        )
    };
    let prefix = format!("~before{}between", reference(1));
    let suffix = format!("{}next{}after", reference(2), reference(3));
    assert_eq!(committed["out"], prefix.len());
    let raw = extract == "host";
    let start = if raw { guide.first } else { prefix.len() };
    let advanced = if raw {
        guide.end - guide.first
    } else {
        suffix.len() + text
    };
    let lost = advanced.saturating_sub(limit);
    let phase = if lost == 0 { "complete" } else { "recovered" };
    let end = picture(&lab, new_pid, phase);
    let p = &end["picture"];
    assert_eq!(p["seen"], guide.end);
    assert_eq!(p["evicted"], lost);
    assert_eq!(p["resumed_from"], prefix.len());
    assert_eq!(away["pending"], advanced.min(limit));
    assert_eq!(away["lost"], lost);
    if lost == 0 {
        let expected = Sha256::new()
            .chain_update(&prefix)
            .chain_update(&suffix)
            .chain_update(picture_input::text(text))
            .finalize();
        assert_eq!(p["digest"], format!("{expected:x}"));
        assert_eq!(p["exact"], true);
        check_screen(p, &committed["out"], text);
        assert_eq!(p["last_id"], origin + 3);
        assert_eq!(p["out"], prefix.len() + suffix.len() + text);
        assert_eq!(p["raw_safe"], guide.end);
        assert_eq!(p["pixels_ok"], true);
        assert_eq!(p["cached"], if raw { 2 } else { 3 });
        assert_eq!(p["raw_transferred"], if raw { advanced } else { 0 });
        assert_eq!(p["cooked_transferred"], if raw { 0 } else { advanced });
    } else {
        // The retained raw tail can begin inside image 3. Its remaining
        // base64 and terminator must not be rendered as terminal text.
        let kept_text = text.min(limit);
        let safe = if text < limit { 5 + text } else { kept_text };
        let skipped = limit - safe;
        let mut expected = Sha256::new().chain_update(&prefix);
        if text < limit {
            expected.update(b"after");
        }
        expected.update(&picture_input::text(text)[text - kept_text..]);
        assert_eq!(p["digest"], format!("{:x}", expected.finalize()));
        assert_eq!(p["gap"], json!([start, start + lost + skipped]));
        assert_eq!(p["lost"], lost + skipped);
        assert_eq!(p["skipped"], skipped);
        assert_eq!(p["notices"], 1);
        assert_eq!(p["input_hold"], "unproven terminal state after output loss");
        assert_eq!(p["unit"], if raw { "raw" } else { "converted" });
        assert_eq!(p["raw_safe"], guide.end);
        assert_eq!(p["raw_transferred"], if raw { safe } else { 0 });
        assert_eq!(p["cooked_transferred"], if raw { 0 } else { safe });
    }
    // Observe the NEXT packet, after the holder received the decision.
    wait_for(
        "continue after receipt or hold",
        Duration::from_secs(8),
        || {
            lab.read("link-0.json").is_some_and(|v| {
                v["host"]["pid"] == new_pid
                    && v["seats"][0]["seq"].as_u64() > end["seats"][0]["seq"].as_u64()
                    && v["picture"]["pending"] == 0
            })
        },
    );
    let after = lab.sample(new_pid, 0);
    check_progress(&before, &after);
    let again = &after[0]["picture"];
    for key in [
        "phase",
        "digest",
        "out",
        "raw_safe",
        "lost",
        "gap",
        "raw_transferred",
        "cooked_transferred",
    ] {
        assert_eq!(again[key], p[key], "{key}");
    }
    println!(
        "BT291_BACKLOG {}",
        json!({"by_seat":by_seat,"extract":extract,"text":text,
        "phase":phase,"advanced":advanced,"evicted":lost,"lost":p["lost"],"skipped":p["skipped"],"gap":p["gap"],"pending":away["pending"],"remaining":again["pending"],
        "rss_before":mid["rss"],"rss_away":away["rss"],"rss_after":end["rss"],
        "raw_transferred":p["raw_transferred"],"cooked_transferred":p["cooked_transferred"]})
    );
    lab.world.pick("quit");
    assert_eq!(next.exit_code(Duration::from_secs(20)), Some(0));
    wait_for("backlog workers", Duration::from_secs(15), || {
        stopped(&before)
    });
}

#[path = "cut_test.rs"]
mod cut_test;
