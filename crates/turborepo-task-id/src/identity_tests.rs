use std::{
    collections::{BTreeSet, HashSet},
    sync::atomic::{AtomicUsize, Ordering},
};

use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence},
};
use schemars::schema_for;
use test_case::test_case;

use crate::{PackageName, TASK_DELIMITER, TaskId, TaskName};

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

fn task_name_no_hash_strategy() -> BoxedStrategy<String> {
    const TASK_CHARS: &[char] = &['a', 'b', 'c', '0', '1', '-', '_', ':', '.', '/'];
    token_strategy(TASK_CHARS, 1, 10)
}

fn task_suffix_strategy() -> BoxedStrategy<String> {
    prop_oneof![
        5 => task_name_no_hash_strategy(),
        2 => (task_name_no_hash_strategy(), task_name_no_hash_strategy())
            .prop_map(|(head, tail)| format!("{head}#{tail}")),
        1 => Just(String::new()),
    ]
    .boxed()
}

fn invalid_task_id_strategy() -> BoxedStrategy<String> {
    const NON_HASH_CHARS: &[char] = &['a', 'b', '/', '@', '-', '_', ':', '.', '0'];
    let no_hash = token_strategy(NON_HASH_CHARS, 0, 12);
    let empty_workspace = prop_oneof![
        2 => task_name_no_hash_strategy().prop_map(|task| format!("#{task}")),
        1 => Just("#".to_string()),
        1 => task_name_no_hash_strategy().prop_map(|task| format!("##{task}")),
    ];
    prop_oneof![
        2 => no_hash,
        2 => empty_workspace,
    ]
    .boxed()
}

#[test]
fn task_delimiter_wire_literal_is_hash() {
    assert_eq!(TASK_DELIMITER, "#");
}

#[test_case("foo#build", "foo", "build", PackageName::Other("foo".to_string()) ; "plain package task")]
#[test_case("//#root", "//", "root", PackageName::Root ; "root task")]
#[test_case("@scope/foo#build", "@scope/foo", "build", PackageName::Other("@scope/foo".to_string()) ; "scoped package task")]
#[test_case("@scope/foo#build:prod", "@scope/foo", "build:prod", PackageName::Other("@scope/foo".to_string()) ; "scoped package colon task")]
#[test_case("example.com/api#test", "example.com/api", "test", PackageName::Other("example.com/api".to_string()) ; "slash package task")]
#[test_case("///#build", "///", "build", PackageName::Other("///".to_string()) ; "non-root triple slash package")]
#[test_case("//app#build", "//app", "build", PackageName::Other("//app".to_string()) ; "non-root double slash prefixed package")]
#[test_case("pkg#a#b", "pkg", "a#b", PackageName::Other("pkg".to_string()) ; "splits on first delimiter")]
#[test_case("pkg#", "pkg", "", PackageName::Other("pkg".to_string()) ; "empty task after delimiter")]
#[test_case("//#", "//", "", PackageName::Root ; "root with empty task after delimiter")]
fn task_id_parse_display_and_json_match_independent_literals(
    input: &str,
    expected_package: &str,
    expected_task: &str,
    expected_workspace: PackageName,
) {
    let parsed = TaskId::try_from(input).unwrap();
    assert_eq!(parsed.package(), expected_package);
    assert_eq!(parsed.task(), expected_task);
    assert_eq!(parsed.to_workspace_name(), expected_workspace);
    assert_eq!(parsed.to_string(), input);
    assert_eq!(String::from(parsed.clone()), input);
    assert_eq!(
        serde_json::to_string(&parsed).unwrap(),
        serde_json::to_string(input).unwrap()
    );

    let owned = parsed.clone().into_owned();
    assert_eq!(owned.as_borrowed(), parsed);
    assert_eq!(owned.to_string(), input);
    assert_eq!(
        serde_json::to_string(&owned).unwrap(),
        serde_json::to_string(input).unwrap()
    );
}

#[test_case("", "No workspace found in task id ''" ; "empty input")]
#[test_case("build", "No workspace found in task id 'build'" ; "unqualified task")]
#[test_case("//", "No workspace found in task id '//'" ; "bare root package")]
#[test_case("@scope/foo", "No workspace found in task id '@scope/foo'" ; "bare scoped package")]
#[test_case("#build", "No workspace found in task id '#build'" ; "empty workspace before delimiter")]
#[test_case("#", "No workspace found in task id '#'" ; "bare delimiter")]
#[test_case("##build", "No workspace found in task id '##build'" ; "leading double delimiter")]
fn task_id_try_from_rejects_invalid_inputs_with_exact_error(input: &str, expected_error: &str) {
    let error = TaskId::try_from(input).unwrap_err();
    assert_eq!(error.to_string(), expected_error);
}

#[test_case("foo", "build", "foo", "build", "foo#build" ; "plain package and task")]
#[test_case("//", "root", "//", "root", "//#root" ; "root package and task")]
#[test_case("@scope/foo", "build:prod", "@scope/foo", "build:prod", "@scope/foo#build:prod" ; "scoped package and colon task")]
#[test_case("foo", "bar#build", "bar", "build", "bar#build" ; "package-qualified task overrides package")]
#[test_case("foo", "//#build", "//", "build", "//#build" ; "root-qualified task overrides package")]
#[test_case("foo", "@scope/bar#build", "@scope/bar", "build", "@scope/bar#build" ; "scoped-qualified task overrides package")]
#[test_case("foo", "bar#a#b", "bar", "a#b", "bar#a#b" ; "multi-hash task overrides at first delimiter")]
#[test_case("foo", "#build", "foo", "#build", "foo##build" ; "leading delimiter task does not override package")]
fn task_id_new_uses_independent_package_and_task_expectations(
    package_name: &str,
    task_name: &str,
    expected_package: &str,
    expected_task: &str,
    expected_wire: &str,
) {
    let actual = TaskId::new(package_name, task_name);
    assert_eq!(actual.package(), expected_package);
    assert_eq!(actual.task(), expected_task);
    assert_eq!(actual.to_string(), expected_wire);
    assert_eq!(
        serde_json::to_string(&actual).unwrap(),
        serde_json::to_string(expected_wire).unwrap()
    );
}

#[test]
fn task_id_from_static_preserves_components_verbatim() {
    let cases = [
        ("//", "lint", "//#lint"),
        ("web", "build", "web#build"),
        ("@scope/web", "build:prod", "@scope/web#build:prod"),
        ("example.com/api", "test", "example.com/api#test"),
        ("web", "other#build", "web#other#build"),
    ];

    for (package, task, expected_wire) in cases {
        let id = TaskId::from_static(package.to_string(), task.to_string());
        assert_eq!(id.package(), package);
        assert_eq!(id.task(), task);
        assert_eq!(id.to_string(), expected_wire);
        assert_eq!(
            serde_json::to_string(&id).unwrap(),
            serde_json::to_string(expected_wire).unwrap()
        );
    }

    let split_left = TaskId::from_static("a".to_string(), "b#c".to_string());
    let split_right = TaskId::from_static("a#b".to_string(), "c".to_string());
    assert_eq!(split_left.to_string(), "a#b#c");
    assert_eq!(split_right.to_string(), "a#b#c");
    assert_ne!(split_left, split_right);

    let ordered: Vec<String> = BTreeSet::from([
        TaskId::try_from("web#test").unwrap(),
        TaskId::try_from("web#build").unwrap(),
        TaskId::try_from("@scope/web#build").unwrap(),
        TaskId::try_from("//#lint").unwrap(),
    ])
    .into_iter()
    .map(|id| id.to_string())
    .collect();
    assert_eq!(
        ordered,
        vec!["//#lint", "@scope/web#build", "web#build", "web#test"]
    );
}

#[test_case(PackageName::Root, "build", "//", "build", "//#build" ; "root workspace unscoped task")]
#[test_case(PackageName::Other("web".to_string()), "build", "web", "build", "web#build" ; "plain workspace unscoped task")]
#[test_case(PackageName::Other("@scope/web".to_string()), "build:prod", "@scope/web", "build:prod", "@scope/web#build:prod" ; "scoped workspace unscoped task")]
#[test_case(PackageName::Other("web".to_string()), "//#lint", "//", "lint", "//#lint" ; "root qualified task overrides workspace")]
#[test_case(PackageName::Root, "@scope/ui#build", "@scope/ui", "build", "@scope/ui#build" ; "scoped qualified task overrides root workspace")]
#[test_case(PackageName::Other("web".to_string()), "api#test", "api", "test", "api#test" ; "package qualified task overrides workspace")]
fn task_id_from_graph_matches_independent_literals(
    workspace: PackageName,
    task_name: &str,
    expected_package: &str,
    expected_task: &str,
    expected_wire: &str,
) {
    let parsed_name = TaskName::from(task_name);
    let id = TaskId::from_graph(&workspace, &parsed_name);
    assert_eq!(id.package(), expected_package);
    assert_eq!(id.task(), expected_task);
    assert_eq!(id.to_string(), expected_wire);
    assert_eq!(
        serde_json::to_string(&id).unwrap(),
        serde_json::to_string(expected_wire).unwrap()
    );
}

#[test_case("build", None, "build", false ; "global unscoped task")]
#[test_case("foo#build", Some("foo"), "build", true ; "plain workspace task")]
#[test_case("//#build", Some("//"), "build", true ; "root task")]
#[test_case("@scope/foo#build:prod", Some("@scope/foo"), "build:prod", true ; "scoped workspace task")]
#[test_case("example.com/api#test", Some("example.com/api"), "test", true ; "slash workspace task")]
#[test_case("#build", Some(""), "build", true ; "empty workspace compatibility literal")]
#[test_case("foo#a#b", Some("foo"), "a#b", true ; "splits on first delimiter")]
fn task_name_parse_display_and_json_match_independent_literals(
    input: &str,
    expected_package: Option<&str>,
    expected_task: &str,
    expected_is_package_task: bool,
) {
    let parsed = TaskName::from(input);
    assert_eq!(parsed.package(), expected_package);
    assert_eq!(parsed.task(), expected_task);
    assert_eq!(parsed.is_package_task(), expected_is_package_task);
    assert_eq!(parsed.to_string(), input);
    assert_eq!(String::from(parsed.clone()), input);

    match expected_package {
        Some(pkg) => {
            let task_id = parsed.task_id().expect("qualified TaskName yields TaskId");
            assert_eq!(task_id.package(), pkg);
            assert_eq!(task_id.task(), expected_task);
            assert_eq!(task_id.to_string(), input);
            assert!(parsed.in_workspace(pkg));
            assert!(!parsed.in_workspace("unrelated-workspace"));
        }
        None => {
            assert_eq!(parsed.task_id(), None);
            assert!(parsed.in_workspace("//"));
            assert!(parsed.in_workspace("web"));
            assert!(parsed.in_workspace("@scope/foo"));
        }
    }

    let expected_json = serde_json::to_string(input).unwrap();
    assert_eq!(serde_json::to_string(&parsed).unwrap(), expected_json);
    let deserialized: TaskName<'static> = serde_json::from_str(&expected_json).unwrap();
    assert_eq!(deserialized, parsed.clone().into_owned());
    assert_eq!(deserialized.to_string(), input);
    assert_eq!(TaskName::from(input.to_string()), deserialized);
}

#[test]
fn task_id_and_task_name_conversions_and_schema_are_stable() {
    let scoped = TaskId::try_from("@scope/web#build:prod").unwrap();
    assert_eq!(scoped.as_task_name().to_string(), "@scope/web#build:prod");
    assert_eq!(scoped.as_task_name().package(), Some("@scope/web"));
    assert_eq!(scoped.as_task_name().task(), "build:prod");

    let non_workspace = scoped.as_non_workspace_task_name();
    assert_eq!(non_workspace.package(), None);
    assert_eq!(non_workspace.task(), "build:prod");
    assert_eq!(non_workspace.to_string(), "build:prod");

    let from_id = TaskName::from(scoped.clone());
    assert_eq!(from_id.to_string(), "@scope/web#build:prod");
    assert_eq!(
        from_id.clone().into_non_workspace_task().to_string(),
        "build:prod"
    );
    assert_eq!(from_id.into_root_task().to_string(), "//#build:prod");

    let schema = schema_for!(TaskName<'static>);
    let schema_json = serde_json::to_value(&schema).unwrap();
    assert_eq!(schema_json["title"], "TaskName");
    assert_eq!(schema_json["type"], "string");
}

#[test]
fn task_name_resolve_packages_expands_selectors_and_preserves_unscoped_or_unknown() {
    let calls = AtomicUsize::new(0);
    let unscoped: Vec<String> = TaskName::from("build")
        .resolve_packages(&|_| {
            calls.fetch_add(1, Ordering::Relaxed);
            vec![PackageName::Root]
        })
        .map(|name| name.to_string())
        .collect();
    assert_eq!(unscoped, vec!["build"]);
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let expanded: Vec<String> = TaskName::from("@scope/*#build:prod")
        .resolve_packages(&|selector| {
            assert_eq!(selector, "@scope/*");
            vec![
                PackageName::Root,
                PackageName::Other("@scope/a".to_string()),
                PackageName::Other("@scope/b".to_string()),
            ]
        })
        .map(|name| name.to_string())
        .collect();
    assert_eq!(
        expanded,
        vec![
            "//#build:prod",
            "@scope/a#build:prod",
            "@scope/b#build:prod",
        ]
    );

    let preserved: Vec<String> = TaskName::from("@missing/pkg#test")
        .resolve_packages(&|_| Vec::new())
        .map(|name| name.to_string())
        .collect();
    assert_eq!(preserved, vec!["@missing/pkg#test"]);
}

fn assert_valid_identity_case(pkg_spec: &PackageSpec, other_pkg: &PackageSpec, task: &str) {
    let pkg = pkg_spec.wire_name();
    let expected_wire = format!("{pkg}#{task}");
    let expected_json = serde_json::to_string(&expected_wire).unwrap();

    let parsed_id = TaskId::try_from(expected_wire.as_str()).unwrap();
    assert_eq!(parsed_id.package(), pkg);
    assert_eq!(parsed_id.task(), task);
    assert_eq!(
        parsed_id.to_workspace_name(),
        pkg_spec.expected_package_name()
    );
    assert_eq!(parsed_id.to_string(), expected_wire);
    assert_eq!(String::from(parsed_id.clone()), expected_wire);
    assert_eq!(serde_json::to_string(&parsed_id).unwrap(), expected_json);

    let static_id = TaskId::from_static(pkg.clone(), task.to_string());
    assert_eq!(static_id, parsed_id);
    assert_eq!(static_id.to_string(), expected_wire);

    let other_pkg_name = other_pkg.wire_name();
    let overridden = TaskId::new(&other_pkg_name, &expected_wire);
    assert_eq!(overridden.package(), pkg);
    assert_eq!(overridden.task(), task);
    assert_eq!(overridden.to_string(), expected_wire);

    if !task.contains('#') {
        let constructed = TaskId::new(&pkg, task);
        assert_eq!(constructed, parsed_id);
        let from_graph =
            TaskId::from_graph(&pkg_spec.expected_package_name(), &TaskName::from(task));
        assert_eq!(from_graph, parsed_id);

        let unscoped_name = TaskName::from(task);
        assert_eq!(unscoped_name.package(), None);
        assert_eq!(unscoped_name.task(), task);
        assert!(!unscoped_name.is_package_task());
        assert_eq!(unscoped_name.task_id(), None);
        assert_eq!(unscoped_name.to_string(), task);
        let unscoped_json = serde_json::to_string(&unscoped_name).unwrap();
        assert_eq!(unscoped_json, serde_json::to_string(task).unwrap());
        let roundtripped_unscoped: TaskName<'static> =
            serde_json::from_str(&unscoped_json).unwrap();
        assert_eq!(roundtripped_unscoped, unscoped_name.into_owned());
    }

    let qualified_name = TaskName::from(expected_wire.as_str());
    assert_eq!(qualified_name.package(), Some(pkg.as_str()));
    assert_eq!(qualified_name.task(), task);
    assert!(qualified_name.is_package_task());
    assert_eq!(qualified_name.task_id(), Some(parsed_id.as_borrowed()));
    assert_eq!(qualified_name.to_string(), expected_wire);
    assert_eq!(
        serde_json::to_string(&qualified_name).unwrap(),
        expected_json
    );
    let roundtripped_qualified: TaskName<'static> = serde_json::from_str(&expected_json).unwrap();
    assert_eq!(roundtripped_qualified, qualified_name.clone().into_owned());
    assert_eq!(
        TaskId::from_graph(&other_pkg.expected_package_name(), &qualified_name),
        parsed_id
    );

    let mut set = HashSet::new();
    set.insert(parsed_id.clone().into_owned());
    assert!(set.contains(&static_id));

    let mut ordered = BTreeSet::new();
    ordered.insert(parsed_id.into_owned());
    ordered.insert(static_id);
    assert_eq!(ordered.len(), 1);
}

fn assert_invalid_task_id_case(input: &str) {
    let error = TaskId::try_from(input).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("No workspace found in task id '{input}'")
    );
}

#[test]
fn proptest_task_id_and_task_name_wire_contracts() {
    proptest!(
        proptest_config(DEFAULT_CASES),
        |(
            pkg in package_spec_strategy(),
            other_pkg in package_spec_strategy(),
            task in task_suffix_strategy(),
        )| {
            assert_valid_identity_case(&pkg, &other_pkg, &task);
        }
    );
}

#[test]
fn proptest_invalid_task_id_errors_preserve_input_spelling() {
    proptest!(
        proptest_config(DEFAULT_CASES),
        |(input in invalid_task_id_strategy())| {
            assert_invalid_task_id_case(&input);
        }
    );
}

#[test]
#[ignore = "extended proptest exploration for task-id grammar and errors"]
fn extended_task_id_grammar_exploration() {
    proptest!(
        proptest_config(EXTENDED_CASES),
        |(
            pkg in package_spec_strategy(),
            other_pkg in package_spec_strategy(),
            task in task_suffix_strategy(),
        )| {
            assert_valid_identity_case(&pkg, &other_pkg, &task);
        }
    );
    proptest!(
        proptest_config(EXTENDED_CASES),
        |(input in invalid_task_id_strategy())| {
            assert_invalid_task_id_case(&input);
        }
    );
}
