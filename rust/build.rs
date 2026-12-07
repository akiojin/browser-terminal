//! What a build is told about itself (RELEASE-DESIGN §4).
//!
//! - `BT_VERSION`: the version the product reports. `Cargo.toml`'s
//!   `version` is the base (`X.Y.Z`); a release candidate's build is given
//!   its whole version in `BT_RELEASE_VERSION` (`X.Y.Z-rc.N`), because
//!   writing it into `Cargo.toml` would disagree with `Cargo.lock` under
//!   `--locked`. A `BT_RELEASE_VERSION` of another base stops the build.
//! - `BT_BUILD_COMMIT`: the commit it was built from (`unknown` when not
//!   told).
//! - `BT_BUILD_TARGET`: the target triple, as a signed manifest names this
//!   build's artifact.

fn main() {
    let base = std::env::var("CARGO_PKG_VERSION").unwrap();
    let version = match std::env::var("BT_RELEASE_VERSION") {
        Ok(given) if !given.is_empty() => {
            let rc_of_base = given
                .strip_prefix(&base)
                .and_then(|rest| rest.strip_prefix("-rc."))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && (n == "0" || !n.starts_with('0')));
            if given != base && !rc_of_base {
                panic!("BT_RELEASE_VERSION is {given:?}, but Cargo.toml's version is {base}: it must be {base} or {base}-rc.N");
            }
            given
        }
        _ => base,
    };
    let commit = std::env::var("BT_BUILD_COMMIT").ok().filter(|c| !c.is_empty()).unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=BT_VERSION={version}");
    println!("cargo:rustc-env=BT_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=BT_BUILD_TARGET={}", std::env::var("TARGET").unwrap());
    println!("cargo:rerun-if-env-changed=BT_RELEASE_VERSION");
    println!("cargo:rerun-if-env-changed=BT_BUILD_COMMIT");
    println!("cargo:rerun-if-changed=build.rs");
}
