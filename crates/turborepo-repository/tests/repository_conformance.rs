//! The repository conformance table, run against this crate's package manager
//! resolution.
//!
//! `packages/turbo-workspaces/__tests__/repository-conformance.test.ts` runs
//! the same table against the TypeScript packages. A row carries the answer
//! both sides are expected to give; where they answer differently today the row
//! names one of the table's `policies` and records both answers, so the
//! disagreement is visible instead of being absorbed by whichever side answers
//! first.
//!
//! The answer is the package manager's command (`npm`, `pnpm`, `yarn`, `bun`,
//! `vlt`, `nub`, `aube`), not the Rust-only variant: `pnpm9` and `berry` pick a
//! lockfile format here, and the TypeScript packages name one manager.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests
// do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_repository::{package_json::PackageJson, package_manager::JsPackageManager};

const TABLE: &str = include_str!("fixtures/repository-conformance/cases.json");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    policies: BTreeMap<String, String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Case {
    Agreement {
        name: String,
        files: BTreeMap<String, FileContents>,
        expected: Answer,
    },
    Divergence {
        name: String,
        files: BTreeMap<String, FileContents>,
        divergence: Divergence,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FileContents {
    /// A file written verbatim.
    Text(String),
    /// A JSON file, written pretty-printed.
    Json(serde_json::Value),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Divergence {
    rust: Answer,
    typescript: Answer,
    policy: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Answer {
    Npm,
    Pnpm,
    Yarn,
    Bun,
    Vlt,
    Nub,
    Aube,
    Unresolved,
}

impl Answer {
    fn of(package_manager: &JsPackageManager) -> Self {
        match package_manager.command() {
            "npm" => Answer::Npm,
            "pnpm" => Answer::Pnpm,
            "yarn" => Answer::Yarn,
            "bun" => Answer::Bun,
            "vlt" => Answer::Vlt,
            "nub" => Answer::Nub,
            "aube" => Answer::Aube,
            other => unreachable!("unknown package manager command {other}"),
        }
    }
}

impl Case {
    fn name(&self) -> &str {
        match self {
            Case::Agreement { name, .. } | Case::Divergence { name, .. } => name,
        }
    }

    fn files(&self) -> &BTreeMap<String, FileContents> {
        match self {
            Case::Agreement { files, .. } | Case::Divergence { files, .. } => files,
        }
    }

    fn rust_answer(&self) -> Answer {
        match self {
            Case::Agreement { expected, .. } => *expected,
            Case::Divergence { divergence, .. } => divergence.rust,
        }
    }
}

fn materialize(
    files: &BTreeMap<String, FileContents>,
) -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(directory.path()).unwrap();
    for (path, contents) in files {
        let components = path.split('/').collect::<Vec<_>>();
        let path = root.join_components(&components);
        if let Some(parent) = path.parent() {
            parent.create_dir_all().unwrap();
        }
        match contents {
            FileContents::Text(text) => path.create_with_contents(text).unwrap(),
            FileContents::Json(value) => path
                .create_with_contents(format!(
                    "{}\n",
                    serde_json::to_string_pretty(value).unwrap()
                ))
                .unwrap(),
        }
    }
    (directory, root)
}

fn resolve(root: &AbsoluteSystemPath) -> Answer {
    let Ok(package_json) = PackageJson::load(&root.join_component("package.json")) else {
        return Answer::Unresolved;
    };
    JsPackageManager::read_or_detect_package_manager(&package_json, root)
        .map_or(Answer::Unresolved, |manager| Answer::of(&manager))
}

#[test]
fn repository_conformance() {
    let table: Table = serde_json::from_str(TABLE).unwrap();
    check_table(&table);
    check_rows(&table);
}

/// A divergence is a claim: the two sides answer differently, for a reason the
/// table states once. Every policy has to explain at least one row, and every
/// row has to name a policy the table defines.
fn check_table(table: &Table) {
    let mut referenced = BTreeSet::new();
    for case in &table.cases {
        if let Case::Divergence {
            name, divergence, ..
        } = case
        {
            assert_ne!(
                divergence.rust, divergence.typescript,
                "{name} is listed as a divergence but both sides answer the same"
            );
            referenced.insert(divergence.policy.as_str());
        }
    }
    for policy in &referenced {
        assert!(
            table.policies.contains_key(*policy),
            "divergence names policy {policy}, which the table does not define"
        );
    }
    for policy in table.policies.keys() {
        assert!(
            referenced.contains(policy.as_str()),
            "policy {policy} explains no divergence"
        );
    }
}

fn check_rows(table: &Table) {
    let mut failures = Vec::new();
    for case in &table.cases {
        let (_directory, root) = materialize(case.files());
        let actual = resolve(&root);
        let expected = case.rust_answer();
        if actual != expected {
            failures.push(format!(
                "{}: expected {expected:?}, got {actual:?}",
                case.name()
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "{} of {} rows disagree:\n{}",
        failures.len(),
        table.cases.len(),
        failures.join("\n")
    );
}
