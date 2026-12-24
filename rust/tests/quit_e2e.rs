//! BT-005 FR-21 (AC-14), Issue #383: the product is quit while holders keep
//! its tabs' terminals. Whatever happens on the way, no shell, no holder and
//! no folder of a terminal stays, and what was on the tabs is there again at
//! the next start. Only the comparison build can be told to keep them.
#![cfg(all(
    feature = "supervisor-lab",
    debug_assertions,
    any(windows, target_os = "macos")
))]
use browser_terminal::supervisor::shutdown::{self, Requests, Save, Standing, Word};
use browser_terminal::update::process::{created_at, ProcessId};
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
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const TOKEN: &str = "quit-e2e-0123456789abcdef0123456789abcdef";
/// The final save, the wait for the seats, and the rest of the way out.
const QUIT: Duration = Duration::from_secs(40);
/// A holder has seen that its host is gone, and has ended its terminal.
const RECLAIM: Duration = Duration::from_secs(30);
/// The debug build takes seconds to copy and check itself for each holder.
const START: Duration = Duration::from_secs(120);

struct Tab {
    id: String,
    shell: ProcessId,
    holder: ProcessId,
}
impl Tab {
    fn over(&self) -> bool {
        !self.shell.is_running() && !self.holder.is_running()
    }
}

struct Product {
    dir: PathBuf,
    port: u16,
    child: Option<Child>,
    /// Ended at the end of a test, however that comes.
    seen: Vec<ProcessId>,
}
impl Product {
    /// `die_at`: see [`Product::start`].
    fn new(die_at: &str) -> Self {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("bt quit {}", Uuid::new_v4()));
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
        let shell = if cfg!(windows) {
            "powershell.exe"
        } else {
            "/bin/sh"
        };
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
            seen: vec![],
        };
        product.start(die_at);
        product
    }
    /// `die_at`: where this run ends as if it had been killed.
    fn start(&mut self, die_at: &str) {
        assert!(self.child.is_none());
        fs::write(self.dir.join("picks"), "").unwrap();
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("log.txt"))
            .unwrap();
        self.child = Some(
            Command::new(layout::product_path(&self.dir.join("install"), Slot::A))
                .arg("--config")
                .arg(self.dir.join("config.toml"))
                .current_dir(&self.dir)
                .env("HOME", &self.dir)
                .env("USERPROFILE", &self.dir)
                .env("BT_NO_TRAY", "1")
                .env("BT_DEBUG_KEEP_TERMINALS", "1")
                .env("BT_DEBUG_TRAY_PICKS", self.dir.join("picks"))
                .env("BT_DEBUG_UPDATE_DIE_AT", die_at)
                .stdin(Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        self.wait("the product did not start", START, || {
            self.call("GET", "/sessions", "")
                .is_some_and(|(s, _)| s == 200)
        });
    }
    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("log.txt")).unwrap_or_default()
    }
    fn wait(&self, what: &str, within: Duration, mut done: impl FnMut() -> bool) {
        let until = Instant::now() + within;
        while !done() {
            assert!(Instant::now() < until, "{what}\n{}", self.log());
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
    fn text(&self, id: &str) -> String {
        let path = format!("/api/transcript?session={id}&since=0");
        self.json("GET", &path, "").to_string()
    }
    fn type_line(&self, id: &str, line: &str) {
        let all = self.json("GET", "/sessions", "");
        let all = all.as_array().unwrap();
        let name = &all.iter().find(|s| s["id"] == id).unwrap()["name"];
        let body = serde_json::json!({
            "session": id, "expected_session": id, "expected_name": name, "command": line,
        });
        self.json("POST", "/api/exec", &body.to_string());
    }
    /// A tab whose shell has answered, and its two processes.
    fn open(&mut self) -> Tab {
        let made = self.json("POST", "/api/sessions", "{}");
        let id = made["id"].as_str().unwrap().to_owned();
        self.type_line(
            &id,
            if cfg!(windows) {
                "echo ('shell:' + $PID + ':')"
            } else {
                "echo shell:$$:"
            },
        );
        let mut pid = None;
        self.wait("the shell did not answer", RECLAIM, || {
            // (What was typed is there as well, without a number.)
            pid = self
                .text(&id)
                .split("shell:")
                .find_map(|t| t.split_once(':')?.0.parse::<u32>().ok());
            pid.is_some()
        });
        let pid = pid.unwrap();
        let shell = ProcessId {
            pid,
            created: created_at(pid).unwrap(),
        };
        let started = fs::read(self.area().join(&id).join("startup")).unwrap();
        let started: serde_json::Value = serde_json::from_slice(&started).unwrap();
        let holder: ProcessId = serde_json::from_value(started["process"].clone()).unwrap();
        assert!(shell.is_running() && holder.is_running());
        self.seen.extend([shell, holder]);
        Tab { id, shell, holder }
    }
    /// The words are only on the tab's screen when the quit begins, or on
    /// their way there.
    fn print(&self, tab: &Tab, word: &str) {
        let (one, two) = word.split_at(3);
        self.type_line(
            &tab.id,
            &if cfg!(windows) {
                format!("echo ('{one}' + '{two}')")
            } else {
                format!("echo {one}''{two}")
            },
        );
        self.wait(word, RECLAIM, || self.text(&tab.id).contains(word));
    }
    fn area(&self) -> PathBuf {
        self.dir.join("pty-supervisor")
    }
    fn pick(&self, item: &str) {
        let mut picks = fs::OpenOptions::new()
            .append(true)
            .open(self.dir.join("picks"))
            .unwrap();
        writeln!(picks, "{item}").unwrap();
    }
    fn ended(&mut self) -> (i32, Duration) {
        let from = Instant::now();
        let mut child = self.child.take().unwrap();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return (status.code().unwrap_or(-1), from.elapsed());
            }
            if from.elapsed() > QUIT {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the product did not end\n{}", self.log());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    fn nothing_is_left(&self, tabs: &[Tab]) {
        for tab in tabs {
            assert!(!tab.shell.is_running(), "a shell stayed\n{}", self.log());
            assert!(!tab.holder.is_running(), "a holder stayed\n{}", self.log());
        }
        assert!(!self.area().exists(), "{:?}\n{}", self.files(), self.log());
    }
    fn files(&self) -> Vec<PathBuf> {
        let mut all = vec![];
        let mut look = vec![self.area()];
        while let Some(dir) = look.pop() {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    look.push(path.clone());
                }
                all.push(path);
            }
        }
        all
    }
    /// After the next start each tab is there with its words, and works.
    fn is_back(&self, tabs: &[Tab], word: &str) {
        for tab in tabs {
            self.wait("the words of a tab are lost", RECLAIM, || {
                self.call("GET", "/sessions", "").is_some_and(|(_, b)| {
                    String::from_utf8_lossy(&b).contains(&tab.id)
                }) && self.text(&tab.id).contains(word)
            });
            self.print(tab, "after-it");
        }
    }
    fn requests(&self) -> Vec<Standing> {
        let Requests { readable, unreadable } = shutdown::requests(&self.dir).unwrap();
        assert!(unreadable.is_empty());
        readable
            .iter()
            .map(|r| shutdown::standing(&self.dir, r))
            .collect()
    }
    fn quit(&mut self) -> Duration {
        self.pick("quit");
        let (code, took) = self.ended();
        assert_eq!(code, 0, "{}", self.log());
        took
    }
    /// What it says.
    fn next_start(&mut self) -> String {
        let before = self.log().len();
        self.start("");
        self.log()[before..].to_owned()
    }
    fn kill(&mut self) {
        let mut child = self.child.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }
    /// The holder cannot write its last word: the place of the new file is
    /// taken, as a full disk would refuse it.
    fn jam(&self, tab: &Tab) -> PathBuf {
        let name = format!("finished.tmp.{}", tab.holder.pid);
        let jam = self.area().join(&tab.id).join(name);
        fs::create_dir_all(jam.join("taken")).unwrap();
        jam
    }
    /// Quit, for good: a test leaves nothing either.
    fn finish(mut self) {
        self.quit();
        assert!(!self.area().exists(), "{:?}\n{}", self.files(), self.log());
    }
}
impl Drop for Product {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // (Also those that a failed test never got to know.)
        for seat in fs::read_dir(self.area()).into_iter().flatten().flatten() {
            let startup = fs::read(seat.path().join("startup")).unwrap_or_default();
            let startup = serde_json::from_slice::<serde_json::Value>(&startup).unwrap_or_default();
            self.seen.extend(serde_json::from_value::<ProcessId>(startup["process"].clone()));
        }
        for process in &self.seen {
            #[cfg(unix)]
            signal(*process, "-CONT");
            process.kill();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn not_saved(tab: &Tab) -> String {
    format!("of the output of terminal {} were not saved", tab.id)
}

fn may_be_missing(tab: &Tab) -> String {
    let id = &tab.id;
    format!("the holder of terminal {id} was lost; its last output may be missing")
}

#[cfg(unix)]
fn signal(process: ProcessId, which: &str) {
    if process.is_running() {
        let sent = Command::new("/bin/kill")
            .args([which, &process.pid.to_string()])
            .status();
        assert!(sent.unwrap().success());
    }
}

#[test]
fn quitting_leaves_nothing_and_the_tabs_come_back() {
    let mut product = Product::new("");
    let tabs: Vec<_> = (0..3).map(|_| product.open()).collect();
    for tab in &tabs {
        product.print(tab, "last words");
    }
    product.quit();
    product.nothing_is_left(&tabs);
    product.start("");
    product.is_back(&tabs, "last words");
    product.finish();
}

/// "Stop server" in the tray keeps the process; Quit after it goes another
/// way out of it.
#[test]
fn quitting_while_the_server_is_stopped_leaves_nothing() {
    let mut product = Product::new("");
    let tabs = [product.open(), product.open()];
    for tab in &tabs {
        product.print(tab, "last words");
    }
    product.pick("stop");
    product.wait("the server did not stop", QUIT, || {
        product.log().contains("stopped; the tray stays")
    });
    product.nothing_is_left(&tabs);
    product.quit();
    product.nothing_is_left(&tabs);
    product.start("");
    product.is_back(&tabs, "last words");
    product.finish();
}

/// A shell that has just ended, one that is started again, and output that
/// is still coming: the save and the end of a terminal meet here.
#[test]
fn quitting_in_the_middle_of_things_leaves_nothing() {
    let mut product = Product::new("");
    let tabs: Vec<_> = (0..4).map(|_| product.open()).collect();
    for tab in &tabs {
        product.print(tab, "last words");
    }
    let many = if cfg!(windows) {
        "1..100000 | % { 'number ' + $_ }"
    } else {
        "i=0; while [ $i -lt 1000000 ]; do i=$((i+1)); echo number $i; done"
    };
    product.type_line(&tabs[0].id, many);
    product.type_line(&tabs[1].id, "exit");
    let closed = format!("/sessions/{}", tabs[2].id);
    assert_eq!(product.call("DELETE", &closed, "").unwrap().0 / 100, 2);
    product.quit();
    product.nothing_is_left(&tabs);
    product.start("");
    product.is_back(&tabs[3..], "last words");
    product.wait("the busy tab is lost", RECLAIM, || {
        product.text(&tabs[0].id).contains("number ")
    });
    product.finish();
}

/// The host is killed on its way out. The holders find the request, and
/// nobody else, and end by themselves.
fn killed(point: &str, saved: Word<Save>) {
    let mut product = Product::new(point);
    let tabs = [product.open(), product.open()];
    for tab in &tabs {
        product.print(tab, "last words");
    }
    // (The words are on disk by now, or only the holder has them.)
    product.pick("quit");
    let (code, _) = product.ended();
    assert_eq!(code, 97, "not reached\n{}", product.log());
    product.wait("a terminal stayed", RECLAIM, || tabs.iter().all(Tab::over));
    let standing = product.requests();
    assert_eq!(standing.len(), 1);
    assert_eq!(standing[0].saved, saved);
    assert_eq!(standing[0].seats.len(), tabs.len());
    // What the save did not get is not lost in silence: the next start has
    // it, or says so.
    let heard = product.next_start();
    assert_eq!(heard.contains("cut off before the tabs were saved"), saved == Word::None, "{heard}");
    for tab in &tabs {
        let there = product.text(&tab.id).contains("last words");
        assert!(there || heard.contains(&not_saved(tab)), "{heard}");
    }
    assert!(product.requests().is_empty());
    product.finish();
}

#[test]
fn a_host_that_is_killed_when_the_quit_is_on_record_leaves_no_terminal() {
    killed("quit:recorded", Word::None);
}

#[test]
fn a_host_that_is_killed_in_the_final_save_leaves_no_terminal() {
    killed("quit:saving", Word::None);
}

#[test]
fn a_host_that_is_killed_when_some_seats_are_gone_leaves_no_terminal() {
    killed("quit:some-reclaimed", Word::Is(Save::Done));
}

/// One holder does not answer. The others are gone, the wait is over in
/// time, the next start says which one was not confirmed; and once that
/// holder runs again it ends by itself.
#[cfg(unix)]
#[test]
fn a_holder_that_does_not_answer_keeps_nobody_waiting_and_is_not_forgotten() {
    let mut product = Product::new("");
    let mut tabs: Vec<_> = (0..3).map(|_| product.open()).collect();
    for tab in &tabs {
        product.print(tab, "last words");
    }
    let silent = tabs.remove(1);
    signal(silent.holder, "-STOP");
    let took = product.quit();
    assert!(took < Duration::from_secs(20), "{took:?}\n{}", product.log());
    assert!(tabs.iter().all(Tab::over), "{}", product.log());
    assert!(silent.holder.is_running());
    let standing = product.requests();
    assert_eq!(standing.len(), 1);
    assert_eq!(standing[0].saved, Word::Is(Save::Done));
    let open = standing[0].open();
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0].seat, silent.id);
    assert_eq!(standing[0].left, Word::Is([open[0].birth.to_string()].into()));
    // Its record stays for as long as it is not confirmed.
    let heard = product.next_start();
    assert!(heard.contains("restore deferred"), "{heard}");
    assert!(product.log().contains(&silent.id), "{}", product.log());
    assert_eq!(product.requests().len(), 1);
    signal(silent.holder, "-CONT");
    product.wait("the holder stayed", RECLAIM, || silent.over());
    product.quit();
    product.start("");
    product.is_back(&[silent], "last words");
    product.is_back(&tabs, "last words");
    product.finish();
}

/// The final save fails: that is on record and said at the next start, and
/// no terminal is kept for it.
#[test]
fn a_final_save_that_fails_is_said_at_the_next_start() {
    let mut product = Product::new("");
    let tabs = [product.open(), product.open()];
    // The place of the store's new file is taken.
    let new = product.dir.join("sessions.index.json.tmp");
    product.wait("the store was busy", RECLAIM, || {
        fs::create_dir_all(new.join("taken")).is_ok()
    });
    for tab in &tabs {
        product.print(tab, "last words");
    }
    product.quit();
    assert!(tabs.iter().all(Tab::over), "{}", product.log());
    let standing = product.requests();
    assert_eq!(standing.len(), 1);
    assert_eq!(standing[0].saved, Word::Is(Save::Failed));
    assert!(standing[0].open().is_empty(), "{standing:?}");
    fs::remove_dir_all(&new).unwrap();
    let heard = product.next_start();
    assert!(heard.contains("the tabs were not saved"), "{heard}");
    product.finish();
}

/// The host is killed, the shell goes on, and the next host cannot go on with
/// its tab: what only the holder has goes with the quit, and that is said.
#[test]
fn output_that_only_the_holder_has_is_not_lost_in_silence() {
    let mut product = Product::new("");
    let tab = product.open();
    let word = product.dir.join("go on");
    product.type_line(
        &tab.id,
        &if cfg!(windows) {
            "while (!(Test-Path 'go on')) { sleep -m 100 }; 'x' * 5000; ni done | out-null".to_owned()
        } else {
            "while [ ! -e 'go on' ]; do sleep 0.1; done; printf '%05000d' 0; : > done".to_owned()
        },
    );
    thread::sleep(Duration::from_secs(2)); // (what was typed is saved)
    product.kill();
    fs::write(&word, "").unwrap();
    product.wait("the shell did not go on", RECLAIM, || {
        product.dir.join("done").exists()
    });
    // Nobody can say any more where the tab's history and the output meet.
    let records = product.area().join("records");
    for record in fs::read_dir(records).unwrap().flatten() {
        fs::write(record.path(), "{}").unwrap();
    }
    product.start("");
    assert!(tab.holder.is_running() && tab.shell.is_running());
    product.quit();
    assert!(tab.over(), "{}", product.log());
    let heard = product.next_start();
    assert!(heard.contains(&not_saved(&tab)), "{heard}");
    // Once.
    product.quit();
    let heard = product.next_start();
    assert!(!heard.contains("the last quit"), "{heard}");
    product.finish();
}

/// A holder whose disk refuses its last word: nothing runs in it any more,
/// the others are gone, and once the word is there all is as after any quit.
fn jammed(die_at: &str) {
    let mut product = Product::new(die_at);
    let tabs = [product.open(), product.open()];
    for tab in &tabs {
        product.print(tab, "last words");
    }
    thread::sleep(Duration::from_secs(2)); // (that is saved)
    let jam = product.jam(&tabs[0]);
    product.pick("quit");
    let (_, took) = product.ended();
    assert!(took < Duration::from_secs(20), "{took:?}");
    product.wait("the other terminal stayed", RECLAIM, || {
        tabs[1].over() && !tabs[0].shell.is_running()
    });
    assert!(tabs[0].holder.is_running());
    let _ = fs::remove_dir_all(jam);
    product.wait("the holder stayed", RECLAIM, || tabs[0].over());
    let heard = product.next_start();
    assert!(!heard.contains("deferred"), "{heard}");
    product.is_back(&tabs, "last words");
    product.finish();
}

#[test]
fn a_holder_that_cannot_write_its_end_down_goes_once_it_can() {
    jammed("");
}

#[test]
fn a_holder_alone_that_cannot_write_its_end_down_goes_once_it_can() {
    jammed("quit:recorded");
}

/// Killed while it clears a terminal away that is over: the next start does
/// the rest, and gives the tab a shell at once.
#[test]
fn a_host_that_is_killed_while_it_clears_away_holds_up_no_tab() {
    let mut product = Product::new("clear:half");
    let tab = product.open();
    product.print(&tab, "last words");
    product.pick("quit");
    product.ended();
    assert!(tab.over() && product.area().join(&tab.id).exists(), "{:?}", product.files());
    let heard = product.next_start();
    assert!(!heard.contains("deferred"), "{heard}");
    product.is_back(&[tab], "last words");
    product.finish();
}

/// The holder does not answer, and is killed after the host has gone: nobody
/// can say any more what it still had. What is seen is that nothing of it runs.
#[cfg(unix)]
#[test]
fn a_seat_whose_holder_was_lost_is_over_when_nothing_of_it_runs() {
    let mut product = Product::new("");
    let tab = product.open();
    product.print(&tab, "last words");
    signal(tab.holder, "-STOP");
    product.quit();
    assert!(tab.holder.is_running());
    assert!(tab.holder.kill());
    product.wait("the terminal stayed", RECLAIM, || tab.over());
    let heard = product.next_start();
    assert!(heard.contains(&may_be_missing(&tab)), "{heard}");
    assert!(!heard.contains("deferred"), "{heard}");
    product.is_back(&[tab], "last words");
    product.finish();
}

/// The place where a new tab's holder is being launched, and that does not come
/// to an end for as long as the file is there.
fn launching() -> (Product, Tab, PathBuf) {
    let mut product = Product::new("");
    let tab = product.open();
    product.print(&tab, "last words");
    let slow = product.dir.join("slow-launch");
    fs::write(&slow, "").unwrap();
    let _ = product.call("POST", "/api/sessions", "{}");
    let secrets = |product: &Product| {
        let seats = fs::read_dir(product.area()).unwrap().flatten();
        seats.filter(|seat| seat.path().join("secret").exists()).count()
    };
    product.wait("no launch", START, || secrets(&product) == 2);
    (product, tab, slow)
}

/// It ends while the host waits: no program is started any more.
#[test]
fn a_holder_that_is_launched_during_the_quit_gets_no_program() {
    let (mut product, tab, slow) = launching();
    // (A program that is asked for all the same would come after the quit.)
    let program = product.dir.join("slow-start");
    fs::write(&program, "").unwrap();
    product.pick("quit");
    product.wait("the quit has not begun", RECLAIM, || !tab.shell.is_running());
    thread::sleep(Duration::from_secs(1));
    fs::remove_file(slow).unwrap();
    let (code, took) = product.ended();
    assert_eq!(code, 0);
    assert!(took < Duration::from_secs(12), "{took:?}\n{}", product.log());
    product.nothing_is_left(std::slice::from_ref(&tab));
    fs::remove_file(program).unwrap();
    let heard = product.next_start();
    assert!(!heard.contains("deferred"), "{heard}");
    product.is_back(&[tab], "last words");
    product.finish();
}

/// Several tabs wait for their turn to be launched: none of them has it once
/// the quit has begun.
#[test]
fn launches_that_wait_for_their_turn_do_not_get_it_after_the_quit() {
    let (mut product, tab, slow) = launching();
    for _ in 0..4 {
        let _ = product.call("POST", "/api/sessions", "{}");
    }
    product.pick("quit");
    product.wait("the quit has not begun", RECLAIM, || !tab.shell.is_running());
    thread::sleep(Duration::from_secs(1));
    // (From here on each launch would take as long as this.)
    fs::remove_file(&slow).unwrap();
    thread::sleep(Duration::from_millis(150));
    let _ = fs::write(&slow, "");
    let (code, took) = product.ended();
    assert_eq!(code, 0);
    assert!(took < Duration::from_secs(12), "{took:?}\n{}", product.log());
    product.nothing_is_left(std::slice::from_ref(&tab));
    let _ = fs::remove_file(slow);
    let heard = product.next_start();
    assert!(!heard.contains("deferred"), "{heard}");
    product.is_back(&[tab], "last words");
    product.finish();
}

/// It does not end in time. The quit does, and the other tab is there again.
#[test]
fn a_launch_without_an_end_holds_up_neither_the_quit_nor_the_next_start() {
    let (mut product, tab, slow) = launching();
    let took = product.quit();
    assert!(took < Duration::from_secs(17), "{took:?}");
    assert!(tab.over(), "{}", product.log());
    let _ = fs::remove_file(slow);
    let heard = product.next_start();
    assert!(!heard.contains("deferred"), "{heard}");
    product.is_back(&[tab], "last words");
    product.quit();
}

/// The program of a tab is still being started when the user quits: it ends
/// as soon as it is there.
#[test]
fn a_program_that_is_only_being_started_does_not_outlive_the_quit() {
    let mut product = Product::new("");
    let slow = product.dir.join("slow-start");
    fs::write(&slow, "").unwrap();
    // (What is answered, and when, is not of interest here.)
    let _ = product.call("POST", "/api/sessions", "{}");
    let mut holder = None;
    product.wait("no holder came", START, || {
        let seats = fs::read_dir(product.area()).into_iter().flatten().flatten();
        holder = seats
            .filter_map(|seat| fs::read(seat.path().join("shell")).ok().and(fs::read(seat.path().join("startup")).ok()))
            .find_map(|startup| {
                let startup: serde_json::Value = serde_json::from_slice(&startup).ok()?;
                serde_json::from_value::<ProcessId>(startup["process"].clone()).ok()
            });
        holder.is_some()
    });
    let holder = holder.unwrap();
    product.seen.push(holder);
    let took = product.quit();
    assert!(took < Duration::from_secs(20), "{took:?}");
    assert!(holder.is_running());
    fs::remove_file(&slow).unwrap();
    product.wait("the holder stayed", RECLAIM, || !holder.is_running());
    let heard = product.next_start();
    assert!(!heard.contains("deferred"), "{heard}");
    product.finish();
}

/// BT-002 FR-48: back to the version before, with no server running.
fn rollback(product: &Product, answer: &str) -> (bool, String) {
    let install = product.dir.join("install");
    let before = layout::product_path(&install, Slot::B);
    if !before.exists() {
        fs::create_dir_all(before.parent().unwrap()).unwrap();
        fs::write(&before, "the version before").unwrap();
        selection::write(&install, &Selection::new(Slot::A, Some(Slot::B)).unwrap()).unwrap();
    }
    let mut child = Command::new(layout::product_path(&install, Slot::A))
        .args(["update", "rollback", "--config"])
        .arg(product.dir.join("config.toml"))
        .env("HOME", &product.dir)
        .env("USERPROFILE", &product.dir)
        .env("BT_DEBUG_KEEP_TERMINALS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{answer}").unwrap();
    let out = child.wait_with_output().unwrap();
    let said = [out.stdout, out.stderr].concat();
    let said = String::from_utf8_lossy(&said).into_owned();
    let selected = selection::read(&install).unwrap();
    assert_eq!(selected.confirmed() == Slot::B, out.status.success(), "{said}");
    // (The tests go on with the version that they have.)
    selection::write(&install, &Selection::new(Slot::A, Some(Slot::B)).unwrap()).unwrap();
    (out.status.success(), said)
}

/// Words that come `seconds` from now, whoever is there to hear them.
fn later(product: &Product, tab: &Tab, seconds: u32, word: &str) {
    let (one, two) = word.split_at(3);
    let line = if cfg!(windows) {
        format!("Start-Sleep {seconds}; echo ('{one}' + '{two}')")
    } else {
        format!("sleep {seconds}; echo {one}''{two}")
    };
    product.type_line(&tab.id, &line);
    // (By then the shell has it.)
    product.wait(&line, RECLAIM, || product.text(&tab.id).contains(two));
}

#[test]
fn a_rollback_ends_what_is_kept_and_saves_it_first() {
    let mut product = Product::new("");
    let mut tabs = vec![product.open(), product.open()];
    for tab in &tabs {
        product.print(tab, "last words");
    }
    // One whose terminal is lost: no other is started for it here.
    let lost = product.open();
    product.print(&lost, "last words");
    thread::sleep(Duration::from_secs(2)); // (that is saved)
    later(&product, &tabs[0], 3, "after the server");
    product.kill();
    lost.holder.kill();
    product.wait("the lost shell stays", RECLAIM, || {
        lost.shell.kill();
        lost.over()
    });
    thread::sleep(Duration::from_secs(4));

    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(done, "{said}");
    for tab in &tabs {
        assert!(said.contains(&tab.id), "{said}");
    }
    assert!(said.contains("3 terminals are kept"), "{said}");
    assert!(said.contains(&may_be_missing(&lost)) && !said.contains("not saved"), "{said}");
    product.nothing_is_left(&tabs);

    product.start("");
    product.wait("what came last is lost", RECLAIM, || {
        product.text(&tabs[0].id).contains("after the server")
    });
    tabs.push(lost);
    product.is_back(&tabs, "last words");
    for tab in &tabs {
        let marks = product.text(&tab.id).matches("restored").count();
        assert_eq!(marks, 1, "{}", product.text(&tab.id));
    }
    product.finish();
}

#[test]
fn a_rollback_that_is_declined_ends_nothing() {
    let mut product = Product::new("");
    let tabs = [product.open(), product.open()];
    let locked = product.open();
    let lock = format!("/sessions/{}/lock", locked.id);
    product.json("POST", &lock, r#"{"owner":"somebody"}"#);
    let beside = product.area().join(&locked.id).join("lock");
    product.wait("the lock is not kept", RECLAIM, || {
        fs::read_to_string(&beside).is_ok_and(|lock| lock.contains("somebody"))
    });
    product.kill();
    for answer in ["", "rollback"] {
        let (done, said) = rollback(&product, answer);
        assert!(!done && said.contains("cancelled"), "{said}");
        let marked = |tab: &Tab| said.lines().any(|l| l.contains(&tab.id) && l.contains("locked"));
        assert!(marked(&locked) && !marked(&tabs[0]), "{said}");
    }
    assert!(locked.shell.is_running());
    assert!(tabs.iter().all(|t| t.shell.is_running() && t.holder.is_running()));
    product.start("");
    for tab in &tabs {
        product.print(tab, "still here");
        assert!(tab.shell.is_running());
    }
    product.finish();
}

#[test]
fn a_rollback_ends_nothing_that_it_cannot_save() {
    let mut product = Product::new("");
    let tabs = [product.open(), product.open()];
    product.print(&tabs[0], "last words");
    product.kill();
    let new = product.dir.join("sessions.index.json.tmp");
    let _ = fs::remove_file(&new);
    fs::create_dir_all(new.join("taken")).unwrap();
    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(!done && said.contains("no terminal was asked to end") && said.contains("saved"), "{said}");
    assert!(tabs.iter().all(|t| t.shell.is_running() && t.holder.is_running()));
    fs::remove_dir_all(&new).unwrap();
    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(done, "{said}");
    product.nothing_is_left(&tabs);
    product.start("");
    product.is_back(&tabs[..1], "last words");
    product.finish();
}

/// Where a tab cannot be gone on with, what only its holder has is lost with
/// it, as when the product is quit: that is said.
#[test]
fn a_rollback_says_which_output_nobody_could_save() {
    let mut product = Product::new("");
    let tabs = [product.open(), product.open()];
    later(&product, &tabs[0], 2, "after the server");
    product.kill();
    let record = product.area().join("records").join(format!("{}.json", birth(&product, &tabs[0])));
    fs::write(record, "{}").unwrap();
    thread::sleep(Duration::from_secs(4));
    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(!done && said.contains("cannot be saved"), "{said}");
    assert!(tabs.iter().all(|t| t.shell.is_running() && t.holder.is_running()));
    let (done, said) = rollback(&product, "ROLLBACK\nLOSE");
    assert!(done && said.contains(&not_saved(&tabs[0])), "{said}");
    assert!(!said.contains(&not_saved(&tabs[1])), "{said}");
    product.nothing_is_left(&tabs);
    product.start("");
    product.finish();
}

fn birth(product: &Product, tab: &Tab) -> String {
    let intent = fs::read(product.area().join(&tab.id).join("intent")).unwrap();
    let intent: serde_json::Value = serde_json::from_slice(&intent).unwrap();
    intent["birth"].as_str().unwrap().to_owned()
}

/// Which terminals there are has to be known of each.
#[cfg(unix)]
#[test]
fn a_rollback_waits_for_a_holder_that_does_not_answer() {
    let mut product = Product::new("");
    let tabs = [product.open(), product.open()];
    product.print(&tabs[0], "last words");
    product.kill();
    signal(tabs[1].holder, "-STOP");
    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(!done && said.contains(&tabs[1].id) && said.contains("no terminal was asked to end"), "{said}");
    signal(tabs[1].holder, "-CONT");
    assert!(tabs.iter().all(|t| t.shell.is_running() && t.holder.is_running()));
    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(done, "{said}");
    product.nothing_is_left(&tabs);
    product.start("");
    product.is_back(&tabs[..1], "last words");
    product.finish();
}

/// A terminal that is not over in time is in the way. Asked again, the
/// rollback goes on from there.
#[test]
fn a_rollback_goes_on_where_an_attempt_had_to_stop() {
    let mut product = Product::new("");
    let tabs = [product.open(), product.open()];
    for tab in &tabs {
        product.print(tab, "last words");
    }
    product.kill();
    let jam = product.jam(&tabs[0]);
    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(!done && said.contains("not switched") && said.contains(&tabs[0].id), "{said}");
    assert!(tabs[0].holder.is_running() && tabs[1].over(), "{said}");
    fs::remove_dir_all(&jam).unwrap();
    product.wait("the holder stayed", RECLAIM, || tabs[0].over());
    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(done && !said.contains("not saved"), "{said}");
    product.nothing_is_left(&tabs);
    product.start("");
    product.is_back(&tabs, "last words");
    product.finish();
}

/// A quit asked for its end, and it was lost before it could answer: that is
/// not in the way for good, and it is said.
#[cfg(unix)]
#[test]
fn a_rollback_goes_past_a_holder_that_a_quit_has_lost() {
    for answer in ["no", "ROLLBACK"] {
        let mut product = Product::new("");
        let tabs = [product.open(), product.open()];
        for tab in &tabs {
            product.print(tab, "last words");
        }
        signal(tabs[0].holder, "-STOP");
        product.quit();
        tabs[0].holder.kill();
        product.wait("the lost shell stays", RECLAIM, || tabs[0].over());
        let (done, said) = rollback(&product, answer);
        let go_on = answer == "ROLLBACK";
        assert_eq!(done, go_on, "{said}");
        let heard = product.next_start();
        // Once, by whoever goes past it.
        let missing = may_be_missing(&tabs[0]);
        assert_eq!((said.contains(&missing), heard.contains(&missing)), (go_on, !go_on), "{said}\n{heard}");
        product.is_back(&tabs, "last words");
        product.finish();
    }
}

/// A program has begun a control string and not ended it: nobody can have
/// that yet, and nobody waits for it. Another tab goes on all the time.
#[test]
fn a_rollback_does_not_wait_for_what_no_program_has_ended() {
    let mut product = Product::new("");
    let tabs = [product.open(), product.open()];
    product.print(&tabs[0], "last words");
    let (open, busy) = match cfg!(windows) {
        true => (
            "[Console]::Out.Write([string][char]27 + ']0;half'); sleep 600",
            "while (1) { echo tick; sleep 1 }",
        ),
        false => ("printf '\\033]0;half'; sleep 600", "while :; do echo tick; sleep 1; done"),
    };
    product.type_line(&tabs[0].id, open);
    product.type_line(&tabs[1].id, busy);
    product.wait("it is not busy", RECLAIM, || product.text(&tabs[1].id).matches("tick").count() > 3);
    product.kill();
    let from = Instant::now();
    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(done && from.elapsed() < Duration::from_secs(14), "{:?} {said}", from.elapsed());
    product.nothing_is_left(&tabs);
    product.start("");
    product.is_back(&tabs[..1], "last words");
    product.finish();
}

/// Among the folders of the terminals is something that bt does not know:
/// which terminals there are is not certain then.
#[test]
fn a_rollback_ends_nothing_beside_what_it_does_not_know() {
    let mut product = Product::new("");
    let tab = product.open();
    product.kill();
    let unknown = product.area().join("notes.txt");
    fs::write(&unknown, "x").unwrap();
    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(!done && said.contains("something unknown"), "{said}");
    assert!(tab.shell.is_running() && tab.holder.is_running());
    fs::remove_file(unknown).unwrap();
    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(done, "{said}");
    product.nothing_is_left(&[tab]);
    product.start("");
    product.finish();
}

/// Nothing is ever saved: then nothing is promised either.
#[test]
fn a_rollback_without_persistence_says_that_the_tabs_go() {
    let mut product = Product::new("");
    product.quit();
    let config = product.dir.join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, text.replace("persist_sessions = true", "persist_sessions = false")).unwrap();
    for file in fs::read_dir(&product.dir).unwrap().flatten() {
        if file.file_name().to_string_lossy().starts_with("sessions") && file.path().is_file() {
            fs::remove_file(file.path()).unwrap();
        }
    }
    product.start("");
    let tab = product.open();
    product.kill();
    let (done, said) = rollback(&product, "ROLLBACK");
    assert!(done && said.contains("persist_sessions is off") && !said.contains("are kept:"), "{said}");
    product.nothing_is_left(&[tab]);
    product.start("");
    product.finish();
}
