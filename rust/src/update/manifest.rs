//! The signed release manifest (BT-002 FR-5, FR-7 – FR-9; RELEASE-DESIGN
//! §5): what is checked before a single byte of a new version is fetched.
//!
//! Everything here fails closed: a missing piece, a signature that does not
//! verify, a field that is absent, extra, or of the wrong type, a value that
//! does not fit this machine — each is a [`Refusal`], and nothing is taken
//! from a manifest that was refused.
//!
//! The order is fixed: the signature is checked over the bytes exactly as
//! they were received ([`SIGNING_PREFIX`] + the file), and only bytes that
//! verified are parsed.

use std::fmt;

use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::version::Version;

/// What is signed is this prefix followed by the manifest file's bytes. The
/// prefix keeps a signature made for anything else from being one here.
pub const SIGNING_PREFIX: &[u8] = b"browser-terminal-manifest-v1\n";
pub const PRODUCT: &str = "browser-terminal";
pub const SCHEMA: u64 = 1;
/// The store format this build reads and writes: 3, the index and the
/// history files, each file holding its session's whole history
/// (`"version": 3` in `sessions.index.json`; BT-003 FR-43, Issue #140).
/// Format 2 was the same layout with files that held what memory kept
/// (256 KiB): a build of format 2 would cut the files, and does not read
/// an index of format 3. Format 1 was `sessions.json` alone
/// (`"version": 1`), which this build reads once and a build of format 1
/// goes on reading: it cannot read what is saved since.
pub const STORE_FORMAT: u64 = 3;
/// A manifest lists a handful of artifacts; a signature file two
/// signatures. Anything near these sizes is not one of ours.
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
pub const MAX_SIGNATURE_BYTES: usize = 16 * 1024;

/// The asset names of a version's manifest and its detached signature.
pub fn manifest_name(version: &Version) -> String {
    format!("{PRODUCT}-{version}.manifest.json")
}

pub fn signature_name(version: &Version) -> String {
    format!("{}.sig", manifest_name(version))
}

/// The id of a public key: the first 8 bytes of its SHA-256, in hex.
pub fn key_id(public_key: &[u8; 32]) -> String {
    hex(&Sha256::digest(public_key)[..8])
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub name: String,
    pub os: String,
    pub arch: String,
    pub target: String,
    pub size: u64,
    /// 64 lower-case hex digits.
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub version: Version,
    pub commit: String,
    pub store_format: u64,
    pub min_update_from: Version,
    pub launcher_compat: u64,
    pub artifacts: Vec<Artifact>,
}

/// Why a manifest (or what it offers) is not applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The release lacks a file it must have (the manifest, its signature,
    /// or the binary the manifest names).
    MissingAsset(String),
    /// The release's file is not the size the signed manifest says.
    AssetSize { name: String, release: u64, manifest: u64 },
    /// The manifest or the signature file is larger than ours ever are.
    TooLarge { what: &'static str, bytes: usize },
    /// The signature file is not `{"schema":1,"signatures":[…]}`.
    SignatureFile(String),
    /// No signature in the file is by a key this build trusts.
    NoTrustedSignature,
    /// A signature by a trusted key does not verify over these bytes.
    BadSignature { key_id: String },
    /// The (verified) manifest is not a schema-1 manifest.
    Malformed(String),
    WrongProduct(String),
    /// The manifest is for another version than the release it came with.
    NotTheRelease { manifest: Version, release: Version },
    /// Not newer than what runs (BT-002 FR-4).
    NotNewer { offered: Version, current: Version },
    /// An RC offered to the stable channel.
    NotOnChannel { offered: Version },
    /// This version is too old to update itself to that one (BT-006
    /// FR-20, FR-21): it is installed afresh instead.
    TooOldToUpdate { current: Version, min_update_from: Version },
    NoArtifactForTarget(String),
    /// The installed launcher cannot start that version (BT-001 FR-9).
    LauncherTooOld { installed: Option<u64>, needed: u64 },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::MissingAsset(name) => write!(f, "the release has no {name}"),
            Refusal::AssetSize { name, release, manifest } => write!(f, "{name} is {release} bytes in the release, {manifest} in the signed manifest"),
            Refusal::TooLarge { what, bytes } => write!(f, "the {what} is {bytes} bytes; that is not one of ours"),
            Refusal::SignatureFile(why) => write!(f, "the signature file is malformed: {why}"),
            Refusal::NoTrustedSignature => f.write_str("the manifest is not signed by a key this version trusts"),
            Refusal::BadSignature { key_id } => write!(f, "the signature by key {key_id} does not match the manifest"),
            Refusal::Malformed(why) => write!(f, "the manifest is malformed: {why}"),
            Refusal::WrongProduct(product) => write!(f, "the manifest is for another product ({product:?})"),
            Refusal::NotTheRelease { manifest, release } => write!(f, "the manifest is for {manifest}, the release is {release}"),
            Refusal::NotNewer { offered, current } => write!(f, "{offered} is not newer than {current}"),
            Refusal::NotOnChannel { offered } => write!(f, "{offered} is a release candidate; this install follows the stable channel"),
            Refusal::TooOldToUpdate { current, min_update_from } => {
                write!(f, "{current} cannot update itself to this version (it needs at least {min_update_from}); install it with the installer")
            }
            Refusal::NoArtifactForTarget(target) => write!(f, "the release has nothing for {target}"),
            Refusal::LauncherTooOld { installed: Some(installed), needed } => {
                write!(f, "the installed launcher (compatibility {installed}) cannot start this version (it needs {needed}); replace the launcher first")
            }
            Refusal::LauncherTooOld { installed: None, needed } => {
                write!(f, "this version needs launcher compatibility {needed}, and the installed launcher's is unknown")
            }
        }
    }
}

// ------------------------------------------------------------ the signature

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignatureFile {
    schema: u64,
    signatures: Vec<SignatureEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignatureEntry {
    key_id: String,
    sig: String,
}

/// Check the detached signature over the manifest's bytes against the
/// trusted keys. One signature by a trusted key that verifies is enough
/// (during a key change a release carries the old key's and the new
/// key's); a signature by a trusted key that does NOT verify refuses the
/// manifest, whatever else is in the file.
pub fn verify_signature(manifest: &[u8], signature_file: &[u8], trusted_keys: &[[u8; 32]]) -> Result<(), Refusal> {
    if manifest.len() > MAX_MANIFEST_BYTES {
        return Err(Refusal::TooLarge { what: "manifest", bytes: manifest.len() });
    }
    if signature_file.len() > MAX_SIGNATURE_BYTES {
        return Err(Refusal::TooLarge { what: "signature file", bytes: signature_file.len() });
    }
    let file: SignatureFile = serde_json::from_slice(signature_file).map_err(|e| Refusal::SignatureFile(e.to_string()))?;
    if file.schema != SCHEMA {
        return Err(Refusal::SignatureFile(format!("unknown schema {}", file.schema)));
    }
    let mut message = Vec::with_capacity(SIGNING_PREFIX.len() + manifest.len());
    message.extend_from_slice(SIGNING_PREFIX);
    message.extend_from_slice(manifest);

    let mut verified = false;
    for entry in &file.signatures {
        let Some(key) = trusted_keys.iter().find(|key| key_id(key) == entry.key_id) else { continue };
        let bad = || Refusal::BadSignature { key_id: entry.key_id.clone() };
        let sig: [u8; 64] = base64_decode(&entry.sig).and_then(|bytes| bytes.try_into().ok()).ok_or_else(bad)?;
        let key = VerifyingKey::from_bytes(key).map_err(|_| bad())?;
        key.verify_strict(&message, &Signature::from_bytes(&sig)).map_err(|_| bad())?;
        verified = true;
    }
    if verified { Ok(()) } else { Err(Refusal::NoTrustedSignature) }
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

// ------------------------------------------------------------- the manifest

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    schema: u64,
    product: String,
    version: String,
    commit: String,
    store_format: u64,
    min_update_from: String,
    launcher_compat: u64,
    artifacts: Vec<RawArtifact>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawArtifact {
    name: String,
    os: String,
    arch: String,
    target: String,
    size: u64,
    sha256: String,
}

/// Parse bytes that [`verify_signature`] has accepted. Strict: a schema
/// other than 1, a missing or unknown field, a wrong type, a value outside
/// its form — all malformed. (Additions come with a new schema number.)
pub fn parse(manifest: &[u8]) -> Result<Manifest, Refusal> {
    let malformed = |why: String| Refusal::Malformed(why);
    // The schema number first, so that a later schema is reported as that
    // and not as whichever field it added.
    #[derive(Deserialize)]
    struct Schema {
        schema: u64,
    }
    let schema: Schema = serde_json::from_slice(manifest).map_err(|e| malformed(e.to_string()))?;
    if schema.schema != SCHEMA {
        return Err(malformed(format!("unknown schema {}", schema.schema)));
    }
    let raw: RawManifest = serde_json::from_slice(manifest).map_err(|e| malformed(e.to_string()))?;
    debug_assert_eq!(raw.schema, SCHEMA);
    if raw.product != PRODUCT {
        return Err(Refusal::WrongProduct(raw.product));
    }
    let version = Version::parse(&raw.version).ok_or_else(|| malformed(format!("version {:?}", raw.version)))?;
    let min_update_from =
        Version::parse(&raw.min_update_from).ok_or_else(|| malformed(format!("min_update_from {:?}", raw.min_update_from)))?;
    if !is_lower_hex(&raw.commit, 40) {
        return Err(malformed(format!("commit {:?}", raw.commit)));
    }
    if raw.store_format == 0 || raw.launcher_compat == 0 {
        return Err(malformed("store_format and launcher_compat start at 1".into()));
    }
    let mut artifacts = Vec::with_capacity(raw.artifacts.len());
    for a in raw.artifacts {
        // A name is a file name and nothing else: it becomes part of a URL
        // lookup and is shown to the user.
        let plain_name = !a.name.is_empty() && a.name.len() <= 200 && a.name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)) && !a.name.starts_with('.');
        if !plain_name {
            return Err(malformed(format!("artifact name {:?}", a.name)));
        }
        if a.os.is_empty() || a.arch.is_empty() || a.target.is_empty() {
            return Err(malformed(format!("artifact {}: os, arch and target are required", a.name)));
        }
        if a.size == 0 {
            return Err(malformed(format!("artifact {}: size 0", a.name)));
        }
        if !is_lower_hex(&a.sha256, 64) {
            return Err(malformed(format!("artifact {}: sha256 {:?}", a.name, a.sha256)));
        }
        if artifacts.iter().any(|other: &Artifact| other.target == a.target || other.name == a.name) {
            return Err(malformed(format!("artifact {}: listed twice", a.name)));
        }
        artifacts.push(Artifact { name: a.name, os: a.os, arch: a.arch, target: a.target, size: a.size, sha256: a.sha256 });
    }
    if artifacts.is_empty() {
        return Err(malformed("no artifacts".into()));
    }
    Ok(Manifest { version, commit: raw.commit, store_format: raw.store_format, min_update_from, launcher_compat: raw.launcher_compat, artifacts })
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// ------------------------------------------------------------ does it fit?

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// Final releases only.
    Stable,
    /// Release candidates too (`update_channel = "rc"`).
    Rc,
}

/// The machine a manifest is judged for.
#[derive(Debug, Clone)]
pub struct Installed<'a> {
    pub version: Version,
    pub channel: Channel,
    /// The target triple this build was made for.
    pub target: &'a str,
    /// The compatibility level of the installed launcher; `None` when it
    /// is not known (the product was not started through a launcher).
    pub launcher_compat: Option<u64>,
    pub store_format: u64,
}

/// A manifest that fits: what would be installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub version: Version,
    pub artifact: Artifact,
    pub commit: String,
    pub store_format: u64,
    /// The new version writes a store format this version cannot read:
    /// after the update there is no way back to the previous version with
    /// the sessions intact. Applying needs the user's explicit consent to
    /// exactly that (BT-002 FR-15).
    pub fallback_stops: bool,
}

/// Judge a verified, parsed manifest for this machine. `release` is the
/// version of the release the manifest was attached to.
pub fn evaluate(manifest: &Manifest, release: &Version, installed: &Installed) -> Result<Offer, Refusal> {
    if manifest.version != *release {
        return Err(Refusal::NotTheRelease { manifest: manifest.version, release: *release });
    }
    if manifest.version <= installed.version {
        return Err(Refusal::NotNewer { offered: manifest.version, current: installed.version });
    }
    if installed.channel == Channel::Stable && !manifest.version.is_final() {
        return Err(Refusal::NotOnChannel { offered: manifest.version });
    }
    if installed.version < manifest.min_update_from {
        return Err(Refusal::TooOldToUpdate { current: installed.version, min_update_from: manifest.min_update_from });
    }
    let artifact = manifest
        .artifacts
        .iter()
        .find(|a| a.target == installed.target)
        .ok_or_else(|| Refusal::NoArtifactForTarget(installed.target.to_string()))?;
    if installed.launcher_compat.is_none_or(|have| have < manifest.launcher_compat) {
        return Err(Refusal::LauncherTooOld { installed: installed.launcher_compat, needed: manifest.launcher_compat });
    }
    Ok(Offer {
        version: manifest.version,
        artifact: artifact.clone(),
        commit: manifest.commit.clone(),
        store_format: manifest.store_format,
        fallback_stops: manifest.store_format > installed.store_format,
    })
}

/// The whole check, in its fixed order: signature over the received bytes,
/// then the parse, then whether it fits.
pub fn accept(manifest: &[u8], signature_file: &[u8], trusted_keys: &[[u8; 32]], release: &Version, installed: &Installed) -> Result<Offer, Refusal> {
    verify_signature(manifest, signature_file, trusted_keys)?;
    evaluate(&parse(manifest)?, release, installed)
}

#[cfg(test)]
pub(crate) mod testing {
    //! Signing, for tests: fixed keys (never trusted by a build).
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    pub fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    pub fn public_key(seed: u8) -> [u8; 32] {
        signing_key(seed).verifying_key().to_bytes()
    }

    pub fn sign_with(key: &SigningKey, manifest: &[u8]) -> String {
        use base64::Engine;
        let mut message = SIGNING_PREFIX.to_vec();
        message.extend_from_slice(manifest);
        base64::engine::general_purpose::STANDARD.encode(key.sign(&message).to_bytes())
    }

    /// A signature file with one signature by each of `seeds`.
    pub fn signature_file(manifest: &[u8], seeds: &[u8]) -> Vec<u8> {
        let signatures: Vec<serde_json::Value> = seeds
            .iter()
            .map(|seed| serde_json::json!({ "key_id": key_id(&public_key(*seed)), "sig": sign_with(&signing_key(*seed), manifest) }))
            .collect();
        serde_json::to_vec(&serde_json::json!({ "schema": 1, "signatures": signatures })).unwrap()
    }

    pub const TARGET: &str = "x86_64-pc-windows-msvc";

    /// A schema-1 manifest for `version` with one artifact for [`TARGET`].
    pub fn manifest_json(version: &str, size: u64, sha256: &str) -> serde_json::Value {
        serde_json::json!({
            "schema": 1,
            "product": "browser-terminal",
            "version": version,
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "store_format": 1,
            "min_update_from": "0.5.0-rc.1",
            "launcher_compat": 1,
            "artifacts": [
                { "name": format!("browser-terminal-{version}-{TARGET}.exe"), "os": "windows", "arch": "x86_64", "target": TARGET, "size": size, "sha256": sha256 },
                { "name": format!("browser-terminal-{version}-aarch64-apple-darwin"), "os": "macos", "arch": "aarch64", "target": "aarch64-apple-darwin", "size": 7, "sha256": "ab".repeat(32) },
            ],
        })
    }

    pub fn installed(version: &str, channel: Channel) -> Installed<'static> {
        Installed { version: Version::parse(version).unwrap(), channel, target: TARGET, launcher_compat: Some(1), store_format: 1 }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use serde_json::json;

    const A: u8 = 1;
    const B: u8 = 2;
    const STRANGER: u8 = 9;

    fn trusted() -> [[u8; 32]; 2] {
        [public_key(A), public_key(B)]
    }

    fn bytes(value: &serde_json::Value) -> Vec<u8> {
        serde_json::to_vec_pretty(value).unwrap()
    }

    fn good() -> Vec<u8> {
        bytes(&manifest_json("0.5.1", 1234, &"cd".repeat(32)))
    }

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    fn accept_as(manifest: &[u8], sig: &[u8], release: &str, installed: &Installed) -> Result<Offer, Refusal> {
        accept(manifest, sig, &trusted(), &v(release), installed)
    }

    #[test]
    fn a_signed_manifest_that_fits_is_an_offer() {
        let manifest = good();
        let offer = accept_as(&manifest, &signature_file(&manifest, &[A]), "0.5.1", &installed("0.5.0", Channel::Stable)).unwrap();
        assert_eq!(offer.version, v("0.5.1"));
        assert_eq!(offer.artifact.name, "browser-terminal-0.5.1-x86_64-pc-windows-msvc.exe");
        assert_eq!((offer.artifact.size, offer.artifact.sha256.as_str()), (1234, "cd".repeat(32).as_str()));
        assert!(!offer.fallback_stops);
        assert_eq!(manifest_name(&v("0.5.1")), "browser-terminal-0.5.1.manifest.json");
        assert_eq!(signature_name(&v("0.5.0-rc.2")), "browser-terminal-0.5.0-rc.2.manifest.json.sig");
    }

    /// BT-002 FR-9: either of the two embedded keys is enough, and a file
    /// may carry signatures by keys this build does not know (a key change).
    #[test]
    fn either_trusted_key_is_enough_and_unknown_signers_are_ignored() {
        let manifest = good();
        for seeds in [&[A][..], &[B], &[A, B], &[STRANGER, B], &[B, STRANGER]] {
            assert_eq!(verify_signature(&manifest, &signature_file(&manifest, seeds), &trusted()), Ok(()), "{seeds:?}");
        }
    }

    #[test]
    fn a_manifest_nobody_trusted_signed_is_refused() {
        let manifest = good();
        assert_eq!(verify_signature(&manifest, &signature_file(&manifest, &[STRANGER]), &trusted()), Err(Refusal::NoTrustedSignature));
        assert_eq!(verify_signature(&manifest, &signature_file(&manifest, &[]), &trusted()), Err(Refusal::NoTrustedSignature));
        // A build without keys trusts nothing.
        assert_eq!(verify_signature(&manifest, &signature_file(&manifest, &[A]), &[]), Err(Refusal::NoTrustedSignature));
    }

    /// Any change to the bytes — also one that leaves the JSON's meaning
    /// alone — breaks the signature: what is signed is the file.
    #[test]
    fn a_manifest_changed_after_signing_is_refused() {
        let manifest = good();
        let sig = signature_file(&manifest, &[A]);
        let text = String::from_utf8(manifest.clone()).unwrap();
        let tampered = [
            text.replace("1234", "1235"),
            text.replace(&"cd".repeat(32), &"ce".repeat(32)),
            text.replace("0.5.1", "0.5.2"),
            format!("{text}\n"),
            format!(" {text}"),
            text.replacen("{\n", "{\n\n", 1),
            text[..text.len() - 1].to_string(),
            String::new(),
        ];
        for changed in tampered {
            assert_ne!(changed.as_bytes(), manifest.as_slice());
            let refused = verify_signature(changed.as_bytes(), &sig, &trusted());
            assert_eq!(refused, Err(Refusal::BadSignature { key_id: key_id(&public_key(A)) }), "{changed:?}");
        }
    }

    /// A signature made by the same key for something else (no prefix, or
    /// another prefix) is not a manifest signature.
    #[test]
    fn a_signature_made_for_another_purpose_is_refused() {
        use base64::Engine;
        use ed25519_dalek::Signer;
        let manifest = good();
        let bare = base64::engine::general_purpose::STANDARD.encode(signing_key(A).sign(&manifest).to_bytes());
        let file = bytes(&json!({ "schema": 1, "signatures": [{ "key_id": key_id(&public_key(A)), "sig": bare }] }));
        assert!(matches!(verify_signature(&manifest, &file, &trusted()), Err(Refusal::BadSignature { .. })));
    }

    /// One bad signature by a trusted key refuses the manifest even when
    /// the other trusted key's signature is good: a half-broken release is
    /// not applied.
    #[test]
    fn a_bad_signature_by_a_trusted_key_is_not_outvoted() {
        let manifest = good();
        let other = bytes(&manifest_json("0.5.2", 1, &"00".repeat(32)));
        let good_b = sign_with(&signing_key(B), &manifest);
        let bad_a = sign_with(&signing_key(A), &other);
        for order in [[("a", &bad_a), ("b", &good_b)], [("b", &good_b), ("a", &bad_a)]] {
            let signatures: Vec<_> = order.iter().map(|(who, sig)| json!({ "key_id": key_id(&public_key(if *who == "a" { A } else { B })), "sig": sig })).collect();
            let file = bytes(&json!({ "schema": 1, "signatures": signatures }));
            assert_eq!(verify_signature(&manifest, &file, &trusted()), Err(Refusal::BadSignature { key_id: key_id(&public_key(A)) }));
        }
    }

    #[test]
    fn a_malformed_signature_file_is_refused() {
        let manifest = good();
        let id = key_id(&public_key(A));
        let sig = sign_with(&signing_key(A), &manifest);
        let files = [
            String::new(),
            "not json".to_string(),
            "[]".to_string(),
            "{}".to_string(),
            json!({ "schema": 1 }).to_string(),
            json!({ "signatures": [] }).to_string(),
            json!({ "schema": 2, "signatures": [{ "key_id": id, "sig": sig }] }).to_string(),
            json!({ "schema": "1", "signatures": [] }).to_string(),
            json!({ "schema": 1, "signatures": [{ "key_id": id }] }).to_string(),
            json!({ "schema": 1, "signatures": [{ "key_id": id, "sig": sig, "extra": 1 }] }).to_string(),
            json!({ "schema": 1, "signatures": [{ "key_id": id, "sig": sig }], "extra": 1 }).to_string(),
            json!({ "schema": 1, "signatures": { "key_id": id, "sig": sig } }).to_string(),
        ];
        for file in files {
            assert!(matches!(verify_signature(&manifest, file.as_bytes(), &trusted()), Err(Refusal::SignatureFile(_))), "{file}");
        }
        // The right shape, but the signature itself is not one.
        for sig in ["", "AAAA", "not base64!", &sig[..sig.len() - 4], &format!("{sig}AAAA")] {
            let file = json!({ "schema": 1, "signatures": [{ "key_id": id, "sig": sig }] }).to_string();
            assert_eq!(verify_signature(&manifest, file.as_bytes(), &trusted()), Err(Refusal::BadSignature { key_id: id.clone() }), "{sig}");
        }
    }

    #[test]
    fn oversized_files_are_refused_before_anything_is_parsed() {
        let manifest = good();
        let sig = signature_file(&manifest, &[A]);
        let big = vec![b' '; MAX_MANIFEST_BYTES + 1];
        assert_eq!(verify_signature(&big, &sig, &trusted()), Err(Refusal::TooLarge { what: "manifest", bytes: MAX_MANIFEST_BYTES + 1 }));
        let big = vec![b' '; MAX_SIGNATURE_BYTES + 1];
        assert_eq!(verify_signature(&manifest, &big, &trusted()), Err(Refusal::TooLarge { what: "signature file", bytes: MAX_SIGNATURE_BYTES + 1 }));
    }

    /// Every field is required, none may be added, each has one type and
    /// one form.
    #[test]
    fn a_manifest_that_is_not_exactly_schema_1_is_malformed() {
        let base = manifest_json("0.5.1", 1234, &"cd".repeat(32));
        let mut cases: Vec<(String, serde_json::Value)> = Vec::new();
        for field in ["schema", "product", "version", "commit", "store_format", "min_update_from", "launcher_compat", "artifacts"] {
            let mut m = base.clone();
            m.as_object_mut().unwrap().remove(field);
            cases.push((format!("without {field}"), m));
        }
        for field in ["name", "os", "arch", "target", "size", "sha256"] {
            let mut m = base.clone();
            m["artifacts"][0].as_object_mut().unwrap().remove(field);
            cases.push((format!("artifact without {field}"), m));
        }
        let changes: Vec<(&str, serde_json::Value)> = vec![
            ("/schema", json!(2)),
            ("/schema", json!(0)),
            ("/schema", json!("1")),
            ("/schema", json!(1.5)),
            ("/version", json!("v0.5.1")),
            ("/version", json!("0.5.1-beta.1")),
            ("/version", json!(5)),
            ("/commit", json!("abc")),
            ("/commit", json!("0123456789ABCDEF0123456789ABCDEF01234567")),
            ("/store_format", json!(0)),
            ("/store_format", json!(-1)),
            ("/store_format", json!("1")),
            ("/min_update_from", json!("")),
            ("/min_update_from", json!(null)),
            ("/launcher_compat", json!(0)),
            ("/launcher_compat", json!("1")),
            ("/artifacts", json!([])),
            ("/artifacts", json!({})),
            ("/artifacts/0/size", json!(0)),
            ("/artifacts/0/size", json!(-5)),
            ("/artifacts/0/size", json!("1234")),
            ("/artifacts/0/size", json!(1234.5)),
            ("/artifacts/0/sha256", json!("cd")),
            ("/artifacts/0/sha256", json!("CD".repeat(32))),
            ("/artifacts/0/sha256", json!("zz".repeat(32))),
            ("/artifacts/0/name", json!("")),
            ("/artifacts/0/name", json!("../evil.exe")),
            ("/artifacts/0/name", json!("dir/file.exe")),
            ("/artifacts/0/name", json!("a b.exe")),
            ("/artifacts/0/name", json!(".hidden")),
            ("/artifacts/0/target", json!("")),
            ("/artifacts/0/os", json!("")),
            ("/artifacts/1/target", json!(TARGET)),
            ("/artifacts/1/name", base["artifacts"][0]["name"].clone()),
        ];
        for (pointer, value) in changes {
            let mut m = base.clone();
            *m.pointer_mut(pointer).unwrap() = value.clone();
            cases.push((format!("{pointer} = {value}"), m));
        }
        let mut extra = base.clone();
        extra["channel"] = json!("rc");
        cases.push(("an unknown field".into(), extra));
        let mut extra = base.clone();
        extra["artifacts"][0]["url"] = json!("https://example.invalid/x");
        cases.push(("an unknown artifact field".into(), extra));

        for (what, m) in cases {
            assert!(matches!(parse(&bytes(&m)), Err(Refusal::Malformed(_))), "{what}");
        }
        for text in ["", "null", "[]", "\"manifest\"", "{", "{}"] {
            assert!(matches!(parse(text.as_bytes()), Err(Refusal::Malformed(_))), "{text:?}");
        }
        // A later schema is named as that.
        let mut later = base.clone();
        later["schema"] = json!(2);
        later["something_new"] = json!(true);
        assert_eq!(parse(&bytes(&later)), Err(Refusal::Malformed("unknown schema 2".into())));
        let mut other = base;
        other["product"] = json!("something-else");
        assert_eq!(parse(&bytes(&other)), Err(Refusal::WrongProduct("something-else".into())));
    }

    /// A malformed manifest is refused even when it is correctly signed —
    /// and an unsigned one is never parsed at all.
    #[test]
    fn the_signature_is_checked_before_the_parse() {
        let garbage = b"{ not a manifest".to_vec();
        let here = installed("0.5.0", Channel::Stable);
        assert!(matches!(accept_as(&garbage, &signature_file(&garbage, &[A]), "0.5.1", &here), Err(Refusal::Malformed(_))));
        assert_eq!(accept_as(&garbage, &signature_file(&garbage, &[STRANGER]), "0.5.1", &here), Err(Refusal::NoTrustedSignature));
    }

    fn offer(version: &str, release: &str, installed: &Installed) -> Result<Offer, Refusal> {
        let manifest = bytes(&manifest_json(version, 1234, &"cd".repeat(32)));
        accept_as(&manifest, &signature_file(&manifest, &[A]), release, installed)
    }

    #[test]
    fn a_manifest_for_another_version_than_its_release_is_refused() {
        let refused = offer("0.5.2", "0.5.1", &installed("0.5.0", Channel::Stable));
        assert_eq!(refused, Err(Refusal::NotTheRelease { manifest: v("0.5.2"), release: v("0.5.1") }));
    }

    /// BT-002 FR-4: no downgrade, and the same version is not an update.
    /// A correctly signed old manifest stays signed for ever — this is
    /// what stops it from being replayed.
    #[test]
    fn nothing_that_is_not_newer_is_offered() {
        for (offered, current) in [("0.5.0", "0.5.0"), ("0.4.9", "0.5.0"), ("0.5.0-rc.3", "0.5.0-rc.3"), ("0.5.0-rc.2", "0.5.0-rc.3"), ("0.5.0-rc.9", "0.5.0")] {
            let refused = offer(offered, offered, &installed(current, Channel::Rc));
            assert_eq!(refused, Err(Refusal::NotNewer { offered: v(offered), current: v(current) }), "{offered} to {current}");
        }
    }

    #[test]
    fn the_stable_channel_takes_final_releases_only() {
        assert_eq!(offer("0.5.1-rc.1", "0.5.1-rc.1", &installed("0.5.0", Channel::Stable)), Err(Refusal::NotOnChannel { offered: v("0.5.1-rc.1") }));
        assert!(offer("0.5.1-rc.1", "0.5.1-rc.1", &installed("0.5.0", Channel::Rc)).is_ok());
        // Both channels take a final; an RC install moves to its final.
        assert!(offer("0.5.1", "0.5.1", &installed("0.5.1-rc.4", Channel::Rc)).is_ok());
        assert!(offer("0.5.1", "0.5.1", &installed("0.5.1-rc.4", Channel::Stable)).is_ok());
    }

    #[test]
    fn a_version_older_than_min_update_from_is_sent_to_the_installer() {
        // (The test manifest's min_update_from is 0.5.0-rc.1.)
        let refused = offer("0.5.1", "0.5.1", &installed("0.4.9", Channel::Stable));
        assert_eq!(refused, Err(Refusal::TooOldToUpdate { current: v("0.4.9"), min_update_from: v("0.5.0-rc.1") }));
        assert!(refused.unwrap_err().to_string().contains("installer"));
        assert!(offer("0.5.1", "0.5.1", &installed("0.5.0-rc.1", Channel::Stable)).is_ok());
    }

    #[test]
    fn a_release_without_this_target_is_refused() {
        let mut here = installed("0.5.0", Channel::Stable);
        here.target = "x86_64-unknown-linux-gnu";
        assert_eq!(offer("0.5.1", "0.5.1", &here), Err(Refusal::NoArtifactForTarget("x86_64-unknown-linux-gnu".into())));
    }

    #[test]
    fn a_launcher_that_cannot_start_the_version_is_refused() {
        let mut m = manifest_json("0.5.1", 1234, &"cd".repeat(32));
        m["launcher_compat"] = json!(2);
        let manifest = bytes(&m);
        let sig = signature_file(&manifest, &[A]);
        let mut here = installed("0.5.0", Channel::Stable);
        assert_eq!(accept_as(&manifest, &sig, "0.5.1", &here), Err(Refusal::LauncherTooOld { installed: Some(1), needed: 2 }));
        here.launcher_compat = None;
        assert_eq!(accept_as(&manifest, &sig, "0.5.1", &here), Err(Refusal::LauncherTooOld { installed: None, needed: 2 }));
        here.launcher_compat = Some(2);
        assert!(accept_as(&manifest, &sig, "0.5.1", &here).is_ok());
    }

    /// BT-002 FR-15: a newer store format is offered, flagged — whether to
    /// go on is the user's explicit decision, made elsewhere.
    /// Issue #124: the split store is format 2. Issue #140: with whole
    /// histories it is format 3. What this build publishes is, to a
    /// build of format 1 or 2, the end of the way back.
    #[test]
    fn this_builds_store_format_is_the_split_one_and_ends_the_way_back_of_the_formats_before() {
        assert_eq!(STORE_FORMAT, 3);
        assert_eq!(crate::split::FORMAT as u64, STORE_FORMAT, "the index says another format than the manifest");
        let mut m = manifest_json("0.5.1", 1234, &"cd".repeat(32));
        m["store_format"] = json!(STORE_FORMAT);
        let manifest = bytes(&m);
        let offer = accept_as(&manifest, &signature_file(&manifest, &[A]), "0.5.1", &installed("0.5.0", Channel::Stable)).unwrap();
        assert!(offer.fallback_stops, "an installed version of format 1 is not told that there is no way back");
        let two = Installed { store_format: 2, ..installed("0.5.0", Channel::Stable) };
        assert!(accept_as(&manifest, &signature_file(&manifest, &[A]), "0.5.1", &two).unwrap().fallback_stops, "nor is one of format 2");
        // To a version of the same format it is an update like any other.
        let same = Installed { store_format: STORE_FORMAT, ..installed("0.5.0", Channel::Stable) };
        assert!(!accept_as(&manifest, &signature_file(&manifest, &[A]), "0.5.1", &same).unwrap().fallback_stops);
    }

    #[test]
    fn a_newer_store_format_is_flagged_as_the_end_of_the_way_back() {
        let mut m = manifest_json("0.5.1", 1234, &"cd".repeat(32));
        m["store_format"] = json!(2);
        let manifest = bytes(&m);
        let offer = accept_as(&manifest, &signature_file(&manifest, &[A]), "0.5.1", &installed("0.5.0", Channel::Stable)).unwrap();
        assert!(offer.fallback_stops);
        assert_eq!(offer.store_format, 2);
    }

    #[test]
    fn a_key_id_is_the_start_of_the_keys_sha256() {
        let key = public_key(A);
        let id = key_id(&key);
        assert_eq!(id.len(), 16);
        assert!(hex(&Sha256::digest(key)).starts_with(&id));
        assert_ne!(id, key_id(&public_key(B)));
    }
}
