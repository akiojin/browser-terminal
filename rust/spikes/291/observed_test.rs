// Compare actual renderer output under the 8 MiB limit. ConPTY can
// withhold an unfinished OSC and rewrite the text after the last image.
use super::picture_input as fixture;
use super::*;

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "cross-check the variable-length ConPTY workload"
)]
fn comparison_observed_backlog() {
    const M: usize = 8 * 1024 * 1024;
    for text in [65537, M - 4096, M + 65537, 0] {
        for by_seat in [true, false] {
            for extract in ["host", "holder"] {
                measure(text, by_seat, extract);
            }
        }
    }
}

fn measure(text: usize, by_seat: bool, extract: &str) {
    let raw = extract == "host";
    let lab = Lab::new(by_seat, 2, extract);
    let mark = |s: &str| fs::write(lab.dir.join(s), []).unwrap();
    let mut guide = fixture::input().0;
    guide.text = text;
    guide.end += text;
    let save = |g: &fixture::Guide| {
        fs::write(lab.dir.join("probe-images"), serde_json::to_vec(g).unwrap()).unwrap()
    };
    save(&guide);
    mark("probe-observed");
    let mut host = lab.launch();
    let pid = lab.world.wait_serving(OLD);
    let before = lab.sample(pid, 0);
    mark("send-first");
    let picture = |pid, phase: &str| {
        let mut last = Value::Null;
        let start = Instant::now();
        loop {
            if let Some(v) = lab.read("link-0.json") {
                if v["host"]["pid"] == pid && v["picture"]["phase"] == phase {
                    return v["picture"].clone();
                }
                last = v["picture"].clone();
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "waiting for {phase}, last={last}"
            );
            std::thread::sleep(Duration::from_millis(80));
        }
    };
    let first = picture(pid, "first");
    assert_eq!(first["cached"], 1);
    assert_eq!(first["pixels_ok"], true);
    mark("send-half");
    wait_for("half written below shell", Duration::from_secs(10), || {
        lab.dir.join("wrote-half").exists()
    });
    std::thread::sleep(Duration::from_millis(500));
    let mid = lab.read("link-0.json").unwrap();
    assert_eq!(mid["picture"]["raw_safe"], guide.first);
    assert_eq!(mid["picture"]["last_id"], first["last_id"]);
    assert!(identity(&before[0]["host"]).kill());
    host.child.wait().unwrap();
    assert!(lab.world.who().is_none());
    mark("send-rest");
    wait_for("physical end sentinel", Duration::from_secs(60), || {
        lab.dir.join("wire-complete").exists()
    });
    let away = lab.read("wire-complete").unwrap();
    assert!(lab.world.who().is_none());
    let measured = away["observed"].as_u64().unwrap() as usize;
    if cfg!(target_os = "macos") {
        assert_eq!(measured, guide.end);
    }
    guide.end = measured;
    save(&guide);
    let advanced = away["advanced"].as_u64().unwrap();
    let lost = advanced.saturating_sub(8 * 1024 * 1024);
    assert_eq!(away["pending"], advanced - lost);
    assert_eq!(away["lost"], lost);
    let mut next = lab.launch();
    let pid = lab.world.wait_serving(OLD);
    let after = picture(pid, if lost == 0 { "complete" } else { "recovered" });
    assert_eq!(after["raw_safe"], measured);
    assert_eq!(after["digest"], away["expected"]);
    assert_eq!(after["origin"], first["origin"]);
    assert_eq!(after["evicted"], lost);
    assert_eq!(after["pixels_ok"], true);
    let skipped = after["skipped"].as_u64().unwrap();
    let transferred = after[if raw {
        "raw_transferred"
    } else {
        "cooked_transferred"
    }]
    .as_u64()
    .unwrap();
    assert_eq!(transferred + lost + skipped, advanced);
    if lost == 0 {
        assert_eq!(after["notices"], 0);
        assert_eq!(after["cached"], if raw { 2 } else { 3 });
        assert_eq!(after["last_id"], first["origin"].as_u64().unwrap() + 3);
        if text == 0 {
            assert_eq!(after["exact"], true);
        }
    } else {
        assert_eq!(after["notices"], 1);
        assert!(after["input_hold"].is_string());
        let start = if raw {
            guide.first as u64
        } else {
            first["out"].as_u64().unwrap()
        };
        assert_eq!(after["gap"], json!([start, start + lost + skipped]));
        assert_eq!(after["lost"], lost + skipped);
    }
    wait_for("observed suffix released", Duration::from_secs(15), || {
        lab.read("link-0.json").is_some_and(|v| {
            v["host"]["pid"] == pid
                && v["picture"]["pending"] == 0
                && v["seats"][0]["seq"].as_u64() > mid["seats"][0]["seq"].as_u64()
        })
    });
    let rows = lab.sample(pid, 0);
    check_progress(&before, &rows);
    let end = &rows[0]["picture"];
    assert_eq!(end["notices"], after["notices"]);
    assert_eq!(end["digest"], after["digest"]);
    println!(
        "BT291_OBSERVED {}",
        json!({"by_seat":by_seat,"extract":extract,"text":text,
        "mid":mid["picture"]["seen"],"observed":measured,"advanced":advanced,"rss":away["rss"],
        "evicted":lost,"skipped":skipped,"lost":after["lost"],"gap":after["gap"],"transferred":transferred,
        "notices":end["notices"],"remaining":end["pending"]})
    );
    lab.world.pick("quit");
    assert_eq!(next.exit_code(Duration::from_secs(25)), Some(0));
    wait_for("observed workers", Duration::from_secs(20), || {
        stopped(&before)
    });
}
