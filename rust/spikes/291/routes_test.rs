//! FR-18 item 1. Each run owns exactly one route, ending and PTY layout.
use super::*;

#[test]
fn comparison_route_prepared_signed_update() {
    // Replace the preparing driver (including its ephemeral release service).
    // A fresh observer must be able to attach without starting the host itself.
    let run = {
        let lab = operator_lab(false);
        fs::write(
            lab.dir.join("route.json"),
            json!({"route":"explorer","end":"update"}).to_string(),
        )
        .unwrap();
        prepare_login(&lab);
        lab.run.clone()
    };
    let lab = reopen(&run, false, "explorer", "update");
    let home = lab.world.root.join("unused");
    fs::create_dir(&home).unwrap();
    let mut entry = Command::new(autostart::entry(&lab.world.install))
        .env_remove("BT_DEBUG_SUPERVISOR_RUN")
        .env_remove("BT_DEBUG_UPDATE_API")
        .env_remove("BT_DEBUG_UPDATE_KEYS")
        .env_remove("BT_DEBUG_TRAY_PICKS")
        .env("HOME", &home)
        .env("APPDATA", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let writer = join_prepared(&lab);
    assert_eq!(lab.world.wait_serving(OLD), writer.pid);
    exercise(&lab, "explorer", "update");
    assert!(entry.wait().unwrap().success());
}

#[test]
fn comparison_route_from_another_pty() {
    for (by_seat, end) in [(true, "update"), (false, "kill")] {
        let lab = operator_lab(by_seat);
        let mut host = start_console(&lab, "inside", end);
        exercise(&lab, "inside", end);
        host.child.wait().unwrap();
    }
}

#[cfg(windows)]
#[test]
fn comparison_route_job_tree() {
    let lab = operator_lab(true);
    run_job(&lab, "tree");
}
