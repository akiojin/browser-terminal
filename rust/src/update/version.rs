//! Product versions: `X.Y.Z` (final) and `X.Y.Z-rc.N` — nothing else is
//! ever published (RELEASE-DESIGN §4-3), so nothing else is a version here.
//!
//! The order is the Node line's `compareVersions`: the numbers decide; on a
//! tie a final release beats its RCs, and RCs order by N. There is no "rc
//! catch-up" (BT-002 FR-3): the binary carries its whole version, RC number
//! included, so a same-base RC is simply older than the final and newer
//! than a lower RC.

use std::cmp::Ordering;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// `Some(n)` for `-rc.n`; `None` for a final release.
    pub rc: Option<u64>,
}

impl Version {
    /// Strict: three numbers, optionally `-rc.N`. No leading `v`, no
    /// leading zeros or signs, no other suffix, no surrounding space.
    pub fn parse(text: &str) -> Option<Version> {
        let (base, rc) = match text.split_once('-') {
            Some((base, suffix)) => (base, Some(number(suffix.strip_prefix("rc.")?)?)),
            None => (text, None),
        };
        let mut parts = base.split('.');
        let version = Version { major: number(parts.next()?)?, minor: number(parts.next()?)?, patch: number(parts.next()?)?, rc };
        parts.next().is_none().then_some(version)
    }

    /// A release tag: `v` + a version.
    pub fn from_tag(tag: &str) -> Option<Version> {
        Version::parse(tag.strip_prefix('v')?)
    }

    pub fn is_final(&self) -> bool {
        self.rc.is_none()
    }
}

fn number(text: &str) -> Option<u64> {
    let plain = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && (text == "0" || !text.starts_with('0'));
    if plain { text.parse().ok() } else { None }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)).then_with(|| match (self.rc, other.rc) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => a.cmp(&b),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        match self.rc {
            Some(n) => write!(f, "-rc.{n}"),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap_or_else(|| panic!("{text}"))
    }

    #[test]
    fn versions_round_trip() {
        for text in ["0.5.0", "0.5.0-rc.1", "10.20.30-rc.400", "1.0.0"] {
            assert_eq!(v(text).to_string(), text);
        }
        assert_eq!(Version::from_tag("v0.5.0-rc.3"), Some(v("0.5.0-rc.3")));
    }

    #[test]
    fn anything_else_is_not_a_version() {
        for text in [
            "", "0.5", "0.5.0.1", "v0.5.0", "0.5.0-beta.1", "0.5.0-rc", "0.5.0-rc.", "0.5.0-rc.1.2", "0.5.0-rc.x", "0.5.0-RC.1", " 0.5.0",
            "0.5.0 ", "0.5.0\n", "00.5.0", "0.05.0", "0.5.0-rc.01", "+0.5.0", "0.-5.0", "0.5.0-rc.-1", "0..0", "0.5.0-rc.1-rc.2", "１.0.0",
            "99999999999999999999.0.0",
        ] {
            assert_eq!(Version::parse(text), None, "{text:?}");
        }
        for tag in ["0.5.0", "V0.5.0", "vv0.5.0", "v", ""] {
            assert_eq!(Version::from_tag(tag), None, "{tag:?}");
        }
    }

    /// The Node line's order, with its own examples.
    #[test]
    fn the_numbers_decide_then_a_final_beats_its_rcs_and_rcs_order_by_number() {
        let ascending = ["0.3.8-rc.1", "0.3.8-rc.2", "0.3.8-rc.9", "0.3.8-rc.10", "0.3.8", "0.3.9-rc.1", "0.3.9", "0.4.0-rc.1", "0.10.0", "1.0.0-rc.1", "1.0.0"];
        for (i, a) in ascending.iter().enumerate() {
            for (j, b) in ascending.iter().enumerate() {
                assert_eq!(v(a).cmp(&v(b)), i.cmp(&j), "{a} vs {b}");
            }
        }
    }

    /// BT-002 FR-3: what the Node line's rc catch-up (#45) treated as an
    /// update — a same-base RC offered to a final — is a downgrade here.
    #[test]
    fn there_is_no_rc_catch_up() {
        assert!(v("0.5.0-rc.7") < v("0.5.0"));
    }
}
