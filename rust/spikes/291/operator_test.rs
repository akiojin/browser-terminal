//! External observer for the disposable FR-18 fixtures.
use super::*;

fn assert_quit(lab: &Lab, before: &[Value]) {
    wait_for(
        "all holders, shells and children gone",
        Duration::from_secs(25),
        || stopped(before),
    );
    assert_eq!(lab.read("quit").as_ref(), Some(&before[0]["host"]));
    for (i, start) in before.iter().enumerate() {
        let receipt = lab
            .read(&format!("ended-{i}.json"))
            .expect("missing receipt");
        assert_eq!(receipt["reason"], "quit");
        assert_eq!(receipt["drained"], true);
        let seats = receipt["seats"].as_array().unwrap();
        assert_eq!(seats.len(), start["seats"].as_array().unwrap().len());
        for (seat, prior) in seats.iter().zip(start["seats"].as_array().unwrap()) {
            assert_eq!(seat["birth"], prior["birth"]);
            assert_eq!(seat["eof"], true);
        }
    }
}

fn kill_writer(lab: &Lab, before: &[Value]) {
    let writer = identity(&before[0]["host"]);
    let exe = browser_terminal::update::process::image_path(writer.pid).unwrap();
    assert_eq!(
        exe.canonicalize().unwrap(),
        layout::product_path(&lab.world.install, Slot::A)
            .canonicalize()
            .unwrap()
    );
    assert!(writer.kill());
}

#[test]
fn comparison_loss_during_final_save() {
    for by_seat in [true, false] {
        let lab = Lab::new(by_seat, 2, "host");
        let gate = lab.dir.join("pause-during-save");
        fs::write(&gate, []).unwrap();
        let mut host = lab.launch();
        let before = lab.sample(lab.world.wait_serving(OLD), 0);
        let writer = &before[0]["host"];
        let tmp = lab.world.config_dir.join("sessions.index.json.tmp");
        let index = lab.world.config_dir.join("sessions.index.json");
        assert!(lab.read("during-save").is_none());
        assert!(lab.read("quit").is_none());
        lab.world.pick("quit");
        wait_for("final index prepared", Duration::from_secs(20), || {
            lab.read("during-save").is_some() || !identity(writer).is_running()
        });
        assert_eq!(lab.read("during-save").as_ref(), Some(writer));
        assert_eq!(lab.read("quit").as_ref(), Some(writer));
        let old = fs::read(&index).ok();
        let pending = fs::read(&tmp).unwrap();
        assert!(serde_json::from_slice::<Value>(&pending).unwrap()["sessions"].is_array());
        kill_writer(&lab, &before);
        host.child.wait().unwrap();
        assert_eq!(fs::read(&index).ok(), old);
        assert_eq!(fs::read(&tmp).unwrap(), pending);
        for (i, r) in before.iter().enumerate() {
            assert!(identity(&r["holder"]).is_running());
            assert!(!lab.dir.join(format!("ended-{i}.json")).exists());
        }
        fs::remove_file(gate).unwrap();
        assert_quit(&lab, &before);
        println!(
            "BT291_SAVE {}",
            json!({"by_seat":by_seat,"temporary_index":true,
            "host_gone_before_swap":true,"quit_before_drain":true,"drained":2})
        );
    }
}
