#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{
    fmt::Write,
    path::{Path, PathBuf},
};

use turborepo_trace_tasks::{
    Options, Task, TaskSet, discover, registry::Recognition, spec::EntryLang,
};

fn root(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/tasks/bins")
        .join(name)
        .canonicalize()
        .expect("fixture dir")
}

fn rel(s: String, root: &Path) -> String {
    s.replace(&format!("{}/", root.display()), "")
        .replace(&root.display().to_string(), ".")
}

fn dump(root: &Path, set: &TaskSet) -> String {
    let mut out = String::new();
    for t in set.tasks.iter().filter(|t| t.id.kind() == "task") {
        let v = serde_json::json!({
            "commands": t.commands.iter().map(|c| format!("{} [{}] {:?}", c.text, c.recognizer.unwrap_or("-"), c.recognition)).collect::<Vec<_>>(),
            "spec": t.spec,
        });
        writeln!(
            out,
            "## {}\n{}\n",
            t.id,
            rel(serde_json::to_string_pretty(&v).unwrap(), root)
        )
        .unwrap();
    }
    out
}

fn get<'a>(set: &'a TaskSet, id: &str) -> &'a Task {
    set.get(&id.parse().unwrap())
        .unwrap_or_else(|| panic!("{id}"))
}

fn has_entry(t: &Task, root: &Path, p: &str) -> bool {
    t.spec.entries.iter().any(|e| e.path == root.join(p))
}

fn has_membership_in(t: &Task, root: &Path, dir: &str) -> bool {
    t.spec.memberships.iter().any(|m| m.dir == root.join(dir))
}

#[test]
fn linked() {
    let root = root("linked");
    let ws = common::workspace(&root);
    let set = discover(&ws, &Options::default());
    insta::assert_snapshot!("linked", dump(&root, &set));

    let t = get(&set, "task:packages/app#codegen");
    assert_eq!(t.commands[0].recognizer, Some("bin"));
    assert_eq!(t.commands[0].recognition, Recognition::Full);
    assert!(has_entry(t, &root, "tools/gen/bin/gen-client.js"));
    assert!(
        t.spec
            .inputs
            .contains(&root.join("packages/app/schema.json"))
    );
    assert!(!has_membership_in(t, &root, "tools/gen"));
    assert!(!has_membership_in(t, &root, "packages/app"));
    for s in [
        "codegen:pnpm",
        "codegen:npx",
        "codegen:yarn",
        "codegen:explicit",
    ] {
        let t = get(&set, &format!("task:packages/app#{s}"));
        assert_eq!(t.commands[0].recognizer, Some("bin"), "{s}");
        assert!(has_entry(t, &root, "tools/gen/bin/gen-client.js"), "{s}");
    }
    let t = get(&set, "task:packages/app#test");
    assert_eq!(t.commands[0].recognizer, Some("bin-wrapper"));
    assert_eq!(t.commands[0].recognition, Recognition::Partial);
    assert!(
        t.spec
            .configs
            .contains(&root.join("packages/app/jest.unit.config.js"))
    );
    assert!(has_entry(t, &root, "tools/ci-runners/bin/jest-ci.js"));
    assert!(t.spec.toolchain.iter().any(|tc| tc.name == "jest"));
    let t = get(&set, "task:packages/app#test:vitest");
    assert!(t.spec.toolchain.iter().any(|tc| tc.name == "vitest"));
    assert!(
        t.spec
            .configs
            .contains(&root.join("packages/app/vitest.config.ts"))
    );
    let t = get(&set, "task:packages/app#build");
    assert_eq!(t.commands[0].recognizer, Some("bin-wrapper"));
    assert!(t.spec.toolchain.iter().any(|tc| tc.name == "typescript"));
    let t = get(&set, "task:packages/app#py");
    assert!(
        t.spec
            .entries
            .iter()
            .any(|e| e.path == root.join("tools/gen/bin/gen-py") && e.lang == EntryLang::Python)
    );
    let t = get(&set, "task:packages/app#tp");
    assert_eq!(t.commands[0].recognizer, Some("bin-package"));
    assert!(t.spec.toolchain.iter().any(|tc| tc.name == "tp-tool"));
    let t = get(&set, "task:packages/app#od");
    assert!(t.spec.toolchain.iter().any(|tc| tc.name == "other-dep"));
    let t = get(&set, "task:packages/app#cwd");
    assert_eq!(t.commands[0].recognition, Recognition::Partial);
    assert!(has_membership_in(t, &root, "packages/app"));
    let t = get(&set, "task:packages/app#test:vitest");
    assert_eq!(t.commands[0].recognizer, Some("bin-wrapper"));
    assert!(has_entry(t, &root, "tools/ci-runners/bin/vitest-ci.js"));
    let t = get(&set, "task:packages/app#typecheck");
    assert_eq!(t.commands[0].recognizer, Some("bin-package"));
    assert_eq!(t.commands[0].recognition, Recognition::Full);
    assert!(
        t.spec
            .configs
            .contains(&root.join("packages/app/tsconfig.build.json"))
    );
    assert!(
        t.spec
            .toolchain
            .iter()
            .any(|tc| tc.name == "@typescript/typescript6")
    );
    let t = get(&set, "task:packages/app#unknown");
    assert_eq!(t.commands[0].recognition, Recognition::Unknown);
    let t = get(&set, "task:packages/gosvc#lint");
    assert_eq!(t.commands[0].recognizer, Some("go-tool"));
    assert!(t.spec.toolchain.iter().any(|tc| tc.ecosystem == "go"
        && tc.name == "github.com/golangci/golangci-lint/v2/cmd/golangci-lint"));
}

#[test]
fn unlinked() {
    let root = root("unlinked");
    assert!(!root.join("node_modules").exists());
    let ws = common::workspace(&root);
    let set = discover(&ws, &Options::default());
    insta::assert_snapshot!("unlinked", dump(&root, &set));

    let t = get(&set, "task:packages/web#codegen");
    assert_eq!(t.commands[0].recognizer, Some("bin"));
    assert_eq!(t.commands[0].recognition, Recognition::Full);
    assert!(has_entry(t, &root, "tools/gen/bin/gen.js"));
    let t = get(&set, "task:packages/web#test");
    assert_eq!(t.commands[0].recognizer, Some("bin-wrapper"));
    assert!(
        t.spec
            .configs
            .contains(&root.join("packages/web/jest.unit.config.js"))
    );
    let t = get(&set, "task:packages/web#built");
    assert!(has_entry(t, &root, "tools/built/dist/cli.js"));
    assert!(has_membership_in(t, &root, "tools/built"));
    let t = get(&set, "task:packages/web#tp");
    assert!(t.spec.toolchain.iter().any(|tc| tc.name == "tp-only"));
    let t = get(&set, "task:packages/web#py");
    assert_eq!(t.commands[0].recognizer, Some("console-script"));
    assert_eq!(t.commands[0].recognition, Recognition::Full);
    assert!(has_entry(t, &root, "packages/web/src/webgen/cli.py"));
    let t = get(&set, "task:packages/web#py:missing");
    assert_eq!(t.commands[0].recognition, Recognition::Partial);
    assert!(has_entry(t, &root, "packages/web/webgen/missing.py"));
}
