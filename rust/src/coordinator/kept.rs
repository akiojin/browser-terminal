//! What becomes of the tabs whose PTYs an earlier host left with their
//! holders (BT-003 FR-86).
use super::*;
use crate::pty::{Answered, Away, Identity, Left, LeftNow, Retained};
use crate::split::recovery::{self, Refused};
use crate::supervisor::terminal::{file::Terminal as Recorded, Reason};

/// How long a handover may take before the time without a bt is worth a word.
const HANDED_OVER: Duration = Duration::from_secs(60);
/// A page that comes later than this is not told of it any more.
const NEWS: Duration = Duration::from_secs(24 * 60 * 60);

/// The time before this host, for the pages. (Milliseconds since 1970, and the
/// names of the tabs.)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Absence {
    pub from: i64,
    pub to: i64,
    pub kept: Vec<String>,
    pub ended: Vec<String>,
}

impl Absence {
    pub(super) fn is_news(&self) -> bool {
        let since = chrono::Utc::now().timestamp_millis() - self.to;
        since < NEWS.as_millis() as i64
    }
}

/// One of them, as far as it was looked at.
pub(super) enum KeptNow {
    /// The history, the record and the holder agree on a place.
    GoOn(GoOn),
    /// Nothing is started in its place, and nothing is typed into it.
    Hold {
        why: String,
        /// Its holder, if it answers: then the tab can be closed.
        link: Option<Arc<dyn Retained>>,
        /// As [`GoOn::lock_unsure`].
        lock_unsure: bool,
    },
}

pub(super) struct GoOn {
    pub link: Arc<dyn Retained>,
    from: Point,
    /// Where the output of this PTY begins in the tab's stream, and where
    /// the history has to end for `from`.
    start: u64,
    /// (`None`: at its end.)
    end: Option<u64>,
    /// What was recorded of its terminal at that place (BT-009 FR-51).
    terminal: Result<Recorded, Reason>,
    /// How far (`raw`) a page of the host before may have seen its output,
    /// and answered what it asks.
    seen: u64,
    /// The store, its record and the holder do not name the same lock
    /// (BT-010 FR-18).
    lock_unsure: bool,
    /// What the host before noted, if it handed the PTY over.
    answered: Option<Answered>,
}

impl GoOn {
    /// This host does not go on with it: what the one before noted is for the
    /// next one.
    fn gives_back(self) -> Arc<dyn Retained> {
        if self.answered.is_some() {
            self.link.answered(self.answered);
        }
        self.link
    }
}

impl KeptNow {
    fn hold(why: impl Into<String>, link: Option<Arc<dyn Retained>>) -> Self {
        Self::Hold {
            why: why.into(),
            // (Without its holder nothing can be done to the tab.)
            lock_unsure: false,
            link,
        }
    }

    /// A restart of its shell was under way when the server ended.
    pub(super) fn interrupted(self) -> Self {
        match self {
            Self::GoOn(on) => Self::Hold {
                why: "a restart of its shell was interrupted".into(),
                lock_unsure: on.lock_unsure,
                link: Some(on.gives_back()),
            },
            hold => hold,
        }
    }

    /// The store says that its tab has ended: only the holder did not get to
    /// know.
    pub(super) fn over(self) -> Option<Self> {
        match self {
            Self::GoOn(GoOn { link, .. })
            | Self::Hold {
                link: Some(link), ..
            } => link.release(),
            Self::Hold { .. } => {}
        }
        None
    }

    /// `None`: nothing of it is there any more.
    fn of(left: Left, reading: Option<&StoreReading>) -> Option<Self> {
        let link = match left.now {
            LeftNow::Gone => return None,
            LeftNow::Unsure(why) => return Some(Self::hold(why, None)),
            LeftNow::Here(link) => link,
        };
        // One that was lost answered on after what it had last noted.
        let let_go = left.away.is_some_and(|away| away.let_go);
        if !let_go {
            link.answered(None);
        }
        // Whatever becomes of the tab, a key that is not known to be the
        // newest one opens nothing: also a tab that is held can be closed.
        let stored = reading.and_then(|r| r.plan.sessions.iter().find(|s| s.id == left.id));
        let kept = link.lock();
        let sure = match (&kept, stored.map(|s| &s.lock)) {
            // (It had only just been started.)
            (Ok(None), Some(_)) => true,
            (Ok(None | Some(None)), None | Some(None)) => true,
            (Ok(Some(Some(kept))), Some(Some(stored))) => kept.agrees(stored),
            // (Not in the store: nobody knows whom its key was given to.)
            _ => false,
        };
        let now = match kept {
            Ok(ref kept) => Self::continued(&left.id, &link, reading, kept.is_some()),
            Err(e) => Err(format!("its lock cannot be read ({e})")),
        };
        Some(match now {
            Ok(mut on) => {
                on.lock_unsure |= !sure;
                if let_go {
                    on.answered = on.link.was_answered().unwrap_or_else(|e| {
                        crate::log_warn!("terminal {}: what it was answered is not known: {e}", left.id);
                        None
                    });
                }
                Self::GoOn(on)
            }
            Err(why) => Self::Hold {
                why,
                link: Some(link),
                lock_unsure: !sure,
            },
        })
    }

    /// `asked`: which lock it has is known already. (The record names the one
    /// of the last save with a record; a tab on hold gets none.)
    fn continued(
        id: &str,
        link: &Arc<dyn Retained>,
        reading: Option<&StoreReading>,
        asked: bool,
    ) -> Result<GoOn, String> {
        let at = reading.and_then(|r| r.plan.sessions.iter().position(|s| s.id == id));
        let stored = reading.zip(at).map(|(r, at)| &r.plan.sessions[at]);
        let disk = reading.zip(at).and_then(|(r, at)| r.on_disk.get(at));
        let unread = disk.is_some_and(|d| !d.saved && d.start > 0);
        let Some((reading, stored)) = reading.zip(stored) else {
            // The server went before it had saved the new tab for the first
            // time (or saves nothing). All it had is still with the holder.
            return Self::begun(link);
        };
        let Identity {
            area,
            boot,
            holder,
            birth,
        } = link.identity();
        let owner = recovery::Owner {
            area,
            boot,
            holder,
            id: id.to_owned(),
            birth: birth.into_bytes(),
        };
        let found = match recovery::restore(reading, &link.records(), &owner) {
            Ok(found) => found,
            Err(Refused::NoRecord) if stored.scrollback.is_empty() && !unread => return Self::begun(link),
            Err(why) => return Err(why.to_string()),
        };
        let proof = link.witness(found.raw, found.out);
        let proof = proof.map_err(|e| format!("its terminal does not answer ({e})"))?;
        let proof = proof.ok_or("its terminal cannot prove where the saved history ends")?;
        if !found.launch_agrees {
            return Err("it is not certain which profile it runs with".into());
        }
        let seen = link.reaches();
        Ok(GoOn {
            link: link.clone(),
            seen: seen.map_err(|e| format!("its terminal does not answer ({e})"))?,
            from: found.point(proof).map_err(|e| e.to_string())?,
            start: found.seat.history_start,
            end: Some(found.history_end),
            terminal: follow::read(&link.records(), owner.birth, found.raw, found.out),
            lock_unsure: !asked && !found.lock_agrees,
            answered: None,
        })
    }

    fn begun(link: &Arc<dyn Retained>) -> Result<GoOn, String> {
        let no = |e| format!("its terminal does not answer ({e})");
        if link.witness(0, 0).map_err(no)?.is_none() {
            return Err("its output was saved, but there is no history of it".into());
        }
        Ok(GoOn {
            link: link.clone(),
            seen: link.reaches().map_err(no)?,
            from: link.origin().map_err(no)?,
            start: 0,
            end: None,
            // (Nobody can say at which sizes it was printed.)
            terminal: Err(Reason::NoRecord),
            lock_unsure: false,
            answered: None,
        })
    }
}

impl Session {
    /// The next host finds the lock beside the PTY as well (BT-010 FR-18).
    pub(super) fn keep_lock(&self) {
        if let Some(kept) = &self.kept {
            kept.link.0.locked(self.lock.clone());
        }
    }
}

impl KeptSeat {
    /// Of a shell that this host started.
    pub(super) fn started(link: Arc<dyn Retained>) -> Self {
        let place = link.origin().ok().map(|origin| (0, origin));
        Self {
            link: split::Link(link),
            at: place.is_some().then_some(0),
            place,
            started: true,
        }
    }

    /// Nothing of its output is in the history yet: it begins where that
    /// ends when the first comes.
    pub(super) fn starts_at(&self, end: u64) -> u64 {
        let begun = self
            .place
            .as_ref()
            .filter(|(_, p)| p.raw != 0 || p.out != 0);
        begun.map_or(end, |(start, _)| *start)
    }
}

impl Core {
    /// What was left, by the session's id. If that cannot be said, no tab of
    /// the store gets a shell.
    pub(super) fn left_by_the_former_host(
        &mut self,
        reading: Option<&StoreReading>,
    ) -> HashMap<String, KeptNow> {
        match self.backend.left() {
            Ok(left) => {
                self.away = left
                    .iter()
                    .filter_map(|left| Some((left.id.clone(), left.away?)))
                    .collect();
                left.into_iter()
                    .filter_map(|left| Some((left.id.clone(), KeptNow::of(left, reading)?)))
                    .collect()
            }
            Err(e) => {
                let why = format!("the terminals that were kept cannot be told: {e}");
                self.say(&why);
                let all = reading.into_iter().flat_map(|r| &r.plan.sessions);
                all.map(|s| (s.id.clone(), KeptNow::hold(why.clone(), None)))
                    .collect()
            }
        }
    }

    /// All the tabs are there again: for how long there was no bt, and what ran
    /// on meanwhile (BT-005 FR-19). Written down once, by the host that found
    /// them; the pages are told when they come.
    pub(super) fn note_absence(&mut self) {
        let away = std::mem::take(&mut self.away);
        let now = std::time::SystemTime::now();
        // (An update hands them over in a moment, and says so itself.)
        let long = |away: &Away| {
            !away.let_go
                || now
                    .duration_since(away.since)
                    .is_ok_and(|d| d >= HANDED_OVER)
        };
        let tabs: Vec<_> = self
            .sessions
            .iter()
            .filter_map(|s| Some((s, away.iter().find(|(id, a)| *id == s.id && long(a))?.1)))
            .collect();
        let Some(since) = tabs.iter().map(|(_, away)| away.since).min() else {
            return;
        };
        // (A tab that has a new shell now had one that ended with bt, or with
        // its holder.)
        let was = |s: &Session| {
            let away = tabs.iter().find(|(of, _)| of.id == s.id);
            let anew = s.alive && s.restored_replay;
            away.map(|(_, away)| away.over).or(anew.then_some(true))
        };
        let of = |over| {
            let tabs = self.sessions.iter();
            tabs.filter(move |s| was(s) == Some(over))
        };
        let shown = |over| {
            of(over)
                .map(|s| s.user_name.clone().unwrap_or_else(|| s.name.clone()))
                .collect::<Vec<_>>()
        };
        let logged = |over| {
            let tabs: Vec<_> = of(over)
                .map(|s| format!("{} ({})", s.name, s.id))
                .collect();
            match tabs.is_empty() {
                true => "none".to_owned(),
                false => tabs.join(", "),
            }
        };
        let time = |at| chrono::DateTime::<chrono::Local>::from(at);
        let time = |at| time(at).to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        let line = format!(
            "bt was not there from {} to {}; went on meanwhile: {}; ended meanwhile: {}",
            time(since),
            time(now),
            logged(false),
            logged(true)
        );
        let ms = |at| chrono::DateTime::<chrono::Utc>::from(at).timestamp_millis();
        let absence = Absence {
            from: ms(since),
            to: ms(now),
            kept: shown(false),
            ended: shown(true),
        };
        crate::log_info!("{line}");
        self.audit("server", "server", &line);
        self.absence = Some(absence);
    }

    fn say(&self, line: &str) {
        crate::log_warn!("session persistence: {line}");
        self.audit("server", "server", line);
    }

    /// Those that no open tab of the store claims.
    pub(super) fn left_over(&mut self, kept: HashMap<String, KeptNow>) {
        for (id, now) in kept {
            let past = self.past.iter().any(|p| p.id == id);
            match now {
                KeptNow::Hold {
                    why, link: None, ..
                } => {
                    self.say(&format!(
                        "a terminal of no open tab ({id}) is left alone: {why}"
                    ));
                }
                now if past => drop(now.over()),
                now => {
                    let new = NewSession {
                        id: Some(id.clone()),
                        kept: Some(now),
                        ..Default::default()
                    };
                    match self.create_session(new) {
                        Ok(at) => {
                            let name = self.sessions[at].name.clone();
                            self.say(&format!(
                                "{name} ({id}) had not been saved yet: its terminal was found"
                            ));
                        }
                        Err(e) => self.say(&format!(
                            "a terminal of no open tab ({id}) is left alone: {e}"
                        )),
                    }
                }
            }
        }
    }

    /// Whoever has a key of it: it opens nothing. The owner takes the tab over
    /// on the page.
    fn doubt_lock(&self, session: &mut Session) {
        let owner = session.lock.as_ref().map(|l| l.info.owner.clone());
        session.lock = Some(Lock::issue(owner.unwrap_or_else(|| "unknown".into())).0);
        session.keep_lock();
        self.audit(
            &session.name,
            "server",
            "lock: it could not be confirmed after the server's restart",
        );
    }

    /// The tab goes on: its history up to the place that was agreed on, and
    /// what its holder has after that. Or it is held.
    pub(super) fn go_on(
        &mut self,
        session: &mut Session,
        now: KeptNow,
        restored: Option<Restored>,
    ) {
        let (mut bytes, base, disk_from, saved) = match restored {
            Some(r) => {
                // (Also when the history could not be read: it is there, and
                // what comes goes on behind where the index says it ends.)
                let disk = r.on_disk;
                let base = disk.map_or(0, |d| d.start as usize);
                let from = disk.map_or(base, |d| d.from as usize);
                (r.scrollback, base, from, disk.is_some())
            }
            None => (Vec::new(), 0, 0, false),
        };
        let (mut held, mut recorded) = (None, None);
        let mut answered = None;
        match now {
            KeptNow::Hold {
                why,
                link,
                lock_unsure,
            } => held = Some((why, link, lock_unsure)),
            KeptNow::GoOn(on) => {
                let fits = on
                    .end
                    .map_or(Some(bytes.len()), |end| (end as usize).checked_sub(base));
                let fits = fits.filter(|&n| n <= bytes.len());
                let resumed = fits
                    .ok_or_else(|| "the saved history ends before it".to_owned())
                    .and_then(|n| {
                        let generation = on.link.identity().birth;
                        let sink = self.pty_sink(&session.id, generation);
                        let pty = self.backend.resume(&session.id, on.from.clone(), sink);
                        Ok((n, generation, pty.map_err(|e| e.to_string())?))
                    });
                match resumed {
                    Ok((n, generation, pty)) => {
                        // What follows was saved without its record, and
                        // comes from the holder again.
                        bytes.truncate(n);
                        recorded = Some((on.terminal, on.start, (on.from.raw < on.seen).then_some(on.seen)));
                        session.generation = generation;
                        session.pty = Some(PtyWorker::start(pty));
                        session.alive = true;
                        answered = on.answered.map(|answered| (answered, on.from.raw));
                        session.kept = Some(KeptSeat {
                            link: split::Link(on.link),
                            started: on.from.raw == 0 && on.from.out == 0,
                            at: (on.from.raw == 0).then_some(0),
                            place: Some((on.start, on.from)),
                        });
                        if on.lock_unsure {
                            self.doubt_lock(session);
                        }
                    }
                    Err(why) => {
                        let lock_unsure = on.lock_unsure;
                        held = Some((why, Some(on.gives_back()), lock_unsure));
                    }
                }
            }
        }
        if let Some((why, link, lock_unsure)) = held {
            self.say(&format!("{} ({}) is held: {why}", session.name, session.id));
            session.kept = link.map(|link| KeptSeat {
                link: split::Link(link),
                started: false,
                place: None,
                at: None,
            });
            session.held = Some(why);
            if lock_unsure {
                self.doubt_lock(session);
            }
        }
        let cap = self.cfg.scrollback_cap;
        if let Some(cwd) = session.osc7.feed(&bytes) {
            session.cwd = cwd;
            session.cwd_tracked = true;
        }
        session.title = session.titles.feed(&bytes).unwrap_or_default();
        if let Some((terminal, start, behind)) = recorded {
            let end = (base + bytes.len()) as u64;
            // What was printed before this program began says nothing of its
            // title; what it set may be further back than what is kept here.
            session.title = match &terminal {
                Ok(terminal) => terminal.about.title.clone(),
                Err(_) => {
                    let own = (start as usize).saturating_sub(base).min(bytes.len());
                    let title = TitleTracker::default().feed(&bytes[own..]);
                    title.unwrap_or_default()
                }
            };
            let recent = &bytes[bytes.len().saturating_sub(follow::RECENT)..];
            let tail = |at: u64| Some(bytes.get((at as usize).checked_sub(base)?..)?.to_vec());
            let mut terminal = follow::Terminal::resumed(terminal, session.size, end, recent, tail);
            let (cols, rows) = terminal.size();
            session.size = (cols, rows);
            session.sizes = vec![(end, (cols, rows))];
            terminal.watch(&session.id, &self.events);
            terminal.behind = behind;
            session.terminal = Some(terminal);
        }
        session.commands.feed(&bytes);
        session.bells.feed(&bytes);
        session.scrollback = History::continued(&bytes, base, cap);
        // (What is asked by a sequence that is still open is asked when the
        // rest of it comes: that is new, and nobody has answered it.)
        session.asked_before = session.escapes as i64 - escapes_in(session.scrollback.open_sequence()) as i64;
        if let Some((until, raw)) = answered {
            session.was_answered(until, raw);
        }
        session.disk_from = disk_from;
        if saved {
            let end = base + bytes.len();
            session.saved_to = Some(end);
            session.scrollback.mark_saved(end);
        }
        session.scrollback.keep_unsaved(self.cfg.store.is_some());
        if let Some(why) = session.input_held() {
            self.say(&format!(
                "nothing can be typed into {} ({}) yet: the state of its terminal is not certain ({why})",
                session.name, session.id
            ));
        }
        session
            .transcript
            .seed(&session.scrollback, cap.saturating_mul(4));
    }
}
