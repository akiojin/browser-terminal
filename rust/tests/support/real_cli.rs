//! A real Codex or Claude Code in a tab that is kept, whose host is replaced or
//! lost and is away for 30 seconds (BT-008 FR-20, AC-9). By hand, on the real
//! machines: it uses the CLI that is installed there, as whoever runs it.
//!
//! `BT_ACCEPT_CLI`: `claude`, `codex`, or `stand-in` (`stand-in-full`) to try the test itself,
//! which counts for nothing. `BT_ACCEPT_MODEL`: the model, which settles what a
//! run costs. `BT_ACCEPT_DIR`: the folder the CLI works in, for this test only,
//! which the CLI trusts already (how: `spikes/291/ACCEPTANCE.md`, and not by
//! opening it plainly).
//! `BT_ACCEPT_OUT`: where the results and pictures go. `BT_ACCEPT_RUNS`: of each
//! kind (3). `BT_ACCEPT_WAY`: only `handover` or only `lost`. `BT_ACCEPT_THESE`:
//! these and no others, as in `handover 2,lost 1`. `BT_ACCEPT_ABOUT`: a file
//! with what the check has said, which has to be so still. A file `halt` in
//! `BT_ACCEPT_OUT`: no further run begins.
//! For Codex `CODEX_HOME` has to be a folder for this test only, too.
//! `BT_ACCEPT_PAGE=0`: without a browser, and `BT_ACCEPT_COMMAND`: something
//! else in place of the CLI. Neither counts.
//!
//! [`what_a_real_cli_is_started_with`] shows that, looks whether a tab has the
//! same settings as this test, and asks no model.
use super::*;

const KEEP: (&str, &str) = ("BT_DEBUG_KEEP_TERMINALS", "1");
const AWAY: Duration = Duration::from_secs(30);
const GONE: Duration = Duration::from_secs(10);
/// How [`World`] calls its folder and the one of its config.
const ROOT: &str = "bt 更新 e2e-";
const CONFIG_DIR: &str = "config dir";

fn setting(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// What `line` prints, in the kind of shell that a tab has.
fn ask_cli(line: &str) -> Option<String> {
    let mut ask = if cfg!(windows) {
        // It prints in the code page of its console (932 on a Japanese PC),
        // which has not every letter of a user's folder and is not UTF-8.
        let mut ask = Command::new("powershell");
        ask.args(["-NoProfile", "-Command"]).arg(format!("[Console]::OutputEncoding = New-Object Text.UTF8Encoding $false; {line}"));
        // (A console of its own: this one's code page stays.)
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut ask, 0x0800_0000);
        ask
    } else {
        let mut ask = Command::new("sh");
        ask.args(["-c", line]);
        ask
    };
    let done = ask.stdin(Stdio::null()).output().ok().filter(|done| done.status.success())?;
    // (Never a name with other letters in it than those that were said.)
    let said = String::from_utf8(done.stdout).unwrap_or_else(|e| panic!("not UTF-8: {:?}", String::from_utf8_lossy(e.as_bytes())));
    Some(said.trim().to_owned())
}

/// What the program itself (as [`program`] says it) calls its version.
/// Nothing else shows before a run that it starts at all.
fn version_of(program: &str) -> String {
    let said = ask_cli(&format!("{program} --version")).unwrap_or_else(|| panic!("{program} does not say its version"));
    assert!(said.contains(|c: char| c.is_ascii_digit()), "{program} --version says {said:?}");
    said
}

#[test]
fn a_program_in_a_folder_with_other_letters_is_asked() {
    // (What code page 932, 437 or 1252 does not have, each.)
    let dir = std::env::temp_dir().join(format!("bt 山田 é 한 😀-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let name = format!("bt291cli{}", std::process::id());
    let there = dir.join(if cfg!(windows) { format!("{name}.cmd") } else { name.clone() });
    fs::write(&there, if cfg!(windows) { "@echo 1.2.3\r\n" } else { "#!/bin/sh\necho 1.2.3\n" }).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&there, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // Found on the path as a CLI is, and whole.
    let look = if cfg!(windows) { format!("$env:PATH = '{};' + $env:PATH; (Get-Command {name})[0].Source", dir.display()) } else { format!("PATH='{}':$PATH; command -v {name}", dir.display()) };
    assert_eq!(ask_cli(&look).as_deref(), there.to_str());
    let called = |path: &Path| if cfg!(windows) { format!("& '{}'", path.display()) } else { format!("'{}'", path.display()) };
    assert_eq!(version_of(&called(&there)), "1.2.3");
    // One that is not there, or says nothing, is no version.
    for (at, text) in [(dir.join("not-there"), None), (there.clone(), Some(if cfg!(windows) { "@exit /b 0\r\n" } else { "#!/bin/sh\n" }))] {
        if let Some(text) = text {
            fs::write(&at, text).unwrap();
        }
        let asked = called(&at);
        assert!(std::panic::catch_unwind(|| version_of(&asked)).is_err(), "{asked}");
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// The program itself: an alias or a function of that name, from the startup
/// files that a tab's shell reads, is not asked.
fn program(cli: &str) -> String {
    let line = if cfg!(windows) { format!("(Get-Command {cli} -CommandType ExternalScript,Application -ErrorAction Stop)[0].Source") } else { format!("command -v {cli}") };
    let path = ask_cli(&line).unwrap_or_else(|| panic!("{cli} is not there"));
    assert!(Path::new(&path).is_absolute() && !path.contains(['\'', '\n']), "{cli} is {path:?}: start this from where it is a program");
    assert!(Path::new(&path).is_file(), "{cli} is {path:?}, which is not there");
    if cfg!(windows) { format!("& '{path}'") } else { format!("'{path}'") }
}

/// How the CLI is started: signed in as its user is, and without what that
/// user has it do besides (hooks, notifications, servers of tools, standing
/// instructions), which could write somewhere else.
fn command(cli: &str) -> String {
    if let Some(other) = setting("BT_ACCEPT_COMMAND") {
        return other;
    }
    let model = || {
        let model = setting("BT_ACCEPT_MODEL").expect("BT_ACCEPT_MODEL: which model? It settles what a run costs");
        assert!(model.chars().all(|c| c.is_ascii_alphanumeric() || "-._[]".contains(c)), "BT_ACCEPT_MODEL: {model}?");
        model
    };
    match cli {
        // The one command it is asked to run goes without a question. Of the
        // user's own settings, permissions included, none is read.
        "claude" => format!(
            r#"{} --safe-mode --setting-sources= --strict-mcp-config --permission-mode manual --tools Bash --allowedTools "Bash(node step.cjs:*)" --model '{}'"#,
            program(cli),
            model()
        ),
        // Any command goes without a question, but writes only in the folder,
        // and has no network.
        "codex" => {
            let mut all = format!("{} --ask-for-approval never --sandbox workspace-write --model '{}'", program(cli), model());
            // Without `plugins=false`, one that is signed in with ChatGPT gets the
            // plugins of that account into its folder, also with `remote_plugin`
            // off: seen with 0.180.0 on a Mac, 2026-12-31.
            let off = [
                "notify=[]", "features.hooks=false", "features.apps=false", "features.plugins=false", "features.remote_plugin=false",
                "features.memories=false", "features.external_agent_memory_import=false", "features.multi_agent=false", "web_search=disabled",
                "sandbox_workspace_write.network_access=false", "project_doc_max_bytes=0", "check_for_update_on_startup=false",
            ];
            let servers = servers("").into_iter().map(|name| format!("mcp_servers.{name}.enabled=false"));
            // (Those that are no feature also keep it from the server in the background that
            // all the Codex of a user share: what it runs is below itself.)
            // Windows has no sandbox until one is chosen. The other kind asks for
            // an administrator, and the answer would stay in its settings.
            let sandbox = cfg!(windows).then(|| "windows.sandbox=unelevated".to_owned());
            for set in off.into_iter().map(String::from).chain(sandbox).chain(servers) {
                all.push_str(&format!(" -c '{set}'"));
            }
            all
        }
        "stand-in" => "node stand-in.cjs".into(),
        "stand-in-full" => "node stand-in.cjs full".into(),
        other => panic!("BT_ACCEPT_CLI: {other}?"),
    }
}

/// The servers of tools that Codex would start with `set`.
fn servers(set: &str) -> Vec<String> {
    let listed = ask_cli(&format!("{} {set} mcp list --json", program("codex"))).expect("codex mcp list --json does not work here");
    let listed: Value = serde_json::from_str(&listed).expect("codex mcp list --json says something else than expected");
    let on = listed.as_array().expect("a list").iter().filter(|one| one["enabled"] != false);
    let names: Vec<String> = on.map(|one| one["name"].as_str().expect("a name").to_owned()).collect();
    let plain = |name: &String| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    assert!(names.iter().all(plain), "switch these off by hand first: {names:?}");
    names
}

/// What has to be so before a real CLI is asked anything.
fn ready_for(cli: &str) {
    if cli.starts_with("stand-in") {
        return;
    }
    let work = setting("BT_ACCEPT_DIR").expect("BT_ACCEPT_DIR: a folder that the CLI trusts already");
    assert_eq!(repository_of(Path::new(&work)), None, "BT_ACCEPT_DIR is in a repository, whose own settings a CLI reads too");
    if cli == "codex" {
        let home = setting("CODEX_HOME").expect("CODEX_HOME: a folder for this test only, so that nothing of your own Codex runs");
        assert_eq!(not_for_a_test(Path::new(&home)), Vec::<String>::new(), "CODEX_HOME is not for this test only");
    }
    let said = Command::new("node").arg(spike("tab.cjs")).output().expect("node");
    let here: Value = serde_json::from_slice(&said.stdout).expect("what tab.cjs says");
    let none: [&str; 0] = [];
    assert_eq!(strange(cli, &here), none, "set where this test runs: take it away, or start from a terminal window of its own");
}

fn repository_of(work: &Path) -> Option<PathBuf> {
    let work = std::path::absolute(work).unwrap();
    // (Also the one that a link leads to.)
    let real = fs::canonicalize(&work).unwrap_or(work.clone());
    let all = work.ancestors().chain(real.ancestors());
    all.map(Path::to_owned).find(|dir| dir.join(".git").exists())
}

fn spike(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("spikes/291").join(name)
}

/// What would lead `cli` elsewhere, of what `tab.cjs` says: a key that is
/// charged, another service, another folder with settings. None may be set.
fn strange(cli: &str, said: &Value) -> Vec<String> {
    let names = said["names"].as_array().expect("names").iter();
    let mut found: Vec<String> = names.map(|name| name.as_str().expect("a name").to_owned()).collect();
    if cli == "codex" && said["codex_home"].as_str() != setting("CODEX_HOME").as_deref() {
        found.push("CODEX_HOME, which is another".into());
    }
    found
}

/// A tab has what this test has: its shell has read the startup files of its
/// user, and what they set wins. Asked in the tab itself, before a CLI starts.
fn same_in_the_tab(cli: &str, work: &Path, enter: impl FnOnce(&str)) {
    enter("node tab.cjs tab");
    let read = || serde_json::from_slice::<Value>(&fs::read(work.join("tab")).ok()?).ok();
    wait_for("what is set in the tab", Duration::from_secs(60), || read().is_some());
    if !cli.starts_with("stand-in") {
        let none: [&str; 0] = [];
        assert_eq!(strange(cli, &read().unwrap()), none, "set in the tab, by the startup files of its shell: nothing was started");
    }
}

#[test]
fn a_folder_in_a_repository_is_told() {
    let made = std::env::temp_dir().join(format!("bt-repository-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(made.join("a/b")).unwrap();
    assert_eq!(repository_of(&made.join("a/b/not-there")), repository_of(&std::env::temp_dir()));
    fs::create_dir(made.join(".git")).unwrap();
    assert_eq!(repository_of(&made.join("a/b/not-there")), Some(made.clone()));
    fs::remove_dir_all(&made).unwrap();
}

#[test]
fn a_tab_with_other_settings_is_refused() {
    let home = setting("CODEX_HOME");
    let none: [&str; 0] = [];
    assert_eq!(strange("codex", &json!({"names": [], "codex_home": home})), none);
    let other = json!({"names": ["OPENAI_API_KEY"], "codex_home": "/somewhere/else"});
    assert_eq!(strange("codex", &other), ["OPENAI_API_KEY", "CODEX_HOME, which is another"]);
    assert_eq!(strange("claude", &other), ["OPENAI_API_KEY"]);
    // What is said of a key is its name.
    let asked = |set: &[(&str, &str)]| {
        let mut ask = Command::new("node");
        ask.arg(spike("tab.cjs")).env_clear().envs(std::env::vars().filter(|(name, _)| {
            let name = name.to_uppercase();
            !["ANTHROPIC", "CLAUDE", "OPENAI", "CODEX"].iter().any(|of| name.starts_with(of))
        }));
        String::from_utf8(ask.envs(set.iter().copied()).output().unwrap().stdout).unwrap()
    };
    assert_eq!(asked(&[]).trim(), r#"{"names":[],"codex_home":null}"#);
    let said = asked(&[("OPENAI_API_KEY", "a-secret"), ("ANTHROPIC_BASE_URL", "http://x"), ("CODEX_HOME", "/h")]);
    assert_eq!(said.trim(), r#"{"names":["ANTHROPIC_BASE_URL","OPENAI_API_KEY"],"codex_home":"/h"}"#);
}

/// What makes `home` more than a place to be signed in and to trust a folder:
/// a Codex that starts there would do or read something else besides.
fn not_for_a_test(home: &Path) -> Vec<String> {
    let mut found = vec![];
    let own = std::env::home_dir().map(|own| own.join(".codex"));
    let real = |path: &Path| fs::canonicalize(path).unwrap_or(path.to_owned());
    if own.is_some_and(|own| real(&own) == real(home)) {
        found.push("your own".into());
    }
    for name in ["hooks.json", "AGENTS.md", "AGENTS.override.md", "plugins", "prompts", "rules"] {
        let path = home.join(name);
        let empty = fs::read_dir(&path).is_ok_and(|mut dir| dir.next().is_none());
        if path.exists() && !empty {
            found.push(name.into());
        }
    }
    // (Codex writes there itself which folder is trusted, and what it has
    // shown already.)
    let config = fs::read_to_string(home.join("config.toml")).unwrap_or_default();
    match config.parse::<toml::Table>() {
        Ok(config) => found.extend(config.keys().filter(|key| !["projects", "notice", "tui"].contains(&key.as_str())).map(|key| format!("config.toml: {key}"))),
        Err(_) => found.push("config.toml, which cannot be read".into()),
    }
    found
}

#[test]
fn a_codex_home_with_anything_else_in_it_is_refused() {
    let home = std::env::temp_dir().join(format!("bt-codex-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&home).unwrap();
    let none: [&str; 0] = [];
    assert_eq!(not_for_a_test(&home), none);
    fs::write(home.join("auth.json"), "{}").unwrap();
    fs::write(home.join("config.toml"), "[projects.\"/x\"]\ntrust_level = \"trusted\"\n").unwrap();
    assert_eq!(not_for_a_test(&home), none);
    fs::write(home.join("config.toml"), "notify = [\"x\"]\n[mcp_servers.a]\ncommand = \"x\"\n").unwrap();
    fs::write(home.join("hooks.json"), "{}").unwrap();
    assert_eq!(not_for_a_test(&home), ["hooks.json", "config.toml: mcp_servers", "config.toml: notify"]);
    fs::write(home.join("config.toml"), "[").unwrap();
    assert_eq!(not_for_a_test(&home), ["hooks.json", "config.toml, which cannot be read"]);
    fs::remove_dir_all(&home).unwrap();
    let own = std::env::home_dir().unwrap().join(".codex");
    assert!(not_for_a_test(&own).contains(&"your own".to_string()));
}

/// For the record beside the results (BT-008 AC-9).
fn about(cli: &str) -> Value {
    let here = env!("CARGO_MANIFEST_DIR");
    let git = |what: &str| ask_cli(&format!("git -C '{here}' {what}"));
    let system = if cfg!(windows) { "[Environment]::OSVersion.Version.ToString()" } else if cfg!(target_os = "macos") { "sw_vers -buildVersion" } else { "uname -r" };
    json!({
        "commit": git("rev-parse HEAD"), "changed": git("status --porcelain").is_none_or(|said| !said.is_empty()),
        "bt": env!("CARGO_PKG_VERSION"), "os": std::env::consts::OS, "os_build": ask_cli(system),
        "cli_version": (!cli.starts_with("stand-in")).then(|| version_of(&program(cli))),
        "started_from": "the console entry, by the test",
        "command": command(cli),
    })
}

const TASK: &str = "Please run this command: node step.cjs 0 . Its last line says next and a number. \
Then run node step.cjs with that number, and repeat that with the number of each new answer, until an answer says stop. \
Run every command by itself, as a new command, with no loop and no script, and do not explain anything.";

/// Every process and its parent.
fn table() -> Vec<(u32, u32)> {
    let listed = if cfg!(windows) {
        let list = "Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId) $($_.ParentProcessId)\" }";
        Command::new("powershell").args(["-NoProfile", "-Command", list]).output()
    } else {
        Command::new("ps").args(["-axo", "pid=,ppid="]).output()
    };
    let listed = String::from_utf8_lossy(&listed.unwrap().stdout).into_owned();
    let number = |n: Option<&str>| n?.parse::<u32>().ok();
    let row = |line: &str| {
        let mut numbers = line.split_whitespace();
        Some((number(numbers.next())?, number(numbers.next())?))
    };
    listed.lines().filter_map(row).collect()
}

fn known(pid: u32) -> Option<ProcessId> {
    let created = browser_terminal::update::process::created_at(pid)?;
    Some(ProcessId { pid, created })
}

/// Everything below `top`, each with the time it was made. (Windows keeps the
/// number of a parent that is gone: a child is younger than its parent.)
fn below(top: ProcessId) -> Vec<ProcessId> {
    let all = table();
    let mut found = vec![top];
    let mut at = 0;
    while at < found.len() {
        let parent = found[at];
        // (A number that went to another process says nothing.)
        let there = parent.is_running();
        let children = all.iter().filter(|(_, of)| there && *of == parent.pid);
        let children: Vec<_> = children.filter_map(|(pid, _)| known(*pid)).collect();
        for child in children {
            if child.created >= parent.created && !found.contains(&child) {
                found.push(child);
            }
        }
        at += 1;
    }
    found.remove(0);
    found
}

/// Every process from `step` up to one of `top`, without that one. `None`: it
/// does not hang below any.
fn up_to(top: &[ProcessId], step: u32) -> Option<Vec<ProcessId>> {
    let all = table();
    let mut found = vec![];
    let mut at = known(step)?;
    while !top.contains(&at) {
        found.push(at);
        let parent = all.iter().find(|(pid, _)| *pid == at.pid)?.1;
        let parent = known(parent).filter(|parent| parent.created <= at.created)?;
        if found.contains(&parent) {
            return None;
        }
        at = parent;
    }
    Some(found)
}

/// A process that is made now: whatever is older was there before.
fn now_as_process() -> ProcessId {
    let mut child = Command::new("node").args(["-e", "setTimeout(() => {}, 60000)"]).spawn().unwrap();
    let made = known(child.id()).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    made
}

/// The page of the whole run, in a real browser.
struct Browser {
    child: Child,
    said: BufReader<std::process::ChildStdout>,
}
impl Browser {
    fn open(world: &World, session: &str, pictures: &Path) -> Self {
        let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("conformance");
        let base = format!("http://{}", world.address());
        let mut child = Command::new("node")
            .current_dir(conformance)
            .args(["real-cli.js", &base, &world.token, session])
            .arg(pictures)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let said = BufReader::new(child.stdout.take().unwrap());
        let mut browser = Self { child, said };
        let opened = browser.hears();
        assert_eq!(opened["ok"], true, "{opened}");
        browser
    }
    fn hears(&mut self) -> Value {
        let mut line = String::new();
        self.said.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("the browser said: {line:?}"))
    }
    fn asked(&mut self, step: Value) -> Value {
        writeln!(self.child.stdin.as_mut().unwrap(), "{step}").unwrap();
        self.hears()
    }
}
impl Drop for Browser {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

struct Trial {
    world: World,
    session: String,
    work: PathBuf,
    page: Option<Browser>,
    note: PathBuf,
}
impl Trial {
    fn enter(&mut self, text: &str) {
        let Some(page) = &mut self.page else {
            assert_eq!(self.world.exec_line(&self.session, text).status, 200);
            return;
        };
        let typed = page.asked(json!({"do": "type", "text": text}));
        assert_eq!(typed["ok"], true, "{typed}");
    }
    /// What the CLI ran so far, in order.
    fn steps(&self) -> Vec<Value> {
        let log = fs::read_to_string(self.work.join("log")).unwrap_or_default();
        log.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }
    fn arg_starts(&self, with: &str) -> Vec<Value> {
        let mut steps = self.steps();
        steps.retain(|s| s["arg"].as_str().is_some_and(|a| a.starts_with(with)));
        steps
    }
    /// For whoever looks at a run that went wrong. (Here the terminal's own
    /// text is said, so that is for the machine it ran on.)
    fn tell(&mut self) {
        let last = |text: &str, n: usize| text.lines().rev().take(n).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        let steps: Vec<_> = self.steps().iter().map(|s| s["arg"].clone()).collect();
        eprintln!("the commands it ran: {steps:?}");
        let ask = |path: &str| self.world.request("GET", path, None).ok().map(|r| String::from_utf8_lossy(&r.body).into_owned());
        eprintln!("the tabs: {:?}", ask("/sessions"));
        let shown = ask(&format!("/api/transcript?session={}&since=0", self.session)).unwrap_or_default();
        let shown = serde_json::from_str::<Value>(&shown).map_or(shown, |v| v["text"].as_str().unwrap_or_default().to_owned());
        eprintln!("the terminal's last lines:\n{}", last(&shown, 30));
        let log = fs::read_to_string(self.world.config_dir.join("audit.log")).unwrap_or_default();
        eprintln!("the audit log:\n{}", last(&log, 30));
        if let Some(page) = &mut self.page {
            let asked = std::panic::AssertUnwindSafe(|| page.asked(json!({"do": "state"})));
            eprintln!("the page: {}", std::panic::catch_unwind(asked).unwrap_or_default());
        }
    }
    /// It has drawn what it had to, for now.
    fn wait_quiet(&self) {
        let (mut last, mut since) = (String::new(), Instant::now());
        wait_for("the CLI to be ready", Duration::from_secs(90), || {
            let now = self.world.transcript(&self.session);
            if now != last {
                (last, since) = (now, Instant::now());
            }
            since.elapsed() > Duration::from_secs(3)
        });
    }
    fn seat(&self) -> [ProcessId; 2] {
        let seat = self.world.config_dir.join("pty-supervisor").join(&self.session);
        let read = |name: &str| -> Value { serde_json::from_slice(&fs::read(seat.join(name)).unwrap()).unwrap() };
        let who = |v: &Value| ProcessId {
            pid: v["pid"].as_u64().unwrap() as u32,
            created: v["created"].as_u64().unwrap(),
        };
        [who(&read("result")["started"]), who(&read("shell"))]
    }
}

/// Ends the kept terminals in `area` and all that runs in them.
fn end_all_in(area: &Path) {
    for seat in fs::read_dir(area).into_iter().flatten().flatten() {
        let read = |name: &str| {
            let bytes = fs::read(seat.path().join(name)).ok()?;
            serde_json::from_slice::<Value>(&bytes).ok()
        };
        let who = |v: Value| {
            let pid = v["pid"].as_u64()? as u32;
            Some(ProcessId { pid, created: v["created"].as_u64()? })
        };
        let holder = read("result").and_then(|r| who(r["started"].clone()));
        let shell = read("shell").and_then(who);
        let programs = shell.map(below).unwrap_or_default();
        for process in programs.into_iter().chain(shell).chain(holder) {
            process.kill();
        }
    }
}

/// Where the test went wrong, nothing that it started may stay on the machine.
impl Drop for Trial {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.tell();
            end_all_in(&self.world.config_dir.join("pty-supervisor"));
        }
        note_the_test(&self.note);
    }
}

/// This test, with nothing started yet: from its first moment to its last there
/// is a note by which it can be ended.
fn note_the_test(note: &Path) {
    let me = ProcessId::current();
    write_note(note, &json!({"test": {"pid": me.pid, "created": me.created}, "root": null, "hosts": []}));
}
/// (Whole at any time: whoever ends the test may read it just now.)
fn write_note(note: &Path, said: &Value) {
    let new = note.with_extension("new");
    fs::write(&new, said.to_string()).unwrap();
    // (Somebody who reads it can keep Windows from it for a moment.)
    wait_for("the note", Duration::from_secs(5), || fs::rename(&new, note).is_ok());
}
struct Noted(PathBuf);
impl Drop for Noted {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// What a run that is under way has started: one that is broken off leaves
/// that, and the next start of this test ends it.
fn note_what_runs(note: &Path, world: &World, host: Option<ProcessId>) {
    let host = host.into_iter().chain(note_of(note).map(|(_, _, hosts)| hosts).unwrap_or_default());
    let hosts: Vec<_> = host.map(|p| json!({"pid": p.pid, "created": p.created})).collect();
    let me = ProcessId::current();
    let said = json!({"test": {"pid": me.pid, "created": me.created}, "root": world.root, "hosts": hosts});
    write_note(note, &said);
}
/// The test, its folder and its hosts.
fn note_of(note: &Path) -> Option<(ProcessId, Option<PathBuf>, Vec<ProcessId>)> {
    let said: Value = serde_json::from_slice(&fs::read(note).ok()?).ok()?;
    let who = |v: &Value| Some(ProcessId { pid: v["pid"].as_u64()? as u32, created: v["created"].as_u64()? });
    let hosts = said["hosts"].as_array()?.iter().filter_map(who).collect();
    Some((who(&said["test"])?, said["root"].as_str().map(PathBuf::from), hosts))
}
fn end_what_a_broken_run_left(note: &Path) {
    let Some((test, root, hosts)) = note_of(note) else { return };
    assert!(!test.is_running(), "another run of this test uses {}", note.parent().unwrap().display());
    let Some(root) = root else { return fs::remove_file(note).unwrap() };
    // (Also one that has taken over since, and is not noted yet.)
    let writer = fs::read(root.join(CONFIG_DIR).join("bt-writer.json")).ok();
    let writer = writer.and_then(|said| serde_json::from_slice::<Value>(&said).ok());
    let writer = writer.and_then(|said| Some(ProcessId { pid: said["pid"].as_u64()? as u32, created: said["created"].as_u64()? }));
    for host in hosts.into_iter().chain(writer) {
        host.kill();
    }
    end_all_in(&root.join(CONFIG_DIR).join("pty-supervisor"));
    // (Its token is in there. Only what this test makes is taken away.)
    let made = root.file_name().is_some_and(|name| name.to_string_lossy().starts_with(ROOT));
    if made && root.parent() == Some(std::env::temp_dir().as_path()) {
        let _ = fs::remove_dir_all(&root);
    }
    fs::remove_file(note).unwrap();
}

/// The folder is this test's own: whatever else is in it stays, and stops it.
fn take_folder(work: &Path) {
    const OWN: [&str; 12] = [".bt-acceptance", "step.cjs", "stand-in.cjs", "tab.cjs", "log", "nonce", "stop", "watch", "seen", "tab", "tab.new", "here"];
    fs::create_dir_all(work).unwrap();
    let names = fs::read_dir(work).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned());
    // (A CLI has a folder of its own there.)
    let other: Vec<_> = names.filter(|name| !name.starts_with('.') && !OWN.contains(&name.as_str())).collect();
    let taken = work.join(OWN[0]).exists();
    let strange = if taken { other } else { OWN[1..].iter().map(|n| n.to_string()).filter(|n| work.join(n).exists()).chain(other).collect() };
    assert!(strange.is_empty(), "{} is not this test's own: {strange:?}", work.display());
    fs::write(work.join(OWN[0]), "for rust/tests/support/real_cli.rs only\n").unwrap();
    for name in ["log", "nonce", "stop", "watch", "seen", "tab", "tab.new", "here"] {
        let _ = fs::remove_file(work.join(name));
    }
    for name in ["step.cjs", "stand-in.cjs", "tab.cjs"] {
        fs::copy(spike(name), work.join(name)).unwrap();
    }
}

fn now_ms() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.unwrap().as_millis() as u64
}
fn number() -> String {
    // (Letters, so that it is no part of anything else on the screen.)
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("n{}x", &random[..10])
}

fn run(cli: &str, way: &str, n: usize, out: &Path) -> Value {
    let world = World::with_shell(None);
    let work = setting("BT_ACCEPT_DIR").map_or(world.root.join("work"), PathBuf::from);
    take_folder(&work);
    let note = out.join("running");
    note_what_runs(&note, &world, None);
    fs::write(work.join("nonce"), number()).unwrap();
    let pictures = out.join(format!("{cli}-{way}-{n}"));
    fs::create_dir_all(&pictures).unwrap();

    // The next version is committed and lost before it takes up service: a real
    // handover, and then nobody.
    let dies = ("BT_DEBUG_UPDATE_DIE_AT", "candidate:before-restore");
    let extra: &[_] = if way == "handover" { &[KEEP, dies] } else { &[KEEP] };
    // (From here on, whatever goes wrong is cleared away.)
    let mut t = Trial { world, session: String::new(), work, page: None, note };
    let mut host = t.world.start_host(extra);
    let first = known(t.world.wait_serving(OLD)).unwrap();
    note_what_runs(&t.note, &t.world, Some(first));
    let other = t.world.create_session("another tab");
    t.session = t.world.create_session(cli);
    if with_page() {
        t.page = Some(Browser::open(&t.world, &t.session, &pictures));
    }
    t.wait_quiet();
    t.enter(&format!("cd '{}'", t.work.display()));
    let work = t.work.clone();
    same_in_the_tab(cli, &work, |line| t.enter(line));
    t.wait_quiet();
    t.enter(&command(cli));
    t.wait_quiet();
    // What is there before it is asked anything is the CLI; what comes after
    // that is a tool call of its own.
    let itself = below(t.seat()[1]);
    assert!(!itself.is_empty(), "the CLI is not below the shell");
    t.enter(TASK);
    wait_for("three commands", Duration::from_secs(180), || t.steps().len() >= 3);
    let [holder, shell] = t.seat();
    // (What a command runs for a moment is not the CLI.)
    std::thread::sleep(Duration::from_millis(500));
    let commands = |t: &Trial| -> Vec<u32> { t.steps().iter().filter_map(|s| Some(s["pid"].as_u64()? as u32)).collect() };
    let passing = commands(&t);
    let mut stays = below(shell);
    stays.retain(|p| !passing.contains(&p.pid));
    std::thread::sleep(Duration::from_secs(5));
    stays.retain(ProcessId::is_running);
    assert!(!stays.is_empty(), "the CLI is not below the shell");

    // Away.
    let to = match way {
        "handover" => {
            t.world.releases.publish("0.5.1", Wrong::Nothing);
            let (code, answer) = t.world.apply();
            assert_eq!(code, 202, "{answer}");
            assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
            "0.5.1"
        }
        _ => {
            kill_product(first.pid);
            let _ = host.exit_code(Duration::from_secs(10));
            OLD
        }
    };
    t.world.wait_nobody_answers();
    wait_for("the host to be gone", Duration::from_secs(20), || !first.is_running());
    let gone = now_ms();
    let after = number();
    fs::write(t.work.join("watch"), &after).unwrap();
    fs::write(t.work.join("nonce"), &after).unwrap();
    let asked = now_ms();
    let made_now = now_as_process();
    let from = Instant::now();
    // Those that the CLI started itself, for which it had to think. A loop in a
    // tool call that was under way is not that (BT-008 FR-20, item 1).
    let (mut looked, mut own) = (0, vec![]);
    while from.elapsed() < AWAY {
        assert!(t.world.who().is_none(), "somebody serves");
        std::thread::sleep(Duration::from_millis(200));
        let all = t.arg_starts(&after);
        for step in &all[looked..] {
            let pid = step["pid"].as_u64().unwrap() as u32;
            let way = up_to(&itself, pid);
            // (It waits for this.)
            let mut seen = fs::OpenOptions::new().create(true).append(true).open(t.work.join("seen")).unwrap();
            writeln!(seen, "{pid}").unwrap();
            if way.is_some_and(|way| way.iter().all(|p| p.created >= made_now.created)) {
                own.push(step.clone());
            }
        }
        looked = all.len();
    }
    let alone = t.arg_starts(&after);
    fs::remove_file(t.work.join("watch")).unwrap();
    let starts = now_ms();

    // Back.
    let _next = t.world.start_host(&[KEEP]);
    let second = known(t.world.wait_serving(to)).unwrap();
    note_what_runs(&t.note, &t.world, Some(second));
    let served = now_ms();
    let back = t.page.as_mut().map(|page| page.asked(json!({"do": "back"})));
    eprintln!("back: {back:?}");
    let same = t.seat() == [holder, shell] && stays.iter().all(ProcessId::is_running) && t.world.sessions().len() == 2;
    fs::write(t.work.join("stop"), "stop").unwrap();
    std::thread::sleep(Duration::from_secs(3));
    t.wait_quiet();
    // Everything that it ran is there, in that order.
    let text = t.world.transcript(&t.session);
    let mut at = 0;
    let missing: Vec<_> = t
        .steps()
        .iter()
        .filter_map(|step| {
            let arg = step["arg"].as_str()?.to_owned();
            match text[at..].find(&arg) {
                Some(found) => at += found,
                None => return Some(arg),
            }
            None
        })
        .collect();
    // The page has what ran while nobody was there, in its own rows.
    let args: Vec<_> = alone.iter().map(|s| s["arg"].clone()).collect();
    let all: Vec<_> = t.steps().iter().map(|s| s["arg"].clone()).collect();
    let sees = t.page.as_mut().map(|page| page.asked(json!({"do": "sees", "words": args, "all": all})));
    // A new order, and the CLI's answer to it: a word that nobody typed.
    let order = number();
    let answer: String = order.chars().rev().collect();
    t.enter(&format!("Please run this command: node step.cjs {order}"));
    wait_for("the new command", Duration::from_secs(90), || !t.arg_starts(&order).is_empty());
    let shown = t.page.as_mut().map(|page| page.asked(json!({"do": "shows", "word": answer, "order": order})));
    t.wait_quiet();
    let narrow = t.page.as_mut().map(|page| page.asked(json!({"do": "narrow"})));
    let twice = narrow.as_ref().map(|n| {
        let count = |at: &Value| {
            let lines = at["lines"].as_array().unwrap().iter().filter_map(Value::as_str);
            lines.filter(|l| l.contains("step.cjs") && l.contains(&order)).count()
        };
        n["at"].as_array().unwrap().iter().map(count).collect::<Vec<_>>()
    });

    // Output that nobody has any more is said in both places.
    let audit = fs::read_to_string(t.world.config_dir.join("audit.log")).unwrap_or_default();
    let holes = audit.matches("bytes of output are lost").count()
        + text.matches("session restored after restart").count()
        + narrow.as_ref().map_or(0, |n| n["lost"].as_u64().unwrap() as usize);

    // Its end, and nothing else's.
    let mut all = below(shell);
    all.extend(stays.iter().chain([&holder, &shell]).copied());
    let closed = t.world.request("DELETE", &format!("/sessions/{}", t.session), None).unwrap().status;
    let until = Instant::now() + GONE;
    while all.iter().any(ProcessId::is_running) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    let left: Vec<_> = all.iter().filter(|p| p.is_running()).map(|p| p.pid).collect();
    // The seat is given back too, with the files of its holder.
    let seats = t.world.config_dir.join("pty-supervisor");
    let given_back = |id: &str| {
        let until = Instant::now() + GONE;
        while seats.join(id).exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
        !seats.join(id).exists()
    };
    let seat_goes = given_back(&t.session);
    let other_goes_on = t.world.sessions().iter().any(|(id, _, alive)| *id == other && *alive);
    let _ = t.world.request("DELETE", &format!("/sessions/{other}"), None);
    let _ = given_back(&other);

    // (Without a page there is nothing to say of it: `null`.)
    let page_ok = |answer: &Option<Value>| answer.as_ref().map(|a| a["ok"] == true);
    let bulk = own.iter().any(|s| s["bulk"].as_u64() > Some(0));
    let checks = json!({
        "new_command_while_away": !own.is_empty(),
        "with_much_output": bulk,
        "same_processes": same,
        "same_document_came_back": page_ok(&back),
        "the_page_shows_what_came_meanwhile": page_ok(&sees),
        "nothing_missing": missing.is_empty() && holes == 0,
        "answers_to_new_input": page_ok(&shown),
        "nothing_left": closed / 100 == 2 && left.is_empty() && seat_goes,
        "another_tab_goes_on": other_goes_on,
    });
    let passed = checks.as_object().unwrap().values().all(|v| *v == true || (v.is_null() && !with_page()));
    if let Some(narrow) = &narrow {
        fs::write(pictures.join("lines.json"), narrow.to_string()).unwrap();
    }
    fs::write(pictures.join("transcript.txt"), &text).unwrap();
    json!({
        "cli": cli, "way": way, "n": n, "counts": counts(cli), "passed": passed,
        "checks": checks,
        "gone_ms": gone, "number_written_ms": asked,
        "commands_while_away": alone.iter().map(|s| s["started"].clone()).collect::<Vec<_>>(),
        "of_these_its_own": own.iter().map(|s| s["started"].clone()).collect::<Vec<_>>(),
        "next_host_started_ms": starts, "served_after_ms": served - starts,
        "page_back_after_ms": back.map(|b| b["ms"].clone()),
        "hosts": [first.pid, second.pid], "holder": holder.pid, "shell": shell.pid,
        "cli_processes": stays.iter().map(|p| p.pid).collect::<Vec<_>>(),
        "missing": missing, "holes": holes, "left": left,
        // For a person to look at beside the pictures.
        "the_order_on_the_screen_wide_narrow_wide": twice,
        "times_on_the_page": sees.as_ref().map(|s| s["times"].clone()),
        // (All of it: where the CLI folds what is done, how that was opened.)
        "what_the_page_showed": sees,
        "what_the_page_answered": shown,
    })
}

fn with_page() -> bool {
    setting("BT_ACCEPT_PAGE").as_deref() != Some("0")
}
fn counts(cli: &str) -> bool {
    !cli.starts_with("stand-in") && with_page() && setting("BT_ACCEPT_COMMAND").is_none()
}

/// Both tests by hand use the same folder: one after the other.
static FOLDER: Mutex<()> = Mutex::new(());

/// What `BT_ACCEPT_CLI` would be started with, and whether a tab has the same
/// settings. No CLI is opened and no model is asked.
#[test]
#[ignore = "by hand, before a real CLI runs (BT-008 FR-20)"]
fn what_a_real_cli_is_started_with() {
    let _one = FOLDER.lock();
    let cli = setting("BT_ACCEPT_CLI").expect("BT_ACCEPT_CLI: claude, codex or stand-in");
    ready_for(&cli);
    eprintln!("BT291_CLI {}", about(&cli));
    if cli == "codex" {
        let (_, set) = command(&cli).split_once(" -c ").map(|(a, b)| (a.to_owned(), format!("-c {b}"))).unwrap();
        assert_eq!(servers(&set), Vec::<String>::new(), "still switched on");
    }
    let world = World::with_shell(None);
    let work = setting("BT_ACCEPT_DIR").map_or(world.root.join("work"), PathBuf::from);
    take_folder(&work);
    let _host = world.start_host(&[]);
    world.wait_serving(OLD);
    let tab = world.create_session("settings");
    let enter = |line: &str| assert_eq!(world.exec_line(&tab, line).status, 200);
    enter(&format!("cd '{}'", work.display()));
    same_in_the_tab(&cli, &work, enter);
    let _ = world.request("DELETE", &format!("/sessions/{tab}"), None);
    eprintln!("a tab has the same settings");
}

/// Ends a run that is under way, or what is left of one whose window was
/// closed. No CLI is opened and no model is asked.
#[test]
#[ignore = "by hand, to break off a run with a real CLI (BT-008 FR-20)"]
fn what_a_run_left_is_ended() {
    let note = PathBuf::from(setting("BT_ACCEPT_OUT").expect("BT_ACCEPT_OUT")).join("running");
    if let Some((test, _, _)) = note_of(&note) {
        // (Its browser and its bt too. Itself first, so that it starts no more.)
        let own = if test.is_running() { below(test) } else { vec![] };
        test.kill();
        wait_for("the end of that test", Duration::from_secs(10), || !test.is_running());
        for process in own {
            process.kill();
        }
        end_what_a_broken_run_left(&note);
        eprintln!("BT291_LEFT ended");
    } else {
        eprintln!("BT291_LEFT nothing");
    }
}

#[test]
#[ignore = "by hand, with a real CLI (BT-008 FR-20)"]
fn a_real_cli_goes_on_without_its_host() {
    let _one = FOLDER.lock();
    let cli = setting("BT_ACCEPT_CLI").expect("BT_ACCEPT_CLI: claude, codex or stand-in");
    ready_for(&cli);
    let runs = setting("BT_ACCEPT_RUNS").map_or(3, |n| n.parse().unwrap());
    let out = setting("BT_ACCEPT_OUT").map_or(std::env::temp_dir().join("bt-accept"), PathBuf::from);
    fs::create_dir_all(&out).unwrap();
    let note = out.join("running");
    end_what_a_broken_run_left(&note);
    note_the_test(&note);
    let _noted = Noted(note);
    // Every run is on record from its start: one that was broken off, too.
    let record = |line: Value| {
        eprintln!("BT291_CLI {line}");
        let file = fs::OpenOptions::new().create(true).append(true).open(out.join("results.jsonl"));
        // (In one piece: the record is read meanwhile.)
        file.unwrap().write_all(format!("{line}\n").as_bytes()).unwrap();
    };
    // `step.cjs` ends its round when nobody writes this any more: a CLI that
    // outlives this test must not go on spending.
    if let Some(work) = setting("BT_ACCEPT_DIR").map(PathBuf::from) {
        std::thread::spawn(move || loop {
            let _ = fs::write(work.join("here"), now_ms().to_string());
            std::thread::sleep(Duration::from_secs(5));
        });
    }
    let only = setting("BT_ACCEPT_WAY");
    let ways = ["handover", "lost"].into_iter().filter(|way| only.as_deref().is_none_or(|o| o == *way));
    let mut these: Vec<_> = ways.flat_map(|way| (1..=runs).map(move |n| (way, n))).collect();
    if let Some(asked) = setting("BT_ACCEPT_THESE") {
        let one = |one: &str| match one.split_once(' ') {
            Some(("handover", n)) => ("handover", n.parse().unwrap()),
            Some(("lost", n)) => ("lost", n.parse().unwrap()),
            _ => panic!("BT_ACCEPT_THESE: {one:?}?"),
        };
        these = asked.split(',').map(one).collect();
    }
    for (way, n) in these {
        // (Looked at after the note is written: whoever ends this writes that
        // first, and then looks for the note.)
        assert!(!out.join("halt").exists(), "told to stop, before {way} {n}: nothing was asked");
        // (A CLI can update itself.) What was checked is what runs.
        let about = about(&cli);
        if let Some(checked) = setting("BT_ACCEPT_ABOUT") {
            let checked: Value = serde_json::from_slice(&fs::read(checked).unwrap()).unwrap();
            assert_eq!(about, checked, "not what was checked: check again, nothing was asked");
        }
        record(json!({"cli": cli, "way": way, "n": n, "begun_ms": now_ms(), "about": about}));
        let run = std::panic::AssertUnwindSafe(|| run(&cli, way, n, &out));
        match std::panic::catch_unwind(run) {
            Ok(result) => {
                let passed = result["passed"] == true;
                record(result);
                // (No more of them: each costs something.)
                assert!(passed, "see {}", out.display());
            }
            Err(why) => {
                let said = why.downcast_ref::<String>().cloned();
                let said = said.or_else(|| why.downcast_ref::<&str>().map(|s| s.to_string()));
                record(json!({"cli": cli, "way": way, "n": n, "counts": counts(&cli), "passed": false, "broken_off": said}));
                std::panic::resume_unwind(why);
            }
        }
    }
}
