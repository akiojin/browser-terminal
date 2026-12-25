// The terminal's state beside a kept PTY, and the pages it is shown to
// (BT-003 FR-86/87, BT-009 FR-51/52).
use super::kept_tests::{after, begins, comes, here, holder, save, served, started, writes};
use super::*;
use crate::pty::Retained as _;
use crate::supervisor::output::{Keep, Output, LIMITS};
use crate::supervisor::terminal::{Follower, State};
use serde_json::{json, Value as Json};

/// A page: what it was sent, and the terminal it has made of that.
#[derive(Default)]
struct Page {
    client: Option<Client>,
    hello: Json,
    terminal: Option<Follower>,
    said: Vec<Json>,
    /// What it had when it was told the state, and what it was told.
    before: Option<Result<State, &'static str>>,
    asked: Option<(u64, Json)>,
    printed: Vec<u8>,
    /// How much of its replay is still to come, and the ESC it has counted.
    /// (`None`: it was told that this is not known.)
    replay: usize,
    escapes: Option<i64>,
    /// All of it, as the page's own test reads it.
    all: Vec<Json>,
}
impl Page {
    fn opens(rig: &mut Rig, id: &str) -> Self {
        let mut page = Self::attaches(rig, id);
        page.reads(rig, id);
        page
    }
    /// It is not served yet.
    fn attaches(rig: &mut Rig, id: &str) -> Self {
        Self {
            client: Some(rig.attach_to(id)),
            ..Self::default()
        }
    }
    /// What the thread that follows the output says to it comes.
    fn is_asked(&mut self, rig: &mut Rig, id: &str) {
        let until = Instant::now() + Duration::from_secs(20);
        while self.asked.is_none() {
            assert!(Instant::now() < until, "it was not asked");
            rig.pump();
            self.reads(rig, id);
        }
    }
    fn reads(&mut self, rig: &mut Rig, id: &str) {
        served(rig, id);
        for sent in self.client.as_mut().unwrap().drain() {
            match sent {
                Outbound::Binary(bytes) => {
                    if let Some(terminal) = &mut self.terminal {
                        terminal.feed(&bytes);
                    }
                    self.all.push(String::from_utf8_lossy(&bytes).into());
                    let replay = self.replay.min(bytes.len());
                    self.replay -= replay;
                    let more = escapes_in(&bytes[replay..]) as i64;
                    self.escapes = self.escapes.map(|n| n + more);
                    self.printed.extend(bytes);
                }
                Outbound::Text(text) => self.told(serde_json::from_str(&text).unwrap()),
                _ => {}
            }
        }
        // It counts the ESC as the server does (BT-009 FR-53).
        if let Some(session) = rig.core.session_mut(id).filter(|_| self.hello.is_object()) {
            assert!(self.escapes.is_none_or(|n| n == session.escapes as i64));
        }
    }
    fn told(&mut self, message: Json) {
        let mut kept = message.clone();
        if let Some(case) = kept.get_mut("case") {
            *case = 1.into();
        }
        if let Some(hello) = kept.as_object_mut().filter(|m| m["type"] == "session") {
            let named = ["type", "terminal", "input_held", "escapes", "starting", "answer_after", "replay_bytes", "replay_from", "history_from"];
            hello.retain(|name, _| named.contains(&name.as_str()));
        }
        self.all.push(kept);
        let size = |of: &Json| {
            let n = |i: usize| of[i].as_u64().unwrap() as u16;
            (n(0), n(1))
        };
        match message["type"].as_str().unwrap() {
            "session" => {
                if message.get("terminal").is_some() {
                    let (cols, rows) = size(&message["terminal"]);
                    self.terminal = Some(Follower::new(cols, rows));
                }
                self.replay = message["replay_bytes"].as_u64().unwrap() as usize;
                self.escapes = message["escapes"].as_i64();
                self.hello = message;
            }
            // (In a page that is served already: the state follows.)
            "terminal_step" if self.terminal.is_none() => self.said.push(message),
            "terminal_step" => {
                let what = &message["what"];
                let terminal = self.terminal.as_mut().unwrap();
                if what["size"].is_array() {
                    let (cols, rows) = size(&what["size"]);
                    terminal.resize(cols, rows);
                } else {
                    assert!(what["below"] == true || what["reset"] == true);
                    let (cols, rows) = terminal.state().unwrap().1.size();
                    let at = terminal.read();
                    *terminal = match what["below"] == true {
                        true => Follower::below(cols, rows, at),
                        false => Follower::new(cols, rows),
                    };
                }
            }
            "terminal_state" => {
                self.escapes = message["escapes"].as_i64();
                let before = self.terminal.as_ref().map(Follower::state);
                self.before = before.map(|s| s.map(|s| s.1).map_err(|e| e.reason.id()));
                let state = State::decode(message["state"].to_string().as_bytes()).unwrap();
                self.terminal = Some(Follower::resume(&state, 0).unwrap());
                self.asked = Some((message["case"].as_u64().unwrap(), message["state"].clone()));
            }
            _ => self.said.push(message),
        }
    }
    fn number(&self) -> u64 {
        self.client.as_ref().unwrap().attached.as_ref().unwrap().client
    }
    fn answers(&mut self, rig: &mut Rig, id: &str) {
        let state = self.asked.as_ref().unwrap().1.clone();
        self.answers_with(rig, id, state);
    }
    fn answers_with(&mut self, rig: &mut Rig, id: &str, state: Json) {
        let (case, _) = self.asked.take().unwrap();
        let (client, session) = (self.number(), id.to_owned());
        let state = follow::theirs(&state.to_string());
        rig.core.handle(Command::TerminalAnswer {
            session,
            client,
            case,
            state,
        });
        self.reads(rig, id);
    }
    /// Types, and whether it was taken.
    fn types(&mut self, rig: &mut Rig, id: &str) -> bool {
        let input = |auto| WsInput {
            data: b"x".to_vec(),
            also: vec![],
            keys: Default::default(),
            assignments: None,
            cast_revisions: None,
            auto,
            asked: None,
            lines: None,
        };
        rig.core.ws_input(id, self.number(), input(false));
        self.reads(rig, id);
        !self.heard("input-rejected").iter().any(|m| {
            assert_eq!(m["code"], "terminal_state");
            true
        })
    }
    fn resets(&mut self, rig: &mut Rig, id: &str, key: Option<&str>) {
        let (session, client) = (id.to_owned(), self.number());
        let key = key.map(str::to_owned);
        rig.core.handle(Command::TerminalReset {
            session,
            client,
            key,
        });
        self.reads(rig, id);
    }
    /// The messages of this kind since it was asked.
    fn heard(&mut self, kind: &str) -> Vec<Json> {
        let (heard, rest) = std::mem::take(&mut self.said)
            .into_iter()
            .partition(|m| m["type"] == kind);
        self.said = rest;
        heard
    }
    fn holds(&mut self) -> Vec<Json> {
        let holds = self.heard("terminal_hold");
        holds.into_iter().map(|m| m["why"].clone()).collect()
    }
    fn screen(&self) -> String {
        let state = self.terminal.as_ref().unwrap().state().unwrap().1;
        let state = serde_json::to_value(state).unwrap();
        let text = |row: &Json| {
            let runs = row["text"].as_array().into_iter().flatten();
            runs.map(|r| r[0].as_str().unwrap()).collect::<String>()
        };
        let rows = state["alt"].as_array().or(state["main"].as_array()).unwrap();
        rows.iter().map(text).collect::<Vec<_>>().join("\n").trim_end().to_owned()
    }
}
fn resize(rig: &mut Rig, id: &str, cols: u16, rows: u16) {
    let session = id.to_owned();
    rig.core.handle(Command::Resize { session, cols, rows });
}
fn states(rig: &Rig, n: usize) -> Vec<PathBuf> {
    let files = std::fs::read_dir(holder(rig, n).records()).unwrap();
    let files = files.map(|f| f.unwrap().path());
    files.filter(|f| f.to_string_lossy().contains(".state")).collect()
}
/// A tab of an earlier host that nothing was recorded of.
fn unrecorded(p: &Persisted) -> (Rig, String) {
    let (mut rig, id) = at_work(p);
    save(&mut rig, p);
    for file in states(&rig, 0) {
        std::fs::remove_file(file).unwrap();
    }
    (after(p, rig, here), id)
}
/// Its size depends on the page's font: nobody else knows the screen then.
const IMAGE: &[u8] = b"\x1b]7373;bt;image;1;90;90;auto;auto;1;0\x07";
fn held(rig: &mut Rig, id: &str) -> Option<&'static str> {
    rig.list().iter().find(|t| t.id == id).unwrap().input_held
}
/// A tab whose program has set much, with a page.
fn at_work(p: &Persisted) -> (Rig, String) {
    let mut rig = started(p);
    let id = rig.attach_new().session();
    resize(&mut rig, &id, 30, 6);
    writes(&mut rig, 0, b"$ vi\r\n\x1b[?1049h\x1b[?1;1000;1006;2004h\x1b[2;4r\x1b[31mfile");
    (rig, id)
}

#[test]
fn a_restored_tab_has_the_terminal_its_program_has() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    assert_eq!(states(&rig, 0).len(), 1);
    // (Printed while there was no host.)
    holder(&rig, 0).output.lock().unwrap().push(b"\x1b[3;3Hmore");
    let mut rig = after(&p, rig, here);
    assert_eq!(held(&mut rig, &id), None);
    let mut page = Page::opens(&mut rig, &id);
    assert_eq!(page.hello["terminal"], json!([30, 6]));
    assert!(page.hello.get("input_held").is_none());
    assert_eq!(page.screen(), "file\n\n  more");
    let (_, state) = page.asked.clone().unwrap();
    assert_eq!(state["mouse"], json!([1000, 1006]));
    assert_eq!((&state["region"], &state["paste"]), (&json!([1, 3]), &json!(true)));
    let ours = State::decode(state.to_string().as_bytes()).unwrap();
    assert_eq!(page.before.clone().unwrap().unwrap(), ours);
    // Nothing goes to the program before the page is known to show it.
    assert!(!page.types(&mut rig, &id));
    page.answers(&mut rig, &id);
    assert!(page.types(&mut rig, &id));
    assert!(page.holds().is_empty());
    // Another page is asked as well, and is no matter to this one.
    let mut second = Page::opens(&mut rig, &id);
    assert!(!second.types(&mut rig, &id));
    assert!(page.types(&mut rig, &id));
    second.answers(&mut rig, &id);
    assert!(second.types(&mut rig, &id));
    writes(&mut rig, 0, b"\x1b[?1049l");
    for page in [&mut page, &mut second] {
        page.reads(&mut rig, &id);
        assert_eq!(page.screen(), "$ vi");
    }
}

/// What the state does not stand in for: the sizes that the history was
/// printed at, and a program that began below another one.
#[test]
fn the_history_is_gone_through_at_the_sizes_it_was_printed_at() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    resize(&mut rig, &id, 20, 4);
    writes(&mut rig, 0, "これは折り返す行です。 and more\r\n".repeat(3).as_bytes());
    resize(&mut rig, &id, 11, 5);
    resize(&mut rig, &id, 12, 5);
    writes(&mut rig, 0, b"\x1b[2;3Hnarrow \x1b[31mand long");
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let mut page = Page::opens(&mut rig, &id);
    let (_, state) = page.asked.clone().unwrap();
    let ours = State::decode(state.to_string().as_bytes()).unwrap();
    assert_eq!(page.before.clone().unwrap().unwrap(), ours);
    page.answers(&mut rig, &id);
    // A size since then is recorded as well, with the next save.
    resize(&mut rig, &id, 25, 7);
    writes(&mut rig, 0, b"wider");
    rig.core.terminal_lost(&id); // (as after a gap: the person resets it)
    page.resets(&mut rig, &id, None);
    writes(&mut rig, 0, "\x1b[2;2H\x1b[?1hあと\x1b[3".as_bytes());
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let page = Page::opens(&mut rig, &id);
    // tests/terminal-state.test.js has the page's own code read this.
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/coordinator/attach.json");
    if std::env::var_os("BT_WRITE_CASES").is_some() {
        let lines: Vec<String> = page.all.iter().map(Json::to_string).collect();
        std::fs::write(&path, format!("[\n{}\n]\n", lines.join(",\n"))).unwrap();
    }
    let written = std::fs::read(&path).unwrap();
    let written: Json = serde_json::from_slice(&written).unwrap();
    assert!(written == json!(page.all), "make attach.json anew");
    let (_, state) = page.asked.unwrap();
    assert_eq!((&state["cols"], &state["rows"]), (&json!(25), &json!(7)));
    let ours = State::decode(state.to_string().as_bytes()).unwrap();
    assert_eq!(page.before.unwrap().unwrap(), ours);
}

#[test]
fn what_is_not_known_is_held_until_the_program_resets() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    for file in states(&rig, 0) {
        std::fs::remove_file(file).unwrap();
    }
    let mut rig = after(&p, rig, here);
    assert_eq!(held(&mut rig, &id), Some("no-record"));
    let exec = |rig: &mut Rig| rig.core.exec(&id, &id, "shell-1", "ls", None);
    assert!(matches!(exec(&mut rig), ExecOutcome::Held("no-record")));
    let mut page = Page::opens(&mut rig, &id);
    assert_eq!(page.hello["input_held"], "no-record");
    assert!(page.hello.get("terminal").is_none() && page.asked.is_none());
    assert!(page.printed.ends_with(b"file"), "it is shown all the same");
    assert!(!page.types(&mut rig, &id));
    // The program's own reset. The page shows that it has it, too.
    writes(&mut rig, 0, b"\x1bcnew");
    page.is_asked(&mut rig, &id);
    assert!(!page.types(&mut rig, &id));
    page.answers(&mut rig, &id);
    assert_eq!(page.holds(), [Json::Null]);
    assert_eq!(page.screen(), "new");
    assert!(page.types(&mut rig, &id));
    assert!(matches!(exec(&mut rig), ExecOutcome::Sent { .. }));
    assert_eq!(held(&mut rig, &id), None);
    // It is recorded from now on.
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    assert_eq!(held(&mut rig, &id), None);
}

#[test]
fn a_person_resets_the_terminal_and_the_program_draws_again() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    for file in states(&rig, 0) {
        std::fs::write(file, b"damaged").unwrap();
    }
    let mut rig = after(&p, rig, here);
    let mut pages = [Page::opens(&mut rig, &id), Page::opens(&mut rig, &id)];
    assert_eq!(pages[0].hello["input_held"], "damaged-record");
    let drawn = |rig: &Rig| {
        let ops = rig.backend.spawns.lock().unwrap()[0].ops.clone();
        let ops = ops.lock().unwrap();
        ops.iter().filter(|op| matches!(op, PtyOp::Resize(..))).count()
    };
    let was = drawn(&rig);
    pages[0].resets(&mut rig, &id, None);
    pages[1].reads(&mut rig, &id);
    let (_, state) = pages[1].asked.clone().unwrap();
    assert_eq!((&state["alt"], &state["mouse"]), (&Json::Null, &json!([])));
    // (Either page can show it.)
    pages[1].answers(&mut rig, &id);
    assert_eq!(held(&mut rig, &id), None);
    assert!(pages[1].types(&mut rig, &id));
    assert!(!pages[0].types(&mut rig, &id), "it has not answered");
    pages[0].answers(&mut rig, &id);
    assert!(pages[0].types(&mut rig, &id));
    let until = Instant::now() + Duration::from_secs(5);
    while drawn(&rig) < was + 2 {
        assert!(Instant::now() < until, "it was not told to draw again");
        std::thread::sleep(Duration::from_millis(1));
    }
    // A page that is free of any hold has nothing to reset.
    pages[0].resets(&mut rig, &id, None);
    assert!(pages[0].asked.is_none() && held(&mut rig, &id).is_none());
    // The next host goes through the reset as well.
    writes(&mut rig, 0, b"\x1b[Hdrawn");
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let page = Page::opens(&mut rig, &id);
    assert_eq!(page.screen(), "drawn");
}

#[test]
fn a_page_that_shows_something_else_does_not_type() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let mut page = Page::opens(&mut rig, &id);
    let mut other = page.asked.clone().unwrap().1;
    other["app_cursor"] = json!(false);
    page.answers_with(&mut rig, &id, other);
    assert_eq!(page.holds(), ["state-mismatch"]);
    assert!(!page.types(&mut rig, &id));
    // It is that page's trouble alone, and the reset ends it.
    let mut second = Page::opens(&mut rig, &id);
    second.answers(&mut rig, &id);
    assert!(second.types(&mut rig, &id));
    page.resets(&mut rig, &id, None);
    assert!(!page.types(&mut rig, &id));
    page.answers(&mut rig, &id);
    assert!(page.types(&mut rig, &id));
    // Neither an answer to another question nor one that is none counts.
    let mut third = Page::opens(&mut rig, &id);
    let (case, state) = third.asked.clone().unwrap();
    third.asked = Some((case + 1, state.clone()));
    third.answers(&mut rig, &id);
    assert!(!third.types(&mut rig, &id));
    third.asked = Some((case, state));
    third.answers_with(&mut rig, &id, json!("none"));
    assert!(!third.types(&mut rig, &id));
    // A page need not hold the line above its first row.
    let mut fourth = Page::opens(&mut rig, &id);
    let mut same = fourth.asked.clone().unwrap().1;
    same["joined"] = json!(true);
    fourth.answers_with(&mut rig, &id, same);
    assert!(fourth.types(&mut rig, &id));
}

#[test]
fn only_the_owner_of_a_lock_resets() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    for file in states(&rig, 0) {
        std::fs::remove_file(file).unwrap();
    }
    let mut rig = after(&p, rig, here);
    let (lock, key) = Lock::issue("line".into());
    rig.core.session_mut(&id).unwrap().lock = Some(lock);
    let mut page = Page::opens(&mut rig, &id);
    for wrong in [None, Some("no")] {
        page.resets(&mut rig, &id, wrong);
        assert_eq!(page.heard("input-rejected")[0]["code"], "locked");
        assert!(page.asked.is_none());
        assert_eq!(held(&mut rig, &id), Some("no-record"));
    }
    page.resets(&mut rig, &id, Some(&key));
    assert_eq!(held(&mut rig, &id), Some("resetting"));
    // The lock went to somebody else before the page had answered.
    let (lock, key) = Lock::issue("other".into());
    rig.core.session_mut(&id).unwrap().lock = Some(lock);
    page.answers(&mut rig, &id);
    assert_eq!(held(&mut rig, &id), Some("refused"));
    page.resets(&mut rig, &id, Some(&key));
    page.answers(&mut rig, &id);
    assert_eq!(held(&mut rig, &id), None);
}

#[test]
fn output_that_is_lost_holds_the_input() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    let mut page = Page::opens(&mut rig, &id);
    assert!(page.types(&mut rig, &id));
    let seat = holder(&rig, 0);
    let mut small = LIMITS;
    (small.memory, small.disk, small.part) = (64, 128, 16);
    *seat.output.lock().unwrap() = Output::new(seat.birth.into_bytes(), 0, small, Keep::Memory);
    writes(&mut rig, 0, &[b'x'; 1000]);
    page.reads(&mut rig, &id);
    assert_eq!(page.holds(), ["output-gap"]);
    assert!(!page.types(&mut rig, &id));
    // It is on the record: the next host holds it, too.
    page.resets(&mut rig, &id, None);
    page.answers(&mut rig, &id);
    assert!(page.types(&mut rig, &id));
}

#[test]
fn one_state_is_kept_for_the_record_that_counts() {
    let p = Persisted::new();
    let (mut rig, _) = at_work(&p);
    save(&mut rig, &p);
    let first = states(&rig, 0);
    // Nothing has changed: it is not written again.
    let written = std::fs::metadata(&first[0]).unwrap().modified().unwrap();
    save(&mut rig, &p);
    assert_eq!(states(&rig, 0), first);
    assert_eq!(std::fs::metadata(&first[0]).unwrap().modified().unwrap(), written);
    writes(&mut rig, 0, b"more");
    save(&mut rig, &p);
    let second = states(&rig, 0);
    assert!(second.len() == 1 && second != first, "{second:?}");
}

/// The title was printed long before the end of the history.
#[test]
fn the_title_is_the_one_the_program_set() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"\x1b]0;agent at work\x07");
    save(&mut rig, &p);
    let title = |rig: &mut Rig| rig.list()[0].title.clone();
    let was = title(&mut rig);
    assert!(was.contains("agent at work"), "{was:?}");
    let mut rig = after(&p, rig, here);
    assert_eq!(title(&mut rig), was);
    // Set since the save, and while there was no host.
    writes(&mut rig, 0, b"\x1b]2;between\x07");
    holder(&rig, 0).output.lock().unwrap().push(b"\x1b]2;meanwhile\x07");
    let mut rig = after(&p, rig, here);
    assert!(title(&mut rig).contains("meanwhile"));
    // Without its record: what this PTY has printed says it.
    save(&mut rig, &p);
    for file in states(&rig, 0) {
        std::fs::remove_file(file).unwrap();
    }
    let mut rig = after(&p, rig, here);
    assert!(title(&mut rig).contains("meanwhile"));
    assert_eq!(rig.list()[0].id, id);
}

/// A shell that was started again in its tab begins below the one before.
#[test]
fn another_program_has_a_terminal_of_its_own() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    let (birth, before) = (uuid::Uuid::new_v4(), rig.core.sessions[0].kept.take());
    rig.core.release(before);
    holder(&rig, 0).goes(&mut rig);
    let worker = rig
        .core
        .spawn_shell(&id, birth, Path::new("/home/test"), None)
        .unwrap();
    let session = rig.core.session_mut(&id).unwrap();
    session.generation = birth;
    session.started(worker);
    session.follow_program();
    writes(&mut rig, 1, b"$ ");
    save(&mut rig, &p);
    drop(rig.backend.holders.lock().unwrap().remove(0));
    let mut rig = after(&p, rig, here);
    let page = Page::opens(&mut rig, &id);
    let (_, state) = page.asked.clone().unwrap();
    assert_eq!((&state["alt"], &state["mouse"]), (&Json::Null, &json!([])));
    let ours = State::decode(state.to_string().as_bytes()).unwrap();
    assert_eq!(page.before.clone().unwrap().unwrap().on_page(), ours.on_page());
    assert_eq!(page.screen(), "\n\n\n\n\n$");
}

/// The audit of #403, 1: what was asked for before a gap says nothing of what
/// comes after it.
#[test]
fn a_state_from_before_a_gap_ends_no_hold() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    drop(Page::opens(&mut rig, &id)); // (All there was to tell is told.)
    let mut page = Page::attaches(&mut rig, &id);
    rig.core.terminal_lost(&id);
    page.reads(&mut rig, &id);
    page.answers(&mut rig, &id);
    assert_eq!(held(&mut rig, &id), Some("output-gap"));
    assert!(!page.types(&mut rig, &id));
    // The same while it is asked in place.
    writes(&mut rig, 0, b"\x1bc");
    page.is_asked(&mut rig, &id);
    rig.core.terminal_lost(&id);
    page.answers(&mut rig, &id);
    assert_eq!(held(&mut rig, &id), Some("output-gap"));
    let mut second = Page::opens(&mut rig, &id);
    assert!(!second.types(&mut rig, &id));
}

/// 2a: the state is lost to the server, not to the page that has followed it.
#[test]
fn a_page_that_cannot_be_told_the_state_does_not_type() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let mut page = Page::opens(&mut rig, &id);
    page.answers(&mut rig, &id);
    writes(&mut rig, 0, IMAGE);
    let mut second = Page::opens(&mut rig, &id);
    assert_eq!(second.holds(), ["image-size"]);
    assert!(second.asked.is_none() && !second.types(&mut rig, &id));
    assert!(page.types(&mut rig, &id));
    assert_eq!(held(&mut rig, &id), None);
    // The program resets its terminal, and is at it again before the page
    // was asked; then once more.
    writes(&mut rig, 0, &[b"\x1bc", IMAGE].concat());
    second.reads(&mut rig, &id);
    writes(&mut rig, 0, b"\x1bcdone");
    second.is_asked(&mut rig, &id);
    assert!(page.asked.is_none(), "it needs no asking");
    second.answers(&mut rig, &id);
    assert_eq!(second.holds().last(), Some(&Json::Null));
    assert!(second.types(&mut rig, &id));
    // The person can do it as well.
    writes(&mut rig, 0, IMAGE);
    let mut third = Page::opens(&mut rig, &id);
    assert_eq!(third.holds(), ["image-size"]);
    third.resets(&mut rig, &id, None);
    third.answers(&mut rig, &id);
    assert!(third.types(&mut rig, &id));
}

/// 2b: after a gap the history alone does not make the terminal, whoever had
/// the tab.
#[test]
fn a_page_after_a_reset_is_given_the_terminal_there_is() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    let mut page = Page::opens(&mut rig, &id);
    assert!(page.hello.get("terminal").is_none());
    rig.core.terminal_lost(&id);
    page.resets(&mut rig, &id, None);
    page.answers(&mut rig, &id);
    assert!(page.types(&mut rig, &id));
    let mut second = Page::opens(&mut rig, &id);
    assert!(!second.types(&mut rig, &id));
    let (_, state) = second.asked.clone().unwrap();
    assert_eq!((&state["alt"], &state["mouse"]), (&Json::Null, &json!([])));
    second.answers(&mut rig, &id);
    assert!(second.types(&mut rig, &id));
}

/// 3: the connection broke before the answer came.
#[test]
fn a_page_that_is_back_is_asked_again() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let mut page = Page::opens(&mut rig, &id);
    let first = page.asked.take().unwrap();
    let back = |rig: &mut Rig, page: &Page| {
        for viewing in [false, true] {
            let (session, client) = (id.clone(), page.number());
            rig.core.handle(Command::Viewing {
                session,
                client,
                viewing,
            });
        }
    };
    back(&mut rig, &page);
    page.is_asked(&mut rig, &id);
    let second = page.asked.clone().unwrap();
    assert_ne!(first.0, second.0);
    page.asked = Some(first);
    page.answers(&mut rig, &id);
    assert!(!page.types(&mut rig, &id), "that question is over");
    page.asked = Some(second);
    page.answers(&mut rig, &id);
    assert!(page.types(&mut rig, &id));
    // Nothing is open any more.
    back(&mut rig, &page);
    page.reads(&mut rig, &id);
    assert!(page.asked.is_none() && page.types(&mut rig, &id));
}

/// 4: the place goes on, and there is no output.
#[test]
fn a_record_at_another_place_has_its_state() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let first = states(&rig, 0);
    writes(&mut rig, 0, b"\x1b]1337;File=name=YQ==;size=3:AAAA\x07");
    save(&mut rig, &p);
    let second = states(&rig, 0);
    assert!(second.len() == 1 && first != second, "{second:?}");
    let mut rig = after(&p, rig, here);
    assert_eq!(held(&mut rig, &id), None);
}

#[test]
fn a_tab_that_nobody_follows_still_opens() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let dies = |rig: &mut Rig| {
        let session = rig.core.session_mut(&id).unwrap();
        session.terminal.as_mut().unwrap().dies();
    };
    dies(&mut rig);
    let mut page = Page::opens(&mut rig, &id);
    assert!(page.printed.ends_with(b"file"));
    assert_eq!(page.holds(), ["no-record"]);
    assert!(!page.types(&mut rig, &id));
    page.resets(&mut rig, &id, None);
    assert_eq!(held(&mut rig, &id), Some("restart-needed"));
    save(&mut rig, &p);
}

#[test]
fn a_state_that_comes_late_is_saved_after_all() {
    let p = Persisted::new();
    let (mut rig, _) = at_work(&p);
    save(&mut rig, &p);
    let terminal = rig.core.sessions[0].terminal.as_ref().unwrap();
    let stuck = terminal.stuck();
    writes(&mut rig, 0, b"more");
    save(&mut rig, &p);
    assert_eq!(states(&rig, 0), Vec::<PathBuf>::new());
    drop(stuck);
    let until = Instant::now() + Duration::from_secs(20);
    while states(&rig, 0).is_empty() {
        assert!(Instant::now() < until, "it was not saved");
        rig.pump();
        if rig.core.persist_due().is_some() {
            save(&mut rig, &p);
        }
    }
}

/// The final save of a handover has no other one after it: it waits longer.
#[test]
fn a_handover_waits_for_a_state_that_comes_late() {
    let p = Persisted::new();
    let (mut rig, _) = at_work(&p);
    save(&mut rig, &p);
    let stuck = rig.core.sessions[0].terminal.as_ref().unwrap().stuck();
    writes(&mut rig, 0, b"more");
    let before = states(&rig, 0);
    rig.core.final_save();
    std::thread::sleep(follow::SAVE_WAITS + Duration::from_millis(500));
    drop(stuck);
    p.disk.flush();
    let after = states(&rig, 0);
    assert!(after.len() == 1 && after != before, "{after:?}");
}

/// Nobody goes on with a terminal that ends: neither the save of a quit waits
/// for a state, nor one of a handover that did not happen and is still queued.
#[test]
fn a_quit_waits_for_no_state() {
    for update in [false, true] {
        let p = Persisted::new();
        let (mut rig, _) = at_work(&p);
        save(&mut rig, &p);
        let _stuck = rig.core.sessions[0].terminal.as_ref().unwrap().stuck();
        writes(&mut rig, 0, b"more");
        if update {
            let reply = oneshot::channel().0;
            rig.core.handle(Command::UpdateProceed { token: None, reply });
        }
        let from = Instant::now();
        rig.core.shutdown();
        p.disk.flush();
        assert!(from.elapsed() < follow::SAVE_WAITS, "update: {update}, {:?}", from.elapsed());
        assert_eq!(rig.backend.ending.lock().unwrap()[1], "Done", "update: {update}");
    }
}

/// What the holder has and the tab has not is waited for in a quit, and only
/// that.
#[test]
fn it_is_known_whether_a_holder_has_more() {
    let p = Persisted::new();
    let (mut rig, _) = at_work(&p);
    let behind = |rig: &mut Rig| {
        let (reply, mut said) = oneshot::channel();
        rig.core.handle(Command::Kept { reply });
        let kept = said.try_recv().unwrap();
        assert_eq!(kept.len(), 1);
        let ends = kept.into_iter().map(|(id, link)| (id, link.0.reaches().ok())).collect();
        let (reply, mut said) = oneshot::channel();
        rig.core.handle(Command::Behind { ends, reply });
        said.try_recv().unwrap()
    };
    assert!(!behind(&mut rig));
    save(&mut rig, &p);
    holder(&rig, 0).output.lock().unwrap().push(b"more");
    let mut rig = kept_tests::begins(&p, rig, here);
    assert!(behind(&mut rig));
    kept_tests::comes(&mut rig, 0);
    assert!(!behind(&mut rig));
}

/// What did not come in time is on record, and only that.
#[test]
fn a_quit_says_what_did_not_come() {
    for (more, answers, starting, line) in [
        (&b""[..], true, false, None),
        (b"", false, true, None),
        (b"more", true, false, Some("at least the last 4 bytes of output did not come in time")),
        (b"", false, false, Some("did not answer; its last output may be missing")),
    ] {
        let p = Persisted::new();
        let (mut rig, id) = at_work(&p);
        save(&mut rig, &p);
        let holder = holder(&rig, 0);
        holder.output.lock().unwrap().push(more);
        holder.starting.store(starting, Ordering::Relaxed);
        let end = holder.output.lock().unwrap().reaches();
        let (reply, _said) = oneshot::channel();
        rig.core.handle(Command::Shutdown { ends: vec![(id, answers.then_some(end))], reply });
        let said: Vec<_> = p.audit_lines().into_iter().filter(|l| l.contains("quit: ")).collect();
        assert_eq!(said.len(), usize::from(line.is_some()), "{said:?}");
        assert!(line.is_none_or(|line| said[0].contains(line)), "{said:?}");
    }
}

/// Nothing can keep its new shell: a page that waits is served, and the
/// terminal of the one before is nobody's any more.
#[test]
fn a_page_that_waits_is_served_when_nothing_keeps_the_new_shell() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let stuck = rig.core.sessions[0].terminal.as_ref().unwrap().stuck();
    let mut page = Page::attaches(&mut rig, &id);
    *rig.backend.kept_in.lock().unwrap() = None;
    rig.emit(0, PtyEvent::NotKept("no room".into()));
    drop(stuck);
    let tab = &rig.core.sessions[0];
    assert!(tab.alive && tab.kept.is_none() && tab.terminal.is_none());
    rig.output(1, b"here");
    page.reads(&mut rig, &id);
    assert!(page.hello["alive"] == true && page.printed.ends_with(b"filehere"));
    assert!(page.types(&mut rig, &id));
}

/// A line of bt's own in front of the new shell is no output that is missing.
#[test]
fn what_is_said_before_a_new_shell_does_not_hold_it() {
    for update in [false, true] {
        let p = Persisted::new();
        let (mut rig, _) = at_work(&p);
        rig.core.sessions[0].early = None; // (typed, and more than is held)
        if update {
            holder(&rig, 0).starting.store(true, Ordering::Relaxed);
            let reply = oneshot::channel().0;
            rig.core.handle(Command::UpdateProceed { token: None, reply });
            p.disk.flush();
            rig.pump();
        }
        holder(&rig, 0).clone().goes(&mut rig);
        rig.emit(0, PtyEvent::NotKept("no answer".into()));
        rig.core.update_resume();
        let said = rig.core.sessions[0].transcript.text_since(0.0);
        assert!(said.contains("was not passed on"), "{said}");
        writes(&mut rig, 1, b"\x1b[2J\x1b[Hnew");
        let (tell, known) = std::sync::mpsc::channel();
        let terminal = rig.core.sessions[0].terminal.as_ref().unwrap();
        terminal.asks_known(move |known| tell.send(known).unwrap());
        assert!(known.recv().unwrap(), "update: {update}");
    }
}

/// What an ordinary save has asked for just before, and gives up on, is asked
/// for again by the final one.
#[test]
fn a_handover_does_not_rely_on_the_save_before_it() {
    let p = Persisted::new();
    let (mut rig, _) = at_work(&p);
    save(&mut rig, &p);
    let stuck = rig.core.sessions[0].terminal.as_ref().unwrap().stuck();
    writes(&mut rig, 0, b"more");
    rig.core.persist_now();
    std::thread::sleep(Duration::from_millis(300));
    rig.core.final_save();
    std::thread::sleep(2 * follow::SAVE_WAITS);
    drop(stuck);
    p.disk.flush();
    assert_eq!(states(&rig, 0).len(), 1);
}

/// After an update that was not applied: no shell comes, and the tab says so.
#[test]
fn a_shell_that_does_not_come_back_is_said_in_a_tab_taken_over() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let reply = oneshot::channel().0;
    rig.core.handle(Command::UpdateProceed { token: None, reply });
    p.disk.flush();
    rig.pump();
    let session = &mut rig.core.sessions[0];
    (session.pty, session.kept) = (None, None);
    (session.alive, session.stopped_by_product) = (false, true);
    *rig.backend.fail_all.lock().unwrap() = true;
    rig.core.update_resume();
    let mut client = rig.attach_to(&id);
    let shown = client.drain().into_iter().filter_map(|m| match m {
        Outbound::Binary(bytes) => Some(bytes),
        _ => None,
    });
    let shown = shown.collect::<Vec<_>>().concat();
    let shown = String::from_utf8_lossy(&shown);
    assert!(shown.contains("could not"), "{shown}");
}

/// The second audit of #403, 1: another page that ends the hold proves nothing
/// for a page that was never asked, or has not answered.
#[test]
fn a_page_types_only_after_an_answer_of_its_own() {
    let p = Persisted::new();
    let (mut rig, id) = unrecorded(&p);
    let mut page = Page::opens(&mut rig, &id);
    let mut silent = Page::opens(&mut rig, &id);
    page.resets(&mut rig, &id, None);
    writes(&mut rig, 0, IMAGE);
    let mut late = Page::opens(&mut rig, &id);
    assert!(late.asked.is_none());
    for viewing in [false, true] {
        let (session, client) = (id.clone(), silent.number());
        rig.core.handle(Command::Viewing {
            session,
            client,
            viewing,
        });
    }
    page.answers(&mut rig, &id);
    assert!(page.types(&mut rig, &id));
    assert_eq!(held(&mut rig, &id), None);
    for other in [&mut late, &mut silent] {
        other.reads(&mut rig, &id);
        assert!(!other.types(&mut rig, &id));
        assert_eq!(other.holds().last(), Some(&json!("image-size")));
    }
}

/// 2: asked again before the first state had come. What was printed in
/// between is shown once.
#[test]
fn output_between_two_questions_is_not_shown_twice() {
    let p = Persisted::new();
    let (mut rig, id) = unrecorded(&p);
    let mut page = Page::opens(&mut rig, &id);
    let terminal = rig.core.sessions[0].terminal.as_ref().unwrap();
    let stuck = terminal.stuck();
    page.printed.clear();
    for text in ["one ", "two ", "three"] {
        let (session, client) = (id.clone(), page.number());
        let key = None;
        rig.core.handle(Command::TerminalReset {
            session,
            client,
            key,
        });
        writes(&mut rig, 0, text.as_bytes());
    }
    drop(stuck);
    page.reads(&mut rig, &id);
    assert_eq!(page.printed, b"one two three");
    page.answers(&mut rig, &id);
    assert_eq!(page.screen(), "three");
    assert!(page.types(&mut rig, &id));
    let mut second = Page::opens(&mut rig, &id);
    second.answers(&mut rig, &id);
    assert_eq!(second.screen(), "three");
}

/// 3: what a page is told of the hold is true of that page.
#[test]
fn a_page_that_is_barred_is_told_so_until_it_is_not() {
    let p = Persisted::new();
    let (mut rig, id) = unrecorded(&p);
    let mut wrong = Page::opens(&mut rig, &id);
    let mut right = Page::opens(&mut rig, &id);
    writes(&mut rig, 0, b"\x1bcnew");
    wrong.is_asked(&mut rig, &id);
    right.is_asked(&mut rig, &id);
    let mut other = wrong.asked.clone().unwrap().1;
    other["app_cursor"] = json!(true);
    wrong.answers_with(&mut rig, &id, other.clone());
    // The first one to answer is wrong; the other one still counts.
    right.answers(&mut rig, &id);
    assert_eq!(right.holds(), [Json::Null]);
    assert!(right.types(&mut rig, &id));
    wrong.reads(&mut rig, &id);
    assert_eq!(wrong.holds(), ["state-mismatch"]);
    assert!(!wrong.types(&mut rig, &id));
    // Its hold ends while a page waits for a state that nobody has.
    let (mut rig, id) = unrecorded(&Persisted::new());
    let mut right = Page::opens(&mut rig, &id);
    writes(&mut rig, 0, b"\x1bcnew");
    right.is_asked(&mut rig, &id);
    writes(&mut rig, 0, IMAGE);
    let mut late = Page::attaches(&mut rig, &id);
    let (case, state) = right.asked.take().unwrap();
    let (session, client) = (id.clone(), right.number());
    rig.core.handle(Command::TerminalAnswer {
        session,
        client,
        case,
        state: follow::theirs(&state.to_string()),
    });
    late.reads(&mut rig, &id);
    assert!(late.hello.get("input_held").is_none());
    assert_eq!(late.holds(), ["image-size"]);
    assert!(!late.types(&mut rig, &id));
    // A reset of which one page shows something else is not over with that.
    let mut wrong = Page::opens(&mut rig, &id);
    wrong.resets(&mut rig, &id, None);
    late.reads(&mut rig, &id);
    wrong.answers_with(&mut rig, &id, other.clone());
    assert_eq!(held(&mut rig, &id), Some("resetting"));
    late.answers(&mut rig, &id);
    assert!(late.types(&mut rig, &id) && !wrong.types(&mut rig, &id));
    assert_eq!(wrong.holds().last(), Some(&json!("state-mismatch")));
    // Of which all do, it is.
    drop((late, right));
    for client in rig.core.sessions[0].clients.iter().map(|c| c.0).collect::<Vec<_>>() {
        if client != wrong.number() {
            let session = id.clone();
            rig.core.handle(Command::Detach { session, client });
        }
    }
    wrong.resets(&mut rig, &id, None);
    wrong.answers_with(&mut rig, &id, other);
    assert_eq!(held(&mut rig, &id), Some("restart-needed"));
    wrong.resets(&mut rig, &id, None);
    wrong.answers(&mut rig, &id);
    assert!(wrong.types(&mut rig, &id));
    assert_eq!(wrong.holds().last(), Some(&Json::Null));
}

/// Another shell in the tab: whatever a page showed or was told is over.
#[test]
fn a_new_program_frees_the_pages_of_its_tab() {
    let p = Persisted::new();
    let (mut rig, id) = unrecorded(&p);
    let mut page = Page::opens(&mut rig, &id);
    let session = rig.core.session_mut(&id).unwrap();
    session.follow_program();
    page.is_asked(&mut rig, &id);
    assert_eq!(page.heard("terminal_step"), [json!({"type": "terminal_step", "what": {"below": true}})]);
    assert!(!page.types(&mut rig, &id));
    page.answers(&mut rig, &id);
    assert_eq!(page.holds(), [Json::Null]);
    assert!(page.types(&mut rig, &id));
}

/// The third audit of #403, 1: an answer about the program before says nothing
/// of the one there is now.
#[test]
fn an_answer_about_the_program_before_frees_no_page() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let mut page = Page::opens(&mut rig, &id);
    let mut late = Page::attaches(&mut rig, &id);
    rig.core.session_mut(&id).unwrap().follow_program();
    page.answers(&mut rig, &id);
    assert!(!page.types(&mut rig, &id));
    // The history of the one that was attaching says where it begins; the
    // other one is told.
    writes(&mut rig, 0, b"$ ");
    late.reads(&mut rig, &id);
    page.is_asked(&mut rig, &id);
    for page in [&mut page, &mut late] {
        let below = json!({"type": "terminal_step", "what": {"below": true}});
        assert_eq!(page.all.iter().filter(|m| **m == below).count(), 1);
        page.is_asked(&mut rig, &id);
        page.answers(&mut rig, &id);
        assert!(page.types(&mut rig, &id));
        assert_eq!(page.screen().trim_start(), "$");
    }
}

/// 3: the way out of a tab that nobody follows any more.
#[test]
fn a_new_program_is_followed_again() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let mut page = Page::opens(&mut rig, &id);
    let session = rig.core.session_mut(&id).unwrap();
    session.terminal.as_mut().unwrap().dies();
    page.resets(&mut rig, &id, None);
    assert_eq!(held(&mut rig, &id), Some("restart-needed"));
    page.asked = None;
    rig.core.session_mut(&id).unwrap().follow_program();
    page.is_asked(&mut rig, &id);
    page.answers(&mut rig, &id);
    assert!(page.types(&mut rig, &id));
    assert_eq!(page.holds().last(), Some(&Json::Null));
}

/// The first of two resets was not possible, inside a sequence: the second
/// one counts.
#[test]
fn a_reset_that_fails_takes_no_later_one_with_it() {
    let p = Persisted::new();
    let (mut rig, id) = unrecorded(&p);
    let mut page = Page::opens(&mut rig, &id);
    let stuck = rig.core.sessions[0].terminal.as_ref().unwrap().stuck();
    writes(&mut rig, 0, b"\x1b[3");
    let press = |rig: &mut Rig, page: &Page| {
        let (session, client) = (id.clone(), page.number());
        let key = None;
        rig.core.handle(Command::TerminalReset {
            session,
            client,
            key,
        });
    };
    press(&mut rig, &page);
    writes(&mut rig, 0, b"1m");
    press(&mut rig, &page);
    drop(stuck);
    page.is_asked(&mut rig, &id);
    page.answers(&mut rig, &id);
    assert_eq!(held(&mut rig, &id), None);
    assert!(page.types(&mut rig, &id));
}

/// The fourth audit of #403, 1: more output than the history keeps comes
/// between the state and the page's turn.
#[test]
fn a_page_misses_nothing_of_much_output() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    rig.core.cfg.scrollback_cap = 300;
    let mut served = Page::opens(&mut rig, &id);
    served.answers(&mut rig, &id);
    served.printed.clear();
    let stuck = rig.core.sessions[0].terminal.as_ref().unwrap().stuck();
    // One page comes inside a sequence, whose rest comes later.
    writes(&mut rig, 0, b"\x1b[?1049");
    let mut page = Page::attaches(&mut rig, &id);
    writes(&mut rig, 0, b"l\x1b[?1000l\x1b[rSTART\r\n");
    for n in 0..100 {
        writes(&mut rig, 0, format!("line {n:03}\r\n").as_bytes());
    }
    drop(stuck);
    page.is_asked(&mut rig, &id);
    served.reads(&mut rig, &id);
    let of = |page: &Page| String::from_utf8_lossy(&page.printed).into_owned();
    let (all, its) = (of(&served), of(&page));
    assert!(all.starts_with("\x1b[?1049l") && all.ends_with("line 099\r\n"));
    assert!(its.ends_with(&all), "{its:?}");
    // (More came since the state than is kept: it is not told a wrong count.)
    assert_eq!((page.escapes, served.escapes.is_some()), (None, true));
    page.answers(&mut rig, &id);
    assert!(page.types(&mut rig, &id));
    let state = |page: &Page| page.terminal.as_ref().unwrap().state().unwrap().1;
    assert_eq!(state(&page).on_page(), state(&served).on_page());
}

/// Of a sequence longer than what is kept there is no state before its end.
#[test]
fn a_page_inside_a_very_long_sequence_waits_for_its_end() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    writes(&mut rig, 0, b"\x1b]52;c;");
    for _ in 0..5 {
        writes(&mut rig, 0, &[b'A'; 1024 * 1024]);
    }
    let mut page = Page::opens(&mut rig, &id);
    assert!(page.asked.is_none());
    assert_eq!(page.holds(), ["state-too-large"]);
    assert!(!page.types(&mut rig, &id));
    writes(&mut rig, 0, b"\x07\x1b[?1049lend");
    page.is_asked(&mut rig, &id);
    page.answers(&mut rig, &id);
    assert_eq!(page.holds().last(), Some(&Json::Null));
    assert!(page.types(&mut rig, &id));
}

/// Its recommendations: a page of a new program is not left with nothing when
/// that one cannot be followed.
#[test]
fn a_new_program_that_cannot_be_followed_is_shown() {
    for dies in [false, true] {
        a_new_program_is_too_large(dies);
    }
}
/// `dies`: nobody followed the one before any more, either.
fn a_new_program_is_too_large(dies: bool) {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let mut page = Page::opens(&mut rig, &id);
    page.answers(&mut rig, &id);
    resize(&mut rig, &id, 1066, 308);
    let mut late = Page::attaches(&mut rig, &id);
    if dies {
        rig.core.sessions[0].terminal.as_mut().unwrap().dies();
        // (What that one says at its end is over before the new program.)
        for _ in 0..60 {
            rig.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    rig.core.session_mut(&id).unwrap().follow_program();
    writes(&mut rig, 0, b"$ ");
    for page in [&mut page, &mut late] {
        let until = Instant::now() + Duration::from_secs(20);
        while page.holds().last() != Some(&json!("state-too-large")) {
            assert!(Instant::now() < until, "{:?}", page.all);
            rig.pump();
            page.reads(&mut rig, &id);
        }
        assert!(page.printed.ends_with(b"$ "));
        assert!(!page.types(&mut rig, &id));
    }
}

/// A reset is not possible inside a sequence: the pages are told what there
/// is without it.
#[test]
fn pages_know_the_terminal_after_a_reset_that_failed() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    let mut rig = after(&p, rig, here);
    let mut wrong = Page::opens(&mut rig, &id);
    let mut other = Page::opens(&mut rig, &id);
    let mut state = wrong.asked.as_ref().unwrap().1.clone();
    state["paste"] = json!(false);
    wrong.answers_with(&mut rig, &id, state);
    other.answers(&mut rig, &id);
    wrong.holds();
    writes(&mut rig, 0, b"\x1b[3");
    wrong.resets(&mut rig, &id, None);
    for page in [&mut wrong, &mut other] {
        page.is_asked(&mut rig, &id);
        page.answers(&mut rig, &id);
        assert!(page.types(&mut rig, &id));
    }
}

/// The third audit of #403, 2: the program resets the terminal while the
/// person's reset waits for a page that does not answer.
#[test]
fn a_program_that_resets_during_a_reset_is_asked_about() {
    let p = Persisted::new();
    let (mut rig, id) = unrecorded(&p);
    let mut page = Page::opens(&mut rig, &id);
    page.resets(&mut rig, &id, None);
    page.asked = None; // (its answer is lost)
    writes(&mut rig, 0, IMAGE);
    writes(&mut rig, 0, b"\x1bcnew");
    page.is_asked(&mut rig, &id);
    page.answers(&mut rig, &id);
    assert_eq!(held(&mut rig, &id), None);
    assert!(page.types(&mut rig, &id));
    assert_eq!(page.screen(), "new");
}

/// The audit of #403 by another one, 1: what an earlier page may have answered
/// is history when the next one sees it.
#[test]
fn what_was_answered_before_the_host_was_lost_is_not_asked_again() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    save(&mut rig, &p);
    // (This was never saved.)
    writes(&mut rig, 0, b"\x1b[6nasked");
    for _ in 0..50 {
        writes(&mut rig, 0, b"\x1b[2;2Hmore ");
    }
    let mut rig = begins(&p, rig, here);
    let mut page = Page::attaches(&mut rig, &id);
    std::thread::sleep(Duration::from_millis(50));
    rig.pump();
    assert!(page.client.as_mut().unwrap().drain().is_empty(), "it waits");
    // The rest comes, and more than that.
    comes(&mut rig, 0);
    writes(&mut rig, 0, b"\x1b[c");
    page.is_asked(&mut rig, &id);
    page.answers(&mut rig, &id);
    let state = page.all.iter().position(|m| m["type"] == "terminal_state").unwrap();
    let said = |of: &[Json]| of.iter().filter_map(Json::as_str).collect::<String>();
    let (history, news) = (said(&page.all[..state]), said(&page.all[state..]));
    assert!(history.contains("\x1b[6nasked") && !news.contains("\x1b[6n"), "{news:?}");
    assert_eq!(news, "\x1b[c");
    assert!(page.types(&mut rig, &id));
}

/// Its holder has nothing more to say, or the program has ended: nobody waits
/// for ever.
#[test]
fn a_page_that_waits_for_the_rest_is_shown_the_tab_in_any_case() {
    for ends in [false, true] {
        let p = Persisted::new();
        let (mut rig, id) = at_work(&p);
        save(&mut rig, &p);
        writes(&mut rig, 0, b"rest");
        let mut rig = begins(&p, rig, here);
        let mut page = Page::attaches(&mut rig, &id);
        if ends {
            rig.emit(0, PtyEvent::Exited);
            let sent = page.client.as_mut().unwrap().drain();
            let hello = |m: &Outbound| matches!(m, Outbound::Text(t) if t.contains(r#""type":"session""#));
            assert!(sent.iter().any(hello), "{sent:?}");
            continue;
        }
        let session = id.clone();
        rig.core.handle(Command::TerminalBehind { session });
        page.is_asked(&mut rig, &id);
        page.answers(&mut rig, &id);
        comes(&mut rig, 0);
        page.reads(&mut rig, &id);
        assert!(page.printed.ends_with(b"filerest"));
        assert!(page.types(&mut rig, &id));
    }
}

/// The fifth audit, 1: another host takes the tab over inside a sequence, and
/// knows nothing of the terminal. A reset is not possible before its rest.
#[test]
fn a_reset_waits_for_the_rest_of_a_sequence_from_before_the_host() {
    let p = Persisted::new();
    let (mut rig, id) = at_work(&p);
    writes(&mut rig, 0, b"\x1b[?10");
    save(&mut rig, &p);
    for file in states(&rig, 0) {
        std::fs::remove_file(file).unwrap();
    }
    let mut rig = after(&p, rig, here);
    let mut page = Page::opens(&mut rig, &id);
    page.resets(&mut rig, &id, None);
    assert_eq!(held(&mut rig, &id), Some("restart-needed"));
    writes(&mut rig, 0, b"49hrest");
    page.resets(&mut rig, &id, None);
    page.is_asked(&mut rig, &id);
    page.answers(&mut rig, &id);
    assert!(page.types(&mut rig, &id));
    assert_eq!(page.screen().trim(), "");
}

/// The seventh audit: pages leave, lose their connection and come while the
/// rest of the output is on its way, in pieces; one even asks for a reset.
#[test]
fn pages_come_and_go_while_the_rest_is_on_its_way() {
    let piece = |rig: &mut Rig| {
        let next = holder(rig, 0).output.lock().unwrap().next(17_000);
        let crate::supervisor::output::Next::Chunk(chunk) = next else {
            panic!("no piece")
        };
        rig.emit(0, PtyEvent::Kept(Box::new(chunk)));
    };
    for (unknown, loss) in [(false, false), (false, true), (true, false), (true, true)] {
        let p = Persisted::new();
        let (mut rig, id) = at_work(&p);
        save(&mut rig, &p);
        for file in states(&rig, 0).into_iter().filter(|_| unknown) {
            std::fs::remove_file(file).unwrap();
        }
        for i in 0..100 {
            let line = format!("word{i:03} {}\r\n\x1b[6n", "x".repeat(400));
            writes(&mut rig, 0, line.as_bytes());
        }
        writes(&mut rig, 0, b"\x1bcEND");
        let mut rig = begins(&p, rig, here);
        let mut first = Page::attaches(&mut rig, &id);
        let gone = Page::attaches(&mut rig, &id);
        piece(&mut rig);
        let (session, client) = (id.clone(), gone.number());
        rig.core.handle(Command::Detach { session, client });
        let stuck = rig.core.sessions[0].terminal.as_ref().unwrap().stuck();
        for viewing in [false, true] {
            let (session, client) = (id.clone(), first.number());
            rig.core.handle(Command::Viewing { session, client, viewing });
            let (session, client) = (id.clone(), first.number());
            rig.core.handle(Command::TerminalReset { session, client, key: None });
            if viewing && loss {
                rig.core.terminal_lost(&id);
            }
        }
        piece(&mut rig);
        drop(stuck);
        let mut second = Page::attaches(&mut rig, &id);
        std::thread::sleep(Duration::from_millis(20));
        rig.pump();
        for page in [&mut first, &mut second] {
            assert!(page.client.as_mut().unwrap().drain().is_empty());
        }
        comes(&mut rig, 0);
        writes(&mut rig, 0, b"\x1b[c");
        for page in [&mut first, &mut second] {
            page.is_asked(&mut rig, &id);
            let state = page.all.iter().position(|m| m["type"] == "terminal_state").unwrap();
            let said = |of: &[Json]| of.iter().filter_map(Json::as_str).collect::<String>();
            assert!(!said(&page.all[state..]).contains("\x1b[6n"));
            let all = said(&page.all);
            assert_eq!(all.matches("\x1b[c").count(), 1);
            for i in 0..100 {
                assert_eq!(all.matches(&format!("word{i:03}")).count(), 1);
            }
            page.answers(&mut rig, &id);
            assert!(page.types(&mut rig, &id));
            assert_eq!(page.screen(), "END");
        }
    }
}

/// The tab is closed, or its shell started again, before the rest has come.
#[test]
fn a_page_that_waits_hears_what_becomes_of_the_tab() {
    let waits = || {
        let p = Persisted::new();
        let (mut rig, id) = at_work(&p);
        save(&mut rig, &p);
        writes(&mut rig, 0, b"rest");
        let mut rig = begins(&p, rig, here);
        let page = Page::attaches(&mut rig, &id);
        (p, rig, id, page)
    };
    let (_p, mut rig, _, mut page) = waits();
    rig.core.close_tab(0, ClosedBy::Tab);
    let sent = page.client.as_mut().unwrap().drain();
    assert!(matches!(&sent[..], [Outbound::Text(t), Outbound::Close] if t.contains("closed")), "{sent:?}");

    let (_p, mut rig, _, mut page) = waits();
    rig.core.shutdown();
    let sent = page.client.as_mut().unwrap().drain();
    // (It ends every terminal: the next server has another shell in the tab.)
    let renewed = Outbound::Text(RENEWED_MSG.into());
    assert!(matches!(&sent[..], [Outbound::Binary(_), said, Outbound::Close] if *said == renewed), "{sent:?}");

    let (_p, mut rig, _, mut page) = waits();
    assert_eq!(rig.core.stop_serving(), Some(true));
    assert_eq!(page.client.as_mut().unwrap().drain(), [Outbound::Close]);

    // An update that does not come about leaves what follows the output.
    let (_p, mut rig, id, mut page) = waits();
    rig.core.handle(Command::UpdateDisconnect { reply: oneshot::channel().0 });
    let sent = page.client.as_mut().unwrap().drain();
    assert!(matches!(&sent[..], [Outbound::Text(t), Outbound::Close] if t.contains("updating")), "{sent:?}");
    let (session, client) = (id.clone(), page.number());
    rig.core.handle(Command::Detach { session, client });
    let mut page = Page::attaches(&mut rig, &id);
    rig.core.session_mut(&id).unwrap().follow_program();
    page.is_asked(&mut rig, &id);
    page.answers(&mut rig, &id);
    assert!(page.types(&mut rig, &id));

    // Its shell is started anew: the page comes back by itself.
    let (_p, mut rig, id, mut page) = waits();
    rig.core.session_mut(&id).unwrap().apply_launch(None);
    let sent = page.client.as_mut().unwrap().drain();
    assert_eq!(sent, [Outbound::Text(RENEWED_MSG.into()), Outbound::Close]);

    // Its new shell turned out to be one that no holder keeps.
    let (_p, mut rig, id, mut page) = waits();
    rig.core.pty_not_kept(&id);
    let sent = page.client.as_mut().unwrap().drain();
    assert!(matches!(&sent[..], [Outbound::Text(t), Outbound::Binary(_), ..] if t.contains("\"session\"")), "{sent:?}");
    assert!(rig.core.sessions[0].terminal.is_none() == rig.core.sessions[0].kept.is_none());

    // None came.
    let (_p, mut rig, id, mut page) = waits();
    rig.core.pty_not_started(&id, "no such program");
    let sent = page.client.as_mut().unwrap().drain();
    assert!(matches!(&sent[..], [Outbound::Text(t), Outbound::Binary(b), ..] if t.contains("\"alive\":false") && String::from_utf8_lossy(b).contains("no such program")), "{sent:?}");
    assert!(rig.core.sessions[0].terminal.is_none());

    let (_p, mut rig, id, mut page) = waits();
    rig.core.session_mut(&id).unwrap().follow_program();
    page.is_asked(&mut rig, &id);
    page.answers(&mut rig, &id);
    assert!(page.types(&mut rig, &id));
}

/// The program goes on after the server was killed. What it asked before the
/// last save is never answered again; what comes again after it is counted,
/// and the page is not told that a shell is just starting (BT-009 FR-53).
#[test]
fn what_a_kept_program_asked_before_the_crash_has_no_shell_that_is_starting() {
    let p = Persisted::new();
    let mut rig = started(&p);
    let id = rig.attach_new().session();
    writes(&mut rig, 0, b"$ \x1b[6n");
    save(&mut rig, &p);
    writes(&mut rig, 0, b"\x1b[6nover\r\n$ ");
    let mut rig = after(&p, rig, here);
    let mut page = Page::opens(&mut rig, &id);
    let hello = page.hello.clone();
    assert_eq!((&hello["escapes"], &hello["starting"], &hello["answer_after"]), (&1.into(), &false.into(), &0.into()));
    let answer = |asked, data: &[u8]| WsInput { data: data.to_vec(), auto: true, asked: Some(asked), ..Default::default() };
    let client = page.number();
    // (Nothing is taken from a page before it has shown the state.)
    rig.core.ws_input(&id, client, answer(1, b"early"));
    page.answers(&mut rig, &id);
    rig.core.ws_input(&id, client, answer(0, b"saved"));
    writes(&mut rig, 0, b"\x1b[6n");
    rig.core.ws_input(&id, client, answer(2, b"live"));
    assert_eq!(rig.ops(0, 1), [PtyOp::Write(b"live".to_vec())]);
}

/// The server is replaced while a question is half out. Its end is new output,
/// and nobody has answered it. What was asked in front of it stays so.
#[test]
fn a_question_that_the_save_cut_in_two_is_answered() {
    // (What can be the start of an image is not passed on yet, nor saved.)
    let cuts = [(&b"\x1b[6"[..], &b"n"[..], -1), (b"\x1b", b"[6n", 0), (b"\x1b]11;?\x1b", b"\\", 0)];
    for (cut, rest, before) in cuts {
        let p = Persisted::new();
        let mut rig = started(&p);
        let id = rig.attach_new().session();
        writes(&mut rig, 0, b"\x1b[5n");
        writes(&mut rig, 0, cut);
        save(&mut rig, &p);
        let mut rig = after(&p, rig, here);
        let mut page = Page::opens(&mut rig, &id);
        page.answers(&mut rig, &id);
        assert_eq!((&page.hello["escapes"], &page.hello["answer_after"]), (&json!(before), &json!(before)));
        writes(&mut rig, 0, rest);
        page.reads(&mut rig, &id);
        let answer = |asked, data: &[u8]| WsInput { data: data.to_vec(), auto: true, asked, ..Default::default() };
        rig.core.ws_input(&id, page.number(), answer(Some(before), b"saved"));
        rig.core.ws_input(&id, page.number(), answer(page.escapes, b"open"));
        rig.core.ws_input(&id, page.number(), answer(page.escapes, b"again"));
        let last = WsInput { data: b"typed".to_vec(), ..Default::default() };
        rig.core.ws_input(&id, page.number(), last);
        assert_eq!(rig.ops(0, 2), [PtyOp::Write(b"open".to_vec()), PtyOp::Write(b"typed".to_vec())]);
    }
}
