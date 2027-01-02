#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use turborepo_trace_lockfile::{Lockfile, LockfileKind, Resolved, diff, parse};

fn pnpm(src: &str) -> Lockfile {
    parse(LockfileKind::Pnpm, src).unwrap_or_else(|e| panic!("{e}\n{src}"))
}

fn npm(src: &str) -> Lockfile {
    parse(LockfileKind::Npm, src).unwrap_or_else(|e| panic!("{e}\n{src}"))
}

fn yarn(src: &str) -> Lockfile {
    parse(LockfileKind::YarnClassic, src).unwrap_or_else(|e| panic!("{e}\n{src}"))
}

fn fixture(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/lockfile")
        .join(rel);
    std::fs::read_to_string(path).unwrap()
}

#[macro_use]
#[path = "../../turborepo-lockfiles/tests/support/diff_spec.rs"]
mod diff_spec;

lockfile_diff_spec! {
    api: turborepo_trace_lockfile,
    parse: { pnpm, npm, yarn },
    diff: diff,
}

#[test]
fn yarn_berry_resolution_preserving_edit_vs_real_dependency_bump() {
    let src = fixture("yarn/berry-v8/yarn.lock");
    let base = parse(LockfileKind::YarnBerry, &src).unwrap();

    let reformatted_src = format!("# noise comment\r\n\r\n{}", src.replace('\n', "\r\n"));
    assert_ne!(reformatted_src, src);
    let reformatted = parse(LockfileKind::YarnBerry, &reformatted_src).unwrap();
    assert_eq!(base, reformatted);
    assert!(diff(&base, &reformatted).is_empty());
    assert_eq!(
        base.importer_closure("packages/app", false),
        reformatted.importer_closure("packages/app", false)
    );

    let bumped_src = edit(
        &src,
        &[
            ("ms: \"npm:2.1.2\"", "ms: \"npm:2.1.4\""),
            ("\"ms@npm:2.1.2\":", "\"ms@npm:2.1.4\":"),
            ("  version: 2.1.2", "  version: 2.1.4"),
            (
                "  resolution: \"ms@npm:2.1.2\"",
                "  resolution: \"ms@npm:2.1.4\"",
            ),
            ("  checksum: 10c0/ms212", "  checksum: 10c0/ms214"),
        ],
    );
    let bumped = parse(LockfileKind::YarnBerry, &bumped_src).unwrap();
    let Some(Resolved::Package(ms)) = bumped.resolve_from_package("debug@npm:4.3.4", "ms") else {
        panic!("expected debug -> ms to resolve to a package");
    };
    assert_eq!(ms.id, "ms@npm:2.1.4");
    assert_eq!(ms.version, "2.1.4");
    assert_eq!(ms.integrity.as_deref(), Some("10c0/ms214"));

    let d = diff(&base, &bumped);
    let a = d.affected_packages();
    assert_eq!(set(&a.identity_changed), ["ms@npm:2.1.4"]);
    assert_eq!(set(&a.closure_changed), ["debug@npm:4.3.4", "ms@npm:2.1.4"]);
    assert_eq!(set(&a.removed_identities), ["ms@npm:2.1.2"]);
    assert_eq!(d.version_changes.len(), 1);
    assert_eq!(d.version_changes[0].name, "ms");
    assert_eq!(d.version_changes[0].removed, ["2.1.2"]);
    assert_eq!(d.version_changes[0].added, ["2.1.4"]);
    assert_eq!(d.importers.len(), 1, "only packages/app should be affected");
    let app = importer(&d, "packages/app");
    assert!(app.changed.is_empty());
    assert_eq!(app.affected, ["debug"]);
}

#[test]
fn bun_resolution_preserving_edit_vs_real_dependency_bump() {
    let src = fixture("bun/v1/bun.lock");
    let base = parse(LockfileKind::Bun, &src).unwrap();

    let reformatted_src = src.replace('\n', "\r\n").replace("  \"", "    \"");
    assert_ne!(reformatted_src, src);
    let reformatted = parse(LockfileKind::Bun, &reformatted_src).unwrap();
    assert_eq!(base, reformatted);
    assert!(diff(&base, &reformatted).is_empty());
    assert_eq!(
        base.importer_closure("packages/app", false),
        reformatted.importer_closure("packages/app", false)
    );

    let bumped_src = edit(
        &src,
        &[
            ("\"ms\": \"2.1.2\"", "\"ms\": \"2.1.4\""),
            (
                "\"debug/ms\": [\"ms@2.1.2\", \"\", {}, \"sha512-ms212==\"]",
                "\"debug/ms\": [\"ms@2.1.4\", \"\", {}, \"sha512-ms214==\"]",
            ),
        ],
    );
    let bumped = parse(LockfileKind::Bun, &bumped_src).unwrap();
    let Some(Resolved::Package(ms)) = bumped.resolve_from_package("debug", "ms") else {
        panic!("expected debug -> ms to resolve to a package");
    };
    assert_eq!(ms.id, "debug/ms");
    assert_eq!(ms.version, "2.1.4");
    assert_eq!(ms.integrity.as_deref(), Some("sha512-ms214=="));

    let d = diff(&base, &bumped);
    let a = d.affected_packages();
    assert_eq!(set(&a.identity_changed), ["debug/ms"]);
    assert_eq!(set(&a.closure_changed), ["debug", "debug/ms"]);
    assert_eq!(set(&a.removed_identities), ["debug/ms"]);
    assert_eq!(d.version_changes.len(), 1);
    assert_eq!(d.version_changes[0].name, "ms");
    assert_eq!(d.version_changes[0].removed, ["2.1.2"]);
    assert_eq!(d.version_changes[0].added, ["2.1.4"]);
    assert_eq!(d.importers.len(), 1, "only packages/app should be affected");
    let app = importer(&d, "packages/app");
    assert!(app.changed.is_empty());
    assert_eq!(app.affected, ["debug"]);
}
