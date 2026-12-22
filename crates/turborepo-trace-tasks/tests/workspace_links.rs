// Test code: helpers outside `#[test]` functions unwrap and expect as the tests
// do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use turborepo_trace_core::DirCache;
use turborepo_trace_frameworks::fsx::with_fs;
use turborepo_trace_tasks::sources::Workspace;

fn discover(root: &std::path::Path) -> Workspace {
    let fs = Arc::new(DirCache::new());
    with_fs(&fs, || Workspace::discover(root))
}

fn write(root: &std::path::Path, rel: &str, contents: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, contents).unwrap();
}

fn workspace_root() -> (tempfile::TempDir, std::path::PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(&root, "package.json", r#"{"workspaces":["packages/*"]}"#);
    (t, root)
}

fn package(root: &std::path::Path, dir: &str, name: &str) {
    write(
        root,
        &format!("{dir}/package.json"),
        &format!(r#"{{"name":"{name}","version":"1.0.0"}}"#),
    );
}

#[test]
fn discover_keeps_a_real_workspace_when_a_link_reaches_it_first() {
    let (_t, root) = workspace_root();
    package(&root, "packages/app", "app");
    package(&root, "packages/shared", "shared");
    // `app` sorts before `shared`, so a depth-first walk enters this alias
    // before it reaches `packages/shared` by its real path.
    turborepo_trace_core::os::symlink(
        root.join("packages/shared"),
        root.join("packages/app/shared"),
    )
    .unwrap();

    let ws = discover(&root);
    assert!(ws.package("shared").is_some(), "{:?}", ws.packages);
}

#[test]
fn discover_keeps_a_workspace_whose_matching_path_is_an_alias() {
    let (_t, root) = workspace_root();
    package(&root, "packages/_shared/ui", "ui");
    // A nonmatching alias inside packages claims the target before the
    // workspace-matching alias `packages/ui`.
    turborepo_trace_core::os::symlink("ui", root.join("packages/_shared/alt")).unwrap();
    turborepo_trace_core::os::symlink("_shared/ui", root.join("packages/ui")).unwrap();

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(found.contains(&"packages/ui"), "{found:?}");
}

#[test]
fn discover_keeps_a_package_only_a_skipped_alias_names() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/_shared/**"]}"#,
    );
    package(&root, "packages/_shared/ui/nested", "nested");
    // Both aliases are at the same depth, and the excluded one sorts first, so
    // the walk enters the target through it and skips `packages/y/ui`.
    turborepo_trace_core::os::symlink("ui", root.join("packages/_shared/alt")).unwrap();
    std::fs::create_dir_all(root.join("packages/y")).unwrap();
    turborepo_trace_core::os::symlink("../_shared/ui", root.join("packages/y/ui")).unwrap();

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("nested").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_a_skipped_alias_reaches_through_a_link() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/_shared/**"]}"#,
    );
    package(&root, "actual/nested", "inner");
    std::fs::create_dir_all(root.join("packages/_shared/ui")).unwrap();
    // The excluded alias sorts first and is entered at the same depth as the
    // matching one, so the replay of `packages/y/ui` is what names `nested`.
    turborepo_trace_core::os::symlink("ui", root.join("packages/_shared/alt")).unwrap();
    std::fs::create_dir_all(root.join("packages/y")).unwrap();
    turborepo_trace_core::os::symlink("../_shared/ui", root.join("packages/y/ui")).unwrap();
    turborepo_trace_core::os::symlink(
        root.join("actual/nested"),
        root.join("packages/_shared/ui/nested"),
    )
    .unwrap();

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("inner").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_reached_through_deep_nested_links() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/_shared/**"]}"#,
    );
    package(&root, "actual/deep", "deep");
    std::fs::create_dir_all(root.join("actual/nested")).unwrap();
    turborepo_trace_core::os::symlink("../deep", root.join("actual/nested/link")).unwrap();
    std::fs::create_dir_all(root.join("packages/_shared/ui")).unwrap();
    turborepo_trace_core::os::symlink("ui", root.join("packages/_shared/alt")).unwrap();
    std::fs::create_dir_all(root.join("packages/y")).unwrap();
    turborepo_trace_core::os::symlink("../_shared/ui", root.join("packages/y/ui")).unwrap();
    turborepo_trace_core::os::symlink(
        root.join("actual/nested"),
        root.join("packages/_shared/ui/nested"),
    )
    .unwrap();

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("deep").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_whose_only_matching_alias_is_replayed() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**","!packages/b/**","!packages/c/**"]}"#,
    );
    package(&root, "actual/pkg", "pkg");
    std::fs::create_dir_all(root.join("shared")).unwrap();
    turborepo_trace_core::os::symlink("../actual", root.join("shared/nested")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b", "c", "d"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("pkg").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_behind_a_second_sibling_replay_link() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**","!packages/b/first/**"]}"#,
    );
    package(&root, "actual/pkg", "sibling");
    std::fs::create_dir_all(root.join("shared")).unwrap();
    for sibling in ["first", "second"] {
        turborepo_trace_core::os::symlink("../actual", root.join("shared").join(sibling)).unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("sibling").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_behind_a_second_nested_replay_link() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**","!packages/b/**","!packages/c/**"]}"#,
    );
    package(&root, "deep/pkg", "deep-pkg");
    std::fs::create_dir_all(root.join("shared")).unwrap();
    turborepo_trace_core::os::symlink("../actual", root.join("shared/nested")).unwrap();
    std::fs::create_dir_all(root.join("actual")).unwrap();
    turborepo_trace_core::os::symlink("../deep", root.join("actual/next")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b", "c", "d"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("deep-pkg").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_behind_a_second_nested_sibling_link() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**","!packages/b/nested/first/**"]}"#,
    );
    package(&root, "deep/pkg", "deep-sibling");
    std::fs::create_dir_all(root.join("shared")).unwrap();
    turborepo_trace_core::os::symlink("../actual", root.join("shared/nested")).unwrap();
    std::fs::create_dir_all(root.join("actual")).unwrap();
    for sibling in ["first", "second"] {
        turborepo_trace_core::os::symlink("../deep", root.join("actual").join(sibling)).unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("deep-sibling").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_behind_many_excluded_aliases() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let mut patterns = vec!["packages/**".to_string()];
    patterns.extend((0..68).map(|i| format!("!packages/a{i}/**")));
    write(
        &root,
        "package.json",
        &serde_json::to_string(&serde_json::json!({ "workspaces": patterns })).unwrap(),
    );
    package(&root, "actual/pkg", "many-alias");
    std::fs::create_dir_all(root.join("shared")).unwrap();
    turborepo_trace_core::os::symlink("../actual", root.join("shared/nested")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for i in 0..70 {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/a{i}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("many-alias").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_after_empty_sibling_aliases() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**"]}"#,
    );
    package(&root, "actual/pkg", "after-siblings");
    std::fs::create_dir_all(root.join("empty")).unwrap();
    std::fs::create_dir_all(root.join("shared")).unwrap();
    for alias in ["a", "b", "c"] {
        turborepo_trace_core::os::symlink("../empty", root.join("shared").join(alias)).unwrap();
    }
    turborepo_trace_core::os::symlink("../actual", root.join("shared/z")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("after-siblings").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_after_a_five_link_chain() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**"]}"#,
    );
    package(&root, "d5/pkg", "deep-chain");
    for i in 0..=5 {
        std::fs::create_dir_all(root.join(format!("d{i}"))).unwrap();
    }
    for i in 0..5 {
        turborepo_trace_core::os::symlink(
            format!("../d{}", i + 1),
            root.join(format!("d{i}/next")),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../d0", root.join(format!("packages/{alias}"))).unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("deep-chain").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_after_eight_empty_sibling_aliases() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**"]}"#,
    );
    package(&root, "actual/pkg", "after-eight-siblings");
    std::fs::create_dir_all(root.join("empty")).unwrap();
    std::fs::create_dir_all(root.join("shared")).unwrap();
    for i in 0..8 {
        turborepo_trace_core::os::symlink("../empty", root.join(format!("shared/a{i}"))).unwrap();
    }
    turborepo_trace_core::os::symlink("../actual", root.join("shared/z")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("after-eight-siblings").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_after_an_ordinary_descendant_directory() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**"]}"#,
    );
    package(&root, "actual/pkg", "ordinary-descendant");
    std::fs::create_dir_all(root.join("empty")).unwrap();
    write(
        &root,
        "shared/sub/package.json",
        r#"{"name":"shared","version":"1.0.0"}"#,
    );
    turborepo_trace_core::os::symlink("../../empty", root.join("shared/sub/a")).unwrap();
    turborepo_trace_core::os::symlink("../../actual", root.join("shared/sub/z")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("ordinary-descendant").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_on_a_second_sibling_chain() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**","!packages/b/first/**","!packages/b/second/**"]}"#,
    );
    package(&root, "d5/pkg", "second-sibling-chain");
    for i in 0..=5 {
        std::fs::create_dir_all(root.join(format!("d{i}"))).unwrap();
    }
    for i in 0..5 {
        turborepo_trace_core::os::symlink(
            format!("../d{}", i + 1),
            root.join(format!("d{i}/next")),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("shared")).unwrap();
    for sibling in ["first", "second", "third"] {
        turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("second-sibling-chain").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_a_replay_branches_twice_to_reach() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**"]}"#,
    );
    package(&root, "actual/pkg", "two-branches");
    std::fs::create_dir_all(root.join("empty")).unwrap();
    std::fs::create_dir_all(root.join("shared")).unwrap();
    std::fs::create_dir_all(root.join("mid")).unwrap();
    turborepo_trace_core::os::symlink("../empty", root.join("shared/first")).unwrap();
    turborepo_trace_core::os::symlink("../mid", root.join("shared/second")).unwrap();
    turborepo_trace_core::os::symlink("../empty", root.join("mid/first")).unwrap();
    turborepo_trace_core::os::symlink("../actual", root.join("mid/second")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("two-branches").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_a_package_a_replay_branches_three_times_to_reach() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**"]}"#,
    );
    package(&root, "actual/pkg", "three-branches");
    for d in ["empty", "shared", "mid", "deeper"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    turborepo_trace_core::os::symlink("../empty", root.join("shared/first")).unwrap();
    turborepo_trace_core::os::symlink("../mid", root.join("shared/second")).unwrap();
    turborepo_trace_core::os::symlink("../empty", root.join("mid/first")).unwrap();
    turborepo_trace_core::os::symlink("../deeper", root.join("mid/second")).unwrap();
    turborepo_trace_core::os::symlink("../empty", root.join("deeper/first")).unwrap();
    turborepo_trace_core::os::symlink("../actual", root.join("deeper/second")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("three-branches").is_some(), "{found:?}");
}

#[test]
fn discover_fallback_does_not_admit_an_excluded_package_shadowing_a_workspace() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/*","!packages/aaa-fixture"]}"#,
    );
    package(&root, "packages/aaa-fixture", "shared");
    package(&root, "packages/shared", "shared");
    let mut deep = root.join("packages/app");
    for _ in 0..70 {
        deep = deep.join("d");
    }
    std::fs::create_dir_all(&deep).unwrap();

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert_eq!(
        ws.package("shared").map(|p| p.rel.as_str()),
        Some("packages/shared"),
        "{found:?}"
    );
}

#[test]
fn discover_recovers_an_alias_only_package_after_seven_excluded_routes() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let mut patterns = vec!["packages/**".to_string(), "!packages/a/**".to_string()];
    patterns.extend((0..6).map(|i| format!("!packages/b/a{i}/**")));
    write(
        &root,
        "package.json",
        &serde_json::to_string(&serde_json::json!({ "workspaces": patterns })).unwrap(),
    );
    for d in ["shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    write(
        &root,
        "d5/package.json",
        r#"{"name":"seven-alias","version":"1.0.0"}"#,
    );
    for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
        turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
    }
    for i in 0..5 {
        turborepo_trace_core::os::symlink(
            format!("../d{}", i + 1),
            root.join(format!("d{i}/next")),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("seven-alias").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_an_include_only_alias_package() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/[b]/third/**"]}"#,
    );
    for d in ["shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    write(
        &root,
        "d5/package.json",
        r#"{"name":"include-only-alias","version":"1.0.0"}"#,
    );
    for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
        turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
    }
    for i in 0..5 {
        turborepo_trace_core::os::symlink(
            format!("../d{}", i + 1),
            root.join(format!("d{i}/next")),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("include-only-alias").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_an_accepted_alias_past_partially_excluded_routes() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**/next/**"]}"#,
    );
    for d in ["shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    write(
        &root,
        "d5/package.json",
        r#"{"name":"partial-exclude-alias","version":"1.0.0"}"#,
    );
    for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
        turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
    }
    for i in 0..5 {
        turborepo_trace_core::os::symlink(
            format!("../d{}", i + 1),
            root.join(format!("d{i}/next")),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("partial-exclude-alias").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_accepted_alias_past_wildcard_partial_exclusion() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/[a]/**/next/**"]}"#,
    );
    for d in ["shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    write(
        &root,
        "d5/package.json",
        r#"{"name":"wildcard-exclude-alias","version":"1.0.0"}"#,
    );
    for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
        turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
    }
    for i in 0..5 {
        turborepo_trace_core::os::symlink(
            format!("../d{}", i + 1),
            root.join(format!("d{i}/next")),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("wildcard-exclude-alias").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_alias_package_with_brace_workspace_alternatives() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/{a/third/**/missing,b/third/**}"]}"#,
    );
    for d in ["shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    write(
        &root,
        "d5/package.json",
        r#"{"name":"brace-workspace-alias","version":"1.0.0"}"#,
    );
    for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
        turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
    }
    for i in 0..5 {
        turborepo_trace_core::os::symlink(
            format!("../d{}", i + 1),
            root.join(format!("d{i}/next")),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("brace-workspace-alias").is_some(), "{found:?}");
}

/// Two workspace filter states can share a rank: a broad exclusion prefix
/// matches both aliases even though only one alias's package path is excluded
/// by the other pattern. Deduplication must key on the filter state, not just
/// the rank, so the accepted alias is still walked.
#[test]
fn discover_keeps_accepted_alias_when_filter_states_collide() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**","!packages/b/a[0-5]/next/next/next/next/next","!packages/**/unused/**"]}"#,
    );
    for d in ["shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    write(
        &root,
        "d5/package.json",
        r#"{"name":"filter-state-alias","version":"1.0.0"}"#,
    );
    for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
        turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
    }
    for i in 0..5 {
        turborepo_trace_core::os::symlink(
            format!("../d{}", i + 1),
            root.join(format!("d{i}/next")),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("filter-state-alias").is_some(), "{found:?}");
}

/// `**third` lets globstar consume a directory segment before the literal
/// `third`; recovery must match the full task glob instead of splitting it
/// into independent segments.
#[test]
fn discover_keeps_package_when_globstar_crosses_segments() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**third/**","!packages/a/**"]}"#,
    );
    for d in ["shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    write(
        &root,
        "d5/package.json",
        r#"{"name":"globstar-crossing","version":"1.0.0"}"#,
    );
    for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
        turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
    }
    for i in 0..5 {
        turborepo_trace_core::os::symlink(
            format!("../d{}", i + 1),
            root.join(format!("d{i}/next")),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("globstar-crossing").is_some(), "{found:?}");
}

/// `**/` in a workspace glob may only finish at a directory boundary:
/// `packages/**/third/**` rejects `packages/b/a0third` but accepts
/// `packages/b/third`. Recovery must not merge their states and skip the
/// truncated accepted route.
#[test]
fn discover_keeps_package_when_globstar_dir_boundary_is_preserved() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**/third/**","!packages/a/**"]}"#,
    );
    for d in ["shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    write(
        &root,
        "d5/package.json",
        r#"{"name":"globstar-boundary","version":"1.0.0"}"#,
    );
    for sibling in [
        "a0third", "a1third", "a2third", "a3third", "a4third", "a5third", "third",
    ] {
        turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
    }
    for i in 0..5 {
        turborepo_trace_core::os::symlink(
            format!("../d{}", i + 1),
            root.join(format!("d{i}/next")),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("globstar-boundary").is_some(), "{found:?}");
}

#[test]
fn discover_keeps_alias_package_past_deep_wildcard_exclusion() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    write(
        &root,
        "package.json",
        r#"{"workspaces":["packages/**","!packages/a/**","!packages/b/a[0-5]/next/next/next/next/next"]}"#,
    );
    for d in ["shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    write(
        &root,
        "d5/package.json",
        r#"{"name":"deep-wildcard-exclude","version":"1.0.0"}"#,
    );
    for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
        turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
    }
    for i in 0..5 {
        turborepo_trace_core::os::symlink(
            format!("../d{}", i + 1),
            root.join(format!("d{i}/next")),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("packages")).unwrap();
    for alias in ["a", "b"] {
        turborepo_trace_core::os::symlink("../shared", root.join(format!("packages/{alias}")))
            .unwrap();
    }

    let ws = discover(&root);
    let found: Vec<&str> = ws.packages.iter().map(|p| p.rel.as_str()).collect();
    assert!(ws.package("deep-wildcard-exclude").is_some(), "{found:?}");
}
