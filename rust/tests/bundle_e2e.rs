//! "Export diagnostics" in the tray's submenu for developers (BT-005
//! FR-26, BT-006 FR-34; Issue #224), with the built product: a config, a
//! managed profile and a log that hold secrets, a real session, and the
//! file that comes of a pick — while the server serves, while it is
//! stopped, and none while Developer mode is off.
//!
//! A menu cannot be clicked from a test: items are picked through
//! `BT_DEBUG_TRAY_PICKS`, and `BT_DEBUG_TRAY_OPENED` takes the folder that
//! would be opened (debug builds).

use browser_terminal::update::local;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "bundle/e2e+0123456789abcdef";
/// In every value that must not be in the file, but for the token.
const SECRET: &str = "must-not-be-there";

struct Product {
    child: Child,
    dir: PathBuf,
}

impl Drop for Product {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Product {
    fn output(&self) -> String {
        fs::read_to_string(self.dir.join("output.txt")).unwrap_or_default()
    }

    fn pick(&self, item: &str) {
        let mut picks = fs::OpenOptions::new().append(true).open(self.dir.join("picks")).unwrap();
        writeln!(picks, "{item}").unwrap();
    }

    fn wait_for(&self, what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}; the product's output:\n{}", self.output());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The names in the diagnostics directory.
    fn files(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.dir.join("diagnostics")) else { return Vec::new() };
        let mut names: Vec<String> = entries.map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// The folders that would have been opened.
    fn opened(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("opened")).unwrap_or_default().lines().map(str::to_string).collect()
    }

    /// Pick the export and read the file that comes of it.
    fn export(&self) -> (String, Value) {
        let (before, opened) = (self.files(), self.opened().len());
        self.pick("export-diagnostics");
        // (The folder is opened after the file is there.)
        self.wait_for("the folder to be opened", || self.opened().len() > opened);
        let new: Vec<String> = self.files().into_iter().filter(|name| !before.contains(name)).collect();
        assert_eq!(new.len(), 1, "{new:?}");
        assert!(new[0].starts_with("bt-diagnostics-") && new[0].ends_with(".json"), "{new:?}");
        let text = fs::read_to_string(self.dir.join("diagnostics").join(&new[0])).unwrap();
        for secret in [TOKEN, "bundle%2F", SECRET] {
            assert!(!text.contains(secret), "{secret} is in the file:\n{text}");
        }
        let file = serde_json::from_str(&text).unwrap();
        (text, file)
    }
}

fn started() -> (Product, String) {
    // Spaces and Japanese, as a user's paths may have.
    let dir = std::env::temp_dir().join(format!("bt 診断 e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("logs")).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    fs::write(
        dir.join("config.toml"),
        format!(
            "port = {port}\ntoken = \"{TOKEN}\"\nbind = \"127.0.0.1\"\napi_enabled = true\nupdate_channel = \"rc\"\n\
             some_api_key = \"{SECRET}\"\n[[profiles]]\nname = \"遠隔\"\nprogram = \"ssh\"\nargs = [\"-o\", \"pass={SECRET}\"]\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("profiles.json"),
        json!({ "version": 1, "revision": 1, "profiles": [{ "id": "p1", "name": "管理", "launch_revision": "r", "program": null, "args": null, "cwd": null,
            "env": [{ "name": "API_KEY", "value": SECRET, "mode": "private" }], "unset": [] }] })
        .to_string(),
    )
    .unwrap();
    fs::write(dir.join("logs").join("bt.log"), format!("T\tINFO\tGET /?token={TOKEN}\nT\tINFO\tkey {SECRET}\nT\tWARN\t最後の行\n")).unwrap();
    fs::write(dir.join("picks"), "").unwrap();
    let output = fs::File::create(dir.join("output.txt")).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_browser-terminal"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .current_dir(&dir)
        .env("HOME", &dir)
        .env("USERPROFILE", &dir)
        .env("BT_NO_TRAY", "1")
        .env("BT_DEBUG_TRAY_PICKS", dir.join("picks"))
        .env("BT_DEBUG_TRAY_OPENED", dir.join("opened"))
        .stdin(Stdio::null())
        .stdout(output.try_clone().unwrap())
        .stderr(output)
        .spawn()
        .expect("start the product");
    (Product { child, dir }, format!("127.0.0.1:{port}"))
}

fn request(address: &str, method: &str, path: &str, body: Option<&Value>) -> Option<(u16, Value)> {
    let body = body.map(|body| body.to_string().into_bytes());
    let reply = local::request(address, method, path, TOKEN, body.as_deref(), Duration::from_secs(20)).ok()?;
    Some((reply.status, reply.json().unwrap_or_default()))
}

#[test]
fn a_developer_exports_the_diagnostics_from_the_tray_and_no_secret_is_in_them() {
    let (product, address) = started();
    product.wait_for("the product to serve", || matches!(request(&address, "GET", "/sessions", None), Some((200, _))));
    let (status, made) = request(&address, "POST", "/api/sessions", Some(&json!({ "name": "作業 1" }))).unwrap();
    assert!((200..300).contains(&status), "{status} {made}");

    let (text, file) = product.export();
    assert_eq!((&file["server"]["state"], &file["product"]["channel"]), (&json!("serving"), &json!("rc")));
    assert_eq!(file["product"]["target"], browser_terminal::update::build::TARGET);
    let sessions = file["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{text}");
    assert_eq!((&sessions[0]["name"], &sessions[0]["state"], &sessions[0]["locked"]), (&json!("作業 1"), &json!("alive"), &json!(false)));
    assert!(sessions[0]["cwd"].as_str().is_some_and(|cwd| !cwd.is_empty()));
    assert_eq!(file["config"]["settings"]["profiles"], json!([{ "name": "遠隔", "program": "ssh", "args": 2 }]));
    assert_eq!((&file["config"]["unknown_keys"], &file["config"]["in_effect_after_a_restart"]), (&json!(1), &json!([])));
    assert!(file["system"]["version"].as_str().is_some_and(|version| version.chars().any(|c| c.is_ascii_digit())), "{}", file["system"]);
    assert_eq!(file["install"], Value::Null, "the test's product is not an installed copy");
    // (The log may go on from here: the product adds its own lines.)
    let log = file["log"].as_array().unwrap();
    assert_eq!(log[..3], [json!("T\tINFO\tGET /?token=<redacted>"), json!("T\tINFO\tkey <redacted>"), json!("T\tWARN\t最後の行")]);
    assert!(Path::new(&product.opened()[0]).ends_with("diagnostics"), "{:?}", product.opened());
    let written = format!("diagnostics: written to {}", product.dir.join("diagnostics").join(&product.files()[0]).display());
    assert!(product.output().contains(&written), "where the file is is said: {}", product.output());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let diagnostics = product.dir.join("diagnostics");
        assert_eq!((mode(diagnostics.clone()), mode(diagnostics.join(&product.files()[0]))), (0o700, 0o600));
    }

    // The server is stopped, the tray stays: another file, the first one
    // as it was.
    product.pick("stop");
    product.wait_for("the server to stop", || product.output().contains("stopped; the tray stays"));
    let (_, file) = product.export();
    assert_eq!((&file["server"]["state"], &file["sessions"]), (&json!("stopped"), &json!("server stopped")));
    assert_eq!(product.files().len(), 2);
    assert!(product.files().iter().any(|name| fs::read_to_string(product.dir.join("diagnostics").join(name)).unwrap() == text));

    // Developer mode off: the pick does not count.
    product.pick("channel");
    product.pick("export-diagnostics");
    product.wait_for("the pick to be refused", || product.output().contains("export-diagnostics needs Developer mode"));
    assert_eq!((product.files().len(), product.opened().len()), (2, 2));
    product.pick("quit");
}
