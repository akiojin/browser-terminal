//! The row of tabs: its order and its groups (BT-003 FR-59 to FR-67;
//! Issues #168, #169). Pure: ids in, ids out — no session, no I/O.
//!
//! The tabs are one row, in one order. A group is a stretch of that row:
//! its tabs stand next to each other, under a name and a colour, and can
//! be folded away. So the order of the groups is the order of the tabs,
//! and nothing else needs to be kept for it.
//!
//! A group is there as long as it has a tab. It is made by putting tabs
//! into it; when its last tab leaves (moved out, or closed) it is gone.
//! Taking a group apart ([`Layout::ungroup`]) leaves its tabs where they
//! are, in no group.
//!
//! Every operation leaves the row well-formed ([`Layout::tidy`]): each tab
//! in at most one group, each group in one piece and not empty. An
//! operation that would put a tab into the middle of a group it is not to
//! be in is refused ([`Refused::Conflict`]) and changes nothing.

use serde::{Deserialize, Serialize};

/// The colours a group can have (the names are the wire's and the
/// store's). A group that is given none gets the next one in turn.
pub const COLORS: [&str; 8] = ["blue", "green", "yellow", "orange", "red", "pink", "purple", "grey"];

/// The longest name of a group, in characters (as a session's name).
pub const GROUP_NAME_MAX: usize = 64;

/// A group of tabs, as it is listed (`GET /groups`) and as the index keeps
/// it (field order is the wire's and the file's order).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    /// May be empty: a group without a name is its colour.
    pub name: String,
    pub color: String,
    /// Folded away: the page shows the group's label and none of its tabs.
    pub collapsed: bool,
    /// Its tabs, in the order of the row.
    pub sessions: Vec<String>,
}

/// Which group a moved tab is to be in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Into {
    /// Not said (a caller that knows no groups): the group the place lies
    /// inside of, or none.
    AsPlaced,
    /// No group.
    None,
    /// This group.
    Group(String),
}

/// Why an operation changed nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// A session that was named has no tab.
    NoSuchTab,
    /// The tab to move in front of is not there.
    NoSuchPlace,
    /// The group that was named is not there.
    NoSuchGroup,
    /// The place and the group do not go together: the tab would stand
    /// inside a group it is not in, or apart from the one it is in.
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

/// The row: the tabs in their order, and the groups.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Layout {
    pub order: Vec<String>,
    pub groups: Vec<Group>,
    /// The tabs that are pinned (BT-003 FR-77), in the order of the row:
    /// they stand first, and in no group.
    pub pins: Vec<String>,
}

impl Layout {
    /// The row of `order` with `groups` as far as they fit it (a store can
    /// hold anything): tidy.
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

    /// The group the tab `id` is in.
    pub fn group_of(&self, id: &str) -> Option<&str> {
        self.groups.iter().find(|g| g.sessions.iter().any(|s| s == id)).map(|g| g.id.as_str())
    }

    fn has_tab(&self, id: &str) -> bool {
        self.order.iter().any(|s| s == id)
    }

    /// Make the row well-formed: a group's tabs are tabs of the row, each
    /// tab is in the first group that names it, a group without tabs is
    /// gone, a group stands in one piece (where its first tab is), and
    /// the groups are listed in the order of the row. Names and colours
    /// are what they may be. The pinned tabs are tabs of the row, in no
    /// group, and stand first (in the order they have among themselves).
    pub fn tidy(&mut self) {
        let mut ids: Vec<String> = Vec::new();
        let order = &self.order;
        let mut pins: Vec<String> = Vec::new();
        for id in order {
            if self.pins.contains(id) && !pins.contains(id) {
                pins.push(id.clone());
            }
        }
        for group in &mut self.groups {
            group.sessions.retain(|s| order.iter().any(|o| o == s) && !pins.contains(s));
            let mut own: Vec<String> = Vec::new();
            for s in &group.sessions {
                if !own.contains(s) {
                    own.push(s.clone());
                }
            }
            group.sessions = own;
            group.name = clean_name(&group.name);
            if !COLORS.contains(&group.color.as_str()) {
                group.color = COLORS[0].to_string();
            }
        }
        // A tab is in one group; a group id is one group.
        let mut taken: Vec<String> = Vec::new();
        for group in &mut self.groups {
            group.sessions.retain(|s| !taken.contains(s));
            taken.extend(group.sessions.iter().cloned());
        }
        self.groups.retain(|g| {
            let keep = !g.sessions.is_empty() && !g.id.is_empty() && !ids.contains(&g.id);
            if keep {
                ids.push(g.id.clone());
            }
            keep
        });
        // In one piece: where its first tab is.
        let mut row: Vec<String> = Vec::with_capacity(self.order.len());
        for id in &self.order {
            if row.contains(id) {
                continue;
            }
            match self.groups.iter().find(|g| g.sessions.contains(id)) {
                Some(group) => row.extend(self.order.iter().filter(|s| group.sessions.contains(s)).cloned()),
                None => row.push(id.clone()),
            }
        }
        // The pinned first. (They are in no group: the groups stay in one piece.)
        let (first, rest): (Vec<String>, Vec<String>) = row.into_iter().partition(|id| pins.contains(id));
        self.pins = first.clone();
        self.order = first.into_iter().chain(rest).collect();
        for group in &mut self.groups {
            let members = std::mem::take(&mut group.sessions);
            group.sessions = self.order.iter().filter(|s| members.contains(s)).cloned().collect();
        }
        let order = &self.order;
        self.groups.sort_by_key(|g| order.iter().position(|s| *s == g.sessions[0]));
    }

    /// Pin the tab `id`, or unpin it (BT-003 FR-77). Pinned, it leaves its
    /// group and stands behind the tabs pinned before it; unpinned, it is
    /// the first of the tabs that are not pinned.
    pub fn pin(&mut self, id: &str, on: bool) -> Result<(), Refused> {
        if !self.has_tab(id) {
            return Err(Refused::NoSuchTab);
        }
        if self.is_pinned(id) == on {
            return Ok(());
        }
        self.order.retain(|s| s != id);
        self.pins.retain(|s| s != id);
        let at = self.pins.len().min(self.order.len());
        self.order.insert(at, id.to_string());
        if on {
            self.pins.push(id.to_string());
        }
        self.tidy();
        Ok(())
    }

    /// The tabs of the row without `gone` (closed): its group, if that
    /// was its last tab, goes with it.
    pub fn without(&mut self, gone: &str) {
        self.order.retain(|s| s != gone);
        self.tidy();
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
    /// end), into the group `into`.
    pub fn move_tab(&mut self, id: &str, before: Option<&str>, into: Into) -> Result<(), Refused> {
        if !self.has_tab(id) {
            return Err(Refused::NoSuchTab);
        }
        if let Some(before) = before {
            if !self.has_tab(before) {
                return Err(Refused::NoSuchPlace);
            }
        }
        if let Into::Group(group) = &into {
            if !self.groups.iter().any(|g| g.id == *group) {
                return Err(Refused::NoSuchGroup);
            }
        }
        // To in front of itself: where it is (the tab after it is the place).
        let before: Option<String> = match before {
            Some(b) if b == id => {
                let at = self.order.iter().position(|s| s == id).unwrap();
                self.order.get(at + 1).cloned()
            }
            other => other.map(str::to_string),
        };
        let mut next = self.clone();
        // (Put into a group, a pinned tab is pinned no more: what was done last holds.)
        if matches!(into, Into::Group(_)) {
            next.pins.retain(|s| s != id);
        }
        next.order.retain(|s| s != id);
        for group in &mut next.groups {
            group.sessions.retain(|s| s != id);
        }
        let at = match &before {
            Some(before) => next.order.iter().position(|s| s == before).unwrap(),
            None => next.order.len(),
        };
        let left = at.checked_sub(1).and_then(|i| next.order.get(i)).and_then(|s| next.group_of(s)).map(str::to_string);
        let right = next.order.get(at).and_then(|s| next.group_of(s)).map(str::to_string);
        let inside = if left.is_some() && left == right { left.clone() } else { None };
        let target: Option<String> = match into {
            Into::AsPlaced => inside,
            Into::None => {
                if inside.is_some() {
                    return Err(Refused::Conflict);
                }
                None
            }
            Into::Group(group) => {
                if inside.as_ref().is_some_and(|g| *g != group) {
                    return Err(Refused::Conflict);
                }
                // Next to a tab of the group — or the group's only tab,
                // which takes its group along.
                let alone = next.groups.iter().any(|g| g.id == group && g.sessions.is_empty());
                if !alone && left.as_deref() != Some(&group) && right.as_deref() != Some(&group) {
                    return Err(Refused::Conflict);
                }
                Some(group)
            }
        };
        next.order.insert(at, id.to_string());
        if let Some(target) = target {
            next.groups.iter_mut().find(|g| g.id == target).unwrap().sessions.push(id.to_string());
        }
        next.tidy();
        *self = next;
        Ok(())
    }

    /// Put the tabs `sessions` into a new group `id`. They leave the
    /// groups they were in and stand together where the first of them
    /// (in the order of the row) stood — behind the group that one was
    /// in the middle of, if it was. Answers the group.
    pub fn group(&mut self, id: String, name: &str, color: Option<&str>, sessions: &[String]) -> Result<Group, Refused> {
        if sessions.is_empty() || id.is_empty() || self.groups.iter().any(|g| g.id == id) {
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
        // (Made a group, pinned tabs are pinned no more: what was done last holds.)
        next.pins.retain(|s| !sessions.contains(s));
        let chosen: Vec<String> = next.order.iter().filter(|s| sessions.contains(s)).cloned().collect();
        let first = next.order.iter().position(|s| *s == chosen[0]).unwrap();
        let mut at = next.order[..first].iter().filter(|s| !chosen.contains(s)).count();
        next.order.retain(|s| !chosen.contains(s));
        for group in &mut next.groups {
            group.sessions.retain(|s| !chosen.contains(s));
        }
        // Not into the middle of another group: behind it.
        while at > 0 && at < next.order.len() {
            let (left, right) = (next.group_of(&next.order[at - 1]), next.group_of(&next.order[at]));
            if left.is_none() || left != right {
                break;
            }
            at += 1;
        }
        for (n, s) in chosen.iter().enumerate() {
            next.order.insert(at + n, s.clone());
        }
        next.groups.push(Group { id: id.clone(), name: clean_name(name), color, collapsed: false, sessions: chosen });
        next.tidy();
        let made = next.groups.iter().find(|g| g.id == id).cloned().ok_or(Refused::Invalid)?;
        *self = next;
        Ok(made)
    }

    /// Take the group `id` apart: its tabs stay where they are, in no group.
    pub fn ungroup(&mut self, id: &str) -> Result<(), Refused> {
        let before = self.groups.len();
        self.groups.retain(|g| g.id != id);
        if self.groups.len() == before {
            return Err(Refused::NoSuchGroup);
        }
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

    /// Move the group `id`, all of it, to in front of the tab `before`
    /// (`None`: to the end). Not into the middle of another group.
    pub fn move_group(&mut self, id: &str, before: Option<&str>) -> Result<(), Refused> {
        let members = self.groups.iter().find(|g| g.id == id).ok_or(Refused::NoSuchGroup)?.sessions.clone();
        // To in front of one of its own tabs: where it is.
        let before: Option<String> = match before {
            Some(b) if members.iter().any(|m| m == b) => {
                let end = self.order.iter().rposition(|s| members.contains(s)).unwrap();
                self.order.get(end + 1).cloned()
            }
            Some(b) if !self.has_tab(b) => return Err(Refused::NoSuchPlace),
            other => other.map(str::to_string),
        };
        let mut next = self.clone();
        next.order.retain(|s| !members.contains(s));
        let at = match &before {
            Some(before) => next.order.iter().position(|s| s == before).unwrap(),
            None => next.order.len(),
        };
        let left = at.checked_sub(1).and_then(|i| next.order.get(i)).and_then(|s| next.group_of(s));
        let right = next.order.get(at).and_then(|s| next.group_of(s));
        if left.is_some() && left == right {
            return Err(Refused::Conflict);
        }
        for (n, s) in members.iter().enumerate() {
            next.order.insert(at + n, s.clone());
        }
        next.tidy();
        *self = next;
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
        Group { id: id.into(), name: id.to_uppercase(), color: color.into(), collapsed: false, sessions: ids(sessions) }
    }

    /// `a [b c] d [e f] g`: two groups, X (b c) and Y (e f).
    fn row() -> Layout {
        Layout::new(ids(&["a", "b", "c", "d", "e", "f", "g"]), vec![group("x", "blue", &["b", "c"]), group("y", "green", &["e", "f"])])
    }

    /// The row as text: `a [x: b c] d`.
    fn shown(layout: &Layout) -> String {
        let mut out: Vec<String> = Vec::new();
        let mut open: Option<&str> = None;
        for id in &layout.order {
            let group = layout.group_of(id);
            if group != open {
                if open.is_some() {
                    let last = out.pop().unwrap();
                    out.push(format!("{last}]"));
                }
                match group {
                    Some(group) => out.push(format!("[{group}: {id}")),
                    None => out.push(id.clone()),
                }
                open = group;
            } else {
                out.push(id.clone());
            }
        }
        if open.is_some() {
            let last = out.pop().unwrap();
            out.push(format!("{last}]"));
        }
        out.join(" ")
    }

    #[test]
    fn a_row_is_shown_as_it_is() {
        assert_eq!(shown(&row()), "a [x: b c] d [y: e f] g");
        assert_eq!(row().groups.iter().map(|g| g.sessions.clone()).collect::<Vec<_>>(), [ids(&["b", "c"]), ids(&["e", "f"])]);
    }

    #[test]
    fn a_row_that_is_not_well_formed_is_made_so() {
        // (A store can hold anything.) A tab that is not there; a tab in
        // two groups; a group in two pieces; a group without tabs; two
        // groups of one id; a colour that is none; a name with a control
        // character; groups listed out of the row's order.
        let layout = Layout::new(
            ids(&["a", "b", "c", "d", "e"]),
            vec![
                Group { id: "y".into(), name: " late\u{7} ".into(), color: "mauve".into(), collapsed: true, sessions: ids(&["e", "gone", "e"]) },
                group("x", "red", &["a", "c"]),
                group("z", "blue", &["c", "d"]),
                group("x", "pink", &["b"]),
                group("w", "grey", &[]),
            ],
        );
        assert_eq!(shown(&layout), "[x: a c] b [z: d] [y: e]");
        assert_eq!(layout.groups.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(), ["x", "z", "y"]);
        let y = &layout.groups[2];
        assert_eq!((y.name.as_str(), y.color.as_str(), y.collapsed), ("late", "blue", true));
    }

    #[test]
    fn a_tab_moved_within_its_group_or_out_of_it_or_into_another() {
        // Within its group.
        let mut l = row();
        l.move_tab("c", Some("b"), Into::Group("x".into())).unwrap();
        assert_eq!(shown(&l), "a [x: c b] d [y: e f] g");
        // Out of it: in front of the group, and behind it.
        let mut l = row();
        l.move_tab("c", Some("d"), Into::None).unwrap();
        assert_eq!(shown(&l), "a [x: b] c d [y: e f] g");
        let mut l = row();
        l.move_tab("c", Some("b"), Into::None).unwrap();
        assert_eq!(shown(&l), "a c [x: b] d [y: e f] g");
        // (Where it stood, and in no group: the first tab steps out in front.)
        let mut l = row();
        l.move_tab("b", Some("c"), Into::None).unwrap();
        assert_eq!(shown(&l), "a b [x: c] d [y: e f] g");
        // Into another group: at its front, in its middle, at its end.
        let mut l = row();
        l.move_tab("a", Some("e"), Into::Group("y".into())).unwrap();
        assert_eq!(shown(&l), "[x: b c] d [y: a e f] g");
        let mut l = row();
        l.move_tab("a", Some("f"), Into::Group("y".into())).unwrap();
        assert_eq!(shown(&l), "[x: b c] d [y: e a f] g");
        let mut l = row();
        l.move_tab("a", Some("g"), Into::Group("y".into())).unwrap();
        assert_eq!(shown(&l), "[x: b c] d [y: e f a] g");
        // The same place, in no group: behind the group.
        let mut l = row();
        l.move_tab("a", Some("g"), Into::None).unwrap();
        assert_eq!(shown(&l), "[x: b c] d [y: e f] a g");
        // From one group into another.
        let mut l = row();
        l.move_tab("b", Some("f"), Into::Group("y".into())).unwrap();
        assert_eq!(shown(&l), "a [x: c] d [y: e b f] g");
    }

    #[test]
    fn a_group_whose_last_tab_leaves_is_gone_and_its_only_tab_takes_it_along() {
        let mut l = Layout::new(ids(&["a", "b", "c"]), vec![group("x", "blue", &["b"])]);
        // The only tab of a group, moved in its group: the group moves.
        l.move_tab("b", Some("a"), Into::Group("x".into())).unwrap();
        assert_eq!(shown(&l), "[x: b] a c");
        l.move_tab("b", None, Into::Group("x".into())).unwrap();
        assert_eq!(shown(&l), "a c [x: b]");
        // Moved out of it: the group is gone.
        l.move_tab("b", Some("c"), Into::None).unwrap();
        assert_eq!((shown(&l).as_str(), l.groups.len()), ("a b c", 0));
        // A tab that is closed leaves its group; the last one ends it.
        let mut l = row();
        l.without("b");
        assert_eq!(shown(&l), "a [x: c] d [y: e f] g");
        l.without("c");
        assert_eq!(shown(&l), "a d [y: e f] g");
        assert_eq!(l.groups.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(), ["y"]);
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
        // Into the middle of a group, and not into it.
        assert_eq!(refused("a", Some("c"), Into::None), Refused::Conflict);
        assert_eq!(refused("a", Some("c"), Into::Group("y".into())), Refused::Conflict);
        assert_eq!(refused("b", Some("f"), Into::Group("x".into())), Refused::Conflict);
        // Into a group, and not next to it.
        assert_eq!(refused("a", None, Into::Group("x".into())), Refused::Conflict);
        assert_eq!(refused("g", Some("a"), Into::Group("y".into())), Refused::Conflict);
        // What is not there.
        assert_eq!(refused("nope", None, Into::None), Refused::NoSuchTab);
        assert_eq!(refused("a", Some("nope"), Into::None), Refused::NoSuchPlace);
        assert_eq!(refused("a", Some("b"), Into::Group("nope".into())), Refused::NoSuchGroup);
    }

    #[test]
    fn a_move_that_does_not_say_the_group_takes_the_one_the_place_lies_inside_of() {
        // (A caller that knows no groups: Issue #168's request.)
        let mut l = row();
        l.move_tab("a", Some("c"), Into::AsPlaced).unwrap();
        assert_eq!(shown(&l), "[x: b a c] d [y: e f] g");
        // At the edge of a group, or anywhere else: no group.
        l.move_tab("a", Some("d"), Into::AsPlaced).unwrap();
        assert_eq!(shown(&l), "[x: b c] a d [y: e f] g");
        l.move_tab("c", None, Into::AsPlaced).unwrap();
        assert_eq!(shown(&l), "[x: b] a d [y: e f] g c");
        // To where it is: nothing changes — its group neither.
        let mut l = row();
        let was = l.clone();
        l.move_tab("b", Some("b"), Into::Group("x".into())).unwrap();
        l.move_tab("b", Some("c"), Into::Group("x".into())).unwrap();
        assert_eq!(l, was);
    }

    #[test]
    fn tabs_are_put_into_a_new_group_where_the_first_of_them_stood() {
        let mut l = Layout::new(ids(&["a", "b", "c", "d"]), vec![]);
        let made = l.group("x".into(), "  build\u{7} ", None, &ids(&["c", "a"])).unwrap();
        assert_eq!(shown(&l), "[x: a c] b d");
        assert_eq!((made.name.as_str(), made.color.as_str(), made.collapsed, made.sessions.clone()), ("build", "blue", false, ids(&["a", "c"])));
        // The next one gets the next colour; a colour can be said.
        assert_eq!(l.group("y".into(), "", None, &ids(&["d"])).unwrap().color, "green");
        assert_eq!(shown(&l), "[x: a c] b [y: d]");
        // Out of a group into a new one: behind the group it was in the
        // middle of; the group it leaves empty is gone.
        let mut l = Layout::new(ids(&["a", "b", "c", "d"]), vec![group("x", "blue", &["a", "b", "c"])]);
        assert_eq!(l.group("z".into(), "", Some("pink"), &ids(&["b"])).unwrap().color, "pink");
        assert_eq!(shown(&l), "[x: a c] [z: b] d");
        l.group("w".into(), "", None, &ids(&["a", "c"])).unwrap();
        assert_eq!(shown(&l), "[w: a c] [z: b] d");
        assert_eq!(l.groups.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(), ["w", "z"]);
        // What is refused.
        let was = l.clone();
        assert_eq!(l.group("v".into(), "", None, &[]).unwrap_err(), Refused::Invalid);
        assert_eq!(l.group("v".into(), "", None, &ids(&["nope"])).unwrap_err(), Refused::NoSuchTab);
        assert_eq!(l.group("v".into(), "", Some("mauve"), &ids(&["d"])).unwrap_err(), Refused::Invalid);
        assert_eq!(l.group("z".into(), "", None, &ids(&["d"])).unwrap_err(), Refused::Invalid);
        assert_eq!(l, was);
    }

    #[test]
    fn a_group_is_renamed_coloured_folded_and_taken_apart() {
        let mut l = row();
        let g = l.edit("x", Some(" api "), None, None).unwrap();
        assert_eq!((g.name.as_str(), g.color.as_str(), g.collapsed), ("api", "blue", false));
        let g = l.edit("x", None, Some("red"), Some(true)).unwrap();
        assert_eq!((g.name.as_str(), g.color.as_str(), g.collapsed), ("api", "red", true));
        assert_eq!(l.edit("x", Some(""), None, Some(false)).unwrap().name, "");
        assert_eq!(l.edit("x", None, Some("mauve"), None).unwrap_err(), Refused::Invalid);
        assert_eq!(l.edit("nope", Some("n"), None, None).unwrap_err(), Refused::NoSuchGroup);
        // Taken apart: its tabs are where they were, in no group.
        l.ungroup("x").unwrap();
        assert_eq!(shown(&l), "a b c d [y: e f] g");
        assert_eq!(l.ungroup("x").unwrap_err(), Refused::NoSuchGroup);
        // A name is no longer than it may be.
        let long = "n".repeat(GROUP_NAME_MAX + 9);
        assert_eq!(l.edit("y", Some(&long), None, None).unwrap().name.chars().count(), GROUP_NAME_MAX);
    }

    #[test]
    fn a_group_is_moved_whole_and_not_into_another() {
        let mut l = row();
        l.move_group("y", Some("a")).unwrap();
        assert_eq!(shown(&l), "[y: e f] a [x: b c] d g");
        l.move_group("y", None).unwrap();
        assert_eq!(shown(&l), "a [x: b c] d g [y: e f]");
        // To in front of another group, and behind it.
        l.move_group("y", Some("b")).unwrap();
        assert_eq!(shown(&l), "a [y: e f] [x: b c] d g");
        l.move_group("y", Some("d")).unwrap();
        assert_eq!(shown(&l), "a [x: b c] [y: e f] d g");
        // To where it is: in front of one of its own tabs.
        let was = l.clone();
        l.move_group("y", Some("f")).unwrap();
        l.move_group("y", Some("e")).unwrap();
        l.move_group("y", Some("d")).unwrap();
        assert_eq!(l, was);
        // Not into the middle of another group; not to what is not there.
        assert_eq!(l.move_group("y", Some("c")).unwrap_err(), Refused::Conflict);
        assert_eq!(l.move_group("y", Some("nope")).unwrap_err(), Refused::NoSuchPlace);
        assert_eq!(l.move_group("nope", None).unwrap_err(), Refused::NoSuchGroup);
        assert_eq!(l, was);
    }

    // --- Pinned tabs (BT-003 FR-77; Issue #197) ---

    #[test]
    fn pinned_tabs_stand_first_and_in_no_group() {
        let mut r = row();
        r.pin("d", true).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("d a [x: b c] [y: e f] g".to_string(), ids(&["d"])));
        // A tab of a group that is pinned leaves the group …
        r.pin("c", true).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("d c a [x: b] [y: e f] g".to_string(), ids(&["d", "c"])));
        // … and the group goes with its last tab.
        r.pin("b", true).unwrap();
        assert_eq!(shown(&r), "d c b a [y: e f] g");
        assert_eq!(r.groups.len(), 1);
        // Unpinned: the first of the tabs that are not pinned.
        r.pin("c", false).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("d b c a [y: e f] g".to_string(), ids(&["d", "b"])));
        // What is so already stays so; a tab that is not there is said.
        let was = r.clone();
        r.pin("d", true).unwrap();
        r.pin("a", false).unwrap();
        assert_eq!(r, was);
        assert_eq!(r.pin("zz", true), Err(Refused::NoSuchTab));
        // A closed tab is pinned no more.
        r.without("d");
        assert_eq!((shown(&r), r.pins.clone()), ("b c a [y: e f] g".to_string(), ids(&["b"])));
    }

    #[test]
    fn moves_keep_the_pinned_tabs_first() {
        let mut r = row();
        r.pin("a", true).unwrap();
        r.pin("d", true).unwrap();
        assert_eq!(shown(&r), "a d [x: b c] [y: e f] g");
        // A pinned tab goes no further than the last of the pinned.
        r.move_tab("a", None, Into::AsPlaced).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("d a [x: b c] [y: e f] g".to_string(), ids(&["d", "a"])));
        // A tab that is not pinned comes no further forward than behind them.
        r.move_tab("g", Some("d"), Into::AsPlaced).unwrap();
        assert_eq!(shown(&r), "d a g [x: b c] [y: e f]");
        // Dropped into a group by a page that says no group: it stays pinned, and out of the group.
        r.move_tab("d", Some("c"), Into::AsPlaced).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("a d g [x: b c] [y: e f]".to_string(), ids(&["a", "d"])));
        // Put into a group: it is pinned no more.
        r.move_tab("d", Some("c"), Into::Group("x".into())).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("a g [x: b d c] [y: e f]".to_string(), ids(&["a"])));
        // A group comes no further forward either.
        r.move_group("y", Some("a")).unwrap();
        assert_eq!(shown(&r), "a [y: e f] g [x: b d c]");
        // Tabs made a group are pinned no more.
        r.group("n".into(), "N", None, &ids(&["a", "g"])).unwrap();
        assert_eq!((shown(&r), r.pins.clone()), ("[n: a g] [y: e f] [x: b d c]".to_string(), ids(&[])));
    }

    #[test]
    fn a_row_from_a_store_is_made_well_formed_with_its_pins() {
        let r = Layout::with_pins(ids(&["a", "b", "c", "d"]), vec![group("x", "blue", &["a", "b"])], ids(&["d", "b", "zz", "b"]));
        assert_eq!((shown(&r), r.pins.clone()), ("b d [x: a] c".to_string(), ids(&["b", "d"])));
        // Without pins: as it was.
        assert_eq!(Layout::new(ids(&["a", "b"]), vec![]).pins, ids(&[]));
    }

}
