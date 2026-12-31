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

#[path = "support/terminal.rs"]
mod terminal;

/// BT-006 FR-30, AC-33: seen and ended without a host.
mod operator {
    use super::{terminal::on_a_terminal, *};
    use browser_terminal::{
        session_lock::Lock,
        store,
        supervisor::Writer,
        update::lock,
    };
    use std::{collections::BTreeMap, path::Path};

    const SEAT: &str = "a1000001";
    const TOKEN: &str = "test-token-12345678901234567890";

    /// The seat as a host left it that saved the session and is gone.
    fn kept(locked: Option<Lock>) -> (Area, Status) {
        let area = saved(&[(SEAT, locked)]);
        let first = area.call(SEAT, "start", "");
        (area, first)
    }

    fn index_of(area: &Area) -> PathBuf {
        browser_terminal::split::index_path(&store::store_path(&area.0))
    }

    fn saved(sessions: &[(&str, Option<Lock>)]) -> Area {
        let area = Area::new();
        // Taken, so that no other server can answer there.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        fs::write(area.0.join("config.toml"), format!("port = {port}\nbind = '127.0.0.1'\ntoken = '{TOKEN}'\n")).unwrap();
        let session = |(id, locked): &(&str, Option<Lock>)| {
            let mut session = serde_json::json!({
                "id": id, "name": "shell-1", "user_name": "build", "created_at": "2026-12-24T00:00:00Z", "alive": true,
                "history": { "file": format!("{id}.log"), "from": 0, "start": 0, "end": 0, "bytes": 0 },
            });
            if let Some(lock) = locked {
                session["lock"] = serde_json::to_value(lock).unwrap();
            }
            session
        };
        let sessions: Vec<_> = sessions.iter().map(session).collect();
        let index = serde_json::json!({
            "version": 3, "migrated_from": null, "tab_order": true, "groups": [], "sessions": sessions, "past_sessions": [],
        });
        fs::write(index_of(&area), index.to_string()).unwrap();
        area
    }

    fn command(area: &Area, args: &[&str]) -> Command {
        let mut command = Command::new(layout::product_path(&area.install(), Slot::A));
        command
            .current_dir(&area.0)
            .arg("supervisor")
            .args(args)
            .arg("--config")
            .arg(area.0.join("config.toml"))
            .env_remove("BROWSER_TERMINAL_SESSION")
            .stdin(std::process::Stdio::null());
        // No terminal at all, also when the tests are run on one.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            extern "C" {
                fn setsid() -> i32;
            }
            // SAFETY: safe to call between fork and exec.
            unsafe {
                command.pre_exec(|| {
                    setsid();
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 8;
            command.creation_flags(DETACHED_PROCESS);
        }
        command
    }

    fn supervisor(area: &Area, args: &[&str]) -> (String, i32) {
        let out = command(area, args).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        (text, out.status.code().unwrap())
    }

    /// The same on a terminal: everything it showed, and the exit was seen.
    fn typed(area: &Area, args: &[&str], prompt: &str, answer: &str) -> String {
        let mut all = vec!["supervisor".to_owned()];
        all.extend(args.iter().map(|a| a.to_string()));
        all.extend(["--config".into(), area.0.join("config.toml").to_str().unwrap().into()]);
        let program = layout::product_path(&area.install(), Slot::A);
        on_a_terminal(&area.0, program.to_str().unwrap(), all, prompt, Some(answer))
    }

    fn files(dir: &Path, all: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files(&path, all);
            } else {
                // Windows does not let anybody read a locked file.
                let bytes = fs::read(&path).unwrap_or_default();
                all.insert(path, bytes);
            }
        }
    }

    fn audit(area: &Area) -> String {
        fs::read_to_string(area.0.join("audit.log")).unwrap_or_default()
    }

    #[test]
    fn a_seat_without_a_host_is_listed_unchanged_and_ended_once() {
        let (area, first) = kept(None);
        // The hosts' own folder is not a seat.
        fs::create_dir(area.0.join("pty-supervisor/records")).unwrap();
        let (mut before, mut after) = (BTreeMap::new(), BTreeMap::new());
        files(&area.0, &mut before);
        let (all, code) = supervisor(&area, &["list"]);
        files(&area.0, &mut after);
        assert_eq!(code, 0, "{all}");
        assert!(all.contains("a1000001  build") && all.contains(&first.birth) && all.contains("without a server"), "{all}");
        assert!(all.contains("the server: 1\n") && !all.contains("records"), "{all}");
        assert!(before == after, "listing changed a file");
        let secret: String = serde_json::from_slice(&fs::read(area.0.join("pty-supervisor").join(SEAT).join("secret")).unwrap()).unwrap();
        assert!(!all.contains(&secret) && !all.contains(TOKEN), "{all}");

        // Another seat goes on, whatever happens to this one.
        let other = area.call("b2000002", "start", "");
        let (all, code) = supervisor(&area, &["stop", "b2000002"]);
        assert!(code == 1 && all.contains("not among the saved sessions") && all.contains("Nothing was ended"), "{all}");
        let (all, code) = supervisor(&area, &["stop", "c3000003"]);
        assert!(code == 1 && all.contains("no kept session"), "{all}");
        assert!(first.shell.is_running() && other.shell.is_running());

        // Not from the session itself: nobody would hear how it went.
        let own = command(&area, &["stop", SEAT]).env("BROWSER_TERMINAL_SESSION", SEAT).output().unwrap();
        assert!(!own.status.success() && String::from_utf8_lossy(&own.stderr).contains("inside that session"));
        assert!(first.shell.is_running());

        let (all, code) = supervisor(&area, &["stop", SEAT]);
        assert!(code == 0 && all.contains("has ended"), "{all}");
        assert!(!first.shell.is_running() && other.shell.is_running());
        // What the holder itself says of it, now that nobody asks for it.
        let (all, code) = supervisor(&area, &["list"]);
        assert!(code == 0 && all.contains("ended; its last output waits") && all.contains("\n  running\n"), "{all}");
        assert!(all.contains("none lost") && all.matches("without a server for ").count() == 2, "{all}");
        let (all, code) = supervisor(&area, &["stop", SEAT]);
        assert!(code == 0 && all.contains("has ended already"), "{all}");
        // Nobody started a server or a shell for it, and the end waits for
        // the next one, with the last output.
        assert!(first.holder.is_running());
        let next = area.call(SEAT, "inspect", "");
        assert!(next.exited && next.birth == first.birth && next.holder == first.holder);
        area.call(SEAT, "ticks", "");
        let log = audit(&area);
        assert_eq!(log.matches("session=a1000001\tvia=cli").count(), 2, "{log}");
        assert_eq!(log.matches("the program has ended").count(), 1, "{log}");
        area.call("b2000002", "stop", &other.birth);
    }

    #[test]
    fn a_locked_seat_needs_its_key_on_a_terminal_and_shows_it_nowhere() {
        let (locked, key) = Lock::issue("agent-7".into());
        let wrong = Lock::issue("agent-7".into()).1;
        let (area, first) = kept(Some(locked));
        let (all, code) = supervisor(&area, &["stop", SEAT]);
        assert!(code == 1 && all.contains("no operation key was given on a terminal"), "{all}");
        let shown = typed(&area, &["stop", SEAT], "(not shown):", &wrong);
        assert!(shown.contains("not its operation key") && !shown.contains(&wrong), "{shown}");
        let shown = typed(&area, &["stop", SEAT], "(not shown):", "\x03");
        assert!(shown.contains("no operation key was given"), "{shown}");
        assert!(first.shell.is_running());
        let log = audit(&area);
        assert_eq!(log.matches("lock denied supervisor stop").count(), 1, "{log}");

        let shown = typed(&area, &["stop", SEAT], "(not shown):", &key);
        assert!(shown.contains("has ended") && shown.contains("locked by agent-7") && !shown.contains(&key), "{shown}");
        assert!(!first.shell.is_running());
        let mut all = BTreeMap::new();
        files(&area.0, &mut all);
        for (path, bytes) in all {
            for key in [&key, &wrong] {
                assert!(!bytes.windows(key.len()).any(|part| part == key.as_bytes()), "a key is in {}", path.display());
            }
        }
    }

    #[test]
    fn nothing_is_ended_beside_a_writer_or_a_trial_or_without_an_answer() {
        let (area, first) = kept(None);
        let note = area.0.join("pty-supervisor").join(SEAT).join("generation");
        let generation = fs::read(&note).unwrap();
        let writer = Writer::default();
        writer.acquire(&area.0).unwrap();
        let (all, code) = supervisor(&area, &["stop", SEAT]);
        assert!(code == 1 && all.contains("another data writer") && all.contains("nothing was ended"), "{all}");
        // Looking needs no writer.
        assert_eq!(supervisor(&area, &["list"]).1, 0);
        drop(writer);
        let trial = lock::begin_trial(&area.install()).unwrap().unwrap();
        let (all, code) = supervisor(&area, &["stop", SEAT]);
        assert!(code == 1 && all.contains("an update is being tried"), "{all}");
        drop(trial);
        assert_eq!(fs::read(&note).unwrap(), generation);
        assert!(first.shell.is_running());

        // What is not a seat, and a seat nobody answers for.
        let state = area.0.join("pty-supervisor");
        fs::write(state.join("notes"), b"x").unwrap();
        fs::create_dir(state.join("c3000003")).unwrap();
        let (all, code) = supervisor(&area, &["list"]);
        assert!(code == 3 && all.contains("c3000003\n  NOT CONFIRMED") && all.contains("notes\n  not a session"), "{all}");
        assert!(first.holder.kill());
        // (Its channel can still be there for a moment when it counts as
        // gone: the last of its threads closes it.)
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (all, code) = supervisor(&area, &["list"]);
            assert!(code == 3 && all.contains("NOT CONFIRMED") && !all.contains("\n  running"), "{all}");
            if all.contains("NOT CONFIRMED: its holder is gone") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{all}");
            std::thread::sleep(Duration::from_millis(50));
        }
        let (all, code) = supervisor(&area, &["stop", SEAT]);
        assert!(code == 1 && all.contains("was NOT ended"), "{all}");
        assert!(state.join(SEAT).join("intent").is_file());
        #[cfg(unix)]
        for endpoint in ["bt-seat", "bt-output"] {
            let _ = fs::remove_dir_all(format!("/tmp/{endpoint}-{}", first.birth));
        }
    }

    /// BT-005 FR-21, BT-010 FR-19: all of them, the locked one too, and
    /// only where somebody at a terminal says so.
    #[test]
    fn all_end_only_after_a_word_on_a_terminal() {
        let (locked, key) = Lock::issue("agent-7".into());
        let area = saved(&[(SEAT, Some(locked)), ("b2000002", None)]);
        let first = area.call(SEAT, "start", "");
        let second = area.call("b2000002", "start", "");
        let all_run = || [&first, &second].iter().all(|one| one.shell.is_running() && one.holder.is_running());
        let index = fs::read(index_of(&area)).unwrap();

        let (all, code) = supervisor(&area, &["quit"]);
        assert!(code == 1 && all.contains("confirmed on a terminal"), "{all}");
        let shown = typed(&area, &["quit"], "Type QUIT to confirm:", "yes");
        assert!(shown.contains("2 will be ended") && shown.contains("nothing was ended"), "{shown}");
        let own = command(&area, &["quit"]).env("BROWSER_TERMINAL_SESSION", "b2000002").output().unwrap();
        assert!(!own.status.success() && String::from_utf8_lossy(&own.stderr).contains("inside one of those sessions"));
        assert!(all_run() && !area.0.join("pty-supervisor/quit").exists());

        let shown = typed(&area, &["quit"], "Type QUIT to confirm:", "QUIT");
        assert!(shown.contains("ended: 2") && !shown.contains(&key), "{shown}");
        for one in [&first, &second] {
            assert!(!one.shell.is_running() && !one.holder.is_running());
        }
        // Accounted for: the next server restores, and the tabs are there.
        assert!(!area.0.join("pty-supervisor").exists());
        assert_eq!(supervisor(&area, &["list"]).1, 0);
        assert_eq!(fs::read(index_of(&area)).unwrap(), index);
        let log = audit(&area);
        assert_eq!(log.matches("supervisor quit").count(), 2, "{log}");
    }

    /// BT-005 FR-21: what cannot be told to end is not passed over.
    #[test]
    fn a_seat_that_cannot_be_read_is_not_counted_as_ended() {
        let (area, first) = kept(None);
        let intent = area.0.join("pty-supervisor").join(SEAT).join("intent");
        let written = fs::read(&intent).unwrap();
        let mut note: serde_json::Value = serde_json::from_slice(&written).unwrap();
        note["protocol"] = 99.into();
        fs::write(&intent, note.to_string()).unwrap();
        let (all, code) = supervisor(&area, &["quit"]);
        assert!(code == 1 && all.contains("kept by a version") && all.contains("nothing was ended"), "{all}");
        let second = area.call("b2000002", "start", "");
        let shown = typed(&area, &["quit"], "Type QUIT to confirm:", "QUIT");
        assert!(shown.contains("1 will be ended") && shown.contains("1 cannot be told to end from here"), "{shown}");
        assert!(shown.contains("ended: 1") && shown.contains("NOT confirmed to have ended: a1000001"), "{shown}");
        assert!(!second.holder.is_running() && first.holder.is_running() && first.shell.is_running());
        assert_eq!(supervisor(&area, &["list"]).1, 3);
        fs::write(&intent, written).unwrap();
        // It was not asked: the next server has nothing to wait for.
        assert!(!area.0.join("pty-supervisor/quit").exists());

        // A process that is not the one on record. Its channel answers.
        let result = area.0.join("pty-supervisor").join(SEAT).join("result");
        let written = fs::read(&result).unwrap();
        let mut note: serde_json::Value = serde_json::from_slice(&written).unwrap();
        note["started"]["created"] = (note["started"]["created"].as_u64().unwrap() + 1).into();
        fs::write(&result, note.to_string()).unwrap();
        let (all, code) = supervisor(&area, &["list"]);
        assert!(code == 3 && all.contains("its holder runs") && !all.contains("is gone"), "{all}");
        let (all, code) = supervisor(&area, &["stop", SEAT]);
        assert!(code == 1 && all.contains("was NOT ended") && first.shell.is_running(), "{all}");
        fs::write(&result, written).unwrap();
        assert_eq!(supervisor(&area, &["stop", SEAT]).1, 0);
    }

    /// A quit that was cut off when all had ended, and one of which that is
    /// not known.
    #[test]
    fn a_quit_that_was_cut_off_is_settled_by_the_next() {
        use browser_terminal::supervisor::shutdown;
        let area = saved(&[]);
        fs::create_dir(area.0.join("pty-supervisor")).unwrap();
        let me = browser_terminal::update::process::ProcessId::current();
        let gone = browser_terminal::update::process::ProcessId { created: me.created + 1, ..me };
        let ask = |holder| {
            let one = shutdown::Target { seat: SEAT.into(), birth: uuid::Uuid::new_v4(), holder };
            shutdown::accept(&area.0, uuid::Uuid::new_v4(), vec![one.clone()]).unwrap();
            one
        };
        // Its holder is there, whatever it does.
        ask(me);
        for command in ["list", "quit"] {
            let (all, code) = supervisor(&area, &[command]);
            assert!(code != 0 && all.contains("A quit is not settled"), "{all}");
        }
        fs::remove_dir_all(area.0.join("pty-supervisor/quit")).unwrap();
        // One that was cut off when the seat's place had been cleared away,
        // with its recovery record.
        let one = ask(gone);
        let records = area.0.join("pty-supervisor/records");
        fs::create_dir(&records).unwrap();
        fs::write(records.join(format!("{}.json", one.birth)), "{}").unwrap();
        let (all, code) = supervisor(&area, &["quit"]);
        assert!(code == 0 && all.contains("confirmed now"), "{all}");
        assert!(!area.0.join("pty-supervisor").exists());
        // One of which not even the request is left.
        let quit = area.0.join("pty-supervisor/quit");
        fs::create_dir_all(quit.join(uuid::Uuid::new_v4().to_string())).unwrap();
        fs::write(quit.join(".DS_Store"), "").unwrap();
        assert_eq!(supervisor(&area, &["list"]).1, 3);
        assert_eq!(supervisor(&area, &["quit"]).1, 0);
        assert!(!quit.exists());
    }

    /// The holder did not answer a quit in time, and goes on after it.
    #[cfg(unix)]
    #[test]
    fn a_quit_that_was_not_confirmed_is_carried_out_by_the_next() {
        let (area, first) = kept(None);
        // SAFETY: processes that this test started, and that still run.
        let signal = |pid: u32, signal| assert_eq!(unsafe { libc::kill(pid as i32, signal) }, 0);
        signal(first.holder.pid, libc::SIGSTOP);
        let shown = typed(&area, &["quit"], "Type QUIT to confirm:", "QUIT");
        signal(first.holder.pid, libc::SIGCONT);
        assert!(shown.contains("NOT confirmed to have ended: a1000001") && shown.contains("Run `supervisor quit` again"), "{shown}");
        // It finds the request, and ends what it has.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !supervisor(&area, &["list"]).0.contains("ended; the server still has to remove its record") {
            assert!(std::time::Instant::now() < deadline);
        }
        let (all, code) = supervisor(&area, &["quit"]);
        assert!(code == 0 && all.contains("confirmed now"), "{all}");
        assert!(!first.holder.is_running() && !area.0.join("pty-supervisor").exists());
    }

    #[cfg(unix)]
    #[track_caller]
    fn gone(process: &browser_terminal::update::process::ProcessId) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while process.is_running() {
            if std::time::Instant::now() > deadline {
                let all = Command::new("ps").args(["-axo", "pid,ppid,pgid,stat,wchan,tty,command"]).output().unwrap();
                panic!("{} stays\n{}", process.pid, String::from_utf8_lossy(&all.stdout));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The holder ended all, and could not say so in the request: its own
    /// folder says it. And what a server's quit could not save is told here,
    /// since the next server hears nothing of a quit that is settled.
    #[cfg(unix)]
    #[test]
    fn a_quit_whose_holder_could_not_answer_there_is_settled_by_the_next() {
        let (area, first) = kept(None);
        // SAFETY: a process that this test started, and that still runs.
        let signal = |signal| assert_eq!(unsafe { libc::kill(first.holder.pid as i32, signal) }, 0);
        signal(libc::SIGSTOP);
        typed(&area, &["quit"], "Type QUIT to confirm:", "QUIT");
        signal(libc::SIGCONT);
        gone(&first.holder);
        let quit = fs::read_dir(area.0.join("pty-supervisor/quit")).unwrap().next().unwrap().unwrap().path();
        fs::remove_file(quit.join(&first.birth)).unwrap();
        fs::remove_file(quit.join("saved")).unwrap();
        let (all, code) = supervisor(&area, &["quit"]);
        assert!(code == 0 && all.contains("confirmed now") && all.contains("cut off before the tabs were saved"), "{all}");
        assert!(audit(&area).contains("cut off before the tabs were saved"));
        assert!(!area.0.join("pty-supervisor").exists());
    }

    /// One whose place cannot be cleared away keeps nothing of the others,
    /// and the quit is not called settled for it.
    #[cfg(unix)]
    #[test]
    fn what_stays_of_one_seat_keeps_no_other() {
        let area = saved(&[(SEAT, None), ("b2000002", None)]);
        let [one, other] = [SEAT, "b2000002"].map(|seat| area.call(seat, "start", "").holder);
        // SAFETY: processes that this test started, and that still run.
        let signal = |of: &browser_terminal::update::process::ProcessId, what| assert_eq!(unsafe { libc::kill(of.pid as i32, what) }, 0);
        let place = area.0.join("pty-supervisor").join(SEAT);
        let _ = fs::remove_file(place.join("lock"));
        fs::create_dir(place.join("lock")).unwrap();
        signal(&one, libc::SIGSTOP);
        signal(&other, libc::SIGSTOP);
        let shown = typed(&area, &["quit"], "Type QUIT to confirm:", "QUIT");
        assert!(shown.contains("NOT confirmed to have ended: a1000001, b2000002;"), "{shown}");
        signal(&one, libc::SIGCONT);
        gone(&one);
        // The other one is all that is left to end.
        let shown = std::thread::scope(|scope| {
            scope.spawn(|| {
                // (Not before it is asked again: it would end by itself.)
                let deadline = std::time::Instant::now() + Duration::from_secs(40);
                while fs::read_dir(area.0.join("pty-supervisor/quit")).unwrap().count() < 2 && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                signal(&other, libc::SIGCONT);
            });
            typed(&area, &["quit"], "Type QUIT to confirm:", "QUIT")
        });
        assert!(shown.contains("ended: 1") && !shown.contains("NOT confirmed") && shown.contains("A quit is not settled"), "{shown}");
        assert!(place.exists() && !area.0.join("pty-supervisor/b2000002").exists());
        let (all, code) = supervisor(&area, &["quit"]);
        assert!(code == 1 && all.contains("A quit is not settled"), "{all}");
        fs::remove_dir(place.join("lock")).unwrap();
        let (all, code) = supervisor(&area, &["quit"]);
        assert!(code == 0 && all.contains("confirmed now"), "{all}");
        assert!(!area.0.join("pty-supervisor").exists());
    }

    /// The holder was lost before it could end it: that its last output may
    /// be missing is told once, by whoever settles that quit.
    #[cfg(unix)]
    #[test]
    fn what_a_lost_holder_had_is_told_when_its_quit_is_settled() {
        let (area, first) = kept(None);
        // SAFETY: a process that this test started, and that still runs.
        let signal = |what| assert_eq!(unsafe { libc::kill(first.holder.pid as i32, what) }, 0);
        signal(libc::SIGSTOP);
        typed(&area, &["quit"], "Type QUIT to confirm:", "QUIT");
        signal(libc::SIGKILL);
        gone(&first.holder);
        // (Its shell goes when it sees that: a quit looks only once.)
        gone(&first.shell);
        let shown = typed(&area, &["quit"], "Type QUIT to confirm:", "QUIT");
        assert!(shown.contains("ended: 1") && shown.contains("was lost; its last output may be missing"), "{shown}");
        assert_eq!(audit(&area).matches("its last output may be missing").count(), 1);
        assert!(!area.0.join("pty-supervisor").exists());
    }

    /// A file of a seat could not be removed when all had ended: the next
    /// quit goes on with that, although nothing is left to be ended.
    #[test]
    fn a_seat_that_was_half_cleared_away_is_settled_by_the_next() {
        let (area, first) = kept(None);
        let place = area.0.join("pty-supervisor").join(SEAT);
        let _ = fs::remove_file(place.join("lock"));
        fs::create_dir(place.join("lock")).unwrap();
        let shown = typed(&area, &["quit"], "Type QUIT to confirm:", "QUIT");
        assert!(shown.contains("NOT confirmed to have ended: a1000001"), "{shown}");
        assert!(!first.holder.is_running() && !first.shell.is_running());
        // Its end is known, and it still has no other place.
        for command in ["quit", "list"] {
            let (all, code) = supervisor(&area, &[command]);
            assert!(code != 0 && all.contains("A quit is not settled"), "{command}: {all}");
        }
        fs::remove_dir(place.join("lock")).unwrap();
        let (all, code) = supervisor(&area, &["quit"]);
        assert!(code == 0 && all.contains("confirmed now"), "{all}");
        assert!(!area.0.join("pty-supervisor").exists());
        assert_eq!(fs::read_dir(area.install().join("holders")).unwrap().count(), 0);
        let (all, code) = supervisor(&area, &["list"]);
        assert!(code == 0 && all.contains("no session is kept"), "{all}");
    }

    /// Whoever is ended while it asks leaves a terminal that can be used.
    #[cfg(unix)]
    #[test]
    fn a_prompt_that_is_ended_gives_the_echo_back() {
        let (area, first) = kept(Some(Lock::issue("agent-7".into()).0));
        let product = layout::product_path(&area.install(), Slot::A);
        // The number of the inner shell is that of the product.
        let script = format!(
            "sh -c '(sleep 2; kill $$) & exec \"{}\" supervisor stop {SEAT} --config config.toml'; stty -a; echo over",
            product.display()
        );
        let shown = on_a_terminal(&area.0, "/bin/sh", vec!["-c".into(), script], "(not shown):", None);
        assert!(shown.contains("no operation key was given") && shown.contains("over"), "{shown}");
        for mode in ["echo", "icanon", "isig"] {
            assert!(shown.split_whitespace().any(|word| word == mode), "{mode}: {shown}");
        }
        assert!(first.shell.is_running());
    }

    /// One that does not answer is not one that is gone.
    #[cfg(unix)]
    #[test]
    fn a_holder_that_is_stopped_is_neither_gone_nor_ended() {
        let (area, first) = kept(None);
        // SAFETY: the holder that this test started, and that still runs.
        let signal = |signal| assert_eq!(unsafe { libc::kill(first.holder.pid as i32, signal) }, 0);
        signal(libc::SIGSTOP);
        let (listed, unsure) = supervisor(&area, &["list"]);
        let (stopped, code) = supervisor(&area, &["stop", SEAT]);
        signal(libc::SIGCONT);
        assert!(unsure == 3 && listed.contains("its holder runs and did not answer"), "{listed}");
        assert!(code == 1 && stopped.contains("was NOT ended"), "{stopped}");
        assert!(first.shell.is_running());
        assert_eq!(supervisor(&area, &["list"]).1, 0);
    }

    #[test]
    fn an_area_without_seats_says_so_and_stays_as_it_is() {
        let area = Area::new();
        fs::write(area.0.join("config.toml"), format!("port = 1\ntoken = '{TOKEN}'\n")).unwrap();
        for args in [&["list"][..], &["quit"]] {
            let (all, code) = supervisor(&area, args);
            assert!(code == 0 && all.contains("no session is kept"), "{all}");
        }
        assert_eq!(supervisor(&area, &["stop", SEAT]).1, 1);
        assert!(!area.0.join("bt-writer.lock").exists() && !area.0.join("pty-supervisor").exists());
    }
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
