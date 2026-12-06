//! Which release a channel offers (BT-002 FR-1, FR-2; RELEASE-DESIGN §4-4).
//!
//! * stable reads `/releases/latest` and nothing else. A pre-release is
//!   never read on this channel — not even to learn that it exists.
//! * rc (`update_channel = "rc"`, opt-in) reads the list and takes the
//!   highest version that is not a draft.
//!
//! This is only the choice of a release. Nothing here is trusted: whether a
//! release is applied is decided by its signed manifest ([`super::manifest`]).

use serde::Deserialize;

use super::manifest::Channel;
use super::version::Version;

pub const REPO: &str = "akiojin/browser-terminal";

/// The one URL a channel reads.
pub fn releases_url(api_base: &str, channel: Channel) -> String {
    match channel {
        Channel::Stable => format!("{api_base}/repos/{REPO}/releases/latest"),
        Channel::Rc => format!("{api_base}/repos/{REPO}/releases?per_page=30"),
    }
}

pub const GITHUB_API: &str = "https://api.github.com";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub assets: Vec<Asset>,
}

impl Release {
    /// The asset of exactly that name. Names are never parsed (a version
    /// contains hyphens); they come from the manifest.
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }
}

#[derive(Deserialize)]
struct RawRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<RawAsset>,
}

#[derive(Deserialize)]
struct RawAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

impl RawRelease {
    fn release(self) -> Option<Release> {
        let version = Version::from_tag(&self.tag_name)?;
        let assets = self.assets.into_iter().map(|a| Asset { name: a.name, url: a.browser_download_url, size: a.size }).collect();
        Some(Release { version, assets })
    }
}

/// The release the channel offers, from the body of [`releases_url`].
/// `Ok(None)`: there is none (nothing published for this channel).
/// `Err`: the answer could not be read.
pub fn choose(channel: Channel, body: &[u8]) -> Result<Option<Release>, String> {
    match channel {
        Channel::Stable => {
            let raw: RawRelease = serde_json::from_slice(body).map_err(|e| format!("the release answer is not readable: {e}"))?;
            // `/latest` is the newest final release. Should it ever name
            // something else, that is not taken.
            if raw.draft || raw.prerelease {
                return Ok(None);
            }
            Ok(raw.release().filter(|r| r.version.is_final()))
        }
        Channel::Rc => {
            let raw: Vec<RawRelease> = serde_json::from_slice(body).map_err(|e| format!("the release list is not readable: {e}"))?;
            Ok(raw.into_iter().filter(|r| !r.draft).filter_map(RawRelease::release).max_by_key(|r| r.version))
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use serde_json::{json, Value};

    pub fn release_json(tag: &str, prerelease: bool, draft: bool, assets: &[(&str, &str, u64)]) -> Value {
        let assets: Vec<Value> = assets.iter().map(|(name, url, size)| json!({ "name": name, "browser_download_url": url, "size": size, "id": 1 })).collect();
        json!({ "tag_name": tag, "name": tag, "draft": draft, "prerelease": prerelease, "assets": assets, "html_url": "https://example.invalid" })
    }
}

#[cfg(test)]
mod tests {
    use super::testing::release_json;
    use super::*;
    use serde_json::json;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    fn chosen(channel: Channel, body: serde_json::Value) -> Option<Version> {
        choose(channel, body.to_string().as_bytes()).unwrap().map(|r| r.version)
    }

    #[test]
    fn each_channel_reads_one_url() {
        assert_eq!(releases_url(GITHUB_API, Channel::Stable), "https://api.github.com/repos/akiojin/browser-terminal/releases/latest");
        assert_eq!(releases_url(GITHUB_API, Channel::Rc), "https://api.github.com/repos/akiojin/browser-terminal/releases?per_page=30");
    }

    #[test]
    fn stable_takes_the_latest_final_release_with_its_assets() {
        let body = release_json("v0.5.1", false, false, &[("a.exe", "https://x.invalid/a.exe", 10), ("m.json", "https://x.invalid/m.json", 2)]);
        let release = choose(Channel::Stable, body.to_string().as_bytes()).unwrap().unwrap();
        assert_eq!(release.version, v("0.5.1"));
        assert_eq!(release.asset("m.json"), Some(&Asset { name: "m.json".into(), url: "https://x.invalid/m.json".into(), size: 2 }));
        assert_eq!(release.asset("M.json"), None);
        assert_eq!(release.asset("m.json.sig"), None);
    }

    /// The stable channel does not take a pre-release, a draft, or an RC
    /// version — whatever `/latest` should come to answer.
    #[test]
    fn stable_never_takes_a_prerelease() {
        assert_eq!(chosen(Channel::Stable, release_json("v0.5.1-rc.1", true, false, &[])), None);
        assert_eq!(chosen(Channel::Stable, release_json("v0.5.1-rc.1", false, false, &[])), None);
        assert_eq!(chosen(Channel::Stable, release_json("v0.5.1", true, false, &[])), None);
        assert_eq!(chosen(Channel::Stable, release_json("v0.5.1", false, true, &[])), None);
        assert_eq!(chosen(Channel::Stable, release_json("nightly", false, false, &[])), None);
    }

    #[test]
    fn rc_takes_the_highest_version_that_is_not_a_draft() {
        let list = json!([
            release_json("v0.5.0-rc.2", true, false, &[]),
            release_json("v0.5.1-rc.10", true, false, &[]),
            release_json("v0.5.1-rc.9", true, false, &[]),
            release_json("v0.6.0", false, true, &[]),
            release_json("v0.5.0", false, false, &[]),
            release_json("not-a-version", false, false, &[]),
            release_json("v0.9.0-beta.1", true, false, &[]),
        ]);
        assert_eq!(chosen(Channel::Rc, list), Some(v("0.5.1-rc.10")));
        // A final release newer than every RC is what the rc channel takes.
        let list = json!([release_json("v0.5.1-rc.3", true, false, &[]), release_json("v0.5.1", false, false, &[])]);
        assert_eq!(chosen(Channel::Rc, list), Some(v("0.5.1")));
        assert_eq!(chosen(Channel::Rc, json!([])), None);
        assert_eq!(chosen(Channel::Rc, json!([release_json("v1.0.0", false, true, &[])])), None);
    }

    #[test]
    fn an_answer_that_is_not_a_release_is_an_error() {
        for body in ["", "not json", "[]", "{}", "{\"message\":\"Not Found\"}", "null"] {
            assert!(choose(Channel::Stable, body.as_bytes()).is_err(), "{body:?}");
        }
        for body in ["", "not json", "{}", "{\"message\":\"rate limit\"}", "[1]", "[{}]"] {
            assert!(choose(Channel::Rc, body.as_bytes()).is_err(), "{body:?}");
        }
    }
}
