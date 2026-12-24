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
        // (While another test copies its product, what this one starts has
        // that open for a moment: some systems do not run it then.)
        loop {
            let out = Command::new(layout::product_path(&self.install(), slot))
                .current_dir(&self.0)
                .args(["--fixture-seat", action, seat, birth])
                .output();
            match out {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                out => return out.unwrap(),
            }
        }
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
    // An unexpected entry is not removed, and here it cannot be put aside:
    // the seat directory stays after all its normal records have gone. Retry
    // from a fresh host.
    let obstruction = dir.join("keep");
    fs::write(&obstruction, b"keep").unwrap();
    let aside = format!("pty-supervisor-other-files-{}", first.birth);
    let aside = area.0.join(aside);
    fs::create_dir(&aside).unwrap();
    fs::write(aside.join("taken"), b"").unwrap();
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
    fs::remove_dir_all(&aside).unwrap();
    let done = area.call(a, "stop", &first.birth);
    assert_eq!(fs::read(aside.join("keep")).unwrap(), b"keep");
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

#[path = "support/query.rs"]
mod query;

#[test]
fn trial_checks_every_version_without_taking_the_writer_or_changing_generation() {
    use browser_terminal::supervisor::Writer;
    use serde_json::json;
    let area = Area::new();
    let a = "a1000001";
    let b = "b2000002";
    let one = area.call(a, "start", "");
    area.select(Slot::B);
    let two = area.call(b, "start", "");
    let seats = area.0.join("pty-supervisor");
    let input = area.0.join("targets.json");
    let targets = json!([query::target(a, &one), query::target(b, &two)]);
    let writer = Writer::default();
    writer.acquire(&area.0).unwrap();
    let snapshot = || {
        let mut data = Vec::new();
        for id in [a, b] {
            for name in ["generation", "intent", "result", "secret", "startup"] {
                data.push(fs::read(seats.join(id).join(name)).unwrap());
            }
            assert!(!seats.join(id).join("finished").exists());
        }
        data
    };
    let store = area.0.join("sessions.json");
    fs::write(&store, b"existing store").unwrap();
    let before = snapshot();
    let check = |value: &serde_json::Value, ok: bool| {
        let data = serde_json::to_vec(value).unwrap();
        fs::write(&input, &data).unwrap();
        let out = area.invoke(Slot::A, a, "query", "");
        let error = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), ok, "{error}");
        if !ok {
            assert!(error.contains("update blocked"), "{error}");
        }
        assert_eq!(fs::read(&input).unwrap(), data);
        assert_eq!(fs::read(&store).unwrap(), b"existing store");
        assert_eq!(
            selection::read(&area.install()).unwrap().confirmed(),
            Slot::B
        );
        assert!(one.shell.is_running() && two.shell.is_running());
    };
    check(&targets, true);
    for (key, value) in [
        ("version", json!(2)),
        ("history_end", json!(1)),
        ("raw", json!(u64::MAX)),
        ("tail_sha256", json!("bad")),
    ] {
        let mut bad = targets.clone();
        bad[1]["record"][key] = value;
        check(&bad, false);
    }
    check(&json!(null), false);
    fs::remove_file(&input).unwrap();
    assert!(!area.invoke(Slot::A, a, "query", "").status.success());
    let mut wrong_boot = targets.clone();
    wrong_boot[0]["record"]["seat"]["boot"][0] = json!(0);
    check(&wrong_boot, false);
    check(&json!([targets[0], targets[0]]), false);
    for file in ["secret", "intent", "result"] {
        let path = seats.join(b).join(file);
        let original = fs::read(&path).unwrap();
        let mut bad: serde_json::Value = serde_json::from_slice(&original).unwrap();
        match file {
            "secret" => bad = json!("wrong"),
            "intent" => bad["protocol"] = json!(99),
            _ => bad["started"]["created"] = json!(1),
        }
        fs::write(&path, serde_json::to_vec(&bad).unwrap()).unwrap();
        check(&targets, false);
        fs::write(&path, original).unwrap();
    }
    check(&targets, true);
    assert_eq!(snapshot(), before);
    drop(writer);
    assert_eq!(area.call(a, "inspect", "").holder, one.holder);
    assert_eq!(area.call(b, "inspect", "").holder, two.holder);
    area.call(a, "stop", &one.birth);
    area.call(b, "stop", &two.birth);
}

#[test]
fn a_silent_peer_blocks_the_trial_until_its_deadline() {
    use browser_terminal::supervisor::holder::transport::{self, Endpoint};
    use browser_terminal::update::process::ProcessId;
    use serde_json::json;
    use std::io::Read;
    use std::time::Instant;

    // Give the candidate a genuine peer PID and a listening endpoint.
    // The peer reads the query but deliberately never sends an answer.
    let area = Area::new();
    let id = "a1000001";
    let birth = Uuid::new_v4();
    let endpoint = Endpoint::Seat(birth);
    let me = ProcessId::current();
    let dir = area.0.join("pty-supervisor").join(id);
    fs::create_dir_all(&dir).unwrap();
    let status = Status {
        holder: me,
        shell: me,
        birth: birth.to_string(),
        bytes: 0,
        ready: None,
        exited: false,
    };
    let intent = json!({
        "area":area.0,"seat":id,"birth":status.birth,"host":me,"boot":([0u8; 16]),"slot":"a",
        "launcher":null,"digest":"0".repeat(64),"version":"0.5.1","protocol":3,"args":[]
    });
    fs::write(dir.join("intent"), intent.to_string()).unwrap();
    fs::write(
        dir.join("result"),
        json!({"mediator":me,"started":me,"error":null}).to_string(),
    )
    .unwrap();
    fs::write(dir.join("secret"), br#""secret""#).unwrap();
    fs::write(
        area.0.join("targets.json"),
        json!([query::target(id, &status)]).to_string(),
    )
    .unwrap();
    let listener = thread::spawn(move || {
        transport::serve(endpoint, |link, _| {
            let mut byte = [0];
            if link.read_exact(&mut byte).is_err() {
                return false;
            }
            if byte == [255] {
                link.write_all(&byte).unwrap();
                link.read_exact(&mut byte).unwrap();
                return false;
            }
            thread::sleep(Duration::from_secs(7));
            true
        })
        .unwrap();
        #[cfg(unix)]
        transport::cleanup(endpoint);
    });
    let start = Instant::now();
    loop {
        if let Ok(mut probe) = transport::connect(endpoint, me.pid) {
            probe.write_all(&[255]).unwrap();
            probe.read_exact(&mut [0]).unwrap();
            probe.write_all(&[1]).unwrap();
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(20));
    }
    let out = area.invoke(Slot::A, id, "query", "");
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && error.contains("timed out"),
        "{error}"
    );
    assert!(!dir.join("generation").exists());
    assert_eq!(
        selection::read(&area.install()).unwrap().confirmed(),
        Slot::A
    );
    listener.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_trial_can_query_during_an_active_writer_exchange() {
    use browser_terminal::supervisor::holder::query::check;
    use std::{io::Read, process::Stdio, time::Instant};

    let area = Area::new();
    let id = "a1000001";
    let first = area.call(id, "start", "");
    let targets = serde_json::from_value(serde_json::json!([query::target(id, &first)])).unwrap();
    let mut writer = Command::new(layout::product_path(&area.install(), Slot::A))
        .current_dir(&area.0)
        .args(["--fixture-seat", "overlap", id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut [0])
        .unwrap();
    let mut release = writer.stdin.take().unwrap();
    let start = Instant::now();
    let ack = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        release.write_all(&[1]).unwrap();
    });
    let result = check(&area.0, Ok(targets));
    let elapsed = start.elapsed();
    ack.join().unwrap();
    let output = writer.wait_with_output().unwrap();
    assert!(output.status.success());
    let after: Status = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!((after.holder, after.shell), (first.holder, first.shell));
    result.unwrap();
    assert!(elapsed >= Duration::from_millis(300));
    area.call(id, "stop", &first.birth);
}

#[test]
fn handoff_fences_old_operations_and_revokes_partial_acquisition() {
    use serde_json::json;
    let area = Area::new();
    let a = "a1000001";
    let b = "b2000002";
    let one = area.call(a, "start", "");
    let two = area.call(b, "start", "");
    let targets = json!([query::target(a, &one), query::target(b, &two)]);
    let inventory = area.0.join("targets.json");
    fs::write(&inventory, targets.to_string()).unwrap();
    let handoff = || area.invoke(Slot::A, a, "handoff", "");
    let result = handoff();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let seats: Vec<Status> = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(seats.len(), 2);
    assert_eq!((&seats[0].birth, seats[0].shell), (&one.birth, one.shell));
    assert_eq!((&seats[1].birth, seats[1].shell), (&two.birth, two.shell));
    let generation =
        |id: &str| fs::read(area.0.join("pty-supervisor").join(id).join("generation")).unwrap();
    let old = generation(a);
    let mut bad = targets.clone();
    bad[1]["record"]["version"] = json!(99);
    fs::write(&inventory, bad.to_string()).unwrap();
    assert!(!handoff().status.success());
    assert_eq!(generation(a), old);
    fs::write(&inventory, targets.to_string()).unwrap();
    // A query never consumes exit events. The second holder will answer
    // compatibility, but acquisition must fail once its shell has died.
    assert!(two.shell.kill());
    let refused = handoff();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("seat no longer alive"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(generation(a), b"null");
    assert_eq!(generation(b), b"null");
    assert!(one.shell.is_running() && one.holder.is_running());
    area.call(a, "stop", &one.birth);
    area.call(b, "stop", &two.birth);
}

/// BT-003 FR-87/90 with a process for every host. The history is what the
/// program wrote, once, though one host left without saving anything.
#[test]
fn the_output_waits_for_the_next_host_and_the_input_arrives() {
    let area = Area::new();
    let id = "a1000001";
    let first = area.call(id, "listen", "");
    let step = |name: &str| {
        let out = area.invoke(Slot::A, id, name, "");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{name}: {error}");
    };
    let history = || {
        let kept: serde_json::Value =
            serde_json::from_slice(&fs::read(area.0.join("kept.json")).unwrap()).unwrap();
        let bytes: Vec<u8> = serde_json::from_value(kept["history"].clone()).unwrap();
        // Every place of the output once, whatever the bytes say.
        assert_eq!(kept["point"]["out"], bytes.len());
        String::from_utf8(bytes).unwrap()
    };
    step("first");
    assert!(!history().contains("<two>"));
    step("gone");
    step("second");
    let text = history();
    for word in ["<sized>", "<one>", "<two>", "<three>"] {
        assert_eq!(text.matches(word).count(), 1, "{word} in {text:?}");
    }
    // Written before the resize. The console of Windows answers that with
    // its whole screen, and this is on it (BT-009 FR-9).
    let ready = text.matches("ready").count();
    assert!(
        (1..=if cfg!(windows) { 2 } else { 1 }).contains(&ready),
        "{text:?}"
    );
    step("stuck");
    assert!(!first.shell.is_running() && first.holder.is_running());
    step("last");
    let done = area.call(id, "stop", &first.birth);
    assert_eq!((done.holder, done.exited), (first.holder, true));
    assert!(!first.holder.is_running());
}

/// BT-003 FR-88. Nobody is there while the program writes a lot.
#[test]
fn what_memory_has_no_room_for_waits_in_files_for_the_next_host() {
    let area = Area::new();
    let files = |id: &str| {
        let dir = area.0.join("pty-supervisor").join(id).join("output");
        fs::read_dir(dir).map_or(0, |entries| entries.count())
    };
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        for _ in 0..600 {
            if done() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        panic!("{what}");
    };
    let (kept, off) = ("a1000001", "b2000002");
    let first = area.call(kept, "flood", "");
    let second = area.call(off, "flood-memory", "");
    // Every line is there, whatever else a console adds.
    let all = 250_000 * 7;
    wait("too little output", &|| {
        [kept, off]
            .iter()
            .all(|id| area.call(id, "inspect", "").bytes >= all)
    });
    wait("no files", &|| files(kept) >= 2);
    assert!(!area
        .0
        .join("pty-supervisor")
        .join(off)
        .join("output")
        .exists());
    area.call(kept, "drain", "");
    let notes: serde_json::Value =
        serde_json::from_slice(&fs::read(area.0.join("kept.json")).unwrap()).unwrap();
    let bytes: Vec<u8> = serde_json::from_value(notes["history"].clone()).unwrap();
    assert_eq!(notes["point"]["out"], bytes.len());
    // The console of Windows writes a screen, not the lines of a program.
    if cfg!(unix) {
        let lines: String = (1..=250_000).map(|i| format!("{i:06}\r\n")).collect();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text == lines + "<done>\r\n");
    }
    wait("saved output still in files", &|| files(kept) == 0);
    area.call(kept, "stop", &first.birth);
    area.call(off, "stop", &second.birth);
    assert!(!area.0.join("pty-supervisor").exists());
}

/// A seat whose output nobody could fetch must not start.
#[test]
fn no_program_starts_when_the_place_of_its_output_is_taken() {
    let area = Area::new();
    let out = area.invoke(Slot::A, "a1000001", "taken", "");
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{error}");
}

/// Issue #382. Only a figure: a busy machine is no failure.
#[test]
fn what_a_kept_terminal_costs_is_measured() {
    let area = Area::new();
    let out = area.invoke(Slot::A, "a1000001", "speed", "");
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{error}");
    println!("{}", String::from_utf8_lossy(&out.stdout));
}

/// #358. A peer that connects and says nothing.
#[test]
fn a_silent_peer_does_not_keep_the_writer_out() {
    use browser_terminal::supervisor::holder::transport::{self, Endpoint};
    use std::time::Instant;

    let area = Area::new();
    let id = "a1000001";
    let first = area.call(id, "start", "");
    let birth = Uuid::parse_str(&first.birth).unwrap();
    for endpoint in [Endpoint::Seat(birth), Endpoint::Output(birth)] {
        let mut silent = transport::connect(endpoint, first.holder.pid).unwrap();
        // One of them has begun a message.
        if matches!(endpoint, Endpoint::Output(_)) {
            silent.write_all(&[7]).unwrap();
        }
        let start = Instant::now();
        let step = match endpoint {
            Endpoint::Seat(_) => "inspect",
            _ => "ticks",
        };
        let again = area.call(id, step, "");
        assert_eq!((again.holder, again.shell), (first.holder, first.shell));
        assert!(!again.exited && start.elapsed() < Duration::from_secs(10));
        drop(silent);
    }
    area.call(id, "stop", &first.birth);
}

/// BT-002 AC-13 (#356). The record here is never changed. The holder of
/// another version is asked over its own channel, and refuses.
#[test]
fn a_holder_refuses_another_protocol_over_the_wire() {
    use browser_terminal::supervisor::holder::transport::{self, Endpoint};
    use browser_terminal::update::process::ProcessId;
    use serde_json::{json, Value};
    use std::io::Read;
    use std::time::Instant;

    let area = Area::new();
    let id = "a1000001";
    let first = area.call(id, "start", "");
    let dir = area.0.join("pty-supervisor").join(id);
    let load = |name: &str| -> Value {
        serde_json::from_slice(&fs::read(dir.join(name)).unwrap()).unwrap()
    };
    let intent = load("intent");
    let common = intent["protocol"].as_u64().unwrap();
    let endpoint = Endpoint::Seat(Uuid::parse_str(&first.birth).unwrap());
    let ask = |protocol: u64| -> Option<Value> {
        let start = Instant::now();
        let mut link = loop {
            match transport::connect(endpoint, first.holder.pid) {
                Ok(link) => break link,
                Err(e) => assert!(start.elapsed() < Duration::from_secs(5), "{e}"),
            }
            thread::sleep(Duration::from_millis(20));
        };
        let request = json!({
            "generation":{"host":ProcessId::current(),"nonce":"trial"},
            "holder":first.holder,"area":intent["area"],"birth":first.birth,
            "protocol":protocol,"secret":load("secret"),"action":{"Query":{"seat":id}}
        })
        .to_string();
        link.write_all(&(request.len() as u32).to_le_bytes())
            .unwrap();
        link.write_all(request.as_bytes()).unwrap();
        let asked = Instant::now();
        let mut size = [0; 4];
        if link.read_exact(&mut size).is_err() {
            // The holder closed it. It did not just fail to answer.
            assert!(asked.elapsed() < Duration::from_secs(3));
            return None;
        }
        let mut answer = vec![0; u32::from_le_bytes(size) as usize];
        link.read_exact(&mut answer).unwrap();
        link.write_all(&[1]).unwrap();
        Some(serde_json::from_slice(&answer).unwrap())
    };
    let generation = fs::read(dir.join("generation")).unwrap();
    for other in [common - 1, common + 1] {
        assert_eq!(ask(other), None, "answered version {other}");
    }
    // Only the version made the difference.
    let answer = ask(common).expect("refused its own version");
    assert_eq!(answer["protocol"], common);
    assert_eq!(answer["nonce"], "trial");
    assert_eq!(answer["birth"], first.birth);
    assert_eq!(fs::read(dir.join("generation")).unwrap(), generation);
    let again = area.call(id, "inspect", "");
    assert_eq!((again.holder, again.shell), (first.holder, first.shell));
    assert!(!again.exited);
    area.call(id, "stop", &first.birth);
}
