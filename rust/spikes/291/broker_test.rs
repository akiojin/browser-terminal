// A single bounded queue fed by each holder over its own local connection.
use super::*;

#[derive(Debug, PartialEq, Clone, Copy)]
enum Case {
    Frozen,
    Manager,
    Reserved,
    Writing,
    Saved,
    Stream,
    Lost,
    Concurrent,
    Normal,
}

fn measure(separate: bool, case: Case) {
    let lab = Lab::new(separate, 10, "host");
    let mark = |s: &str| fs::write(lab.dir.join(s), []).unwrap();
    mark("probe-pressure");
    mark("probe-broker");
    mark(&format!("broker-{case:?}"));
    let mut host = lab.launch();
    let before = lab.sample(lab.world.wait_serving(OLD), 0);
    let holder = |i: usize| identity(&before[i]["holder"]);
    assert!(identity(&before[0]["host"]).kill());
    host.child.wait().unwrap();
    assert!(lab.world.who().is_none());
    assert!(lab.dir.join("broker-ready").is_file());
    let stats = || lab.read("queue.json");
    let wait = |i: usize, n: u64| {
        let start = std::time::Instant::now();
        wait_for("broker commit", Duration::from_secs(25), || {
            assert!(
                start.elapsed() < Duration::from_secs(22)
                    && lab.read(&format!("failed-{i}.json")).is_none(),
                "{case:?} {separate} {i} {n} {:?} {:?}",
                stats(),
                lab.read(&format!("error-broker-{i}.json"))
            );
            stats().is_some_and(|v| v["read"][i] == n)
        });
        let r = stats().unwrap();
        assert!(r["peak"].as_u64().unwrap() <= AREA);
        assert!(r["max"].as_u64().unwrap() <= BLOCK);
        r
    };
    for i in 0..8 {
        mark(&format!("load-{i}"));
        if i == 7 && case == Case::Concurrent {
            break;
        }
        wait(i, BLOCK);
    }
    if case == Case::Concurrent {
        for i in [7, 8] {
            wait(i, BLOCK / 2);
        }
    }
    let full = away_sample(&lab, 1);
    assert_eq!(stats().unwrap()["used"], AREA);
    let rss = rss_at_limit(&full);
    let mut frozen = (case == Case::Frozen).then(|| Frozen::stop(holder(0)));
    let cut = matches!(case, Case::Reserved | Case::Writing);
    let killed = match case {
        Case::Manager => Some(lab.count() - 1),
        Case::Lost => Some(0),
        Case::Writing | Case::Reserved => Some(if separate { 8 } else { 0 }),
        _ => None,
    };
    if cut {
        mark("load-8");
        wait_for("incomplete frame", Duration::from_secs(10), || {
            lab.dir.join("cut-broker").is_file()
        });
    }
    if let Some(i) = killed {
        assert!(holder(i).kill());
        wait_for("lost holder", Duration::from_secs(10), || {
            stopped(&before[i..=i])
        });
        if !separate {
            assert!(stopped(&before));
            println!("BT291_BROKER {case:?} area stopped all, last snapshot stale");
            return;
        }
    }
    if case == Case::Saved {
        mark("release-1");
        wait_for("free saved slot", Duration::from_secs(10), || {
            stats().unwrap()["used"] == 7 * BLOCK
        });
    }
    if cut {
        mark("load-9");
    } else {
        mark("load-8");
    }
    if let Some(guard) = frozen.take() {
        std::thread::sleep(Duration::from_millis(350));
        assert!(guard.stopped());
        if separate {
            wait(8, BLOCK);
        } else {
            assert_eq!(stats().unwrap()["read"][8], 0);
        }
        drop(guard);
    }
    if case == Case::Manager {
        wait_for("loss after ledger death", Duration::from_secs(15), || {
            lab.read("failed-8.json")
                .is_some_and(|r| r["discarded"] == BLOCK)
        });
        assert_eq!(stats().unwrap()["read"][8], 0);
        println!("BT291_BROKER Manager separate read 8 MiB; ledger and 64 MiB lost");
        return;
    }
    let (seat, n) = match case {
        Case::Stream => (8, 3 * BLOCK + 1),
        Case::Reserved | Case::Writing => (9, BLOCK),
        _ => (8, BLOCK),
    };
    if case == Case::Concurrent {
        wait(7, BLOCK);
    }
    let r = wait(seat, n);
    assert_eq!(r["used"], AREA);
    assert_eq!(r["lost"][0], if case == Case::Saved { 0 } else { BLOCK });
    assert_eq!(r["lost"][seat], n - BLOCK);
    assert_eq!(r["pending"][seat], BLOCK);
    if cut {
        assert_eq!(r["read"][8], 0);
        let cut_record = &r["uncommitted"];
        assert_eq!(cut_record["seat"], 8);
        let ticket = cut_record["ticket"].as_u64().unwrap();
        assert!(ticket > 0 && ticket < r["issued"].as_u64().unwrap());
        let len = cut_record["len"].as_u64().unwrap();
        assert!(len > 1);
        assert_eq!(
            cut_record["received"],
            if case == Case::Writing { len / 2 } else { 0 }
        );
    }
    if case == Case::Saved {
        assert_eq!(r["pending"][1], 0);
    }
    if case == Case::Concurrent {
        assert_eq!(r["pending"][7], BLOCK);
    }
    for (i, row) in before.iter().enumerate() {
        if killed != Some(i) {
            assert!(identity(&row["holder"]).is_running());
        }
    }
    println!(
        "BT291_BROKER {}",
        json!({"case":format!("{case:?}"),"separate":separate,"rss":rss,"result":r})
    );
}

// Deliberately start with the known counterexamples.
#[test]
#[ignore = "eighteen ten-PTY measurements on macOS"]
fn comparison_broker() {
    for case in [
        Case::Frozen,
        Case::Manager,
        Case::Reserved,
        Case::Writing,
        Case::Saved,
        Case::Stream,
        Case::Lost,
        Case::Concurrent,
        Case::Normal,
    ] {
        for separate in [true, false] {
            measure(separate, case);
        }
    }
}
