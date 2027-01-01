#![allow(clippy::unwrap_used, clippy::expect_used)]

use turborepo_trace_core::Tracer;
use turborepo_trace_lang_rust::RustLanguage;
use turborepo_trace_testkit::fixture_snapshot;

const BASIC: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../turborepo-trace-testkit/fixtures/rust/basic"
);
const REGISTRY: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../turborepo-trace-testkit/fixtures/rust/registry"
);

fn linux() -> turborepo_trace_core::TracerBuilder {
    Tracer::builder().target("x86_64-unknown-linux-gnu")
}

#[test]
fn basic_main() {
    fixture_snapshot!(
        "basic_main",
        linux().language(RustLanguage::new()),
        BASIC,
        &["app/src/main.rs"],
    );
}

#[test]
fn basic_util() {
    fixture_snapshot!(
        "basic_util",
        linux().language(RustLanguage::new()),
        BASIC,
        &["util/src/lib.rs"],
    );
}

#[test]
fn basic_integration_test() {
    fixture_snapshot!(
        "basic_integration_test",
        linux().language(RustLanguage::new()),
        BASIC,
        &["app/tests/integration.rs"],
    );
}

#[test]
fn registry_bin() {
    let home = std::path::Path::new(REGISTRY).join("cargo-home");
    fixture_snapshot!(
        "registry_bin",
        linux().language(RustLanguage::with_cargo_home(home)),
        REGISTRY,
        &["src/cli.rs"],
    );
}

fn xlang(cat: &str, entry: &str) {
    let dir = format!(
        "{}/../turborepo-trace-testkit/fixtures/rust/xlang/{cat}",
        env!("CARGO_MANIFEST_DIR")
    );
    let snap = format!("xlang_{cat}");
    fixture_snapshot!(
        snap.as_str(),
        linux().language(RustLanguage::new()),
        dir,
        &[entry],
    );
}

#[test]
fn xlang_assets() {
    xlang("assets", "src/main.rs");
}

#[test]
fn xlang_evaluator() {
    xlang("evaluator", "src/main.rs");
}

#[test]
fn xlang_discovery() {
    xlang("discovery", "src/main.rs");
}

#[test]
fn xlang_conditional() {
    xlang("conditional", "src/main.rs");
}

#[test]
fn xlang_loaders() {
    xlang("loaders", "src/main.rs");
}

#[test]
fn xlang_platform() {
    xlang("platform", "build.rs");
}
