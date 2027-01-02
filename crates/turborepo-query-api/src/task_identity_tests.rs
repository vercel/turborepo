use std::collections::{BTreeSet, HashSet};

use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence},
};
use turborepo_repository::package_graph::{PackageName, ROOT_PKG_NAME};

use super::QueryTaskId;

const DEFAULT_CASES: u32 = 96;
const EXTENDED_CASES: u32 = 512;

fn proptest_config(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

#[derive(Debug, Clone)]
enum PackageSpec {
    Root,
    Plain(String),
    Scoped { scope: String, name: String },
    Slash { prefix: String, name: String },
}

impl PackageSpec {
    fn wire_name(&self) -> String {
        match self {
            PackageSpec::Root => "//".to_string(),
            PackageSpec::Plain(name) => name.clone(),
            PackageSpec::Scoped { scope, name } => format!("@{scope}/{name}"),
            PackageSpec::Slash { prefix, name } => format!("{prefix}/{name}"),
        }
    }

    fn expected_package_name(&self) -> PackageName {
        match self {
            PackageSpec::Root => PackageName::Root,
            _ => PackageName::Other(self.wire_name()),
        }
    }
}

fn token_strategy(alphabet: &'static [char], min: usize, max: usize) -> BoxedStrategy<String> {
    proptest::collection::vec(proptest::sample::select(alphabet), min..=max)
        .prop_map(|chars| chars.into_iter().collect())
        .boxed()
}

fn package_spec_strategy() -> BoxedStrategy<PackageSpec> {
    const IDENT_CHARS: &[char] = &['a', 'b', 'c', 'x', '0', '1', '-', '_', '.'];
    let plain = token_strategy(IDENT_CHARS, 1, 8).prop_map(PackageSpec::Plain);
    let scoped = (
        token_strategy(IDENT_CHARS, 1, 6),
        token_strategy(IDENT_CHARS, 1, 6),
    )
        .prop_map(|(scope, name)| PackageSpec::Scoped { scope, name });
    let slash = (
        token_strategy(IDENT_CHARS, 1, 6),
        token_strategy(IDENT_CHARS, 1, 6),
    )
        .prop_map(|(prefix, name)| PackageSpec::Slash { prefix, name });

    prop_oneof![
        1 => Just(PackageSpec::Root),
        3 => plain,
        3 => scoped,
        2 => slash,
    ]
    .boxed()
}

fn task_suffix_strategy() -> BoxedStrategy<String> {
    const TASK_CHARS: &[char] = &['a', 'b', 'c', '0', '1', '-', '_', ':', '.', '/'];
    let plain = token_strategy(TASK_CHARS, 1, 10);
    prop_oneof![
        5 => plain.clone(),
        2 => (plain.clone(), plain).prop_map(|(head, tail)| format!("{head}#{tail}")),
        1 => Just(String::new()),
    ]
    .boxed()
}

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
        assert_eq!(
            serde_json::json!({ "fullName": from_strs.full_name() }),
            serde_json::json!({ "fullName": expected_full_name })
        );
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
    hashed.insert(split_left.clone());
    hashed.insert(split_right.clone());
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
        vec!["//#lint", "@scope/web#build", "web#build", "web#test",]
    );
}

fn assert_query_task_id_case(pkg_spec: &PackageSpec, task: &str) {
    let pkg = pkg_spec.wire_name();
    let expected_pkg = pkg_spec.expected_package_name();
    let expected_full_name = format!("{pkg}#{task}");

    let id = QueryTaskId::new(expected_pkg.as_str(), task);
    assert_eq!(id.package, pkg);
    assert_eq!(id.task, task);
    assert_eq!(PackageName::from(id.package.as_str()), expected_pkg);
    assert_eq!(id.full_name(), expected_full_name);
    assert_eq!(id.to_string(), expected_full_name);

    let (wire_pkg, wire_task) = id
        .full_name()
        .split_once('#')
        .map(|(p, t)| (p.to_string(), t.to_string()))
        .expect("full_name contains task delimiter");
    assert_eq!(wire_pkg, pkg);
    assert_eq!(wire_task, task);

    let mut hashed = HashSet::new();
    hashed.insert(id.clone());
    assert!(hashed.contains(&QueryTaskId::new(pkg.as_str(), task)));
}

#[test]
fn proptest_query_task_id_full_name_matches_supported_package_grammar() {
    proptest!(
        proptest_config(DEFAULT_CASES),
        |(
            pkg in package_spec_strategy(),
            task in task_suffix_strategy(),
        )| {
            assert_query_task_id_case(&pkg, &task);
        }
    );
}

#[test]
#[ignore = "extended proptest exploration for QueryTaskId fullName serialization"]
fn extended_query_task_id_full_name_exploration() {
    proptest!(
        proptest_config(EXTENDED_CASES),
        |(
            pkg in package_spec_strategy(),
            task in task_suffix_strategy(),
        )| {
            assert_query_task_id_case(&pkg, &task);
        }
    );
}
