//! The terminal of a tab whose PTY a holder keeps (BT-009 FR-51/52): its
//! output is followed on a thread of its own, so that a tab that costs much
//! holds up no other one. It is asked for the state at the place it has come
//! to by then, which is the place where it was asked. Those who hand it more
//! than it can take wait, as they do for the coordinator ([`OutputWaiting`]).
use super::*;
use crate::supervisor::replay::Birth;
use crate::supervisor::terminal::{
    file::{self, Key, Step, What, STEPS_MAX},
    hold::{Case, Held, Hold, Ticket, Witness},
    Follower, Reason, State, Unknown,
};
use std::sync::{mpsc, Condvar};

pub(super) use crate::supervisor::terminal::file::About;
type Events = tokio::sync::mpsc::UnboundedSender<Command>;

/// How long a save waits for the states of its tabs, all together.
const SAVE_WAITS: Duration = Duration::from_secs(1);

/// The terminal at one place of the tab's stream.
#[derive(Clone, Debug)]
pub struct Now {
    terminal: file::Terminal,
    /// The place it was asked at. (The state's own is that, or a little
    /// earlier: no sequence is open there.)
    read: u64,
}
/// Who waits for the terminal hears of it in any case: with nothing, when a
/// reset was not possible at that place, or nobody follows the output.
struct Reply(Option<Box<dyn FnOnce(Option<Now>) + Send>>);
impl Reply {
    fn new(to: impl FnOnce(Option<Now>) + Send + 'static) -> Self {
        Self(Some(Box::new(to)))
    }
    fn give(mut self, now: Option<Now>) {
        if let Some(to) = self.0.take() {
            to(now);
        }
    }
}
impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(to) = self.0.take() {
            to(None);
        }
    }
}

enum Ask {
    /// Output from this place on. (Whoever waits for room waits for its end.)
    Output(u64, Vec<u8>, Waiting),
    Size(u16, u16),
    Lost,
    /// A new program begins below what there is.
    Below(u64),
    State(Reply),
    /// The person's reset. (Not where a sequence is open.)
    Reset(Reply),
    /// Whenever the state is known, and was not before.
    WhenKnown(Box<dyn Fn() + Send>),
}

struct Following {
    of: Follower,
    about: About,
    when_known: Option<Box<dyn Fn() + Send>>,
    told: bool,
}
impl Following {
    fn step(&mut self, what: What) {
        let at = self.of.read();
        if let What::Size(cols, rows) = what {
            if self.about.size == (cols, rows) {
                return;
            }
            self.about.size = (cols, rows);
            // (Nothing was printed at the size before.)
            let last = self.about.steps.last();
            if last.is_some_and(|s| s.at == at && matches!(s.what, What::Size(..))) {
                self.about.steps.pop();
            }
        }
        self.about.steps.push(Step { at, what });
        if self.about.steps.len() > STEPS_MAX {
            if let What::Size(cols, rows) = self.about.steps.remove(0).what {
                self.about.first = (cols, rows);
            }
        }
    }
    fn now(&self) -> Now {
        Now {
            read: self.of.read(),
            terminal: file::Terminal {
                state: self.of.state().map_err(|e| e.reason),
                about: self.about.clone(),
            },
        }
    }
    fn take(&mut self, ask: Ask) {
        match ask {
            Ask::Output(from, bytes, _waiting) => {
                if from != self.of.read() {
                    self.of.lost(from); // (not all of it came here)
                }
                self.of.feed(&bytes);
            }
            Ask::Size(cols, rows) => {
                self.step(What::Size(cols, rows));
                self.of.resize(cols, rows);
            }
            Ask::Lost => self.of.lost(self.of.read()),
            Ask::Below(at) => {
                let (cols, rows) = self.about.size;
                self.of = Follower::below(cols, rows, at);
                self.step(What::Below);
            }
            Ask::State(reply) => reply.give(Some(self.now())),
            Ask::Reset(reply) => {
                let done = self.of.restart();
                if done {
                    self.step(What::Reset);
                }
                reply.give(done.then(|| self.now()));
            }
            Ask::WhenKnown(tell) => {
                self.when_known = Some(tell);
                self.told = false;
            }
        }
        let known = self.of.known();
        if known && !self.told {
            if let Some(tell) = &self.when_known {
                tell();
            }
        }
        self.told = known;
    }
}

/// The tab's end of it. The thread ends when this goes.
struct Follow(mpsc::Sender<Ask>);
impl Follow {
    fn start(of: Follower, about: About) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut following = Following {
            of,
            about,
            when_known: None,
            told: true,
        };
        let started = std::thread::Builder::new()
            .name("terminal-state".into())
            .spawn(move || rx.into_iter().for_each(|ask| following.take(ask)));
        if let Err(e) = started {
            // Then nothing is recorded, and the next host holds the input.
            crate::log_warn!("a terminal cannot be followed: {e}");
        }
        Self(tx)
    }
    fn ask(&self, ask: Ask) {
        let _ = self.0.send(ask);
    }
}

/// A page that is to be sent the state, and shows then that it has it.
struct Page {
    client: u64,
    /// Which state it waits for: not one that was asked for before.
    turn: u64,
    /// The hold there was when it was asked for. What comes proves nothing
    /// about a later one.
    case: Case,
    /// It is sent nothing of the tab until then, not even the history.
    attaches: bool,
    /// What it is sent after the state.
    after: Vec<Outbound>,
}
/// A page that has been sent the state, and was not heard of yet.
struct Expected {
    client: u64,
    /// What it was asked: its answer names it.
    number: u64,
    case: Case,
    at: u64,
    state: State,
}

/// The terminal of a tab, and who may type into it.
pub(super) struct Terminal {
    follow: Follow,
    /// The size it had when it was found.
    size: (u16, u16),
    /// An earlier host had this tab, or output of it was lost: what a page
    /// makes of the history is not the terminal the program has.
    by_state: bool,
    hold: Hold,
    /// The person's reset that is under way, with the key it was asked with.
    reset: Option<(Ticket, Option<String>)>,
    pages: Vec<Page>,
    turn: u64,
    expected: Vec<Expected>,
    /// Pages that show something else, or could not be told the state. They
    /// know why.
    barred: Vec<u64>,
    /// The state in the store is not this one.
    changed: Arc<AtomicBool>,
    /// The place it was last recorded for.
    recorded: Option<Key>,
}
/// No two questions of this process have the same number.
fn number() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Terminal {
    fn new(of: Follower, about: About, why: Option<Reason>, by_state: bool) -> Self {
        Self {
            size: about.size,
            follow: Follow::start(of, about),
            by_state,
            hold: why.map_or_else(Hold::none, Hold::new),
            reset: None,
            pages: Vec::new(),
            turn: 0,
            expected: Vec::new(),
            barred: Vec::new(),
            changed: Arc::new(AtomicBool::new(true)),
            recorded: None,
        }
    }

    /// Of a tab whose first program was just started.
    fn begun(size: (u16, u16)) -> Self {
        let about = About {
            first: size,
            size,
            ..About::default()
        };
        Self::new(Follower::new(size.0, size.1), about, None, false)
    }

    /// Of a tab that an earlier host had: what it recorded at the end of the
    /// history, `end`. `tail`: the history from a place on.
    pub(super) fn resumed(
        found: Result<file::Terminal, Reason>,
        size: (u16, u16),
        end: u64,
        tail: impl FnOnce(u64) -> Option<Vec<u8>>,
    ) -> Self {
        let (state, about) = match found {
            Ok(found) => (found.state, found.about),
            Err(why) => (
                Err(why),
                About {
                    first: size,
                    size,
                    ..About::default()
                },
            ),
        };
        let known = state.and_then(|(at, state)| {
            let mut of = Follower::resume(&state, at).map_err(|e| e.reason)?;
            let tail = tail(at).filter(|t| at + t.len() as u64 == end);
            of.feed(&tail.ok_or(Reason::OutputGap)?);
            Ok(of)
        });
        let why = known.as_ref().err().copied();
        let (cols, rows) = about.size;
        let of = known.unwrap_or_else(|why| Follower::unknown(cols, rows, end, why));
        Self::new(of, about, why, true)
    }

    pub(super) fn size(&self) -> (u16, u16) {
        self.size
    }

    #[cfg(test)]
    pub(super) fn is_served(&self) -> bool {
        self.pages.is_empty()
    }

    /// Nobody follows the output (any more).
    #[cfg(test)]
    pub(super) fn dies(&mut self) {
        self.follow = Follow(mpsc::channel().0);
    }
    /// Nothing goes on until what this gives is dropped.
    #[cfg(test)]
    pub(super) fn stuck(&self) -> mpsc::Sender<()> {
        let (tx, rx) = mpsc::channel();
        let waits = Reply::new(move |_| rx.recv().unwrap_or_default());
        self.follow.ask(Ask::State(waits));
        tx
    }

    fn ask(&self, ask: Ask) {
        self.changed.store(true, Ordering::Release);
        self.follow.ask(ask);
    }
    pub(super) fn sized(&self, cols: u16, rows: u16) {
        self.ask(Ask::Size(cols, rows));
    }
    /// The output from `at` on. Whoever waits for room waits for its end here.
    pub(super) fn output(&self, at: u64, bytes: Vec<u8>, waiting: Waiting) {
        self.ask(Ask::Output(at, bytes, waiting));
    }

    /// Whenever it is known again, [`Core::terminal_known`] is told.
    pub(super) fn watch(&self, session: &str, events: &Events) {
        let (session, events) = (session.to_owned(), events.clone());
        self.follow.ask(Ask::WhenKnown(Box::new(move || {
            let session = session.clone();
            let _ = events.send(Command::TerminalKnown { session });
        })));
    }

    /// Why nothing may be typed into the tab at all.
    pub(super) fn held(&self) -> Option<&'static str> {
        self.hold.why().map(Held::id)
    }
    /// This page's terminal is the one the program has.
    pub(super) fn shown_by(&self, client: u64) -> bool {
        !self.pages.iter().any(|p| p.client == client)
            && !self.expected.iter().any(|e| e.client == client)
            && !self.barred.contains(&client)
    }
    pub(super) fn left(&mut self, client: u64) {
        self.pages.retain(|p| p.client != client);
        self.expected.retain(|e| e.client != client);
        self.barred.retain(|c| *c != client);
    }
    /// Whether `message` waits until the page has the state.
    pub(super) fn keeps(&mut self, client: u64, message: &Outbound) -> bool {
        let page = self.pages.iter_mut().find(|p| p.client == client);
        // (An attach brings the history as it is then.)
        page.map(|page| {
            if !page.attaches || !matches!(message, Outbound::Binary(_)) {
                page.after.push(message.clone());
            }
        })
        .is_some()
    }
}

/// Between a save and the thread that follows the output.
enum Slot {
    Waiting,
    Here(Option<Now>),
    /// The save did not wait for it any longer.
    Late,
}
/// What a page says that it shows. (Read before it comes to the coordinator.)
pub type Theirs = Result<Box<State>, Unknown>;
pub fn theirs(answer: &str) -> Theirs {
    State::decode(answer.as_bytes()).map(Box::new)
}

/// The state that a save writes beside a seat's record.
pub struct Recorded {
    now: Arc<(Mutex<Slot>, Condvar)>,
    title: String,
    changed: Arc<AtomicBool>,
    written: bool,
}
impl Recorded {
    fn wait(&self, limit: Duration) -> Option<Now> {
        let (slot, come) = &*self.now;
        let waits = |slot: &mut Slot| matches!(slot, Slot::Waiting);
        let slot = slot.lock().unwrap();
        let (mut slot, _) = come.wait_timeout_while(slot, limit, waits).unwrap();
        match std::mem::replace(&mut *slot, Slot::Late) {
            Slot::Here(now) => now,
            Slot::Waiting | Slot::Late => None,
        }
    }
}
impl std::fmt::Debug for Recorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Recorded")
    }
}
impl Drop for Recorded {
    fn drop(&mut self) {
        // (Another save took the place of this one, or it failed.)
        if !self.written {
            self.changed.store(true, Ordering::Release);
        }
    }
}
/// A save takes the place of `earlier`, which was not written. A state that
/// has not changed since then is on neither the disk nor this one.
pub(super) fn take_over(save: &mut Snapshot, earlier: Snapshot) {
    for before in earlier.kept {
        let Some(mut recorded) = before.terminal else {
            continue;
        };
        let birth = before.place.seat.birth;
        let now = save.kept.iter_mut().find(|k| k.place.seat.birth == birth);
        match now.map(|now| &mut now.terminal) {
            Some(terminal @ None) => *terminal = Some(recorded),
            // (A newer one is there: this one is not missed.)
            _ => recorded.written = true,
        }
    }
}
fn key(place: &split::recovery::Retained) -> Key {
    Key {
        birth: place.seat.birth,
        raw: place.point.raw,
        out: place.point.out,
    }
}
/// The states of a save, before its records.
pub(super) fn write(
    records: &Path,
    places: &[split::recovery::Retained],
    states: Vec<Option<Recorded>>,
) {
    let until = Instant::now() + SAVE_WAITS;
    for (place, recorded) in places.iter().zip(states) {
        let Some(mut recorded) = recorded else {
            continue;
        };
        let left = until.saturating_duration_since(Instant::now());
        let Some(Now { mut terminal, .. }) = recorded.wait(left) else {
            continue; // (it says so when it has it)
        };
        terminal.about.title = std::mem::take(&mut recorded.title);
        match file::write(records, key(place), &terminal) {
            Ok(()) => recorded.written = true,
            Err(e) => crate::log_warn!(
                "session persistence: the terminal state of {} was not saved: {e}",
                place.seat.id
            ),
        }
    }
}
/// The record of `place` is on disk.
pub(super) fn written(records: &Path, place: &split::recovery::Retained) {
    file::forget(records, place.seat.birth, Some(key(place)));
}
/// What was written for the record of (`raw`, `out`).
pub(super) fn read(
    records: &Path,
    birth: Birth,
    raw: u64,
    out: u64,
) -> Result<file::Terminal, Reason> {
    file::read(records, Key { birth, raw, out })
}

impl Session {
    pub(super) fn end(&self) -> u64 {
        (self.scrollback.base() + self.scrollback.len()) as u64
    }

    /// The history from `from` up to `to`.
    fn history(&self, from: u64, to: u64) -> Vec<u8> {
        let base = self.scrollback.base() as u64;
        let at = |place: u64| (place.max(base) - base) as usize;
        let to = at(to).min(self.scrollback.len());
        self.scrollback[at(from).min(to)..to].to_vec()
    }
    /// What a page is sent of it before the state at `to`: all that is kept,
    /// but for what the replay's rule cuts (BT-003 FR-41).
    pub(super) fn history_to(&self, to: u64, cap: usize) -> (usize, Vec<u8>) {
        let mut bytes = self.history(0, to);
        let cut = crate::scrollback::scrollback_cut_offset(&bytes, cap);
        bytes.drain(..cut);
        (to as usize - bytes.len(), bytes)
    }

    /// A program was started in the tab, below what its history shows.
    pub(super) fn follow_program(&mut self) {
        if self.kept.is_none() {
            self.terminal = None;
            return;
        }
        let end = self.end();
        let size = self.size;
        let terminal = self.terminal.get_or_insert_with(|| Terminal::begun(size));
        if end > 0 {
            // (What the one before it had set is nothing to it.)
            terminal.ask(Ask::Below(end));
            terminal.hold = Hold::none();
            terminal.reset = None;
        }
    }

    /// What a save records of the terminal, if that has changed.
    /// (The place can go on without any output: what was no output, like a
    /// file that is not shown, was taken out of it.)
    pub(super) fn recorded(
        &mut self,
        place: &split::recovery::Retained,
        events: &Events,
    ) -> Option<Recorded> {
        let terminal = self.terminal.as_mut()?;
        let elsewhere = terminal.recorded.replace(key(place)) != Some(key(place));
        if !terminal.changed.swap(false, Ordering::AcqRel) && !elsewhere {
            return None;
        }
        let now = Arc::new((Mutex::new(Slot::Waiting), Condvar::new()));
        let (events, session, to) = (events.clone(), self.id.clone(), now.clone());
        terminal.follow.ask(Ask::State(Reply::new(move |now| {
            let mut slot = to.0.lock().unwrap();
            if matches!(*slot, Slot::Late) {
                let _ = events.send(Command::TerminalLate { session });
            } else {
                *slot = Slot::Here(now);
                to.1.notify_one();
            }
        })));
        Some(Recorded {
            now,
            title: self.title.clone(),
            changed: terminal.changed.clone(),
            written: false,
        })
    }

    /// Whether what `client` types goes to the program.
    pub(super) fn takes_input_of(&self, client: u64) -> bool {
        self.terminal
            .as_ref()
            .is_none_or(|t| t.held().is_none() && t.shown_by(client))
    }
    pub(super) fn input_held(&self) -> Option<&'static str> {
        self.terminal.as_ref()?.held()
    }
}

/// What a page needs to go through the history from `from` on: the size there,
/// and what happened to the terminal after that.
pub(super) fn steps(about: &About, from: u64) -> ((u16, u16), Vec<Step>) {
    let mut first = about.first;
    let mut steps = about.steps.clone();
    let mut begun = false;
    steps.retain(|step| {
        begun |= step.at > from || step.at == from && !matches!(step.what, What::Size(..));
        if let (false, What::Size(cols, rows)) = (begun, step.what) {
            first = (cols, rows);
        }
        begun
    });
    (first, steps)
}
/// `bytes` of the history, which begin at `from`, in pieces.
pub(super) fn replay(client: &ClientTx, from: u64, bytes: &[u8], steps: &[Step]) {
    let mut sent = 0;
    let mut send = |to: usize| {
        if to > sent {
            let _ = client.send_on_attach(Outbound::Binary(bytes[sent..to].to_vec()));
            sent = to;
        }
    };
    for step in steps {
        send(((step.at - from) as usize).min(bytes.len()));
        let what = match step.what {
            What::Size(cols, rows) => serde_json::json!({ "size": [cols, rows] }),
            What::Below => serde_json::json!({ "below": true }),
            What::Reset => serde_json::json!({ "reset": true }),
        };
        let _ = client.send_on_attach(Outbound::Text(
            serde_json::json!({ "type": "terminal_step", "what": what }).to_string(),
        ));
    }
    send(bytes.len());
}

fn hold_message(why: Option<&str>) -> Outbound {
    Outbound::Text(serde_json::json!({ "type": "terminal_hold", "why": why }).to_string())
}

impl Core {
    /// Output of the tab is lost: whatever it set is not known.
    pub(super) fn terminal_lost(&mut self, id: &str) {
        let events = self.events.clone();
        let Some(session) = self.session_mut(id) else {
            return;
        };
        let Some(terminal) = &mut session.terminal else {
            return;
        };
        terminal.ask(Ask::Lost);
        terminal.reset = None;
        terminal.by_state = true;
        terminal.hold.hold(Held::Unknown(Reason::OutputGap));
        terminal.watch(&session.id, &events);
        let held = terminal.held();
        session.broadcast(&hold_message(held));
    }

    /// `true`: the page `client` is sent the history when the state of the
    /// terminal has come, which goes with it.
    pub(super) fn attach_terminal(&mut self, index: usize, client: u64) -> bool {
        let session = &mut self.sessions[index];
        let id = session.id.clone();
        let Some(terminal) = &mut session.terminal else {
            return false;
        };
        if !terminal.by_state && terminal.held().is_none() {
            return false; // (as it always was)
        }
        terminal.turn += 1;
        terminal.pages.push(Page {
            client,
            turn: terminal.turn,
            case: terminal.hold.case(),
            attaches: true,
            after: Vec::new(),
        });
        self.ask_state(&id, vec![client]);
        true
    }

    fn ask_state(&mut self, id: &str, clients: Vec<u64>) {
        let events = self.events.clone();
        let Some(terminal) = self.session_mut(id).and_then(|s| s.terminal.as_mut()) else {
            return;
        };
        let (session, turn) = (id.to_owned(), terminal.turn);
        terminal.follow.ask(Ask::State(Reply::new(move |now| {
            let _ = events.send(Command::TerminalNow {
                session,
                clients,
                turn,
                now: now.map(Box::new),
            });
        })));
    }

    /// These pages of the tab are to be sent the state at this place of the
    /// output, which is asked for next.
    fn show_state(&mut self, id: &str, whom: impl Fn(&Terminal, u64) -> bool) -> Vec<u64> {
        let Some(session) = self.session_mut(id) else {
            return Vec::new();
        };
        let Some(terminal) = &mut session.terminal else {
            return Vec::new();
        };
        let clients = session.clients.iter().map(|(client, _)| *client);
        let clients: Vec<u64> = clients.filter(|c| whom(terminal, *c)).collect();
        terminal.turn += 1;
        let (turn, case) = (terminal.turn, terminal.hold.case());
        terminal.expected.retain(|e| !clients.contains(&e.client));
        for client in &clients {
            match terminal.pages.iter_mut().find(|p| p.client == *client) {
                Some(page) => (page.turn, page.case) = (turn, case),
                None => terminal.pages.push(Page {
                    client: *client,
                    turn,
                    case,
                    attaches: false,
                    after: Vec::new(),
                }),
            }
        }
        clients
    }

    /// A page is back that had lost its connection. What it was asked, or its
    /// answer, may have been lost with it.
    pub(super) fn terminal_page_back(&mut self, id: &str, client: u64) {
        let asked = |t: &Terminal, c: u64| {
            c == client && (t.barred.contains(&c) || t.expected.iter().any(|e| e.client == c))
        };
        let clients = self.show_state(id, asked);
        if !clients.is_empty() {
            self.ask_state(id, clients);
        }
    }

    /// The state that was asked for. `None`: the reset was not possible at
    /// that place.
    pub(super) fn terminal_now(
        &mut self,
        id: &str,
        clients: Vec<u64>,
        turn: u64,
        now: Option<Now>,
    ) {
        if now.is_none() {
            // In the middle of a sequence. The person can ask again.
            let reset = |t: &mut Terminal| t.reset.take().map(|(ticket, _)| t.hold.failed(ticket));
            let terminal = self.session_mut(id).and_then(|s| s.terminal.as_mut());
            if let Some(Some(())) = terminal.map(reset) {
                if let Some(session) = self.session_mut(id) {
                    let held = session.input_held();
                    session.broadcast(&hold_message(held));
                }
            }
        }
        for client in clients {
            let Some(index) = self.sessions.iter().position(|s| s.id == id) else {
                return;
            };
            let session = &mut self.sessions[index];
            let Some(terminal) = &mut session.terminal else {
                return;
            };
            let Some(at) = terminal.pages.iter().position(|p| p.client == client && p.turn == turn) else {
                continue; // (it has gone, or waits for another one)
            };
            let page = terminal.pages.remove(at);
            let Some((_, tx)) = session.clients.iter().find(|(c, _)| *c == client).cloned() else {
                continue;
            };
            let state = now.as_ref().and_then(|now| {
                let (at, state) = now.terminal.state.as_ref().ok()?;
                Some((*at, state, now))
            });
            match state {
                Some((at, state, now)) => {
                    let number = number();
                    terminal.expected.push(Expected {
                        client,
                        number,
                        case: page.case,
                        at,
                        state: state.clone(),
                    });
                    let state = state.encode().unwrap_or_default();
                    let message = format!(
                        r#"{{"type":"terminal_state","case":{number},"state":{}}}"#,
                        String::from_utf8_lossy(&state)
                    );
                    let to = if page.attaches {
                        self.greet(index, &tx, Some((at, &now.terminal.about)));
                        self.sessions[index].end()
                    } else {
                        now.read
                    };
                    let _ = tx.send_on_attach(Outbound::Text(message));
                    let tail = self.sessions[index].history(at, to);
                    if !tail.is_empty() {
                        let _ = tx.send_on_attach(Outbound::Binary(tail));
                    }
                }
                None => {
                    // It cannot be told what the program has. (The others go
                    // on: they have followed it.)
                    let why = now.as_ref().and_then(|n| n.terminal.state.as_ref().err());
                    let why = why.copied().unwrap_or(Reason::NoRecord);
                    let alone = terminal.held().is_none();
                    if alone && !terminal.barred.contains(&client) {
                        terminal.barred.push(client);
                    }
                    if page.attaches {
                        self.greet(index, &tx, None);
                    }
                    if alone {
                        let _ = tx.send_on_attach(hold_message(Some(why.id())));
                    }
                }
            }
            for message in page.after {
                let _ = tx.send(message);
            }
        }
    }

    /// The program reset its terminal itself: the pages are asked whether
    /// theirs is the same.
    pub(super) fn terminal_known(&mut self, id: &str) {
        let terminal = self.session_mut(id).and_then(|s| s.terminal.as_ref());
        if terminal.is_some_and(|t| t.reset.is_none()) {
            let whom = |t: &Terminal, c: u64| t.held().is_some() || t.barred.contains(&c);
            let clients = self.show_state(id, whom);
            if !clients.is_empty() {
                self.ask_state(id, clients);
            }
        }
    }

    /// What a page has made of the state it was sent.
    pub(super) fn terminal_answer(&mut self, id: &str, client: u64, number: u64, theirs: Theirs) {
        let Some(session) = self.session_mut(id) else {
            return;
        };
        let lock = session.lock.clone();
        let Some(terminal) = &mut session.terminal else {
            return;
        };
        let sent = |e: &Expected| e.client == client && e.number == number;
        let Some(at) = terminal.expected.iter().position(sent) else {
            return;
        };
        let expected = terminal.expected.remove(at);
        let differs = match &theirs {
            Ok(theirs) => expected.state.on_page().compare(&theirs.on_page()).err().map(|d| d.what),
            Err(e) => Some(e.reason.id()),
        };
        let ours = Witness::of(expected.at, &expected.state);
        let theirs = theirs.map(|theirs| Witness::of(expected.at, &theirs));
        let was_held = terminal.held();
        let mut reset = false;
        if let (Some(_), Ok(theirs)) = (was_held, theirs) {
            let case = expected.case;
            match terminal.reset.take() {
                Some((ticket, key)) => {
                    let allowed = || lock.as_ref().is_none_or(|l| l.accepts(key.as_deref()));
                    reset = terminal.hold.confirm(ticket, ours, theirs, allowed);
                }
                None => drop(terminal.hold.known(case, ours, theirs, || true)),
            }
        }
        let held = terminal.held();
        let was_barred = terminal.barred.contains(&client);
        terminal.barred.retain(|c| *c != client);
        if differs.is_some() {
            terminal.barred.push(client);
        }
        let name = session.name.clone();
        if held != was_held {
            session.broadcast(&hold_message(held));
        }
        if held.is_none() && (differs.is_some() || was_barred) {
            let why = differs.map(|_| Held::Mismatch.id());
            let page = session.clients.iter().find(|(c, _)| *c == client);
            if let Some((_, tx)) = page {
                let _ = tx.send(hold_message(why));
            }
        }
        if let Some(what) = differs {
            let line = format!("terminal: a page does not show what was recorded ({what}); its input is held");
            self.audit(&name, "server", &line);
        } else if reset {
            self.audit(&name, "server", "terminal: reset by its owner");
            self.draw_again(id);
        }
        if held != was_held {
            self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.into()));
        }
    }

    /// Programs draw their screen again when the size changes.
    fn draw_again(&mut self, id: &str) {
        let Some(session) = self.session_mut(id) else {
            return;
        };
        let (cols, rows) = session.size;
        if let Some(pty) = &session.pty {
            pty.send(PtyOp::Resize(cols, rows.saturating_sub(1).max(1)));
            pty.send(PtyOp::Resize(cols, rows));
        }
    }

    /// 「端末状態を初期化して再描画」
    pub(super) fn terminal_reset(&mut self, id: &str, client: u64, key: Option<String>) {
        let Some(session) = self.sessions.iter().find(|s| s.id == id) else {
            return;
        };
        let Some((_, tx)) = session.clients.iter().find(|(c, _)| *c == client).cloned() else {
            return;
        };
        if session.takes_input_of(client) || session.restarting || !session.alive {
            return; // (nothing is held)
        }
        if !self.allow_input(session, key.as_deref(), "ws") {
            let _ = tx.send(Outbound::Text(
                r#"{"type":"input-rejected","code":"locked"}"#.into(),
            ));
            return;
        }
        let events = self.events.clone();
        let Some(terminal) = self.session_mut(id).and_then(|s| s.terminal.as_mut()) else {
            return;
        };
        let Some(ticket) = terminal.hold.reset(|| true) else {
            return;
        };
        terminal.reset = Some((ticket, key));
        let clients = self.show_state(id, |_, _| true);
        let Some(terminal) = self.session_mut(id).and_then(|s| s.terminal.as_mut()) else {
            return;
        };
        let (session, turn) = (id.to_owned(), terminal.turn);
        terminal.ask(Ask::Reset(Reply::new(move |now| {
            let _ = events.send(Command::TerminalNow {
                session,
                clients,
                turn,
                now: now.map(Box::new),
            });
        })));
    }
}
