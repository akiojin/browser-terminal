//! Observation rehearsal only. No login registration, logout or real CLI.
use super::*;

// The first link report can be sampled between two counter ticks. Bound
// the wait for a newer sample independently of the identity/gap checks.
fn wait_next(lab: &Lab, pid: u32, previous: &[Value]) {
    wait_for(
        "new output on every observed PTY",
        Duration::from_secs(10),
        || {
            previous.iter().enumerate().all(|(i, old)| {
                lab.read(&format!("link-{i}.json")).is_some_and(|v| {
                    v["host"]["pid"] == pid
                        && old["seats"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .enumerate()
                            .all(|(j, s)| {
                                v["seats"][j]["seq"].as_u64().unwrap_or(0)
                                    > s["seq"].as_u64().unwrap()
                            })
                })
            })
        },
    );
}

#[test]
#[ignore = "two real 30-second absences; no login or CLI interaction"]
fn comparison_mac_observation_rehearsal() {
    for separate in [true, false] {
        let lab = Lab::new(separate, 2, "host");
        fs::write(lab.dir.join("preflight"), []).unwrap();
        let mut host = lab.launch();
        let pid = lab.world.wait_serving(OLD);
        let live = lab.sample(pid, 0);
        let prior = identity(&live[0]["host"]);
        assert!(prior.is_running());
        lab.world.pick("stop");
        lab.world.wait_nobody_answers();
        assert!(prior.is_running());
        wait_next(&lab, pid, &live);
        let paused = away_sample(&lab, 1);
        check_progress(&live, &paused);
        lab.world.pick("start");
        assert_eq!(lab.world.wait_serving(OLD), pid);
        assert!(prior.kill());
        host.child.wait().unwrap();
        // A fresh tray starts reading this disposable script at line 1.
        // Never replay the earlier Stop/Start while trying to update.
        fs::remove_file(lab.world.picks()).unwrap();
        assert!(!prior.is_running() && lab.world.who().is_none());
        let since = std::time::Instant::now();
        let nonce = uuid::Uuid::new_v4().to_string();
        fs::write(lab.dir.join("challenge"), &nonce).unwrap();
        wait_for(
            "the trial PTY receives a new helper reply",
            Duration::from_secs(8),
            || {
                lab.read("answered.json").is_some_and(|r| {
                    r["reply"] == nonce && r["from"] == live[0]["seats"][0]["counter"]
                })
            },
        );
        assert!(!prior.is_running() && lab.world.who().is_none());
        let proof_time = since.elapsed();
        assert!(proof_time < Duration::from_secs(30));
        std::thread::sleep(Duration::from_secs(30).saturating_sub(since.elapsed()));
        let absent = away_sample(&lab, 2);
        check_progress(&paused, &absent);
        assert!(!prior.is_running() && lab.world.who().is_none());
        let gap = since.elapsed();
        assert!(gap >= Duration::from_secs(30));
        let _host = lab.launch();
        let back = lab.world.wait_serving(OLD);
        wait_next(&lab, back, &absent);
        let recovered = lab.sample(back, 0);
        check_progress(&absent, &recovered);
        lab.world.releases.publish("0.5.1", Wrong::Nothing);
        assert_eq!(lab.world.apply().0, 202);
        let updated = lab.world.wait_serving("0.5.1");
        wait_next(&lab, updated, &recovered);
        let next = lab.sample(updated, 0);
        check_progress(&recovered, &next);
        assert_ne!(next[0]["host"], recovered[0]["host"]);
        lab.world.pick("quit");
        wait_for(
            "all known comparison children exit",
            Duration::from_secs(20),
            || stopped(&next) && lab.world.who().is_none(),
        );
        println!(
            "BT291_PREFLIGHT {}",
            json!({"by_seat":separate,"forced_ms":gap.as_millis(),
            "helper_ms":proof_time.as_millis(),"updated":true,"known_live":0,
            "logout_measured":false,"real_cli_measured":false})
        );
    }
}
