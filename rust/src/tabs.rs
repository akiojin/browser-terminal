//! The tabs and their groups (BT-003 FR-59 to FR-67, FR-77 to FR-79, FR-83 to FR-85;
//! Issues #168, #169, #258). Pure: ids in, ids out — no session, no I/O.
//!
//! Every tab is in a group, always (Issue #258). The groups stand in an
//! order of their own, and the tabs of a group in an order within it: the
//! order of all tabs is the groups' tabs, one group after the other.
//!
//! One group is always there: the default group ([`DEFAULT_GROUP`]). It
//! takes the tabs nobody put anywhere — a new one that names no group, the
//! ones of a group that is deleted, the ones a store written before there
//! were groups for all holds without one. It can be named and coloured as
//! any other; it cannot be deleted.
//!
//! Non-default groups disappear when their last tab leaves (#272).
//! Creating or restoring an empty group is not a departure.
//!
//! A group remembers the tab of it that was looked at last
//! ([`Group::last_active`]): where a page lands that goes to the group.
//!
//! Every operation leaves the layout well-formed ([`Layout::tidy`]). One
//! that names a place and a group that do not go together is refused
//! ([`Refused::Conflict`]) and changes nothing.

use serde::{Deserialize, Serialize};

/// The colours a group can have (the names are the wire's and the
/// store's). A group that is given none gets the next one in turn.
pub const COLORS: [&str; 8] = ["blue", "green", "yellow", "orange", "red", "pink", "purple", "grey"];

/// The longest name of a group, in characters (as a session's name).
pub const GROUP_NAME_MAX: usize = 64;

/// The id of the group that is always there.
pub const DEFAULT_GROUP: &str = "default";
/// What the default group is called until it is given another name.
pub const DEFAULT_GROUP_NAME: &str = "General";
const DEFAULT_GROUP_COLOR: &str = "grey";

/// A group of tabs, as it is listed (`GET /groups`) and as the index keeps
/// it (field order is the wire's and the file's order).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    /// May be empty: a group without a name is its colour.
    pub name: String,
    pub color: String,
    /// Folded away: the page shows the group's heading and none of its tabs.
    pub collapsed: bool,
    /// Its tabs, in their order.
    pub sessions: Vec<String>,
    /// The tab of the group somebody looked at last (Issue #258); `None`:
    /// none yet, or that tab has left the group.
    #[serde(default)]
    pub last_active: Option<String>,
}

impl Group {
    fn default_group() -> Group {
        Group {
            id: DEFAULT_GROUP.to_string(),
            name: DEFAULT_GROUP_NAME.to_string(),
            color: DEFAULT_GROUP_COLOR.to_string(),
            collapsed: false,
            sessions: Vec::new(),
            last_active: None,
        }
    }
}

/// Which group a moved tab is to be in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Into {
    /// Not said: the group of the tab it is put in front of — or, put at
    /// an end, the group it is in.
    AsPlaced,
    /// The default group.
    None,
    /// This group.
    Group(String),
}

/// Why an operation changed nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// A session that was named has no tab.
    NoSuchTab,
    /// The tab (or the group) to move in front of is not there.
    NoSuchPlace,
    /// The group that was named is not there.
    NoSuchGroup,
    /// The place and the group do not go together: the tab to stand in
    /// front of is in another group. Or: the default group was to be deleted.
    Conflict,
    /// What was sent is not a name, a colour or a list of tabs.
    Invalid,
}

/// A group's name as it is kept: without control characters, trimmed, and
/// no longer than [`GROUP_NAME_MAX`] characters.
pub fn clean_name(name: &str) -> String {
    let cleaned: String = name.chars().filter(|c| !c.is_control()).collect();
    cleaned.trim().chars().take(GROUP_NAME_MAX).collect::<String>().trim_end().to_string()
}

/// The tabs in their order, and the groups.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Layout {
    /// All tabs: the groups' tabs, one group after the other.
    pub order: Vec<String>,
    /// The groups, in their order. The default group is one of them.
    pub groups: Vec<Group>,
    /// The tabs that are pinned (BT-003 FR-77), in the order of the tabs:
    /// a pinned tab stands first in its group.
    pub pins: Vec<String>,
}

impl Layout {
    /// The tabs `order` in the groups `groups` as far as they fit (a store
    /// can hold anything): tidy.
    pub fn new(order: Vec<String>, groups: Vec<Group>) -> Layout {
        Layout::with_pins(order, groups, Vec::new())
    }

    /// … with the tabs `pins` pinned.
    pub fn with_pins(order: Vec<String>, groups: Vec<Group>, pins: Vec<String>) -> Layout {
        let mut layout = Layout { order, groups, pins };
        layout.tidy();
        layout
    }

    pub fn is_pinned(&self, id: &str) -> bool {
        self.pins.iter().any(|s| s == id)
    }

    /// The group the tab `id` is in (every tab of a tidy layout is in one).
    pub fn group_of(&self, id: &str) -> Option<&str> {
        self.groups.iter().find(|g| g.sessions.iter().any(|s| s == id)).map(|g| g.id.as_str())
    }

    fn has_tab(&self, id: &str) -> bool {
        self.order.iter().any(|s| s == id)
    }

    fn has_group(&self, id: &str) -> bool {
        self.groups.iter().any(|g| g.id == id)
    }

    /// Make the layout well-formed. `order` says which tabs there are; a
    /// group's tabs are tabs that are there, each tab is in the first group
    /// that names it, and one no group names is the default group's (behind
    /// the tabs that has, in the order of `order`). A group id is one
    /// group; the default group is there (first, when it had to be made).
    /// In a group the pinned tabs stand first. A group's last-looked-at tab
    /// is one of its tabs. Names and colours are what they may be. Then
    /// `order` is the groups' tabs, one group after the other.
    pub fn tidy(&mut self) {
        let mut tabs: Vec<String> = Vec::with_capacity(self.order.len());
        for id in std::mem::take(&mut self.order) {
            if !tabs.contains(&id) {
                tabs.push(id);
            }
        }
        let mut ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        self.groups.retain(|g| !g.id.is_empty() && ids.insert(g.id.clone()));
        if !self.has_group(DEFAULT_GROUP) {
            self.groups.insert(0, Group::default_group());
        }
        // A tab is in one group.
        let mut taken: Vec<String> = Vec::new();
        for group in &mut self.groups {
            let mut own: Vec<String> = Vec::new();
            for s in std::mem::take(&mut group.sessions) {
                if tabs.contains(&s) && !taken.contains(&s) && !own.contains(&s) {
                    own.push(s);
                }
            }
            taken.extend(own.iter().cloned());
            group.sessions = own;
        }
        // Every tab is in a group.
        let loose: Vec<String> = tabs.iter().filter(|s| !taken.contains(s)).cloned().collect();
        if !loose.is_empty() {
            let default = self.groups.iter_mut().find(|g| g.id == DEFAULT_GROUP).expect("the default group is there");
            default.sessions.extend(loose);
        }
        let pinned = std::mem::take(&mut self.pins);
        for group in &mut self.groups {
            let (first, rest): (Vec<String>, Vec<String>) = std::mem::take(&mut group.sessions).into_iter().partition(|s| pinned.contains(s));
            group.sessions = first.into_iter().chain(rest).collect();
            group.name = clean_name(&group.name);
            if !COLORS.contains(&group.color.as_str()) {
                group.color = COLORS[0].to_string();
            }
            if group.last_active.as_ref().is_some_and(|s| !group.sessions.contains(s)) {
                group.last_active = None;
            }
        }
        self.order = self.groups.iter().flat_map(|g| g.sessions.iter().cloned()).collect();
        self.pins = self.order.iter().filter(|s| pinned.contains(s)).cloned().collect();
    }

    /// Pin the tab `id`, or unpin it (BT-003 FR-77). Pinned, it stands
    /// behind the tabs of its group pinned before it; unpinned, it is the
    /// first of the group's tabs that are not pinned.
    pub fn pin(&mut self, id: &str, on: bool) -> Result<(), Refused> {
        if !self.has_tab(id) {
            return Err(Refused::NoSuchTab);
        }
        if self.is_pinned(id) == on {
            return Ok(());
        }
        // Behind the pinned tabs of its group (pinned: the last of them;
        // unpinned: the first of the others — the tidying does the rest).
        let pins = self.pins.clone();
        if let Some(group) = self.groups.iter_mut().find(|g| g.sessions.iter().any(|s| s == id)) {
            group.sessions.retain(|s| s != id);
            let at = group.sessions.iter().filter(|s| pins.contains(s)).count();
            group.sessions.insert(at, id.to_string());
        }
        self.pins.retain(|s| s != id);
        if on {
            self.pins.push(id.to_string());
        }
        self.tidy();
        Ok(())
    }

    // Only an explicit departure can retire a group. In particular, tidy()
    // also runs on restore and must preserve groups that were already empty.
    fn detach(&mut self, leaving: impl Fn(&String) -> bool, destination: Option<&str>) {
        self.groups.retain_mut(|g| {
            let was_empty = g.sessions.is_empty();
            g.sessions.retain(|id| !leaving(id));
            // A reorder can temporarily remove the destination's only tab.
            was_empty || !g.sessions.is_empty() || g.id == DEFAULT_GROUP || Some(g.id.as_str()) == destination
        });
    }

    pub fn without(&mut self, gone: &str) {
        self.detach(|id| id == gone, None);
        self.order.retain(|s| s != gone);
        self.tidy();
    }

    /// The tab `id` was looked at (a person chose it in a page): it is the
    /// one its group remembers. Says whether that changed anything.
    pub fn activate(&mut self, id: &str) -> Result<bool, Refused> {
        let group = self.groups.iter_mut().find(|g| g.sessions.iter().any(|s| s == id)).ok_or(Refused::NoSuchTab)?;
        if group.last_active.as_deref() == Some(id) {
            return Ok(false);
        }
        group.last_active = Some(id.to_string());
        Ok(true)
    }

    /// The colour a new group gets when none is said: the first one no
    /// group has, or the one after the last group's.
    fn next_color(&self) -> String {
        COLORS
            .iter()
            .find(|c| !self.groups.iter().any(|g| g.color == **c))
            .copied()
            .unwrap_or(COLORS[self.groups.len() % COLORS.len()])
            .to_string()
    }

    /// Move the tab `id` to in front of the tab `before` (`None`: to the
    /// end of the group), into the group `into`. The tab to stand in front
    /// of is one of that group.
    pub fn move_tab(&mut self, id: &str, before: Option<&str>, into: Into) -> Result<(), Refused> {
        if !self.has_tab(id) {
            return Err(Refused::NoSuchTab);
        }
        if let Some(before) = before {
            if !self.has_tab(before) {
                return Err(Refused::NoSuchPlace);
            }
        }
        let own = self.group_of(id).ok_or(Refused::NoSuchTab)?.to_string();
        let target: String = match into {
            Into::AsPlaced => match before {
                Some(before) => self.group_of(before).ok_or(Refused::NoSuchPlace)?.to_string(),
                None => own.clone(),
            },
            Into::None => DEFAULT_GROUP.to_string(),
            Into::Group(group) => {
                if !self.has_group(&group) {
                    return Err(Refused::NoSuchGroup);
                }
                group
            }
        };
        if let Some(before) = before {
            if self.group_of(before) != Some(target.as_str()) {
                return Err(Refused::Conflict);
            }
        }
        // To in front of itself: where it is (the tab after it is the place).
        let before: Option<String> = match before {
            Some(b) if b == id => {
                let group = self.groups.iter().find(|g| g.id == own).expect("its group is there");
                let at = group.sessions.iter().position(|s| s == id).expect("it is in its group");
                group.sessions.get(at + 1).cloned()
            }
            other => other.map(str::to_string),
        };
        let mut next = self.clone();
        next.detach(|s| s == id, Some(&target));
        let group = next.groups.iter_mut().find(|g| g.id == target).expect("the group is there");
        let at = match &before {
            Some(before) => group.sessions.iter().position(|s| s == before).expect("the place is in the group"),
            None => group.sessions.len(),
        };
        group.sessions.insert(at, id.to_string());
        next.tidy();
        *self = next;
        Ok(())
    }

    /// Make a new group `id` of the tabs `sessions` — none: an empty one.
    /// The tabs leave the groups they were in. The group stands behind the
    /// group the first of them (in the order of the tabs) was in; an empty
    /// one is the last. Answers the group.
    pub fn group(&mut self, id: String, name: &str, color: Option<&str>, sessions: &[String]) -> Result<Group, Refused> {
        if id.is_empty() || self.has_group(&id) {
            return Err(Refused::Invalid);
        }
        if sessions.iter().any(|s| !self.has_tab(s)) {
            return Err(Refused::NoSuchTab);
        }
        let color = match color {
            Some(color) if COLORS.contains(&color) => color.to_string(),
            Some(_) => return Err(Refused::Invalid),
            None => self.next_color(),
        };
        let mut next = self.clone();
        let chosen: Vec<String> = next.order.iter().filter(|s| sessions.contains(s)).cloned().collect();
        let at = match chosen.first() {
            Some(first) => next.groups.iter().position(|g| g.sessions.contains(first)).map_or(next.groups.len(), |i| i + 1),
            None => next.groups.len(),
        };
        // Reserve its position before detaching tabs can remove earlier groups.
        next.groups.insert(at, Group { id: id.clone(), name: clean_name(name), color, collapsed: false, sessions: vec![], last_active: None });
        next.detach(|s| chosen.contains(s), None);
        next.groups.iter_mut().find(|g| g.id == id).expect("new group").sessions = chosen;
        next.tidy();
        let made = next.groups.iter().find(|g| g.id == id).cloned().ok_or(Refused::Invalid)?;
        *self = next;
        Ok(made)
    }

    /// Delete the group `id`: its tabs are the default group's then
    /// (behind the tabs that has). The default group is not deleted.
    pub fn ungroup(&mut self, id: &str) -> Result<(), Refused> {
        let at = self.groups.iter().position(|g| g.id == id).ok_or(Refused::NoSuchGroup)?;
        if id == DEFAULT_GROUP {
            return Err(Refused::Conflict);
        }
        self.groups.remove(at);
        self.tidy();
        Ok(())
    }

    /// Change the name, the colour or the folding of the group `id` —
    /// what is `None` stays. Answers the group.
    pub fn edit(&mut self, id: &str, name: Option<&str>, color: Option<&str>, collapsed: Option<bool>) -> Result<Group, Refused> {
        if color.is_some_and(|c| !COLORS.contains(&c)) {
            return Err(Refused::Invalid);
        }
        let group = self.groups.iter_mut().find(|g| g.id == id).ok_or(Refused::NoSuchGroup)?;
        if let Some(name) = name {
            group.name = clean_name(name);
        }
        if let Some(color) = color {
            group.color = color.to_string();
        }
        if let Some(collapsed) = collapsed {
            group.collapsed = collapsed;
        }
        Ok(group.clone())
    }

    /// Move the group `id`, all of it, to in front of the group `before`
    /// (`None`: to the end).
    pub fn move_group(&mut self, id: &str, before: Option<&str>) -> Result<(), Refused> {
        let from = self.groups.iter().position(|g| g.id == id).ok_or(Refused::NoSuchGroup)?;
        if let Some(before) = before {
            if !self.has_group(before) {
                return Err(Refused::NoSuchPlace);
            }
            if before == id {
                return Ok(()); // in front of itself: where it is
            }
        }
        let group = self.groups.remove(from);
        let at = match before {
            Some(before) => self.groups.iter().position(|g| g.id == before).expect("the place is there"),
            None => self.groups.len(),
        };
        self.groups.insert(at, group);
        self.tidy();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn group(id: &str, color: &str, sessions: &[&str]) -> Group {
        Group { id: id.into(), name: id.to_uppercase(), color: color.into(), collapsed: false, sessions: ids(sessions), last_active: None }
    }

    /// `[default: a d g] [x: b c] [y: e f]`.
    fn row() -> Layout {
        Layout::new(ids(&["a", "b", "c", "d", "e", "f", "g"]), vec![group("x", "blue", &["b", "c"]), group("y", "green", &["e", "f"])])
    }

    /// The layout as text: `[default: a] [x: b c] [y:]`.
    fn shown(layout: &Layout) -> String {
        // (The order of all tabs is the groups' tabs, always.)
        assert_eq!(layout.order, layout.groups.iter().flat_map(|g| g.sessions.iter().cloned()).collect::<Vec<_>>());
        layout
            .groups
            .iter()
            .map(|g| if g.sessions.is_empty() { format!("[{}:]", g.id) } else { format!("[{}: {}]", g.id, g.sessions.join(" ")) })
            .collect::<Vec<_>>()
            .join(" ")
    }

    // --- every tab is in a group (Issue #258) ---

    #[test]
    fn the_default_group_is_always_there_and_takes_the_tabs_no_group_names() {
        // No tab, no group: the default group, empty.
        let empty = Layout::new(vec![], vec![]);
        assert_eq!(shown(&empty), "[default:]");
        let d = &empty.groups[0];
        assert_eq!((d.name.as_str(), d.color.as_str(), d.collapsed, d.last_active.clone()), (DEFAULT_GROUP_NAME, "grey", false, None));
        // Tabs and no group (a store from before there were groups).
        assert_eq!(shown(&Layout::new(ids(&["a", "b"]), vec![])), "[default: a b]");
        // Groups, and tabs in none of them (a store from before every tab
        // was in one): the groups as they were, the others in the default
        // group, which stands first.
        assert_eq!(shown(&row()), "[default: a d g] [x: b c] [y: e f]");
        // A default group the store has stays where it is, as it is.
        let kept = Layout::new(
            ids(&["a", "b", "c"]),
            vec![group("x", "blue", &["b"]), Group { name: "Mine".into(), color: "pink".into(), collapsed: true, ..group(DEFAULT_GROUP, "", &["c"]) }],
        );
        assert_eq!(shown(&kept), "[x: b] [default: c a]");
        let d = &kept.groups[1];
        assert_eq!((d.name.as_str(), d.color.as_str(), d.collapsed), ("Mine", "pink", true));
        // Tidy again: the same.
        let mut again = kept.clone();
        again.tidy();
        assert_eq!(again, kept);
    }

    #[test]
    fn a_layout_that_is_not_well_formed_is_made_so() {
        // (A store can hold anything.) A tab that is not there; a tab in
        // two groups; a tab twice; a group without tabs (it stays); two
        // groups of one id; a group without an id; a colour that is none;
        // a name with a control character; a last-looked-at tab that is
        // not the group's.
        let layout = Layout::new(
            ids(&["a", "b", "c", "d", "e", "a"]),
            vec![
                Group { name: " late\u{7} ".into(), color: "mauve".into(), collapsed: true, last_active: Some("e".into()), ..group("y", "", &["e", "gone", "e"]) },
                Group { last_active: Some("d".into()), ..group("x", "red", &["a", "c"]) },
                group("z", "blue", &["c", "d"]),
                group("x", "pink", &["b"]),
                group("w", "grey", &[]),
                group("", "grey", &["b"]),
            ],
        );
        assert_eq!(shown(&layout), "[default: b] [y: e] [x: a c] [z: d] [w:]");
        let y = &layout.groups[1];
        assert_eq!((y.name.as_str(), y.color.as_str(), y.collapsed, y.last_active.as_deref()), ("late", "blue", true, Some("e")));
        assert_eq!(layout.groups[2].last_active, None);
    }

    #[test]
    fn a_tab_is_moved_within_its_group_and_into_another() {
        // Within its group.
        let mut l = row();
        l.move_tab("c", Some("b"), Into::Group("x".into())).unwrap();
        assert_eq!(shown(&l), "[default: a d g] [x: c b] [y: e f]");
        l.move_tab("c", None, Into::Group("x".into())).unwrap();
        assert_eq!(shown(&l), "[default: a d g] [x: b c] [y: e f]");
        // Into another group: at its front, in its middle, at its end.
        let mut l = row();
        l.move_tab("a", Some("e"), Into::Group("y".into())).unwrap();
        assert_eq!(shown(&l), "[default: d g] [x: b c] [y: a e f]");
        l.move_tab("d", Some("f"), Into::Group("y".into())).unwrap();
        assert_eq!(shown(&l), "[default: g] [x: b c] [y: a e d f]");
        l.move_tab("b", None, Into::Group("y".into())).unwrap();
        assert_eq!(shown(&l), "[default: g] [x: c] [y: a e d f b]");
        // Into the default group: by its id, and by "no group".
        l.move_tab("e", None, Into::Group(DEFAULT_GROUP.into())).unwrap();
        assert_eq!(shown(&l), "[default: g e] [x: c] [y: a d f b]");
        l.move_tab("a", Some("g"), Into::None).unwrap();
        assert_eq!(shown(&l), "[default: a g e] [x: c] [y: d f b]");
        // To where it is: nothing changes.
        let was = l.clone();
        l.move_tab("g", Some("g"), Into::None).unwrap();
        l.move_tab("g", Some("e"), Into::AsPlaced).unwrap();
        l.move_tab("e", None, Into::AsPlaced).unwrap();
        l.move_tab("e", Some("e"), Into::Group(DEFAULT_GROUP.into())).unwrap();
        assert_eq!(l, was);
    }

    #[test]
    fn only_a_non_default_group_losing_its_last_tab_is_removed() {
        let mut l = Layout::new(ids(&["a", "b", "c"]), vec![group("x", "blue", &["b"])]);
        // Moved out of it.
        l.move_tab("b", Some("c"), Into::None).unwrap();
        assert_eq!(shown(&l), "[default: a b c]");
        l.group("x".into(), "work", None, &[]).unwrap();
        assert_eq!(shown(&l), "[default: a b c] [x:]");
        // An empty group takes a tab.
        l.move_tab("c", None, Into::Group("x".into())).unwrap();
        assert_eq!(shown(&l), "[default: a b] [x: c]");
        // Reordering the only tab is not a departure.
        l.move_tab("c", None, Into::AsPlaced).unwrap();
        assert_eq!(shown(&l), "[default: a b] [x: c]");
        l.without("c");
        assert_eq!(shown(&l), "[default: a b]");
        // The default group survives the last close.
        l.without("a");
        l.without("b");
        assert_eq!(shown(&l), "[default:]");
        l.without("nope");
        assert_eq!(shown(&l), "[default:]");
    }

    #[test]
    fn a_place_and_a_group_that_do_not_go_together_are_refused_and_change_nothing() {
        let l = row();
        let refused = |id: &str, before: Option<&str>, into: Into| {
            let mut tried = l.clone();
            let why = tried.move_tab(id, before, into).unwrap_err();
            assert_eq!(tried, l, "{id} {before:?} changed something");
            why
        };
        // In front of a tab of another group than the one said.
        assert_eq!(refused("a", Some("c"), Into::None), Refused::Conflict);
        assert_eq!(refused("a", Some("c"), Into::Group("y".into())), Refused::Conflict);
        assert_eq!(refused("b", Some("f"), Into::Group("x".into())), Refused::Conflict);
        assert_eq!(refused("g", Some("a"), Into::Group("y".into())), Refused::Conflict);
        // In front of itself, into another group.
        assert_eq!(refused("a", Some("a"), Into::Group("x".into())), Refused::Conflict);
        // What is not there.
        assert_eq!(refused("nope", None, Into::None), Refused::NoSuchTab);
        assert_eq!(refused("a", Some("nope"), Into::None), Refused::NoSuchPlace);
        assert_eq!(refused("a", Some("b"), Into::Group("nope".into())), Refused::NoSuchGroup);
        assert_eq!(refused("a", None, Into::Group("nope".into())), Refused::NoSuchGroup);
    }

    #[test]
    fn a_move_that_does_not_say_the_group_takes_the_one_of_the_place() {
        // (Issue #168's request: a place, and no group.)
        let mut l = row();
        l.move_tab("a", Some("c"), Into::AsPlaced).unwrap();
        assert_eq!(shown(&l), "[default: d g] [x: b a c] [y: e f]");
        l.move_tab("a", Some("d"), Into::AsPlaced).unwrap();
        assert_eq!(shown(&l), "[default: a d g] [x: b c] [y: e f]");
        // To the end: the end of the group it is in.
        l.move_tab("a", None, Into::AsPlaced).unwrap();
        assert_eq!(shown(&l), "[default: d g a] [x: b c] [y: e f]");
        l.move_tab("b", None, Into::AsPlaced).unwrap();
        assert_eq!(shown(&l), "[default: d g a] [x: c b] [y: e f]");
    }

    #[test]
    fn a_new_group_is_made_of_tabs_or_of_none() {
        let mut l = Layout::new(ids(&["a", "b", "c", "d"]), vec![]);
        let made = l.group("x".into(), "  build\u{7} ", None, &ids(&["c", "a"])).unwrap();
        // Behind the group the first of its tabs was in.
        assert_eq!(shown(&l), "[default: b d] [x: a c]");
        assert_eq!((made.name.as_str(), made.color.as_str(), made.collapsed, made.sessions.clone(), made.last_active.clone()), ("build", "blue", false, ids(&["a", "c"]), None));
        // The next one gets the next colour; a colour can be said. Of no
        // tab: an empty group, the last.
        let made = l.group("y".into(), "", None, &[]).unwrap();
        assert_eq!((made.color.as_str(), made.sessions.len()), ("green", 0));
        assert_eq!(shown(&l), "[default: b d] [x: a c] [y:]");
        assert_eq!(l.group("z".into(), "", Some("pink"), &ids(&["a"])).unwrap().color, "pink");
        assert_eq!(shown(&l), "[default: b d] [x: c] [z: a] [y:]");
        // Moving every member into a new group removes the old one, leaving y untouched.
        l.group("w".into(), "", None, &ids(&["d", "b", "c"])).unwrap();
        assert_eq!(shown(&l), "[default:] [w: b d c] [z: a] [y:]");
        // What is refused.
        let was = l.clone();
        assert_eq!(l.group("v".into(), "", None, &ids(&["nope"])).unwrap_err(), Refused::NoSuchTab);
        assert_eq!(l.group("v".into(), "", Some("mauve"), &ids(&["d"])).unwrap_err(), Refused::Invalid);
        assert_eq!(l.group("z".into(), "", None, &ids(&["d"])).unwrap_err(), Refused::Invalid);
        assert_eq!(l.group(DEFAULT_GROUP.into(), "", None, &[]).unwrap_err(), Refused::Invalid);
        assert_eq!(l.group("".into(), "", None, &[]).unwrap_err(), Refused::Invalid);
        assert_eq!(l, was);
    }

    #[test]
    fn a_group_is_renamed_coloured_folded_and_deleted_and_the_default_group_is_not_deleted() {
        let mut l = row();
        let g = l.edit("x", Some(" api "), None, None).unwrap();
        assert_eq!((g.name.as_str(), g.color.as_str(), g.collapsed), ("api", "blue", false));
        let g = l.edit("x", None, Some("red"), Some(true)).unwrap();
        assert_eq!((g.name.as_str(), g.color.as_str(), g.collapsed), ("api", "red", true));
        assert_eq!(l.edit("x", Some(""), None, Some(false)).unwrap().name, "");
        assert_eq!(l.edit("x", None, Some("mauve"), None).unwrap_err(), Refused::Invalid);
        assert_eq!(l.edit("nope", Some("n"), None, None).unwrap_err(), Refused::NoSuchGroup);
        // Folding is each group's own: several are folded, or none.
        l.edit("x", None, None, Some(true)).unwrap();
        l.edit("y", None, None, Some(true)).unwrap();
        assert_eq!(l.groups.iter().map(|g| g.collapsed).collect::<Vec<_>>(), [false, true, true]);
        // The default group is named and coloured as any other …
        let d = l.edit(DEFAULT_GROUP, Some("Inbox"), Some("pink"), Some(true)).unwrap();
        assert_eq!((d.id.as_str(), d.name.as_str(), d.color.as_str(), d.collapsed), (DEFAULT_GROUP, "Inbox", "pink", true));
        // … and not deleted.
        let was = l.clone();
        assert_eq!(l.ungroup(DEFAULT_GROUP).unwrap_err(), Refused::Conflict);
        assert_eq!(l, was);
        // Deleted: its tabs are the default group's, behind the ones it has.
        l.ungroup("x").unwrap();
        assert_eq!(shown(&l), "[default: a d g b c] [y: e f]");
        assert_eq!(l.ungroup("x").unwrap_err(), Refused::NoSuchGroup);
        // An empty one is deleted too.
        l.group("n".into(), "", None, &[]).unwrap();
        l.ungroup("n").unwrap();
        assert_eq!(shown(&l), "[default: a d g b c] [y: e f]");
        // A name is no longer than it may be.
        let long = "n".repeat(GROUP_NAME_MAX + 9);
        assert_eq!(l.edit("y", Some(&long), None, None).unwrap().name.chars().count(), GROUP_NAME_MAX);
    }

    #[test]
    fn a_group_is_moved_among_the_groups() {
        let mut l = row();
        l.group("n".into(), "", None, &[]).unwrap();
        assert_eq!(shown(&l), "[default: a d g] [x: b c] [y: e f] [n:]");
        l.move_group("y", Some(DEFAULT_GROUP)).unwrap();
        assert_eq!(shown(&l), "[y: e f] [default: a d g] [x: b c] [n:]");
        // An empty one, and the default group, are moved as any other.
        l.move_group("n", Some("x")).unwrap();
        assert_eq!(shown(&l), "[y: e f] [default: a d g] [n:] [x: b c]");
        l.move_group(DEFAULT_GROUP, None).unwrap();
        assert_eq!(shown(&l), "[y: e f] [n:] [x: b c] [default: a d g]");
        // To where it is.
        let was = l.clone();
        l.move_group("n", Some("n")).unwrap();
        l.move_group("n", Some("x")).unwrap();
        l.move_group(DEFAULT_GROUP, None).unwrap();
        assert_eq!(l, was);
        // What is not there.
        assert_eq!(l.move_group("y", Some("nope")).unwrap_err(), Refused::NoSuchPlace);
        assert_eq!(l.move_group("nope", None).unwrap_err(), Refused::NoSuchGroup);
        assert_eq!(l, was);
    }

    // --- the tab of a group that was looked at last (Issue #258) ---

    #[test]
    fn a_group_remembers_the_tab_looked_at_last_until_that_tab_leaves_it() {
        let mut l = row();
        let last = |l: &Layout| l.groups.iter().map(|g| g.last_active.clone().unwrap_or_default()).collect::<Vec<_>>().join(",");
        assert_eq!(last(&l), ",,");
        assert_eq!(l.activate("c"), Ok(true));
        assert_eq!(l.activate("d"), Ok(true));
        assert_eq!(last(&l), "d,c,");
        // Again: nothing changes.
        assert_eq!(l.activate("c"), Ok(false));
        // Another tab of the group: that one.
        assert_eq!(l.activate("b"), Ok(true));
        assert_eq!(last(&l), "d,b,");
        // A tab that is not there.
        assert_eq!(l.activate("nope"), Err(Refused::NoSuchTab));
        // Moved within its group, it is still the one; so when another tab comes or goes.
        l.move_tab("b", None, Into::Group("x".into())).unwrap();
        l.move_tab("a", None, Into::Group("x".into())).unwrap();
        l.move_group("x", None).unwrap();
        l.edit("x", Some("n"), None, Some(true)).unwrap();
        assert_eq!(last(&l), "d,,b");
        // Moved to another group: its old group remembers none, and the new one what it did.
        l.move_tab("b", None, Into::Group("y".into())).unwrap();
        assert_eq!(last(&l), "d,,");
        // Closed: none.
        l.without("d");
        assert_eq!(last(&l), ",,");
        // The group deleted: the default group remembers what it did.
        l.activate("g").unwrap();
        l.activate("e").unwrap();
        l.ungroup("y").unwrap();
        assert_eq!((shown(&l), last(&l)), ("[default: g e f b] [x: c a]".to_string(), "g,".to_string()));
    }

    // --- Pinned tabs (BT-003 FR-77; Issues #197, #258) ---

    #[test]
    fn a_pinned_tab_stands_first_in_its_group() {
        let mut r = row();
        r.pin("g", true).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("[default: g a d] [x: b c] [y: e f]".to_string(), ids(&["g"])));
        // Behind the ones pinned before it; in its own group.
        r.pin("d", true).unwrap();
        r.pin("c", true).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("[default: g d a] [x: c b] [y: e f]".to_string(), ids(&["g", "d", "c"])));
        // Unpinned: the first of the group's tabs that are not pinned.
        r.pin("g", false).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("[default: d g a] [x: c b] [y: e f]".to_string(), ids(&["d", "c"])));
        // What is so already stays so; a tab that is not there is said.
        let was = r.clone();
        r.pin("d", true).unwrap();
        r.pin("a", false).unwrap();
        assert_eq!(r, was);
        assert_eq!(r.pin("zz", true), Err(Refused::NoSuchTab));
        // A closed tab is pinned no more.
        r.without("d");
        assert_eq!((shown(&r), r.pins.clone()), ("[default: g a] [x: c b] [y: e f]".to_string(), ids(&["c"])));
    }

    #[test]
    fn moves_keep_the_pinned_tabs_first_in_their_group() {
        let mut r = row();
        r.pin("a", true).unwrap();
        r.pin("d", true).unwrap();
        assert_eq!(shown(&r), "[default: a d g] [x: b c] [y: e f]");
        // A pinned tab goes no further than the last of the pinned.
        r.move_tab("a", None, Into::AsPlaced).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("[default: d a g] [x: b c] [y: e f]".to_string(), ids(&["d", "a"])));
        // A tab that is not pinned comes no further forward than behind them.
        r.move_tab("g", Some("d"), Into::AsPlaced).unwrap();
        assert_eq!(shown(&r), "[default: d a g] [x: b c] [y: e f]");
        // Into another group: it stays pinned, and is the first there.
        r.move_tab("d", None, Into::Group("x".into())).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("[default: a g] [x: d b c] [y: e f]".to_string(), ids(&["a", "d"])));
        // Made a group of: pinned still.
        r.group("n".into(), "N", None, &ids(&["g", "a"])).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("[default:] [n: a g] [x: d b c] [y: e f]".to_string(), ids(&["a", "d"])));
        // Its group deleted: pinned in the default group.
        r.ungroup("x").unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("[default: d b c] [n: a g] [y: e f]".to_string(), ids(&["d", "a"])));
    }

    #[test]
    fn a_layout_from_a_store_is_made_well_formed_with_its_pins() {
        // (As a store from before Issue #258 has them: pinned, in no group.)
        let r = Layout::with_pins(ids(&["a", "b", "c", "d"]), vec![group("x", "blue", &["a", "b"])], ids(&["d", "b", "zz", "b"]));
        assert_eq!((shown(&r), r.pins.clone()), ("[default: d c] [x: b a]".to_string(), ids(&["d", "b"])));
        // Without pins: as it was.
        assert_eq!(Layout::new(ids(&["a", "b"]), vec![]).pins, ids(&[]));
    }

    #[test]
    fn a_group_is_written_with_what_it_remembers_and_read_without() {
        let g = Group { last_active: Some("b".into()), ..group("x", "blue", &["a", "b"]) };
        let text = serde_json::to_string(&g).unwrap();
        assert_eq!(text, r#"{"id":"x","name":"X","color":"blue","collapsed":false,"sessions":["a","b"],"last_active":"b"}"#);
        assert_eq!(serde_json::from_str::<Group>(&text).unwrap(), g);
        // (A store from before Issue #258.)
        let old: Group = serde_json::from_str(r#"{"id":"x","name":"X","color":"blue","collapsed":false,"sessions":["a","b"]}"#).unwrap();
        assert_eq!(old, group("x", "blue", &["a", "b"]));
    }
}
