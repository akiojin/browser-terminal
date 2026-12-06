fn main() {
    // The target triple, as a signed manifest names this build's artifact.
    println!("cargo:rustc-env=BT_BUILD_TARGET={}", std::env::var("TARGET").unwrap());
    println!("cargo:rerun-if-changed=build.rs");
}
