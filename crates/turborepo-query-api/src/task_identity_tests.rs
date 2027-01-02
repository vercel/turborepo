use std::collections::{BTreeSet, HashSet};

use turborepo_repository::package_graph::{PackageName, ROOT_PKG_NAME};

use super::QueryTaskId;

#[test]
fn query_task_id_full_name_and_display_match_independent_wire_literals() {
    assert_eq!(ROOT_PKG_NAME, "//");

    let cases = [
        (PackageName::Root, "//", "root", "//#root"),
        (PackageName::Root, "//", "lint", "//#lint"),
        (
            PackageName::Other("foo".to_string()),
            "foo",
            "build",
            "foo#build",
        ),
        (
            PackageName::Other("@scope/foo".to_string()),
            "@scope/foo",
            "build",
            "@scope/foo#build",
        ),
        (
            PackageName::Other("@scope/foo".to_string()),
            "@scope/foo",
            "build:prod",
            "@scope/foo#build:prod",
        ),
        (
            PackageName::Other("example.com/api".to_string()),
            "example.com/api",
            "test",
            "example.com/api#test",
        ),
        (
            PackageName::Other("///".to_string()),
            "///",
            "build",
            "///#build",
        ),
        (
            PackageName::Other("//app".to_string()),
            "//app",
            "build",
            "//app#build",
        ),
        (
            PackageName::Other("pkg".to_string()),
            "pkg",
            "a#b",
            "pkg#a#b",
        ),
        (PackageName::Other("pkg".to_string()), "pkg", "", "pkg#"),
        (PackageName::Root, "//", "", "//#"),
    ];

    for (expected_pkg, package, task, expected_full_name) in cases {
        let from_strs = QueryTaskId::new(package, task);
        let from_pkg = QueryTaskId::new(expected_pkg.as_str(), task);

        assert_eq!(from_strs, from_pkg);
        assert_eq!(from_strs.package, package);
        assert_eq!(from_strs.task, task);
        assert_eq!(PackageName::from(from_strs.package.as_str()), expected_pkg);
        assert_eq!(from_strs.full_name(), expected_full_name);
        assert_eq!(from_strs.to_string(), expected_full_name);
    }
}

#[test]
fn query_task_id_preserves_structural_identity_for_collections_and_ordering() {
    let split_left = QueryTaskId::new("a", "b#c");
    let split_right = QueryTaskId::new("a#b", "c");
    assert_eq!(split_left.full_name(), "a#b#c");
    assert_eq!(split_right.full_name(), "a#b#c");
    assert_ne!(split_left, split_right);

    let mut hashed = HashSet::new();
    hashed.insert(split_left);
    hashed.insert(split_right);
    assert_eq!(hashed.len(), 2);

    let ordered: Vec<String> = BTreeSet::from([
        QueryTaskId::new("web", "test"),
        QueryTaskId::new("web", "build"),
        QueryTaskId::new("@scope/web", "build"),
        QueryTaskId::new("//", "lint"),
    ])
    .into_iter()
    .map(|id| id.full_name())
    .collect();
    assert_eq!(
        ordered,
        vec!["//#lint", "@scope/web#build", "web#build", "web#test"]
    );
}
