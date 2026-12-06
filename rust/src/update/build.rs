//! What this build is and whom it trusts — and, in debug builds only, the
//! switches the tests use to stand in for a release (a version, a signing
//! key, a release service on this machine, a place to die).

use std::path::Path;

use super::manifest::Channel;
use super::version::Version;

/// The Ed25519 public keys this build accepts manifests from (BT-002
/// FR-9: two, for rotation). None are embedded yet — how the private keys
/// are kept is undecided — so a release build applies no update.
pub const EMBEDDED_KEYS: &[[u8; 32]] = &[];

/// The target triple of this build, as the manifest names its artifacts.
pub const TARGET: &str = env!("BT_BUILD_TARGET");

const DEBUG_VERSION_MARK: &[u8] = b"\nBT-DEBUG-VERSION:";

/// A debug build takes its version from a trailer appended to its own
/// file (`\nBT-DEBUG-VERSION:<version>\n`): the tests make "another
/// version" out of the one binary they have, and each copy then really is
/// another file with another hash.
fn debug_version_of(exe: &Path) -> Option<String> {
    let bytes = std::fs::read(exe).ok()?;
    let tail = &bytes[bytes.len().saturating_sub(96)..];
    let at = tail.windows(DEBUG_VERSION_MARK.len()).rposition(|w| w == DEBUG_VERSION_MARK)?;
    let text = std::str::from_utf8(&tail[at + DEBUG_VERSION_MARK.len()..]).ok()?;
    let version = text.strip_suffix('\n')?;
    Version::parse(version).map(|_| version.to_string())
}

/// The version of the running product.
pub fn version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        let trailer = if cfg!(debug_assertions) { std::env::current_exe().ok().and_then(|exe| debug_version_of(&exe)) } else { None };
        trailer.unwrap_or_else(|| crate::VERSION.to_string())
    })
}

fn debug_env(name: &str) -> Option<String> {
    if cfg!(debug_assertions) { std::env::var(name).ok().filter(|v| !v.is_empty()) } else { None }
}

/// The keys manifests are accepted from. Debug builds add
/// `BT_DEBUG_UPDATE_KEYS` (hex, comma separated).
pub fn trusted_keys() -> Vec<[u8; 32]> {
    let mut keys = EMBEDDED_KEYS.to_vec();
    for hex in debug_env("BT_DEBUG_UPDATE_KEYS").unwrap_or_default().split(',').filter(|k| !k.is_empty()) {
        let bytes: Option<Vec<u8>> =
            (hex.len() == 64).then(|| (0..32).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()).collect()).flatten();
        if let Some(key) = bytes.and_then(|b| <[u8; 32]>::try_from(b).ok()) {
            keys.push(key);
        }
    }
    keys
}

/// Where releases are asked for. Debug builds: `BT_DEBUG_UPDATE_API`.
pub fn api_base() -> String {
    debug_env("BT_DEBUG_UPDATE_API").unwrap_or_else(|| super::release::GITHUB_API.to_string())
}

/// The fetcher that goes with [`api_base`]: plain HTTP to this machine is
/// allowed only when a debug build was pointed at it.
pub fn fetcher() -> super::http::System {
    super::http::System { plain_loopback: debug_env("BT_DEBUG_UPDATE_API").is_some(), ..Default::default() }
}

/// `update_channel = "rc"` in the config opts in to release candidates.
pub fn channel(update_channel: Option<&str>) -> Channel {
    if update_channel == Some("rc") { Channel::Rc } else { Channel::Stable }
}

/// Fault injection (debug builds): end the process on the spot at the
/// point named by `BT_DEBUG_UPDATE_DIE_AT` — no saving, no cleaning up, as
/// a kill would.
pub fn die_at(point: &str) {
    if debug_env("BT_DEBUG_UPDATE_DIE_AT").as_deref() == Some(point) {
        eprintln!("update: BT_DEBUG_UPDATE_DIE_AT={point}: ending the process here");
        std::process::exit(97);
    }
}

/// Fault injection (debug builds): stay at the point named by
/// `BT_DEBUG_UPDATE_HANG_AT`, alive and answering nothing more.
pub fn hang_at(point: &str) {
    if debug_env("BT_DEBUG_UPDATE_HANG_AT").as_deref() == Some(point) {
        eprintln!("update: BT_DEBUG_UPDATE_HANG_AT={point}: staying here");
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_debug_version_is_a_well_formed_trailer_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("bt-build-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("exe");
        let of = |bytes: &[u8]| {
            std::fs::write(&file, bytes).unwrap();
            debug_version_of(&file)
        };
        assert_eq!(of(b"MZ...binary...\nBT-DEBUG-VERSION:0.5.1\n").as_deref(), Some("0.5.1"));
        assert_eq!(of(b"MZ\nBT-DEBUG-VERSION:0.5.0\n\nBT-DEBUG-VERSION:0.6.0-rc.2\n").as_deref(), Some("0.6.0-rc.2"));
        for bytes in [&b"MZ...binary..."[..], b"\nBT-DEBUG-VERSION:0.5.1", b"\nBT-DEBUG-VERSION:latest\n", b"\nBT-DEBUG-VERSION:0.5.1\nmore", b""] {
            assert_eq!(of(bytes), None, "{:?}", String::from_utf8_lossy(bytes));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn this_build_knows_its_target_and_trusts_only_what_is_embedded() {
        assert!(TARGET.split('-').count() >= 3, "{TARGET}");
        // The tests do not set the debug variables for themselves.
        if std::env::var_os("BT_DEBUG_UPDATE_KEYS").is_none() {
            assert_eq!(trusted_keys(), EMBEDDED_KEYS);
        }
        assert_eq!(channel(None), Channel::Stable);
        assert_eq!(channel(Some("rc")), Channel::Rc);
        assert_eq!(channel(Some("beta")), Channel::Stable);
        assert_eq!(version(), crate::VERSION);
    }
}
