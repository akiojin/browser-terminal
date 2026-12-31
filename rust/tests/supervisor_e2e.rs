//! BT-001 FR-16/17: the first version that knows about PTY holders
//! cannot attach to one. It must still protect the work of a later version.

use browser_terminal::update::local;
use bt_install::layout;
use bt_install::selection::{self, Selection, Slot};
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

const PRODUCT: &str = env!("CARGO_BIN_EXE_browser-terminal");
const TOKEN: &str = "test-token-12345678901234567890";

struct Area(PathBuf);

impl Area {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("bt data {}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn install(&self, name: &str) -> PathBuf {
        let install = self.0.join(name);
        let product = layout::product_path(&install, Slot::A);
        fs::create_dir_all(product.parent().unwrap()).unwrap();
        fs::copy(PRODUCT, &product).unwrap();
        selection::write(&install, &Selection::new(Slot::A, None).unwrap()).unwrap();
        product
    }

    fn config(&self, name: &str, persist: bool) -> (PathBuf, u16) {
        let path = self.0.join(name);
        let port = free_port();
        fs::write(&path, format!(
            "port = {port}\nbind = '127.0.0.1'\ntoken = '{TOKEN}'\ntray_enabled = false\napi_enabled = true\npersist_sessions = {persist}\n"
        )).unwrap();
        (path, port)
    }
}

impl Drop for Area {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Not one the system hands out by itself: between this and the product's
/// bind, a connection of a test beside this one could be given it.
fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let first = 20_000 + (std::process::id() % 1_000) as u16 * 10;
    loop {
        let port = first + NEXT.fetch_add(1, Ordering::Relaxed);
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

struct Product(Child);

impl Drop for Product {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(config: &Path) -> Product {
    start_from(Path::new(PRODUCT), config)
}

fn start_from(product: &Path, config: &Path) -> Product {
    Product(
        Command::new(product)
            .arg("--config")
            .arg(config)
            .env("BT_NO_TRAY", "1")
            .env_remove("BT_PERF_STAGES")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

impl Product {
    fn wait(&mut self, port: u16, should_serve: bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                let text = std::io::read_to_string(self.0.stderr.take().unwrap()).unwrap();
                assert!(
                    !should_serve && !status.success(),
                    "unexpected exit {status}: {text}"
                );
                return text;
            }
            // A bound listener alone does not mean the restore ran.
            if local::request(
                &format!("127.0.0.1:{port}"),
                "GET",
                "/sessions",
                TOKEN,
                None,
                Duration::from_millis(400),
            )
            .is_ok_and(|reply| reply.status == 200)
            {
                assert!(
                    should_serve,
                    "a second or unsafe restore was allowed to serve"
                );
                return String::new();
            }
            assert!(
                Instant::now() < deadline,
                "server neither started nor refused the restore"
            );
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

#[test]
fn one_writer_across_config_names_and_ports_until_the_owner_dies() {
    let dir = Area::new();
    let (first, port) = dir.config("one.toml", true);
    let installs = Area::new();
    let a = installs.install("first");
    let b = installs.install("second");
    let mut owner = start_from(&a, &first);
    owner.wait(port, true);
    let (_, other) = dir.config("two.toml", false);
    #[cfg(unix)]
    let second = {
        let alias = installs.0.join("alias");
        std::os::unix::fs::symlink(&dir.0, &alias).unwrap();
        alias.join("two.toml")
    };
    #[cfg(windows)]
    let second = {
        fs::create_dir(dir.0.join("alias")).unwrap();
        dir.0.join("alias").join("..").join("two.toml")
    };
    let refused = start_from(&b, &second).wait(other, false);
    assert!(
        refused.contains("writer") && refused.contains(&owner.0.id().to_string()),
        "{refused}"
    );
    // A stale owner description must never keep the next writer out.
    drop(owner);
    start_from(&b, &second).wait(other, true);
}

#[test]
fn even_a_partial_holder_record_blocks_restore_without_touching_the_store() {
    let dir = Area::new();
    let state = dir.0.join("pty-supervisor");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("activation.json"), b"{").unwrap();
    let store = dir.0.join("sessions.json");
    fs::write(&store, b"would be quarantined").unwrap();
    for persist in [true, false] {
        let (config, port) = dir.config("config.toml", persist);
        let mut host = start(&config);
        host.wait(port, true);
        let ask = |method, path, token| {
            local::request(
                &format!("127.0.0.1:{port}"),
                method,
                path,
                token,
                None,
                Duration::from_secs(3),
            )
            .unwrap()
        };
        assert_eq!(ask("GET", "/sessions", "wrong").status, 401);
        assert_eq!(ask("GET", "/version", TOKEN).status, 200);
        let list = ask("GET", "/sessions", TOKEN);
        assert_eq!(list.json().unwrap(), serde_json::json!([]));
        for (method, path) in [
            ("POST", "/api/sessions"),
            ("POST", "/api/exec"),
            ("POST", "/profiles/start"),
            ("POST", "/update/apply"),
            ("POST", "/perf"),
            ("DELETE", "/sessions/abcd1234"),
        ] {
            assert_eq!(ask(method, path, TOKEN).status, 503, "{method} {path}");
        }
        // Even with an unreadable store, the held instance owns the area.
        let (second, other) = dir.config("two.toml", false);
        assert!(start(&second).wait(other, false).contains("writer"));
        drop(host);
        assert_eq!(fs::read(&store).unwrap(), b"would be quarantined");
        assert_eq!(fs::read(state.join("activation.json")).unwrap(), b"{");
        assert!(!dir.0.join("sessions.index.json").exists());
    }
}

#[test]
fn failure_to_open_the_writer_lock_is_not_permission_to_restore() {
    let dir = Area::new();
    fs::create_dir(dir.0.join("bt-writer.lock")).unwrap();
    let (config, port) = dir.config("config.toml", true);
    let refused = start(&config).wait(port, false);
    assert!(refused.contains("writer"), "{refused}");
}

#[test]
fn an_existing_file_is_never_replaced_by_writer_diagnostics() {
    let dir = Area::new();
    let (config, port) = dir.config("bt-writer.json", true);
    let before = fs::read(&config).unwrap();
    start(&config).wait(port, true);
    assert_eq!(
        fs::read(&config).unwrap(),
        before,
        "a custom --config was overwritten"
    );
}

#[cfg(unix)]
#[test]
fn a_dangling_link_is_not_proof_that_holder_state_is_absent() {
    let dir = Area::new();
    let (config, port) = dir.config("config.toml", true);
    std::os::unix::fs::symlink("missing", dir.0.join("pty-supervisor")).unwrap();
    let mut host = start(&config);
    host.wait(port, true);
    let answer = local::request(
        &format!("127.0.0.1:{port}"),
        "POST",
        "/api/sessions",
        TOKEN,
        None,
        Duration::from_secs(3),
    )
    .unwrap();
    assert_eq!(answer.status, 503);
}

/// X06: the audit trail must use the config directory as supplied, even
/// when resolving it for the lock expands an alias or a Windows short name.
#[test]
fn the_restore_audit_keeps_the_callers_spelling_of_the_data_directory() {
    let dir = Area::new();
    let (_, port) = dir.config("config.toml", true);
    fs::create_dir(dir.0.join("alias")).unwrap();
    let given = dir.0.join("alias").join("..");
    let store = given.join("sessions.json");
    fs::write(&store, br#"{"version":1,"sessions":[{"id":"abcd1234","name":"shell-1","alive":false,"scrollback":""}],"past_sessions":[]}"#).unwrap();
    let mut product = start(&given.join("config.toml"));
    product.wait(port, true);
    let audit = dir.0.join("audit.log");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let lines = fs::read_to_string(&audit).unwrap_or_default();
        if lines.contains("session persistence: restored") {
            let expected = format!(
                "session persistence: restored 1 session(s) from {}",
                store.display()
            );
            assert!(
                lines.lines().any(|line| line.ends_with(&expected)),
                "{lines}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "missing restore audit: {lines}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(not(all(feature = "supervisor-lab", debug_assertions)))]
#[test]
fn ordinary_build_does_not_offer_the_holder_driver_or_create_a_reservation() {
    let area = Area::new();
    let product = area.install("install");
    fs::write(area.0.join("holder-test"), []).unwrap();
    let result = Command::new(&product)
        .current_dir(&area.0)
        .args(["--fixture-seat", "start", "a1000001"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(!area.0.join("pty-supervisor").exists());
    assert!(!area.0.join("install/holders").exists());
    let (config, port) = area.config("config.toml", false);
    let mut ordinary = start_from(&product, &config);
    ordinary.wait(port, true);
    assert!(!area.0.join("pty-supervisor").exists());
    assert!(!area.0.join("install/holders").exists());
}

/// BT-006 FR-30: where the programs would end with the server, it is not
/// restarted; and none of these commands starts a server.
#[cfg(not(all(feature = "supervisor-lab", debug_assertions)))]
#[test]
fn an_ordinary_server_is_not_restarted_and_ends_its_own_sessions() {
    let area = Area::new();
    let product = area.install("install");
    let (config, port) = area.config("config.toml", false);
    let run = |args: &[&str]| {
        let out = Command::new(&product).args(args).arg("--config").arg(&config).stdin(Stdio::null()).output().unwrap();
        let text = [out.stdout, out.stderr].map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).concat();
        (text, out.status.code())
    };
    let (said, code) = run(&["restart"]);
    assert!(code == Some(1) && said.contains("no server answers"), "{said}");
    assert!(TcpListener::bind(("127.0.0.1", port)).is_ok());

    let mut server = start_from(&product, &config);
    server.wait(port, true);
    let ask = |method: &str, path: &str, token: &str| {
        local::request(&format!("127.0.0.1:{port}"), method, path, token, (method == "POST").then_some(b"{}"), Duration::from_secs(5)).unwrap()
    };
    assert_eq!(ask("POST", "/api/sessions", TOKEN).status, 200);
    let (said, code) = run(&["restart"]);
    // (An installed copy could keep them, and has these as its own: it was not
    // started by its entry.)
    let ends = if cfg!(any(windows, target_os = "macos")) { "would end with it" } else { "would end the programs in them" };
    assert!(code == Some(1) && said.contains(ends), "{said}");
    // Elsewhere there is nothing yet that they could speak of.
    #[cfg(any(windows, target_os = "macos"))]
    {
        let (said, code) = run(&["supervisor", "list"]);
        assert!(code == Some(0) && said.contains("no session is kept"), "{said}");
        let (said, code) = run(&["supervisor", "quit"]);
        assert!(code == Some(1) && said.contains("the server runs") && said.contains("Nothing was ended"), "{said}");
    }
    for method in ["GET", "POST"] {
        assert_eq!(ask(method, "/restart", "wrong").status, 401);
        // The token ends no locked session: there is no such request.
        for path in ["/supervisor", "/supervisor/quit", "/quit"] {
            assert_eq!(ask(method, path, TOKEN).status, 404, "{method} {path}");
        }
    }
    let sessions = ask("GET", "/sessions", TOKEN).json().unwrap();
    assert!(sessions.to_string().contains(r#""alive":true"#), "{sessions}");
    assert!(server.0.try_wait().unwrap().is_none() && !area.0.join("pty-supervisor").exists());
}
