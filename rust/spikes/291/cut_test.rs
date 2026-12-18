//! Match points by the user's image/character, not by equal raw and
//! converted offsets. The expected suffix is independent of the scanner.
use super::*;
use sha2::{Digest, Sha256};

#[test]
fn comparison_gap_boundaries() {
    for case in ["image", "reference", "csi", "utf8", "text"] {
        for by_seat in [true, false] {
            for extract in ["host", "holder"] {
                gap(by_seat, extract, case);
            }
        }
    }
}

fn gap(by_seat: bool, extract: &str, case: &str) {
    let raw = extract == "host";
    let lab = Lab::new(by_seat, 2, extract);
    let (guide, parts) = picture_input::cut_input();
    fs::write(
        lab.dir.join("probe-images"),
        serde_json::to_vec(&guide).unwrap(),
    )
    .unwrap();
    fs::write(lab.dir.join("probe-cut"), case).unwrap();
    let mark = |s: &str| fs::write(lab.dir.join(s), []).unwrap();
    let mut host = lab.launch();
    let pid = lab.world.wait_serving(OLD);
    let before = lab.sample(pid, 0);
    mark("send-first");
    let first = picture(&lab, pid, "first");
    let origin = first["picture"]["origin"].as_u64().unwrap();
    let image = |n: u64| {
        format!(
            "\x1b]7373;bt;image;{};256;256;auto;auto;1;0\x07",
            origin + n
        )
    };
    let prefix = format!("~before{}between", image(1));
    assert_eq!(first["picture"]["out"], prefix.len());
    mark("send-half");
    let mid = picture(&lab, pid, "partial");
    assert_eq!(mid["picture"]["raw_safe"], guide.first);
    assert!(identity(&before[0]["host"]).kill());
    host.child.wait().unwrap();
    assert!(lab.world.who().is_none());
    mark("send-rest");
    wait_for(
        "controlled eviction without host",
        Duration::from_secs(15),
        || lab.dir.join("wire-complete").exists(),
    );
    assert!(lab.world.who().is_none());

    let start = if raw { guide.first } else { prefix.len() };
    let osc_len = if raw {
        parts[1].len() + parts[2].windows(2).position(|w| w == b"\x1b\\").unwrap() + 2
    } else {
        image(2).len()
    };
    let mode = "next\x1b[?2004h";
    let csi = "\x1b[38;5;45m";
    let utf = "彩";
    let after_image = format!("{mode}{csi}{utf}abcdef");
    let (cut, skip, survivor) = match case {
        "image" => (12, osc_len - 12, after_image.as_str()),
        "reference" => (osc_len / 2, osc_len - osc_len / 2, after_image.as_str()),
        "csi" => (osc_len + mode.len() + 5, csi.len() - 5, "彩abcdef"),
        "utf8" => (osc_len + mode.len() + csi.len() + 1, 2, "abcdef"),
        "text" => (osc_len + mode.len() + csi.len() + utf.len() + 3, 0, "def"),
        _ => unreachable!(),
    };
    let last = if raw { 2 } else { 3 };
    let expected = format!(
        "{}{}{}\x1b[0m\x1b[2J\x1b[H{}after",
        prefix,
        survivor,
        "p".repeat(65536),
        image(last)
    );
    let mut next = lab.launch();
    let pid = lab.world.wait_serving(OLD);
    let end = picture(&lab, pid, "recovered");
    let p = &end["picture"];
    assert_eq!(p["evicted"], cut);
    assert_eq!(p["skipped"], skip);
    assert_eq!(p["lost"], cut + skip);
    assert_eq!(p["gap"], json!([start, start + cut + skip]));
    assert_eq!(p["digest"], format!("{:x}", Sha256::digest(&expected)));
    assert_eq!(p["raw_safe"], guide.end);
    assert_eq!(p["last_id"], origin + last);
    assert_eq!(p["cached"], if raw { 1 } else { 3 });
    assert_eq!(p["pixels_ok"], true);
    let notice = lab.read("loss-0.json").unwrap();
    assert_eq!(notice["birth"], before[0]["seats"][0]["birth"]);
    assert_eq!(notice["gap"], p["gap"]);
    assert_eq!(notice["lost"], p["lost"]);
    assert_eq!(notice["unit"], if raw { "raw" } else { "converted" });
    mark("send-live");
    let live = picture(&lab, pid, "live");
    let q = &live["picture"];
    assert_eq!(
        q["digest"],
        format!("{:x}", Sha256::digest(format!("{expected}live")))
    );
    assert_eq!(q["last_id"], p["last_id"]);
    assert_eq!(q["notices"], 1);
    assert_eq!(q["input_hold"], "unproven terminal state after output loss");
    wait_for(
        "release the gap and live output",
        Duration::from_secs(10),
        || {
            lab.read("link-0.json").is_some_and(|row| {
                row["picture"]["pending"] == 0
                    && row["picture"]["phase"] == "live"
                    && row["seats"][0]["seq"].as_u64() > mid["seats"][0]["seq"].as_u64()
            })
        },
    );
    let after = lab.sample(pid, 0);
    check_progress(&before, &after);
    assert_eq!(after[0]["picture"]["digest"], q["digest"]);
    assert_eq!(after[0]["picture"]["notices"], 1);
    assert_eq!(lab.read("loss-0.json").unwrap(), notice);
    let mut terminal = Command::new("node")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spikes/291/gap_screen.cjs"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    serde_json::to_writer(
        terminal.stdin.take().unwrap(),
        &json!({"case":case,"origin":origin,"last":last,"digest":q["digest"]}),
    )
    .unwrap();
    assert!(terminal.wait().unwrap().success());
    println!(
        "BT291_GAP {}",
        json!({"case":case,"by_seat":by_seat,"extract":extract,"evicted":cut,
        "skipped":skip,"lost":p["lost"],"gap":p["gap"],"pending":after[0]["picture"]["pending"],
        "notices":q["notices"],"input_hold":q["input_hold"],"last_relative":last,"screen":true})
    );
    lab.world.pick("quit");
    assert_eq!(next.exit_code(Duration::from_secs(20)), Some(0));
    wait_for("gap workers", Duration::from_secs(15), || stopped(&before));
}
