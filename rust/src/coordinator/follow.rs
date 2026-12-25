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
pub(super) const SAVE_WAITS: Duration = Duration::from_secs(1);
/// The same for the final save of a handover. (No other one makes up for a
/// state that this one goes without.)
const LAST_SAVE_WAITS: Duration = Duration::from_secs(5);

/// So much is looked at for a sequence that is open where nothing is known.
pub(super) const RECENT: usize = 64 * 1024;
/// How long a page waits for what the tab's holder still has.
const BEHIND_WAITS: Duration = Duration::from_secs(20);

/// The terminal at one place of the tab's stream.
#[derive(Clone, Debug)]
pub struct Now {
    terminal: file::Terminal,
    /// The output from the state's place to the one it was asked at: what is
    /// there of a sequence that was open. `None`: too much.
    open: Option<Vec<u8>>,
}
/// What is kept of one sequence. (A longer one: a page has to wait until it
/// is over. The tab's history may not have all of it, or not any more.)
const OPEN_MAX: usize = 4 * 1024 * 1024;
/// Follows the output, and keeps what it read since [`Follower::safe`].
struct Reader {
    of: Follower,
    last: Vec<u8>,
}
impl Reader {
    fn new(of: Follower) -> Self {
        let last = Vec::new();
        Self { of, last }
    }
    fn feed(&mut self, bytes: &[u8]) {
        self.of.feed(bytes);
        let open = self.since_safe();
        if open <= bytes.len() {
            self.last = bytes[bytes.len() - open..].to_vec();
        } else if self.last.len() + bytes.len() > OPEN_MAX {
            self.last = Vec::new();
        } else {
            self.last.extend(bytes);
        }
    }
    fn since_safe(&self) -> usize {
        (self.of.read() - self.of.safe()) as usize
    }
    fn open(&self) -> Option<&[u8]> {
        let from = self.last.len().checked_sub(self.since_safe())?;
        Some(&self.last[from..])
    }
    /// A page can be told the state.
    fn known(&self) -> bool {
        self.of.known() && self.open().is_some()
    }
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
    /// Whenever the state is known, and was not before; and when another
    /// program has begun, or nobody follows the output any more.
    WhenKnown(Tell),
}

struct Following {
    reader: Reader,
    about: About,
    when_known: Option<Tell>,
    told: bool,
}
impl Drop for Following {
    fn drop(&mut self) {
        self.tell();
    }
}
impl Following {
    fn tell(&self) {
        if let Some(tell) = &self.when_known {
            tell();
        }
    }
    fn step(&mut self, what: What) {
        let at = self.reader.of.read();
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
            open: self.reader.open().map(<[u8]>::to_vec),
            terminal: file::Terminal {
                state: self.reader.of.state().map_err(|e| e.reason),
                about: self.about.clone(),
            },
        }
    }
    fn take(&mut self, ask: Ask) {
        match ask {
            Ask::Output(from, bytes, _waiting) => {
                if from != self.reader.of.read() {
                    self.reader.of.lost(from); // (not all of it came here)
                }
                self.reader.feed(&bytes);
            }
            Ask::Size(cols, rows) => {
                self.step(What::Size(cols, rows));
                self.reader.of.resize(cols, rows);
            }
            Ask::Lost => self.reader.of.lost(self.reader.of.read()),
            Ask::Below(at) => {
                let (cols, rows) = self.about.size;
                self.reader = Reader::new(Follower::below(cols, rows, at));
                self.step(What::Below);
                // (Its pages wait for it, whether it can be followed or not.)
                self.told = true;
                self.tell();
            }
            Ask::State(reply) => reply.give(Some(self.now())),
            Ask::Reset(reply) => {
                let done = self.reader.of.restart();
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
        let known = self.reader.known();
        if known && !self.told {
            self.tell();
        }
        self.told = known;
    }
}

/// The tab's end of it. The thread ends when this goes.
struct Follow(mpsc::Sender<Ask>);
impl Follow {
    fn start(reader: Reader, about: About) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut following = Following {
            reader,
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
    /// `false`: nobody follows the output (any more).
    fn ask(&self, ask: Ask) -> bool {
        self.0.send(ask).is_ok()
    }
}

/// A page of the tab. One that is not in the list shows what there is, and
/// has been told of no hold.
struct Page {
    client: u64,
    step: Showing,
    /// Why nothing it sends is taken, whatever becomes of the tab: it showed
    /// something else, or could not be told the state. Until it shows it.
    barred: Option<&'static str>,
    /// What it was last told of that, and of the tab's hold.
    told: Option<&'static str>,
}
enum Showing {
    /// What the program has. (Or it is barred.)
    It,
    /// It is to be sent the state.
    Waits {
        /// Which one: not one that was asked for before.
        turn: u64,
        /// The hold there was when it was asked for. What comes proves
        /// nothing about a later one.
        case: Case,
        /// It is sent nothing of the tab until then, not even the history.
        attaches: bool,
        /// What it is sent before the state, and after it.
        before: Vec<Outbound>,
        after: Vec<Outbound>,
    },
    /// It was sent the state, and was not heard of yet.
    Asked {
        /// Its answer names it.
        number: u64,
        case: Case,
        at: u64,
        state: Box<State>,
    },
}
impl Page {
    fn new(client: u64) -> Self {
        Self {
            client,
            step: Showing::It,
            barred: None,
            told: None,
        }
    }
    fn is_open(&self) -> bool {
        !matches!(self.step, Showing::It)
    }
}

/// The person's reset that is under way.
struct Resetting {
    ticket: Ticket,
    /// With what it was asked.
    key: Option<String>,
    turn: u64,
}
type Tell = Arc<dyn Fn() + Send + Sync>;

/// The terminal of a tab, and who may type into it.
pub(super) struct Terminal {
    follow: Follow,
    /// The size it had when it was found.
    size: (u16, u16),
    /// An earlier host had this tab, or output of it was lost: what a page
    /// makes of the history is not the terminal the program has.
    by_state: bool,
    hold: Hold,
    reset: Option<Resetting>,
    pages: Vec<Page>,
    turn: u64,
    /// The state in the store is not this one.
    changed: Arc<AtomicBool>,
    /// The place it was last recorded for.
    recorded: Option<Key>,
    /// See [`Terminal::watch`].
    known: Option<Tell>,
    /// Output up to here (`raw`) is still to come from its holder, but a page
    /// of an earlier host may have had it, and answered what it asks. Pages
    /// wait until it is history: what is in that is not answered again.
    pub(super) behind: Option<u64>,
}
/// No two questions of this process have the same number.
fn number() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Terminal {
    fn new(reader: Reader, about: About, why: Option<Reason>, by_state: bool) -> Self {
        Self {
            size: about.size,
            follow: Follow::start(reader, about),
            by_state,
            hold: why.map_or_else(Hold::none, Hold::new),
            reset: None,
            pages: Vec::new(),
            turn: 0,
            changed: Arc::new(AtomicBool::new(true)),
            recorded: None,
            known: None,
            behind: None,
        }
    }

    /// Of a tab whose first program was just started.
    fn begun(size: (u16, u16)) -> Self {
        let about = About {
            first: size,
            size,
            ..About::default()
        };
        Self::new(Reader::new(Follower::new(size.0, size.1)), about, None, false)
    }

    /// Of a tab that an earlier host had: what it recorded at the end of the
    /// history, `end`. `recent`: the last of that ([`RECENT`]); `tail`: the
    /// history from a place on.
    pub(super) fn resumed(
        found: Result<file::Terminal, Reason>,
        size: (u16, u16),
        end: u64,
        recent: &[u8],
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
            let mut reader = Reader::new(Follower::resume(&state, at).map_err(|e| e.reason)?);
            let tail = tail(at).filter(|t| at + t.len() as u64 == end);
            reader.feed(&tail.ok_or(Reason::OutputGap)?);
            Ok(reader)
        });
        let why = known.as_ref().err().copied();
        let (cols, rows) = about.size;
        let reader = known.unwrap_or_else(|why| {
            let mut reader = Reader::new(Follower::unknown_after(cols, rows, recent, end, why));
            let open = reader.since_safe().min(recent.len());
            reader.last = recent[recent.len() - open..].to_vec();
            reader
        });
        Self::new(reader, about, why, true)
    }

    pub(super) fn size(&self) -> (u16, u16) {
        self.size
    }

    pub(super) fn record_anew(&mut self) {
        self.recorded = None;
    }
    /// No page waits for the state.
    pub(super) fn is_served(&self) -> bool {
        let waits = |p: &Page| matches!(p.step, Showing::Waits { .. });
        !self.pages.iter().any(waits)
    }

    /// Nobody follows the output (any more).
    #[cfg(test)]
    pub(super) fn dies(&mut self) {
        self.follow = Follow(mpsc::channel().0);
    }
    /// Whether the state is known, once all there is now was followed.
    #[cfg(test)]
    pub(super) fn asks_known(&self, to: impl FnOnce(bool) + Send + 'static) {
        self.follow.ask(Ask::State(Reply::new(move |now| {
            to(now.is_some_and(|n| n.terminal.state.is_ok()))
        })));
    }
    /// Nothing goes on until what this gives is dropped.
    #[cfg(test)]
    pub(super) fn stuck(&self) -> mpsc::Sender<()> {
        let (tx, rx) = mpsc::channel();
        let waits = Reply::new(move |_| rx.recv().unwrap_or_default());
        self.follow.ask(Ask::State(waits));
        tx
    }

    fn ask(&self, ask: Ask) -> bool {
        self.changed.store(true, Ordering::Release);
        self.follow.ask(ask)
    }
    pub(super) fn sized(&self, cols: u16, rows: u16) {
        self.ask(Ask::Size(cols, rows));
    }
    /// The output from `at` on. Whoever waits for room waits for its end here.
    pub(super) fn output(&self, at: u64, bytes: Vec<u8>, waiting: Waiting) {
        self.ask(Ask::Output(at, bytes, waiting));
    }

    /// Whenever it is known again, [`Core::terminal_known`] is told.
    pub(super) fn watch(&mut self, session: &str, events: &Events) {
        let (session, events) = (session.to_owned(), events.clone());
        let tell: Tell = Arc::new(move || {
            let session = session.clone();
            let _ = events.send(Command::TerminalKnown { session });
        });
        self.known = Some(tell);
        self.asks_when_known();
    }

    fn asks_when_known(&self) {
        if let Some(tell) = &self.known {
            if !self.follow.ask(Ask::WhenKnown(tell.clone())) {
                tell(); // (its pages hear that nobody follows it)
            }
        }
    }

    /// Another program begins at `end`, below what there is. What was asked
    /// about the one before it is over.
    fn begins_below(&mut self, end: u64, size: (u16, u16)) {
        if !self.ask(Ask::Below(end)) {
            // Its follower is gone: it gets one of its own.
            let about = About {
                first: size,
                size,
                steps: vec![Step {
                    at: end,
                    what: What::Below,
                }],
                ..About::default()
            };
            let reader = Reader::new(Follower::below(size.0, size.1, end));
            let known = reader.known();
            self.follow = Follow::start(reader, about);
            self.asks_when_known();
            if let Some(tell) = self.known.as_ref().filter(|_| !known) {
                tell(); // (as `Ask::Below` does)
            }
        }
        self.hold = Hold::none();
        self.reset = None;
        self.behind = None;
    }
    /// Nobody is left to show that a reset was done.
    fn settle_reset(&mut self) {
        if !self.pages.iter().any(Page::is_open) {
            if let Some(reset) = self.reset.take() {
                self.hold.failed(reset.ticket);
            }
        }
    }

    /// Why nothing may be typed into the tab at all.
    pub(super) fn held(&self) -> Option<&'static str> {
        self.hold.why().map(Held::id)
    }
    fn page(&mut self, client: u64) -> &mut Page {
        let at = self.pages.iter().position(|p| p.client == client);
        let at = at.unwrap_or_else(|| {
            self.pages.push(Page::new(client));
            self.pages.len() - 1
        });
        &mut self.pages[at]
    }
    /// This page's terminal is the one the program has.
    pub(super) fn shown_by(&self, client: u64) -> bool {
        let page = self.pages.iter().find(|p| p.client == client);
        page.is_none_or(|p| !p.is_open() && p.barred.is_none())
    }
    /// Whether `message` waits until the page has the state.
    pub(super) fn keeps(&mut self, client: u64, message: &Outbound) -> bool {
        let page = self.pages.iter_mut().find(|p| p.client == client);
        let Some(Showing::Waits { after, attaches, .. }) = page.map(|p| &mut p.step) else {
            return false;
        };
        // (It is asked for later still, and the history has this then.)
        if self.behind.is_none() || !*attaches || !is_output(message) {
            after.push(message.clone());
        }
        true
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
    /// Not after `until`, and not once the terminals are to `end`: nobody
    /// will go on with one (BT-005 FR-21).
    fn wait(&self, until: Instant, ends: &AtomicBool) -> Option<Now> {
        const LOOKS: Duration = Duration::from_millis(20);
        let (slot, come) = &*self.now;
        let mut slot = slot.lock().unwrap();
        while matches!(*slot, Slot::Waiting) && !ends.load(Ordering::Acquire) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            slot = come.wait_timeout(slot, left.min(LOOKS)).unwrap().0;
        }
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
    last: bool,
    ends: &AtomicBool,
) {
    let until = Instant::now() + if last { LAST_SAVE_WAITS } else { SAVE_WAITS };
    for (place, recorded) in places.iter().zip(states) {
        let Some(mut recorded) = recorded else {
            continue;
        };
        let Some(Now { mut terminal, .. }) = recorded.wait(until, ends) else {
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

    /// How many ESC the tab had put out at this place (BT-009 FR-53). `None`:
    /// what came since is not all kept any more.
    pub(super) fn escapes_at(&self, at: u64) -> Option<i64> {
        let since = || super::escapes_in(&self.history(at, self.end()));
        (at >= self.scrollback.base() as u64).then(|| self.escapes as i64 - since() as i64)
    }

    /// A program was started in the tab, below what its history shows. (The
    /// pages have been sent all of that.)
    pub(super) fn follow_program(&mut self) {
        if self.kept.is_none() {
            self.terminal = None;
            return;
        }
        let (end, size) = (self.end(), self.size);
        let Some(terminal) = &mut self.terminal else {
            let mut terminal = Terminal::begun(size);
            if end > 0 {
                terminal.begins_below(end, size);
            }
            self.terminal = Some(terminal);
            return;
        };
        terminal.begins_below(end, size);
        if !terminal.by_state {
            return;
        }
        // They are asked as soon as it is followed.
        for (client, tx) in &self.clients {
            let page = terminal.page(*client);
            page.barred = Some(Held::Resetting.id());
            let below = step_message(What::Below);
            match &mut page.step {
                // (Its history will say so.)
                Showing::Waits { turn, attaches: true, .. } => *turn = 0,
                Showing::Waits { turn, after, .. } => {
                    *turn = 0;
                    after.push(below);
                }
                step => {
                    *step = Showing::It;
                    let _ = tx.send(below);
                }
            }
        }
    }

    /// Every page is told why nothing it sends is taken, or that it is again,
    /// if it was told something else.
    fn tell_holds(&mut self) {
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        let held = terminal.held();
        for (client, tx) in &self.clients {
            let page = terminal.page(*client);
            let why = held.or(page.barred);
            // (What it was told goes on until it has answered.)
            let open = match page.step {
                Showing::It => false,
                Showing::Waits { .. } => true,
                Showing::Asked { .. } => held.is_none(),
            };
            if !open && page.told != why {
                page.told = why;
                let _ = tx.send(hold_message(why));
            }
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

    /// Whether a page waits for the terminal's state.
    pub(super) fn is_waited_for(&self) -> bool {
        self.terminal.as_ref().is_some_and(|t| !t.is_served())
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
        let _ = client.send_on_attach(step_message(step.what));
    }
    send(bytes.len());
}

fn step_message(what: What) -> Outbound {
    let what = match what {
        What::Size(cols, rows) => serde_json::json!({ "size": [cols, rows] }),
        What::Below => serde_json::json!({ "below": true }),
        What::Reset => serde_json::json!({ "reset": true }),
    };
    Outbound::Text(serde_json::json!({ "type": "terminal_step", "what": what }).to_string())
}
fn hold_message(why: Option<&str>) -> Outbound {
    Outbound::Text(serde_json::json!({ "type": "terminal_hold", "why": why }).to_string())
}

fn is_output(message: &Outbound) -> bool {
    matches!(message, Outbound::Binary(_))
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
        session.tell_holds();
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
        let (turn, case) = (terminal.turn, terminal.hold.case());
        terminal.page(client).step = Showing::Waits {
            turn,
            case,
            attaches: true,
            before: Vec::new(),
            after: Vec::new(),
        };
        if terminal.behind.is_none() {
            self.ask_state(&id, vec![client]);
            return true;
        }
        let (events, session) = (self.events.clone(), id.clone());
        let too_long = move || {
            std::thread::sleep(BEHIND_WAITS);
            let _ = events.send(Command::TerminalBehind { session });
        };
        let waits = std::thread::Builder::new().name("terminal-behind".into());
        if waits.spawn(too_long).is_err() {
            let _ = self.events.send(Command::TerminalBehind { session: id });
        }
        true
    }

    /// The output has come up to `raw`.
    pub(super) fn terminal_comes_to(&mut self, id: &str, raw: u64) {
        let Some(terminal) = self.session_mut(id).and_then(|s| s.terminal.as_mut()) else {
            return;
        };
        if terminal.behind.take_if(|to| *to <= raw).is_none() {
            return;
        }
        let clients = self.show_state(id, |p| matches!(p.step, Showing::Waits { .. }));
        if !clients.is_empty() {
            self.ask_state(id, clients);
        }
    }

    /// The program has ended: nobody waits for its terminal any more. They
    /// are shown the history.
    pub(super) fn terminal_ends(&mut self, index: usize) {
        let session = &mut self.sessions[index];
        let Some(terminal) = &mut session.terminal else {
            return;
        };
        let mut left = Vec::new();
        for page in &mut terminal.pages {
            if matches!(page.step, Showing::Waits { .. }) {
                left.push((page.client, std::mem::replace(&mut page.step, Showing::It)));
            }
        }
        for (client, step) in left {
            let Showing::Waits { attaches, before, after, .. } = step else {
                continue;
            };
            let clients = &self.sessions[index].clients;
            let Some((_, tx)) = clients.iter().find(|(c, _)| *c == client).cloned() else {
                continue;
            };
            if attaches {
                self.greet(index, &tx, None);
            }
            for message in before.into_iter().chain(after) {
                if !attaches || !is_output(&message) {
                    let _ = tx.send(message);
                }
            }
        }
    }

    /// None came: there is no terminal to follow.
    pub(super) fn no_program(&mut self, id: &str) {
        if let Some(index) = self.sessions.iter().position(|s| s.id == id) {
            self.terminal_ends(index);
            self.sessions[index].terminal = None;
        }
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
    fn show_state(&mut self, id: &str, whom: impl Fn(&Page) -> bool) -> Vec<u64> {
        let Some(session) = self.session_mut(id) else {
            return Vec::new();
        };
        let Some(terminal) = &mut session.terminal else {
            return Vec::new();
        };
        terminal.turn += 1;
        let (now, its) = (terminal.turn, terminal.hold.case());
        let mut asked = Vec::new();
        for (client, _) in &session.clients {
            let page = terminal.page(*client);
            if !whom(page) {
                continue;
            }
            asked.push(*client);
            if let Showing::Waits { turn, case, attaches, before, after } = &mut page.step {
                // (What it was to have after the other state it has before
                // this one. An attach brings the history up to the state.)
                (*turn, *case) = (now, its);
                if *attaches {
                    after.retain(|m| !is_output(m));
                }
                before.append(after);
            } else {
                page.step = Showing::Waits {
                    turn: now,
                    case: its,
                    attaches: false,
                    before: Vec::new(),
                    after: Vec::new(),
                };
            }
        }
        asked
    }

    /// A page has gone.
    pub(super) fn terminal_left(&mut self, id: &str, client: u64) {
        let Some(session) = self.session_mut(id) else {
            return;
        };
        let was_held = session.input_held();
        if let Some(terminal) = &mut session.terminal {
            terminal.pages.retain(|p| p.client != client);
            terminal.settle_reset();
        }
        session.tell_holds();
        if session.input_held() != was_held {
            self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.into()));
        }
    }

    /// A page is back that had lost its connection. What it was asked, or its
    /// answer, may have been lost with it.
    pub(super) fn terminal_page_back(&mut self, id: &str, client: u64) {
        let asked = |p: &Page| {
            let lost = matches!(p.step, Showing::Asked { .. }) || p.barred.is_some();
            p.client == client && lost && !matches!(p.step, Showing::Waits { .. })
        };
        // (While it is behind, all of them wait.)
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
        let its = |p: &Page| matches!(p.step, Showing::Waits { turn: of, .. } if of == turn);
        if now.is_none() {
            let terminal = self.session_mut(id).and_then(|s| s.terminal.as_mut());
            let reset = terminal.and_then(|t| Some((t.reset.take_if(|r| r.turn == turn)?, t)));
            if let Some((reset, terminal)) = reset {
                // In the middle of a sequence. The person can ask again, and
                // the pages are told what there is without it.
                terminal.hold.failed(reset.ticket);
                let clients = self.show_state(id, its);
                if !clients.is_empty() {
                    return self.ask_state(id, clients);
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
            if !terminal.pages.iter().any(|p| p.client == client && its(p)) {
                continue; // (it has gone, or waits for another one)
            }
            let page = terminal.page(client);
            let Showing::Waits { case, attaches, before, mut after, .. } = std::mem::replace(&mut page.step, Showing::It)
            else {
                continue;
            };
            let state = now.as_ref().and_then(|now| {
                let (at, state) = now.terminal.state.as_ref().ok()?;
                Some((*at, state, now.open.as_ref()?, &now.terminal.about))
            });
            if attaches && state.is_none() {
                after.retain(|m| !is_output(m)); // (the whole history has it)
            }
            let number = number();
            if let Some((at, state, ..)) = state {
                let state = Box::new(state.clone());
                page.step = Showing::Asked { number, case, at, state };
            } else {
                // It cannot be told what the program has. (The others go on:
                // they have followed it.)
                let why = now.as_ref().map(|n| n.terminal.state.as_ref().err());
                let why = why.map(|w| w.copied().unwrap_or(Reason::TooLarge));
                page.barred = Some(why.unwrap_or(Reason::NoRecord).id());
            }
            let Some((_, tx)) = session.clients.iter().find(|(c, _)| *c == client).cloned() else {
                continue;
            };
            if attaches {
                let of = state.map(|(at, _, _, about)| (at, about));
                self.greet(index, &tx, of);
                let session = &mut self.sessions[index];
                let held = session.input_held();
                if let Some(terminal) = &mut session.terminal {
                    terminal.page(client).told = held;
                }
            }
            for message in before {
                let _ = tx.send(message);
            }
            if let Some((at, state, open, _)) = state {
                let state = state.encode().unwrap_or_default();
                // (The page has read more than that, if a sequence was open:
                // it reads the start of that once more.)
                let escapes = self.sessions[index].escapes_at(at);
                let message = format!(
                    r#"{{"type":"terminal_state","case":{number},"escapes":{},"state":{}}}"#,
                    json(&escapes),
                    String::from_utf8_lossy(&state)
                );
                let _ = tx.send_on_attach(Outbound::Text(message));
                if !open.is_empty() {
                    let _ = tx.send_on_attach(Outbound::Binary(open.clone()));
                }
            }
            for message in after {
                let _ = tx.send(message);
            }
        }
        if let Some(session) = self.session_mut(id) {
            if let Some(terminal) = &mut session.terminal {
                terminal.settle_reset();
            }
            session.tell_holds();
        }
    }

    /// The program reset its terminal itself: the pages are asked whether
    /// theirs is the same.
    pub(super) fn terminal_known(&mut self, id: &str) {
        let terminal = self.session_mut(id).and_then(|s| s.terminal.as_ref());
        if terminal.is_some_and(|t| t.behind.is_some()) {
            return; // (they are asked as soon as it is not)
        }
        let held = terminal.is_some_and(|t| t.held().is_some());
        let clients = self.show_state(id, |p| held || p.barred.is_some());
        if !clients.is_empty() {
            self.ask_state(id, clients);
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
        let page = terminal.page(client);
        match &page.step {
            Showing::Asked { number: of, .. } if *of == number => {}
            _ => return,
        }
        let Showing::Asked { case, at, state, .. } = std::mem::replace(&mut page.step, Showing::It) else {
            return;
        };
        let differs = match &theirs {
            Ok(theirs) => state.on_page().compare(&theirs.on_page()).err().map(|d| d.what),
            Err(e) => Some(e.reason.id()),
        };
        page.barred = differs.map(|_| Held::Mismatch.id());
        let was_held = terminal.held();
        let mut reset = false;
        match theirs {
            Ok(theirs) if differs.is_none() && was_held.is_some() => {
                let (ours, theirs) = (Witness::of(at, &state), Witness::of(at, &theirs));
                match terminal.reset.take() {
                    Some(Resetting { ticket, key, .. }) => {
                        let allowed = || lock.as_ref().is_none_or(|l| l.accepts(key.as_deref()));
                        reset = terminal.hold.confirm(ticket, ours, theirs, allowed);
                    }
                    None => drop(terminal.hold.known(case, ours, theirs, || true)),
                }
            }
            // This page proves nothing. Another one still may.
            _ => terminal.settle_reset(),
        }
        let held = terminal.held();
        let name = session.name.clone();
        session.tell_holds();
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
        if session.terminal.as_ref().is_some_and(|t| t.behind.is_some()) {
            return; // (no page shows anything yet)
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
        // (Its turn is the next one.)
        let turn = terminal.turn + 1;
        terminal.reset = Some(Resetting { ticket, key, turn });
        let clients = self.show_state(id, |_| true);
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
