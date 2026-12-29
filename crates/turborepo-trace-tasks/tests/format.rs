#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};

use turborepo_trace_tasks::{
    Options, Task, TaskSet, discover,
    spec::{TaskId, TaskRef},
};

fn set() -> (PathBuf, TaskSet) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/tasks/format-deps")
        .canonicalize()
        .expect("fixture dir");
    let ws = common::workspace(&root);
    let set = discover(&ws, &Options::default());
    (root, set)
}

fn task<'a>(set: &'a TaskSet, id: &str) -> &'a Task {
    set.get(&id.parse::<TaskId>().unwrap())
        .unwrap_or_else(|| panic!("no task {id}"))
}

fn root_deps(set: &TaskSet, id: &str) -> Vec<(String, bool)> {
    task(set, id)
        .spec
        .task_deps
        .iter()
        .filter_map(|d| match &d.target {
            TaskRef::Package { package, name } if package == "." => {
                Some((name.clone(), d.in_place))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn the_root_format_script_depends_on_the_repository() {
    let (root, set) = set();
    for id in ["task:.#format:files", "task:.#fmt", "task:.#fmt:check"] {
        let t = task(&set, id);
        assert!(t.spec.uncertainties.is_empty(), "{id}: {:?}", t.spec);
        assert!(
            t.spec
                .memberships
                .iter()
                .any(|m| m.dir == root && m.pattern == "**"),
            "{id}: {:?}",
            t.spec.memberships
        );
    }
    assert!(
        task(&set, "task:.#format:files")
            .spec
            .outputs
            .iter()
            .all(|o| !o.links_producer())
    );
    assert!(task(&set, "task:.#fmt:check").spec.outputs.is_empty());
    assert_eq!(
        task(&set, "task:.#fmt:all")
            .spec
            .task_deps
            .iter()
            .map(|d| (&d.target, d.in_place))
            .collect::<Vec<_>>(),
        [(
            &TaskRef::Local {
                name: "format:files".into()
            },
            true
        )]
    );
}

#[test]
fn a_generator_does_not_depend_on_the_formatter_it_calls() {
    let (_, set) = set();
    let relay = task(&set, "task:svc/relay#generate");
    assert!(
        relay.spec.outputs.iter().any(|o| o.links_producer()),
        "{:?}",
        relay.spec.outputs
    );
    assert_eq!(root_deps(&set, "task:svc/relay#generate"), []);
    assert_eq!(root_deps(&set, "task:svc/api#generate"), []);
}

#[test]
fn checks_linters_and_tasks_without_outputs_keep_the_dependency() {
    let (_, set) = set();
    assert_eq!(
        root_deps(&set, "task:svc/chk#generate"),
        [("fmt:check".to_owned(), false)]
    );
    assert_eq!(
        root_deps(&set, "task:svc/chk#generate:fix"),
        [("lint:fix".to_owned(), false)]
    );
    assert_eq!(
        root_deps(&set, "task:svc/chk#format"),
        [("format:files".to_owned(), true)]
    );
}
