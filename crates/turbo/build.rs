#![allow(clippy::disallowed_methods)]

const STACK_SIZE: usize = 8 * 1024 * 1024;

fn main() {
    // Without this, Cargo reruns the script when any file in the package
    // changes, including tests, and relinks the turbo binary.
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").ok().as_deref() == Some("msvc") {
        println!("cargo:rustc-link-arg=/stack:{STACK_SIZE}");
    }
}
