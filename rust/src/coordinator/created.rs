//! BT-003 FR-91: a new tab whose PTY a holder keeps is said to be there once
//! it is in the store. The coordinator goes on meanwhile. A store that cannot
//! be written does not take the tab from anybody: the answer says it then.
use super::*;

/// How long the save may take.
const WITHIN: Duration = Duration::from_secs(5);
/// How long after a failure it is tried again, for as long as the tab is open.
const AGAIN: Duration = Duration::from_secs(10);
/// To the page that opened the tab.
const NOT_SAVED_MSG: &str = r#"{"type":"not_saved"}"#;

/// Hears whether a save has the tab on disk.
pub(super) type Saved = Box<dyn FnOnce(bool) + Send>;

/// Who asked for the tab.
pub(super) enum Asked {
    /// A page: it is attached with the answer.
    Page(ClientTx, oneshot::Sender<Option<Attached>>),
    Api(oneshot::Sender<Result<SessionInfo, String>>),
    Reopen(oneshot::Sender<Result<Outcome, Denied>>),
}

pub(super) struct Waiting {
    info: SessionInfo,
    until: Instant,
    asked: Asked,
}

#[cfg(test)]
impl Waiting {
    pub(super) fn overdue(&mut self) {
        self.until = Instant::now();
    }
}

impl Core {
    /// `make` opens a tab. What it wants saved is left to [`Core::opened`]:
    /// one save, which is waited for.
    pub(super) fn opening<T, E>(
        &mut self,
        make: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        self.opening = Some(false);
        let made = make(self);
        let to_save = self.opening.take() == Some(true);
        if made.is_err() && to_save {
            self.persist_now();
        }
        made
    }

    /// The tab `id` was opened for `asked`.
    pub(super) fn opened(&mut self, id: &str, asked: Asked) {
        let Some(session) = self.sessions.iter().find(|s| s.id == id) else {
            return; // (made just now)
        };
        let waiting = Waiting {
            info: session.info(),
            until: Instant::now() + WITHIN,
            asked,
        };
        if session.kept.is_none() {
            self.persist_now();
            return self.answer(waiting, true);
        }
        match self.save_opened(id) {
            true => self.waiting.push(waiting),
            // Nothing is saved in this run.
            false => self.answer(waiting, true),
        }
    }

    fn save_opened(&mut self, id: &str) -> bool {
        let (events, tab) = (self.events.clone(), id.to_owned());
        let done: Saved = Box::new(move |saved| {
            let _ = events.send(Command::Opened { id: tab, saved });
        });
        self.persist(Some((id.to_owned(), done)))
    }

    /// What became of the save that [`Core::save_opened`] asked for.
    pub(super) fn opened_answer(&mut self, id: &str, saved: bool) {
        self.asked_again.take_if(|asked| asked == id);
        self.opened_saved(id, saved);
    }

    pub(super) fn opened_saved(&mut self, id: &str, saved: bool) {
        self.unsaved.retain(|tab| tab != id);
        if !saved && self.sessions.iter().any(|s| s.id == id) {
            self.unsaved.push(id.to_owned());
        }
        if !self.unsaved.is_empty() && self.persist_due.is_none() {
            self.persist_due = Some(Instant::now() + AGAIN);
        }
        if let Some(at) = self.waiting.iter().position(|w| w.info.id == id) {
            let waiting = self.waiting.remove(at);
            self.answer(waiting, saved);
        }
    }

    /// The delayed save. Whoever waits for a tab of [`Core::unsaved`] was told
    /// that the server goes on trying: that one's is asked about again. (Once
    /// at a time: a save that is asked about replaces no other that waits, and
    /// a disk that hangs would collect them.)
    pub(super) fn save_again(&mut self) {
        match self.unsaved.first().cloned() {
            Some(id) if self.asked_again.is_none() => {
                if self.save_opened(&id) {
                    self.asked_again = Some(id);
                }
            }
            _ => self.persist_now(),
        }
    }

    pub(super) fn opened_due(&self) -> Option<Instant> {
        self.waiting.iter().map(|w| w.until).min()
    }

    pub(super) fn opened_overdue(&mut self) {
        let now = Instant::now();
        while let Some(at) = self.waiting.iter().position(|w| w.until <= now) {
            let id = self.waiting[at].info.id.clone();
            self.opened_saved(&id, false);
        }
    }

    /// The tab at `index` is about to go: whoever waits for it sees it first.
    pub(super) fn opened_goes(&mut self, index: usize) {
        let id = self.sessions[index].id.clone();
        self.unsaved.retain(|tab| *tab != id);
        if let Some(at) = self.waiting.iter().position(|w| w.info.id == id) {
            let waiting = self.waiting.remove(at);
            self.answer(waiting, false);
        }
    }

    /// This host stops. (Its last save has them, and is not waited for here.)
    pub(super) fn opened_end(&mut self) {
        for waiting in std::mem::take(&mut self.waiting) {
            self.answer(waiting, false);
        }
    }

    fn answer(&mut self, waiting: Waiting, saved: bool) {
        let Waiting { info, asked, .. } = waiting;
        if !saved {
            let line = "the new tab is open, but it is not saved yet";
            self.audit(&info.name, "server", line);
        }
        let now = self.sessions.iter().find(|s| s.id == info.id);
        let mut info = now.map_or(info, Session::info);
        info.saved = (!saved).then_some(false);
        match asked {
            Asked::Page(client, reply) => {
                let attached = self.attach(AttachTarget::Existing(info.id), client.clone());
                if attached.is_some() && !saved {
                    let _ = client.send(Outbound::Text(NOT_SAVED_MSG.into()));
                }
                let _ = reply.send(attached);
            }
            Asked::Api(reply) => drop(reply.send(Ok(info))),
            Asked::Reopen(reply) => drop(reply.send(Ok(Outcome::Info(info)))),
        }
    }
}
