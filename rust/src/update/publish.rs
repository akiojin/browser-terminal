//! The release side of the signed manifest (RELEASE-DESIGN §5.5): what the
//! release workflow does to a directory of built products before anything
//! is published — write the manifest, sign it, and check the whole
//! directory again the way an installed product will.
//!
//! The checking half is [`verify`], and it goes through the same
//! [`manifest::verify_signature`] and [`manifest::parse`] the updater uses:
//! what the workflow accepts and what a client accepts cannot drift apart.
//! The `bt-release` tool (`src/bin/bt-release.rs`) is the command line of
//! this module.

use std::collections::BTreeSet;
use std::path::Path;

use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};

use super::manifest::{self, hex, key_id, manifest_name, signature_name, PRODUCT, SCHEMA, SIGNING_PREFIX, STORE_FORMAT};
use super::resident::LAUNCHER_COMPAT;
use super::version::Version;

/// The oldest version that can update itself to the one being released
/// (BT-006 FR-20): the first Rust version published with the updater.
pub const MIN_UPDATE_FROM: &str = "0.5.0-rc.1";

/// The list people compare by hand, and what a first install checks
/// before it trusts a downloaded product (RELEASE-DESIGN §6.3.1).
pub const SUMS_NAME: &str = "SHA256SUMS";
pub const SUMS_SIGNATURE_NAME: &str = "SHA256SUMS.sig";
/// What is signed for the list is this prefix and the list's bytes: a
/// signature made for a manifest is not one for a list, nor the reverse.
pub const SUMS_SIGNING_PREFIX: &[u8] = b"browser-terminal-sha256sums-v1\n";

/// The targets a product is built for, with the names a manifest gives
/// their system and architecture.
pub const TARGETS: &[(&str, &str, &str)] = &[
    ("x86_64-pc-windows-msvc", "windows", "x86_64"),
    ("aarch64-apple-darwin", "macos", "aarch64"),
    ("x86_64-apple-darwin", "macos", "x86_64"),
    ("x86_64-unknown-linux-gnu", "linux", "x86_64"),
];

/// The file name of `version`'s product for `target` (RELEASE-DESIGN §3.1).
pub fn artifact_name(version: &Version, target: &str) -> String {
    let exe = if target.contains("windows") { ".exe" } else { "" };
    format!("{PRODUCT}-{version}-{target}{exe}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn read(dir: &Path, name: &str) -> Result<Vec<u8>, String> {
    std::fs::read(dir.join(name)).map_err(|e| format!("{name}: {e}"))
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(dir.join(name), bytes).map_err(|e| format!("{name}: {e}"))
}

/// The plain files of `dir`, by name.
fn files(dir: &Path) -> Result<BTreeSet<String>, String> {
    let mut names = BTreeSet::new();
    for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().into_string().map_err(|name| format!("a file name that is not text: {name:?}"))?;
        if !entry.file_type().map_err(|e| e.to_string())?.is_file() {
            return Err(format!("{name} is not a plain file"));
        }
        names.insert(name);
    }
    Ok(names)
}

/// Write `version`'s manifest for the products found in `dir`.
///
/// Every file in `dir` must be a product of this version for a known
/// target, under its release name — anything else stops here, so that a
/// stray file is neither signed nor silently left out. Returns the
/// manifest's file name.
pub fn write_manifest(dir: &Path, version: &Version, commit: &str) -> Result<String, String> {
    if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(format!("the commit must be 40 lower-case hex digits, not {commit:?}"));
    }
    let present = files(dir)?;
    let mut artifacts = Vec::new();
    let mut known = BTreeSet::new();
    for (target, os, arch) in TARGETS {
        let name = artifact_name(version, target);
        if present.contains(&name) {
            let bytes = read(dir, &name)?;
            if bytes.is_empty() {
                return Err(format!("{name} is empty"));
            }
            artifacts.push(serde_json::json!({
                "name": name, "os": os, "arch": arch, "target": target,
                "size": bytes.len(), "sha256": sha256_hex(&bytes),
            }));
            known.insert(name);
        }
    }
    if let Some(stray) = present.difference(&known).next() {
        return Err(format!("{stray} is not a product of {version} for a known target"));
    }
    if artifacts.is_empty() {
        return Err(format!("no product of {version} in {}", dir.display()));
    }
    let manifest = serde_json::json!({
        "schema": SCHEMA,
        "product": PRODUCT,
        "version": version.to_string(),
        "commit": commit,
        "store_format": STORE_FORMAT,
        "min_update_from": MIN_UPDATE_FROM,
        "launcher_compat": LAUNCHER_COMPAT,
        "artifacts": artifacts,
    });
    let mut bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    // What was just written is read the way a client reads it.
    manifest::parse(&bytes).map_err(|refusal| format!("the manifest that was made is not accepted: {refusal}"))?;
    let name = manifest_name(version);
    write(dir, &name, &bytes)?;
    Ok(name)
}

/// A private key as it is kept: the 32-byte seed in base64.
pub fn signing_key(text: &str) -> Result<SigningKey, String> {
    use base64::Engine;
    let seed = base64::engine::general_purpose::STANDARD.decode(text.trim()).map_err(|_| "the signing key is not base64".to_string())?;
    let seed: [u8; 32] = seed.try_into().map_err(|_| "the signing key is not 32 bytes".to_string())?;
    Ok(SigningKey::from_bytes(&seed))
}

fn signature_file(keys: &[SigningKey], prefix: &[u8], signed: &[u8]) -> Vec<u8> {
    use base64::Engine;
    let mut message = prefix.to_vec();
    message.extend_from_slice(signed);
    let signatures: Vec<serde_json::Value> = keys
        .iter()
        .map(|key| {
            serde_json::json!({
                "key_id": key_id(&key.verifying_key().to_bytes()),
                "sig": base64::engine::general_purpose::STANDARD.encode(key.sign(&message).to_bytes()),
            })
        })
        .collect();
    let mut bytes = serde_json::to_vec(&serde_json::json!({ "schema": SCHEMA, "signatures": signatures })).expect("a signature file");
    bytes.push(b'\n');
    bytes
}

/// Sign `version`'s manifest in `dir` with each of `keys`, then write
/// `SHA256SUMS` (the products and the manifest) and sign that as well.
pub fn sign(dir: &Path, version: &Version, keys: &[SigningKey]) -> Result<(), String> {
    if keys.is_empty() {
        return Err("no signing key".into());
    }
    let manifest_file = manifest_name(version);
    let manifest_bytes = read(dir, &manifest_file)?;
    let parsed = manifest::parse(&manifest_bytes).map_err(|refusal| format!("{manifest_file}: {refusal}"))?;
    write(dir, &signature_name(version), &signature_file(keys, SIGNING_PREFIX, &manifest_bytes))?;

    let mut listed: Vec<String> = parsed.artifacts.iter().map(|a| a.name.clone()).collect();
    listed.push(manifest_file);
    listed.sort();
    let mut sums = String::new();
    for name in &listed {
        // The form `sha256sum -c` reads: hash, a space, `*` (binary), name.
        sums.push_str(&format!("{} *{name}\n", sha256_hex(&read(dir, name)?)));
    }
    write(dir, SUMS_NAME, sums.as_bytes())?;
    write(dir, SUMS_SIGNATURE_NAME, &signature_file(keys, SUMS_SIGNING_PREFIX, sums.as_bytes()))
}

/// What [`verify`] found in a directory that passed.
#[derive(Debug, PartialEq, Eq)]
pub struct Verified {
    pub version: Version,
    /// Every file of the release, sorted: the products, the manifest, its
    /// signature, the list and the list's signature.
    pub files: Vec<String>,
    pub targets: Vec<String>,
}

/// Check a release directory as a whole, against `trusted_keys`:
///
/// - the manifest's signature verifies and the manifest is accepted,
///   through the updater's own code;
/// - it is `version`'s and names `commit`;
/// - every product it lists is there with that size and hash;
/// - `SHA256SUMS` is signed, lists exactly the products and the manifest,
///   and every hash in it is right;
/// - the directory holds these files and nothing else (what is published
///   is what was signed: RELEASE-DESIGN §5.5 step 4).
pub fn verify(dir: &Path, version: &Version, commit: Option<&str>, trusted_keys: &[[u8; 32]]) -> Result<Verified, String> {
    if trusted_keys.is_empty() {
        return Err("no key to verify with: this build has no release key embedded".into());
    }
    let manifest_file = manifest_name(version);
    let manifest_bytes = read(dir, &manifest_file)?;
    let signature_bytes = read(dir, &signature_name(version))?;
    manifest::verify_signature(&manifest_bytes, &signature_bytes, trusted_keys).map_err(|refusal| format!("{manifest_file}: {refusal}"))?;
    let parsed = manifest::parse(&manifest_bytes).map_err(|refusal| format!("{manifest_file}: {refusal}"))?;
    if parsed.version != *version {
        return Err(format!("{manifest_file} is the manifest of {}, not of {version}", parsed.version));
    }
    if let Some(commit) = commit {
        if parsed.commit != commit {
            return Err(format!("{manifest_file} names commit {}, not {commit}", parsed.commit));
        }
    }
    let mut expected = BTreeSet::new();
    let mut targets = Vec::new();
    for artifact in &parsed.artifacts {
        let Some((target, os, arch)) = TARGETS.iter().find(|(target, _, _)| *target == artifact.target) else {
            return Err(format!("{}: {} is not a target this product is built for", artifact.name, artifact.target));
        };
        if artifact.name != artifact_name(version, target) || artifact.os != *os || artifact.arch != *arch {
            return Err(format!("{}: the name, system or architecture does not go with {target}", artifact.name));
        }
        let bytes = read(dir, &artifact.name)?;
        if bytes.len() as u64 != artifact.size {
            return Err(format!("{}: {} bytes, the manifest says {}", artifact.name, bytes.len(), artifact.size));
        }
        if sha256_hex(&bytes) != artifact.sha256 {
            return Err(format!("{}: its SHA-256 is not the manifest's", artifact.name));
        }
        expected.insert(artifact.name.clone());
        targets.push(artifact.target.clone());
    }
    expected.insert(manifest_file.clone());

    // The list: signed by a trusted key over its own prefix, and exactly
    // the products and the manifest.
    let sums = read(dir, SUMS_NAME)?;
    let sums_signature = read(dir, SUMS_SIGNATURE_NAME)?;
    verify_sums_signature(&sums, &sums_signature, trusted_keys)?;
    let sums = String::from_utf8(sums).map_err(|_| format!("{SUMS_NAME} is not text"))?;
    let mut listed = BTreeSet::new();
    for line in sums.lines() {
        let (hash, name) = line.split_once(" *").ok_or_else(|| format!("{SUMS_NAME}: a line that is not `<hash> *<name>`"))?;
        if !expected.contains(name) {
            return Err(format!("{SUMS_NAME} lists {name}, which the manifest does not"));
        }
        if sha256_hex(&read(dir, name)?) != hash {
            return Err(format!("{SUMS_NAME}: the hash of {name} is not the file's"));
        }
        if !listed.insert(name.to_string()) {
            return Err(format!("{SUMS_NAME} lists {name} twice"));
        }
    }
    if let Some(missing) = expected.difference(&listed).next() {
        return Err(format!("{SUMS_NAME} does not list {missing}"));
    }

    expected.insert(signature_name(version));
    expected.insert(SUMS_NAME.to_string());
    expected.insert(SUMS_SIGNATURE_NAME.to_string());
    let present = files(dir)?;
    if let Some(stray) = present.difference(&expected).next() {
        return Err(format!("{stray} is in the directory and not part of the release"));
    }
    Ok(Verified { version: *version, files: expected.into_iter().collect(), targets })
}

/// The list's signature file has the manifest's form; what is signed has
/// the list's own prefix.
fn verify_sums_signature(sums: &[u8], signature_file: &[u8], trusted_keys: &[[u8; 32]]) -> Result<(), String> {
    use base64::Engine;
    use ed25519_dalek::{Signature, VerifyingKey};
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        schema: u64,
        signatures: Vec<Entry>,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Entry {
        key_id: String,
        sig: String,
    }
    if signature_file.len() > manifest::MAX_SIGNATURE_BYTES {
        return Err(format!("{SUMS_SIGNATURE_NAME} is too large"));
    }
    let file: File = serde_json::from_slice(signature_file).map_err(|e| format!("{SUMS_SIGNATURE_NAME}: {e}"))?;
    if file.schema != SCHEMA {
        return Err(format!("{SUMS_SIGNATURE_NAME}: unknown schema {}", file.schema));
    }
    let mut message = SUMS_SIGNING_PREFIX.to_vec();
    message.extend_from_slice(sums);
    let mut verified = false;
    for entry in &file.signatures {
        let Some(key) = trusted_keys.iter().find(|key| key_id(key) == entry.key_id) else { continue };
        let bad = || format!("{SUMS_SIGNATURE_NAME}: the signature by key {} does not match the list", entry.key_id);
        let sig: [u8; 64] =
            base64::engine::general_purpose::STANDARD.decode(&entry.sig).ok().and_then(|bytes| bytes.try_into().ok()).ok_or_else(bad)?;
        let key = VerifyingKey::from_bytes(key).map_err(|_| bad())?;
        key.verify_strict(&message, &Signature::from_bytes(&sig)).map_err(|_| bad())?;
        verified = true;
    }
    if verified { Ok(()) } else { Err(format!("{SUMS_SIGNATURE_NAME}: no signature by a trusted key")) }
}

/// A public key from 64 hex digits.
pub fn public_key(hex_text: &str) -> Result<[u8; 32], String> {
    let text = hex_text.trim();
    let bytes: Option<Vec<u8>> =
        (text.len() == 64 && text.is_ascii()).then(|| (0..32).map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()).collect()).flatten();
    bytes.and_then(|b| <[u8; 32]>::try_from(b).ok()).ok_or_else(|| "a public key is 64 hex digits".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::manifest::{Channel, Installed};

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn version() -> Version {
        Version::parse("0.5.0-rc.3").unwrap()
    }

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn public(seed: u8) -> [u8; 32] {
        key(seed).verifying_key().to_bytes()
    }

    /// A directory with a Windows and a Linux product, signed by key 1.
    fn release() -> tempdir::Dir {
        let dir = tempdir::Dir::new();
        std::fs::write(dir.path().join(artifact_name(&version(), "x86_64-pc-windows-msvc")), b"the windows product").unwrap();
        std::fs::write(dir.path().join(artifact_name(&version(), "x86_64-unknown-linux-gnu")), b"the linux product").unwrap();
        write_manifest(dir.path(), &version(), COMMIT).unwrap();
        sign(dir.path(), &version(), &[key(1)]).unwrap();
        dir
    }

    mod tempdir {
        pub struct Dir(std::path::PathBuf);
        impl Dir {
            pub fn new() -> Dir {
                let path = std::env::temp_dir().join(format!("bt-publish-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&path).unwrap();
                Dir(path)
            }
            pub fn path(&self) -> &std::path::Path {
                &self.0
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn a_signed_release_passes_and_names_its_files() {
        let dir = release();
        let verified = verify(dir.path(), &version(), Some(COMMIT), &[public(1), public(2)]).unwrap();
        assert_eq!(verified.targets, ["x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"]);
        assert_eq!(
            verified.files,
            [
                "SHA256SUMS",
                "SHA256SUMS.sig",
                "browser-terminal-0.5.0-rc.3-x86_64-pc-windows-msvc.exe",
                "browser-terminal-0.5.0-rc.3-x86_64-unknown-linux-gnu",
                "browser-terminal-0.5.0-rc.3.manifest.json",
                "browser-terminal-0.5.0-rc.3.manifest.json.sig",
            ]
        );
    }

    #[test]
    fn what_was_signed_is_what_an_installed_product_accepts() {
        let dir = release();
        let manifest = read(dir.path(), &manifest_name(&version())).unwrap();
        let signature = read(dir.path(), &signature_name(&version())).unwrap();
        let installed = Installed {
            version: Version::parse("0.5.0-rc.1").unwrap(),
            channel: Channel::Rc,
            target: "x86_64-pc-windows-msvc",
            launcher_compat: Some(LAUNCHER_COMPAT),
            store_format: STORE_FORMAT,
        };
        let offer = manifest::accept(&manifest, &signature, &[public(1)], &version(), &installed).unwrap();
        assert_eq!(offer.artifact.name, "browser-terminal-0.5.0-rc.3-x86_64-pc-windows-msvc.exe");
        assert_eq!(offer.artifact.size, b"the windows product".len() as u64);
    }

    #[test]
    fn a_key_that_is_not_trusted_does_not_pass() {
        let dir = release();
        let refused = verify(dir.path(), &version(), Some(COMMIT), &[public(2)]).unwrap_err();
        assert!(refused.contains("manifest.json: ") && refused.contains("key"), "{refused}");
        assert!(verify(dir.path(), &version(), Some(COMMIT), &[]).unwrap_err().contains("no key"));
    }

    #[test]
    fn a_product_changed_after_signing_does_not_pass() {
        let dir = release();
        std::fs::write(dir.path().join(artifact_name(&version(), "x86_64-pc-windows-msvc")), b"the windows produkt").unwrap();
        let refused = verify(dir.path(), &version(), Some(COMMIT), &[public(1)]).unwrap_err();
        assert!(refused.contains("SHA-256"), "{refused}");
    }

    #[test]
    fn a_manifest_changed_after_signing_does_not_pass() {
        let dir = release();
        let name = manifest_name(&version());
        let changed = String::from_utf8(read(dir.path(), &name).unwrap()).unwrap().replace(&format!("\"store_format\": {STORE_FORMAT}"), &format!("\"store_format\": {}", STORE_FORMAT + 1));
        assert!(changed.contains(&format!("\"store_format\": {}", STORE_FORMAT + 1)), "{changed}");
        std::fs::write(dir.path().join(&name), changed).unwrap();
        let refused = verify(dir.path(), &version(), Some(COMMIT), &[public(1)]).unwrap_err();
        assert!(refused.contains("does not match the manifest"), "{refused}");
    }

    #[test]
    fn a_list_changed_after_signing_does_not_pass() {
        let dir = release();
        let mut sums = read(dir.path(), SUMS_NAME).unwrap();
        sums.extend_from_slice(b"\n");
        std::fs::write(dir.path().join(SUMS_NAME), sums).unwrap();
        let refused = verify(dir.path(), &version(), Some(COMMIT), &[public(1)]).unwrap_err();
        assert!(refused.contains("SHA256SUMS.sig"), "{refused}");
    }

    #[test]
    fn a_manifests_signature_is_not_a_lists_signature() {
        let dir = release();
        // The list's bytes, signed as a manifest would be.
        let sums = read(dir.path(), SUMS_NAME).unwrap();
        std::fs::write(dir.path().join(SUMS_SIGNATURE_NAME), signature_file(&[key(1)], SIGNING_PREFIX, &sums)).unwrap();
        let refused = verify(dir.path(), &version(), Some(COMMIT), &[public(1)]).unwrap_err();
        assert!(refused.contains("does not match the list"), "{refused}");
    }

    #[test]
    fn a_file_that_is_not_part_of_the_release_does_not_pass() {
        let dir = release();
        std::fs::write(dir.path().join("browser-terminal-0.5.0-rc.3-aarch64-apple-darwin"), b"added afterwards").unwrap();
        let refused = verify(dir.path(), &version(), Some(COMMIT), &[public(1)]).unwrap_err();
        assert!(refused.contains("not part of the release"), "{refused}");
    }

    #[test]
    fn another_version_or_commit_does_not_pass() {
        let dir = release();
        let other = Version::parse("0.5.0-rc.4").unwrap();
        assert!(verify(dir.path(), &other, Some(COMMIT), &[public(1)]).is_err());
        let refused = verify(dir.path(), &version(), Some(&"f".repeat(40)), &[public(1)]).unwrap_err();
        assert!(refused.contains("names commit"), "{refused}");
    }

    #[test]
    fn a_manifest_is_not_made_of_a_directory_with_a_stray_file() {
        let dir = tempdir::Dir::new();
        std::fs::write(dir.path().join(artifact_name(&version(), "x86_64-pc-windows-msvc")), b"the windows product").unwrap();
        std::fs::write(dir.path().join("browser-terminal-0.5.0-rc.2-x86_64-pc-windows-msvc.exe"), b"an older one").unwrap();
        let refused = write_manifest(dir.path(), &version(), COMMIT).unwrap_err();
        assert!(refused.contains("is not a product of 0.5.0-rc.3"), "{refused}");
        assert!(!dir.path().join(manifest_name(&version())).exists());
    }

    #[test]
    fn a_manifest_is_not_made_without_a_product_or_with_a_bad_commit() {
        let dir = tempdir::Dir::new();
        assert!(write_manifest(dir.path(), &version(), COMMIT).unwrap_err().contains("no product"));
        std::fs::write(dir.path().join(artifact_name(&version(), "x86_64-pc-windows-msvc")), b"x").unwrap();
        assert!(write_manifest(dir.path(), &version(), "unknown").unwrap_err().contains("40 lower-case hex"));
    }

    #[test]
    fn two_keys_sign_and_either_is_enough() {
        let dir = tempdir::Dir::new();
        std::fs::write(dir.path().join(artifact_name(&version(), "x86_64-pc-windows-msvc")), b"the windows product").unwrap();
        write_manifest(dir.path(), &version(), COMMIT).unwrap();
        sign(dir.path(), &version(), &[key(1), key(2)]).unwrap();
        assert!(verify(dir.path(), &version(), None, &[public(1)]).is_ok());
        assert!(verify(dir.path(), &version(), None, &[public(2)]).is_ok());
        assert!(verify(dir.path(), &version(), None, &[public(3)]).is_err());
    }

    #[test]
    fn keys_are_read_from_their_text_forms() {
        use base64::Engine;
        let seed = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        assert_eq!(signing_key(&format!("{seed}\n")).unwrap().to_bytes(), [7u8; 32]);
        assert!(signing_key("not base64!").is_err());
        assert!(signing_key("AAAA").is_err());
        assert_eq!(public_key(&hex(&public(7))).unwrap(), public(7));
        assert!(public_key("abc").is_err());
    }
}
