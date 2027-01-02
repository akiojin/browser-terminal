// A random model of the pages of one tab: each of them follows what it is sent
// as a page does, answers late, wrongly or not at all, goes away and comes
// back, while the program prints, resets, loses output and is started anew,
// the size and the lock change, and saves overlap and other hosts take over.
// (Written for the third audit of #403, extended for the fourth.)
use std::collections::{BTreeMap, VecDeque};

struct Rng(u64);
impl Rng {
    fn n(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545F4914F6CDD1D) >> 33) as usize % n
    }
    fn one_in(&mut self, n: usize) -> bool {
        self.n(n) == 0
    }
}
/// What can be read, in order: ASCII letters printed, '|' where another program begins.
#[derive(Clone, Default)]
struct Vis {
    st: u8, // 0 ground 1 esc 2 csi 3 osc 4 another string
    out: String,
}
impl Vis {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.st = match (self.st, b) {
                (0, 0x1b) => 1,
                (0, 0x21..=0x7e) => {
                    self.out.push(b as char);
                    0
                }
                (0, _) => 0,
                (1, b'[') => 2,
                (1, b']') => 3,
                (1, b'P' | b'X' | b'^' | b'_') => 4,
                (1, 0x1b) => 1,
                (1, _) => 0,
                (2, 0x40..=0x7e) => 0,
                (2, 0x1b) => 1,
                (2, _) => 2,
                // (BT-009 FR-54.)
                (3, 7) | (3.., 0x18 | 0x1a) => 0,
                (3.., 0x1b) => 1,
                (string, _) => string,
            }
        }
    }
    fn below(&mut self) {
        if !self.out.ends_with('|') {
            self.out.push('|');
        }
    }
}
/// A terminal with the image's bytes left out (nobody but the server's
/// follower minds them).
struct Term {
    of: Follower,
    raw: Vec<u8>,
}
impl Term {
    fn new(of: Follower) -> Self {
        Self { of, raw: vec![] }
    }
    fn flush(&mut self) {
        let mut raw = std::mem::take(&mut self.raw);
        while let Some(i) = raw.windows(IMAGE.len()).position(|w| w == IMAGE) {
            raw.drain(i..i + IMAGE.len());
        }
        self.of.feed(&raw);
    }
    fn feed(&mut self, b: &[u8]) {
        self.raw.extend(b);
    }
    fn is_whole(&mut self) -> bool {
        self.flush();
        self.of.safe() == self.of.read()
    }
    fn state(&mut self) -> State {
        self.flush();
        self.of.state().unwrap().1
    }
    /// As src/ui.html does it: the modes stay.
    fn page_below(&mut self) {
        let state = serde_json::to_value(self.state()).unwrap();
        let mut s = state;
        let rows = s["rows"].as_u64().unwrap();
        s["main"] = Json::Array(vec![json!({}); rows as usize]);
        s["tail"] = json!([]);
        s["alt"] = Json::Null;
        s["last"] = Json::Null;
        s["joined"] = json!(false);
        s["cursor"]["x"] = json!(0);
        s["cursor"]["y"] = json!(rows - 1);
        s["cursor"]["pending"] = json!(false);
        if let Ok(s) = State::decode(s.to_string().as_bytes()) {
            self.of = Follower::resume(&s, 0).unwrap();
        }
    }
}
enum Up {
    Answer(u64, String),
    Reset,
}
struct Page {
    name: usize,
    c: Client,
    term: Term,
    vis: Vis,
    up: VecDeque<Up>,
    bar: Option<String>,
    /// Another size than the tab's since it was told the state.
    loose: bool,
    /// Asked, and what it answered has not come to the server.
    away: bool,
    plain: bool,
    wrong: usize,
    told: Vec<String>,
}
impl Page {
    fn id(&self) -> u64 {
        self.c.attached.as_ref().unwrap().client
    }
}

pub struct Run {
    rng: Rng,
    rig: Rig,
    id: String,
    spawn: usize,
    truth: Term,
    vis: Vis,
    p: Persisted,
    /// What the last save has: the truth, what can be read, its end, whether it was known.
    saved: Option<(Follower, Vis, u64, bool)>,
    dirty: bool,
    cap: Option<usize>,
    key: Option<String>,
    sizes: usize,
    hosts: usize,
    marks: usize,
    pages: Vec<Page>,
    stuck: Option<mpsc::Sender<()>>,
    words: usize,
    rest: Vec<u8>,
    trace: Vec<String>,
    names: usize,
    dead: bool,
    /// Where programs began went with a follower.
    forgot: bool,
    shells: usize,
    pub bad: BTreeMap<&'static str, String>,
    on: Vec<String>,
}
use std::sync::mpsc;

impl Run {
    fn note(&mut self, s: String) {
        self.trace.push(s);
    }
    fn is_on(&self, what: &str) -> bool {
        self.on.iter().any(|o| o == what)
    }
    fn fails(&mut self, what: &'static str, detail: String) {
        if !self.bad.contains_key(what) {
            self.note(format!("!! {what}: {detail}"));
            self.bad.insert(what, detail);
        }
    }
    pub fn new(seed: u64, p: Persisted, on: Vec<String>) -> Self {
        let mut rng = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
        for _ in 0..4 { rng.n(2); }
        let has = |what: &str| on.iter().any(|o| o == what);
        let (mut rig, id) = match rng.n(4) {
            0 | 1 => unrecorded(&p),
            2 if has("host") => at_work(&p),
            _ => {
                let (mut rig, id) = at_work(&p);
                save(&mut rig, &p);
                (after(&p, rig, here), id)
            }
        };
        let cap = (has("cap") && rng.one_in(2)).then(|| 40 + rng.n(300));
        if let Some(cap) = cap { rig.core.cfg.scrollback_cap = cap }
        let end = rig.core.sessions[0].end();
        let bytes = rig.core.sessions[0].history_to(end, 1 << 20).1;
        let (cols, rows) = rig.core.sessions[0].size;
        let mut truth = Term::new(Follower::new(cols, rows));
        truth.feed(&bytes);
        truth.flush();
        let mut vis = Vis::default();
        vis.feed(&bytes);
        Self {
            rng, rig, id, truth, vis, p, saved: None, dirty: true, cap, key: None, sizes: 0, hosts: 0, marks: 0,
            spawn: 0,
            pages: vec![],
            stuck: None,
            words: 0,
            rest: vec![],
            trace: vec![],
            names: 0,
            dead: false,
            forgot: false,
            shells: 0,
            bad: BTreeMap::new(),
            on,
        }
    }
    fn terminal(&self) -> &follow::Terminal {
        self.rig.core.sessions[0].terminal.as_ref().unwrap()
    }
    /// One command that waits for the coordinator.
    fn one(&mut self) -> bool {
        let Ok(cmd) = self.rig.rx.try_recv() else { return false };
        let what = match &cmd {
            Command::KeptOutput { data, .. } => {
                let data = data.data.clone();
                self.truth.feed(&data);
                self.vis.feed(&data);
                format!("  output taken {:?}", String::from_utf8_lossy(&data))
            }
            Command::TerminalNow { clients, turn, now, .. } => {
                format!("  now turn {turn} for {clients:?}: {}", now.is_some())
            }
            Command::TerminalKnown { .. } => "  known".into(),
            _ => "  other".into(),
        };
        self.note(what);
        self.rig.core.handle(cmd);
        true
    }
    fn all(&mut self) {
        while self.one() {}
    }
    fn emit(&mut self, bytes: &[u8]) {
        if bytes.is_empty() { return }
        let h = holder(&self.rig, self.spawn);
        h.output.lock().unwrap().push(bytes);
        loop {
            let next = h.output.lock().unwrap().next(usize::MAX);
            let crate::supervisor::output::Next::Chunk(chunk) = next else { break };
            (self.rig.backend.spawns.lock().unwrap()[self.spawn].sink)(PtyEvent::Kept(Box::new(chunk)));
        }
    }
    fn word(&mut self) -> Vec<u8> {
        self.words += 1;
        // Letters only: never the end of anything unless something is open.
        let mut n = self.words;
        let mut s = String::new();
        for _ in 0..3 {
            s.push((b'a' + (n % 26) as u8) as char);
            n /= 26;
        }
        format!("{} ", s.to_uppercase()).into_bytes()
    }
    fn prints(&mut self) {
        if !self.rest.is_empty() {
            let rest = std::mem::take(&mut self.rest);
            self.note(format!("prints the rest {:?}", String::from_utf8_lossy(&rest)));
            return self.emit(&rest);
        }
        let pick = self.rng.n(20);
        let bytes = match pick {
            0..=6 => self.word(),
            7 => [self.word(), b"\r\n".to_vec()].concat(),
            8 => b"\x1b[?1000h".to_vec(),
            9 => b"\x1b[?1h".to_vec(),
            10 => b"\x1b[?1l\x1b[?1000l".to_vec(),
            11 => b"\x1b[?1049h".to_vec(),
            12 => b"\x1b[?1049l".to_vec(),
            13 => "あ".as_bytes().to_vec(),
            14 => b"\x1b[31m".to_vec(),
            15 | 16 => [b"\x1bc".to_vec(), self.word()].concat(),
            17 => b"\x1b]0;title\x07".to_vec(),
            _ if self.is_on("image") => {
                self.note("prints an image".into());
                return self.emit(IMAGE);
            }
            _ => self.word(),
        };
        let cut = if self.is_on("cut") && self.rng.one_in(3) { 1 + self.rng.n(bytes.len()) } else { bytes.len() };
        self.rest = bytes[cut.min(bytes.len())..].to_vec();
        self.note(format!("prints {:?} (rest {})", String::from_utf8_lossy(&bytes[..cut]), self.rest.len()));
        self.emit(&bytes[..cut]);
    }
    fn attaches(&mut self) {
        let c = self.rig.attach_to(&self.id.clone());
        self.names += 1;
        let name = self.names;
        self.note(format!("page {name} attaches as {}", c.attached.as_ref().unwrap().client));
        self.pages.push(Page {
            name, c,
            term: Term::new(Follower::new(30, 6)),
            vis: Vis::default(),
            up: VecDeque::new(),
            bar: None,
            away: false,
            loose: self.sizes + self.shells > 0 || self.cap.is_some(),
            plain: false,
            wrong: 0,
            told: vec![],
        });
    }
    /// A page takes one message.
    fn reads(&mut self, i: usize, honest: bool) -> bool {
        if self.pages[i].away { return false }
        let Some(sent) = self.pages[i].c.rx.try_recv() else { return false };
        let lie = if honest { 9 } else { self.rng.n(8) };
        let page = &mut self.pages[i];
        let mut line = format!("  page {} gets ", page.name);
        match sent {
            Outbound::Binary(b) => {
                line += &format!("{:?}", String::from_utf8_lossy(&b));
                page.term.feed(&b);
                page.vis.feed(&b);
            }
            Outbound::Text(t) => {
                let m: Json = serde_json::from_str(&t).unwrap();
                let size = |s: &Json| (s[0].as_u64().unwrap() as u16, s[1].as_u64().unwrap() as u16);
                match m["type"].as_str().unwrap() {
                    "session" => {
                        page.plain = m.get("terminal").is_none();
                        let (c, r) = if page.plain { (30, 6) } else { size(&m["terminal"]) };
                        page.term = Term::new(Follower::new(c, r));
                        page.vis = Vis::default();
                        page.bar = m["input_held"].as_str().map(str::to_owned);
                        line += &format!("hello plain {} held {:?}", page.plain, page.bar);
                    }
                    "replay_end" => {
                        page.term.page_below();
                        line += "replay_end";
                    }
                    "terminal_step" => {
                        line += &m.to_string();
                        page.term.flush();
                        if m["what"]["size"].is_array() {
                            let (c, r) = size(&m["what"]["size"]);
                            page.term.of.resize(c, r);
                        } else if m["what"]["below"] == true {
                            page.term.page_below();
                            page.vis.below();
                        } else {
                            let (c, r) = page.term.state().size();
                            page.term.of = Follower::new(c, r);
                        }
                    }
                    "terminal_state" => {
                        let mut state = m["state"].clone();
                        let case = m["case"].as_u64().unwrap();
                        page.term.raw.clear();
                        let mut answer = state.to_string();
                        if lie == 0 {
                            state["app_cursor"] = json!(!state["app_cursor"].as_bool().unwrap());
                            answer = state.to_string();
                            page.wrong += 1;
                        } else if lie == 1 {
                            answer = "\"none\"".into();
                        }
                        line += &format!("state {case} lie {lie}");
                        let s = State::decode(state.to_string().as_bytes()).unwrap();
                        page.term.of = Follower::resume(&s, 0).unwrap();
                        page.vis.st = 0;
                        page.loose = s.size() != self.rig.core.sessions[0].size;
                        page.up.push_back(Up::Answer(case, answer));
                    }
                    "terminal_hold" => {
                        page.bar = m["why"].as_str().map(str::to_owned);
                        page.told.push(m["why"].to_string());
                        line += &format!("hold {:?}", page.bar);
                    }
                    other => line += other,
                }
            }
            _ => line += "?",
        }
        self.note(line);
        true
    }
    /// What a page has sent comes.
    fn hears(&mut self, i: usize) -> bool {
        let Some(up) = self.pages[i].up.pop_front() else { return false };
        let (client, name, session) = (self.pages[i].id(), self.pages[i].name, self.id.clone());
        match up {
            Up::Answer(case, state) => {
                self.note(format!("page {name}'s answer to {case} comes"));
                let state = follow::theirs(&state);
                self.rig.core.handle(Command::TerminalAnswer { session, client, case, state });
            }
            Up::Reset => {
                let does = !self.rig.core.sessions[0].takes_input_of(client);
                let key = if self.rng.one_in(6) { None } else { self.key.clone() };
                let does = does && self.rig.core.sessions[0].lock.as_ref().is_none_or(|l| l.accepts(key.as_deref()));
                self.marks += 1;
                self.note(format!("page {name}'s reset comes, does {does}"));
                self.rig.core.handle(Command::TerminalReset { session, client, key });
                if does && !self.dead {
                    self.truth.flush();
                    self.truth.of.restart();
                }
            }
        }
        true
    }
    fn loses(&mut self) {
        if !self.truth.is_whole() { return }
        self.note("output is lost".into());
        // What the program set in it, nobody knows.
        self.truth.of.feed(b"\x1b[?1006h\x1b[?2004h");
        let id = self.id.clone();
        self.rig.core.terminal_lost(&id);
    }
    /// Another size.
    fn sized(&mut self) {
        self.sizes += 1;
        self.marks += 1;
        self.dirty = true;
        let (cols, rows) = (8 + (self.sizes * 7 % 31) as u16, 2 + (self.sizes % 7) as u16);
        self.note(format!("the size is {cols} x {rows}"));
        let session = self.id.clone();
        self.rig.core.handle(Command::Resize { session, cols, rows });
        self.truth.flush();
        self.truth.of.resize(cols, rows);
        for page in &mut self.pages { page.loose = true }
        if !self.pages.is_empty() {
            let i = self.rng.n(self.pages.len());
            self.pages[i].term.flush();
            self.pages[i].term.of.resize(cols, rows);
        }
    }
    fn locks(&mut self) {
        let lock = self.rng.n(3) > 0;
        self.note(format!("another lock: {lock}"));
        let (lock, key) = lock.then(|| Lock::issue("line".into())).unzip();
        self.key = key;
        self.rig.core.sessions[0].lock = lock;
        self.rig.core.sessions[0].keep_lock();
        self.dirty = true;
    }
    fn saves(&mut self) {
        self.stuck = None;
        let known = !self.dead && follow_known(&self.rig);
        let id = self.id.clone();
        let hold = self.rng.one_in(3).then(|| self.p.hold_writes());
        for _ in 0..if hold.is_some() { 1 + self.rng.n(3) } else { 0 } {
            match self.rng.n(3) {
                0 => { self.rig.core.opened_saved(&id, false); self.rig.core.persist_timer_fired(); }
                _ => self.rig.core.persist_now(),
            }
            self.prints();
            for _ in 0..self.rng.n(4) { self.one(); }
        }
        let known = if hold.is_some() { !self.dead && follow_known(&self.rig) } else { known };
        self.rig.core.persist_now();
        self.truth.flush();
        let end = self.rig.core.sessions[0].end();
        self.saved = Some((self.truth.of.clone(), self.vis.clone(), end, known));
        self.dirty = false;
        drop(hold);
        self.p.disk.flush();
        self.note(format!("saved at {end}, known {known}"));
    }
    /// The host is killed, and another one takes over.
    fn host(&mut self) {
        if self.dead || self.hosts >= 4 { return }
        if self.dirty || self.rng.one_in(3) { self.saves() }
        self.hosts += 1;
        self.note("another host".into());
        self.stuck = None;
        self.pages.clear();
        let old = std::mem::replace(&mut self.rig, rig_with_cap(9));
        let id = self.id.clone();
        old.backend.holders.lock().unwrap().retain(|h| h.stays(&id));
        assert_eq!(old.backend.holders.lock().unwrap().len(), 1);
        self.spawn = 0;
        self.rig = begins(&self.p, old, here);
        // (Pages that come before the rest of the output.)
        for _ in 0..self.rng.n(3) {
            self.attaches();
        }
        comes(&mut self.rig, 0);
        let (of, vis, at, known) = self.saved.clone().unwrap();
        self.truth = Term::new(of);
        self.vis = vis;
        let session = &self.rig.core.sessions[0];
        if let Some(why) = &session.held { let why = why.clone(); self.fails("the seat was not found", why); return }
        let end = session.end();
        let (from, bytes) = session.history_to(end, 1 << 20);
        let tail = bytes[at as usize - from..].to_vec();
        self.truth.feed(&tail);
        self.vis.feed(&tail);
        let size = self.truth.of.state().map(|s| s.1.size());
        let is = self.rig.core.sessions[0].size;
        if size.is_ok_and(|s| s != is) { self.fails("another size after a host", format!("{size:?} {is:?}")) }
        let why = self.rig.core.sessions[0].input_held();
        if known && why.is_some() { self.fails("a state that was saved is not there", format!("{why:?}")) }
        if let Some(cap) = self.cap { self.rig.core.cfg.scrollback_cap = cap }
        for _ in 0..1 + self.rng.n(3) { self.attaches() }
    }
    fn new_shell(&mut self) {
        self.dirty = true;
        self.marks += 1;
        if self.shells >= 3 { return }
        self.shells += 1;
        self.all();
        self.note("a new shell".into());
        self.dead = false; // (it gets a follower of its own)
        self.rest.clear();
        let id = self.id.clone();
        let before = self.rig.core.sessions[0].kept.take();
        self.rig.core.release(before);
        holder(&self.rig, self.spawn).goes(&mut self.rig);
        let birth = uuid::Uuid::new_v4();
        let worker = self.rig.core.spawn_shell(&id, birth, Path::new("/home/test"), None).unwrap();
        self.spawn += 1;
        let session = self.rig.core.session_mut(&id).unwrap();
        session.generation = birth;
        session.started(worker);
        // (as update_resume)
        let suffix = restore_suffix(&session.scrollback);
        session.scrollback.append_marker(&suffix);
        session.restored_replay = true;
        session.restored_pending_seal = true;
        session.broadcast(&Outbound::Binary(suffix.clone()));
        session.follow_program();
        for page in &mut self.pages { page.loose = true }
        self.vis.feed(&suffix);
        self.vis.st = 0;
        self.vis.below();
        self.truth.raw.clear();
        let (cols, rows) = self.rig.core.sessions[0].size;
        self.truth.of = Follower::below(cols, rows, 0);
    }
    /// Everything that is on its way arrives, but for what pages answer.
    fn settle(&mut self, honest: bool) {
        self.stuck = None;
        loop {
            if !self.dead {
                let idle = self.terminal().stuck();
                let until = Instant::now() + Duration::from_secs(10);
                while idle.send(()).is_ok() {
                    assert!(Instant::now() < until, "the follower hangs");
                    std::thread::yield_now();
                }
            }
            if self.dead { std::thread::sleep(Duration::from_millis(3)) }
            let mut more = false;
            while self.one() { more = true }
            for i in 0..self.pages.len() {
                while self.reads(i, honest) { more = true }
            }
            if !more { return }
        }
    }
    fn check(&mut self) {
        let truth = self.truth.state().on_page();
        let vis = self.vis.out.clone();
        for i in 0..self.pages.len() {
            if self.pages[i].away { continue }
            let id = self.pages[i].id();
            let types = self.rig.core.sessions[0].takes_input_of(id);
            let page = &mut self.pages[i];
            let asked = page.up.iter().any(|u| matches!(u, Up::Answer(..)));
            let name = page.name;
            let (bar, plain) = (page.bar.clone(), page.plain);
            let mine = page.vis.out.clone();
            let same = types.then(|| if page.loose {
                let modes = |s: &State| { let s = serde_json::to_value(s).unwrap(); json!([s["app_cursor"], s["mouse"], s["paste"], s["insert"], s["alt"].is_null(), s["cursor"]["style"]]) };
                let (a, b) = (modes(&page.term.state()), modes(&truth));
                (!page.plain && a != b).then(|| format!("modes {a} {b}"))
            } else { page.term.state().on_page().compare(&truth).err().map(|d| format!("{d:?}")) });
            if let Some(Some(d)) = same {
                self.fails("types into another terminal than it shows", format!("page {name}: {d}"));
            }
            if types && bar.is_some() {
                self.fails("types under a bar", format!("page {name}: {bar:?}"));
            }
            if !types && !asked && bar.is_none() {
                self.fails("held in silence", format!("page {name}"));
            }
            let bare = |s: &str| s.replace('|', "");
            if if self.cap.is_some() { !bare(&vis).ends_with(&bare(&mine)[bare(&mine).len().min(45)..]) } else { bare(&mine) != bare(&vis) } {
                self.fails("output lost, doubled or out of order", format!("page {name}\n page {mine}\n tab  {vis}"));
            } else if !plain && !self.forgot && self.cap.is_none() && self.marks < 28 && mine.trim_matches('|') != vis.trim_matches('|') {
                self.fails("another program begins elsewhere", format!("page {name}\n page {mine}\n tab  {vis}"));
            }
        }
    }
    /// Everybody answers rightly, until nobody is asked anything.
    fn quiet(&mut self) {
        loop {
            self.settle(true);
            let mut more = false;
            for i in 0..self.pages.len() {
                while self.hears(i) { more = true }
            }
            if !more { break }
        }
    }
    pub fn run(&mut self, steps: usize) {
        for _ in 0..1 + self.rng.n(3) { self.attaches() }
        for _ in 0..steps {
            if self.is_on("size") && self.rng.one_in(25) { self.sized() }
            if self.is_on("lock") && self.rng.one_in(30) { self.locks() }
            if self.is_on("host") && self.rng.one_in(40) { self.saves() }
            if self.is_on("host") && self.rng.one_in(60) { self.host() }
            if self.bad.contains_key("the seat was not found") { return }
            let i = self.rng.n(self.pages.len().max(1));
            let has = !self.pages.is_empty();
            match self.rng.n(100) {
                0..=19 => self.prints(),
                20..=39 => { self.one(); }
                40..=59 if has => { self.reads(i, false); }
                60..=71 if has => { self.hears(i); }
                72..=74 if self.stuck.is_none() && !self.dead => {
                    self.note("the follower falls behind".into());
                    self.stuck = Some(self.terminal().stuck());
                }
                75..=77 => { self.stuck = None; std::thread::yield_now(); }
                78..=80 if self.pages.len() < 3 => self.attaches(),
                81 | 82 if has && self.is_on("leave") => {
                    let page = self.pages.remove(i);
                    self.note(format!("page {} leaves", page.name));
                    let (session, client) = (self.id.clone(), page.id());
                    self.rig.core.handle(Command::Detach { session, client });
                }
                83..=86 if has && self.is_on("away") => {
                    let back = self.pages[i].away;
                    self.pages[i].away = !back;
                    // (What was on its way up is lost, or was not.)
                    if !back && self.rng.one_in(2) { self.pages[i].up.clear() }
                    self.note(format!("page {} {}", self.pages[i].name, if back { "is back" } else { "is away" }));
                    let (session, client) = (self.id.clone(), self.pages[i].id());
                    self.rig.core.handle(Command::Viewing { session, client, viewing: back });
                }
                87..=90 if has && self.is_on("reset") => {
                    if !self.pages[i].away && self.pages[i].bar.is_some() {
                        for _ in 0..1 + self.rng.n(2) { self.pages[i].up.push_back(Up::Reset) }
                    }
                }
                91 | 92 if self.is_on("lost") => { self.loses() }
                93 if self.is_on("shell") => self.new_shell(),
                94 if self.is_on("dead") && self.rng.one_in(4) => {
                    self.note("nobody follows any more".into());
                    (self.dead, self.forgot) = (true, true);
                    self.stuck = None;
                    self.rig.core.sessions[0].terminal.as_mut().unwrap().dies();
                }
                95..=97 => { self.settle(false); self.check(); }
                _ => {}
            }
        }
        for i in 0..self.pages.len() {
            if self.pages[i].away {
                self.pages[i].away = false;
                self.note(format!("page {} is back", self.pages[i].name));
                let (session, client) = (self.id.clone(), self.pages[i].id());
                self.rig.core.handle(Command::Viewing { session, client, viewing: true });
            }
        }
        if self.pages.len() < 4 { self.attaches() } // (nothing changes from here on)
        self.settle(false);
        self.check();
        self.note("all answer".into());
        self.quiet();
        self.check();
        // What is said now is true?
        for i in 0..self.pages.len() {
            let bar = self.pages[i].bar.clone();
            let name = self.pages[i].name;
            if bar.as_deref() == Some("resetting") {
                self.fails("said to be resetting, and nothing is", format!("page {name}"));
            }
        }
        if !self.dead {
            let known = follow_known(&self.rig);
            for i in 0..self.pages.len() {
                let (bar, name) = (self.pages[i].bar.clone(), self.pages[i].name);
                let seat = self.rig.core.sessions[0].input_held();
                if known && seat.is_none() && matches!(bar.as_deref(), Some(b) if b != "state-mismatch") {
                    self.fails("the state is known again, and it was not asked", format!("page {name}: {bar:?}"));
                }
            }
        }
        // There is a way out for each of them.
        if self.dead { return }
        while !self.rest.is_empty() { self.prints() }
        self.emit(b"\x1b\\"); // (ends whatever is open)
        self.quiet();
        for i in 0..self.pages.len() {
            if !self.rig.core.sessions[0].takes_input_of(self.pages[i].id()) {
                for _ in 0..12 { // (with a key it does not always have)
                    if self.rig.core.sessions[0].takes_input_of(self.pages[i].id()) { break }
                    self.pages[i].up.push_back(Up::Reset);
                    self.quiet();
                }
            }
            if !self.rig.core.sessions[0].takes_input_of(self.pages[i].id()) {
                let d = format!("page {} seat {:?} bar {:?} whole {}", self.pages[i].name, self.rig.core.sessions[0].input_held(), self.pages[i].bar, self.truth.is_whole());
                self.fails("no way out", d);
            }
        }
        self.check();
    }
}
fn follow_known(rig: &Rig) -> bool {
    let (tx, rx) = mpsc::channel();
    rig.core.sessions[0].terminal.as_ref().unwrap().asks_known(move |k| { let _ = tx.send(k); });
    rx.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
}

/// BT_PAGE_SEEDS=from..to and BT_PAGE_STEPS for more of them. (The threads
/// make a seed differ a little from run to run.)
#[test]
fn whatever_happens_a_page_types_into_the_terminal_it_shows() {
    let env = |n: &str, or: &str| std::env::var(n).unwrap_or(or.into());
    let seeds = env("BT_PAGE_SEEDS", "1..80");
    let (from, to) = seeds.split_once("..").unwrap();
    let (from, to): (u64, u64) = (from.parse().unwrap(), to.parse().unwrap());
    let steps: usize = env("BT_PAGE_STEPS", "120").parse().unwrap();
    let ops = ["image", "cut", "leave", "away", "reset", "lost", "shell", "dead"];
    let more = env("BT_PAGE_MORE", "size,lock,cap,host");
    let mut found = BTreeMap::<&'static str, (Vec<u64>, String)>::new();
    for seed in from..to {
        // (Every other one without the rare ones.)
        let on = &ops[..if seed % 2 == 0 { ops.len() } else { 6 }];
        let p = Persisted::new();
        let mut run = Run::new(seed, p, on.iter().map(|o| o.to_string()).chain(more.split(',').map(str::to_owned)).collect());
        run.run(steps);
        for what in run.bad.keys() {
            let first = || (vec![], run.trace.join("\n"));
            println!("seed {seed}: {what}: {}", run.bad[what]);
            found.entry(what).or_insert_with(first).0.push(seed);
        }
    }
    for (what, (seeds, trace)) in &found {
        println!("== {what}: seeds {seeds:?}\n{trace}");
    }
    assert!(found.is_empty(), "{:?}", found.keys());
}
