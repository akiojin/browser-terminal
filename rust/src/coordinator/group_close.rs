//! Confirming and closing a group is one coordinator command (BT-003 FR-83).
use super::*;
use serde_json::json;

const GROUP_DELETE_CONFIRMATION_TTL: Duration = Duration::from_secs(300);

pub enum Operation {
    Preview,
    DeleteEmpty,
    Ungroup,
    Close {
        confirmation: String,
        keys: HashMap<String, String>,
    },
}

#[derive(Debug, PartialEq)]
pub enum Refusal {
    Row(MoveError),
    Required(usize),
    Stale,
    Restarting(Vec<String>),
    Locked(Vec<String>),
}

#[derive(PartialEq)]
struct Snapshot {
    group: String,
    // Order and last activity may change while reading the dialog.
    members: HashMap<String, (uuid::Uuid, Option<String>)>,
}

#[derive(Default)]
pub(super) struct Confirmations(HashMap<String, (Instant, Snapshot)>);

impl Confirmations {
    fn issue(&mut self, snapshot: Snapshot, now: Instant) -> String {
        self.0
            .retain(|_, (at, _)| now.duration_since(*at) < GROUP_DELETE_CONFIRMATION_TTL);
        let id = uuid::Uuid::new_v4().to_string();
        self.0.insert(id.clone(), (now, snapshot));
        id
    }

    fn consume(&mut self, token: &str, now: Instant) -> Option<Snapshot> {
        let (at, snapshot) = self.0.remove(token)?;
        (now.duration_since(at) < GROUP_DELETE_CONFIRMATION_TTL).then_some(snapshot)
    }

    pub(super) fn lock_changed(&mut self, id: &str) {
        // Also catch unlocked -> locked -> unlocked while a preview is open.
        self.0.retain(|_, (_, s)| !s.members.contains_key(id));
    }
}

impl Core {
    pub(super) fn group_action(&mut self, id: &str, op: Operation) -> Result<Json, Refusal> {
        use Refusal::*;
        let now = Instant::now();
        let ticket = match &op {
            Operation::Close { confirmation, .. } => self.confirmations.consume(confirmation, now),
            _ => None,
        };
        if !self.guard.accepts_work() {
            return Err(Row(MoveError::Updating));
        }
        let group = self
            .layout()
            .groups
            .into_iter()
            .find(|g| g.id == id)
            .ok_or(Row(MoveError::NoSuchGroup))?;
        if id == tabs::DEFAULT_GROUP {
            return Err(Row(MoveError::Conflict));
        }
        let ok = json!({"ok":true});
        if matches!(op, Operation::DeleteEmpty | Operation::Ungroup) {
            if matches!(op, Operation::DeleteEmpty) && !group.sessions.is_empty() {
                return Err(Required(group.sessions.len()));
            }
            self.change_row(|row| row.ungroup(id)).map_err(Row)?;
            return Ok(ok);
        }
        let members: Vec<_> = group
            .sessions
            .iter()
            .map(|id| self.sessions.iter().find(|s| &s.id == id).ok_or(Stale))
            .collect::<Result<_, _>>()?;
        let snapshot = Snapshot {
            group: id.into(),
            members: members
                .iter()
                .map(|s| {
                    (
                        s.id.clone(),
                        (
                            s.generation,
                            s.lock.as_ref().map(|l| l.info.revision.clone()),
                        ),
                    )
                })
                .collect(),
        };
        let Operation::Close { keys, .. } = op else {
            let parents = crate::update::process::Parents::now();
            let running = group
                .sessions
                .iter()
                .filter(|id| self.running_in(id, &|pid| parents.has(pid)) == Some(true))
                .count();
            let confirmation = self.confirmations.issue(snapshot, Instant::now());
            return Ok(
                json!({"name":group.name,"sessions":group.sessions,"running":running,"confirmation":confirmation}),
            );
        };
        if ticket.as_ref() != Some(&snapshot) || members.is_empty() {
            return Err(Stale);
        }
        let restarting: Vec<_> = members
            .iter()
            .filter(|s| s.restarting)
            .map(|s| s.id.clone())
            .collect();
        if !restarting.is_empty() {
            return Err(Restarting(restarting));
        }
        let denied: Vec<_> = members
            .iter()
            .filter(|s| {
                s.lock
                    .as_ref()
                    .is_some_and(|l| !l.accepts(keys.get(&s.id).map(String::as_str)))
            })
            .map(|s| s.id.clone())
            .collect();
        if !denied.is_empty() {
            for id in &denied {
                self.audit(id, "http", "lock denied group close");
            }
            return Err(Locked(denied));
        }

        // From here on nothing can refuse. Keep individual closed frames and
        // PTY teardown until the complete new row and Past have been saved.
        let parents = crate::update::process::Parents::now();
        let (mut closed, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.sessions)
            .into_iter()
            .partition(|s| snapshot.members.contains_key(&s.id));
        self.sessions = kept;
        self.groups.retain(|g| g.id != id);
        for session in &mut closed {
            self.guard.session_destroyed();
            if let Some(lock) = &mut session.lock {
                lock.info.last_operation_at = now_rfc3339();
            }
            if session.alive
                && session
                    .pty
                    .as_ref()
                    .is_some_and(|pty| parents.has(pty.pid()))
            {
                session.untouched = false;
            }
            self.record_closed(session, ClosedBy::Tab);
        }
        self.persist_now();
        self.broadcast_all(&Outbound::Text(TABS_MOVED_MSG.to_string()));
        for session in closed {
            self.finish_closed(session, ClosedBy::Tab);
        }
        Ok(ok)
    }
}

impl Coordinator {
    pub async fn group_action(&self, id: String, op: Operation) -> Result<Json, Refusal> {
        self.ask(|reply| Command::GroupAction { id, op, reply })
            .await
            .unwrap_or(Err(Refusal::Row(MoveError::Updating)))
    }
}

#[test]
fn group_delete_ticket_boundary() {
    let mut tickets = Confirmations::default();
    let start = Instant::now();
    for seconds in [299, 300] {
        let token = tickets.issue(
            Snapshot {
                group: "g".into(),
                members: HashMap::new(),
            },
            start,
        );
        let now = start + Duration::from_secs(seconds);
        assert_eq!(tickets.consume(&token, now).is_some(), seconds < 300);
        assert!(tickets.consume(&token, now).is_none());
    }
}
