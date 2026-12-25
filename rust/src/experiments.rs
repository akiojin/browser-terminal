//! Experiments: features that are tried on a real machine before they are
//! for everybody (BT-005 FR-27, BT-006 FR-35; Issue #225).
//!
//! A feature is put behind an experiment by adding ONE entry to [`ALL`].
//! From that entry follow the name the config knows it by
//! (`experiments = ["<id>"]`), its item in the tray's submenu for
//! developers, and what the pages are told. What the feature itself does
//! asks [`is_on`] here, and `experimentOn("<id>")` in the page.
//!
//! An experiment is on while Developer mode is on AND its name is in the
//! config. Developer mode alone turns none on: it is also how people get
//! release candidates early.

use crate::config::Config;

pub struct Experiment {
    /// In the config, in the messages to the page, and the name of the
    /// tray's item. It must not be the name of another item.
    pub id: &'static str,
    /// What the tray's item says.
    pub title: &'static str,
}

/// Every experiment there is. This is the one place to add one.
pub const ALL: &[Experiment] = &[
    // Does nothing but show, in the page's settings, that it is on.
    Experiment { id: "sample", title: "Sample experiment" },
    // The unit tests have one more. Nothing else in the product knows of
    // it: that it works everywhere shows that an entry here is enough.
    #[cfg(test)]
    Experiment { id: "only-in-tests", title: "Only in tests" },
];

/// Whether the experiment `id` is on. Nothing else decides this.
pub fn is_on(cfg: &Config, id: &str) -> bool {
    cfg.developer_mode() && cfg.experiments.iter().any(|name| name == id)
}

/// The experiments that are on, in the order of [`ALL`]. (A name in the
/// config that no experiment has is not among them.)
pub fn on(cfg: &Config) -> Vec<&'static str> {
    ALL.iter().map(|experiment| experiment.id).filter(|id| is_on(cfg, id)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_experiment_is_on_with_developer_mode_and_its_own_name_only() {
        let on = |text: &str| on(&crate::config::parse_config(&format!("token = \"t\"\n{text}")).unwrap());
        let none: [&str; 0] = [];
        // Off by default, and Developer mode alone changes nothing.
        assert_eq!(on(""), none);
        assert_eq!(on("update_channel = \"rc\"\n"), none);
        // The name alone: Developer mode is off.
        assert_eq!(on("experiments = [\"sample\"]\n"), none);
        assert_eq!(on("update_channel = \"stable\"\nexperiments = [\"sample\"]\n"), none);
        // Both. A name nobody knows is ignored; the order is that of `ALL`.
        assert_eq!(on("update_channel = \"rc\"\nexperiments = [\"sample\"]\n"), ["sample"]);
        assert_eq!(on("update_channel = \"rc\"\nexperiments = [\"only-in-tests\", \"gone\", \"sample\"]\n"), ["sample", "only-in-tests"]);
        // Something that is not a list of names: none.
        for wrong in ["\"sample\"", "true", "[\"sample\", 1]", "{ sample = true }"] {
            assert_eq!(on(&format!("update_channel = \"rc\"\nexperiments = {wrong}\n")), none, "{wrong}");
        }
    }

    /// The ids are the names of the tray's items too, and are written
    /// into the config as they are.
    #[test]
    fn the_ids_are_plain_and_are_nobody_elses() {
        use crate::tray::model::ItemId;
        for (at, experiment) in ALL.iter().enumerate() {
            assert!(experiment.id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'), "{}", experiment.id);
            assert_eq!(ItemId::from_name(experiment.id), Some(ItemId::Experiment(at)), "{} is the name of another item", experiment.id);
        }
    }
}
