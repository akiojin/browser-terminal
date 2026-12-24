//! A real Codex or Claude Code in a tab that is kept, whose host is replaced or
//! lost and is away for 30 seconds (BT-008 FR-20, AC-9). By hand, on the real
//! machines: it uses the CLI that is installed there, as whoever runs it.
//!
//! `BT_ACCEPT_CLI`: `claude`, `codex`, or `stand-in` to try the test itself,
//! which counts for nothing. `BT_ACCEPT_DIR`: the folder the CLI works in; it
//! asks whether that is trusted, so open it there once before. `BT_ACCEPT_OUT`:
//! where the results and pictures go. `BT_ACCEPT_RUNS`: of each kind (3).
//! `BT_ACCEPT_WAY`: only `handover` or only `lost`.
//! `BT_ACCEPT_PAGE=0`: without a browser, which counts for nothing either.
use super::*;

const KEEP: (&str, &str) = ("BT_DEBUG_KEEP_TERMINALS", "1");
const AWAY: Duration = Duration::from_secs(30);
const GONE: Duration = Duration::from_secs(10);

fn setting(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// How the CLI is started: it may run the one command it is asked to run,
/// and nothing else, without a question.
fn command(cli: &str) -> String {
    let own = match cli {
        "claude" => r#"claude --allowedTools "Bash(node step.cjs:*)""#,
        "codex" => "codex --ask-for-approval never --sandbox workspace-write",
        "stand-in" => "node stand-in.cjs",
        other => panic!("BT_ACCEPT_CLI: {other}?"),
    };
    setting("BT_ACCEPT_COMMAND").unwrap_or(own.into())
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

/// Where the test went wrong, nothing that it started may stay on the machine.
impl Drop for Trial {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let seats = fs::read_dir(self.world.config_dir.join("pty-supervisor"));
        for seat in seats.into_iter().flatten().flatten() {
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
    fs::create_dir_all(&work).unwrap();
    for name in ["log", "nonce", "stop"] {
        let _ = fs::remove_file(work.join(name));
    }
    let spike = Path::new(env!("CARGO_MANIFEST_DIR")).join("spikes/291");
    for name in ["step.cjs", "stand-in.cjs"] {
        fs::copy(spike.join(name), work.join(name)).unwrap();
    }
    fs::write(work.join("nonce"), number()).unwrap();
    let pictures = out.join(format!("{cli}-{way}-{n}"));
    fs::create_dir_all(&pictures).unwrap();

    // The next version is committed and lost before it takes up service: a real
    // handover, and then nobody.
    let dies = ("BT_DEBUG_UPDATE_DIE_AT", "candidate:before-restore");
    let extra: &[_] = if way == "handover" { &[KEEP, dies] } else { &[KEEP] };
    let mut host = world.start_host(extra);
    let first = known(world.wait_serving(OLD)).unwrap();
    let other = world.create_session("another tab");
    let session = world.create_session(cli);
    let page = setting("BT_ACCEPT_PAGE").as_deref() != Some("0");
    let page = page.then(|| Browser::open(&world, &session, &pictures));
    let mut t = Trial { world, session, work, page };
    t.wait_quiet();
    t.enter(&format!("cd '{}'", t.work.display()));
    t.enter(&command(cli));
    t.wait_quiet();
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
    fs::write(t.work.join("nonce"), &after).unwrap();
    let asked = now_ms();
    let from = Instant::now();
    while from.elapsed() < AWAY {
        assert!(t.world.who().is_none(), "somebody serves");
        std::thread::sleep(Duration::from_secs(1));
    }
    let alone = t.arg_starts(&after);
    let starts = now_ms();

    // Back.
    let _next = t.world.start_host(&[KEEP]);
    let second = known(t.world.wait_serving(to)).unwrap();
    let served = now_ms();
    let back = t.page.as_mut().map(|page| page.asked(json!({"do": "back"})));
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
    let holes = text.matches("output lost").count() + text.matches("session restored after restart").count();
    // A new order, and the CLI's answer to it.
    let order = number();
    t.enter(&format!("Please run this command: node step.cjs {order}"));
    wait_for("the new command", Duration::from_secs(90), || !t.arg_starts(&order).is_empty());
    let shown = t.page.as_mut().map(|page| page.asked(json!({"do": "shows", "word": order})));
    t.wait_quiet();
    let narrow = t.page.as_mut().map(|page| page.asked(json!({"do": "narrow"})));
    let twice = narrow.as_ref().map(|n| {
        let count = |at: &Value| {
            let lines = at["lines"].as_array().unwrap().iter().filter_map(Value::as_str);
            lines.filter(|l| l.contains("step.cjs") && l.contains(&order)).count()
        };
        n["at"].as_array().unwrap().iter().map(count).collect::<Vec<_>>()
    });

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

    let page_ok = |answer: &Option<Value>| answer.as_ref().is_some_and(|a| a["ok"] == true);
    let bulk = alone.iter().any(|s| s["bulk"].as_u64() > Some(0));
    let checks = json!({
        "new_command_while_away": !alone.is_empty(),
        "with_much_output": bulk,
        "same_processes": same,
        "same_document_came_back": page_ok(&back),
        "nothing_missing": missing.is_empty() && holes == 0,
        "answers_to_new_input": page_ok(&shown),
        "nothing_left": closed / 100 == 2 && left.is_empty() && seat_goes,
        "another_tab_goes_on": other_goes_on,
    });
    let passed = checks.as_object().unwrap().values().all(|v| *v == true);
    if let Some(narrow) = &narrow {
        fs::write(pictures.join("lines.json"), narrow.to_string()).unwrap();
    }
    fs::write(pictures.join("transcript.txt"), &text).unwrap();
    json!({
        "cli": cli, "way": way, "n": n, "counts": cli != "stand-in" && t.page.is_some(), "passed": passed,
        "checks": checks,
        "os": std::env::consts::OS, "command": command(cli),
        "gone_ms": gone, "number_written_ms": asked,
        "commands_while_away": alone.iter().map(|s| s["started"].clone()).collect::<Vec<_>>(),
        "next_host_started_ms": starts, "served_after_ms": served - starts,
        "page_back_after_ms": back.map(|b| b["ms"].clone()),
        "hosts": [first.pid, second.pid], "holder": holder.pid, "shell": shell.pid,
        "cli_processes": stays.iter().map(|p| p.pid).collect::<Vec<_>>(),
        "missing": missing, "holes": holes, "left": left,
        // For a person to look at beside the pictures.
        "the_order_on_the_screen_wide_narrow_wide": twice,
    })
}

#[test]
#[ignore = "by hand, with a real CLI (BT-008 FR-20)"]
fn a_real_cli_goes_on_without_its_host() {
    let cli = setting("BT_ACCEPT_CLI").expect("BT_ACCEPT_CLI: claude, codex or stand-in");
    let runs = setting("BT_ACCEPT_RUNS").map_or(3, |n| n.parse().unwrap());
    let out = setting("BT_ACCEPT_OUT").map_or(std::env::temp_dir().join("bt-accept"), PathBuf::from);
    fs::create_dir_all(&out).unwrap();
    let mut failed = 0;
    let only = setting("BT_ACCEPT_WAY");
    let ways = ["handover", "lost"].into_iter();
    for way in ways.filter(|way| only.as_deref().is_none_or(|o| o == *way)) {
        for n in 1..=runs {
            let result = run(&cli, way, n, &out);
            let line = result.to_string();
            eprintln!("BT291_CLI {line}");
            let file = fs::OpenOptions::new().create(true).append(true).open(out.join("results.jsonl"));
            writeln!(file.unwrap(), "{line}").unwrap();
            failed += usize::from(result["passed"] != true);
        }
    }
    assert_eq!(failed, 0, "see {}", out.display());
}
