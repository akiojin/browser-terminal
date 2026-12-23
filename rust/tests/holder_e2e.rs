//! BT-001 FR-14/15. Exercise the actual relay from a disposable confirmed
//! install. No regular startup path selects this mode.
#![cfg(all(
    feature = "supervisor-lab",
    debug_assertions,
    any(windows, target_os = "macos")
))]
use browser_terminal::supervisor::holder::Status;
use bt_install::{
    layout,
    selection::{self, Selection, Slot},
};
use std::{
    fs,
    io::Write,
    net::{SocketAddr, TcpListener},
    path::PathBuf,
    process::{Command, Output},
    thread,
    time::Duration,
};
use uuid::Uuid;

struct Area(PathBuf);
impl Area {
    fn new() -> Self {
        let area = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("bt seat {}", Uuid::new_v4()));
        fs::create_dir(&area).unwrap();
        fs::write(area.join("holder-test"), []).unwrap();
        let a = Self(area);
        a.select(Slot::A);
        a
    }
    fn install(&self) -> PathBuf {
        self.0.join("install")
    }
    fn select(&self, slot: Slot) {
        let exe = layout::product_path(&self.install(), slot);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let source = match slot {
            Slot::A => PathBuf::from(env!("CARGO_BIN_EXE_browser-terminal")),
            _ => layout::product_path(&self.install(), Slot::A),
        };
        fs::copy(source, &exe).unwrap();
        if slot == Slot::B {
            writeln!(
                fs::OpenOptions::new().append(true).open(&exe).unwrap(),
                "\nBT-DEBUG-VERSION:0.5.8"
            )
            .unwrap();
        }
        selection::write(
            &self.install(),
            &Selection::new(slot, (slot == Slot::B).then_some(Slot::A)).unwrap(),
        )
        .unwrap();
    }
    fn invoke(&self, slot: Slot, seat: &str, action: &str, birth: &str) -> Output {
        Command::new(layout::product_path(&self.install(), slot))
            .current_dir(&self.0)
            .args(["--fixture-seat", action, seat, birth])
            .output()
            .unwrap()
    }
    fn call(&self, seat: &str, action: &str, birth: &str) -> Status {
        let out = self.invoke(
            selection::read(&self.install()).unwrap().confirmed(),
            seat,
            action,
            birth,
        );
        assert!(
            out.status.success(),
            "{}: {}",
            action,
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}
impl Drop for Area {
    fn drop(&mut self) {
        if let Ok(seats) = fs::read_dir(self.0.join("pty-supervisor")) {
            for dir in seats.flatten() {
                if let Ok(data) = fs::read(dir.path().join("intent")) {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&data) {
                        if let (Some(id), Some(birth)) = (v["seat"].as_str(), v["birth"].as_str()) {
                            if let Ok(selection) = selection::read(&self.install()) {
                                let _ = self.invoke(selection.confirmed(), id, "stop", birth);
                            }
                        }
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn retained_seats_survive_restart_and_replacement_and_release_only_after_drain() {
    let area = Area::new();
    let a = "a1000001";
    let b = "b2000002";
    let first = area.call(a, "start", "");
    assert!(first.shell.is_running() && first.holder.is_running());
    let dir = area.0.join("pty-supervisor").join(a);
    let startup: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("startup")).unwrap()).unwrap();
    assert_eq!(startup["console"], false);
    assert_eq!(startup["process"], serde_json::json!(first.holder));
    let secret = fs::read(dir.join("secret")).unwrap();
    fs::write(dir.join("secret"), br#""wrong""#).unwrap();
    assert!(!area.invoke(Slot::A, a, "inspect", "").status.success());
    fs::write(dir.join("secret"), secret).unwrap();
    let address: SocketAddr =
        serde_json::from_slice(&fs::read(area.0.join("listener")).unwrap()).unwrap();
    let _replacement_listener = TcpListener::bind(address).unwrap();
    let again = area.call(a, "inspect", "");
    assert_eq!((first.holder, first.shell), (again.holder, again.shell));
    let second = area.call(b, "start", "");
    assert_ne!(first.holder, second.holder);
    let copies = area.install().join("holders");
    let binary = fs::read_dir(&copies)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join(layout::PRODUCT_FILE);
    assert!(binary.is_file());
    assert_eq!(
        PathBuf::from(startup["exe"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        binary.canonicalize().unwrap()
    );
    assert!(!area.invoke(Slot::A, a, "start", "").status.success());
    area.select(Slot::B);
    assert!(!area.invoke(Slot::A, a, "inspect", "").status.success());
    assert!(!area
        .invoke(Slot::B, a, "stop", &second.birth)
        .status
        .success());
    thread::sleep(Duration::from_millis(1200));
    let updated = area.call(a, "inspect", "");
    assert_eq!(
        (&first.birth, first.holder, first.shell),
        (&updated.birth, updated.holder, updated.shell)
    );
    assert!(updated.bytes > again.bytes && !updated.exited);
    // Leave an unexpected entry so the seat directory cannot be removed
    // after all its normal records have gone. Retry from a fresh host.
    let obstruction = dir.join("keep");
    fs::write(&obstruction, b"keep").unwrap();
    assert!(!area
        .invoke(Slot::B, a, "stop", &first.birth)
        .status
        .success());
    assert!(!dir.join("intent").exists());
    assert_eq!(fs::read(&obstruction).unwrap(), b"keep");
    assert!(!area
        .invoke(Slot::B, a, "stop", &second.birth)
        .status
        .success());
    fs::remove_file(obstruction).unwrap();
    let done = area.call(a, "stop", &first.birth);
    assert!(done.exited && done.bytes >= updated.bytes);
    assert!(!first.holder.is_running() && !first.shell.is_running());
    assert!(binary.is_file());
    assert_eq!(second.shell, area.call(b, "inspect", "").shell);
    let replacement = area.call(a, "start", "");
    assert_ne!(first.birth, replacement.birth);
    assert!(!area
        .invoke(Slot::B, a, "stop", &first.birth)
        .status
        .success());
    area.call(a, "stop", &replacement.birth);
    area.call(b, "stop", &second.birth);
    assert!(!second.holder.is_running() && !second.shell.is_running());
    assert!(!binary.exists());
    assert!(!area.0.join("pty-supervisor").exists());
}
