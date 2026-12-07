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
//! - `BT_EMBED_BT`, `BT_EMBED_BTW` (Windows targets): the files of the
//!   launcher's entry binaries, which the product carries inside itself —
//!   the product is its own installer (BT-007 FR-2), and an install needs
//!   the entries. They are built here, from this tree, for the same target
//!   and profile and with the same flags, into a directory of their own
//!   under `OUT_DIR`. `BT_LAUNCHERS_DIR` names a directory that holds them
//!   already and skips that build (a type check for a target this machine
//!   cannot link for).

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
    embed_launchers();
}

fn embed_launchers() {
    use std::path::PathBuf;
    let target = std::env::var("TARGET").unwrap();
    let entries: &[(&str, &str)] =
        if target.contains("windows") { &[("BT_EMBED_BT", "bt.exe"), ("BT_EMBED_BTW", "btw.exe")] } else { &[("BT_EMBED_BT", "bt")] };
    println!("cargo:rerun-if-env-changed=BT_LAUNCHERS_DIR");
    println!("cargo:rerun-if-env-changed=BT_LAUNCHER_BUILD_VERSION");
    let dir = match std::env::var_os("BT_LAUNCHERS_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            for watched in ["launcher/src", "launcher/Cargo.toml", "install/src", "install/Cargo.toml"] {
                println!("cargo:rerun-if-changed={watched}");
            }
            let release = std::env::var("PROFILE").as_deref() == Ok("release");
            let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("launchers");
            // A target directory of its own: the one this build runs in is
            // locked by the cargo that runs this script.
            let mut cargo = std::process::Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
            cargo
                .current_dir(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
                .args(["build", "--quiet", "-p", "bt-launcher", "--bin", "bt", "--bin", "btw", "--target", &target, "--target-dir"])
                .arg(&out);
            if release {
                cargo.arg("--release");
            }
            let built = cargo.output().expect("run cargo to build the launcher");
            if !built.status.success() {
                panic!("building the launcher for {target} failed:\n{}", String::from_utf8_lossy(&built.stderr));
            }
            out.join(&target).join(if release { "release" } else { "debug" })
        }
    };
    for (variable, file) in entries {
        let path = dir.join(file);
        if !path.is_file() {
            panic!("the launcher entry {} is not there", path.display());
        }
        println!("cargo:rustc-env={variable}={}", path.display());
    }
}
