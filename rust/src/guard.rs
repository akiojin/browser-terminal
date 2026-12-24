//! The session guard (BT-004): applying an update while sessions are alive
//! is not blocked, it is confirmed — and what was confirmed is checked
//! again at the moment of going on.
//!
//! Nothing is frozen while the user reads the confirmation. Instead the
//! request hands out a [`Ticket`]: which sessions there are, and a
//! `generation` that moves whenever that set changes (a creation is
//! accepted, a session is destroyed, a shell exits — not on a rename, not
//! on output). Going on presents the ticket; if `boot_id` and `generation`
//! still match, the guard turns to Quiescing in that same step, otherwise
//! nothing changes and a fresh ticket asks again.
//!
//! This module is the state machine alone — no sessions, no saving, no
//! I/O. Its owner (the coordinator) calls it from the one thread that
//! manages sessions, which is what makes "compare and turn" indivisible
//! (FR-4); saving and waiting for shells happen afterwards.

use std::fmt;

/// One session, as the ticket lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketSession {
    pub id: String,
    pub name: String,
    pub alive: bool,
    /// Whether the working directory is being tracked (a shell that
    /// reports it). If not, the restored session starts where it started.
    pub cwd_tracked: bool,
    /// Its shell goes on over the update, and what runs in it (FR-28).
    pub kept: bool,
    /// Something runs in it: its shell has a child process (FR-21). The
    /// update is not held back for it; it is what the notice is for.
    pub busy: bool,
}

/// What a request to apply is answered with (FR-5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    pub boot_id: String,
    pub generation: u64,
    /// Whether sessions are saved at all (`persist_sessions`).
    pub persist: bool,
    pub sessions: Vec<TicketSession>,
}

impl Ticket {
    pub fn alive(&self) -> impl Iterator<Item = &TicketSession> {
        self.sessions.iter().filter(|s| s.alive)
    }

    /// With no session alive there is nothing to confirm: no dialog, the
    /// ticket goes straight back (FR-14) — through the same comparison, so
    /// a session born in between still asks.
    pub fn needs_confirmation(&self) -> bool {
        self.alive().next().is_some()
    }

    /// The sessions in which something runs, other than `own_session`
    /// (the one the request was made from: whoever asks from inside a
    /// session knows about it — and the command that asks is itself a
    /// process running there).
    pub fn busy(&self, own_session: Option<&str>) -> Vec<&TicketSession> {
        self.alive().filter(|s| s.busy && own_session != Some(s.id.as_str())).collect()
    }

    /// The part that is compared, as one word for a command line
    /// (`update apply --end-sessions <token>`).
    pub fn token(&self) -> String {
        Token { boot_id: self.boot_id.clone(), generation: self.generation }.to_string()
    }

    /// The session this process itself runs in, if it is one that would be
    /// ended (FR-19): `own_session` is the id the shell was started with.
    pub fn own_session(&self, own_session: Option<&str>) -> Option<&TicketSession> {
        let own = own_session?;
        self.alive().find(|s| s.id == own)
    }

    /// The confirmation text (FR-1, FR-15, FR-16), one statement per line.
    /// Empty when nothing needs confirming.
    pub fn confirmation(&self) -> Vec<String> {
        let (kept, alive): (Vec<_>, Vec<_>) = self.alive().partition(|s| s.kept);
        let goes_on = (!kept.is_empty()).then(|| {
            let (keep, them) = if kept.len() == 1 { ("session keeps", "it") } else { ("sessions keep", "them") };
            format!("{} {keep} running, with everything in {them}. Pages are disconnected for a moment.", kept.len())
        });
        let goes_on = goes_on.map(|goes_on| match self.persist {
            true => goes_on,
            false => format!("{goes_on} Names, groups, order and locks of tabs are not kept (saving sessions is off)."),
        });
        if alive.is_empty() {
            return goes_on.into_iter().collect();
        }
        let n = alive.len();
        let (sessions, them) = if n == 1 { ("session", "it") } else { ("sessions", "them") };
        // What is confirmed is the end of the sessions and of everything
        // running in them — not of "the current command".
        let mut lines = vec![format!("{n} {sessions} will be ended, together with every process running in {them}.")];
        if self.persist {
            lines.push("Names, working directories and history are restored afterwards.".to_string());
            let untracked: Vec<&str> = alive.iter().filter(|s| !s.cwd_tracked).map(|s| s.name.as_str()).collect();
            if !untracked.is_empty() {
                let (returns, it) = if untracked.len() == 1 { ("returns", "it") } else { ("return", "they") };
                lines.push(format!("{} {returns} to the directory {it} started in.", untracked.join(", ")));
            }
        } else {
            lines.push("History is not restored (saving sessions is off).".to_string());
        }
        if let Some(goes_on) = goes_on {
            // Which ones end is what matters then.
            let names: Vec<&str> = alive.iter().map(|s| s.name.as_str()).collect();
            lines.insert(1, format!("Ended: {}.", names.join(", ")));
            lines.push(goes_on);
        }
        lines
    }
}

/// The compared part of a ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub boot_id: String,
    pub generation: u64,
}

impl Token {
    /// Strict: `<boot_id>.<generation>`, the boot id being letters, digits
    /// and hyphens.
    pub fn parse(text: &str) -> Option<Token> {
        let (boot_id, generation) = text.rsplit_once('.')?;
        let plain_id = !boot_id.is_empty() && boot_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        let plain_number = !generation.is_empty() && generation.bytes().all(|b| b.is_ascii_digit()) && (generation == "0" || !generation.starts_with('0'));
        if !plain_id || !plain_number {
            return None;
        }
        Some(Token { boot_id: boot_id.to_string(), generation: generation.parse().ok()? })
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.boot_id, self.generation)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Ordinary service.
    Running,
    /// Going on was accepted: no creation and no input any more; the final
    /// save is under way.
    Quiescing,
    /// The final save succeeded: shells end, the port is given up, the
    /// candidate starts.
    Saved,
}

/// The answer to going on with a ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proceed {
    /// The ticket matched; the guard is Quiescing now.
    Quiescing,
    /// The set of sessions changed (or this is another boot): nothing was
    /// changed. Ask again, with the current ticket.
    Reconfirm,
    /// A handover is already under way.
    AlreadyUnderWay,
}

/// How the final save went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalSave {
    /// Saved: go on to ending the shells.
    Saved,
    /// "failed: final save". Service is back to normal and no session was
    /// ended (FR-12).
    FailedBackToRunning,
}

pub const FINAL_SAVE_FAILED: &str = "failed: final save";

#[derive(Debug)]
pub struct Guard {
    boot_id: String,
    generation: u64,
    state: State,
}

impl Guard {
    /// `boot_id` names this run of the product; a ticket of another run
    /// never matches.
    pub fn new(boot_id: impl Into<String>) -> Guard {
        Guard { boot_id: boot_id.into(), generation: 0, state: State::Running }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    // The three things that move the generation (FR-6). A rename and
    // output have no call here on purpose (FR-7).

    /// A creation was accepted — before the shell has finished starting.
    pub fn creation_accepted(&mut self) {
        self.generation += 1;
    }

    /// A session was destroyed.
    pub fn session_destroyed(&mut self) {
        self.generation += 1;
    }

    /// A session's process ended.
    pub fn process_exited(&mut self) {
        self.generation += 1;
    }

    /// Whether creations and input are taken: not from Quiescing on (FR-9).
    pub fn accepts_work(&self) -> bool {
        self.state == State::Running
    }

    /// A request to apply: the ticket for what is there now. The state does
    /// not change (FR-8).
    pub fn ticket(&self, persist: bool, sessions: Vec<TicketSession>) -> Ticket {
        Ticket { boot_id: self.boot_id.clone(), generation: self.generation, persist, sessions }
    }

    /// Going on with a ticket: compare, and — only on a match — turn to
    /// Quiescing in the same step (FR-9, FR-10).
    pub fn proceed(&mut self, token: &Token) -> Proceed {
        if self.state != State::Running {
            return Proceed::AlreadyUnderWay;
        }
        if token.boot_id != self.boot_id || token.generation != self.generation {
            return Proceed::Reconfirm;
        }
        self.state = State::Quiescing;
        Proceed::Quiescing
    }

    /// Going on without a ticket (FR-22): whatever sessions there are now
    /// are the ones that are saved and restored. Nothing is compared.
    pub fn proceed_now(&mut self) -> Proceed {
        if self.state != State::Running {
            return Proceed::AlreadyUnderWay;
        }
        self.state = State::Quiescing;
        Proceed::Quiescing
    }

    /// The result of the final save that Quiescing started (FR-11, FR-12).
    /// Outside Quiescing there is no final save to report; nothing changes.
    pub fn final_save(&mut self, saved: bool) -> Option<FinalSave> {
        if self.state != State::Quiescing {
            return None;
        }
        if saved {
            self.state = State::Saved;
            Some(FinalSave::Saved)
        } else {
            self.state = State::Running;
            Some(FinalSave::FailedBackToRunning)
        }
    }

    /// The handover did not happen after all (the candidate could not be
    /// started, say) and this process stays: service resumes. The shells
    /// that were ended come back by the ordinary restore.
    pub fn resume(&mut self) {
        self.state = State::Running;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, name: &str, alive: bool, cwd_tracked: bool) -> TicketSession {
        TicketSession { id: id.into(), name: name.into(), alive, cwd_tracked, kept: false, busy: false }
    }

    fn two_alive() -> Vec<TicketSession> {
        vec![session("s1", "build", true, true), session("s2", "logs", true, true)]
    }

    fn token(ticket: &Ticket) -> Token {
        Token::parse(&ticket.token()).unwrap()
    }

    /// AC-1: the request changes nothing; going on with the ticket turns
    /// to Quiescing.
    #[test]
    fn a_request_hands_out_a_ticket_and_going_on_with_it_quiesces() {
        let mut guard = Guard::new("boot-1");
        guard.creation_accepted();
        guard.creation_accepted();
        let ticket = guard.ticket(true, two_alive());
        assert_eq!((ticket.boot_id.as_str(), ticket.generation, ticket.persist), ("boot-1", 2, true));
        assert_eq!(guard.state(), State::Running);
        assert!(guard.accepts_work());

        assert_eq!(guard.proceed(&token(&ticket)), Proceed::Quiescing);
        assert_eq!(guard.state(), State::Quiescing);
    }

    /// AC-2: a creation, a destruction or an exit while the confirmation is
    /// shown — going on does not go on.
    #[test]
    fn a_change_to_the_set_of_sessions_asks_again() {
        type Change = fn(&mut Guard);
        let changes: [(&str, Change); 3] =
            [("creation", Guard::creation_accepted), ("destruction", Guard::session_destroyed), ("exit", Guard::process_exited)];
        for (what, change) in changes {
            let mut guard = Guard::new("boot-1");
            guard.creation_accepted();
            let old = guard.ticket(true, two_alive());
            change(&mut guard);
            assert_eq!(guard.proceed(&token(&old)), Proceed::Reconfirm, "{what}");
            assert_eq!(guard.state(), State::Running, "{what}");
            assert!(guard.accepts_work(), "{what}");
            // The fresh ticket goes through.
            let fresh = guard.ticket(true, two_alive());
            assert_ne!(fresh.generation, old.generation, "{what}");
            assert_eq!(guard.proceed(&token(&fresh)), Proceed::Quiescing, "{what}");
        }
    }

    /// AC-3: a rename and output are not changes to the set. (The guard has
    /// nothing to call for them; the ticket's names may differ.)
    #[test]
    fn a_rename_or_output_does_not_invalidate_the_ticket() {
        let mut guard = Guard::new("boot-1");
        guard.creation_accepted();
        let ticket = guard.ticket(true, vec![session("s1", "old name", true, true)]);
        let renamed = guard.ticket(true, vec![session("s1", "new name", true, true)]);
        assert_eq!(renamed.token(), ticket.token());
        assert_eq!(guard.proceed(&token(&ticket)), Proceed::Quiescing);
    }

    #[test]
    fn a_ticket_of_another_boot_asks_again() {
        let mut earlier = Guard::new("boot-1");
        earlier.creation_accepted();
        let old = earlier.ticket(true, two_alive());
        let mut guard = Guard::new("boot-2");
        guard.creation_accepted();
        assert_eq!(old.generation, guard.generation());
        assert_eq!(guard.proceed(&token(&old)), Proceed::Reconfirm);
        assert_eq!(guard.state(), State::Running);
    }

    /// AC-4: from Quiescing on, creation and input are refused — and a
    /// second "go on" does not start a second handover.
    #[test]
    fn quiescing_takes_no_work_and_no_second_go() {
        let mut guard = Guard::new("boot-1");
        let ticket = guard.ticket(true, two_alive());
        assert_eq!(guard.proceed(&token(&ticket)), Proceed::Quiescing);
        assert!(!guard.accepts_work());
        assert_eq!(guard.proceed(&token(&ticket)), Proceed::AlreadyUnderWay);
        assert_eq!(guard.final_save(true), Some(FinalSave::Saved));
        assert_eq!(guard.state(), State::Saved);
        assert!(!guard.accepts_work());
        assert_eq!(guard.proceed(&token(&ticket)), Proceed::AlreadyUnderWay);
    }

    /// AC-5: a failed final save returns to Running and work is taken
    /// again; the next attempt starts from a ticket like any other.
    #[test]
    fn a_failed_final_save_goes_back_to_running() {
        let mut guard = Guard::new("boot-1");
        guard.creation_accepted();
        let ticket = guard.ticket(true, two_alive());
        guard.proceed(&token(&ticket));
        assert_eq!(guard.final_save(false), Some(FinalSave::FailedBackToRunning));
        assert_eq!(guard.state(), State::Running);
        assert!(guard.accepts_work());
        // No session was ended: the same ticket still describes the set.
        assert_eq!(guard.proceed(&token(&ticket)), Proceed::Quiescing);
    }

    #[test]
    fn a_final_save_result_outside_quiescing_changes_nothing() {
        let mut guard = Guard::new("boot-1");
        assert_eq!(guard.final_save(true), None);
        assert_eq!(guard.state(), State::Running);
        let ticket = guard.ticket(true, vec![]);
        guard.proceed(&token(&ticket));
        guard.final_save(true);
        assert_eq!(guard.final_save(false), None);
        assert_eq!(guard.state(), State::Saved);
    }

    #[test]
    fn a_handover_that_did_not_happen_resumes_service() {
        let mut guard = Guard::new("boot-1");
        let ticket = guard.ticket(true, two_alive());
        guard.proceed(&token(&ticket));
        guard.final_save(true);
        guard.resume();
        assert_eq!(guard.state(), State::Running);
        assert!(guard.accepts_work());
    }

    /// AC-8: with nothing alive there is no dialog; the ticket goes
    /// straight back — and a session born in between still asks.
    #[test]
    fn no_live_session_needs_no_confirmation_but_the_same_comparison() {
        let mut guard = Guard::new("boot-1");
        let empty = guard.ticket(true, vec![session("s0", "done", false, true)]);
        assert!(!empty.needs_confirmation());
        assert!(empty.confirmation().is_empty());
        guard.creation_accepted();
        assert_eq!(guard.proceed(&token(&empty)), Proceed::Reconfirm);
        let now = guard.ticket(true, vec![session("s1", "new", true, true)]);
        assert!(now.needs_confirmation());

        let mut quiet = Guard::new("boot-1");
        let empty = quiet.ticket(true, vec![]);
        assert_eq!(quiet.proceed(&token(&empty)), Proceed::Quiescing);
    }

    /// AC-1, AC-6, AC-7: what the confirmation says.
    #[test]
    fn the_confirmation_says_what_ends_and_what_comes_back() {
        let guard = Guard::new("boot-1");
        let text = guard.ticket(true, two_alive()).confirmation();
        assert_eq!(text, ["2 sessions will be ended, together with every process running in them.", "Names, working directories and history are restored afterwards."]);

        // FR-28: what is kept, and what is not.
        let keep = |mut s: TicketSession| {
            s.kept = true;
            s
        };
        let text = guard.ticket(true, vec![keep(session("s1", "build", true, true)), session("s2", "logs", true, true)]).confirmation();
        assert_eq!(text[..2], ["1 session will be ended, together with every process running in it.", "Ended: logs."]);
        assert_eq!(text[3], "1 session keeps running, with everything in it. Pages are disconnected for a moment.");
        let kept = guard.ticket(true, two_alive().into_iter().map(keep).collect());
        assert!(kept.needs_confirmation());
        assert_eq!(kept.confirmation(), ["2 sessions keep running, with everything in them. Pages are disconnected for a moment."]);

        let off = guard.ticket(false, two_alive().into_iter().map(keep).collect()).confirmation();
        assert_eq!(off.len(), 1);
        assert!(off[0].ends_with("Names, groups, order and locks of tabs are not kept (saving sessions is off)."), "{off:?}");

        let one = guard.ticket(true, vec![session("s1", "build", true, true), session("s0", "old", false, false)]).confirmation();
        assert_eq!(one, ["1 session will be ended, together with every process running in it.", "Names, working directories and history are restored afterwards."]);

        // Saving is off: nothing comes back — and no word about directories.
        let off = guard.ticket(false, vec![session("s1", "build", true, false)]).confirmation();
        assert_eq!(off, ["1 session will be ended, together with every process running in it.", "History is not restored (saving sessions is off)."]);

        // A shell whose directory is not tracked.
        let untracked = guard.ticket(true, vec![session("s1", "pwsh", true, false), session("s2", "bash", true, true)]).confirmation();
        assert_eq!(untracked[2], "pwsh returns to the directory it started in.");
        let untracked = guard.ticket(true, vec![session("s1", "pwsh", true, false), session("s2", "cmd", true, false)]).confirmation();
        assert_eq!(untracked[2], "pwsh, cmd return to the directory they started in.");
    }

    /// AC-9: the token on a command line.
    #[test]
    fn a_token_round_trips_and_nothing_else_is_a_token() {
        let guard = Guard::new("0b7e3c1a-9f2d-4c55-8a10-7d2e6f4b9c01");
        let ticket = guard.ticket(true, vec![]);
        assert_eq!(ticket.token(), "0b7e3c1a-9f2d-4c55-8a10-7d2e6f4b9c01.0");
        assert_eq!(Token::parse(&ticket.token()), Some(Token { boot_id: guard.boot_id.clone(), generation: 0 }));
        assert_eq!(Token::parse("boot.12"), Some(Token { boot_id: "boot".into(), generation: 12 }));
        for text in ["", "boot", "boot.", ".3", "boot.x", "boot.-1", "boot.01", "boot.1 ", " boot.1", "bo ot.1", "boot.1.5x", "boot.99999999999999999999999", "b/../t.1"] {
            assert_eq!(Token::parse(text), None, "{text:?}");
        }
    }

    /// AC-10: the command runs inside a session that would be ended.
    #[test]
    fn the_command_knows_when_it_runs_inside_a_session_that_would_end() {
        let guard = Guard::new("boot-1");
        let ticket = guard.ticket(true, vec![session("s1", "build", true, true), session("s2", "old", false, true)]);
        assert_eq!(ticket.own_session(Some("s1")).map(|s| s.name.as_str()), Some("build"));
        assert_eq!(ticket.own_session(Some("s2")), None);
        assert_eq!(ticket.own_session(Some("elsewhere")), None);
        assert_eq!(ticket.own_session(None), None);
    }
}
