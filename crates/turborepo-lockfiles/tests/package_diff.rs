#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use turborepo_lockfiles::{
    BerryLockfile, JsLockfileKind, LockfileView, NpmLockfile, PnpmLockfile, Yarn1Lockfile,
    diff_views, parse_js, view,
};

fn pnpm(src: &str) -> LockfileView {
    let lock = PnpmLockfile::from_bytes(src.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{src}"));
    view(&lock).unwrap()
}

fn npm(src: &str) -> LockfileView {
    let lock = NpmLockfile::load(src.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{src}"));
    view(&lock).unwrap()
}

fn yarn(src: &str) -> LockfileView {
    let lock = Yarn1Lockfile::from_bytes(src.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{src}"));
    view(&lock).unwrap()
}

#[macro_use]
#[path = "support/diff_spec.rs"]
mod diff_spec;

lockfile_diff_spec! {
    api: turborepo_lockfiles,
    parse: { pnpm, npm, yarn },
    diff: diff_views,
}

#[test]
fn bun_file_dependency_keeps_its_resolution_out_of_the_version() {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../lockfile-tests/fixtures/bun-file-dep/bun.lock");
    let src = std::fs::read_to_string(&path).unwrap();
    let lock = turborepo_lockfiles::BunLockfile::from_bytes(src.as_bytes()).unwrap();
    let view = view(&lock).unwrap();
    let sdk = view
        .packages()
        .iter()
        .find(|p| p.name == "@api/sdk")
        .unwrap();
    assert_eq!(sdk.version, "");
    assert_eq!(sdk.resolution.as_deref(), Some("file:lib/sdk"));
    assert!(diff_views(&view, &view).is_empty());
}

#[test]
fn berry_sole_package_recovers_an_unlisted_resolution_range() {
    use turborepo_lockfiles::diff::ViewTarget;

    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../lockfile-tests/fixtures/berry-resolution-full/yarn.lock");
    let src = std::fs::read_to_string(&path).unwrap();
    let view_of = |src: &str| -> LockfileView {
        let lock = BerryLockfile::load(src.as_bytes(), None).unwrap();
        view(&lock).unwrap()
    };
    let old = view_of(&src);
    let is_odd = old.packages().iter().find(|p| p.name == "is-odd").unwrap();
    assert_eq!(
        is_odd
            .dependencies
            .iter()
            .find(|e| e.name == "is-number")
            .unwrap()
            .target,
        ViewTarget::Package("is-number@npm:7.0.0".into())
    );

    let changed = src.replace("checksum: 456ac6f8", "checksum: 556ac6f8");
    assert_ne!(changed, src);
    let new = view_of(&changed);
    let d = diff_views(&old, &new);
    assert!(
        d.affected_packages()
            .closure_changed
            .contains("is-odd@npm:3.0.1"),
        "{:?}",
        d.affected_packages()
    );
    assert_eq!(
        d.importers
            .iter()
            .find(|i| i.path == "apps/web")
            .unwrap()
            .affected,
        ["is-odd"]
    );
}

#[test]
fn berry_merged_descriptors_share_resolution() {
    let descriptor_count = 1_024;
    let key = (0..descriptor_count)
        .map(|i| format!("pkg@npm:^1.0.{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let long_ref = "x".repeat(64 * 1024);
    let resolution = format!("pkg@npm:1.0.0-{long_ref}");
    let src = format!(
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  dependencies:
    pkg: "npm:^1.0.0"
  languageName: unknown
  linkType: soft

"{key}":
  version: 1.0.0
  resolution: "{resolution}"
  languageName: node
  linkType: hard
"#
    );

    let core = parse_js(JsLockfileKind::YarnBerry, &src).unwrap();
    let view = view(&*core).unwrap();
    let shared: Vec<&Arc<str>> = view
        .descriptors()
        .values()
        .filter(|id| id.as_ref() == resolution.as_str())
        .collect();
    assert_eq!(shared.len(), descriptor_count);
    assert!(
        shared.iter().all(|id| Arc::ptr_eq(id, shared[0])),
        "merged descriptors must share one resolution allocation"
    );
}
