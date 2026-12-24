//! Issue #382: the product with its tabs' terminals kept by holders, beside
//! the product without. What a tab shows and answers must not differ.
//! Only the comparison build can be told to keep them.
#![cfg(all(
    feature = "supervisor-lab",
    debug_assertions,
    any(windows, target_os = "macos")
))]
use browser_terminal::update::local;
use bt_install::{
    layout,
    selection::{self, Selection, Slot},
};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const TOKEN: &str = "kept-e2e-0123456789abcdef0123456789abcdef";

struct Product {
    dir: PathBuf,
    port: u16,
    child: Option<Child>,
    kept: bool,
}
impl Product {
    fn new(kept: bool) -> Self {
        let shell = if cfg!(windows) {
            "powershell.exe"
        } else {
            "/bin/sh"
        };
        Self::with_shell(kept, shell)
    }
    fn with_shell(kept: bool, shell: &str) -> Self {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("bt kept {}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let install = dir.join("install");
        let exe = layout::product_path(&install, Slot::A);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_browser-terminal"), &exe).unwrap();
        selection::write(&install, &Selection::new(Slot::A, None).unwrap()).unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        fs::write(
            dir.join("config.toml"),
            format!(
                "port = {port}\ntoken = \"{TOKEN}\"\nbind = \"127.0.0.1\"\ntray_enabled = false\n\
                 persist_sessions = true\napi_enabled = true\nshell = \"{shell}\"\n"
            ),
        )
        .unwrap();
        let mut product = Self {
            dir,
            port,
            child: None,
            kept,
        };
        product.start();
        product
    }
    fn start(&mut self) {
        let log = fs::File::create(self.dir.join("log.txt")).unwrap();
        self.child = Some(
            Command::new(layout::product_path(&self.dir.join("install"), Slot::A))
                .arg("--config")
                .arg(self.dir.join("config.toml"))
                .current_dir(&self.dir)
                .env("HOME", &self.dir)
                .env("USERPROFILE", &self.dir)
                .env("BT_NO_TRAY", "1")
                .env("BT_KEPT_TEST", "from the server")
                .env("BT_DEBUG_KEEP_TERMINALS", if self.kept { "1" } else { "0" })
                .stdin(Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        self.wait("the product did not start", || {
            self.call("GET", "/sessions", "")
                .is_some_and(|(s, _)| s == 200)
        });
    }
    fn wait(&self, what: &str, mut done: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(
                Instant::now() < until,
                "{what}\n{}",
                fs::read_to_string(self.dir.join("log.txt")).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
    fn call(&self, method: &str, path: &str, body: &str) -> Option<(u16, Vec<u8>)> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).ok()?;
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .ok()?;
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {TOKEN}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .ok()?;
        let mut answer = vec![];
        stream.read_to_end(&mut answer).ok()?;
        let split = answer.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = String::from_utf8_lossy(&answer[..split]).into_owned();
        assert!(!head.to_lowercase().contains("chunked"), "{path}");
        let status = head.split_whitespace().nth(1)?.parse().ok()?;
        Some((status, answer[split + 4..].to_vec()))
    }
    fn json(&self, method: &str, path: &str, body: &str) -> serde_json::Value {
        let (status, body) = self.call(method, path, body).unwrap();
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {}",
            String::from_utf8_lossy(&body)
        );
        serde_json::from_slice(&body).unwrap()
    }
    fn open(&self) -> String {
        let id = self.made();
        // (On a busy computer the shell comes to the tab that is open.)
        self.wait("no shell", || !self.kept || self.begun(&id));
        id
    }
    fn made(&self) -> String {
        let made = self.json("POST", "/api/sessions", "{}");
        made["id"].as_str().unwrap().to_owned()
    }
    fn begun(&self, id: &str) -> bool {
        fs::read(self.seat(id).join("shell")).is_ok_and(|shell| shell != b"null")
    }
    fn text(&self, id: &str) -> String {
        let path = format!("/api/transcript?session={id}&since=0");
        self.json("GET", &path, "").to_string()
    }
    fn type_line(&self, id: &str, line: &str) {
        let name = self.session(id).unwrap()["name"].clone();
        let body = serde_json::json!({
            "session": id, "expected_session": id, "expected_name": name, "command": line,
        });
        self.json("POST", "/api/exec", &body.to_string());
    }
    fn session(&self, id: &str) -> Option<serde_json::Value> {
        let all = self.json("GET", "/sessions", "");
        all.as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .cloned()
    }
    fn nothing_is_left(&self) {
        self.wait("something was left of the terminals", || {
            !self.dir.join("pty-supervisor").exists()
        });
    }
    fn seat(&self, id: &str) -> PathBuf {
        self.dir.join("pty-supervisor").join(id)
    }
    fn holder(&self, id: &str) -> u64 {
        let result = fs::read(self.seat(id).join("result")).unwrap();
        let result: serde_json::Value = serde_json::from_slice(&result).unwrap();
        result["started"]["pid"].as_u64().unwrap()
    }
    #[cfg(unix)]
    fn quit(&mut self) {
        let mut child = self.child.take().unwrap();
        signal(child.id().into(), "-TERM");
        child.wait().unwrap();
    }
}
impl Drop for Product {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // The tabs first: a holder outlives a killed host.
            let all = self.call("GET", "/sessions", "");
            let all = all.and_then(|(_, b)| serde_json::from_slice::<serde_json::Value>(&b).ok());
            for tab in all.iter().filter_map(|v| v.as_array()).flatten() {
                let path = format!("/sessions/{}", tab["id"].as_str().unwrap_or_default());
                let _ = self.call("DELETE", &path, "");
            }
            let until = Instant::now() + Duration::from_secs(20);
            while self.dir.join("pty-supervisor").exists() && Instant::now() < until {
                thread::sleep(Duration::from_millis(100));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A page that shows a tab: what it was sent, and what it sends.
struct Page {
    stream: TcpStream,
    shown: Arc<Mutex<Vec<u8>>>,
}
impl Page {
    fn open(product: &Product, id: &str) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", product.port)).unwrap();
        write!(
            stream,
            "GET /ws?token={TOKEN}&session={id} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
             Upgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            product.port
        )
        .unwrap();
        let shown = Arc::new(Mutex::new(vec![]));
        let (mut from, to) = (stream.try_clone().unwrap(), shown.clone());
        // (The frames are not taken apart: what is looked for is short.)
        thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(n @ 1..) = from.read(&mut bytes) {
                to.lock().unwrap().extend(&bytes[..n]);
            }
        });
        Self { stream, shown }
    }
    fn say(&mut self, message: serde_json::Value) {
        let text = message.to_string();
        assert!(text.len() < 126);
        // A mask of zeros is one too.
        let head = [0x81, 0x80 | text.len() as u8, 0, 0, 0, 0];
        self.stream
            .write_all(&[&head, text.as_bytes()].concat())
            .unwrap();
    }
    fn shown(&self) -> String {
        String::from_utf8_lossy(&self.shown.lock().unwrap()).into_owned()
    }
}

/// What the same lines give in a tab, as far as it can be compared.
fn lines(product: &Product) {
    let id = product.open();
    let expect = |line: &str, word: &str| {
        product.type_line(&id, line);
        product.wait(word, || product.text(&id).contains(word));
    };
    if cfg!(windows) {
        expect("echo ('one' + '-two')", "one-two");
        expect("echo $env:BT_KEPT_TEST", "from the server");
        expect(
            "echo ('id-' + $env:BROWSER_TERMINAL_SESSION)",
            &format!("id-{id}"),
        );
    } else {
        expect("echo one-$((1 + 1))", "one-2");
        expect("echo $BT_KEPT_TEST", "from the server");
        // The title and the directory, as the list of the tabs has them.
        expect("printf '\\033]0;a title\\007'; echo t$((2 + 2))", "t4");
        assert_eq!(product.session(&id).unwrap()["title"], "a title");
        expect("mkdir -p 'da ta'; cd 'da ta'; echo d$((3 + 3))", "d6");
        let there = product.dir.join("da ta");
        product.wait("the directory was not followed", || {
            product.session(&id).unwrap()["cwd"] == there.to_str().unwrap()
        });
    }
    // A page types, and changes the size.
    let mut page = Page::open(product, &id);
    let size = if cfg!(windows) {
        "echo ('w' + [Console]::WindowWidth)\r"
    } else {
        "echo w$(stty size | cut -d' ' -f2)\r"
    };
    product.wait("the page's size did not arrive", || {
        page.say(serde_json::json!({"type": "resize", "cols": 101, "rows": 31}));
        page.say(serde_json::json!({"type": "input", "data": size}));
        thread::sleep(Duration::from_millis(500));
        page.shown().contains("w101")
    });
    #[cfg(unix)]
    image_and_command(product, &id, &page);
    if product.kept {
        assert!(product.seat(&id).join("intent").is_file());
        product.wait("no recovery record", || {
            fs::read_dir(product.dir.join("pty-supervisor/records")).is_ok_and(|d| {
                d.flatten()
                    .any(|e| e.path().extension().is_some_and(|x| x == "json"))
            })
        });
    } else {
        assert!(!product.dir.join("pty-supervisor").exists());
    }
    // A tab that is closed, and one whose shell ends.
    let other = product.open();
    let (status, _) = product
        .call("DELETE", &format!("/sessions/{other}"), "")
        .unwrap();
    assert_eq!(status / 100, 2);
    product.type_line(&id, "exit");
    product.wait("the tab is still open", || product.session(&id).is_none());
    product.nothing_is_left();
    let past = product.json("GET", "/past-sessions", "").to_string();
    assert!(past.contains(&id));
}

/// A picture, and a command by the marks of a shell: what is lifted out or
/// read from the output on its way.
#[cfg(unix)]
fn image_and_command(product: &Product, id: &str, page: &Page) {
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    product.type_line(id, &format!("printf '\\033]1337;File=inline=1:{PNG}\\007'"));
    let mark = "\x1b]7373;bt;image;";
    let mut number = String::new();
    product.wait("no picture", || {
        let shown = page.shown();
        let Some((_, after)) = shown.split_once(mark) else {
            return false;
        };
        number = after.chars().take_while(char::is_ascii_digit).collect();
        !number.is_empty()
    });
    let path = format!("/sessions/{id}/images/{number}");
    let (status, png) = product.call("GET", &path, "").unwrap();
    assert_eq!((status, &png[..8]), (200, b"\x89PNG\r\n\x1a\n".as_slice()));
    let marks = "printf '\\033]133;A\\007$ \\033]133;B\\007'; \
                 printf 'false\\n\\033]133;C\\007out\\n\\033]133;D;1\\007'";
    product.type_line(id, marks);
    let commands = format!("/api/commands?session={id}");
    product.wait("no command", || {
        let all = product.json("GET", &commands, "").to_string();
        all.contains("false") && all.contains("1")
    });
}

#[test]
fn a_tab_is_the_same_with_its_terminal_kept() {
    lines(&Product::new(true));
}

#[test]
fn a_tab_without_a_holder_leaves_no_trace_of_one() {
    lines(&Product::new(false));
}

/// A program that cannot be started: the same answer, and the tab's place is
/// free again.
#[test]
fn a_program_that_is_not_there_leaves_nothing() {
    let said = [false, true].map(|kept| {
        let product = Product::with_shell(kept, "bt-no-such-program");
        let (status, body) = product.call("POST", "/api/sessions", "{}").unwrap();
        let mut body = String::from_utf8(body).unwrap();
        // (Where that took long, the open tab says it.)
        let late = kept && status == 200;
        if late {
            let made: serde_json::Value = serde_json::from_str(&body).unwrap();
            let id = made["id"].as_str().unwrap();
            let said = "the shell could not be started: ";
            product.wait("nothing was said", || product.text(id).contains(said));
            let text = product.text(id);
            let why = text.split_once(said).unwrap().1.split_once(']').unwrap().0;
            body = format!(r#"{{"error":"spawn shell failed: {why}"}}"#);
            product.call("DELETE", &format!("/sessions/{id}"), "");
        }
        assert!(late || status == 500, "{status}");
        product.nothing_is_left();
        let holders = product.dir.join("install/holders");
        assert!(fs::read_dir(holders).map_or(0, |d| d.count()) == 0);
        let dir = product.dir.file_name().unwrap().to_str().unwrap();
        body.replace(dir, "here")
    });
    assert_eq!(said[0], said[1]);
}

/// A shell is started again in its tab.
#[test]
fn a_restarted_shell_leaves_no_record_of_the_one_before() {
    let product = Product::new(true);
    let id = product.open();
    let mut body = serde_json::json!({"session": id, "profile_id": null, "preview": true});
    let preview = product.json("POST", "/profiles/restart", &body.to_string());
    body["preview"] = false.into();
    body["confirmed"] = preview;
    let before = fs::read(product.seat(&id).join("intent")).unwrap();
    product.json("POST", "/profiles/restart", &body.to_string());
    let after = fs::read(product.seat(&id).join("intent")).unwrap();
    assert_ne!(before, after);
    assert_eq!(product.session(&id).unwrap()["alive"], true);
    let line = "echo again";
    product.type_line(&id, line);
    product.wait("no shell", || {
        product.text(&id).matches("again").count() >= 2
    });
    product.wait("no recovery record", || {
        fs::read_dir(product.dir.join("pty-supervisor/records")).is_ok_and(|d| d.count() == 1)
    });
    product.call("DELETE", &format!("/sessions/{id}"), "");
    product.nothing_is_left();
}

/// The longest silence of a tab that prints all the time, while `act` runs.
#[cfg(unix)]
fn silence(product: &Product, act: impl FnOnce()) -> Duration {
    let id = product.open();
    let page = Page::open(product, &id);
    product.type_line(&id, "while :; do echo tick; sleep 0.05; done");
    product.wait("no ticks", || page.shown().matches("tick").count() > 5);
    let over = std::sync::atomic::AtomicBool::new(false);
    thread::scope(|scope| {
        let watch = scope.spawn(|| {
            let (mut last, mut longest) = (Instant::now(), Duration::ZERO);
            let mut length = 0;
            while !over.load(std::sync::atomic::Ordering::Relaxed) {
                let now = page.shown.lock().unwrap().len();
                if now != length {
                    (length, last) = (now, Instant::now());
                }
                longest = longest.max(last.elapsed());
                thread::sleep(Duration::from_millis(10));
            }
            longest
        });
        act();
        over.store(true, std::sync::atomic::Ordering::Relaxed);
        watch.join().unwrap()
    })
}

/// BT-003 FR-90: the end of one tab holds no other up, however long it takes.
#[cfg(unix)]
#[test]
fn a_tab_that_ends_slowly_holds_no_other_up() {
    let product = Product::new(true);
    let stubborn = [product.open(), product.open()];
    for id in &stubborn {
        product.type_line(
            id,
            "trap '' HUP TERM; echo s$((1 + 1)); while :; do sleep 0.2; done",
        );
        product.wait("no trap", || product.text(id).contains("s2"));
    }
    let longest = silence(&product, || {
        for id in &stubborn {
            product.call("DELETE", &format!("/sessions/{id}"), "");
        }
        product.wait("they did not go", || {
            stubborn.iter().all(|id| !product.seat(id).exists())
        });
    });
    assert!(longest < Duration::from_secs(1), "{longest:?}");
}

#[cfg(unix)]
fn signal(pid: u64, what: &str) {
    let done = Command::new("kill").args([what, &pid.to_string()]).status();
    assert!(done.unwrap().success());
}

/// The second audit of #387, N3: nobody tells the end of a holder that was
/// killed. Its seat goes all the same, and the stop waits for nothing.
#[test]
fn a_holder_that_was_killed_leaves_nothing_behind() {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut product = Product::new(true);
    let (id, other) = (product.open(), product.open());
    product.type_line(&id, "echo here");
    let shown = |id: &str, word: &str| product.text(id).matches(word).count() >= 2;
    product.wait("no shell", || shown(&id, "here"));
    let holder = product.holder(&id);
    #[cfg(unix)]
    signal(holder, "-KILL");
    #[cfg(windows)]
    {
        let pid = holder.to_string();
        let done = Command::new("taskkill").args(["/F", "/PID", &pid]).output();
        assert!(done.unwrap().status.success());
    }
    product.wait("the tab is still open", || product.session(&id).is_none());
    product.wait("its seat is still there", || !product.seat(&id).exists());
    let records = product.dir.join("pty-supervisor/records");
    product.wait("its record is still there", || {
        fs::read_dir(&records).map_or(0, |d| d.count()) <= 1
    });
    product.type_line(&other, "echo there");
    product.wait("the other tab", || shown(&other, "there"));
    #[cfg(unix)]
    {
        let since = Instant::now();
        product.quit();
        assert!(since.elapsed() < Duration::from_secs(8), "{since:?}");
        assert!(!product.dir.join("pty-supervisor").exists());
    }
}

/// N2: a holder stops answering just before it is told to start the shell, and
/// goes on later. It holds nobody up, and no shell is left that no tab has.
#[cfg(unix)]
#[test]
fn a_holder_that_starts_late_belongs_to_its_tab_or_to_nobody() {
    let product = Product::new(true);
    product.open();
    let state = product.dir.join("pty-supervisor");
    let seats = || -> Vec<PathBuf> {
        let all = fs::read_dir(&state).into_iter().flatten().flatten();
        all.map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| n.len() == 8))
            .collect()
    };
    // It is stopped as soon as it can be, which may be too late.
    let stopped = || -> (String, u64) {
        for _ in 0..40 {
            let found = Mutex::new(None);
            let there = seats();
            let id = thread::scope(|scope| {
                scope.spawn(|| loop {
                    let new = seats().into_iter().find(|seat| !there.contains(seat));
                    let Some(new) = new else { continue };
                    if new.join("shell").exists() {
                        return;
                    }
                    let known = fs::read(new.join("startup")).unwrap_or_default();
                    let known = serde_json::from_slice::<serde_json::Value>(&known);
                    if let Some(pid) = known.ok().and_then(|v| v["process"]["pid"].as_u64()) {
                        signal(pid, "-STOP");
                        *found.lock().unwrap() = Some(pid);
                        return;
                    }
                });
                let since = Instant::now();
                let id = product.made();
                assert!(since.elapsed() < Duration::from_secs(9), "{since:?}");
                id
            });
            let pid = found.lock().unwrap().take();
            if let Some(pid) = pid.filter(|_| !product.seat(&id).join("shell").exists()) {
                return (id, pid);
            }
            if let Some(pid) = pid {
                signal(pid, "-CONT");
            }
            product.call("DELETE", &format!("/sessions/{id}"), "");
            product.wait("the tab did not go", || !product.seat(&id).exists());
        }
        panic!("it was always too fast");
    };
    // It answers before bt has given up: the shell comes to its tab, and gets
    // what was typed meanwhile.
    let (id, holder) = stopped();
    product.type_line(&id, "echo late-$((20 + 1))");
    let longest = silence(&product, || thread::sleep(Duration::from_secs(1)));
    assert!(longest < Duration::from_secs(1), "{longest:?}");
    signal(holder, "-CONT");
    product.wait("no shell", || product.text(&id).contains("late-21"));
    product.call("DELETE", &format!("/sessions/{id}"), "");
    product.wait("it did not go", || !product.seat(&id).exists());
    // It answers when nobody wants it any more.
    let (id, holder) = stopped();
    let longest = silence(&product, || {
        product.call("DELETE", &format!("/sessions/{id}"), "");
        thread::sleep(Duration::from_secs(35));
    });
    assert!(longest < Duration::from_secs(1), "{longest:?}");
    assert!(product.seat(&id).exists());
    signal(holder, "-CONT");
    product.wait("it did not go", || !product.seat(&id).exists());
}

/// The holder of a closed tab does not answer for a while: it goes as soon
/// as it does, and nobody waits for it.
#[cfg(unix)]
#[test]
fn a_holder_that_does_not_answer_is_let_go_later() {
    let product = Product::new(true);
    let id = product.open();
    let holder = product.holder(&id);
    let longest = silence(&product, || {
        signal(holder, "-STOP");
        product.call("DELETE", &format!("/sessions/{id}"), "");
        // Longer than a request waits for its answer.
        thread::sleep(Duration::from_secs(12));
        assert!(product.seat(&id).exists());
        signal(holder, "-CONT");
        product.wait("it is still there", || !product.seat(&id).exists());
    });
    assert!(longest < Duration::from_secs(1), "{longest:?}");
}

/// BT-006 FR-30: beside a running server, which then ends the tab itself.
#[test]
fn an_operator_ends_one_tab_through_the_server_that_has_it() {
    let product = Product::new(true);
    let run = |config: &std::path::Path, args: &[&str]| {
        let mut command = Command::new(layout::product_path(&product.dir.join("install"), Slot::A));
        command.args(args).arg("--config").arg(config);
        command.env_remove("BROWSER_TERMINAL_SESSION").stdin(Stdio::null());
        // Without a terminal, also where the tests have one.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: safe to call between fork and exec.
            unsafe { command.pre_exec(|| { libc::setsid(); Ok(()) }) };
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 8;
            command.creation_flags(DETACHED_PROCESS);
        }
        let out = command.output().unwrap();
        let text = [out.stdout, out.stderr].map(|b| String::from_utf8_lossy(&b).into_owned()).concat();
        (text, out.status.code().unwrap())
    };
    let config = product.dir.join("config.toml");
    let (one, other) = (product.open(), product.open());
    // (One that nobody used is no past session.)
    product.type_line(&other, "echo used");
    let pid = product.child.as_ref().unwrap().id();
    let (all, code) = run(&config, &["supervisor", "list"]);
    assert!(code == 0 && all.contains(&one) && all.contains(&other), "{all}");
    assert_eq!(all.matches(&format!("the server has it (PID {pid})")).count(), 2, "{all}");

    // The same tab, kept in another folder: not this server's.
    let elsewhere = product.dir.join("elsewhere");
    let seat = elsewhere.join("pty-supervisor").join(&one);
    fs::create_dir_all(&seat).unwrap();
    fs::copy(&config, elsewhere.join("config.toml")).unwrap();
    for entry in fs::read_dir(product.seat(&one)).unwrap().flatten() {
        if entry.path().is_file() && entry.file_name() != "generation" {
            let _ = fs::copy(entry.path(), seat.join(entry.file_name()));
        }
    }
    let (all, code) = run(&elsewhere.join("config.toml"), &["supervisor", "stop", &one]);
    assert!(code == 1 && !all.contains("has ended"), "{all}");
    assert_eq!(product.session(&one).unwrap()["alive"], true);

    // The server's own refusals: a lock, and a quit that is not asked there.
    let lock = product.json("POST", &format!("/api/sessions/{one}/lock"), r#"{"owner":"agent-7"}"#);
    let (all, code) = run(&config, &["supervisor", "stop", &one]);
    assert!(code == 1 && all.contains("no operation key was given on a terminal"), "{all}");
    let (all, code) = run(&config, &["supervisor", "quit"]);
    assert!(code == 1 && all.contains(&format!("the server runs (PID {pid})")), "{all}");
    assert!(product.session(&one).is_some() && lock["key"].is_string());

    let (all, code) = run(&config, &["supervisor", "stop", &other]);
    assert!(code == 0 && all.contains("the server closed its tab"), "{all}");
    assert!(product.session(&other).is_none() && product.session(&one).is_some());
    assert!(!product.seat(&other).join("intent").exists());
    assert!(product.json("GET", "/past-sessions", "").to_string().contains(&other));

    // With its key, or nothing of it could be cleaned up here.
    let closed = local::request_with(
        &format!("127.0.0.1:{}", product.port),
        "POST",
        &format!("/sessions/{one}/close"),
        TOKEN,
        lock["key"].as_str(),
        None,
        Duration::from_secs(30),
    );
    assert_eq!(closed.unwrap().status, 200);
    product.nothing_is_left();
}
