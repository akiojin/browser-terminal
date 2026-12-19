use super::*;
use std::os::unix::fs::MetadataExt;

// Reconnecting can be faster than one counter tick. The first link
// proves connectivity, but we need new output to prove continued work.
fn continued(lab: &Lab, pid: u32, previous: &[Value]) -> Vec<Value> {
    wait_for(
        "all reattached counters advance",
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
    let rows = lab.sample(pid, 0);
    if !previous.is_empty() {
        check_progress(previous, &rows);
    }
    rows
}

#[test]
fn comparison_confirm_across_writer_losses() {
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 2, "holder");
        let mut prev = vec![];
        let root = lab.dir.join("confirm");
        let records = root.join("records");
        let mut size = 0;
        let mut saved = None;
        for stage in ["append", "index", "record", "notify", "resume"] {
            fs::write(lab.dir.join("probe-confirm"), stage).unwrap();
            let mut host = lab.launch();
            let pid = lab.world.wait_serving(OLD);
            let mut result = None;
            wait_for(
                "writer reached the selected boundary",
                Duration::from_secs(7),
                || {
                    result = lab.read(&format!("checkpoint-{pid}.json"));
                    result.is_some()
                },
            );
            let data = result.unwrap();
            let rows = continued(&lab, pid, &prev);
            assert_eq!(data["stage"], stage);
            assert_eq!(data["released"], matches!(stage, "notify" | "resume"));
            let birth = rows[0]["seats"][0]["birth"].as_str().unwrap();
            let path = records.join(format!("{birth}.json"));
            for (p, mode) in [(&root, 0o700), (&records, 0o700), (&path, 0o600)] {
                let m = fs::symlink_metadata(p).unwrap();
                assert_eq!(m.mode() & 0o777, mode);
                assert_eq!(m.uid(), fs::metadata(&lab.dir).unwrap().uid());
            }
            let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let log = fs::read(root.join("history/open-probe.log")).unwrap();
            if saved.is_none() {
                let first = log.windows(11).position(|w| w == b"BT291_SHELL").unwrap();
                size = log.len() - first;
                assert!(String::from_utf8_lossy(&log).contains(":00000003;"));
                saved = Some(log.clone());
            }
            assert_eq!(log, saved.clone().unwrap());
            assert_eq!(
                record["out"],
                if matches!(stage, "append" | "index") {
                    0
                } else {
                    size
                }
            );
            assert_eq!(data["out"], size);
            assert_eq!(fs::read_dir(&records).unwrap().count(), 1);
            println!(
                "BT291_CONFIRM {}",
                json!({"by_seat":by_seat,"stage":stage,"bytes":size,"released":data["released"]})
            );
            if stage == "resume" {
                lab.world.releases.publish("0.5.1", Wrong::Nothing);
                assert_eq!(lab.world.apply().0, 202);
                let next = lab.world.wait_serving("0.5.1");
                let after = continued(&lab, next, &rows);
                wait_for("normal successor resumed", Duration::from_secs(7), || {
                    lab.read(&format!("checkpoint-{next}.json"))
                        .is_some_and(|v| v["released"] == true)
                });
                assert_eq!(fs::read(root.join("history/open-probe.log")).unwrap(), log);
                lab.world.pick("quit");
                wait_for(
                    "record retired on explicit quit",
                    Duration::from_secs(20),
                    || stopped(&after) && !path.exists(),
                );
                assert_eq!(fs::read_dir(records).unwrap().count(), 0);
                break;
            }
            assert!(identity(&rows[0]["host"]).kill());
            host.child.wait().unwrap();
            prev = rows;
        }
    }
}
