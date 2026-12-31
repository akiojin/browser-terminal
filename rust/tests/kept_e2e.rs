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
    collections::HashSet,
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[path = "support/terminal.rs"]
mod terminal;

const TOKEN: &str = "kept-e2e-0123456789abcdef0123456789abcdef";

struct Product {
    dir: PathBuf,
    port: u16,
    child: Option<Child>,
    kept: bool,
    /// Its holders end with the login. (A file tells them of that.)
    watch: bool,
}
/// One that nobody has. Not from the system: what it gives out it may give to
/// another product, or to a connection of one, before this one has taken it.
fn port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let next = std::process::id() + NEXT.fetch_add(1, Ordering::Relaxed);
        let port = 20_000 + (next % 10_000) as u16;
        // (Not taken to see whether it is free: on a Mac a program that a test
        // beside this one starts in that moment can get the socket along with
        // it, and keeps the port. On Windows a refusal takes two seconds.)
        let free = match cfg!(windows) {
            true => TcpListener::bind(("127.0.0.1", port)).is_ok(),
            false => TcpStream::connect(("127.0.0.1", port)).is_err(),
        };
        if free {
            return port;
        }
    }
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
        let mut product = Self::set_up(kept, shell);
        product.start();
        product
    }
    fn set_up(kept: bool, shell: &str) -> Self {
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
        let port = port();
        fs::write(
            dir.join("config.toml"),
            format!(
                "port = {port}\ntoken = \"{TOKEN}\"\nbind = \"127.0.0.1\"\ntray_enabled = false\n\
                 persist_sessions = true\napi_enabled = true\nshell = \"{shell}\"\n"
            ),
        )
        .unwrap();
        Self {
            dir,
            port,
            child: None,
            kept,
            watch: false,
        }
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
                // (As where bt is started in a tab of another bt.)
                .env("BROWSER_TERMINAL_SESSION", "outer")
                .env("TERM", "dumb")
                .env("BT_KEPT_GONE", "still-there")
                .env("BT_DEBUG_KEEP_TERMINALS", if self.kept { "1" } else { "0" })
                .env("BT_DEBUG_WATCH_LOGIN", if self.watch { "1" } else { "0" })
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
                "{what}\n{}\n{}",
                fs::read_to_string(self.dir.join("log.txt")).unwrap_or_default(),
                self.shown()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
    /// What every tab shows, for the message of a test that failed.
    fn shown(&self) -> String {
        let ask = |path: &str| self.call("GET", path, "").unwrap_or_default().1;
        let all = serde_json::from_slice(&ask("/sessions")).unwrap_or_default();
        let ids = serde_json::Value::as_array(&all).into_iter().flatten();
        ids.filter_map(|tab| tab["id"].as_str())
            .map(|id| ask(&format!("/api/transcript?session={id}&since=0")))
            .map(|text| String::from_utf8_lossy(&text).into_owned() + "\n")
            .collect()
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
    /// As in a crash: it is not asked.
    fn lose_the_host(&mut self) {
        let mut child = self.child.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }
    /// The holder of the tab and the program it started.
    fn pids(&self, id: &str) -> [u32; 2] {
        let read = |name: &str| -> serde_json::Value {
            serde_json::from_slice(&fs::read(self.seat(id).join(name)).unwrap()).unwrap()
        };
        let pid = |of: &serde_json::Value| of["pid"].as_u64().unwrap() as u32;
        [pid(&read("result")["started"]), pid(&read("shell"))]
    }
    /// The starts that anything is recorded of: how to go on, a terminal's state.
    fn starts_recorded(&self) -> HashSet<String> {
        let there = fs::read_dir(self.dir.join("pty-supervisor/records"));
        let names = there.into_iter().flatten().flatten().map(|e| e.file_name().into_string().unwrap());
        names.map(|name| name.split('.').next().unwrap().to_owned()).collect()
    }
    fn recorded(&self) -> Vec<PathBuf> {
        let there = fs::read_dir(self.dir.join("pty-supervisor/records"));
        let there = there.into_iter().flatten().flatten().map(|e| e.path());
        there
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect()
    }
    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("log.txt")).unwrap()
    }
    /// A command of the product, on no terminal.
    fn run(&self, config: &std::path::Path, args: &[&str]) -> (String, i32) {
        let mut command = Command::new(layout::product_path(&self.dir.join("install"), Slot::A));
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
    }
    /// With the key that its lock was given out with.
    fn close_locked(&self, id: &str, lock: &serde_json::Value) {
        let close = |key: Option<&str>| {
            let (address, path) = (format!("127.0.0.1:{}", self.port), format!("/sessions/{id}/close"));
            local::request_with(&address, "POST", &path, TOKEN, key, None, Duration::from_secs(30)).unwrap().status
        };
        assert_eq!((close(None), close(lock["key"].as_str())), (409, 200));
    }
    fn nothing_is_left(&self) {
        let area = self.dir.join("pty-supervisor");
        let until = Instant::now() + Duration::from_secs(60);
        while area.exists() {
            if Instant::now() > until {
                let mut left = vec![];
                everything(&area, &mut left);
                let log = fs::read_to_string(self.dir.join("log.txt")).unwrap_or_default();
                panic!("something was left of the terminals: {left:#?}\n{log}");
            }
            thread::sleep(Duration::from_millis(50));
        }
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
        let mut head = vec![0x81];
        match u16::try_from(text.len()).unwrap() {
            short @ ..126 => head.push(0x80 | short as u8),
            long => {
                head.push(0x80 | 126);
                head.extend(long.to_be_bytes());
            }
        }
        // A mask of zeros is one too.
        head.extend([0; 4]);
        self.stream
            .write_all(&[&head, text.as_bytes()].concat())
            .unwrap();
    }
    fn shown(&self) -> String {
        let all = String::from_utf8_lossy(&self.shown.lock().unwrap()).into_owned();
        // (The state of the terminal has the screen once more.)
        match Self::state_in(&all) {
            Some((at, _)) => all[..at.start].to_owned() + &all[at.end..],
            None => all,
        }
    }
    fn state_in(all: &str) -> Option<(std::ops::Range<usize>, serde_json::Value)> {
        let start = all.find(r#"{"type":"terminal_state""#)?;
        let mut read = serde_json::Deserializer::from_str(&all[start..]).into_iter();
        let state = read.next()?.ok()?;
        Some((start..start + read.byte_offset(), state))
    }
    /// The state of the terminal it was sent. (A page that shows it says the
    /// same back.)
    fn terminal(&self, product: &Product) -> serde_json::Value {
        let mut state = None;
        product.wait("no state of the terminal", || {
            let all = String::from_utf8_lossy(&self.shown.lock().unwrap()).into_owned();
            state = Self::state_in(&all).map(|s| s.1);
            state.is_some()
        });
        state.unwrap()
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
        product.wait("no recovery record", || !product.recorded().is_empty());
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

/// What a profile sets wins over what bt itself was started with, and what it
/// takes away is not there (BT-011).
fn a_profile_settles(product: &Product) {
    let profile = r#"{"revision":0,"id":null,"name":"Own","unset":["BT_KEPT_GONE"],
        "env":[{"name":"BT_KEPT_TEST","value":"from-the-profile","mode":"private"}]}"#;
    product.json("POST", "/profiles", profile);
    let made = product.json("POST", "/api/sessions", r#"{"profile":"Own"}"#);
    let id = made["id"].as_str().unwrap().to_owned();
    product.wait("no shell", || !product.kept || product.begun(&id));
    let (line, says) = if cfg!(windows) {
        ("echo \"<$env:BT_KEPT_TEST|$env:BT_KEPT_GONE|$env:TERM|$env:BROWSER_TERMINAL_SESSION>\"", format!("<from-the-profile||xterm-256color|{id}>"))
    } else {
        ("echo \"<$BT_KEPT_TEST|$BT_KEPT_GONE|$TERM|$BROWSER_TERMINAL_SESSION>\"", format!("<from-the-profile||xterm-256color|{id}>"))
    };
    product.type_line(&id, line);
    product.wait(&says, || product.text(&id).contains(&says));
    let _ = product.call("DELETE", &format!("/sessions/{id}"), "");
    product.nothing_is_left();
}

#[test]
fn a_profile_settles_what_a_kept_tab_has() {
    a_profile_settles(&Product::new(true));
}

#[test]
fn a_profile_settles_what_a_tab_without_a_holder_has() {
    a_profile_settles(&Product::new(false));
}

#[test]
fn a_tab_is_the_same_with_its_terminal_kept() {
    lines(&Product::new(true));
}

#[test]
fn a_tab_without_a_holder_leaves_no_trace_of_one() {
    lines(&Product::new(false));
}

fn everything(dir: &std::path::Path, all: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        all.push(entry.path());
        everything(&entry.path(), all);
    }
}

fn end(pid: u32) {
    let done = if cfg!(windows) {
        Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .status()
    } else {
        Command::new("kill").args(["-9", &pid.to_string()]).status()
    };
    assert!(done.unwrap().success());
}

/// Lines `<first>` to `<last>`, with a pause after each.
fn count(first: u32, last: u32) -> String {
    if cfg!(windows) {
        format!("{first}..{last} | % {{ '<' + $_ + '>'; Start-Sleep -Milliseconds 10 }}")
    } else {
        format!(
            "i={first}; while [ $i -le {last} ]; do echo \"<$i>\"; i=$((i + 1)); sleep 0.01; done"
        )
    }
}

/// The host is killed, and killed again, while the program of a tab prints:
/// the next one goes on with the same program, and misses and repeats
/// nothing (BT-003 AC-73).
#[test]
fn the_next_host_goes_on_where_the_one_before_was_lost() {
    let mut product = Product::new(true);
    let id = product.open();
    let (set, get) = if cfg!(windows) {
        ("$mine = 'kept' + '-on'", "echo $mine")
    } else {
        ("mine=kept-$((1 + 1))-on", "echo $mine")
    };
    product.type_line(&id, set);
    let pids = product.pids(&id);
    product.wait("its lock is not kept", || {
        fs::read(product.seat(&id).join("lock")).is_ok_and(|lock| lock == b"null")
    });
    let mut last = 0;
    for loss in [true, true, false] {
        product.type_line(&id, &count(last + 1, last + 300));
        let half = format!("<{}>", last + 100);
        product.wait("nothing is printed", || product.text(&id).contains(&half));
        if loss {
            product.wait("no recovery record", || !product.recorded().is_empty());
            product.lose_the_host();
            thread::sleep(Duration::from_millis(500));
            product.start();
        }
        last += 300;
        let end = format!("<{last}>");
        product.wait("the rest did not come", || product.text(&id).contains(&end));
        let tab = product.session(&id).unwrap();
        assert_eq!((&tab["alive"], tab.get("held")), (&true.into(), None));
        assert_eq!(product.pids(&id), pids);
    }
    product.type_line(&id, get);
    let said = if cfg!(windows) {
        "kept-on"
    } else {
        "kept-2-on"
    };
    product.wait("it is another shell", || product.text(&id).contains(said));
    // All there is of the tab, in one piece.
    let mut page = Page::open(&product, &id);
    let end = format!("<{last}>");
    let state = page.terminal(&product);
    product.wait("the page shows nothing", || page.shown().contains(&end));
    let shown = page.shown();
    let wrong: Vec<_> = (1..=last)
        .filter(|n| shown.matches(&format!("<{n}>")).count() != 1)
        .collect();
    assert!(wrong.is_empty(), "missing or repeated: {wrong:?}");
    assert!(!shown.contains("session restored"), "{shown}");
    // It is asked for the terminal it shows, and types after that.
    let line = if cfg!(windows) {
        "echo ('ty' + 'ped')\r"
    } else {
        "echo ty$((1 + 1))ped\r"
    };
    let typed = serde_json::json!({"type": "input", "data": line});
    page.say(typed.clone());
    product.wait("typed before it was known", || {
        page.shown().contains(r#""code":"terminal_state""#)
    });
    page.say(state);
    page.say(typed);
    let said = if cfg!(windows) { "typed" } else { "ty2ped" };
    product.wait("nothing was typed", || page.shown().contains(said));
}

/// BT-001 FR-16: the version before this one can come back. If it would start
/// every shell a second time, or cannot be asked, no new terminal is kept.
/// What is kept already goes on.
#[cfg(unix)]
#[test]
fn new_terminals_are_kept_only_if_the_version_before_waits_for_them() {
    use std::os::unix::fs::PermissionsExt;
    let mut product = Product::new(true);
    let old = product.open();
    let told = |page: &Page| page.shown().contains("\"replay_bytes\"");
    let page = Page::open(&product, &old);
    product.wait("no hello", || told(&page));
    assert!(page.shown().contains("\"keeps\":true"), "{}", page.shown());
    let pids = product.pids(&old);
    let install = product.dir.join("install");
    let before = layout::product_path(&install, Slot::B);
    fs::create_dir_all(before.parent().unwrap()).unwrap();
    selection::write(&install, &Selection::new(Slot::A, Some(Slot::B)).unwrap()).unwrap();
    let report = "probe=ok\\nproduct_version=0.5.6\\nlaunched=direct\\nlauncher_version=\\nlauncher_entry=\\nlaunch_id=\\nslot=\\nreason=\\n";
    let answers = [
        (format!("printf '{report}' > \"$2\""), false),
        ("exit 2".to_owned(), false),
        (
            format!("printf '{report}kept_terminals=waits\\n' > \"$2\""),
            true,
        ),
    ];
    for (answer, kept) in answers {
        fs::write(&before, format!("#!/bin/sh\n{answer}\n")).unwrap();
        fs::set_permissions(&before, fs::Permissions::from_mode(0o755)).unwrap();
        product.wait("no recovery record", || !product.recorded().is_empty());
        product.lose_the_host();
        product.start();
        let new = product.made();
        product.type_line(&new, "echo he''re");
        product.wait("no shell", || product.text(&new).contains("here"));
        // (Only now: the tab is answered before its shell has started.)
        assert_eq!(
            product.seat(&new).exists(),
            kept,
            "{answer}\n{}",
            product.log()
        );
        assert_eq!(product.pids(&old), pids);
        let page = Page::open(&product, &new);
        product.wait("no hello", || told(&page));
        assert_eq!(
            page.shown().contains("\"keeps\":true"),
            kept,
            "{}",
            page.shown()
        );
        product.call("DELETE", &format!("/sessions/{new}"), "");
        product.wait("its seat is still there", || !product.seat(&new).exists());
    }
    // (One that was closed right before the host was lost is back.)
    for tab in product.json("GET", "/sessions", "").as_array().unwrap() {
        let path = format!("/sessions/{}", tab["id"].as_str().unwrap());
        product.call("DELETE", &path, "");
    }
    product.nothing_is_left();
}

/// BT-005 FR-19, AC-13: after the host was lost, the next one says for how long
/// there was none, and which tabs went on.
#[test]
fn the_time_without_a_host_is_told() {
    let mut product = Product::new(true);
    let id = product.open();
    let told = |product: &Product| {
        let audit = fs::read_to_string(product.dir.join("audit.log")).unwrap_or_default();
        audit.matches("bt was not there from").count()
    };
    product.type_line(&id, "echo he''re");
    product.wait("no shell", || product.text(&id).contains("here"));
    product.wait("no recovery record", || !product.recorded().is_empty());
    assert_eq!(told(&product), 0);
    for n in 1..=2 {
        product.lose_the_host();
        thread::sleep(Duration::from_secs(2));
        product.start();
        product.wait("not told", || told(&product) == n);
        let page = Page::open(&product, &id);
        product.wait("no hello", || page.shown().contains("\"replay_bytes\""));
        let shown = page.shown();
        assert!(shown.contains("\"absence\":{\"from\":"), "{shown}");
    }
    let audit = fs::read_to_string(product.dir.join("audit.log")).unwrap();
    assert_eq!(
        audit
            .matches(&format!("({id}); ended meanwhile: none"))
            .count(),
        2,
        "{audit}"
    );
    product.call("DELETE", &format!("/sessions/{id}"), "");
    product.nothing_is_left();
}

/// The audit of #408, A: where no holder can be started a tab opens as it did
/// before there were any, also after a restart. What is kept already goes on,
/// and new ones are kept again as soon as that can be.
#[test]
fn a_tab_opens_also_where_nothing_can_keep_it() {
    let mut product = Product::new(true);
    let old = product.open();
    let pids = product.pids(&old);
    let holders = product.dir.join("install").join("holders");
    let digest = fs::read_dir(&holders).unwrap().next().unwrap().unwrap();
    let copy = digest.path();
    let aside = product.dir.join("aside");
    // (What runs already is not touched by it.)
    fs::rename(&copy, &aside).unwrap();
    fs::write(&copy, "in the way").unwrap();
    let mut own = vec![];
    for n in 0..2 {
        let new = product.made();
        product.type_line(&new, "echo he''re");
        product.wait("no shell", || product.text(&new).contains("here"));
        assert!(!product.seat(&new).exists(), "{}", product.log());
        // (Nobody waits for the save of a tab that is not kept.)
        product.wait("it is not saved", || {
            let index = fs::read_to_string(product.dir.join("sessions.index.json"));
            index.is_ok_and(|index| index.contains(&new))
        });
        own.push(new);
        if n == 0 {
            // (Only the opening of a tab that is kept waits for the save.)
            let index = product.dir.join("sessions.index.json");
            product.wait("it is not saved", || {
                let saved = fs::read_to_string(&index);
                saved.is_ok_and(|saved| own.iter().all(|id: &String| saved.contains(id)))
            });
            product.wait("no recovery record", || !product.recorded().is_empty());
            product.lose_the_host();
            product.start();
        }
    }
    for id in &own {
        assert!(product.session(id).unwrap()["alive"].as_bool().unwrap());
    }
    assert_eq!(product.pids(&old), pids);
    assert!(product.log().contains("nothing can keep it"));
    fs::remove_file(&copy).unwrap();
    fs::rename(&aside, &copy).unwrap();
    let kept = product.open();
    assert!(product.seat(&kept).exists());
    for id in own.iter().chain([&old, &kept]) {
        product.call("DELETE", &format!("/sessions/{id}"), "");
    }
    product.nothing_is_left();
}

/// A tab whose opening was answered is there after a crash at that very
/// moment (BT-003 AC-79).
#[test]
fn a_tab_that_was_just_opened_is_there_after_a_crash() {
    let mut product = Product::new(true);
    let mut ids = vec![];
    for page in [false, true, false] {
        if page {
            let shown = Page::open(&product, "new");
            product.wait("no hello", || shown.shown().contains("replay_bytes"));
        } else {
            ids.push(product.made());
        }
        product.lose_the_host();
        product.start();
        let all = product.json("GET", "/sessions", "");
        let all = all.as_array().unwrap();
        for id in &ids {
            assert!(all.iter().any(|tab| tab["id"] == **id), "{id}: {all:?}");
        }
        if page {
            assert_eq!(all.len(), ids.len() + 1);
            ids = all
                .iter()
                .map(|t| t["id"].as_str().unwrap().into())
                .collect();
        }
    }
}

/// What ended while no host was there is over, with its last output.
#[test]
fn a_program_that_ended_meanwhile_leaves_a_past_session() {
    let mut product = Product::new(true);
    let id = product.open();
    let line = if cfg!(windows) {
        "Start-Sleep 3; echo ('last' + '-words'); exit"
    } else {
        "sleep 2; echo last-w$((1 + 1))rds; exit"
    };
    product.wait("no recovery record", || !product.recorded().is_empty());
    product.type_line(&id, line);
    thread::sleep(Duration::from_millis(500));
    product.lose_the_host();
    thread::sleep(Duration::from_secs(4));
    product.start();
    product.wait("the tab is still open", || product.session(&id).is_none());
    let past = product.json("GET", "/past-sessions", "").to_string();
    assert!(past.contains(&id), "{past}");
    let path = format!("/past-sessions/{id}/preview");
    let (_, preview) = product.call("GET", &path, "").unwrap();
    let words = if cfg!(windows) {
        "last-words"
    } else {
        "last-w2rds"
    };
    assert!(String::from_utf8_lossy(&preview).contains(words));
    product.nothing_is_left();
}

/// The holder is lost too, and its program with it: a new shell, as ever.
#[test]
fn a_tab_whose_holder_is_gone_gets_a_new_shell() {
    let mut product = Product::new(true);
    let id = product.open();
    product.wait("no recovery record", || !product.recorded().is_empty());
    let pids = product.pids(&id);
    product.lose_the_host();
    end(pids[0]);
    thread::sleep(Duration::from_secs(1));
    product.start();
    assert_eq!(product.session(&id).unwrap()["alive"], true);
    let line = if cfg!(windows) {
        "echo ('new' + '-shell')"
    } else {
        "echo new-s$((1 + 1))"
    };
    product.type_line(&id, line);
    let said = if cfg!(windows) { "new-shell" } else { "new-s2" };
    product.wait("no shell", || product.text(&id).contains(said));
    assert_ne!(product.pids(&id)[1], pids[1]);
}

/// The login ends: its tabs' programs end with it although the host tells
/// nobody, the host does not take that for closed tabs, and the next login has
/// the tabs with new shells (BT-005 FR-22).
#[test]
fn a_login_that_ends_takes_the_programs_along_and_not_the_tabs() {
    let shell = if cfg!(windows) { "powershell.exe" } else { "/bin/sh" };
    let mut product = Product::set_up(true, shell);
    product.watch = true;
    product.start();
    let ids = [product.open(), product.open()];
    let pids = ids.each_ref().map(|id| product.pids(id));
    product.wait("no recovery record", || product.recorded().len() == 2);
    // Nor does what one of them has started stay.
    #[cfg(unix)]
    let child: u32 = {
        product.type_line(&ids[0], STAYS);
        let mut child = None;
        product.wait("nothing was started", || {
            let text = product.text(&ids[0]);
            child = text.split("child-").skip(1).find_map(|t| t.split('-').next()?.parse().ok());
            child.is_some()
        });
        child.unwrap()
    };
    let login = |id: &str| {
        let startup = fs::read(product.seat(id).join("startup")).unwrap();
        serde_json::from_slice::<serde_json::Value>(&startup).unwrap()["login"].clone()
    };
    assert!(login(&ids[0])["session"].is_u64(), "{}", login(&ids[0]));
    assert_eq!(login(&ids[0]), login(&ids[1]));
    let ends = product.dir.join("login-ends");
    fs::write(&ends, b"").unwrap();
    for id in &ids {
        let note = product.seat(id).join("login-end");
        product.wait("its login did not end", || {
            fs::read_to_string(&note).is_ok_and(|note| note.contains(r#""reaped":true"#))
        });
    }
    // Both programs are gone, and the host was not told.
    thread::sleep(Duration::from_secs(1));
    #[cfg(unix)]
    assert!(!runs(child));
    for (id, [holder, program]) in ids.iter().zip(pids) {
        assert!(runs(holder) && !runs(program), "{holder} {program}");
        assert_eq!(product.session(id).unwrap()["alive"], true);
    }
    product.lose_the_host();
    product.wait("a holder stays", || !pids.iter().any(|[holder, _]| runs(*holder)));
    fs::remove_file(&ends).unwrap();
    product.start();
    for (id, before) in ids.iter().zip(pids) {
        let tab = product.session(id).unwrap();
        assert_eq!((&tab["alive"], tab.get("held")), (&true.into(), None));
        product.wait("no shell", || product.begun(id));
        assert_ne!(product.pids(id), before);
        let said = format!("terminal {id}: ended with its login (sign-out)");
        assert!(product.log().contains(&said), "{}", product.log());
    }
    let past = product.json("GET", "/past-sessions", "").to_string();
    assert!(!ids.iter().any(|id| past.contains(id)), "{past}");
}

/// A user who logs out and in again at once is back before the system has
/// ended the login before: bt waits for that, and takes no tab over whose
/// program ends a moment later with nobody to tell it (BT-005 FR-22). Of any
/// other login it waits for nothing.
#[cfg(not(windows))]
#[test]
fn a_login_that_comes_at_once_waits_for_the_end_of_the_one_before() {
    const SAYS: &str = "terminals of the login before this one are still ending";
    let mut product = Product::set_up(true, "/bin/sh");
    product.watch = true;
    product.start();
    let ids = [product.open(), product.open()];
    let pids = ids.each_ref().map(|id| product.pids(id));
    product.wait("no recovery record", || product.recorded().len() == 2);
    // The holders belong to another login than the bt that comes.
    let belongs = |product: &Product, change: &dyn Fn(&mut serde_json::Value)| {
        for id in &ids {
            let file = product.seat(id).join("startup");
            let mut startup = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            change(&mut startup);
            fs::write(&file, startup.to_string()).unwrap();
        }
    };
    let own = |startup: &mut serde_json::Value| startup["login"]["owner"].clone();
    let owner = own(&mut serde_json::from_slice(&fs::read(product.seat(&ids[0]).join("startup")).unwrap()).unwrap());
    // Another user's: nothing of that ends.
    product.lose_the_host();
    belongs(&product, &|startup| {
        let session = startup["login"]["session"].as_u64().unwrap();
        startup["login"] = serde_json::json!({ "session": session - 1, "owner": "nobody" });
    });
    product.start();
    assert_eq!(ids.each_ref().map(|id| product.pids(id)), pids);
    assert!(!product.log().contains(SAYS), "{}", product.log());
    // The one before, of the same user.
    product.lose_the_host();
    belongs(&product, &|startup| startup["login"]["owner"] = owner.clone());
    let births = ids.each_ref().map(|id| {
        let intent = fs::read(product.seat(id).join("intent")).unwrap();
        let intent: serde_json::Value = serde_json::from_slice(&intent).unwrap();
        intent["birth"].as_str().unwrap().to_owned()
    });
    let (log, ends) = (product.dir.join("log.txt"), product.dir.join("login-ends"));
    let system = thread::spawn(move || {
        // (Without the wait nobody says that: the login ends all the same.)
        let until = Instant::now() + Duration::from_secs(45);
        while Instant::now() < until && !fs::read_to_string(&log).is_ok_and(|log| log.contains(SAYS)) {
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_secs(1));
        // Not for those that come next. (Whole at once: they look at it.)
        fs::write(ends.with_extension("new"), births.join(" ")).unwrap();
        fs::rename(ends.with_extension("new"), ends).unwrap();
    });
    product.start();
    system.join().unwrap();
    product.wait("the former ones go on", || !pids.iter().any(|[holder, _]| runs(*holder)));
    for (id, before) in ids.iter().zip(pids) {
        product.wait("no shell", || product.begun(id));
        assert_eq!(product.session(id).unwrap()["alive"], true);
        assert_ne!(product.pids(id), before);
        let said = format!("terminal {id}: ended with its login (sign-out)");
        assert!(product.log().contains(&said), "{}", product.log());
    }
    let past = product.json("GET", "/past-sessions", "").to_string();
    assert!(!ids.iter().any(|id| past.contains(id)), "{past}");
    assert!(product.log().contains(SAYS), "{}", product.log());
}
fn runs(pid: u32) -> bool {
    if cfg!(windows) {
        let filter = format!("PID eq {pid}");
        let found = Command::new("tasklist").args(["/NH", "/FO", "CSV", "/FI", &filter]).output();
        String::from_utf8_lossy(&found.unwrap().stdout).contains(&format!("\"{pid}\""))
    } else {
        let found = Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output();
        let state = String::from_utf8_lossy(&found.unwrap().stdout).trim().to_owned();
        !state.is_empty() && !state.starts_with('Z')
    }
}

/// A program that a hang-up doesn't end, and its process id. (No `$!`: the
/// shell of a Mac, bash 3.2, takes `!-` in a typed line for its history.)
#[cfg(unix)]
const STAYS: &str = "sh -c 'trap \"\" HUP; echo child-$$-; exec sleep 300' &";

/// The holder is lost, but something that its program had started runs on:
/// nothing is started beside that, until it is gone (BT-003 FR-86).
#[cfg(unix)]
#[test]
fn a_tab_waits_while_something_of_it_still_runs() {
    let mut product = Product::new(true);
    let id = product.open();
    product.type_line(&id, STAYS);
    let mut child = 0;
    product.wait("no child", || {
        let text = product.text(&id);
        let mut found = text.split("child-").skip(1);
        let number = found.find_map(|t| t.split('-').next()?.parse().ok());
        child = number.unwrap_or(0);
        child != 0
    });
    product.wait("no recovery record", || !product.recorded().is_empty());
    product.lose_the_host();
    end(product.pids(&id)[0]);
    thread::sleep(Duration::from_secs(1));
    for _ in 0..2 {
        product.start();
        let tab = product.session(&id).unwrap();
        assert_eq!(tab["alive"], false, "{tab}");
        let why = tab["held"].as_str().unwrap();
        assert!(why.contains("still run"), "{why}");
        // It cannot be closed either: that would say that all is over.
        product.call("DELETE", &format!("/sessions/{id}"), "");
        assert!(product.session(&id).is_some());
        product.lose_the_host();
    }
    end(child);
    product.start();
    let tab = product.session(&id).unwrap();
    assert_eq!((&tab["alive"], tab.get("held")), (&true.into(), None));
}

/// Without a record that fits, nothing says where its output belongs. Its
/// program is not touched, and closing the tab ends it.
#[test]
fn a_tab_with_a_damaged_record_is_held_and_can_be_closed() {
    let mut product = Product::new(true);
    let id = product.open();
    product.wait("no recovery record", || !product.recorded().is_empty());
    let pids = product.pids(&id);
    product.lose_the_host();
    for record in product.recorded() {
        fs::write(record, b"{}").unwrap();
    }
    // Somebody looked at all that with the Finder.
    let seat = product.seat(&id);
    let state = seat.parent().unwrap();
    for place in [&seat, state, &state.join("records")] {
        fs::write(place.join(".DS_Store"), b"").unwrap();
    }
    product.start();
    fs::write(seat.join(".DS_Store"), b"").unwrap();
    let tab = product.session(&id).unwrap();
    assert_eq!(tab["alive"], false);
    assert!(tab["held"].is_string(), "{tab}");
    assert!(product.log().contains("is held"));
    assert_eq!(product.pids(&id), pids);
    // Another tab is as ever.
    let other = product.open();
    assert_eq!(product.session(&other).unwrap()["alive"], true);
    // This host was there, also for the tab that it only holds: it is not
    // taken for a time without one (BT-005 FR-19).
    product.wait("no recovery record", || {
        product.recorded().iter().any(|f| fs::read(f).unwrap() != b"{}")
    });
    thread::sleep(Duration::from_secs(3));
    let lost = chrono::Utc::now().timestamp_millis();
    product.lose_the_host();
    product.start();
    let page = Page::open(&product, &other);
    product.wait("no hello", || page.shown().contains("\"replay_bytes\""));
    let shown = page.shown();
    let from = shown.split("\"absence\":{\"from\":").nth(1).unwrap();
    let from: i64 = from.split(',').next().unwrap().parse().unwrap();
    assert!(from >= lost - 1000, "{from} {lost}");
    let audit = fs::read_to_string(product.dir.join("audit.log")).unwrap();
    let told = audit.lines().filter(|l| l.contains("bt was not there from"));
    let last = told.last().unwrap();
    assert!(last.contains(&other) && !last.contains(&id), "{last}");
    drop(page);
    assert!(product.session(&id).unwrap()["held"].is_string());
    assert_eq!(product.pids(&id), pids);
    let (status, _) = product
        .call("DELETE", &format!("/sessions/{id}"), "")
        .unwrap();
    assert_eq!(status / 100, 2);
    product.wait("it is still there", || !product.seat(&id).exists());
    assert!(product.session(&id).is_none());
    product.call("DELETE", &format!("/sessions/{other}"), "");
    product.nothing_is_left();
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
    // (Where that takes long, the answer comes first.)
    product.wait("no new shell", || {
        let after = fs::read(product.seat(&id).join("intent"));
        after.is_ok_and(|after| after != before)
    });
    assert_eq!(product.session(&id).unwrap()["alive"], true);
    // (Only what it prints: behind a long prompt the typed line is broken.)
    product.type_line(&id, LAST_WORDS);
    product.wait("no shell", || product.text(&id).contains("last-words"));
    product.wait("no recovery record", || product.recorded().len() == 1);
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

/// BT-003 FR-90, AC-83: a tab that is closed, and one that is open when bt is
/// quit. What was started in them is gone with them, wherever it had gone.
#[cfg(unix)]
#[test]
fn nothing_that_was_started_in_a_tab_outlives_it() {
    let mut product = Product::new(true);
    let tabs = [product.open(), product.open()];
    let mut all = vec![];
    for id in &tabs {
        product.type_line(id, STAYS);
        product.type_line(
            id,
            "perl -MPOSIX -e 'POSIX::setsid(); $SIG{HUP}=\"IGNORE\"; $|=1; print \"child-$$-\"; sleep 300' &",
        );
        let mut pids: Vec<u32> = vec![];
        product.wait("no children", || {
            let text = product.text(id);
            let found = text.split("child-").skip(1);
            // (What was typed has no number there.)
            pids = found
                .filter_map(|t| t.split('-').next()?.parse().ok())
                .collect();
            pids.len() == 2
        });
        all.push(pids);
    }
    let runs = |pid: &u32| browser_terminal::update::process::created_at(*pid).is_some();
    assert!(all.iter().flatten().all(runs));
    product.call("DELETE", &format!("/sessions/{}", tabs[0]), "");
    product.wait("its seat is still there", || {
        !product.seat(&tabs[0]).exists()
    });
    assert!(!all[0].iter().any(runs), "{all:?}");
    assert!(all[1].iter().all(runs), "the other tab lost something");
    product.quit();
    assert!(!all[1].iter().any(runs), "{all:?}");
    assert!(!product.seat(&tabs[1]).exists());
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
    // (What was typed is not what is looked for: whether a shell shows a line
    // that came before its first prompt differs.)
    let say = if cfg!(windows) { "echo ('here' + '-2')" } else { "echo here-$((1 + 1))" };
    product.type_line(&id, say);
    product.wait("no shell", || product.text(&id).contains("here-2"));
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
    product.wait("its record is still there", || product.recorded().len() <= 1);
    product.type_line(&other, say);
    product.wait("the other tab", || product.text(&other).contains("here-2"));
    #[cfg(unix)]
    {
        let since = Instant::now();
        product.quit();
        assert!(since.elapsed() < Duration::from_secs(8), "{since:?}");
        assert!(!product.dir.join("pty-supervisor").exists());
    }
}

/// The third audit of #387: the stop does not wait for a program that nobody
/// can end any more, and the next host looks after it.
#[cfg(unix)]
#[test]
fn a_program_that_outlives_its_holder_does_not_hold_the_stop_up() {
    let mut product = Product::new(true);
    let id = product.open();
    product.type_line(&id, STAYS);
    let mut child = 0;
    product.wait("no child", || {
        let text = product.text(&id);
        let mut found = text.split("child-").skip(1);
        let number = found.find_map(|t| t.split('-').next()?.parse().ok());
        child = number.unwrap_or(0);
        child != 0
    });
    signal(product.holder(&id), "-KILL");
    product.wait("the tab is still open", || product.session(&id).is_none());
    let since = Instant::now();
    product.quit();
    assert!(since.elapsed() < Duration::from_secs(8), "{since:?}");
    assert!(product.seat(&id).exists());
    end(child);
    product.start();
    product.nothing_is_left();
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
    // Nobody can hand it over yet: no restart, and nothing is changed.
    let (code, said) = product.call("POST", "/restart", "{}").unwrap();
    let said = String::from_utf8_lossy(&said).into_owned();
    assert!(code == 409 && said.contains(&id) && said.contains("being started just now"), "{code} {said}");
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
    // (Stopped before it had its order, it was ended, and the tab got a shell
    // of bt's own, which is gone with it.)
    let waits = browser_terminal::update::process::created_at(holder as u32).is_some();
    assert_eq!(product.seat(&id).exists(), waits);
    if waits {
        signal(holder, "-CONT");
    }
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
    let config = product.dir.join("config.toml");
    let (one, other) = (product.open(), product.open());
    // (One that nobody used is no past session.)
    product.type_line(&other, "echo used");
    let pid = product.child.as_ref().unwrap().id();
    let (all, code) = product.run(&config, &["supervisor", "list"]);
    assert!(code == 0 && all.contains(&one) && all.contains(&other), "{all}");
    assert_eq!(all.matches(&format!("the server has it (PID {pid})")).count(), 2, "{all}");

    // A session of another folder whose own server is gone, and whose config
    // names this server: it is not this server's to end.
    let mut elsewhere = Product::new(true);
    let away = elsewhere.open();
    elsewhere.lose_the_host();
    let own = fs::read_to_string(elsewhere.dir.join("config.toml")).unwrap();
    let config_there = elsewhere.dir.join("mixed.toml");
    fs::write(&config_there, own.replace(&format!("port = {}", elsewhere.port), &format!("port = {}", product.port))).unwrap();
    let (all, code) = product.run(&config_there, &["supervisor", "stop", &away]);
    assert!(code == 1 && all.contains(&format!("(PID {pid}) does not have this session")), "{all}");
    elsewhere.start();
    assert_eq!(elsewhere.session(&away).unwrap()["alive"], true);

    // The server's own refusals: a lock, and a quit that is not asked there.
    let lock = product.json("POST", &format!("/api/sessions/{one}/lock"), r#"{"owner":"agent-7"}"#);
    let (all, code) = product.run(&config, &["supervisor", "stop", &one]);
    assert!(code == 1 && all.contains("no operation key was given on a terminal"), "{all}");
    let (all, code) = product.run(&config, &["supervisor", "quit"]);
    assert!(code == 1 && all.contains(&format!("the server runs (PID {pid})")), "{all}");
    assert!(product.session(&one).is_some() && lock["key"].is_string());

    let (all, code) = product.run(&config, &["supervisor", "stop", &other]);
    assert!(code == 0 && all.contains("the server closed its tab"), "{all}");
    assert!(product.session(&other).is_none() && product.session(&one).is_some());
    // (Its folder goes a moment after its holder.)
    product.wait("its place was not cleared", || !product.seat(&other).exists());
    assert!(product.json("GET", "/past-sessions", "").to_string().contains(&other));

    // With its key, or nothing of it could be cleaned up here.
    product.close_locked(&one, &lock);
    product.nothing_is_left();
}

/// A line of which only the output reads "last-words".
const LAST_WORDS: &str = if cfg!(windows) { "echo ('last' + '-words')" } else { "echo last''-words" };

/// BT-006 AC-33, BT-010 AC-13: what was ended without a server is found as
/// that by the next one, and what was not goes on.
#[test]
fn what_an_operator_ended_without_a_server_is_known_to_the_next() {
    let mut product = Product::new(true);
    let config = product.dir.join("config.toml");
    let [one, locked, other] = [product.open(), product.open(), product.open()];
    product.type_line(&one, LAST_WORDS);
    product.wait("no output", || product.text(&one).contains("last-words"));
    let lock = product.json("POST", &format!("/api/sessions/{locked}/lock"), r#"{"owner":"agent-7"}"#);
    product.wait("no lock beside it", || fs::read(product.seat(&locked).join("lock")).is_ok_and(|lock| lock != b"null"));
    product.wait("no recovery records", || product.recorded().len() == 3);
    thread::sleep(Duration::from_secs(2));
    let before = [&locked, &other].map(|id| product.pids(id));
    product.lose_the_host();
    let (all, code) = product.run(&config, &["supervisor", "stop", &one]);
    assert!(code == 0 && all.contains("has ended"), "{all}");
    let (all, code) = product.run(&config, &["supervisor", "stop", &locked]);
    assert!(code == 1 && all.contains("is locked"), "{all}");
    product.start();
    product.wait("it is still open", || product.session(&one).is_none());
    assert!(product.json("GET", "/past-sessions", "").to_string().contains(&one));
    // (The server goes on clearing away after that.)
    product.wait("it was not cleared away", || {
        let mut there = fs::read_dir(&product.dir).unwrap().flatten();
        !product.seat(&one).exists() && !there.any(|e| e.file_name().to_string_lossy().contains("release"))
    });
    // (Its recovery record, and what its screen showed: BT-003 FR-87.)
    product.wait("its records were not cleared away", || product.starts_recorded().len() == 2);
    assert_eq!([&locked, &other].map(|id| product.pids(id)), before);

    // All of them: their tabs are open tabs with a new program, and the
    // lock is still there.
    product.lose_the_host();
    let program = layout::product_path(&product.dir.join("install"), Slot::A);
    let args = ["supervisor", "quit", "--config", config.to_str().unwrap()].map(String::from);
    let shown = terminal::on_a_terminal(&product.dir, program.to_str().unwrap(), args.into(), "Type QUIT to confirm:", Some("QUIT"));
    assert!(shown.contains("ended: 2"), "{shown}");
    let mut left = vec![];
    everything(&product.dir.join("pty-supervisor"), &mut left);
    assert!(left.is_empty() && !product.dir.join("pty-supervisor").exists(), "{left:?}");
    product.start();
    for id in [&locked, &other] {
        assert_eq!(product.session(id).unwrap()["alive"], true);
        // (The server answers before the shells are there.)
        product.wait("no new program", || product.begun(id));
        assert!(!before.contains(&product.pids(id)));
    }
    assert!(product.session(&locked).unwrap()["lock"].is_object());
    product.close_locked(&locked, &lock);
}

/// BT-003 FR-86, BT-005 FR-21: a quit without a server leaves an end that
/// nobody has seen to the next one, and finds out by itself what is gone.
#[test]
fn a_quit_without_a_server_hides_no_end_and_holds_nothing_up() {
    let mut product = Product::new(true);
    let config = product.dir.join("config.toml");
    let [ended, lost, other] = [product.open(), product.open(), product.open()];
    product.type_line(&ended, LAST_WORDS);
    product.wait("no output", || product.text(&ended).contains("last-words"));
    product.wait("no recovery records", || product.recorded().len() == 3);
    thread::sleep(Duration::from_secs(2));
    product.lose_the_host();
    let (all, code) = product.run(&config, &["supervisor", "stop", &ended]);
    assert_eq!(code, 0, "{all}");
    // (Its shell ends with its terminal.)
    end(product.pids(&lost)[0]);
    thread::sleep(Duration::from_secs(1));
    product.wait("it still runs", || {
        product.run(&config, &["supervisor", "list"]).0.contains("its holder is gone")
    });
    let program = layout::product_path(&product.dir.join("install"), Slot::A);
    let args = ["supervisor", "quit", "--config", config.to_str().unwrap()].map(String::from);
    let shown = terminal::on_a_terminal(&product.dir, program.to_str().unwrap(), args.into(), "Type QUIT to confirm:", Some("QUIT"));
    assert!(shown.contains("2 will be ended") && shown.contains("ended: 2") && !shown.contains("NOT confirmed"), "{shown}");
    assert!(!product.dir.join("pty-supervisor/quit").exists());
    assert_eq!(product.starts_recorded().len(), 1); // (of the one that had ended)
    // Once more: there is nothing to do, and the end is still there.
    let (all, code) = product.run(&config, &["supervisor", "quit"]);
    assert!(code == 0 && all.contains("nothing had to be ended"), "{all}");
    product.start();
    product.wait("it is open", || product.session(&ended).is_none());
    assert!(product.json("GET", "/past-sessions", "").to_string().contains(&ended));
    for id in [&lost, &other] {
        assert_eq!(product.session(id).unwrap()["alive"], true);
    }
}

/// A program that outlives its holder is not one that has ended.
#[cfg(unix)]
#[test]
fn a_quit_does_not_take_a_program_without_its_holder_for_gone() {
    let mut product = Product::new(true);
    let config = product.dir.join("config.toml");
    let id = product.open();
    product.type_line(&id, "trap '' HUP; echo t$((1 + 1)); exec sleep 600");
    product.wait("no trap", || product.text(&id).contains("t2"));
    thread::sleep(Duration::from_secs(1));
    let [holder, program] = product.pids(&id);
    product.lose_the_host();
    end(holder);
    let program_file = layout::product_path(&product.dir.join("install"), Slot::A);
    let quit = || {
        let args = ["supervisor", "quit", "--config", config.to_str().unwrap()].map(String::from);
        terminal::on_a_terminal(&product.dir, program_file.to_str().unwrap(), args.into(), "Type QUIT to confirm:", Some("QUIT"))
    };
    let shown = quit();
    assert!(shown.contains("ended: 0") && shown.contains(&format!("NOT confirmed to have ended: {id}")), "{shown}");
    assert!(product.seat(&id).join("intent").is_file() && !product.dir.join("pty-supervisor/quit").exists());
    end(program); // (it was still there)
    let shown = quit();
    assert!(shown.contains("ended: 1") && !shown.contains("NOT confirmed to"), "{shown}");
    product.start();
    assert_eq!(product.session(&id).unwrap()["alive"], true);
}

/// The holder is lost while the host is there: the tab is over, and nothing
/// of it is left.
#[test]
fn a_holder_that_is_killed_ends_its_tab_only() {
    let product = Product::new(true);
    let (id, other) = (product.open(), product.open());
    end(product.pids(&id)[0]);
    product.wait("the tab is still open", || product.session(&id).is_none());
    product.wait("its place was not cleared", || !product.seat(&id).exists());
    assert_eq!(product.session(&other).unwrap()["alive"], true);
}

/// The audit of #396, R1: a note that cannot be read is no start that was
/// under way, however old it is. The program runs on, and gets no second one.
#[test]
fn a_seat_that_cannot_be_read_gets_no_second_program() {
    let mut product = Product::new(true);
    let id = product.open();
    product.wait("no recovery record", || !product.recorded().is_empty());
    let pids = product.pids(&id);
    product.lose_the_host();
    let seat = product.seat(&id);
    let result = fs::read(seat.join("result")).unwrap();
    fs::write(seat.join("result"), b"{").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(600);
    let intent = fs::File::options().write(true).open(seat.join("intent"));
    intent.unwrap().set_modified(old).unwrap();
    product.start();
    let tab = product.session(&id).unwrap();
    assert!(tab["alive"] == false && tab["held"].is_string(), "{tab}");
    product.lose_the_host();
    // It can be read again: the same program goes on.
    fs::write(seat.join("result"), result).unwrap();
    product.start();
    assert_eq!(product.session(&id).unwrap()["alive"], true);
    assert_eq!(product.pids(&id), pids);
}

/// R3: the server ended in the middle of a write in a seat's folder.
#[test]
fn a_write_that_was_cut_off_does_not_hold_a_tab() {
    let mut product = Product::new(true);
    let id = product.open();
    product.wait("no recovery record", || !product.recorded().is_empty());
    product.lose_the_host();
    // Of a tab that goes on, and of one that was about to get its shell.
    fs::write(product.seat(&id).join("lock.tmp.77"), b"half").unwrap();
    let other = product.dir.join("pty-supervisor").join("a1b2c3d4");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("intent.tmp.77"), b"half").unwrap();
    product.start();
    assert!(!other.exists());
    assert_eq!(product.session(&id).unwrap()["alive"], true);
    product.call("DELETE", &format!("/sessions/{id}"), "");
    product.nothing_is_left();
    let left = fs::read_dir(&product.dir).unwrap().flatten();
    let left = left.filter(|e| e.file_name().to_string_lossy().contains("release"));
    assert_eq!(left.count(), 0);
}

/// R2: a program that does not read what was typed keeps nobody waiting when
/// the server comes back.
#[cfg(unix)]
#[test]
fn a_program_that_does_not_read_holds_no_start_up() {
    let mut product = Product::new(true);
    let (id, other) = (product.open(), product.open());
    product.type_line(&id, "stty raw -echo; echo r$((1 + 1)); sleep 600");
    product.wait("no raw mode", || product.text(&id).contains("r2"));
    let line = "x".repeat(4000);
    for _ in 0..12 {
        product.type_line(&id, &line);
    }
    thread::sleep(Duration::from_secs(1));
    product.lose_the_host();
    let since = Instant::now();
    product.start();
    assert!(since.elapsed() < Duration::from_secs(8), "{since:?}");
    product.type_line(&other, "echo there-$((1 + 1))");
    product.wait("the other tab", || product.text(&other).contains("there-2"));
    product.call("DELETE", &format!("/sessions/{id}"), "");
    product.wait("it did not go", || !product.seat(&id).exists());
}
