//! The last holder is an idle control seat with the experimental ledger.
//! Only the fixed entry creates the holders. No output passes through the driver.
use super::*;

#[path = "shared_test.rs"]
mod shared_test;

const BLOCK: u64 = 8 * 1024 * 1024;
const AREA: u64 = 8 * BLOCK;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    None,
    Frozen,
    OwnerGone,
    LedgerGone,
}

struct Frozen(ProcessId);
impl Frozen {
    fn stop(id: ProcessId) -> Self {
        assert!(id.is_running());
        // SAFETY: signal only this run's verified, still live holder.
        assert_eq!(unsafe { libc::kill(id.pid as i32, libc::SIGSTOP) }, 0);
        let guard = Self(id);
        wait_for("holder suspended", Duration::from_secs(5), || {
            guard.stopped()
        });
        guard
    }
    fn stopped(&self) -> bool {
        let out = Command::new("ps")
            .args(["-o", "state=", "-p", &self.0.pid.to_string()])
            .output()
            .unwrap();
        self.0.is_running() && out.stdout.starts_with(b"T")
    }
}
impl Drop for Frozen {
    fn drop(&mut self) {
        if self.0.is_running() {
            // SAFETY: resume even on assertion failure so Lab can clean up.
            unsafe { libc::kill(self.0.pid as i32, libc::SIGCONT) };
        }
    }
}

fn observation(lab: &Lab, seat: usize, ready: impl Fn(&Value) -> bool) -> Value {
    let name = format!("budget-{}.json", if lab.by_seat { seat } else { 0 });
    let index = if lab.by_seat { 0 } else { seat };
    let get = || lab.read(&name).map(|v| v[index].clone());
    wait_for(
        &format!("seat {seat} budget"),
        Duration::from_secs(20),
        || get().is_some_and(|v| ready(&v)),
    );
    get().unwrap()
}

// Sum of per-process samples, not a unique or peak resident set.
fn rss_at_limit(sample: &[Value]) -> u64 {
    sample
        .iter()
        .map(|row| row["rss"].as_u64().filter(|n| *n > 0).unwrap())
        .sum()
}

fn compare(by_seat: bool, fault: Fault) {
    let lab = Lab::new(by_seat, 10, "host");
    fs::write(lab.dir.join("probe-pressure"), []).unwrap();
    fs::write(lab.dir.join("probe-reservations"), []).unwrap();
    let mut host = lab.launch();
    let before = lab.sample(lab.world.wait_serving(OLD), 0);
    for row in &before {
        let id = identity(&row["holder"]);
        let exe = browser_terminal::update::process::image_path(id.pid).unwrap();
        assert!(exe
            .canonicalize()
            .unwrap()
            .starts_with(lab.world.install.canonicalize().unwrap().join("holders")));
    }
    assert!(identity(&before[0]["host"]).kill());
    host.child.wait().unwrap();
    assert!(lab.world.who().is_none());
    let load = |i| fs::write(lab.dir.join(format!("load-{i}")), []).unwrap();
    // Serialize the producers so the oldest block is unambiguous.
    for i in 0..8 {
        load(i);
        let row = observation(&lab, i, |r| r["read"] == BLOCK);
        assert_eq!(row["pending"], BLOCK);
        assert!(row["notice"].is_null());
    }

    let rss = (fault == Fault::None).then(|| rss_at_limit(&away_sample(&lab, 1)));
    let oldest = identity(&before[0]["holder"]);
    let frozen = (fault == Fault::Frozen).then(|| Frozen::stop(oldest));
    if matches!(fault, Fault::OwnerGone | Fault::LedgerGone) {
        let i = if fault == Fault::LedgerGone { 9 } else { 0 };
        assert!(identity(&before[i]["holder"]).kill());
        wait_for("lost holder and its PTYs", Duration::from_secs(15), || {
            stopped(&before[i..=i])
        });
        if !by_seat {
            assert!(stopped(&before));
            println!(
                "BT291_AREA {}",
                json!({"by_seat":false,"fault":"OwnerGone",
                "lost_ptys":10,"confirmed_before_exit":AREA,"observer_survived":false})
            );
            return;
        }
    }
    // The workload announces its fixed 8 MiB demand before producing.
    fs::write(lab.dir.join("request-block"), []).unwrap();
    let denied = by_seat && matches!(fault, Fault::Frozen | Fault::LedgerGone);
    if by_seat && fault != Fault::LedgerGone {
        let marker = if denied { "revoke.json" } else { "grant.json" };
        wait_for(marker, Duration::from_secs(10), || {
            lab.read(marker).is_some()
        });
        if !denied {
            assert_eq!(lab.read(marker).unwrap()["gone"], fault == Fault::OwnerGone);
            observation(&lab, 8, |r| r["credit"] == BLOCK);
        }
    }
    let start = Instant::now();
    load(8);
    let mut frozen = frozen;
    if !by_seat && frozen.is_some() {
        std::thread::sleep(Duration::from_millis(500));
        assert!(frozen.as_ref().unwrap().stopped());
        assert_eq!(observation(&lab, 8, |_| true)["read"], 0);
        drop(frozen.take());
    }
    observation(&lab, 8, |r| r["read"] == BLOCK);
    let ms = start.elapsed().as_millis();
    let writer = if by_seat { 8 } else { 0 };
    let turn = if rss.is_some() { 2 } else { 1 };
    fs::write(lab.dir.join(format!("sample-{turn}")), []).unwrap();
    let name = format!("away-{turn}-{writer}.json");
    wait_for("ninth producer", Duration::from_secs(5), || {
        lab.read(&name).is_some()
    });
    let current = lab.read(&name).unwrap();
    check_progress(&before[writer..=writer], &[current]);
    if let Some(guard) = &frozen {
        assert!(guard.stopped());
    }
    assert!(lab.world.who().is_none());
    if denied {
        assert!(!lab.dir.join("grant.json").exists());
    }
    let mut kept = 0;
    let mut credits = 0;
    let mut losses = vec![];
    let missing_seat = if denied { 8 } else { 0 };
    for i in 0..9 {
        let r = if i == 0 && fault == Fault::OwnerGone {
            lab.read("grant.json").unwrap()["retired"].clone()
        } else {
            observation(&lab, i, |r| r["read"] == BLOCK)
        };
        let birth = if by_seat {
            &before[i]["seats"][0]["birth"]
        } else {
            &before[0]["seats"][i]["birth"]
        };
        assert_eq!(&r["birth"], birth);
        assert_eq!(r["read"], BLOCK);
        let missing = if i == missing_seat { BLOCK } else { 0 };
        assert_eq!(r["pending"], BLOCK - missing);
        assert_eq!(r["lost"], missing);
        if by_seat {
            assert_eq!(r["credit"], r["pending"]);
            credits += r["credit"].as_u64().unwrap();
        }
        kept += r["pending"].as_u64().unwrap();
        if missing == 0 {
            assert!(r["notice"].is_null());
        } else {
            let resume = (i == 8).then_some(BLOCK);
            assert_eq!(
                r["notice"],
                json!({"from":0,"evicted_to":BLOCK,"resume":resume})
            );
            losses.push(json!({"seat":i,"notice":r["notice"]}));
        }
    }
    assert_eq!(kept, AREA);
    if by_seat {
        assert_eq!(credits, AREA);
    }
    assert_eq!(losses.len(), 1);
    println!(
        "BT291_AREA {}",
        json!({"by_seat":by_seat,"fault":format!("{fault:?}"),
        "read":9*BLOCK,"kept":kept,"losses":losses,"ninth_ms":ms,
        "frozen_at_completion":frozen.is_some(),"rss_at_limit":rss})
    );
    fs::write(lab.dir.join("quit"), []).unwrap();
    drop(frozen);
    wait_for(
        "budget holders and PTYs to exit",
        Duration::from_secs(25),
        || stopped(&before),
    );
}

#[test]
fn comparison_area_reservations() {
    for by_seat in [false, true] {
        for fault in [Fault::None, Fault::Frozen, Fault::OwnerGone] {
            compare(by_seat, fault);
        }
    }
    compare(true, Fault::LedgerGone);
}

#[path = "broker_test.rs"]
mod broker_test;
