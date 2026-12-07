//! `bt-release`: the release workflow's tool (RELEASE-DESIGN §5.5). It is
//! not shipped. It makes, signs and checks a release directory through the
//! product's own manifest code (`browser_terminal::update::publish`).
//!
//! ```text
//! bt-release keygen <private-key-file>
//! bt-release public-key                      (key in BT_RELEASE_SIGNING_KEY)
//! bt-release manifest <dir> <version> <commit>
//! bt-release sign <dir> <version>            (key in BT_RELEASE_SIGNING_KEY)
//! bt-release verify <dir> <version> [--commit <commit>] [--key <hex>]...
//! bt-release embedded-keys
//! ```
//!
//! The private key is never an argument (arguments show in process lists
//! and logs) and is never printed: `sign` and `public-key` take it from
//! the environment, `keygen` writes it to a file it creates.

use std::io::Write;
use std::path::Path;

use browser_terminal::update::build::EMBEDDED_KEYS;
use browser_terminal::update::manifest::{hex, key_id};
use browser_terminal::update::publish;
use browser_terminal::update::version::Version;

const KEY_ENV: &str = "BT_RELEASE_SIGNING_KEY";

fn version(text: &str) -> Result<Version, String> {
    Version::parse(text).ok_or_else(|| format!("{text:?} is not a version (X.Y.Z or X.Y.Z-rc.N, no leading v)"))
}

fn key_from_env() -> Result<ed25519_dalek::SigningKey, String> {
    let text = std::env::var(KEY_ENV).ok().filter(|k| !k.trim().is_empty()).ok_or_else(|| format!("{KEY_ENV} is not set"))?;
    publish::signing_key(&text)
}

fn describe(public: &[u8; 32]) -> String {
    format!("public key {}  (key id {})", hex(public), key_id(public))
}

fn keygen(file: &str) -> Result<Vec<String>, String> {
    use base64::Engine;
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| format!("no randomness from the system: {e}"))?;
    let key = ed25519_dalek::SigningKey::from_bytes(&seed);
    // Created new: an existing file is never overwritten.
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(file).map_err(|e| format!("{file}: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        out.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("{file}: {e}"))?;
    }
    writeln!(out, "{}", base64::engine::general_purpose::STANDARD.encode(seed)).map_err(|e| format!("{file}: {e}"))?;
    Ok(vec![
        format!("the private key is in {file} (keep it out of the repository)"),
        describe(&key.verifying_key().to_bytes()),
    ])
}

fn run(args: &[String]) -> Result<Vec<String>, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["keygen", file] => keygen(file),
        ["public-key"] => Ok(vec![describe(&key_from_env()?.verifying_key().to_bytes())]),
        ["embedded-keys"] => Ok(EMBEDDED_KEYS.iter().map(describe).collect()),
        ["manifest", dir, v, commit] => {
            let name = publish::write_manifest(Path::new(dir), &version(v)?, commit)?;
            Ok(vec![format!("wrote {name}")])
        }
        ["sign", dir, v] => {
            let key = key_from_env()?;
            let public = key.verifying_key().to_bytes();
            publish::sign(Path::new(dir), &version(v)?, &[key])?;
            Ok(vec![format!("signed with key id {}", key_id(&public))])
        }
        ["verify", dir, v, rest @ ..] => {
            let mut commit = None;
            let mut keys = Vec::new();
            let mut it = rest.iter();
            while let Some(flag) = it.next() {
                let value = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
                match *flag {
                    "--commit" => commit = Some(*value),
                    "--key" => keys.push(publish::public_key(value)?),
                    other => return Err(format!("unknown argument: {other}")),
                }
            }
            // With no --key, the keys are the ones built into the product:
            // what passes here is what an installed product will accept.
            let embedded = keys.is_empty();
            if embedded {
                keys = EMBEDDED_KEYS.to_vec();
            }
            let verified = publish::verify(Path::new(dir), &version(v)?, commit, &keys)?;
            let mut lines = vec![format!(
                "{} verifies with {} ({})",
                verified.version,
                if embedded { "the embedded keys" } else { "the given keys" },
                verified.targets.join(", ")
            )];
            lines.extend(verified.files);
            Ok(lines)
        }
        _ => Err("usage: bt-release keygen <file> | public-key | embedded-keys | manifest <dir> <version> <commit> | sign <dir> <version> | verify <dir> <version> [--commit <commit>] [--key <hex>]...".into()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
        }
        Err(why) => {
            eprintln!("bt-release: {why}");
            std::process::exit(1);
        }
    }
}
