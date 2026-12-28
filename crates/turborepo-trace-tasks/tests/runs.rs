#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};

use turborepo_trace_tasks::{
    Options, TaskSet, discover,
    sources::gha::def::{Defs, changed_jobs},
    spec::{TaskRef, TestRun},
};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/tasks/gha-runs")
        .canonicalize()
        .expect("fixture dir")
}

fn set() -> (PathBuf, TaskSet) {
    let root = fixture();
    let ws = common::workspace(&root);
    let set = discover(&ws, &Options::default());
    (root, set)
}

fn runs(set: &TaskSet, root: &Path, id: &str) -> Vec<String> {
    let t = set
        .get(&id.parse().unwrap())
        .unwrap_or_else(|| panic!("no task {id}"));
    t.spec
        .runs
        .iter()
        .map(|r| match r {
            TestRun::Tests { framework, dir } => {
                let d = dir.strip_prefix(root).unwrap_or(dir).display().to_string();
                format!("tests:{framework}:{}", if d.is_empty() { "." } else { &d })
            }
            TestRun::Task { target } => match target {
                TaskRef::Local { name } => format!("local#{name}"),
                TaskRef::Upstream { name } => format!("^{name}"),
                TaskRef::Package { package, name } => format!("{package}#{name}"),
                TaskRef::All { name } => format!("*#{name}"),
                TaskRef::Id { id } => id.to_string(),
            },
            TestRun::Unknown { .. } => "unknown".to_string(),
            TestRun::Computed { .. } => "computed".to_string(),
            TestRun::Service { target } => match target {
                TaskRef::Id { id } => format!("service:{id}"),
                other => format!("service:{other:?}"),
            },
        })
        .collect()
}

#[test]
fn package_scripts_run_their_tests() {
    let (root, set) = set();
    assert_eq!(
        runs(&set, &root, "task:packages/a#test"),
        ["tests:jest:packages/a"]
    );
    assert_eq!(
        runs(&set, &root, "task:tools/e2e#test"),
        ["tests:jest:tools/e2e"]
    );
    assert!(runs(&set, &root, "task:packages/a#typecheck").is_empty());
    assert!(runs(&set, &root, "task:.#check-format").is_empty());
}

#[test]
fn jobs_run_what_their_steps_start() {
    let (root, set) = set();
    let q = "gha:.github/workflows/review.yml";
    assert_eq!(runs(&set, &root, &format!("{q}#e2e")), ["@acme/e2e#test"]);
    assert_eq!(
        runs(&set, &root, &format!("{q}#lint")),
        ["local#check-format"]
    );
    assert_eq!(
        runs(&set, &root, &format!("{q}#test-packages")),
        ["gha:.github/workflows/batch.yml#run"]
    );
    assert!(runs(&set, &root, &format!("{q}#summary")).is_empty());
    assert!(runs(&set, &root, &format!("{q}#plan")).is_empty());
    let checks = runs(&set, &root, "gha:.github/workflows/batch.yml#run");
    for want in ["*#ci:verify", "*#test", "*#typecheck", "computed"] {
        assert!(checks.iter().any(|r| r == want), "{want} in {checks:?}");
    }
    assert!(!checks.iter().any(|r| r == "unknown"), "{checks:?}");
    let d = "gha:.github/workflows/deploy.yml";
    assert_eq!(runs(&set, &root, &format!("{d}#deploy")), ["@acme/a#build"]);
    assert!(runs(&set, &root, &format!("{d}#notify")).is_empty());
    assert_eq!(
        runs(&set, &root, "gha:.github/workflows/nightly.yml#smoke"),
        ["unknown"]
    );
    assert_eq!(
        runs(&set, &root, "gha:.github/workflows/scoring.yml#score"),
        ["computed"]
    );
}

fn definition(set: &TaskSet, root: &Path, id: &str) -> Vec<String> {
    set.get(&id.parse().unwrap())
        .unwrap_or_else(|| panic!("no task {id}"))
        .spec
        .definition
        .iter()
        .map(|p| p.strip_prefix(root).unwrap_or(p).display().to_string())
        .collect()
}

#[test]
fn definition_files_are_what_a_command_is_not_what_it_reads() {
    let (root, set) = set();
    assert_eq!(
        definition(&set, &root, "gha:.github/workflows/scoring.yml#score"),
        [".nvmrc", "scripts/scoring/index.mjs"]
    );
    assert_eq!(
        definition(&set, &root, "gha:.github/workflows/deploy.yml#deploy"),
        [".github/scripts/deploy.sh", ".nvmrc"]
    );
    assert_eq!(
        definition(&set, &root, "task:packages/b#test"),
        ["packages/b/jest.ci.config.js"]
    );
    assert_eq!(
        definition(&set, &root, "task:packages/a#test"),
        ["packages/a/jest.config.js"]
    );
    assert!(definition(&set, &root, "task:packages/a#typecheck").is_empty());
}

#[test]
fn definitions_follow_local_actions() {
    let root = fixture();
    let read = |p: &str| std::fs::read_to_string(root.join(p)).ok();
    let mut defs = Defs::new(&read);
    let review = defs.workflow(".github/workflows/review.yml").unwrap();
    let files = |job: &str| -> Vec<&str> { review[job].files.iter().map(String::as_str).collect() };
    assert_eq!(
        files("e2e"),
        [
            ".github/actions/install/action.yml",
            ".github/actions/setup-node/action.yml",
            ".github/workflows/review.yml",
        ]
    );
    assert_eq!(files("plan"), [".github/workflows/review.yml"]);

    let nested = ".github/actions/setup-node/action.yml";
    let read_new = |p: &str| {
        let s = std::fs::read_to_string(root.join(p)).ok()?;
        Some(if p == nested {
            s.replace("actions/setup-node@v4", "actions/setup-node@v5")
        } else {
            s
        })
    };
    let mut new_defs = Defs::new(&read_new);
    let mut changed = Vec::new();
    for wf in ["review", "batch", "deploy", "nightly"] {
        let rel = format!(".github/workflows/{wf}.yml");
        let old = defs.workflow(&rel).unwrap();
        let new = new_defs.workflow(&rel).unwrap();
        for j in changed_jobs(Some(&old), &new) {
            changed.push(format!("{wf}#{j}"));
        }
    }
    assert_eq!(
        changed,
        [
            "review#e2e",
            "review#lint",
            "batch#run",
            "deploy#deploy",
            "nightly#smoke"
        ]
    );
}
