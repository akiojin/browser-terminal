//! BT-008 FR-17/18. Instrumented builds only. A synthetic, finite workload
//! under a disposable install, isolated from ordinary tabs and their store.
//! Holders have no general-purpose spawn, input, or network interface.
#[cfg(target_os = "macos")]
mod confirm;
mod holder;
#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod os;
#[cfg(windows)]
#[path = "windows.rs"]
mod os;
mod picture;
mod picture_input;
#[cfg(target_os = "macos")]
mod pressure;
mod renderer;
mod wire;

use browser_terminal::{
    image::Images,
    install,
    update::{
        build,
        journal::write_atomically,
        process::ProcessId,
        spawn::{self, SelfRecord},
    },
};
use bt_install::{layout, selection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const PROTOCOL: u32 = 7;
const RUN: &str = "BT_DEBUG_SUPERVISOR_RUN";
const HOLDER: &str = "--comparison-holder";
const PROBE: &str = "--comparison-capabilities";
static ACTIVE: OnceLock<PathBuf> = OnceLock::new();
static START: OnceLock<Value> = OnceLock::new();
static LOGIN: OnceLock<Uuid> = OnceLock::new();

// The GUI entry takes no arguments at logon. Only an explicitly prepared,
// disposable install may infer its own config. A broken fixture must fail
// closed rather than opening a normal profile.
fn login_fixture(install: &Path) -> io::Result<Option<(Uuid, PathBuf)>> {
    let Some(root) = install.parent() else {
        return Ok(None);
    };
    let Some(id) = root
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("bt 更新 e2e-login-"))
    else {
        return Ok(None);
    };
    let run = Uuid::parse_str(id).map_err(io::Error::other)?;
    let area = root.join("config dir");
    let config = area.join("config.toml");
    let dir = area.join(run.to_string());
    let expected = env::temp_dir()
        .canonicalize()?
        .join(format!("bt 更新 e2e-login-{run}"));
    require(
        root.canonicalize()? == expected
            && install.canonicalize()? == expected.join("install")
            && dir.canonicalize()? == expected.join("config dir").join(run.to_string())
            && config.symlink_metadata()?.is_file()
            && dir.join("operator").is_file()
            && Plan::load(&dir)?.run == run,
        "unrecognized login fixture",
    )?;
    Ok(Some((run, config)))
}

pub fn login_config() -> io::Result<Option<PathBuf>> {
    let Some((install, _)) = install::current_install() else {
        return Ok(None);
    };
    let Some((run, config)) = login_fixture(&install)? else {
        return Ok(None);
    };
    require(env::var_os(RUN).is_none(), "unexpected supervised login")?;
    let dir = config.parent().unwrap().join(run.to_string());
    if dir.join("route.json").is_file() {
        join_driver(&dir, run)?;
    }
    let _ = LOGIN.set(run);
    let _ = START.set(startup());
    Ok(Some(config))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Service {
    run: Uuid,
    writer: ProcessId,
    port: u16,
    public_key: String,
}

impl Service {
    fn matches(&self, run: Uuid, writer: ProcessId) -> bool {
        self.run == run
            && self.writer == writer
            && self.port != 0
            && self.public_key.len() == 64
            && self.public_key.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

// The preparing process and its release server do not survive a logoff.
// Rendezvous once, before any runtime or tray threads start. Only the
// loopback port and test verification key cross the logon boundary.
fn join_driver(dir: &Path, run: Uuid) -> io::Result<()> {
    let service = dir.join("service.json");
    let ready = dir.join("awaiting-driver");
    require(
        !service.try_exists()? && !ready.try_exists()?,
        "already used",
    )?;
    let writer = ProcessId::current();
    record(&ready, &writer)?;
    let deadline = Instant::now() + Duration::from_secs(180);
    while !service.try_exists()? {
        require(
            Instant::now() < deadline && !dir.join("abort").exists(),
            "operator timeout",
        )?;
        thread::sleep(Duration::from_millis(100));
    }
    let s: Service = read(&service)?;
    require(s.matches(run, writer), "wrong observer")?;
    let root = dir.parent().unwrap().parent().unwrap();
    env::set_var(RUN, run.to_string());
    env::set_var(
        "BT_DEBUG_UPDATE_API",
        format!("http://127.0.0.1:{}", s.port),
    );
    env::set_var("BT_DEBUG_UPDATE_KEYS", s.public_key);
    env::set_var("BT_DEBUG_UPDATE_WAIT_AFTER_COMMIT", dir.join("hold-commit"));
    env::set_var("BT_DEBUG_TRAY_PICKS", root.join("tray picks.txt"));
    env::set_var("BT_NO_TRAY", "1");
    #[cfg(windows)]
    env::set_var(
        "BT_DEBUG_AUTOSTART_KEY",
        format!(r"Software\browser-terminal-test\bt-更新-e2e-login-{run}\Run"),
    );
    #[cfg(target_os = "macos")]
    env::set_var("BT_DEBUG_AUTOSTART_KEY", root.join("LaunchAgents"));
    Ok(())
}

#[test]
fn comparison_driver_is_bound_to_this_trial_and_writer() {
    let run = Uuid::new_v4();
    let writer = ProcessId::current();
    let mut service = Service {
        run,
        writer,
        port: 1234,
        public_key: "1a".repeat(32),
    };
    assert!(service.matches(run, writer));
    assert!(!service.matches(Uuid::new_v4(), writer));
    assert!(!service.matches(
        run,
        ProcessId {
            created: 0,
            ..writer
        }
    ));
    service.port = 0;
    assert!(!service.matches(run, writer));
    service.port = 1234;
    service.public_key.replace_range(..1, ",");
    assert!(!service.matches(run, writer));
}

#[cfg(windows)]
pub fn window_closed() {
    if let Some(dir) = ACTIVE.get().filter(|d| d.join("operator").is_file()) {
        let _ = record(&dir.join("window-closed"), &ProcessId::current());
    }
}

// The OS can terminate the process at any point during CTRL_CLOSE_EVENT.
// Only the closing host can prove that all holders finished in time.
#[cfg(windows)]
pub fn witness_window_exit() {
    let Some(dir) = ACTIVE.get() else { return };
    let writer = ProcessId::current();
    if read::<ProcessId>(&dir.join("window-closed")).ok() != Some(writer)
        || read::<ProcessId>(&dir.join("quit")).ok() != Some(writer)
    {
        return;
    }
    let Ok(plan) = Plan::load(dir) else { return };
    let deadline = Instant::now() + Duration::from_secs(15);
    for i in 0..plan.count() {
        let Ok(result) = read::<spawn::RelayResult>(&dir.join(format!("result-{i}.json"))) else {
            return;
        };
        let Some(holder) = result.started else { return };
        while holder.is_running() {
            if Instant::now() >= deadline || dir.join("abort").exists() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let Ok(end) = read::<Value>(&dir.join(format!("ended-{i}.json"))) else {
            return;
        };
        if end["reason"] != "quit" || end["drained"] != true {
            return;
        }
    }
    let _ = record(&dir.join("grace-complete"), &writer);
}

#[cfg(test)]
#[test]
fn login_fixture_requires_matching_install_config_and_plan() {
    let run = Uuid::new_v4();
    let root = env::temp_dir().join(format!("bt 更新 e2e-login-{run}"));
    let install = root.join("install");
    let area = root.join("config dir");
    let dir = area.join(run.to_string());
    fs::create_dir(&root).unwrap();
    fs::create_dir(&install).unwrap();
    fs::create_dir_all(&dir).unwrap();
    assert!(login_fixture(&install).is_err());
    fs::write(area.join("config.toml"), []).unwrap();
    fs::write(dir.join("operator"), []).unwrap();
    let plan = |id| {
        record(
            &dir.join("plan.json"),
            &json!({"run":id, "seats":2, "by_seat":true, "images":"host"}),
        )
        .unwrap()
    };
    plan(Uuid::new_v4());
    assert!(login_fixture(&install).is_err());
    plan(run);
    assert_eq!(
        login_fixture(&install).unwrap(),
        Some((run, area.join("config.toml")))
    );
    assert_eq!(
        login_fixture(&env::temp_dir().join("other/install")).unwrap(),
        None
    );
    fs::remove_dir_all(&root).unwrap();
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    run: Uuid,
    by_seat: bool,
    seats: usize,
    images: String,
}
impl Plan {
    fn load(dir: &Path) -> io::Result<Self> {
        let plan: Self = read(&dir.join("plan.json"))?;
        require(
            dir.file_name() == Some(plan.run.to_string().as_ref())
                && ((1..=4).contains(&plan.seats)
                    || (cfg!(target_os = "macos")
                        && dir.join("probe-pressure").is_file()
                        && ((!plan.by_seat && plan.seats == 9)
                            || (plan.seats == 10
                                && (dir.join("probe-shared").is_file()
                                    || dir.join("probe-broker").is_file()
                                    || (plan.images == "host"
                                        && dir.join("probe-reservations").is_file()))))))
                && matches!(plan.images.as_str(), "holder" | "host"),
            "invalid experiment",
        )?;
        Ok(plan)
    }
    fn count(&self) -> usize {
        if self.by_seat {
            self.seats
        } else {
            1
        }
    }
}

fn require(ok: bool, what: &str) -> io::Result<()> {
    ok.then_some(())
        .ok_or_else(|| io::Error::other(what.to_owned()))
}
fn read<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
fn record(path: &Path, v: &impl Serialize) -> io::Result<()> {
    write_atomically(path, &serde_json::to_vec(v)?)
}
fn hash(exe: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut fs::File::open(exe)?, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}
fn write_frame(s: &mut impl Write, v: &impl Serialize) -> io::Result<()> {
    let b = serde_json::to_vec(v)?;
    s.write_all(&(b.len() as u32).to_le_bytes())?;
    s.write_all(&b)
}
fn frame<T: serde::de::DeserializeOwned>(s: &mut impl Read) -> io::Result<T> {
    let mut n = [0; 4];
    s.read_exact(&mut n)?;
    let n = u32::from_le_bytes(n) as usize;
    require(n <= 128 * 1024, "oversized comparison message")?;
    let mut bytes = vec![0; n];
    s.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn startup() -> Value {
    let r = SelfRecord::take();
    // Never serialize the SelfRecord itself: its environment includes
    // everything the test runner inherited.
    json!({"process":r.process,"parent":r.parent_pid,"ambient":r.job,"console":r.has_console,
           "group":r.process_group,"session":r.session,"exe":env::current_exe().ok(),
           "launcher": install::LaunchInfo::from_env().map(|l|l.launcher_version)})
}

pub fn internal() {
    let mut args = env::args_os().skip(1);
    match args.next().as_deref().and_then(|s| s.to_str()) {
        Some(PROBE) => {
            println!("{} {PROTOCOL}", build::version());
            std::process::exit(0);
        }
        Some(HOLDER) => {
            // The relay starts the verified copy in the lab directory.
            let result = (|| -> io::Result<()> {
                let dir = env::current_dir()?;
                let i: usize = args
                    .next()
                    .and_then(|v| v.to_str()?.parse().ok())
                    .ok_or_else(|| io::Error::other("missing holder id"))?;
                let plan = Plan::load(&dir)?;
                require(i < plan.count(), "unknown holder")?;
                if let Err(e) = holder::run(&dir, i, &plan, startup()) {
                    let _ = record(&dir.join("error.json"), &e.to_string());
                    return Err(e);
                }
                Ok(())
            })();
            std::process::exit(if result.is_ok() { 0 } else { 1 })
        }
        Some("--comparison-counter") => holder::counter(),
        _ => {
            if env::var_os(RUN).is_some() {
                let _ = START.set(startup());
            } else if cfg!(windows) && env::var("BT291_RESTORE_CONTEXT").as_deref() == Ok("yes") {
                // 4b restores without a supervisor, so it has no host-*.json.
                let r = SelfRecord::take();
                println!(
                    "BT291_RESTORE_CONTEXT {}",
                    json!({
                        "process":r.process,"parent":r.parent_pid,"console":r.has_console,"ambient":r.job
                    })
                );
            }
        }
    }
}

// A digest is immutable. Never overwrite a copy (including one in use),
// and never execute a file that differed even before our capability probe.
fn copy_of(install: &Path, exe: &Path, digest: &str) -> io::Result<PathBuf> {
    let parent = install.join("holders").join(digest);
    fs::create_dir_all(&parent)?;
    let target = parent.join(layout::PRODUCT_FILE);
    if !target.try_exists()? {
        let tmp = parent.join(Uuid::new_v4().to_string());
        fs::copy(exe, &tmp)?;
        let publish = fs::hard_link(&tmp, &target);
        fs::remove_file(tmp)?;
        publish?;
    }
    require(
        target.symlink_metadata()?.is_file() && hash(&target)? == digest,
        "holder digest mismatch",
    )?;
    let answer = std::process::Command::new(&target).arg(PROBE).output()?;
    require(
        answer.status.success()
            && String::from_utf8_lossy(&answer.stdout).trim()
                == format!("{} {PROTOCOL}", build::version()),
        "holder protocol mismatch",
    )?;
    Ok(target)
}

#[derive(Serialize, Deserialize)]
struct Hello {
    run: Uuid,
    version: u32,
    owner: ProcessId,
    holder: ProcessId,
    key: String,
}

fn supervise(dir: &Path, plan: &Plan) -> io::Result<()> {
    let (install, slot) =
        install::current_install().ok_or_else(|| io::Error::other("expected installed product"))?;
    require(
        selection::read(&install).is_ok_and(|s| s.confirmed() == slot),
        "unconfirmed slot",
    )?;
    let me = ProcessId::current();
    let mut start = START.get().cloned().unwrap_or_default();
    start["slot"] = json!(slot.name());
    start["job"] = json!(browser_terminal::update::job::ambient());
    record(&dir.join(format!("host-{}.json", me.pid)), &start)?;
    let state = dir.join("pty-supervisor");
    // A partial activation never permits rebuilding a missing holder.
    let new = match fs::create_dir(&state) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };
    if new {
        let exe = env::current_exe()?;
        let digest = hash(&exe)?;
        let copy = copy_of(&install, &exe, &digest)?;
        // Only the lab gets these files. Neither the credentials nor a
        // snapshot of the user's environment go in the launch records.
        record(&state.join("key"), &Uuid::new_v4().to_string())?;
        for i in 0..plan.count() {
            let spec = spawn::Spec {
                program: copy.to_string_lossy().into_owned(),
                args: vec![HOLDER.into(), i.to_string()],
                env: env::vars()
                    .filter(|(k, _)| {
                        matches!(
                            k.to_ascii_uppercase().as_str(),
                            "PATH"
                                | "SYSTEMROOT"
                                | "WINDIR"
                                | "SYSTEMDRIVE"
                                | "TEMP"
                                | "TMP"
                                | "TMPDIR"
                                | "LANG"
                                | "USERPROFILE"
                                | "COMSPEC"
                                | "PSMODULEPATH"
                                | "LOCALAPPDATA"
                                | "APPDATA"
                        )
                    })
                    .collect(),
                current_dir: dir.to_string_lossy().into_owned(),
            };
            let intent = json!({"host":me,"run":plan.run,"digest":digest,"version":build::version(),"protocol":PROTOCOL,"slot":slot.name(),"args":spec.args});
            record(&dir.join(format!("intent-{i}.json")), &intent)?;
            let path = dir.join(format!("result-{i}.json"));
            match spawn::start_successor(&exe, &spec, &state.join(format!("relay-{i}"))) {
                Ok(reply) => record(&path, &reply)?,
                Err(e) => {
                    record(&path, &json!({"error":e.to_string()}))?;
                    return Err(io::Error::other(e.to_string()));
                }
            }
        }
    }
    for i in 0..plan.count() {
        let result: spawn::RelayResult = read(&dir.join(format!("result-{i}.json")))?;
        let holder = result
            .started
            .ok_or_else(|| io::Error::other("missing holder"))?;
        let hello = Hello {
            run: plan.run,
            version: PROTOCOL,
            owner: me,
            holder,
            key: read(&state.join("key"))?,
        };
        let dir = dir.to_owned();
        let plan = plan.clone();
        thread::spawn(move || {
            if let Err(e) = observe(&dir, i, &plan, hello) {
                if !dir.join("quit").exists() {
                    if e.kind() == io::ErrorKind::InvalidData {
                        let _ = record(
                            &dir.join(format!("held-{i}.json")),
                            &json!({"host":me,"reason":e.to_string()}),
                        );
                    }
                    let _ = record(&dir.join(format!("disconnected-{i}.json")), &e.to_string());
                }
            }
        });
    }
    Ok(())
}

fn observe(dir: &Path, i: usize, plan: &Plan, hello: Hello) -> io::Result<()> {
    let end = Instant::now() + Duration::from_secs(40);
    let mut link = loop {
        require(hello.holder.is_running(), "holder exited")?;
        match os::connect(plan.run, i, hello.holder.pid) {
            Ok(link) => break link,
            Err(_) if Instant::now() < end => thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e),
        }
    };
    write_frame(&mut link, &hello)?;
    #[cfg(target_os = "macos")]
    let mut confirm = i == 0 && dir.join("probe-confirm").is_file();
    let mut receiver = picture::Receiver::default();
    let mut retained = vec![];
    let mut wire = (i == 0 && dir.join("probe-wire").is_file()).then(wire::Extractor::default);
    let screen = dir.join("probe-screen").is_file();
    if plan.images == "host"
        && wire.is_none()
        && !dir.join("probe-images").is_file()
        && !dir.join("probe-pressure").is_file()
    {
        for _ in 0..if plan.by_seat { 1 } else { plan.seats } {
            retained.push(image_replay()?);
        }
    }
    loop {
        let mut row: Value = frame(&mut link)?;
        require(
            row["holder"] == json!(hello.holder) && row["run"] == json!(plan.run),
            "wrong holder",
        )?;
        row["host"] = json!(hello.owner);
        row["images"] = json!(plan.images);
        if plan.images == "host" {
            row["image_replay"] = json!(!retained.is_empty());
        }
        if let Some(w) = &mut wire {
            row["wire"] = w.receive(&mut link, plan.images == "holder", screen)?;
        }
        if i == 0 && dir.join("probe-images").is_file() {
            row["picture"] = receiver.receive(&mut link, dir, &row, plan.images == "holder")?;
        }
        record(&dir.join(format!("link-{i}.json")), &row)?;
        #[cfg(target_os = "macos")]
        if confirm && row["seats"][0]["seq"].as_u64().unwrap_or_default() >= 3 {
            confirm::receive(&mut link, dir, &hello, &row)?;
            confirm = false;
        }
    }
}

// The lab is a separate workload, never a proxy for a user's sessions.
// Called exclusively with the writer lock, never by a trial. Err: the
// product's seats were not acquired, and the caller must not open service.
// A failure of the comparison workload itself stays with its own driver.
pub fn owned(area: &Path) -> Result<(), String> {
    let Some(run) = LOGIN
        .get()
        .copied()
        .or_else(|| env::var(RUN).ok().and_then(|v| Uuid::parse_str(&v).ok()))
    else {
        return Ok(());
    };
    if ACTIVE.get().is_some() {
        return Ok(());
    }
    let dir = area.join(run.to_string());
    // No diagnostics on disk until the disposable fixture is known.
    // In particular, a stale debug environment must never create a
    // directory next to a real configuration file.
    if !dir.canonicalize().is_ok_and(|p| p == dir)
        || !env::temp_dir()
            .canonicalize()
            .is_ok_and(|tmp| dir.starts_with(tmp))
        || !area
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name.to_string_lossy().starts_with("bt 更新 e2e-"))
    {
        eprintln!("comparison: expected disposable test directory");
        return Ok(());
    }
    if dir.join("product-holder").is_file() {
        return browser_terminal::supervisor::holder::observe_update(&dir).map_err(|e| {
            let _ = record(&dir.join("error.json"), &e.to_string());
            format!("restore deferred: holder takeover failed: {e}")
        });
    }
    let result = (|| -> io::Result<()> {
        let plan = Plan::load(&dir)?;
        supervise(&dir, &plan)?;
        browser_terminal::supervisor::save_probe::arm(&dir);
        let _ = ACTIVE.set(dir.clone());
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!("comparison: {e}");
        let _ = record(&dir.join("error.json"), &e.to_string());
        let _ = fs::write(dir.join("abort"), []);
    }
    Ok(())
}

pub fn quit() {
    if let Err(e) = browser_terminal::supervisor::holder::quit_update() {
        eprintln!("holder fixture: {e}");
    }
    if let Some(dir) = ACTIVE.get() {
        if let Err(e) = record(&dir.join("quit"), &ProcessId::current()) {
            eprintln!("comparison: shutdown request: {e}");
        } else if dir.join("pause-during-save").is_file() {
            browser_terminal::supervisor::save_probe::requested(dir);
        } else {
            #[cfg(target_os = "macos")]
            confirm::retire(dir);
        }
    }
}

// Keep this observation independent of quit(): the test must fail if
// recording the request moves to the far side of coordinator.shutdown().
#[cfg(target_os = "macos")]
pub async fn before_final_save() {
    let Some(dir) = ACTIVE.get() else {
        return;
    };
    let pause = dir.join("pause-before-save");
    if !pause.is_file() {
        return;
    }
    let _ = record(&dir.join("before-save"), &ProcessId::current());
    let deadline = Instant::now() + Duration::from_secs(15);
    while pause.is_file() && Instant::now() < deadline && !dir.join("abort").exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Run the same interrupted OSC on either side of IPC. Throw away the
/// decoder halfway through conversion and replay from the last safe byte.
/// Retain the image cache through the resource sample.
fn image_replay() -> io::Result<Images> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01".to_vec();
    png.resize(256 * 1024, 0);
    let raw = format!("\x1b]1337;File=inline=1:{}\x07after", STANDARD.encode(&png));
    let mut interrupted = Images::default();
    require(
        interrupted
            .lift(&raw.as_bytes()[..raw.len() / 2])
            .is_empty(),
        "partial image escaped",
    )?;
    drop(interrupted);
    let mut again = Images::default();
    let mut out = vec![];
    for bytes in raw.as_bytes().chunks(4093) {
        out.extend(again.lift(bytes));
    }
    require(
        out == b"\x1b]7373;bt;image;1;1;1;auto;auto;1;0\x07after"
            && again.get(1).is_some_and(|v| *v.bytes == png),
        "image replay mismatch",
    )?;
    Ok(again)
}
