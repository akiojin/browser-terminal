//! Repeat the ten-PTY workload with a shared ring. Use the same fixed
//! entry, process identity checks and suspension guard as the reservation test.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Case {
    Normal,
    Frozen,
    OwnerGone,
    ManagerGone,
    Concurrent,
    AfterReserve,
    MidWrite,
}

fn compare_shared(by_seat: bool, case: Case, extraction: &str) {
    let lab = Lab::new(by_seat, 10, extraction);
    let mark = |name: &str| fs::write(lab.dir.join(name), []).unwrap();
    mark("probe-pressure");
    mark("probe-shared");
    let interrupt = matches!(case, Case::AfterReserve | Case::MidWrite);
    if interrupt {
        mark(if case == Case::AfterReserve {
            "cut-reserved"
        } else {
            "cut-writing"
        });
    }
    if case == Case::Concurrent {
        mark("probe-concurrent");
    }
    let mut host = lab.launch();
    let before = lab.sample(lab.world.wait_serving(OLD), 0);
    assert!(lab.dir.join("unlinked").is_file());
    let holder = |i: usize| identity(&before[i]["holder"]);
    let manager = lab.count() - 1;
    for i in 0..lab.count() {
        let exe = browser_terminal::update::process::image_path(holder(i).pid).unwrap();
        assert!(exe
            .canonicalize()
            .unwrap()
            .starts_with(lab.world.install.canonicalize().unwrap().join("holders")));
    }
    assert!(identity(&before[0]["host"]).kill());
    host.child.wait().unwrap();
    assert!(lab.world.who().is_none());

    let progress = |i: usize, slot: usize, count: u64| {
        wait_for(
            &format!("holder {i} observing seat {slot}"),
            Duration::from_secs(30),
            || {
                lab.read(&format!("progress-{i}.json")).is_some_and(|v| {
                    v["holder"] == before[i]["holder"] && v["counts"][slot] == count
                })
            },
        );
    };
    for seat in 0..8 {
        mark(&format!("load-{seat}"));
        if seat == 7 && case == Case::Concurrent {
            // Both producers have written their first halves. Neither has
            // finished, and a single gate releases both second halves.
            progress(manager, 7, BLOCK / 2);
            progress(manager, 8, BLOCK / 2);
        } else {
            progress(manager, seat, BLOCK);
        }
    }
    let full = lab.read(&format!("progress-{manager}.json")).unwrap();
    assert_eq!(
        full["counts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_u64().unwrap())
            .sum::<u64>(),
        AREA
    );
    let at_limit = away_sample(&lab, 1);
    if interrupt {
        interrupt_writer(&lab, &before, &at_limit, case, extraction);
        return;
    }
    let mut frozen = (case == Case::Frozen).then(|| Frozen::stop(holder(0)));
    if matches!(case, Case::OwnerGone | Case::ManagerGone) {
        let i = if case == Case::OwnerGone { 0 } else { manager };
        assert!(holder(i).kill());
        wait_for("lost PTYs", Duration::from_secs(15), || {
            stopped(&before[i..=i])
        });
        if !by_seat {
            assert!(stopped(&before));
            assert!(!lab.dir.join("scan.json").exists());
            println!(
                "BT291_SHARED {}",
                json!({"by_seat":by_seat,"case":format!("{case:?}"),
                "extract":extraction,"lost_ptys":10,"confirmed_before_exit":AREA,
                "observer_survived":false})
            );
            return;
        }
    }
    let observer = if by_seat { 8 } else { 0 };
    let start = Instant::now();
    mark("load-8");
    if !by_seat && frozen.is_some() {
        std::thread::sleep(Duration::from_millis(500));
        assert!(frozen.as_ref().unwrap().stopped());
        assert_eq!(lab.read("progress-0.json").unwrap()["counts"][8], 0);
        drop(frozen.take());
    }
    progress(observer, 8, BLOCK);
    progress(observer, 7, BLOCK);
    let ms = start.elapsed().as_millis();
    // Observe every runnable PTY again, including the seats that finished
    // their measured burst before the fault. Ignore no lost counter.
    std::thread::sleep(Duration::from_millis(250));
    mark("sample-2");
    let mut continued = 0;
    for (i, initial) in at_limit.iter().enumerate() {
        if by_seat
            && ((i == 0 && matches!(case, Case::Frozen | Case::OwnerGone))
                || (i == manager && case == Case::ManagerGone))
        {
            continue;
        }
        let name = format!("away-2-{i}.json");
        wait_for("continuing producers", Duration::from_secs(10), || {
            lab.read(&name).is_some()
        });
        check_progress(std::slice::from_ref(initial), &[lab.read(&name).unwrap()]);
        continued += initial["seats"].as_array().unwrap().len();
    }
    if let Some(guard) = &frozen {
        assert!(guard.stopped());
    }
    assert!(lab.world.who().is_none());

    // A surviving holder scans the actual bytes, including those written by
    // other processes. Neither their contents nor their hashes are printed.
    mark("scan");
    wait_for("shared ring verification", Duration::from_secs(45), || {
        lab.read("scan.json").is_some()
    });
    let result = lab.read("scan.json").unwrap();
    assert!(result["scan_us"].as_u64().unwrap() > 0);
    assert_eq!(result["holder"], before[observer]["holder"]);
    let rows = result["seats"].as_array().unwrap();
    assert_eq!(rows.len(), 10);
    let mut kept = 0;
    for (i, r) in rows.iter().enumerate() {
        let s = if by_seat {
            &before[i]["seats"][0]
        } else {
            &before[0]["seats"][i]
        };
        assert_eq!(r["birth"], s["birth"]);
        assert_eq!(r["read"], if i == 9 { 0 } else { BLOCK });
        let len = if (1..=8).contains(&i) { BLOCK } else { 0 };
        assert_eq!(r["pending"], len);
        let expected = vec![b'a' + i as u8; len as usize];
        assert_eq!(r["digest"], format!("{:x}", Sha256::digest(expected)));
        if i == 0 {
            assert_eq!(
                r["notice"],
                json!({"from":0, "evicted_to":BLOCK,"resume":null})
            );
        } else {
            assert!(r["notice"].is_null());
        }
        kept += r["pending"].as_u64().unwrap();
    }
    assert_eq!(kept, AREA);
    if let Some(guard) = &frozen {
        assert!(guard.stopped());
    }
    let stayed_frozen = frozen.is_some();
    if stayed_frozen {
        // A returning peer must see the same lost prefix and all eight
        // surviving streams, even though it never received a release request.
        mark("rescan");
        drop(frozen.take());
        wait_for("resumed holder scan", Duration::from_secs(45), || {
            lab.read("rescan.json").is_some()
        });
        let second = lab.read("rescan.json").unwrap();
        assert_eq!(second["holder"], before[0]["holder"]);
        assert_eq!(second["seats"], result["seats"]);
    }
    println!(
        "BT291_SHARED {}",
        json!({"by_seat":by_seat,"case":format!("{case:?}"),
        "extract":extraction,"read":9*BLOCK,"kept":kept,"notice":rows[0]["notice"],
        "lost_seat":0,"verified":8,"ninth_ms":ms,"frozen_at_completion":stayed_frozen,
        "continued":continued,"rescan":stayed_frozen,
        "mapped_bytes":result["mapped_bytes"],"scan_us":result["scan_us"],"rss_at_limit":rss_at_limit(&at_limit)})
    );
    mark("quit");
    wait_for("shared holders and PTYs", Duration::from_secs(25), || {
        stopped(&before)
    });
}

fn matrix(extraction: &str) {
    for by_seat in [true, false] {
        for case in [
            Case::Normal,
            Case::Frozen,
            Case::OwnerGone,
            Case::ManagerGone,
            Case::Concurrent,
        ] {
            compare_shared(by_seat, case, extraction);
        }
    }
}

#[test]
fn comparison_shared_ring() {
    matrix("host");
}

#[test]
#[ignore = "second extraction placement for the ten-seat comparison"]
fn comparison_shared_converted() {
    matrix("holder");
}

// Measure the existing ring's failure boundary. Never infer a missing
// range from the driver's fault marker or report an empty loss list.
fn interrupt_writer(lab: &Lab, before: &[Value], full: &[Value], case: Case, extraction: &str) {
    let by_seat = lab.by_seat;
    let writer = if by_seat { 8 } else { 0 };
    let mark = |name: &str| fs::write(lab.dir.join(name), []).unwrap();
    mark("load-8");
    wait_for(
        "ninth writer inside a ticket",
        Duration::from_secs(15),
        || {
            lab.read("cut.json").is_some()
                || lab
                    .read(&format!("progress-{writer}.json"))
                    .is_some_and(|v| v["counts"][8] == BLOCK)
        },
    );
    let cut = lab.read("cut.json").expect("missing write boundary");
    assert_eq!(cut["holder"], before[writer]["holder"]);
    let start = cut["start"].as_u64().unwrap();
    let len = cut["len"].as_u64().unwrap();
    let written = cut["written"].as_u64().unwrap();
    assert!(start >= AREA && len >= 2 && start + len <= AREA + BLOCK);
    assert_eq!(
        written,
        if case == Case::AfterReserve {
            0
        } else {
            len / 2
        }
    );
    let holder = identity(&before[writer]["holder"]);
    assert!(holder.kill());
    wait_for(
        "interrupted holder and children",
        Duration::from_secs(15),
        || stopped(&before[writer..=writer]),
    );
    let mut continued = 0;
    if by_seat {
        // An entire later block has to pass the limit after the death.
        mark("load-9");
        wait_for("tenth producer", Duration::from_secs(30), || {
            lab.read("progress-9.json")
                .is_some_and(|v| v["counts"][9] == BLOCK)
        });
        std::thread::sleep(Duration::from_millis(250));
        mark("sample-2");
        for (i, prior) in full.iter().enumerate().filter(|(i, _)| *i != writer) {
            let name = format!("away-2-{i}.json");
            wait_for("surviving child", Duration::from_secs(5), || {
                lab.read(&name).is_some()
            });
            check_progress(std::slice::from_ref(prior), &[lab.read(&name).unwrap()]);
            continued += 1;
        }
        assert_eq!(continued, 9);
        mark("scan");
        wait_for("incomplete scan", Duration::from_secs(45), || {
            lab.read("scan.json").is_some()
        });
        let report = lab.read("scan.json").unwrap();
        assert_eq!(report["holder"], before[9]["holder"]);
        assert_eq!(report["status"], "blocked");
        assert!(report.get("seats").is_none());
        assert_eq!(report["issued"], start + len + BLOCK);
        assert_eq!(report["published"], start + BLOCK);
        mark("quit");
        wait_for("other holders", Duration::from_secs(25), || stopped(before));
    } else {
        assert!(stopped(before));
        assert!(!lab.dir.join("scan.json").exists());
    }
    assert!(lab.world.who().is_none());
    println!(
        "BT291_CUT {}",
        json!({"by_seat":by_seat,"case":format!("{case:?}"),"extract":extraction,
        "continued":continued,"ticket":len,"written":written,"before_ticket":start-AREA,
        "next_read":if by_seat {BLOCK} else {0},"scan":if by_seat {"blocked"} else {"gone"}})
    );
}

fn interrupted_publication(extraction: &str) {
    for by_seat in [true, false] {
        for case in [Case::AfterReserve, Case::MidWrite] {
            compare_shared(by_seat, case, extraction);
        }
    }
}

#[test]
fn comparison_interrupted_publication_host() {
    interrupted_publication("host");
}

#[test]
#[ignore = "repeat the four interruptions with extraction in the holder"]
fn comparison_interrupted_publication_holder() {
    interrupted_publication("holder");
}
