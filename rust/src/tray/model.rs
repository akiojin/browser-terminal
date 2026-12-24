//! The tray menu as data (BT-005 FR-5 – FR-7): which items there are, in
//! which order, and what each one says for a given state.
//!
//! The set of items and their order never change. A state change is a
//! change to an item that exists — its title, whether it can be picked,
//! its check mark — and never an item added, removed or moved (FR-6; the
//! lesson of Issue #50, where a menu that was rebuilt lost its items).
//! That includes the update item: it is always the first one, and says
//! what there is to say about updates — and, in brackets, always the
//! version that runs (Issue #125): there is no item for the version alone.
//! Right under it is the item that applies an offered update at once,
//! without the notice (Issue #129) — always there, to be picked only
//! while an update is offered.
//!
//! One submenu stands apart (BT-005 FR-23; Issue #222): what is there for
//! developers. It is made once, with a fixed set of items of its own
//! ([`DEVELOPER`], then the experiments — one item for each entry of
//! `experiments::ALL`), and is in the menu — right under "Developer mode" —
//! while that is on. While it is off the submenu is not in the menu at
//! all. The items above are the same, in the same order, either way.
//! Its first items are to be read, not picked: what the product measures
//! about itself (FR-25; Issue #223).

use crate::coordinator::Running;
use crate::diagnostics::Diagnostics;
use crate::experiments;

/// The items, by what they do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemId {
    Update,
    UpdateNow,
    Open,
    CopyToken,
    Start,
    Stop,
    Autostart,
    Channel,
    Quit,
    /// In the submenu for developers: what is measured (FR-25).
    Uptime,
    Sessions,
    Store,
    Memory,
    Clients,
    /// In the submenu for developers: the log, and the folder it is in.
    OpenLog,
    OpenLogFolder,
    /// The same: write the diagnostics file (FR-26).
    ExportDiagnostics,
    /// … and a switch for each experiment (FR-27): its place in
    /// `experiments::ALL`.
    Experiment(usize),
}

/// The items of the submenu for developers, top to bottom. Under them are
/// the experiments ([`developer_ids`]).
pub const DEVELOPER: &[ItemId] = &[
    ItemId::Uptime,
    ItemId::Sessions,
    ItemId::Store,
    ItemId::Memory,
    ItemId::Clients,
    ItemId::OpenLog,
    ItemId::OpenLogFolder,
    ItemId::ExportDiagnostics,
];

/// Every item of the submenu for developers, top to bottom.
pub fn developer_ids() -> impl Iterator<Item = ItemId> {
    DEVELOPER.iter().copied().chain((0..experiments::ALL.len()).map(ItemId::Experiment))
}

/// The submenu's own id and title.
pub const DEVELOPER_ID: &str = "developer";
pub const DEVELOPER_TITLE: &str = "Developer";

/// The five groups, top to bottom, with a separator between two groups
/// (Issue #34): the update first — it is what the icon's badge points at
/// —, the everyday actions, the server, the settings, and Quit last.
pub const GROUPS: [&[ItemId]; 5] = [
    &[ItemId::Update, ItemId::UpdateNow],
    &[ItemId::Open, ItemId::CopyToken],
    &[ItemId::Start, ItemId::Stop],
    &[ItemId::Autostart, ItemId::Channel],
    &[ItemId::Quit],
];

impl ItemId {
    /// The items of the menu itself. (Those of the submenu: [`developer_ids`].)
    pub const ALL: [ItemId; 9] = [
        ItemId::Update,
        ItemId::UpdateNow,
        ItemId::Open,
        ItemId::CopyToken,
        ItemId::Start,
        ItemId::Stop,
        ItemId::Autostart,
        ItemId::Channel,
        ItemId::Quit,
    ];

    /// The id the menu and the Node tray's command line use.
    pub fn name(self) -> &'static str {
        match self {
            ItemId::Update => "update",
            ItemId::UpdateNow => "update-now",
            ItemId::Open => "open",
            ItemId::CopyToken => "copy-token",
            ItemId::Start => "start",
            ItemId::Stop => "stop",
            ItemId::Autostart => "autostart",
            ItemId::Channel => "channel",
            ItemId::Quit => "quit",
            ItemId::Uptime => "uptime",
            ItemId::Sessions => "sessions",
            ItemId::Store => "store",
            ItemId::Memory => "memory",
            ItemId::Clients => "clients",
            ItemId::OpenLog => "open-log",
            ItemId::OpenLogFolder => "open-log-folder",
            ItemId::ExportDiagnostics => "export-diagnostics",
            ItemId::Experiment(at) => experiments::ALL[at].id,
        }
    }

    pub fn from_name(name: &str) -> Option<ItemId> {
        ItemId::ALL.into_iter().chain(developer_ids()).find(|id| id.name() == name)
    }

    /// Whether the item is in the submenu for developers: a pick of it
    /// counts only while Developer mode is on.
    pub fn for_developers(self) -> bool {
        developer_ids().any(|id| id == self)
    }

    /// Whether the item carries a check mark (the two settings, and the
    /// experiments).
    pub fn checkable(self) -> bool {
        matches!(self, ItemId::Autostart | ItemId::Channel | ItemId::Experiment(_))
    }
}

/// What is known about updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// This copy cannot update itself (it is not an installed copy), or
    /// the server is stopped: there is nobody to ask.
    Unavailable,
    /// The page can explain the hold, but no update may begin.
    RestorePending,
    /// Nothing newer is known. Picking the item asks the channel now.
    UpToDate,
    /// The user asked, and the channel has nothing newer: said until the
    /// menu has been opened once ([`menu_opened`]), then it is `UpToDate`
    /// again. Picking the item asks again.
    Latest,
    /// The channel is being asked.
    Checking,
    /// A newer version is offered. Picking the item applies it.
    Available(String),
    /// A newer version is offered, and applying it waits for something
    /// the menu does not decide (a consent only the command line takes).
    /// Picking the item asks again.
    Held { version: String, why: String },
    /// The update is announced (something runs in a session): it is
    /// applied when the notice of `seconds` is over. Picking the item
    /// takes it back — it is `Available` again.
    Announced { version: String, seconds: u64 },
    /// It is being applied.
    Applying(String),
}

/// Everything the menu shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    /// The server is serving (in this process).
    pub serving: bool,
    /// The config — with the token and the port — is known.
    pub has_config: bool,
    /// Start at login is registered for this install.
    pub autostart: bool,
    /// Start at login can be changed (an installed copy with its entry).
    pub autostart_available: bool,
    /// The release-candidate channel ("Developer mode").
    pub rc: bool,
    /// The experiments that are on (`experiments::on`).
    pub experiments: Vec<&'static str>,
    /// The version that runs, as it calls itself: `0.5.1`, and with its
    /// channel when it is a release candidate (`0.5.1-rc.1`).
    pub version: String,
    pub update: Update,
    /// The terminals that go on while the server is stopped. `None`: they
    /// end with it.
    pub running: Option<Running>,
    /// What was measured last. `None`: nothing was, and in particular
    /// while Developer mode is off.
    pub diagnostics: Option<Diagnostics>,
}

/// Who asked the channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// The user, with the item.
    ByUser,
    /// The product: its look after the start and every ten minutes
    /// ([`CHECK_EVERY`]), and the look that follows a change of the
    /// channel.
    ByItself,
}

/// The product's own look for an update: the first one, this long after
/// the server serves, and how long after each look the next one is
/// (BT-005 FR-18; Issue #238). Fixed values: a look is one request for
/// the list of releases — and two small files where something newer is
/// listed —, which the release service takes from one address far more
/// often than this.
pub const CHECK_AFTER_START: std::time::Duration = std::time::Duration::from_secs(30);
pub const CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Whether the channel is asked now, with the item as it is. Not while it
/// is being asked, and not while an update is announced or applied: the
/// item says that, and goes on saying it.
pub fn can_check(update: &Update) -> bool {
    !matches!(update, Update::RestorePending | Update::Checking | Update::Announced { .. } | Update::Applying(_))
}

/// What is known after the channel was asked. `state` and `version` are
/// the answer's (`resident::check`): `available` with the offered version,
/// `up_to_date`, or something else — the channel could not be asked, or
/// what it offers is refused.
///
/// Nothing newer is *said* ("Up to date") only to the user who asked. An
/// answer that is no answer is not "up to date": the item is what it was
/// before the question — `before`. That includes an update that was on
/// offer: a look every ten minutes that does not get through once (no
/// network, the service's limit) does not take the offer away. An offer
/// that waits for a consent (`Held`) stays that while the same version
/// is offered.
pub fn after_check(state: Option<&str>, version: Option<&str>, asked: Asked, before: &Update) -> Update {
    match (state, version) {
        (Some("available"), Some(version)) => match before {
            Update::Held { version: held, .. } if held == version => before.clone(),
            _ => Update::Available(version.to_string()),
        },
        (Some("up_to_date"), _) if asked == Asked::ByUser => Update::Latest,
        // The channel answered: nothing newer, or nothing it offers is taken.
        (Some("up_to_date"), _) | (Some("refused"), _) => Update::UpToDate,
        _ => match before {
            Update::Available(_) | Update::Held { .. } => before.clone(),
            _ => Update::UpToDate,
        },
    }
}

/// The channel was changed: what the other channel offered is not this
/// one's. The look that follows says what this one offers; if it gets no
/// answer, nothing is offered ([`after_check`] keeps what was before).
pub fn channel_changed(update: &Update) -> Update {
    match update {
        Update::Available(_) | Update::Held { .. } => Update::UpToDate,
        other => other.clone(),
    }
}

/// The menu is being opened. "Up to date" has been said once it has been
/// seen: the icon shows a state it is sent while its menu is open only
/// when the menu has closed, so the menu that opens now still says it,
/// and the next one says "Check for updates" again.
pub fn menu_opened(update: &Update) -> Update {
    match update {
        Update::Latest => Update::UpToDate,
        other => other.clone(),
    }
}

/// One item as shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: ItemId,
    pub title: String,
    pub enabled: bool,
    /// `Some` for the items that carry a check mark.
    pub checked: Option<bool>,
}

/// The menu for `state`: every item, always, in the fixed order.
///
/// There is no status line: whether the server runs is said by which of
/// Start and Stop can be picked — exactly one of them, always.
pub fn items(state: &State) -> Vec<Item> {
    ItemId::ALL
        .into_iter()
        .map(|id| {
            let (title, enabled, checked) = match id {
                // The version that runs is in the brackets, whatever
                // else the item says (Issue #125).
                ItemId::Update => {
                    let current = &state.version;
                    match &state.update {
                        Update::RestorePending => (format!("Restore on hold — PTY supervisor unverified (v{current})"), false, None),
                        Update::Unavailable => (format!("Check for updates (v{current})"), false, None),
                        Update::UpToDate => (format!("Check for updates (v{current})"), true, None),
                        Update::Checking => (format!("Checking for updates… (v{current})"), false, None),
                        Update::Latest => (format!("Up to date (v{current})"), true, None),
                        Update::Available(version) => (format!("Update available: v{version} (v{current} → v{version})"), true, None),
                        Update::Held { version, why } => {
                            (format!("Update available: v{version} (v{current} → v{version}, {why})"), true, None)
                        }
                        // Announced: the same item takes it back.
                        Update::Announced { version, seconds } => {
                            (format!("Updating in {seconds} s — pick to cancel (v{current} → v{version})"), true, None)
                        }
                        Update::Applying(version) => (format!("Updating… (v{current} → v{version})"), false, None),
                    }
                }
                // At once, without the notice: only while an update is
                // offered (or announced). What it does is in its name;
                // the versions are in the item above.
                ItemId::UpdateNow => {
                    ("Update now, without notice".to_string(), matches!(state.update, Update::Available(_) | Update::Announced { .. }), None)
                }
                ItemId::Open => ("Open in browser".to_string(), state.serving && state.has_config, None),
                ItemId::CopyToken => ("Copy token".to_string(), state.has_config, None),
                ItemId::Start => {
                    let on = match state.running.filter(|_| !state.serving) {
                        None | Some(Running::Tabs(0)) => "",
                        Some(Running::Tabs(1)) => " (1 terminal keeps running)",
                        Some(Running::Tabs(n)) => &format!(" ({n} terminals keep running)"),
                        Some(Running::Unknown) => " (terminals may be running)",
                    };
                    (format!("Start server{on}"), !state.serving, None)
                }
                ItemId::Stop => ("Stop server".to_string(), state.serving, None),
                ItemId::Autostart => ("Start at login".to_string(), state.autostart_available, Some(state.autostart)),
                ItemId::Channel => ("Developer mode".to_string(), state.has_config, Some(state.rc)),
                ItemId::Quit => {
                    let ends = match state.running {
                        None | Some(Running::Tabs(0)) => "",
                        Some(Running::Tabs(1)) => " (ends 1 terminal and the work in it)",
                        Some(Running::Tabs(n)) => &format!(" (ends {n} terminals and the work in them)"),
                        Some(Running::Unknown) => " (ends every terminal and the work in it)",
                    };
                    (format!("Quit{ends}"), true, None)
                }
                _ => unreachable!("not in the menu itself"),
            };
            Item { id, title, enabled, checked }
        })
        .collect()
}

/// The submenu for developers: every item of it, always, in its order.
/// Whether it is in the menu is [`shows_developer`]'s to say.
pub fn developer_items(state: &State) -> Vec<Item> {
    let unknown = Diagnostics::default();
    let measured = state.diagnostics.as_ref().unwrap_or(&unknown);
    developer_ids()
        .map(|id| {
            let (title, enabled, checked) = match id {
                ItemId::Uptime => (format!("Uptime: {}", measured.uptime_text()), false, None),
                ItemId::Sessions => (format!("Sessions: {}", measured.sessions_text()), false, None),
                ItemId::Store => (format!("Store: {}", measured.store_text()), false, None),
                ItemId::Memory => (format!("Memory: {}", measured.memory_text()), false, None),
                ItemId::Clients => (format!("Connected clients: {}", measured.clients_text()), false, None),
                ItemId::OpenLog => ("Open log".to_string(), true, None),
                ItemId::OpenLogFolder => ("Open log folder".to_string(), true, None),
                ItemId::ExportDiagnostics => ("Export diagnostics".to_string(), true, None),
                ItemId::Experiment(at) => (experiments::ALL[at].title.to_string(), true, Some(state.experiments.contains(&id.name()))),
                _ => unreachable!("not in the submenu"),
            };
            Item { id, title, enabled, checked }
        })
        .collect()
}

/// Whether the submenu for developers is in the menu.
pub fn shows_developer(state: &State) -> bool {
    state.rc
}

/// The ids of what is in the menu, top to bottom: every item, and the
/// submenu for developers under "Developer mode" while it is there.
pub fn order(state: &State) -> Vec<String> {
    let mut ids: Vec<String> = ItemId::ALL.iter().map(|id| id.name().to_string()).collect();
    if shows_developer(state) {
        let above = ItemId::ALL.iter().position(|id| *id == ItemId::Channel).expect("it is an item");
        ids.insert(above + 1, DEVELOPER_ID.to_string());
    }
    ids
}

/// The icon carries the update badge (FR-7): a newer version is offered.
pub fn badge(state: &State) -> bool {
    matches!(state.update, Update::Available(_) | Update::Held { .. } | Update::Announced { .. })
}

/// The items of `new` that differ from `old`: what has to be sent to the
/// menu. Both are whole menus, in the fixed order.
pub fn changes(old: &[Item], new: &[Item]) -> Vec<Item> {
    new.iter().zip(old).filter(|(new, old)| new != old).map(|(new, _)| new.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State {
            serving: true,
            has_config: true,
            autostart: false,
            autostart_available: true,
            rc: false,
            experiments: Vec::new(),
            version: "0.5.1".into(),
            update: Update::UpToDate,
            running: None,
            diagnostics: None,
        }
    }

    fn shown(state: &State) -> Vec<(&'static str, bool)> {
        items(state).into_iter().map(|item| (item.id.name(), item.enabled)).collect()
    }

    /// FR-5 (Issue #34): Update on top, Quit at the bottom, five groups.
    #[test]
    fn the_groups_are_the_five_of_issue_34_and_hold_every_item_once() {
        let grouped: Vec<Vec<&str>> = GROUPS.iter().map(|group| group.iter().map(|id| id.name()).collect()).collect();
        assert_eq!(
            grouped,
            [vec!["update", "update-now"], vec!["open", "copy-token"], vec!["start", "stop"], vec!["autostart", "channel"], vec!["quit"]]
        );
        let flat: Vec<ItemId> = GROUPS.iter().flat_map(|group| group.iter().copied()).collect();
        assert_eq!(flat, ItemId::ALL);
        for id in ItemId::ALL {
            assert_eq!(ItemId::from_name(id.name()), Some(id));
        }
        assert_eq!(ItemId::from_name("status"), None);
    }

    /// BT-005 FR-19, FR-20: what goes on while the server is stopped, and
    /// what Quit ends. Where the terminals end with the server, and where
    /// there are none, the items say what they always said.
    #[test]
    fn start_and_quit_say_what_becomes_of_the_terminals() {
        let said = |serving: bool, running: Option<Running>| {
            let state = State { serving, running, ..state() };
            let all = items(&state);
            assert_eq!(all.iter().map(|item| item.id).collect::<Vec<_>>(), ItemId::ALL);
            [ItemId::Start, ItemId::Quit].map(|id| all.iter().find(|item| item.id == id).unwrap().title.clone())
        };
        for serving in [true, false] {
            assert_eq!(said(serving, None), ["Start server", "Quit"]);
            assert_eq!(said(serving, Some(Running::Tabs(0))), ["Start server", "Quit"]);
        }
        assert_eq!(said(true, Some(Running::Tabs(2))), ["Start server", "Quit (ends 2 terminals and the work in them)"]);
        assert_eq!(
            said(false, Some(Running::Tabs(2))),
            ["Start server (2 terminals keep running)", "Quit (ends 2 terminals and the work in them)"]
        );
        assert_eq!(said(false, Some(Running::Tabs(1))), ["Start server (1 terminal keeps running)", "Quit (ends 1 terminal and the work in it)"]);
        assert_eq!(said(false, Some(Running::Unknown)), ["Start server (terminals may be running)", "Quit (ends every terminal and the work in it)"]);
    }

    /// FR-23 (Issue #222): what is there for developers is a submenu of
    /// its own, there while Developer mode is on, and none of its items is
    /// one of the menu's.
    #[test]
    fn the_submenu_for_developers_is_there_only_in_developer_mode() {
        let mut state = state();
        assert!(!shows_developer(&state));
        let without = items(&state);
        state.rc = true;
        assert!(shows_developer(&state));
        // The menu itself: only the check mark differs.
        let changed = changes(&without, &items(&state));
        assert_eq!(changed.iter().map(|item| item.id).collect::<Vec<_>>(), [ItemId::Channel]);
        assert_eq!(developer_items(&state).iter().map(|item| item.id).collect::<Vec<_>>(), developer_ids().collect::<Vec<_>>());
        for id in developer_ids() {
            assert!(id.for_developers() && !ItemId::ALL.contains(&id));
            assert_eq!(ItemId::from_name(id.name()), Some(id));
        }
        assert!(ItemId::ALL.iter().all(|id| !id.for_developers()));
    }

    /// FR-25 (Issue #223): what is measured is on top of the submenu, to be
    /// read and not picked, and a new value changes a title and no more.
    #[test]
    fn what_is_measured_is_on_top_of_the_submenu() {
        use crate::diagnostics::{Memory, Serving, Sessions, StoreSize};
        let mut state = state();
        state.rc = true;
        let said = |state: &State| developer_items(state).into_iter().take(5).map(|item| item.title).collect::<Vec<_>>();
        assert_eq!(said(&state), ["Uptime: unknown", "Sessions: unknown", "Store: unknown", "Memory: unknown", "Connected clients: unknown"]);
        let before = developer_items(&state);
        assert!(before.iter().take(5).all(|item| !item.enabled && item.checked.is_none()));
        assert!(before.iter().skip(5).all(|item| item.enabled));
        let memory = Memory { resident: 50 << 20, private: None };
        state.diagnostics = Some(Diagnostics {
            uptime: Some(std::time::Duration::from_secs(11520)),
            memory: Some(memory),
            serving: Serving::Now { sessions: Some(Sessions { open: 5, running: 4 }), clients: 2, store: StoreSize::Bytes(3 << 20) },
        });
        let now = said(&state);
        assert_eq!(now[..3], ["Uptime: 3 h 12 min", "Sessions: 5 open (4 running)", "Store: 3.0 MiB"]);
        assert!(now[3].starts_with("Memory: 50.0 MiB "), "{}", now[3]);
        assert_eq!(now[4], "Connected clients: 2");
        assert_eq!(changes(&before, &developer_items(&state)).len(), 5);
        // The menu itself has nothing of it.
        assert!(items(&state).iter().all(|item| !item.title.contains("MiB")));
    }

    /// FR-27 (Issue #225): every experiment there is has its switch, under
    /// the submenu's other items, and the switch says whether it is on.
    #[test]
    fn every_experiment_has_a_switch_in_the_submenu() {
        let mut state = state();
        state.rc = true;
        let switches = |state: &State| {
            let items = developer_items(state);
            assert!(items.iter().all(|item| item.checked.is_some() == item.id.checkable()));
            items[DEVELOPER.len()..].iter().map(|item| (item.id.name(), item.title.clone(), item.enabled, item.checked)).collect::<Vec<_>>()
        };
        // (From the one list there is: a new experiment changes no test.)
        let expected = |on: &str| experiments::ALL.iter().map(|e| (e.id, e.title.to_string(), true, Some(e.id == on))).collect::<Vec<_>>();
        assert_eq!(switches(&state), expected(""));
        state.experiments = vec!["only-in-tests"];
        assert_eq!(switches(&state), expected("only-in-tests"));
        assert!(expected("").len() >= 2);
    }

    /// FR-6, AC-1: whatever the state, the same items in the same order.
    #[test]
    fn every_state_shows_the_same_items_in_the_same_order() {
        let updates = [
            Update::Unavailable,
            Update::UpToDate,
            Update::Checking,
            Update::Latest,
            Update::Available("0.5.2".into()),
            Update::Held { version: "0.5.2".into(), why: "confirm with: bt update apply".into() },
            Update::Announced { version: "0.5.2".into(), seconds: 30 },
            Update::Applying("0.5.2".into()),
        ];
        for update in updates {
            for bits in 0..32u8 {
                let state = State {
                    serving: bits & 1 != 0,
                    has_config: bits & 2 != 0,
                    autostart: bits & 4 != 0,
                    autostart_available: bits & 8 != 0,
                    rc: bits & 16 != 0,
                    experiments: Vec::new(),
                    version: "0.5.1".into(),
                    update: update.clone(),
                    running: None,
                    diagnostics: None,
                };
                let menu = items(&state);
                // The version that runs is in the update item, always.
                assert!(menu[0].title.contains("(v0.5.1"), "{}", menu[0].title);
                assert_eq!(menu.iter().map(|item| item.id).collect::<Vec<_>>(), ItemId::ALL, "{state:?}");
                // Exactly one of Start and Stop can be picked.
                assert_ne!(menu[4].enabled, menu[5].enabled, "{state:?}");
                assert_eq!(menu[5].enabled, state.serving, "{state:?}");
                // "At once" is always there, under the update item, and
                // always says the same.
                assert_eq!((menu[1].id, menu[1].title.as_str()), (ItemId::UpdateNow, "Update now, without notice"));
                // Only the two settings carry a check mark.
                for item in &menu {
                    assert_eq!(item.checked.is_some(), item.id.checkable(), "{state:?}");
                }
                assert!(menu[8].enabled && menu[8].title == "Quit");
            }
        }
    }

    #[test]
    fn the_server_state_is_said_by_what_can_be_picked() {
        let mut state = state();
        assert_eq!(
            shown(&state),
            [
                ("update", true),
                ("update-now", false),
                ("open", true),
                ("copy-token", true),
                ("start", false),
                ("stop", true),
                ("autostart", true),
                ("channel", true),
                ("quit", true)
            ]
        );
        state.serving = false;
        // Stopped: nothing to open, but the token can still be copied.
        assert_eq!(shown(&state)[2..6], [("open", false), ("copy-token", true), ("start", true), ("stop", false)]);
        state.has_config = false;
        assert_eq!(shown(&state)[2..4], [("open", false), ("copy-token", false)]);
        assert_eq!(shown(&state)[7], ("channel", false));
        // Not an installed copy: start at login cannot be changed.
        state.autostart_available = false;
        assert_eq!(shown(&state)[6], ("autostart", false));
    }

    /// FR-7, AC-3: the badge and the first item say that there is an update.
    #[test]
    fn an_offered_update_is_the_first_item_and_the_badge() {
        let mut state = state();
        let first = |state: &State| {
            let item = items(state).remove(0);
            (item.title, item.enabled, badge(state))
        };
        assert_eq!(first(&state), ("Check for updates (v0.5.1)".to_string(), true, false));
        state.update = Update::Checking;
        assert_eq!(first(&state), ("Checking for updates… (v0.5.1)".to_string(), false, false));
        state.update = Update::Available("0.5.2".into());
        assert_eq!(first(&state), ("Update available: v0.5.2 (v0.5.1 → v0.5.2)".to_string(), true, true));
        state.update = Update::Held { version: "0.5.2".into(), why: "confirm with: bt update apply".into() };
        assert_eq!(
            first(&state),
            ("Update available: v0.5.2 (v0.5.1 → v0.5.2, confirm with: bt update apply)".to_string(), true, true)
        );
        // Announced: the same item takes it back.
        state.update = Update::Announced { version: "0.5.2".into(), seconds: 30 };
        assert_eq!(first(&state), ("Updating in 30 s — pick to cancel (v0.5.1 → v0.5.2)".to_string(), true, true));
        state.update = Update::Applying("0.5.2".into());
        assert_eq!(first(&state), ("Updating… (v0.5.1 → v0.5.2)".to_string(), false, false));
        state.update = Update::Unavailable;
        assert_eq!(first(&state), ("Check for updates (v0.5.1)".to_string(), false, false));
    }

    /// Issue #129: applying at once has an item of its own, right under
    /// the update item — to be picked while an update is offered or
    /// announced, and at no other time. Open tabs do not change it.
    #[test]
    fn applying_at_once_can_be_picked_while_an_update_is_offered() {
        let mut state = state();
        let now = |state: &State| {
            let item = items(state).remove(1);
            (item.id, item.title, item.enabled)
        };
        let item = |enabled| (ItemId::UpdateNow, "Update now, without notice".to_string(), enabled);
        for (update, enabled) in [
            (Update::Unavailable, false),
            (Update::UpToDate, false),
            (Update::Checking, false),
            (Update::Latest, false),
            (Update::Available("0.5.2".into()), true),
            (Update::Announced { version: "0.5.2".into(), seconds: 30 }, true),
            // A consent only the command line takes: not from the menu.
            (Update::Held { version: "0.5.2".into(), why: "needs: bt update apply --accept-store-format".into() }, false),
            (Update::Applying("0.5.2".into()), false),
        ] {
            state.update = update;
            assert_eq!(now(&state), item(enabled), "{:?}", state.update);
        }
        // A change of what is offered is a change of two items, no more.
        let before = self::state();
        let mut after = before.clone();
        after.update = Update::Available("0.5.2".into());
        let ids: Vec<ItemId> = changes(&items(&before), &items(&after)).into_iter().map(|item| item.id).collect();
        assert_eq!(ids, [ItemId::Update, ItemId::UpdateNow]);
    }

    /// Issue #125: the four states of the item, word for word, with the
    /// version that runs in each of them.
    #[test]
    fn the_update_item_says_the_running_version_in_each_of_its_four_states() {
        let mut state = state();
        let said = |state: &State| {
            let item = items(state).remove(0);
            (item.title, item.enabled)
        };
        // As a rule.
        assert_eq!(said(&state), ("Check for updates (v0.5.1)".to_string(), true));
        // The channel is being asked: it cannot be picked.
        state.update = Update::Checking;
        assert_eq!(said(&state), ("Checking for updates… (v0.5.1)".to_string(), false));
        // Something newer: picking it goes on to the update.
        state.update = Update::Available("0.5.2".into());
        assert_eq!(said(&state), ("Update available: v0.5.2 (v0.5.1 → v0.5.2)".to_string(), true));
        // Nothing newer.
        state.update = Update::Latest;
        assert_eq!(said(&state), ("Up to date (v0.5.1)".to_string(), true));
        assert!(!badge(&state), "nothing is offered: no badge");
    }

    /// Issue #125: a release candidate says its channel — the version is
    /// shown as the product calls itself — and so does what is offered.
    #[test]
    fn a_release_candidate_is_shown_with_its_channel() {
        let mut state = state();
        state.rc = true;
        state.version = "0.5.1-rc.1".into();
        let said = |state: &State| items(state).remove(0).title;
        assert_eq!(said(&state), "Check for updates (v0.5.1-rc.1)");
        state.update = Update::Checking;
        assert_eq!(said(&state), "Checking for updates… (v0.5.1-rc.1)");
        state.update = Update::Latest;
        assert_eq!(said(&state), "Up to date (v0.5.1-rc.1)");
        state.update = Update::Available("0.5.1-rc.2".into());
        assert_eq!(said(&state), "Update available: v0.5.1-rc.2 (v0.5.1-rc.1 → v0.5.1-rc.2)");
        // Developer mode on a final version: the version is what it is.
        state.version = "0.5.1".into();
        state.update = Update::UpToDate;
        assert_eq!(said(&state), "Check for updates (v0.5.1)");
        // The channel left again while a candidate still runs.
        state.rc = false;
        state.version = "0.5.1-rc.1".into();
        assert_eq!(said(&state), "Check for updates (v0.5.1-rc.1)");
    }

    /// Issue #125: what the item becomes when the channel has answered.
    #[test]
    fn the_answer_of_the_channel_decides_what_the_item_says_next() {
        let before = Update::UpToDate;
        // Something newer: offered, whoever asked.
        for asked in [Asked::ByUser, Asked::ByItself] {
            assert_eq!(after_check(Some("available"), Some("0.5.2"), asked, &before), Update::Available("0.5.2".into()));
        }
        // Nothing newer: said to the user who asked …
        assert_eq!(after_check(Some("up_to_date"), Some("0.5.1"), Asked::ByUser, &before), Update::Latest);
        assert_eq!(after_check(Some("up_to_date"), None, Asked::ByUser, &before), Update::Latest);
        // … and not announced when the product looked by itself.
        assert_eq!(after_check(Some("up_to_date"), Some("0.5.1"), Asked::ByItself, &before), Update::UpToDate);
        // The channel could not be asked, or what it offers is refused:
        // that is not "up to date". The item is as before the question.
        for asked in [Asked::ByUser, Asked::ByItself] {
            assert_eq!(after_check(Some("error"), None, asked, &before), Update::UpToDate);
            assert_eq!(after_check(Some("refused"), Some("0.5.2"), asked, &before), Update::UpToDate);
            assert_eq!(after_check(None, None, asked, &before), Update::UpToDate);
            // "available" without a version is no offer.
            assert_eq!(after_check(Some("available"), None, asked, &before), Update::UpToDate);
        }
    }

    /// Issue #238: the product looks every ten minutes, and a look that
    /// does not get through leaves what was on offer.
    #[test]
    fn the_product_looks_every_ten_minutes_and_a_look_without_an_answer_keeps_the_offer() {
        assert_eq!(CHECK_AFTER_START, std::time::Duration::from_secs(30));
        assert_eq!(CHECK_EVERY, std::time::Duration::from_secs(600));

        let offered = Update::Available("0.5.2".into());
        let held = Update::Held { version: "0.5.2".into(), why: "needs: bt update apply --accept-store-format".into() };
        for before in [&offered, &held] {
            // No answer: as before the question.
            assert_eq!(&after_check(Some("error"), None, Asked::ByItself, before), before);
            assert_eq!(&after_check(None, None, Asked::ByItself, before), before);
            assert_eq!(&after_check(Some("available"), None, Asked::ByItself, before), before);
            // An answer that takes the offer away does.
            assert_eq!(after_check(Some("up_to_date"), Some("0.5.1"), Asked::ByItself, before), Update::UpToDate);
            assert_eq!(after_check(Some("refused"), Some("0.5.2"), Asked::ByItself, before), Update::UpToDate);
            // A newer one replaces it.
            assert_eq!(after_check(Some("available"), Some("0.5.3"), Asked::ByItself, before), Update::Available("0.5.3".into()));
        }
        // The same version again: the offer that waits for a consent
        // goes on saying what it waits for.
        assert_eq!(after_check(Some("available"), Some("0.5.2"), Asked::ByItself, &offered), offered);
        assert_eq!(after_check(Some("available"), Some("0.5.2"), Asked::ByItself, &held), held);

        // Another channel: its offer is not kept, with or without an
        // answer. What is under way stays.
        for before in [&offered, &held] {
            let before = channel_changed(before);
            assert_eq!(before, Update::UpToDate);
            assert_eq!(after_check(Some("error"), None, Asked::ByItself, &before), Update::UpToDate);
        }
        for update in [Update::Unavailable, Update::Latest, Update::Announced { version: "0.5.2".into(), seconds: 30 }, Update::Applying("0.5.2".into())] {
            assert_eq!(channel_changed(&update), update);
        }

        // The channel is not asked over an update that is announced or
        // applied, nor twice at once.
        for update in [Update::Unavailable, Update::UpToDate, Update::Latest, offered.clone(), held.clone()] {
            assert!(can_check(&update), "{update:?}");
        }
        for update in [Update::Checking, Update::Announced { version: "0.5.2".into(), seconds: 30 }, Update::Applying("0.5.2".into())] {
            assert!(!can_check(&update), "{update:?}");
        }
    }

    /// Issue #125: "Up to date" is said until the menu has been opened;
    /// opening the menu changes nothing else.
    #[test]
    fn up_to_date_is_said_until_the_menu_has_been_opened() {
        assert_eq!(menu_opened(&Update::Latest), Update::UpToDate);
        for other in [
            Update::Unavailable,
            Update::UpToDate,
            Update::Checking,
            Update::Available("0.5.2".into()),
            Update::Held { version: "0.5.2".into(), why: "confirm with: bt update apply".into() },
            Update::Announced { version: "0.5.2".into(), seconds: 30 },
            Update::Applying("0.5.2".into()),
        ] {
            assert_eq!(menu_opened(&other), other);
        }
        // The whole round: asked, answered, seen once, as a rule again.
        let mut state = state();
        let said = |state: &State| items(state).remove(0).title;
        state.update = Update::Checking;
        state.update = after_check(Some("up_to_date"), Some("0.5.1"), Asked::ByUser, &Update::UpToDate);
        assert_eq!(said(&state), "Up to date (v0.5.1)");
        state.update = menu_opened(&state.update);
        assert_eq!(said(&state), "Check for updates (v0.5.1)");
        state.update = menu_opened(&state.update);
        assert_eq!(said(&state), "Check for updates (v0.5.1)");
    }

    /// FR-6: a state change reaches the menu as the items that differ.
    #[test]
    fn a_state_change_is_sent_as_the_items_that_differ() {
        let before = state();
        let mut after = before.clone();
        assert_eq!(changes(&items(&before), &items(&after)), []);
        after.autostart = true;
        let changed = changes(&items(&before), &items(&after));
        assert_eq!(changed.len(), 1);
        assert_eq!((changed[0].id, changed[0].checked), (ItemId::Autostart, Some(true)));
        after.serving = false;
        after.update = Update::Available("0.5.2".into());
        let ids: Vec<ItemId> = changes(&items(&before), &items(&after)).into_iter().map(|item| item.id).collect();
        assert_eq!(ids, [ItemId::Update, ItemId::UpdateNow, ItemId::Open, ItemId::Start, ItemId::Stop, ItemId::Autostart]);
    }
}
