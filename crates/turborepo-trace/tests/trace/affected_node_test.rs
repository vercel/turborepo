#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::Command,
};

use serde_json::Value;

use crate::support;

const NODE_ADD: &str = "packages/math/test/add.test.js";
const NODE_MUL: &str = "packages/math/test/mul.test.js";
const NODE_INDEX: &str = "packages/math/src/index_test.js";
const NODE_SLUG: &str = "packages/text/src/slug.test.ts";
const NODE_TITLE: &str = "packages/text/src/nested/title.test.ts";
const NODE_SLUG_E2E: &str = "packages/text/e2e/slug.spec.ts";
const NODE_BUILT: &str = "packages/built/src/id.test.ts";
const NODE_COMPUTED: &str = "packages/computed/test/one.test.js";
const NODE_HEADING: &str = "packages/web/src/heading.test.ts";
const VITEST_LABEL: &str = "packages/ui/test/label.test.ts";

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), &to).unwrap();
        }
    }
}

fn git(root: &Path, args: &[&str]) {
    let o = Command::new("git")
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

fn fixture(name: &str) -> tempfile::TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../turborepo-tests/integration/fixtures")
        .join(name);
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-qm", "init"]);
    dir
}

fn put(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn commit(dir: &Path) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", "probe"]);
}

fn run_harness(dir: &Path, args: &[&str]) -> String {
    let o = Command::new(support::harness())
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run the harness");
    assert!(
        o.status.success(),
        "trace_test_harness {args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}

fn affected_lines(dir: &Path, args: &[&str]) -> BTreeSet<String> {
    let mut words = vec!["affected", "--tests", "all"];
    words.extend_from_slice(args);
    run_harness(dir, &words)
        .lines()
        .map(str::to_owned)
        .collect()
}

fn affected_doc(dir: &Path, args: &[&str]) -> Value {
    let mut words = vec!["affected", "--format", "selection"];
    if !args.contains(&"--tests") {
        words.extend_from_slice(&["--tests", "all"]);
    }
    words.extend_from_slice(args);
    serde_json::from_str(&run_harness(dir, &words)).unwrap()
}

fn affected_paths(doc: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for pkg in doc["packages"].as_array().unwrap() {
        for item in pkg["selected"].as_array().unwrap() {
            out.insert(item["path"].as_str().unwrap().to_owned());
        }
        for path in pkg["unknown"].as_array().unwrap() {
            out.insert(path.as_str().unwrap().to_owned());
        }
    }
    out
}

fn uncovered_tasks(doc: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for pkg in doc["packages"].as_array().unwrap() {
        let name = pkg["name"].as_str().unwrap();
        for task in pkg["tasks"].as_array().unwrap() {
            if let Some(reason) = task["unmapped"].as_str() {
                let task_name = task["name"].as_str().unwrap();
                out.insert(format!("{name}#{task_name}"), reason.to_owned());
            }
        }
    }
    out
}

fn selected_with_frameworks(doc: &Value, path: &str) -> Vec<String> {
    let mut out = Vec::new();
    for pkg in doc["packages"].as_array().unwrap() {
        for item in pkg["selected"].as_array().unwrap() {
            if item["path"].as_str() == Some(path) {
                for fw in item["frameworks"].as_array().unwrap() {
                    out.push(fw.as_str().unwrap().to_owned());
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn selected_without_always(doc: &Value) -> BTreeSet<String> {
    let mut paths = affected_paths(doc);
    for always in [NODE_BUILT, NODE_COMPUTED] {
        assert!(paths.remove(always), "{always} is not listed: {paths:?}");
    }
    paths
}

fn assert_selects(selected: &BTreeSet<String>, expected: &[&str], not_expected: &[&str]) {
    for test in expected {
        assert!(
            selected.contains(*test),
            "{test} not selected: {selected:?}"
        );
    }
    for test in not_expected {
        assert!(!selected.contains(*test), "{test} selected: {selected:?}");
    }
}

#[test]
fn node_test_files_are_the_tests_of_the_script_that_names_them() {
    let dir = fixture("trace_node_test");
    let doc = affected_doc(dir.path(), &["--changed", "packages/math/src/mul.js"]);
    assert_eq!(
        selected_without_always(&doc),
        BTreeSet::from([NODE_INDEX.to_owned(), NODE_MUL.to_owned()])
    );

    let doc = affected_doc(dir.path(), &["--changed", "packages/text/src/slug.ts"]);
    assert_eq!(
        selected_without_always(&doc),
        BTreeSet::from([
            NODE_SLUG_E2E.to_owned(),
            NODE_SLUG.to_owned(),
            NODE_HEADING.to_owned(),
        ])
    );
    let text_pkg = doc["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "text")
        .unwrap();
    let task_names: BTreeSet<&str> = text_pkg["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(task_names, BTreeSet::from(["test", "test:e2e"]));

    let doc = affected_doc(dir.path(), &["--changed", "packages/text/src/title.ts"]);
    assert_eq!(
        selected_without_always(&doc),
        BTreeSet::from([NODE_TITLE.to_owned()])
    );
    let uncovered: Vec<String> = uncovered_tasks(&doc).into_keys().collect();
    assert_eq!(uncovered, ["built#test", "computed#test"]);

    let selected = affected_lines(
        dir.path(),
        &[
            "--tests",
            "node-test",
            "--changed",
            "packages/math/src/add.js",
        ],
    );
    assert_selects(&selected, &[NODE_ADD, NODE_MUL, NODE_INDEX], &[NODE_SLUG]);
}

#[test]
fn node_test_preloads_env_files_and_snapshots_are_inputs() {
    let dir = fixture("trace_node_test");
    for changed in [
        "packages/text/test/locale.mjs",
        "packages/text/test/setup.mjs",
    ] {
        let doc = affected_doc(dir.path(), &["--changed", changed]);
        assert_eq!(
            selected_without_always(&doc),
            BTreeSet::from([NODE_TITLE.to_owned(), NODE_SLUG.to_owned()]),
            "{changed}"
        );
    }
    let selected = affected_lines(dir.path(), &["--changed", "packages/text/.env.test"]);
    assert_selects(&selected, &[NODE_TITLE, NODE_SLUG], &[NODE_ADD]);

    let doc = affected_doc(
        dir.path(),
        &["--changed", "packages/text/src/slug.test.ts.snapshot"],
    );
    assert_eq!(
        selected_without_always(&doc),
        BTreeSet::from([NODE_SLUG.to_owned()])
    );
}

#[test]
fn node_test_script_edit_selects_the_tests_of_the_run() {
    let dir = fixture("trace_node_test");
    let text = dir.path().join("packages/text/package.json");
    let manifest = fs::read_to_string(&text).unwrap();
    assert!(manifest.contains("--test-reporter spec"), "{manifest}");
    fs::write(
        &text,
        manifest.replace("--test-reporter spec", "--test-reporter dot"),
    )
    .unwrap();
    let doc = affected_doc(dir.path(), &["--since", "HEAD"]);
    assert_eq!(
        selected_without_always(&doc),
        BTreeSet::from([NODE_TITLE.to_owned(), NODE_SLUG.to_owned()])
    );
}

#[test]
fn node_test_runs_that_are_not_mapped_run_whole() {
    let dir = fixture("trace_node_test");
    let doc = affected_doc(dir.path(), &["--changed", "packages/math/src/add.js"]);
    let why = "starts the Node.js test runner in a way the trace cannot map to test files";
    let uncovered = uncovered_tasks(&doc);
    assert_eq!(uncovered.get("built#test").map(String::as_str), Some(why));
    assert_eq!(
        uncovered.get("computed#test").map(String::as_str),
        Some(why)
    );
    let paths = affected_paths(&doc);
    for path in [NODE_BUILT, NODE_COMPUTED] {
        assert!(paths.contains(path), "{path} is not listed: {doc}");
    }

    let built = dir.path().join("packages/built/package.json");
    let manifest = fs::read_to_string(&built).unwrap();
    fs::write(
        &built,
        manifest.replace("tsc -p tsconfig.json && node --test", "node --test"),
    )
    .unwrap();
    commit(dir.path());
    let doc = affected_doc(dir.path(), &["--changed", "packages/math/src/add.js"]);
    let uncovered = uncovered_tasks(&doc);
    assert!(
        uncovered
            .get("built#test")
            .is_some_and(|d| d.contains("names no source file the trace knows as a test")),
        "{uncovered:?}"
    );
}

#[test]
fn node_test_files_that_jest_also_claims_keep_the_task_of_their_run() {
    let dir = fixture("trace_node_test");
    put(dir.path(), "jest.config.js", "module.exports = {};\n");
    let root = dir.path().join("package.json");
    let manifest = fs::read_to_string(&root).unwrap();
    fs::write(
        &root,
        manifest.replace(
            "\"private\": true,",
            "\"private\": true,\n  \"scripts\": { \"test:jest\": \"jest\" },",
        ),
    )
    .unwrap();
    commit(dir.path());

    let doc = affected_doc(dir.path(), &["--changed", "packages/math/src/mul.js"]);
    let paths = affected_paths(&doc);
    assert!(paths.contains(NODE_MUL), "{paths:?}");
    assert!(paths.contains(NODE_INDEX), "{paths:?}");
    assert!(!paths.contains(NODE_ADD), "{paths:?}");
    let uncovered: Vec<String> = uncovered_tasks(&doc).into_keys().collect();
    assert_eq!(uncovered, ["built#test", "computed#test"]);

    let doc = affected_doc(
        dir.path(),
        &["--tests", "jest", "--changed", "packages/math/src/mul.js"],
    );
    assert!(affected_paths(&doc).contains(NODE_MUL), "{doc}");
    assert!(
        selected_with_frameworks(&doc, NODE_MUL).contains(&"jest".to_owned()),
        "{doc}"
    );
    let math_pkg = doc["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "math")
        .unwrap();
    assert!(
        math_pkg["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "test"
                && t["runs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["framework"] == "node-test")),
        "{math_pkg}"
    );
}

#[test]
fn a_bin_that_forwards_its_arguments_is_a_prefix_of_the_command() {
    let dir = fixture("trace_node_test");
    let doc = affected_doc(dir.path(), &["--changed", "packages/web/src/heading.ts"]);
    assert_eq!(
        selected_without_always(&doc),
        BTreeSet::from([NODE_HEADING.to_owned()])
    );
    let uncovered: Vec<String> = uncovered_tasks(&doc).into_keys().collect();
    assert_eq!(uncovered, ["built#test", "computed#test"]);

    let doc = affected_doc(dir.path(), &["--changed", "packages/ui/src/label.ts"]);
    assert_eq!(
        selected_without_always(&doc),
        BTreeSet::from([VITEST_LABEL.to_owned()])
    );

    let bin = dir.path().join("packages/tool-run/bin/run.mjs");
    let source = fs::read_to_string(&bin).unwrap();
    assert!(source.contains("spawnSync(program, rest,"), "{source}");
    fs::write(
        &bin,
        source.replace(
            "spawnSync(program, rest,",
            "spawnSync(program === 'test' ? 'node' : program, rest,",
        ),
    )
    .unwrap();
    commit(dir.path());
    let doc = affected_doc(dir.path(), &["--changed", "packages/web/src/heading.ts"]);
    assert_eq!(
        selected_without_always(&doc),
        BTreeSet::from([NODE_HEADING.to_owned()])
    );
    let web_pkg = doc["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "web")
        .unwrap();
    assert!(
        web_pkg["tasks"].as_array().unwrap().is_empty(),
        "heading.test.ts should no longer belong to a task: {web_pkg}"
    );
}

#[test]
fn the_source_of_a_bin_a_test_script_runs_selects_the_tests_of_the_script() {
    let dir = fixture("trace_node_test");
    let doc = affected_doc(dir.path(), &["--changed", "packages/tool-run/bin/run.mjs"]);
    assert_eq!(
        selected_without_always(&doc),
        BTreeSet::from([VITEST_LABEL.to_owned(), NODE_HEADING.to_owned()])
    );

    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    put(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
    );
    put(
        r,
        "packages/math/package.json",
        r#"{"name":"math","version":"1.0.0","private":true,"scripts":{"test":"jest-ci"},"devDependencies":{"jest":"29.7.0","jest-ci":"*"}}"#,
    );
    put(r, "packages/math/jest.config.js", "module.exports = {};\n");
    put(
        r,
        "packages/math/test/add.test.js",
        "test('add', () => {});\n",
    );
    put(
        r,
        "packages/math/test/mul.test.js",
        "test('mul', () => {});\n",
    );
    put(
        r,
        "packages/jest-ci/package.json",
        r#"{"name":"jest-ci","version":"1.0.0","private":true,"bin":{"jest-ci":"./bin/jest-ci.js"}}"#,
    );
    put(
        r,
        "packages/jest-ci/bin/jest-ci.js",
        "#!/usr/bin/env node\nconst { spawnSync } = require('node:child_process');\nconst { flags \
         } = require('../src/flags.js');\nconst result = spawnSync('jest', [...flags, \
         ...process.argv.slice(2)], { stdio: 'inherit' });\nprocess.exit(result.status ?? 1);\n",
    );
    put(
        r,
        "packages/jest-ci/src/flags.js",
        "module.exports = { flags: ['--ci'] };\n",
    );
    git(r, &["init", "-q"]);
    commit(r);
    for changed in [
        "packages/jest-ci/src/flags.js",
        "packages/jest-ci/bin/jest-ci.js",
    ] {
        let doc = affected_doc(r, &["--changed", changed]);
        assert_eq!(
            affected_paths(&doc),
            BTreeSet::from([NODE_ADD.to_owned(), NODE_MUL.to_owned()]),
            "{changed}"
        );
    }
}

#[cfg(unix)]
mod inputs_outside_the_command_line {
    use super::*;

    const ADD: &str = "packages/math/test/add.test.js";
    const HEADING: &str = "packages/web/src/heading.test.ts";

    fn math_scripts(dir: &Path, scripts: &str) {
        put(
            dir,
            "packages/math/package.json",
            &format!(
                r#"{{ "name": "math", "version": "1.0.0", "private": true, "type": "module", "exports": "./src/index.js", "scripts": {{ {scripts} }} }}"#
            ),
        );
    }

    fn runs(dir: &Path, changed: &str, test: &str, task: &str) -> bool {
        let doc = affected_doc(dir, &["--changed", changed]);
        affected_paths(&doc).contains(test) || uncovered_tasks(&doc).contains_key(task)
    }

    #[test]
    fn npmrc_node_options_preload() {
        let dir = fixture("trace_node_test");
        put(dir.path(), ".gitignore", "node_modules/\n.turbo\ndist/\n");
        put(dir.path(), ".npmrc", "node-options=--require ./pre.cjs\n");
        put(dir.path(), "packages/math/pre.cjs", "globalThis.pre = 1;\n");
        commit(dir.path());
        assert!(runs(dir.path(), "packages/math/pre.cjs", ADD, "math#test"));
    }

    #[test]
    fn tsx_tsconfig_path_variable() {
        let dir = fixture("trace_node_test");
        math_scripts(
            dir.path(),
            r#""test": "TSX_TSCONFIG_PATH=tsconfig.alt.json tsx --test""#,
        );
        put(
            dir.path(),
            "packages/math/tsconfig.json",
            r#"{ "compilerOptions": { "paths": { "@impl/*": ["./src/*"] } } }"#,
        );
        put(
            dir.path(),
            "packages/math/tsconfig.alt.json",
            r#"{ "compilerOptions": { "paths": { "@impl/*": ["./alt/*"] } } }"#,
        );
        put(
            dir.path(),
            "packages/math/src/value.ts",
            "export const value = 1;\n",
        );
        put(
            dir.path(),
            "packages/math/alt/value.ts",
            "export const value = 2;\n",
        );
        put(
            dir.path(),
            "packages/math/test/alias.test.ts",
            "import test from 'node:test';\nimport { value } from '@impl/value';\ntest('alias', \
             () => { if (value !== 2) throw new Error('value'); });\n",
        );
        commit(dir.path());
        assert!(runs(
            dir.path(),
            "packages/math/alt/value.ts",
            "packages/math/test/alias.test.ts",
            "math#test"
        ));
    }

    #[test]
    fn node_path_variable() {
        let dir = fixture("trace_node_test");
        math_scripts(dir.path(), r#""test": "NODE_PATH=lib node --test""#);
        put(
            dir.path(),
            "packages/math/lib/shared.cjs",
            "module.exports = 1;\n",
        );
        put(
            dir.path(),
            "packages/math/test/path.test.cjs",
            "const test = require('node:test');\nrequire('shared.cjs');\ntest('path', () => {});\n",
        );
        commit(dir.path());
        assert!(runs(
            dir.path(),
            "packages/math/lib/shared.cjs",
            "packages/math/test/path.test.cjs",
            "math#test"
        ));
    }

    #[test]
    fn exported_node_options_preload() {
        let dir = fixture("trace_node_test");
        math_scripts(
            dir.path(),
            r#""test": "export NODE_OPTIONS=\"--import ./pre.mjs\" && node --test""#,
        );
        put(dir.path(), "packages/math/pre.mjs", "globalThis.pre = 1;\n");
        commit(dir.path());
        assert!(runs(dir.path(), "packages/math/pre.mjs", ADD, "math#test"));
    }

    #[test]
    fn env_file_node_options_preload() {
        let dir = fixture("trace_node_test");
        math_scripts(dir.path(), r#""test": "node --env-file=.env.test --test""#);
        put(
            dir.path(),
            "packages/math/.env.test",
            "NODE_OPTIONS=--import ./pre.mjs\n",
        );
        put(dir.path(), "packages/math/pre.mjs", "globalThis.pre = 1;\n");
        commit(dir.path());
        assert!(runs(dir.path(), "packages/math/pre.mjs", ADD, "math#test"));
    }

    #[test]
    fn dotenv_wrapper_env_file() {
        let dir = fixture("trace_node_test");
        math_scripts(
            dir.path(),
            r#""test": "dotenv -e .env.test -- node --test""#,
        );
        put(dir.path(), "packages/math/.env.test", "MODE=test\n");
        commit(dir.path());
        assert!(runs(
            dir.path(),
            "packages/math/.env.test",
            ADD,
            "math#test"
        ));
    }

    #[test]
    fn isolation_none_shares_one_process() {
        let dir = fixture("trace_node_test");
        math_scripts(dir.path(), r#""test": "node --test --test-isolation=none""#);
        put(
            dir.path(),
            "packages/math/src/state.js",
            "globalThis.shared = 1;\n",
        );
        put(
            dir.path(),
            "packages/math/test/a-sets.test.js",
            "import test from 'node:test';\nimport '../src/state.js';\ntest('sets', () => {});\n",
        );
        put(
            dir.path(),
            "packages/math/test/b-reads.test.js",
            "import test from 'node:test';\ntest('reads', () => { if (globalThis.shared !== 1) \
             throw new Error('shared'); });\n",
        );
        commit(dir.path());
        assert!(runs(
            dir.path(),
            "packages/math/src/state.js",
            "packages/math/test/b-reads.test.js",
            "math#test"
        ));
    }

    #[test]
    fn custom_reporter_file() {
        let dir = fixture("trace_node_test");
        math_scripts(
            dir.path(),
            r#""test": "node --test --test-reporter ./reporter.mjs""#,
        );
        put(
            dir.path(),
            "packages/math/reporter.mjs",
            "export default async function* reporter(source) { for await (const event of source) \
             { void event; } }\n",
        );
        commit(dir.path());
        assert!(runs(
            dir.path(),
            "packages/math/reporter.mjs",
            ADD,
            "math#test"
        ));
    }

    fn compiled_test(dir: &Path, scripts: &str) {
        math_scripts(dir, scripts);
        put(
            dir,
            "packages/math/tsconfig.json",
            r#"{ "compilerOptions": { "outDir": "dist", "rootDir": "src", "jsx": "react-jsx" }, "include": ["src"] }"#,
        );
        put(
            dir,
            "packages/math/src/value.ts",
            "export const value = 1;\n",
        );
        put(
            dir,
            "packages/math/src/cases/test/shape.tsx",
            "import test from 'node:test';\nimport { value } from '../../value';\ntest('shape', \
             () => { if (value !== 1) throw new Error('value'); });\n",
        );
    }

    #[test]
    fn compiled_tests_of_a_build_the_task_depends_on() {
        let dir = fixture("trace_node_test");
        compiled_test(
            dir.path(),
            r#""build": "tsc -p tsconfig.json", "test": "node --test""#,
        );
        put(
            dir.path(),
            "turbo.json",
            r#"{ "tasks": { "build": { "outputs": ["dist/**"] }, "test": { "dependsOn": ["build"] } } }"#,
        );
        commit(dir.path());
        let doc = affected_doc(dir.path(), &["--changed", "packages/math/src/value.ts"]);
        assert!(
            uncovered_tasks(&doc).contains_key("math#test"),
            "math#test is covered and nothing is selected: {:?}",
            affected_paths(&doc)
        );
    }

    #[test]
    fn compiled_tests_of_a_pretest_script() {
        let dir = fixture("trace_node_test");
        compiled_test(
            dir.path(),
            r#""pretest": "tsc -p tsconfig.json", "test": "node --test""#,
        );
        commit(dir.path());
        let doc = affected_doc(dir.path(), &["--changed", "packages/math/src/value.ts"]);
        assert!(
            uncovered_tasks(&doc).contains_key("math#test"),
            "math#test is covered and nothing is selected: {:?}",
            affected_paths(&doc)
        );
    }

    #[test]
    fn linked_test_file() {
        let dir = fixture("trace_node_test");
        put(
            dir.path(),
            "packages/math/shared/cases.js",
            "import test from 'node:test';\nimport './dep.js';\ntest('cases', () => {});\n",
        );
        put(
            dir.path(),
            "packages/math/shared/dep.js",
            "export default 1;\n",
        );
        std::os::unix::fs::symlink(
            "../shared/cases.js",
            dir.path().join("packages/math/test/cases.js"),
        )
        .unwrap();
        commit(dir.path());
        let doc = affected_doc(dir.path(), &["--changed", "packages/math/shared/dep.js"]);
        let paths = affected_paths(&doc);
        assert!(
            paths.contains("packages/math/test/cases.js")
                || paths.contains("packages/math/shared/cases.js")
                || uncovered_tasks(&doc).contains_key("math#test"),
            "{paths:?}"
        );
    }

    #[test]
    fn forwarding_bin_sets_a_preload() {
        let dir = fixture("trace_node_test");
        put(
            dir.path(),
            "packages/tool-run/bin/run.mjs",
            "#!/usr/bin/env node\nimport { spawnSync } from 'node:child_process';\nimport path \
             from 'node:path';\nprocess.env.NODE_OPTIONS = '--import ' + \
             path.join(import.meta.dirname, '../hooks/pre.mjs');\nconst result = \
             spawnSync(process.argv[2], process.argv.slice(3), { stdio: 'inherit' \
             });\nprocess.exit(result.status ?? 1);\n",
        );
        put(
            dir.path(),
            "packages/tool-run/hooks/pre.mjs",
            "globalThis.pre = 1;\n",
        );
        commit(dir.path());
        assert!(runs(
            dir.path(),
            "packages/tool-run/hooks/pre.mjs",
            HEADING,
            "web#test"
        ));
    }

    #[test]
    fn forwarding_bin_reads_an_env_file() {
        let dir = fixture("trace_node_test");
        put(
            dir.path(),
            "packages/tool-run/bin/run.mjs",
            "#!/usr/bin/env node\nimport { spawnSync } from 'node:child_process';\nimport fs from \
             'node:fs';\nconst env = { ...process.env };\nfor (const line of \
             fs.readFileSync('.env.test', 'utf8').split('\\n')) {\n  const [key, value] = \
             line.split('=');\n  if (key) env[key] = value;\n}\nconst [program, ...rest] = \
             process.argv.slice(2);\nconst result = spawnSync(program, rest, { stdio: 'inherit', \
             env });\nprocess.exit(result.status ?? 1);\n",
        );
        put(dir.path(), "packages/web/.env.test", "MODE=test\n");
        commit(dir.path());
        assert!(runs(
            dir.path(),
            "packages/web/.env.test",
            HEADING,
            "web#test"
        ));
    }

    #[test]
    fn forwarding_bin_thirteenth_file() {
        let dir = fixture("trace_node_test");
        put(
            dir.path(),
            "packages/tool-run/bin/run.mjs",
            "#!/usr/bin/env node\nimport { spawnSync } from 'node:child_process';\nimport { \
             environment } from '../src/m1.mjs';\nconst [program, ...rest] = \
             process.argv.slice(2);\nconst result = spawnSync(program, rest, { stdio: 'inherit', \
             env: environment() });\nprocess.exit(result.status ?? 1);\n",
        );
        for i in 1..13 {
            put(
                dir.path(),
                &format!("packages/tool-run/src/m{i}.mjs"),
                &format!("export {{ environment }} from './m{}.mjs';\n", i + 1),
            );
        }
        put(
            dir.path(),
            "packages/tool-run/src/m13.mjs",
            "export const environment = () => ({ ...process.env, TOOL_RUN: '1' });\n",
        );
        commit(dir.path());
        assert!(runs(
            dir.path(),
            "packages/tool-run/src/m2.mjs",
            HEADING,
            "web#test"
        ));
        assert!(runs(
            dir.path(),
            "packages/tool-run/src/m13.mjs",
            HEADING,
            "web#test"
        ));
    }

    #[test]
    fn custom_snapshot_path() {
        let dir = fixture("trace_node_test");
        math_scripts(dir.path(), r#""test": "node --import ./snap.mjs --test""#);
        put(
            dir.path(),
            "packages/math/snap.mjs",
            "import { snapshot } from 'node:test';\nimport path from \
             'node:path';\nsnapshot.setResolveSnapshotPath((file) => \
             path.join(path.dirname(file), '__snapshots__', path.basename(file) + '.snap'));\n",
        );
        put(
            dir.path(),
            "packages/math/test/__snapshots__/add.test.js.snap",
            "exports[`add 1`] = `3`;\n",
        );
        commit(dir.path());
        assert!(runs(
            dir.path(),
            "packages/math/test/__snapshots__/add.test.js.snap",
            ADD,
            "math#test"
        ));
    }
}
