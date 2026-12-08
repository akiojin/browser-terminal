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

/// The items, by what they do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemId {
    Update,
    Open,
    CopyToken,
    Start,
    Stop,
    Autostart,
    Channel,
    Quit,
}

/// The five groups, top to bottom, with a separator between two groups
/// (Issue #34): the update first — it is what the icon's badge points at
/// —, the everyday actions, the server, the settings, and Quit last.
pub const GROUPS: [&[ItemId]; 5] = [
    &[ItemId::Update],
    &[ItemId::Open, ItemId::CopyToken],
    &[ItemId::Start, ItemId::Stop],
    &[ItemId::Autostart, ItemId::Channel],
    &[ItemId::Quit],
];

impl ItemId {
    pub const ALL: [ItemId; 8] = [
        ItemId::Update,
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
            ItemId::Open => "open",
            ItemId::CopyToken => "copy-token",
            ItemId::Start => "start",
            ItemId::Stop => "stop",
            ItemId::Autostart => "autostart",
            ItemId::Channel => "channel",
            ItemId::Quit => "quit",
        }
    }

    pub fn from_name(name: &str) -> Option<ItemId> {
        ItemId::ALL.into_iter().find(|id| id.name() == name)
    }

    /// Whether the item carries a check mark (the two settings).
    pub fn checkable(self) -> bool {
        matches!(self, ItemId::Autostart | ItemId::Channel)
    }
}

/// What is known about updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// This copy cannot update itself (it is not an installed copy), or
    /// the server is stopped: there is nobody to ask.
    Unavailable,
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
    /// A newer version is offered, and applying it would end the `alive`
    /// open sessions — which the menu never does. The number is the one
    /// of now: it follows the sessions (`Service::recount`), and with
    /// none left this is `Available` again. Picking the item asks again.
    Sessions { version: String, alive: usize },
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
    /// The version that runs, as it calls itself: `0.5.1`, and with its
    /// channel when it is a release candidate (`0.5.1-rc.1`).
    pub version: String,
    pub update: Update,
}

/// Who asked the channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// The user, with the item.
    ByUser,
    /// The product: its look after the start and every few hours, and the
    /// look that follows a change of the channel.
    ByItself,
}

/// What is known after the channel was asked. `state` and `version` are
/// the answer's (`resident::check`): `available` with the offered version,
/// `up_to_date`, or something else — the channel could not be asked, or
/// what it offers is refused.
///
/// Nothing newer is *said* ("Up to date") only to the user who asked. An
/// answer that is no answer is not "up to date": the item is what it was
/// before the question.
pub fn after_check(state: Option<&str>, version: Option<&str>, asked: Asked) -> Update {
    match (state, version) {
        (Some("available"), Some(version)) => Update::Available(version.to_string()),
        (Some("up_to_date"), _) if asked == Asked::ByUser => Update::Latest,
        _ => Update::UpToDate,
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
                        Update::Unavailable => (format!("Check for updates (v{current})"), false, None),
                        Update::UpToDate => (format!("Check for updates (v{current})"), true, None),
                        Update::Checking => (format!("Checking for updates… (v{current})"), false, None),
                        Update::Latest => (format!("Up to date (v{current})"), true, None),
                        Update::Available(version) => (format!("Update available: v{version} (v{current} → v{version})"), true, None),
                        Update::Held { version, why } => {
                            (format!("Update available: v{version} (v{current} → v{version}, {why})"), true, None)
                        }
                        Update::Sessions { version, alive } => (
                            format!(
                                "Update available: v{version} (v{current} → v{version}, end {alive} session{} first)",
                                if *alive == 1 { "" } else { "s" }
                            ),
                            true,
                            None,
                        ),
                        Update::Applying(version) => (format!("Updating… (v{current} → v{version})"), false, None),
                    }
                }
                ItemId::Open => ("Open in browser".to_string(), state.serving && state.has_config, None),
                ItemId::CopyToken => ("Copy token".to_string(), state.has_config, None),
                ItemId::Start => ("Start server".to_string(), !state.serving, None),
                ItemId::Stop => ("Stop server".to_string(), state.serving, None),
                ItemId::Autostart => ("Start at login".to_string(), state.autostart_available, Some(state.autostart)),
                ItemId::Channel => ("Developer mode".to_string(), state.has_config, Some(state.rc)),
                ItemId::Quit => ("Quit".to_string(), true, None),
            };
            Item { id, title, enabled, checked }
        })
        .collect()
}

/// The icon carries the update badge (FR-7): a newer version is offered.
pub fn badge(state: &State) -> bool {
    matches!(state.update, Update::Available(_) | Update::Held { .. } | Update::Sessions { .. })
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
            version: "0.5.1".into(),
            update: Update::UpToDate,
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
            [vec!["update"], vec!["open", "copy-token"], vec!["start", "stop"], vec!["autostart", "channel"], vec!["quit"]]
        );
        let flat: Vec<ItemId> = GROUPS.iter().flat_map(|group| group.iter().copied()).collect();
        assert_eq!(flat, ItemId::ALL);
        for id in ItemId::ALL {
            assert_eq!(ItemId::from_name(id.name()), Some(id));
        }
        assert_eq!(ItemId::from_name("status"), None);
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
            Update::Sessions { version: "0.5.2".into(), alive: 2 },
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
                    version: "0.5.1".into(),
                    update: update.clone(),
                };
                let menu = items(&state);
                // The version that runs is in the update item, always.
                assert!(menu[0].title.contains("(v0.5.1"), "{}", menu[0].title);
                assert_eq!(menu.iter().map(|item| item.id).collect::<Vec<_>>(), ItemId::ALL, "{state:?}");
                // Exactly one of Start and Stop can be picked.
                assert_ne!(menu[3].enabled, menu[4].enabled, "{state:?}");
                assert_eq!(menu[4].enabled, state.serving, "{state:?}");
                // Only the two settings carry a check mark.
                for item in &menu {
                    assert_eq!(item.checked.is_some(), item.id.checkable(), "{state:?}");
                }
                assert!(menu[7].enabled && menu[7].title == "Quit");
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
        assert_eq!(shown(&state)[1..5], [("open", false), ("copy-token", true), ("start", true), ("stop", false)]);
        state.has_config = false;
        assert_eq!(shown(&state)[1..3], [("open", false), ("copy-token", false)]);
        assert_eq!(shown(&state)[6], ("channel", false));
        // Not an installed copy: start at login cannot be changed.
        state.autostart_available = false;
        assert_eq!(shown(&state)[5], ("autostart", false));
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
        // Open sessions in the way: how many there are now.
        state.update = Update::Sessions { version: "0.5.2".into(), alive: 2 };
        assert_eq!(first(&state), ("Update available: v0.5.2 (v0.5.1 → v0.5.2, end 2 sessions first)".to_string(), true, true));
        state.update = Update::Sessions { version: "0.5.2".into(), alive: 1 };
        assert_eq!(first(&state), ("Update available: v0.5.2 (v0.5.1 → v0.5.2, end 1 session first)".to_string(), true, true));
        state.update = Update::Applying("0.5.2".into());
        assert_eq!(first(&state), ("Updating… (v0.5.1 → v0.5.2)".to_string(), false, false));
        state.update = Update::Unavailable;
        assert_eq!(first(&state), ("Check for updates (v0.5.1)".to_string(), false, false));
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
        // Something newer: offered, whoever asked.
        for asked in [Asked::ByUser, Asked::ByItself] {
            assert_eq!(after_check(Some("available"), Some("0.5.2"), asked), Update::Available("0.5.2".into()));
        }
        // Nothing newer: said to the user who asked …
        assert_eq!(after_check(Some("up_to_date"), Some("0.5.1"), Asked::ByUser), Update::Latest);
        assert_eq!(after_check(Some("up_to_date"), None, Asked::ByUser), Update::Latest);
        // … and not announced when the product looked by itself.
        assert_eq!(after_check(Some("up_to_date"), Some("0.5.1"), Asked::ByItself), Update::UpToDate);
        // The channel could not be asked, or what it offers is refused:
        // that is not "up to date". The item is as before the question.
        for asked in [Asked::ByUser, Asked::ByItself] {
            assert_eq!(after_check(Some("error"), None, asked), Update::UpToDate);
            assert_eq!(after_check(Some("refused"), Some("0.5.2"), asked), Update::UpToDate);
            assert_eq!(after_check(None, None, asked), Update::UpToDate);
            // "available" without a version is no offer.
            assert_eq!(after_check(Some("available"), None, asked), Update::UpToDate);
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
            Update::Sessions { version: "0.5.2".into(), alive: 2 },
            Update::Applying("0.5.2".into()),
        ] {
            assert_eq!(menu_opened(&other), other);
        }
        // The whole round: asked, answered, seen once, as a rule again.
        let mut state = state();
        let said = |state: &State| items(state).remove(0).title;
        state.update = Update::Checking;
        state.update = after_check(Some("up_to_date"), Some("0.5.1"), Asked::ByUser);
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
        assert_eq!(ids, [ItemId::Update, ItemId::Open, ItemId::Start, ItemId::Stop, ItemId::Autostart]);
    }
}
