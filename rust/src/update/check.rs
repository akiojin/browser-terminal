//! The check (BT-002 FR-1, FR-5; RELEASE-DESIGN §5.6 steps 1 – 6): from
//! "which release does my channel offer" to "this exact binary, of this
//! size and hash, from this URL" — or to the reason why not.
//!
//! Nothing is installed, staged or started here, and nothing on disk is
//! touched. Every way this can go wrong ends in [`Checked::Refused`] or an
//! error; neither changes anything.

use super::manifest::{self, Installed, Offer, Refusal, MAX_MANIFEST_BYTES, MAX_SIGNATURE_BYTES};
use super::release::{self, Release};
use super::stage::Download;
use super::version::Version;

/// The answer of the release API is a list of at most 30 releases.
pub const MAX_RELEASES_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    /// The channel has published nothing (that this version may take).
    NothingPublished,
    /// What the channel offers is not newer than what runs. The manifest
    /// was not even fetched.
    UpToDate { offered: Version },
    /// A newer release that verified and fits: what to stage, and from where.
    Available { offer: Offer, url: String },
    /// A newer release that is not applied, and why.
    Refused { version: Version, why: Refusal },
}

fn fetch(download: &dyn Download, url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    download.fetch(url, limit, &mut body)?;
    if body.len() as u64 > limit {
        return Err(format!("{url} answered with more than {limit} bytes"));
    }
    Ok(body)
}

/// Check for an update. `Err`: the release service could not be asked or
/// its answer not read (no verdict about any release).
pub fn check(download: &dyn Download, api_base: &str, installed: &Installed, trusted_keys: &[[u8; 32]]) -> Result<Checked, String> {
    let body = fetch(download, &release::releases_url(api_base, installed.channel), MAX_RELEASES_BYTES)?;
    let Some(release) = release::choose(installed.channel, &body)? else { return Ok(Checked::NothingPublished) };
    if release.version <= installed.version {
        return Ok(Checked::UpToDate { offered: release.version });
    }
    Ok(match judge(download, &release, installed, trusted_keys) {
        Ok((offer, url)) => Checked::Available { offer, url },
        Err(why) => Checked::Refused { version: release.version, why },
    })
}

fn judge(download: &dyn Download, release: &Release, installed: &Installed, trusted_keys: &[[u8; 32]]) -> Result<(Offer, String), Refusal> {
    // Both files, under their fixed names; without either, nothing.
    let small = |name: String, what: &'static str, limit: usize| -> Result<Vec<u8>, Refusal> {
        let asset = release.asset(&name).ok_or_else(|| Refusal::MissingAsset(name.clone()))?;
        if asset.size > limit as u64 {
            return Err(Refusal::TooLarge { what, bytes: asset.size as usize });
        }
        // A file that is listed but cannot be fetched is a missing file.
        fetch(download, &asset.url, limit as u64).map_err(|_| Refusal::MissingAsset(name))
    };
    let manifest_bytes = small(manifest::manifest_name(&release.version), "manifest", MAX_MANIFEST_BYTES)?;
    let signature = small(manifest::signature_name(&release.version), "signature file", MAX_SIGNATURE_BYTES)?;
    let offer = manifest::accept(&manifest_bytes, &signature, trusted_keys, &release.version, installed)?;
    // The binary is looked up by the name the signed manifest gives it.
    let asset = release.asset(&offer.artifact.name).ok_or_else(|| Refusal::MissingAsset(offer.artifact.name.clone()))?;
    if asset.size != offer.artifact.size {
        return Err(Refusal::AssetSize { name: asset.name.clone(), release: asset.size, manifest: offer.artifact.size });
    }
    Ok((offer, asset.url.clone()))
}

#[cfg(test)]
mod tests {
    use super::super::manifest::testing::{installed, manifest_json, public_key, signature_file, TARGET};
    use super::super::manifest::Channel;
    use super::super::release::testing::release_json;
    use super::super::stage::testing::{sha256_hex, Memory};
    use super::*;
    use serde_json::json;

    const API: &str = "https://api.test";
    const KEY: u8 = 1;
    const LATEST: &str = "https://api.test/repos/akiojin/browser-terminal/releases/latest";
    const LIST: &str = "https://api.test/repos/akiojin/browser-terminal/releases?per_page=30";

    fn keys() -> [[u8; 32]; 1] {
        [public_key(KEY)]
    }

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    /// A published release of `version`, signed by `signer`: its API entry
    /// and the bodies behind its asset URLs.
    struct Published {
        entry: serde_json::Value,
        bodies: Vec<(String, Vec<u8>)>,
    }

    fn publish(version: &str, signer: u8) -> Published {
        let binary = format!("the binary of {version}").into_bytes();
        let manifest = serde_json::to_vec_pretty(&manifest_json(version, binary.len() as u64, &sha256_hex(&binary))).unwrap();
        let sig = signature_file(&manifest, &[signer]);
        let exe = format!("browser-terminal-{version}-{TARGET}.exe");
        let (m, s) = (format!("browser-terminal-{version}.manifest.json"), format!("browser-terminal-{version}.manifest.json.sig"));
        let url = |name: &str| format!("https://dl.test/{version}/{name}");
        let entry = release_json(
            &format!("v{version}"),
            version.contains("-rc."),
            false,
            &[(&exe, &url(&exe), binary.len() as u64), (&m, &url(&m), manifest.len() as u64), (&s, &url(&s), sig.len() as u64)],
        );
        Published { entry, bodies: vec![(url(&exe), binary), (url(&m), manifest), (url(&s), sig)] }
    }

    fn served(api_url: &str, api_body: serde_json::Value, releases: &[&Published]) -> Memory {
        let mut memory = Memory::with(api_url, api_body.to_string().as_bytes());
        for release in releases {
            memory.bodies.extend(release.bodies.iter().cloned());
        }
        memory
    }

    fn asked(memory: &Memory) -> Vec<String> {
        memory.asked.lock().unwrap().clone()
    }

    #[test]
    fn a_newer_signed_release_is_available_with_its_binary_and_url() {
        let release = publish("0.5.1", KEY);
        let memory = served(LATEST, release.entry.clone(), &[&release]);
        let Checked::Available { offer, url } = check(&memory, API, &installed("0.5.0", Channel::Stable), &keys()).unwrap() else { panic!() };
        assert_eq!(offer.version, v("0.5.1"));
        assert_eq!(url, format!("https://dl.test/0.5.1/browser-terminal-0.5.1-{TARGET}.exe"));
        assert_eq!(offer.artifact.sha256, sha256_hex(b"the binary of 0.5.1"));
        // The release, the manifest, its signature — and not the binary.
        assert_eq!(asked(&memory), [LATEST, "https://dl.test/0.5.1/browser-terminal-0.5.1.manifest.json", "https://dl.test/0.5.1/browser-terminal-0.5.1.manifest.json.sig"]);
    }

    /// The stable channel asks `/latest` and nothing else; the rc channel
    /// asks the list.
    #[test]
    fn each_channel_asks_its_one_url() {
        let (final_, rc) = (publish("0.5.1", KEY), publish("0.5.2-rc.1", KEY));
        let memory = served(LATEST, final_.entry.clone(), &[&final_, &rc]);
        assert!(matches!(check(&memory, API, &installed("0.5.0", Channel::Stable), &keys()).unwrap(), Checked::Available { offer, .. } if offer.version == v("0.5.1")));
        assert!(!asked(&memory).iter().any(|url| url == LIST || url.contains("rc")), "{:?}", asked(&memory));

        let memory = served(LIST, json!([final_.entry, rc.entry]), &[&final_, &rc]);
        assert!(matches!(check(&memory, API, &installed("0.5.0", Channel::Rc), &keys()).unwrap(), Checked::Available { offer, .. } if offer.version == v("0.5.2-rc.1")));
        assert!(!asked(&memory).iter().any(|url| url == LATEST));
    }

    #[test]
    fn nothing_newer_fetches_nothing_more() {
        let release = publish("0.5.1", KEY);
        for current in ["0.5.1", "0.5.2", "0.6.0-rc.1"] {
            let memory = served(LATEST, release.entry.clone(), &[&release]);
            assert_eq!(check(&memory, API, &installed(current, Channel::Stable), &keys()).unwrap(), Checked::UpToDate { offered: v("0.5.1") });
            assert_eq!(asked(&memory), [LATEST]);
        }
        let memory = served(LIST, json!([]), &[]);
        assert_eq!(check(&memory, API, &installed("0.5.0", Channel::Rc), &keys()).unwrap(), Checked::NothingPublished);
    }

    /// AC-2: missing, mismatching, malformed — refused, with the reason.
    #[test]
    fn a_release_without_a_good_signed_manifest_is_refused() {
        let here = installed("0.5.0", Channel::Stable);
        let refused = |memory: &Memory| match check(memory, API, &here, &keys()).unwrap() {
            Checked::Refused { version, why } => {
                assert_eq!(version, v("0.5.1"));
                why
            }
            other => panic!("{other:?}"),
        };
        let release = publish("0.5.1", KEY);
        let manifest_url = &release.bodies[1].0;
        let sig_url = &release.bodies[2].0;

        // No manifest among the assets; no signature among the assets.
        for (index, name) in [(1, "browser-terminal-0.5.1.manifest.json"), (2, "browser-terminal-0.5.1.manifest.json.sig")] {
            let mut entry = release.entry.clone();
            entry["assets"].as_array_mut().unwrap().remove(index);
            assert_eq!(refused(&served(LATEST, entry, &[&release])), Refusal::MissingAsset(name.into()));
        }
        // Listed, but it cannot be fetched.
        let mut memory = served(LATEST, release.entry.clone(), &[&release]);
        memory.bodies.remove(sig_url);
        assert_eq!(refused(&memory), Refusal::MissingAsset("browser-terminal-0.5.1.manifest.json.sig".into()));

        // Signed by a key this build does not trust.
        let stranger = publish("0.5.1", 9);
        assert_eq!(refused(&served(LATEST, stranger.entry.clone(), &[&stranger])), Refusal::NoTrustedSignature);

        // The manifest was changed after signing.
        let mut memory = served(LATEST, release.entry.clone(), &[&release]);
        let changed = String::from_utf8(memory.bodies[manifest_url].clone()).unwrap().replace("\"size\": 19", "\"size\": 20");
        assert_ne!(changed.as_bytes(), memory.bodies[manifest_url].as_slice());
        memory.bodies.insert(manifest_url.clone(), changed.into_bytes());
        assert!(matches!(refused(&memory), Refusal::BadSignature { .. }));

        // Another release's manifest and signature under this release.
        let other = publish("0.5.2", KEY);
        let mut memory = served(LATEST, release.entry.clone(), &[&release]);
        memory.bodies.insert(manifest_url.clone(), other.bodies[1].1.clone());
        memory.bodies.insert(sig_url.clone(), other.bodies[2].1.clone());
        assert_eq!(refused(&memory), Refusal::NotTheRelease { manifest: v("0.5.2"), release: v("0.5.1") });

        // The binary the manifest names is not in the release, or is of
        // another size there.
        let mut entry = release.entry.clone();
        entry["assets"].as_array_mut().unwrap().remove(0);
        assert_eq!(refused(&served(LATEST, entry, &[&release])), Refusal::MissingAsset(format!("browser-terminal-0.5.1-{TARGET}.exe")));
        let mut entry = release.entry.clone();
        entry["assets"][0]["size"] = json!(20);
        assert!(matches!(refused(&served(LATEST, entry, &[&release])), Refusal::AssetSize { release: 20, manifest: 19, .. }));

        // A "manifest" far larger than ours is not even fetched.
        let mut entry = release.entry.clone();
        entry["assets"][1]["size"] = json!(MAX_MANIFEST_BYTES + 1);
        let memory = served(LATEST, entry, &[&release]);
        assert!(matches!(refused(&memory), Refusal::TooLarge { what: "manifest", .. }));
        assert_eq!(asked(&memory), [LATEST]);
    }

    #[test]
    fn a_release_service_that_cannot_be_asked_is_an_error_not_a_verdict() {
        let here = installed("0.5.0", Channel::Stable);
        assert!(check(&Memory::default(), API, &here, &keys()).unwrap_err().starts_with("404"));
        let memory = Memory::with(LATEST, b"{\"message\":\"API rate limit exceeded\"}");
        assert!(check(&memory, API, &here, &keys()).is_err());
        let memory = Memory { breaks_after: Some(10), ..Memory::with(LATEST, publish("0.5.1", KEY).entry.to_string().as_bytes()) };
        assert_eq!(check(&memory, API, &here, &keys()).unwrap_err(), "connection reset");
    }

    /// A build with no keys trusts nothing: every release is refused.
    #[test]
    fn a_build_without_keys_applies_nothing() {
        let release = publish("0.5.1", KEY);
        let memory = served(LATEST, release.entry.clone(), &[&release]);
        let checked = check(&memory, API, &installed("0.5.0", Channel::Stable), &[]).unwrap();
        assert_eq!(checked, Checked::Refused { version: v("0.5.1"), why: Refusal::NoTrustedSignature });
    }

    /// The whole way over real HTTP (the system's stack, a server on this
    /// machine): check, then stage — and the three ways a release can be
    /// wrong on the wire (BT-002 AC-2), each ending with the install as
    /// it was.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn over_real_http_a_good_release_is_staged_and_a_bad_one_changes_nothing() {
        use super::super::http::tests::with_a_server::{ok, serve};
        use super::super::http::System;
        use super::super::stage::testing::Install;
        use super::super::stage::{stage, StageError};
        use bt_install::selection::Slot;

        let binary: Vec<u8> = (0..150_000u32).map(|n| (n % 241) as u8).collect();
        let exe = format!("browser-terminal-0.5.1-{TARGET}.exe");
        let manifest = serde_json::to_vec_pretty(&manifest_json("0.5.1", binary.len() as u64, &sha256_hex(&binary))).unwrap();
        let system = System { plain_loopback: true, timeout_ms: 5_000 };
        let here = installed("0.5.0", Channel::Stable);

        // `wrong`: what is wrong with this release.
        let run = |wrong: &str| -> (Install, Result<Checked, String>, Option<Result<Slot, StageError>>) {
            let manifest_sent = if wrong == "manifest tampered" { String::from_utf8(manifest.clone()).unwrap().replace("0.5.0-rc.1", "0.4.0-rc.1").into_bytes() } else { manifest.clone() };
            let sig = signature_file(&manifest, &[if wrong == "signed by a stranger" { 9 } else { KEY }]);
            let binary_sent = if wrong == "download truncated" { binary[..100_000].to_vec() } else { binary.clone() };
            // The truncated download is cut by the server mid-body: it
            // announces the full length.
            let binary_head = ok(&binary);
            let answers = vec![
                ("/dl/exe", binary_head, binary_sent),
                ("/dl/manifest", ok(&manifest_sent), manifest_sent.clone()),
                ("/dl/sig", ok(&sig), sig.clone()),
            ];
            // The API answer needs the server's address: a first server
            // for the files, a second for the API.
            let (files, _) = serve(answers);
            let entry = release_json(
                "v0.5.1",
                false,
                false,
                &[(&exe, &format!("{files}/dl/exe"), binary.len() as u64), ("browser-terminal-0.5.1.manifest.json", &format!("{files}/dl/manifest"), manifest_sent.len() as u64), ("browser-terminal-0.5.1.manifest.json.sig", &format!("{files}/dl/sig"), sig.len() as u64)],
            );
            let api_body = entry.to_string().into_bytes();
            let (api, _) = serve(vec![("/repos/akiojin/browser-terminal/releases/latest", ok(&api_body), api_body.clone())]);
            let install = Install::new();
            let checked = check(&system, &api, &here, &keys());
            let staged = match &checked {
                Ok(Checked::Available { offer, url }) => Some(stage(&install.0, &offer.artifact, url, &system, &|_| true).map(|s| s.slot)),
                _ => None,
            };
            (install, checked, staged)
        };

        let (install, _, staged) = run("nothing");
        assert!(matches!(staged, Some(Ok(Slot::C))), "{staged:?}");
        assert_eq!(std::fs::read(bt_install::layout::product_path(&install.0, Slot::C)).unwrap(), binary);

        let untouched = Install::new().files();
        let (install, checked, staged) = run("signed by a stranger");
        assert_eq!(checked.unwrap(), Checked::Refused { version: v("0.5.1"), why: Refusal::NoTrustedSignature });
        assert!(staged.is_none());
        assert_eq!(install.files(), untouched);

        let (install, checked, staged) = run("manifest tampered");
        assert!(matches!(checked.unwrap(), Checked::Refused { why: Refusal::BadSignature { .. }, .. }));
        assert!(staged.is_none());
        assert_eq!(install.files(), untouched);

        let (install, checked, staged) = run("download truncated");
        assert!(matches!(checked.unwrap(), Checked::Available { .. }));
        // (macOS: the stack may notice the broken body itself, and say
        // "the network connection was lost"; and it hands over what it
        // read in pieces of its own choosing, so the count at the break
        // may be less than what the server sent — seen in CI: 0.)
        let broke_off = |why: &str| {
            if why.contains("broke off after 100000 of 150000 bytes") { return true; }
            cfg!(target_os = "macos")
                && (why.contains("(code -1005)")
                    || why.split("broke off after ").nth(1).is_some_and(|rest| {
                        rest.ends_with(" of 150000 bytes")
                            && rest.split(' ').next().and_then(|n| n.parse::<u64>().ok()).is_some_and(|n| n < 150_000)
                    }))
        };
        assert!(matches!(&staged, Some(Err(StageError::Download(why))) if broke_off(why)), "{staged:?}");
        assert_eq!(install.files(), untouched);
    }
}
