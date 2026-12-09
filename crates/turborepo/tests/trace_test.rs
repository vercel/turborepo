#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
//! `turbo trace`: hidden, gated by `TURBO_EXPERIMENTAL_TRACE`, and the tests
//! it selects on small monorepos (`trace_jest`, `trace_vitest`, and
//! `trace_polyglot` with TypeScript, Go and Rust packages).

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::Output,
};

use common::{git, run_turbo_with_env, setup};

const GATE: (&str, &str) = ("TURBO_EXPERIMENTAL_TRACE", "1");
const GATE_MESSAGE: &str = "`turbo trace` is experimental: set TURBO_EXPERIMENTAL_TRACE=1";

/// A fixture copied into a temporary directory and committed on `main`.
fn fixture(name: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture(name, dir.path()).unwrap();
    setup::setup_git(dir.path()).unwrap();
    dir
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The user's cache directory of the turbo runs of a fixture (`root`): in its
/// `.git`, removed with the fixture and never part of its tree.
fn cache_home(root: &Path) -> std::path::PathBuf {
    root.join(".git").join("trace-cache-home")
}

/// Where `turbo trace` keeps the per-machine caches of the graph of `root`'s
/// runs: `turbo/trace` in the user's cache directory (`$XDG_CACHE_HOME` on
/// Linux, `~/Library/Caches` on macOS).
fn machine_cache(root: &Path) -> std::path::PathBuf {
    let base = if cfg!(target_os = "macos") {
        cache_home(root).join("Library/Caches")
    } else {
        cache_home(root)
    };
    base.join("turbo/trace")
}

/// Runs `turbo <args>` in `cwd` with the gate on, plus `env`, as it ships: no
/// debug variable is set (`turbo_command` removes every `TURBO_*` of the test's
/// own environment), and the user's cache directory is the fixture's
/// ([`cache_home`]).
fn turbo_at(root: &Path, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let home = cache_home(root);
    let home = home.to_str().unwrap();
    let mut all = vec![GATE, ("XDG_CACHE_HOME", home)];
    if cfg!(target_os = "macos") {
        all.push(("HOME", home));
    }
    all.extend_from_slice(env);
    run_turbo_with_env(cwd, args, &all)
}

fn trace(dir: &Path, args: &[&str]) -> Output {
    trace_with_env(dir, args, &[])
}

fn trace_with_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut words = vec!["trace"];
    words.extend_from_slice(args);
    turbo_at(dir, dir, &words, env)
}

/// `turbo trace affected <args>` in text mode: the selected test paths.
#[cfg(unix)]
fn affected(dir: &Path, args: &[&str]) -> BTreeSet<String> {
    let mut words = vec!["affected"];
    words.extend_from_slice(args);
    let output = trace(dir, &words);
    assert!(
        output.status.success(),
        "turbo trace {words:?} failed\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    stdout(&output).lines().map(str::to_owned).collect()
}

#[track_caller]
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

// ---------------------------------------------------------------------------
// Gate off: hidden, refuses, touches nothing.

#[test]
fn trace_is_hidden_from_help() {
    let dir = fixture("trace_jest");
    for env in [&[][..], &[GATE][..]] {
        let output = run_turbo_with_env(dir.path(), &["--help"], env);
        assert!(output.status.success(), "{}", stderr(&output));
        let help = stdout(&output);
        assert!(help.contains("Usage: turbo"), "{help}");
        assert!(
            !help
                .lines()
                .any(|line| line.trim_start().starts_with("trace")),
            "`trace` is listed in `turbo --help`:\n{help}"
        );
    }
}

#[test]
fn without_the_gate_trace_is_a_task_name() {
    // `turbo trace ...` is `turbo run trace ...`, as before the command
    // existed: the same exit code and errors, and no graph is built.
    let dir = fixture("trace_jest");
    let commands: [&[&str]; 4] = [
        &["trace", "affected"],
        &["trace", "affected", "--json", "--exit-code"],
        &["trace", "lint"],
        &["trace"],
    ];
    let envs: [&[(&str, &str)]; 2] = [&[], &[("TURBO_EXPERIMENTAL_TRACE", "0")]];
    for args in commands {
        for env in envs {
            let output = run_turbo_with_env(dir.path(), args, env);
            let mut run = vec!["run"];
            run.extend_from_slice(args);
            let expected = run_turbo_with_env(dir.path(), &run, env);
            assert_eq!(
                output.status.code(),
                expected.status.code(),
                "turbo {args:?} with {env:?}\nstderr:\n{}\nturbo {run:?}:\n{}",
                stderr(&output),
                stderr(&expected)
            );
            assert!(
                !stderr(&output).contains(GATE_MESSAGE),
                "turbo {args:?} with {env:?}: {}",
                stderr(&output)
            );
            assert!(!dir.path().join(".turbo/trace").exists());
        }
    }
    assert!(!dir.path().join(".turbotrace").exists());
}

#[cfg(windows)]
#[test]
fn trace_is_not_supported_on_windows_yet() {
    let dir = fixture("trace_jest");
    let output = trace(dir.path(), &["affected"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("not supported on Windows yet"),
        "{}",
        stderr(&output)
    );
}

// ---------------------------------------------------------------------------
// Gate on: selection on the jest fixture.
//
// `math` exports `add` and `mul` (CommonJS, `src/index.js` requires both);
// `app/src/total.js` requires `math`; `app/src/greet.js` stands alone.

#[cfg(unix)]
const JEST_ADD: &str = "packages/math/test/add.test.js";
#[cfg(unix)]
const JEST_MUL: &str = "packages/math/test/mul.test.js";
#[cfg(unix)]
const JEST_TOTAL: &str = "packages/app/test/total.test.js";
#[cfg(unix)]
const JEST_GREET: &str = "packages/app/test/greet.test.js";

#[cfg(unix)]
#[test]
fn jest_affected_by_explicit_changes() {
    let dir = fixture("trace_jest");
    let selected = affected(dir.path(), &["--changed", "packages/math/src/add.js"]);
    assert_selects(&selected, &[JEST_ADD, JEST_TOTAL], &[JEST_MUL, JEST_GREET]);

    let selected = affected(dir.path(), &["--changed", "packages/app/src/greet.js"]);
    assert_selects(&selected, &[JEST_GREET], &[JEST_ADD, JEST_MUL, JEST_TOTAL]);

    // A test file that changed selects itself.
    let selected = affected(dir.path(), &["--changed", JEST_MUL]);
    assert_selects(&selected, &[JEST_MUL], &[JEST_ADD, JEST_TOTAL, JEST_GREET]);
}

#[cfg(unix)]
#[test]
fn jest_affected_by_a_working_tree_edit() {
    let dir = fixture("trace_jest");
    assert_eq!(affected(dir.path(), &["--base", "HEAD"]), BTreeSet::new());

    fs::write(
        dir.path().join("packages/math/src/mul.js"),
        "function mul(a, b) {\n  return b * a;\n}\n\nmodule.exports = { mul };\n",
    )
    .unwrap();
    let selected = affected(dir.path(), &["--base", "HEAD"]);
    assert_selects(&selected, &[JEST_MUL, JEST_TOTAL], &[JEST_ADD, JEST_GREET]);

    // TURBO_SCM_BASE stands in for --base, as in `turbo query affected`.
    let output = trace_with_env(dir.path(), &["affected"], &[("TURBO_SCM_BASE", "HEAD")]);
    assert!(output.status.success(), "{}", stderr(&output));
    let from_env: BTreeSet<String> = stdout(&output).lines().map(str::to_owned).collect();
    assert_eq!(from_env, selected);
}

#[cfg(unix)]
#[test]
fn jest_affected_relative_to_the_invocation_directory() {
    let dir = fixture("trace_jest");
    let app = dir.path().join("packages/app");
    let output = turbo_at(
        dir.path(),
        &app,
        &["trace", "affected", "--changed", "src/greet.js"],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let selected: BTreeSet<String> = stdout(&output).lines().map(str::to_owned).collect();
    // Output paths stay relative to the repository root.
    assert_selects(&selected, &[JEST_GREET], &[JEST_TOTAL]);
}

#[cfg(unix)]
#[test]
fn jest_filter_narrows_the_output_only() {
    let dir = fixture("trace_jest");
    let selected = affected(
        dir.path(),
        &["--changed", "packages/math/src/add.js", "--filter", "app"],
    );
    // `total.test.js` is selected through `math`, which the filter excludes.
    assert_selects(&selected, &[JEST_TOTAL], &[JEST_ADD, JEST_MUL, JEST_GREET]);
}

#[cfg(unix)]
#[test]
fn jest_json_is_byte_stable_and_has_the_query_shape() {
    let dir = fixture("trace_jest");
    fs::write(
        dir.path().join("packages/math/src/add.js"),
        "function add(a, b) {\n  return b + a;\n}\n\nmodule.exports = { add };\n",
    )
    .unwrap();
    let run = || {
        let output = trace(dir.path(), &["affected", "--base", "HEAD", "--json"]);
        assert!(output.status.success(), "{}", stderr(&output));
        output.stdout
    };
    let first = run();
    let second = run();
    assert_eq!(
        String::from_utf8_lossy(&first),
        String::from_utf8_lossy(&second)
    );

    let json: serde_json::Value = serde_json::from_slice(&first).unwrap();
    let object = json.as_object().unwrap();
    assert_eq!(
        object.keys().collect::<Vec<_>>(),
        ["affectedTests", "uncoveredTasks"]
    );
    assert_eq!(json["uncoveredTasks"]["length"], 0);
    let items = json["affectedTests"]["items"].as_array().unwrap();
    assert_eq!(json["affectedTests"]["length"], items.len());
    let paths: BTreeSet<&str> = items
        .iter()
        .map(|item| item["path"].as_str().unwrap())
        .collect();
    assert!(
        paths.contains(JEST_ADD) && paths.contains(JEST_TOTAL),
        "{paths:?}"
    );
    for item in items {
        for key in ["path", "package", "task", "reason"] {
            assert!(item.get(key).is_some(), "{key} missing in {item}");
        }
        assert!(item["reason"]["__typename"].is_string(), "{item}");
    }
    let add = items.iter().find(|item| item["path"] == JEST_ADD).unwrap();
    assert_eq!(add["package"], "math");
    let total = items
        .iter()
        .find(|item| item["path"] == JEST_TOTAL)
        .unwrap();
    assert_eq!(total["package"], "app");
}

#[cfg(unix)]
#[test]
fn jest_exit_code_follows_the_selection() {
    let dir = fixture("trace_jest");
    let output = trace(dir.path(), &["affected", "--base", "HEAD", "--exit-code"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    fs::write(
        dir.path().join("packages/app/src/greet.js"),
        "function greet(name) {\n  return `Hi, ${name}!`;\n}\n\nmodule.exports = { greet };\n",
    )
    .unwrap();
    let output = trace(dir.path(), &["affected", "--base", "HEAD", "--exit-code"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stdout(&output).lines().any(|line| line == JEST_GREET));

    // Errors exit with 2 under --exit-code.
    let output = trace(
        dir.path(),
        &[
            "affected",
            "--base",
            "HEAD",
            "--exit-code",
            "--tests",
            "no-such-framework",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
}

#[cfg(unix)]
#[test]
fn jest_why_shows_the_chain() {
    let dir = fixture("trace_jest");
    // `why <test> <file>`: the file is the change.
    let output = trace(
        dir.path(),
        &["why", JEST_TOTAL, "packages/app/src/total.js"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.starts_with(&format!(
            "{JEST_TOTAL}: selected by the change to packages/app/src/total.js (modified) \
             (FileChanged packages/app/src/total.js)\n"
        )),
        "{text}"
    );
    // The link, and each step with its reference.
    assert!(text.contains("  1. import: modified\n"), "{text}");
    assert!(
        text.contains(&format!(
            "-> {JEST_TOTAL}  (require \"../src/total\" at {JEST_TOTAL}:"
        )),
        "{text}"
    );
    // A file that does not select the test: exit code 1, and no error.
    let output = trace(
        dir.path(),
        &["why", JEST_TOTAL, "packages/app/src/greet.js"],
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "{JEST_TOTAL}: not selected by this change (the change to packages/app/src/greet.js \
             (modified))\n"
        )
    );
    // With the changes of `affected` given too, what else of them selects it.
    let output = trace(
        dir.path(),
        &[
            "why",
            JEST_TOTAL,
            "packages/app/src/greet.js",
            "--changed",
            "packages/app/src/greet.js",
            "packages/math/src/mul.js",
        ],
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "the whole change:\n{JEST_TOTAL}: selected by 2 changed paths (FileChanged \
             packages/math/src/mul.js)\n"
        )),
        "{text}"
    );
    // Without a test there is nothing to explain.
    let output = trace(dir.path(), &["why"]);
    assert!(!output.status.success(), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("missing <test>"),
        "{}",
        stderr(&output)
    );
}

/// `why` explains every test that `affected` lists, with the reason
/// `affected` gives for it, and no test that it does not list.
#[cfg(unix)]
#[test]
fn why_explains_every_selected_test_with_the_reason_of_affected() {
    let cases: &[(&str, &[&str])] = &[
        ("trace_jest", &["packages/math/src/mul.js"]),
        ("trace_jest", &["packages/app/src/greet.js", JEST_ADD]),
        ("trace_jest", &["package.json"]),
        ("trace_vitest", &["packages/core/src/slug.ts"]),
        ("trace_vitest", &["packages/core/src/clamp.ts"]),
        ("trace_polyglot", &["services/ledger/money/money.go"]),
        ("trace_polyglot", &["shared/rates.json"]),
        ("trace_polyglot", &["crates/rates/src/convert.rs"]),
        ("trace_go_climb", &["shared/defaults.json"]),
    ];
    let mut explained = 0;
    for (name, changed) in cases {
        let dir = fixture(name);
        let change = [&["--changed"][..], changed].concat();
        let output = trace(dir.path(), &[&["affected", "--json"][..], &change].concat());
        assert!(output.status.success(), "{name}: {}", stderr(&output));
        let listed: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        let items = listed["affectedTests"]["items"].as_array().unwrap();
        for item in items {
            let test = item["path"].as_str().unwrap();
            let output = trace(
                dir.path(),
                &[&["why", test, "--json"][..], &change].concat(),
            );
            assert_eq!(
                output.status.code(),
                Some(0),
                "{name} {changed:?} {test}: {}{}",
                stdout(&output),
                stderr(&output)
            );
            let why: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
            assert_eq!(why["selected"], true, "{name} {changed:?}: {why}");
            assert_eq!(why["reason"], item["reason"], "{name} {changed:?}: {why}");
            let first = &why["witnesses"][0];
            assert_eq!(first["reason"], item["reason"], "{name} {changed:?}: {why}");
            assert_eq!(
                first["chain"].as_array().unwrap().last().unwrap()["file"],
                test,
                "{name} {changed:?}: {why}"
            );
            explained += 1;
        }
        // The summary counts the same tests, each under one construct.
        let output = trace(
            dir.path(),
            &[&["why", "--summary", "--json"][..], &change].concat(),
        );
        assert_eq!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
        let summary: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        assert_eq!(
            summary["selected"],
            items.len(),
            "{name} {changed:?}: {summary}"
        );
        let by_construct: u64 = summary["constructs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["tests"].as_u64().unwrap())
            .sum();
        assert_eq!(
            by_construct,
            items.len() as u64,
            "{name} {changed:?}: {summary}"
        );
    }
    assert!(
        explained >= 9,
        "only {explained} selected tests in the fixtures"
    );
}

#[cfg(unix)]
#[test]
fn jest_explain_says_why() {
    let dir = fixture("trace_jest");
    let output = trace(
        dir.path(),
        &[
            "affected",
            "--changed",
            "packages/app/src/greet.js",
            "--explain",
            JEST_GREET,
            JEST_ADD,
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("greet.test.js"), "{text}");
    assert!(text.contains("add.test.js"), "{text}");
}

#[cfg(unix)]
#[test]
fn lint_is_clean_on_the_fixtures() {
    for name in ["trace_jest", "trace_vitest", "trace_polyglot"] {
        let dir = fixture(name);
        let output = trace(dir.path(), &["lint"]);
        assert_eq!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
        let output = trace(dir.path(), &["lint", "--json"]);
        assert_eq!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
    }
}

/// The trace reads the root `turbo.json` only: with another one
/// (`--root-turbo-json`), `affected` selects every test and says why, and
/// `why` and `lint` fail.
#[cfg(unix)]
#[test]
fn another_root_turbo_json_selects_every_test() {
    let dir = fixture("trace_jest");
    fs::copy(
        dir.path().join("turbo.json"),
        dir.path().join("custom-turbo.json"),
    )
    .unwrap();
    let custom = ["--root-turbo-json", "custom-turbo.json"];
    let output = trace(
        dir.path(),
        &[
            &[
                "affected",
                "--changed",
                "packages/math/src/mul.js",
                "--json",
            ][..],
            &custom[..],
        ]
        .concat(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let items = json["affectedTests"]["items"].as_array().unwrap();
    let paths: BTreeSet<&str> = items.iter().map(|i| i["path"].as_str().unwrap()).collect();
    assert_eq!(
        paths,
        BTreeSet::from([JEST_ADD, JEST_MUL, JEST_TOTAL, JEST_GREET]),
        "{json}"
    );
    for item in items {
        assert_eq!(item["reason"]["__typename"], "AllTestsChanged", "{json}");
        let why = item["reason"]["description"].as_str().unwrap();
        assert!(why.contains("--root-turbo-json"), "{why}");
    }
    // The default file, named: the selection as without the flag.
    let named = trace(
        dir.path(),
        &[
            "affected",
            "--changed",
            "packages/math/src/mul.js",
            "--root-turbo-json",
            "turbo.json",
        ],
    );
    assert!(named.status.success(), "{}", stderr(&named));
    let lines: BTreeSet<String> = stdout(&named).lines().map(str::to_owned).collect();
    assert_selects(&lines, &[JEST_MUL, JEST_TOTAL], &[JEST_ADD, JEST_GREET]);
    for args in [
        &["lint"][..],
        &["why", JEST_MUL, "packages/math/src/mul.js"][..],
    ] {
        let output = trace(dir.path(), &[args, &custom[..]].concat());
        assert!(!output.status.success(), "{args:?}: {}", stdout(&output));
        // (miette wraps the message.)
        let err: String = stderr(&output)
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '|')
            .collect();
        assert!(err.contains("--root-turbo-json"), "{}", stderr(&output));
    }
}

/// `turbo trace lint` takes its options from flags only: a baseline file in
/// the repository root is not read (one that does not parse, or that names a
/// finding the tree no longer has, would fail the check).
#[cfg(unix)]
#[test]
fn lint_reads_no_baseline_file() {
    let dir = fixture("trace_jest");
    for text in [
        "this is not json\n",
        r#"{"version":1,"entries":[{"rule":"unconstrained-load","file":"packages/app/src/total.js","key":"gone","count":1}]}"#,
    ] {
        fs::write(dir.path().join("lint-baseline.json"), text).unwrap();
        for args in [&["lint"][..], &["lint", "--json"][..]] {
            let output = trace(dir.path(), args);
            assert_eq!(
                output.status.code(),
                Some(0),
                "{args:?}: {}",
                stderr(&output)
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Gate on: selection on the vitest fixture.
//
// `core` re-exports `slugify` and `clamp` (ESM, TypeScript); `web/src/title.ts`
// imports `slugify` from `core`; `web/src/format.ts` stands alone.

#[cfg(unix)]
const VITEST_SLUG: &str = "packages/core/test/slug.test.ts";
#[cfg(unix)]
const VITEST_CLAMP: &str = "packages/core/test/clamp.test.ts";
#[cfg(unix)]
const VITEST_TITLE: &str = "packages/web/test/title.test.ts";
#[cfg(unix)]
const VITEST_FORMAT: &str = "packages/web/test/format.test.ts";

#[cfg(unix)]
#[test]
fn vitest_affected_by_explicit_changes() {
    let dir = fixture("trace_vitest");
    let selected = affected(dir.path(), &["--changed", "packages/core/src/slug.ts"]);
    assert_selects(
        &selected,
        &[VITEST_SLUG, VITEST_TITLE],
        &[VITEST_CLAMP, VITEST_FORMAT],
    );

    let selected = affected(dir.path(), &["--changed", "packages/web/src/format.ts"]);
    assert_selects(
        &selected,
        &[VITEST_FORMAT],
        &[VITEST_SLUG, VITEST_CLAMP, VITEST_TITLE],
    );

    let selected = affected(
        dir.path(),
        &[
            "--changed",
            "packages/core/src/clamp.ts",
            "--tests",
            "vitest",
        ],
    );
    assert_selects(&selected, &[VITEST_CLAMP], &[VITEST_SLUG, VITEST_FORMAT]);

    // Only jest tests: none in this repository.
    let selected = affected(
        dir.path(),
        &["--changed", "packages/core/src/slug.ts", "--tests", "jest"],
    );
    assert_eq!(selected, BTreeSet::new());
}

#[cfg(unix)]
#[test]
fn vitest_affected_by_a_working_tree_edit() {
    let dir = fixture("trace_vitest");
    assert_eq!(affected(dir.path(), &["--base", "HEAD"]), BTreeSet::new());

    fs::write(
        dir.path().join("packages/core/src/slug.ts"),
        "export function slugify(text: string): string {\n  return \
         text.trim().toLowerCase().replace(/\\s+/g, \"-\");\n}\n",
    )
    .unwrap();
    let selected = affected(dir.path(), &["--base", "HEAD"]);
    assert_selects(
        &selected,
        &[VITEST_SLUG, VITEST_TITLE],
        &[VITEST_CLAMP, VITEST_FORMAT],
    );

    // A committed change is found between two refs.
    git(dir.path(), &["commit", "-am", "edit slug", "--quiet"]);
    let between = affected(dir.path(), &["--base", "HEAD~1", "--head", "HEAD"]);
    assert_eq!(between, selected);
    assert_eq!(affected(dir.path(), &["--base", "HEAD"]), BTreeSet::new());
}

#[cfg(unix)]
#[test]
fn vitest_new_test_file_selects_itself() {
    let dir = fixture("trace_vitest");
    let new_test = "packages/web/test/extra.test.ts";
    fs::write(
        dir.path().join(new_test),
        "import { expect, test } from \"vitest\";\nimport { formatCount } from \
         \"../src/format\";\n\ntest(\"one\", () => {\n  expect(formatCount(1)).toBe(\"1 \
         item\");\n});\n",
    )
    .unwrap();
    let selected = affected(dir.path(), &["--base", "HEAD"]);
    assert_selects(&selected, &[new_test], &[VITEST_FORMAT, VITEST_SLUG]);
}

/// A `.ignore` file (read by search tools, not by git or the test runners)
/// hides a test file and a source file. The runner still runs the test and
/// loads the source: an untracked test it hides selects itself, and an edit
/// of the source selects the test that imports it.
#[cfg(unix)]
#[test]
fn vitest_files_hidden_by_a_dot_ignore_file_are_traced() {
    let dir = fixture("trace_vitest");
    let r = dir.path();
    let new_test = "packages/web/test/extra.test.ts";
    let uses_hidden = "packages/web/test/hidden.test.ts";
    fs::write(
        r.join(".ignore"),
        "packages/web/test/extra.test.ts\npackages/web/src/hidden.ts\n",
    )
    .unwrap();
    fs::write(
        r.join("packages/web/src/hidden.ts"),
        "export const hidden = 1;\n",
    )
    .unwrap();
    fs::write(
        r.join(uses_hidden),
        "import { expect, test } from \"vitest\";\nimport { hidden } from \
         \"../src/hidden\";\n\ntest(\"hidden\", () => {\n  expect(hidden).toBe(1);\n});\n",
    )
    .unwrap();
    git(r, &["add", "-A"]);
    git(r, &["commit", "-m", "hidden files", "--quiet"]);

    fs::write(
        r.join("packages/web/src/hidden.ts"),
        "export const hidden = 2;\n",
    )
    .unwrap();
    let selected = affected(r, &["--base", "HEAD"]);
    assert_selects(&selected, &[uses_hidden], &[VITEST_FORMAT, VITEST_TITLE]);

    git(r, &["checkout", "--", "."]);
    fs::write(
        r.join(new_test),
        "import { expect, test } from \"vitest\";\nimport { formatCount } from \
         \"../src/format\";\n\ntest(\"one\", () => {\n  expect(formatCount(1)).toBe(\"1 \
         item\");\n});\n",
    )
    .unwrap();
    let selected = affected(r, &["--base", "HEAD"]);
    assert_selects(&selected, &[new_test], &[uses_hidden, VITEST_FORMAT]);
}

#[cfg(unix)]
#[test]
fn vitest_json_is_byte_stable() {
    let dir = fixture("trace_vitest");
    let args = [
        "affected",
        "--changed",
        "packages/core/src/slug.ts",
        "--json",
    ];
    let first = trace(dir.path(), &args);
    let second = trace(dir.path(), &args);
    assert!(first.status.success(), "{}", stderr(&first));
    assert_eq!(stdout(&first), stdout(&second));
    let json: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert!(json["affectedTests"]["items"].is_array(), "{json}");
}

// ---------------------------------------------------------------------------
// Gate on: selection across languages (`trace_polyglot`).
//
// `apps/web` is TypeScript with vitest: `price.test.ts` imports `src/price.ts`,
// `greeting.test.ts` imports `src/greeting.ts`, and `rates.test.ts` reads
// `shared/rates.json` with `fs.readFileSync(path.join(__dirname, ...))`.
// `services/ledger` is a Go module (`go test ./...`): package `book` imports
// package `money`, and `book_test.go` reads `shared/rates.json` with
// `os.ReadFile`. `crates/rates` is a Rust crate (`cargo test`) whose `lib.rs`
// has `include_str!("../../../shared/rates.json")`; its unit tests are listed
// by the crate root (`src/lib.rs`, which also stands for those in
// `src/convert.rs`), its integration test is `tests/convert.rs`.

#[cfg(unix)]
const POLY_PRICE: &str = "apps/web/test/price.test.ts";
#[cfg(unix)]
const POLY_GREETING: &str = "apps/web/test/greeting.test.ts";
#[cfg(unix)]
const POLY_JS_RATES: &str = "apps/web/test/rates.test.ts";
#[cfg(unix)]
const POLY_MONEY: &str = "services/ledger/money/money_test.go";
#[cfg(unix)]
const POLY_BOOK: &str = "services/ledger/book/book_test.go";
#[cfg(unix)]
const POLY_RUST_UNIT: &str = "crates/rates/src/lib.rs";
#[cfg(unix)]
const POLY_RUST_INTEGRATION: &str = "crates/rates/tests/convert.rs";

/// What `turbo trace affected --json <args>` reports: each selected test with
/// its task, and the tasks that run whole.
#[cfg(unix)]
struct JsonSelection {
    tests: BTreeMap<String, String>,
    uncovered: Vec<String>,
}

#[cfg(unix)]
fn affected_json(dir: &Path, args: &[&str]) -> JsonSelection {
    let mut words = vec!["affected", "--json"];
    words.extend_from_slice(args);
    let output = trace(dir, &words);
    assert!(
        output.status.success(),
        "turbo trace {words:?} failed\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let tests = json["affectedTests"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["path"].as_str().unwrap().to_owned(),
                item["task"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let uncovered = json["uncoveredTasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["task"].as_str().unwrap().to_owned())
        .collect();
    JsonSelection { tests, uncovered }
}

#[cfg(unix)]
fn test_paths(selection: &JsonSelection) -> BTreeSet<&str> {
    selection.tests.keys().map(String::as_str).collect()
}

/// A Go source file selects the tests of its package and of the packages that
/// import it, and no test of another language.
#[cfg(unix)]
#[test]
fn polyglot_go_change_selects_its_package_and_importers() {
    let dir = fixture("trace_polyglot");
    let selection = affected_json(dir.path(), &["--changed", "services/ledger/money/money.go"]);
    assert_eq!(
        test_paths(&selection),
        BTreeSet::from([POLY_MONEY, POLY_BOOK])
    );
    assert!(
        selection.tests.values().all(|task| task == "ledger#test"),
        "{:?}",
        selection.tests
    );
    assert_eq!(selection.uncovered, Vec::<String>::new());

    // The importing package does not select the imported one's tests.
    let selected = affected(dir.path(), &["--changed", "services/ledger/book/book.go"]);
    assert_eq!(selected, BTreeSet::from([POLY_BOOK.to_owned()]));

    // `--explain` gives the chain through the importing package's source.
    let output = trace(
        dir.path(),
        &[
            "affected",
            "--changed",
            "services/ledger/money/money.go",
            "--explain",
            POLY_BOOK,
            POLY_PRICE,
            POLY_RUST_UNIT,
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "affected {POLY_BOOK}: modified services/ledger/money/money.go → \
             services/ledger/book/book.go → {POLY_BOOK}"
        )),
        "{text}"
    );
    assert!(text.contains(&format!("unaffected {POLY_PRICE}")), "{text}");
    assert!(
        text.contains(&format!("unaffected {POLY_RUST_UNIT}")),
        "{text}"
    );

    // Only Go tests asked for: the same tests, and the other languages' test
    // tasks are not covered by the selection, so they run whole.
    let selection = affected_json(
        dir.path(),
        &[
            "--changed",
            "services/ledger/money/money.go",
            "--tests",
            "gotest",
        ],
    );
    assert_eq!(
        test_paths(&selection),
        BTreeSet::from([POLY_MONEY, POLY_BOOK])
    );
    assert_eq!(selection.uncovered, ["rates#test", "web#test"]);
}

/// A Rust source file selects the crate's unit and integration tests, and
/// nothing else.
#[cfg(unix)]
#[test]
fn polyglot_rust_change_selects_the_crate_tests() {
    let dir = fixture("trace_polyglot");
    let selection = affected_json(dir.path(), &["--changed", "crates/rates/src/convert.rs"]);
    assert_eq!(
        test_paths(&selection),
        BTreeSet::from([POLY_RUST_UNIT, POLY_RUST_INTEGRATION])
    );
    assert!(
        selection.tests.values().all(|task| task == "rates#test"),
        "{:?}",
        selection.tests
    );
    assert_eq!(selection.uncovered, Vec::<String>::new());

    let selected = affected(
        dir.path(),
        &[
            "--changed",
            "crates/rates/src/convert.rs",
            "--tests",
            "cargo-test",
        ],
    );
    assert_eq!(
        selected,
        BTreeSet::from([POLY_RUST_UNIT.to_owned(), POLY_RUST_INTEGRATION.to_owned()])
    );

    // An integration test that changed selects itself only.
    let selected = affected(dir.path(), &["--changed", POLY_RUST_INTEGRATION]);
    assert_eq!(selected, BTreeSet::from([POLY_RUST_INTEGRATION.to_owned()]));
}

/// A TypeScript source file selects the tests that import it, and no Go or
/// Rust test.
#[cfg(unix)]
#[test]
fn polyglot_ts_change_selects_the_tests_that_import_it() {
    let dir = fixture("trace_polyglot");
    let selection = affected_json(dir.path(), &["--changed", "apps/web/src/price.ts"]);
    assert_eq!(test_paths(&selection), BTreeSet::from([POLY_PRICE]));
    assert_eq!(selection.tests[POLY_PRICE], "web#test");
    assert_eq!(selection.uncovered, Vec::<String>::new());

    let selected = affected(dir.path(), &["--changed", "apps/web/src/greeting.ts"]);
    assert_eq!(selected, BTreeSet::from([POLY_GREETING.to_owned()]));
}

/// A data file read by a JavaScript test (`fs.readFileSync`), a Go test
/// (`os.ReadFile`) and a Rust crate (`include_str!`) selects the tests of all
/// three, and only those.
#[cfg(unix)]
#[test]
fn polyglot_shared_file_selects_every_test_that_reads_it() {
    let dir = fixture("trace_polyglot");
    let readers = BTreeSet::from([
        POLY_JS_RATES,
        POLY_BOOK,
        POLY_RUST_UNIT,
        POLY_RUST_INTEGRATION,
    ]);
    let selection = affected_json(dir.path(), &["--changed", "shared/rates.json"]);
    assert_eq!(test_paths(&selection), readers);
    assert_eq!(selection.tests[POLY_JS_RATES], "web#test");
    assert_eq!(selection.tests[POLY_BOOK], "ledger#test");
    assert_eq!(selection.tests[POLY_RUST_UNIT], "rates#test");
    assert_eq!(selection.tests[POLY_RUST_INTEGRATION], "rates#test");
    assert_eq!(selection.uncovered, Vec::<String>::new());

    let output = trace(
        dir.path(),
        &[
            "affected",
            "--changed",
            "shared/rates.json",
            "--explain",
            POLY_BOOK,
            POLY_RUST_INTEGRATION,
            POLY_MONEY,
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "affected {POLY_BOOK}: modified shared/rates.json → {POLY_BOOK}"
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "affected {POLY_RUST_INTEGRATION}: modified shared/rates.json → {POLY_RUST_UNIT} → \
             {POLY_RUST_INTEGRATION}"
        )),
        "{text}"
    );
    assert!(text.contains(&format!("unaffected {POLY_MONEY}")), "{text}");

    // The same from a working tree edit.
    fs::write(
        dir.path().join("shared/rates.json"),
        "{\n  \"EUR\": 109,\n  \"GBP\": 127\n}\n",
    )
    .unwrap();
    let selected = affected(dir.path(), &["--base", "HEAD"]);
    let selected: BTreeSet<&str> = selected.iter().map(String::as_str).collect();
    assert_eq!(selected, readers);
}

/// A file no test reads selects nothing, and no task runs whole.
#[cfg(unix)]
#[test]
fn polyglot_unrelated_change_selects_nothing() {
    let dir = fixture("trace_polyglot");
    let selection = affected_json(dir.path(), &["--changed", "README.md"]);
    assert_eq!(selection.tests, BTreeMap::new());
    assert_eq!(selection.uncovered, Vec::<String>::new());
    let output = trace(
        dir.path(),
        &["affected", "--changed", "README.md", "--exit-code"],
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

// ---------------------------------------------------------------------------
// Gate on: Go strings that climb out of the test's directory
// (`trace_go_climb`).
//
// `services/billing` is a Go module. `config.Load(path)` reads a path it is
// given, so a test that calls it is bounded by the path-like strings of the
// code it loads. `go test` runs a package's tests in the package directory, so
// a relative string that climbs names its rest at the directories it climbs
// to, not its shape anywhere: `config_test.go` (in `services/billing/config`)
// reads `../../../package.json` and `../../../shared/defaults.json` (and has
// the string `shared/defaults.json` without parent steps too), `store_test.go`
// joins `../../../../../apps/admin/settings.json` onto a base below its
// package directory, and `harness_test.go` reads below the repository root,
// which it finds from its own location (`runtime.Caller`).

#[cfg(unix)]
const CLIMB_CONFIG: &str = "services/billing/config/config_test.go";
#[cfg(unix)]
const CLIMB_STORE: &str = "services/billing/store/store_test.go";
#[cfg(unix)]
const CLIMB_HARNESS: &str = "services/billing/harness/harness_test.go";

/// A climbing string names the file it climbs to, and the same name elsewhere
/// no longer selects the test.
#[cfg(unix)]
#[test]
fn go_climbing_string_names_only_where_it_climbs_to() {
    let dir = fixture("trace_go_climb");
    // Another package's manifest of the same name as the root one.
    let selected = affected(dir.path(), &["--changed", "apps/admin/package.json"]);
    assert_selects(&selected, &[CLIMB_HARNESS], &[CLIMB_CONFIG, CLIMB_STORE]);
    // The root manifest it climbs to.
    let selected = affected(dir.path(), &["--changed", "package.json"]);
    assert_selects(&selected, &[CLIMB_CONFIG], &[]);
    // The data file it climbs to, and the reason.
    let selected = affected(dir.path(), &["--changed", "shared/defaults.json"]);
    assert_selects(&selected, &[CLIMB_CONFIG, CLIMB_HARNESS], &[CLIMB_STORE]);
    let output = trace(
        dir.path(),
        &[
            "affected",
            "--changed",
            "shared/defaults.json",
            "--explain",
            CLIMB_CONFIG,
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(
            "the string 'shared/defaults.json' with parent steps, 3 up from the working directory \
             (services/billing/config/)"
        ),
        "{text}"
    );
    // A file of that shape in another directory is not where it climbs to.
    let selected = affected(
        dir.path(),
        &["--changed", "services/legacy/shared/defaults.json"],
    );
    assert_selects(&selected, &[CLIMB_HARNESS], &[CLIMB_CONFIG, CLIMB_STORE]);
}

/// The same name without parent steps still names it inside the package; a
/// base below the package directory and the file's own location are still
/// covered.
#[cfg(unix)]
#[test]
fn go_climbing_string_keeps_its_package_name_deeper_bases_and_locations() {
    let dir = fixture("trace_go_climb");
    let selected = affected(
        dir.path(),
        &[
            "--changed",
            "services/billing/config/testdata/shared/defaults.json",
        ],
    );
    // (`store_test.go` too: a test file with parent steps names everything in its
    // package from its working directory.)
    assert_selects(&selected, &[CLIMB_CONFIG, CLIMB_HARNESS, CLIMB_STORE], &[]);
    // `filepath.Join("testdata/golden", "../../../../../apps/admin/settings.json")`
    // from `services/billing/store` is `apps/admin/settings.json`.
    let selected = affected(dir.path(), &["--changed", "apps/admin/settings.json"]);
    assert_selects(&selected, &[CLIMB_STORE, CLIMB_HARNESS], &[CLIMB_CONFIG]);
    let selected = affected(dir.path(), &["--changed", "apps/web/settings.json"]);
    assert_selects(&selected, &[CLIMB_HARNESS], &[CLIMB_CONFIG, CLIMB_STORE]);
    let output = trace(
        dir.path(),
        &[
            "affected",
            "--changed",
            "apps/admin/settings.json",
            "--explain",
            CLIMB_STORE,
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("assumed: a Go string with parent steps"),
        "{text}"
    );
}

// ---------------------------------------------------------------------------
// More Go tests that read a file through a climbing string (each passes under
// `go test`, and each is selected under `--strict`): the default selects them
// when the file changes, except where the stated assumption says it does not.

/// `trace_go_climb` with more files, committed on `main`.
#[cfg(unix)]
fn climb_fixture_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("trace_go_climb", dir.path()).unwrap();
    for (path, text) in files {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    setup::setup_git(dir.path()).unwrap();
    dir
}

/// The test `test` reads `changed`: `--strict` selects it (the fixture is
/// what it says), and so must the default.
#[cfg(unix)]
#[track_caller]
fn assert_climb_selects(files: &[(&str, &str)], changed: &str, test: &str) {
    let dir = climb_fixture_with(files);
    let strict = affected(dir.path(), &["--changed", changed, "--strict"]);
    assert_selects(&strict, &[test], &[]);
    let selected = affected(dir.path(), &["--changed", changed]);
    assert_selects(&selected, &[test], &[]);
}

/// As [`assert_climb_selects`], for a case the stated assumption excludes (a
/// base or a working directory that another package sets): `--strict`
/// selects the test, the default does not, and `--explain` states the
/// assumption.
#[cfg(unix)]
#[track_caller]
fn assert_climb_assumed(files: &[(&str, &str)], changed: &str, test: &str) {
    let dir = climb_fixture_with(files);
    let strict = affected(dir.path(), &["--changed", changed, "--strict"]);
    assert_selects(&strict, &[test], &[]);
    let selected = affected(dir.path(), &["--changed", changed]);
    assert_selects(&selected, &[], &[test]);
    let output = trace(
        dir.path(),
        &["affected", "--changed", changed, "--explain", test],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("a directory another package finds from its own location")
            && text.contains("os.Chdir in the init of an imported package"),
        "{text}"
    );
}

/// `base + ".json"`: the climbing string is the path without its extension.
/// A shape names a file by its stem too (`Keys`), the place it climbs to does
/// not (`below`).
#[cfg(unix)]
#[test]
fn go_climbing_string_completed_with_an_extension() {
    assert_climb_selects(
        &[
            ("shared/golden.json", "{}\n"),
            (
                "services/billing/golden/golden_test.go",
                r#"package golden

import (
	"testing"

	"example.com/billing/config"
)

func TestGolden(t *testing.T) {
	base := "../../../shared/golden"
	for _, ext := range []string{".json"} {
		if _, err := config.Load(base + ext); err != nil {
			t.Fatal(err)
		}
	}
}
"#,
            ),
        ],
        "shared/golden.json",
        "services/billing/golden/golden_test.go",
    );
}

/// A base below the working directory that lies in another package (a Go
/// module at the repository root, a test there over a workspace package): the
/// path stays below the working directory, which the stated assumption allows,
/// but the shape is only looked for in the test's own package, the root one.
#[cfg(unix)]
#[test]
fn go_climbing_string_on_a_base_in_a_nested_package() {
    assert_climb_selects(
        &[
            ("go.mod", "module example.com/rootmod\n\ngo 1.22\n"),
            (
                "read/read.go",
                "package read\n\nimport \"os\"\n\n// Load reads the file at path.\nfunc Load(path \
                 string) ([]byte, error) {\n\treturn os.ReadFile(path)\n}\n",
            ),
            (
                "apps_test.go",
                r#"package rootmod

import (
	"path/filepath"
	"testing"

	"example.com/rootmod/read"
)

func TestApps(t *testing.T) {
	for _, src := range []string{"apps/web/src"} {
		if _, err := read.Load(filepath.Join(src, "../settings.json")); err != nil {
			t.Fatal(err)
		}
	}
}
"#,
            ),
        ],
        "apps/web/settings.json",
        "apps_test.go",
    );
}

/// A second climb in the same file: the base is a variable of the test.
#[cfg(unix)]
#[test]
fn go_climbing_string_on_a_climbing_base_of_the_same_file() {
    assert_climb_selects(
        &[(
            "services/billing/twice/twice_test.go",
            r#"package twice

import (
	"path/filepath"
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	root := filepath.Join("..", "..")
	if _, err := config.Load(filepath.Join(root, "../shared/defaults.json")); err != nil {
		t.Fatal(err)
	}
}
"#,
        )],
        "shared/defaults.json",
        "services/billing/twice/twice_test.go",
    );
}

/// The same inside one `Join` call, with a variable between the literals.
#[cfg(unix)]
#[test]
fn go_climbing_literals_around_a_variable_in_one_join() {
    assert_climb_selects(
        &[(
            "services/billing/split/split_test.go",
            r#"package split

import (
	"path/filepath"
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	for _, svc := range []string{"billing"} {
		path := filepath.Join("..", "..", svc, "..", "..", "shared", "defaults.json")
		if _, err := config.Load(path); err != nil {
			t.Fatal(err)
		}
	}
}
"#,
        )],
        "shared/defaults.json",
        "services/billing/split/split_test.go",
    );
}

/// `filepath.Dir` in a loop counts once.
#[cfg(unix)]
#[test]
fn go_climbing_string_after_a_loop_of_dir_calls() {
    assert_climb_selects(
        &[(
            "services/billing/looped/looped_test.go",
            r#"package looped

import (
	"os"
	"path/filepath"
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	dir, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 2; i++ {
		dir = filepath.Dir(dir)
	}
	if _, err := config.Load(filepath.Join(dir, "../shared/defaults.json")); err != nil {
		t.Fatal(err)
	}
}
"#,
        )],
        "shared/defaults.json",
        "services/billing/looped/looped_test.go",
    );
}

/// The climbing base is a constant in another file of the same package.
#[cfg(unix)]
#[test]
fn go_climbing_string_on_a_constant_of_a_sibling_file() {
    assert_climb_selects(
        &[
            (
                "services/billing/sibling/paths.go",
                "package sibling\n\n// Root is the services directory, from this package.\nconst \
                 Root = \"../..\"\n",
            ),
            (
                "services/billing/sibling/sibling_test.go",
                r#"package sibling

import (
	"path/filepath"
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	if _, err := config.Load(filepath.Join(Root, "../shared/defaults.json")); err != nil {
		t.Fatal(err)
	}
}
"#,
            ),
        ],
        "shared/defaults.json",
        "services/billing/sibling/sibling_test.go",
    );
}

/// `TestMain` in another file of the package changes the working directory.
#[cfg(unix)]
#[test]
fn go_chdir_in_the_test_main_of_a_sibling_file() {
    assert_climb_selects(
        &[
            (
                "services/billing/moved/main_test.go",
                r#"package moved

import (
	"os"
	"testing"
)

func TestMain(m *testing.M) {
	if err := os.Chdir("../.."); err != nil {
		panic(err)
	}
	os.Exit(m.Run())
}
"#,
            ),
            (
                "services/billing/moved/moved_test.go",
                r#"package moved

import (
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	name := "../shared/defaults.json"
	if _, err := config.Load(name); err != nil {
		t.Fatal(err)
	}
}
"#,
            ),
        ],
        "shared/defaults.json",
        "services/billing/moved/moved_test.go",
    );
}

/// The base is the location of a helper package (`runtime.Caller` there): the
/// stated assumption excludes it, so the default does not select the test.
#[cfg(unix)]
#[test]
fn go_climbing_string_on_the_location_of_a_helper_package() {
    assert_climb_assumed(
        &[
            (
                "services/billing/testutil/testutil.go",
                r#"// Package testutil has helpers for tests.
package testutil

import (
	"path/filepath"
	"runtime"
)

// Root is the module directory, from this file's location.
func Root() string {
	_, file, _, _ := runtime.Caller(0)
	return filepath.Join(filepath.Dir(file), "..")
}
"#,
            ),
            (
                "services/billing/based/deep/deep_test.go",
                r#"package deep

import (
	"path/filepath"
	"testing"

	"example.com/billing/config"
	"example.com/billing/testutil"
)

func TestShared(t *testing.T) {
	path := filepath.Join(testutil.Root(), "../../shared/defaults.json")
	if _, err := config.Load(path); err != nil {
		t.Fatal(err)
	}
}
"#,
            ),
        ],
        "shared/defaults.json",
        "services/billing/based/deep/deep_test.go",
    );
}

/// A helper package imported for its `init`, which moves to the module
/// directory: the stated assumption excludes it, so the default does not
/// select the test.
#[cfg(unix)]
#[test]
fn go_chdir_in_the_init_of_an_imported_package() {
    assert_climb_assumed(
        &[
            (
                "services/billing/testinit/init.go",
                r#"// Package testinit moves the tests that import it to the module directory.
package testinit

import (
	"os"
	"path/filepath"
	"runtime"
)

func init() {
	_, file, _, _ := runtime.Caller(0)
	if err := os.Chdir(filepath.Join(filepath.Dir(file), "..")); err != nil {
		panic(err)
	}
}
"#,
            ),
            (
                "services/billing/inited/deep/deep_test.go",
                r#"package deep

import (
	"testing"

	"example.com/billing/config"
	_ "example.com/billing/testinit"
)

func TestShared(t *testing.T) {
	name := "../../shared/defaults.json"
	if _, err := config.Load(name); err != nil {
		t.Fatal(err)
	}
}
"#,
            ),
        ],
        "shared/defaults.json",
        "services/billing/inited/deep/deep_test.go",
    );
}

// Known gaps of Go tests that read a file through a relative path (each test
// below passes under `go test`). They are ignored until the gap is closed.

/// `os.ReadFile("../shared/defaults.json")` after `TestMain` in another file
/// of the package moved to `services/`: the literal path is resolved from the
/// package directory, where it names nothing, and no computed read is left
/// that `--strict` could open.
#[cfg(unix)]
#[test]
fn go_literal_read_after_chdir_in_the_test_main_of_a_sibling_file() {
    assert_climb_selects(
        &[
            (
                "services/billing/moved/main_test.go",
                r#"package moved

import (
	"os"
	"testing"
)

func TestMain(m *testing.M) {
	if err := os.Chdir("../.."); err != nil {
		panic(err)
	}
	os.Exit(m.Run())
}
"#,
            ),
            (
                "services/billing/moved/moved_test.go",
                r#"package moved

import (
	"os"
	"testing"
)

func TestShared(t *testing.T) {
	if _, err := os.ReadFile("../shared/defaults.json"); err != nil {
		t.Fatal(err)
	}
}
"#,
            ),
        ],
        "shared/defaults.json",
        "services/billing/moved/moved_test.go",
    );
}

/// `t.Chdir` in the test itself, then a literal relative read: the read is
/// taken from where the test moved, and `--explain` says why it is selected.
#[cfg(unix)]
#[test]
fn go_literal_read_after_t_chdir_in_the_same_test() {
    let files: &[(&str, &str)] = &[(
        "services/billing/tchdir/tchdir_test.go",
        r#"package tchdir

import (
	"os"
	"testing"
)

func TestShared(t *testing.T) {
	t.Chdir("../..")
	if _, err := os.ReadFile("../shared/defaults.json"); err != nil {
		t.Fatal(err)
	}
}
"#,
    )];
    let test = "services/billing/tchdir/tchdir_test.go";
    assert_climb_selects(files, "shared/defaults.json", test);
    let dir = climb_fixture_with(files);
    let output = trace(
        dir.path(),
        &[
            "affected",
            "--changed",
            "shared/defaults.json",
            "--explain",
            test,
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("shared/defaults.json") && text.contains("tchdir_test.go:9"),
        "{text}"
    );
}

/// A literal read that does not climb, after `os.Chdir` to the repository
/// root in a sibling file: `shared/x.json` is no file of the package, and the
/// package assumption does not hold it there.
#[cfg(unix)]
#[test]
fn go_plain_literal_read_after_chdir_to_the_root_in_a_sibling_file() {
    assert_climb_selects(
        &[
            ("shared/x.json", "{}\n"),
            (
                "services/billing/rooted/main_test.go",
                r#"package rooted

import (
	"os"
	"testing"
)

func TestMain(m *testing.M) {
	if err := os.Chdir("../../.."); err != nil {
		panic(err)
	}
	os.Exit(m.Run())
}
"#,
            ),
            (
                "services/billing/rooted/rooted_test.go",
                r#"package rooted

import (
	"os"
	"testing"
)

func TestShared(t *testing.T) {
	if _, err := os.ReadFile("shared/x.json"); err != nil {
		t.Fatal(err)
	}
}
"#,
            ),
        ],
        "shared/x.json",
        "services/billing/rooted/rooted_test.go",
    );
}

/// `t.Chdir(t.TempDir())`: what the test reads after it is below a temporary
/// directory, no repository file. The literal reads of the package stay taken
/// from the package directory.
#[cfg(unix)]
#[test]
fn go_chdir_into_a_temporary_directory_keeps_literal_reads_exact() {
    let files: &[(&str, &str)] = &[
        ("shared/x.json", "{}\n"),
        (
            "services/billing/tmpwd/tmpwd_test.go",
            r#"package tmpwd

import (
	"os"
	"testing"
)

func TestTemp(t *testing.T) {
	if _, err := os.ReadFile("testdata/in.json"); err != nil {
		t.Fatal(err)
	}
	t.Chdir(t.TempDir())
	if err := os.WriteFile("out.json", nil, 0o600); err != nil {
		t.Fatal(err)
	}
}
"#,
        ),
        ("services/billing/tmpwd/testdata/in.json", "{}\n"),
    ];
    let dir = climb_fixture_with(files);
    let test = "services/billing/tmpwd/tmpwd_test.go";
    let selected = affected(dir.path(), &["--changed", "shared/x.json", "--strict"]);
    assert_selects(&selected, &[], &[test]);
    let selected = affected(
        dir.path(),
        &["--changed", "services/billing/tmpwd/testdata/in.json"],
    );
    assert_selects(&selected, &[test], &[]);
}

/// `turbo trace lint` lists a Go file that changes the working directory, with
/// what it leaves to other packages; a `Chdir` into a temporary directory is
/// none.
#[cfg(unix)]
#[test]
fn lint_lists_a_go_file_that_changes_the_working_directory() {
    let dir = climb_fixture_with(&[
        (
            "services/billing/moved/main_test.go",
            "package moved\n\nimport (\n\t\"os\"\n\t\"testing\"\n)\n\nfunc TestMain(m *testing.M) \
             {\n\tif err := os.Chdir(\"../..\"); err != nil \
             {\n\t\tpanic(err)\n\t}\n\tos.Exit(m.Run())\n}\n",
        ),
        (
            "services/billing/tmpwd/tmpwd_test.go",
            "package tmpwd\n\nimport \"testing\"\n\nfunc TestTemp(t *testing.T) \
             {\n\tt.Chdir(t.TempDir())\n}\n",
        ),
    ]);
    let output = trace(dir.path(), &["lint"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("services/billing/moved/main_test.go:9")
            && text.contains("go-working-directory")
            && text.contains("still held to that package"),
        "{text}"
    );
    assert!(!text.contains("tmpwd_test.go"), "{text}");
}

/// `"../../../shared/app." + env + ".yaml"`: the climbing string ends inside
/// the file name. Its place is compared as a directory or as a stem before an
/// extension, so `shared/app.staging.yaml` is not at it.
#[cfg(unix)]
#[test]
fn go_climbing_string_completed_within_its_last_segment() {
    assert_climb_selects(
        &[
            ("shared/app.staging.yaml", "a: 1\n"),
            (
                "services/billing/prefix/prefix_test.go",
                r#"package prefix

import (
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	env := "staging"
	if _, err := config.Load("../../../shared/app." + env + ".yaml"); err != nil {
		t.Fatal(err)
	}
}
"#,
            ),
        ],
        "shared/app.staging.yaml",
        "services/billing/prefix/prefix_test.go",
    );
}

/// `"../../../schema" + ".json"`: the rest of the climbing string is one
/// segment. A shape of one segment names no file by its stem, so the string
/// gets no places at all.
#[cfg(unix)]
#[test]
fn go_climbing_string_of_one_segment_completed_with_an_extension() {
    assert_climb_selects(
        &[
            ("schema.json", "{}\n"),
            (
                "services/billing/stem/stem_test.go",
                r#"package stem

import (
	"testing"

	"example.com/billing/config"
)

func TestSchema(t *testing.T) {
	base := "../../../schema"
	for _, ext := range []string{".json"} {
		if _, err := config.Load(base + ext); err != nil {
			t.Fatal(err)
		}
	}
}
"#,
            ),
        ],
        "schema.json",
        "services/billing/stem/stem_test.go",
    );
}

/// `base + "_golden.json"`, the base a climbing string in a package that also
/// holds a string that only climbs: the shape anywhere, continued too.
#[cfg(unix)]
#[test]
fn go_climbing_string_completed_with_a_suffix_where_the_base_can_move() {
    assert_climb_selects(
        &[
            ("shared/case_golden.json", "{}\n"),
            (
                "services/billing/golden/golden_test.go",
                r#"package golden

import (
	"path/filepath"
	"testing"

	"example.com/billing/config"
)

const root = "../.."

func TestGolden(t *testing.T) {
	base := filepath.Join(root, "../shared/case")
	if _, err := config.Load(base + "_golden.json"); err != nil {
		t.Fatal(err)
	}
}
"#,
            ),
        ],
        "shared/case_golden.json",
        "services/billing/golden/golden_test.go",
    );
}

/// The base is the package's own location raised by two directories, found by
/// a helper in another file of the same package. The location is followed, so
/// its `".."` arguments are not kept as a string that only climbs, and the
/// package is not marked.
#[cfg(unix)]
#[test]
fn go_climbing_string_on_the_location_of_a_sibling_file() {
    assert_climb_selects(
        &[
            (
                "services/billing/located/help_test.go",
                r#"package located

import (
	"path/filepath"
	"runtime"
)

// servicesDir is the services directory, from this file.
func servicesDir() string {
	_, file, _, _ := runtime.Caller(0)
	return filepath.Join(filepath.Dir(file), "..", "..")
}
"#,
            ),
            (
                "services/billing/located/located_test.go",
                r#"package located

import (
	"path/filepath"
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	path := filepath.Join(servicesDir(), "../shared/defaults.json")
	if _, err := config.Load(path); err != nil {
		t.Fatal(err)
	}
}
"#,
            ),
        ],
        "shared/defaults.json",
        "services/billing/located/located_test.go",
    );
}

/// The upward search for `go.mod` written with `filepath.Dir` in the clauses
/// of the `for` statement: only a call in the loop's body counts as a call in
/// a loop.
#[cfg(unix)]
#[test]
fn go_climbing_string_after_dir_calls_in_a_for_clause() {
    assert_climb_selects(
        &[(
            "services/billing/walked/a/b/c/walked_test.go",
            r#"package c

import (
	"os"
	"path/filepath"
	"testing"

	"example.com/billing/config"
)

func moduleRoot(t *testing.T) string {
	wd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	for d := wd; d != filepath.Dir(d); d = filepath.Dir(d) {
		if _, err := os.Stat(filepath.Join(d, "go.mod")); err == nil {
			return d
		}
	}
	t.Fatal("no go.mod")
	return ""
}

func TestShared(t *testing.T) {
	path := filepath.Join(moduleRoot(t), "../../shared/defaults.json")
	if _, err := config.Load(path); err != nil {
		t.Fatal(err)
	}
}
"#,
        )],
        "shared/defaults.json",
        "services/billing/walked/a/b/c/walked_test.go",
    );
}

/// A loop over a table written in its header on several lines: the table's
/// brace ends its line, so it is taken for the loop's body and the body is not.
#[cfg(unix)]
#[test]
fn go_climbing_string_after_a_dir_loop_over_a_table_literal() {
    assert_climb_selects(
        &[(
            "services/billing/tabled/a/b/tabled_test.go",
            r#"package b

import (
	"os"
	"path/filepath"
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	dir, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	for _, step := range []struct{ n int }{
		{1}, {2}, {3},
	} {
		_ = step
		dir = filepath.Dir(dir)
	}
	if _, err := config.Load(filepath.Join(dir, "../../shared/defaults.json")); err != nil {
		t.Fatal(err)
	}
}
"#,
        )],
        "shared/defaults.json",
        "services/billing/tabled/a/b/tabled_test.go",
    );
}

/// The climbing base is a constant of another file of the package that also
/// names a directory (`"../../../fixtures"`): only a string that climbs and
/// names nothing marks the package.
#[cfg(unix)]
#[test]
fn go_climbing_string_on_a_climbing_directory_constant_of_a_sibling_file() {
    assert_climb_selects(
        &[
            (
                "services/billing/sibling/paths.go",
                "package sibling\n\n// Fixtures is the fixtures directory, from this \
                 package.\nconst Fixtures = \"../../../fixtures\"\n",
            ),
            (
                "services/billing/sibling/sibling_test.go",
                r#"package sibling

import (
	"path/filepath"
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	if _, err := config.Load(filepath.Join(Fixtures, "../shared/defaults.json")); err != nil {
		t.Fatal(err)
	}
}
"#,
            ),
        ],
        "shared/defaults.json",
        "services/billing/sibling/sibling_test.go",
    );
}

/// The upward search for `go.mod` is a loop of `filepath.Dir` calls in another
/// file of the package: the loop keeps the plain mark only for its own file.
#[cfg(unix)]
#[test]
fn go_climbing_string_after_a_dir_loop_in_a_sibling_file() {
    assert_climb_selects(
        &[
            (
                "services/billing/rooted/a/b/root_test.go",
                r#"package b

import (
	"os"
	"path/filepath"
	"testing"
)

func moduleRoot(t *testing.T) string {
	dir, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	for {
		if _, err := os.Stat(filepath.Join(dir, "go.mod")); err == nil {
			return dir
		}
		dir = filepath.Dir(dir)
	}
}
"#,
            ),
            (
                "services/billing/rooted/a/b/rooted_test.go",
                r#"package b

import (
	"path/filepath"
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	path := filepath.Join(moduleRoot(t), "../../shared/defaults.json")
	if _, err := config.Load(path); err != nil {
		t.Fatal(err)
	}
}
"#,
            ),
        ],
        "shared/defaults.json",
        "services/billing/rooted/a/b/rooted_test.go",
    );
}

/// The base is a directory below the working directory that is a link to a
/// directory elsewhere in the repository: the path stays below the working
/// directory by its spelling, and the file is elsewhere.
#[cfg(unix)]
#[test]
fn go_climbing_string_on_a_linked_directory_below_the_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("trace_go_climb", dir.path()).unwrap();
    let package = dir.path().join("services/billing/linked");
    fs::create_dir_all(&package).unwrap();
    fs::write(
        package.join("linked_test.go"),
        r#"package linked

import (
	"path/filepath"
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	dir := filepath.Join("data", "cases")
	if _, err := config.Load(filepath.Join(dir, "../defaults.json")); err != nil {
		t.Fatal(err)
	}
}
"#,
    )
    .unwrap();
    std::os::unix::fs::symlink("../../../shared", package.join("data")).unwrap();
    setup::setup_git(dir.path()).unwrap();
    let test = "services/billing/linked/linked_test.go";
    let strict = affected(
        dir.path(),
        &["--changed", "shared/defaults.json", "--strict"],
    );
    assert_selects(&strict, &[test], &[]);
    let selected = affected(dir.path(), &["--changed", "shared/defaults.json"]);
    assert_selects(&selected, &[test], &[]);
}

/// A climbing string whose place is a link (`services/billing/shared` leads to
/// `vendor/shared`): the place it spells is not where it reads.
#[cfg(unix)]
#[test]
fn go_climbing_string_through_a_linked_place() {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("trace_go_climb", dir.path()).unwrap();
    let package = dir.path().join("services/billing/placed");
    fs::create_dir_all(&package).unwrap();
    fs::create_dir_all(dir.path().join("vendor/shared")).unwrap();
    fs::write(dir.path().join("vendor/shared/x.json"), "{}\n").unwrap();
    fs::write(
        package.join("placed_test.go"),
        r#"package placed

import (
	"testing"

	"example.com/billing/config"
)

func TestShared(t *testing.T) {
	if _, err := config.Load("../shared/x.json"); err != nil {
		t.Fatal(err)
	}
}
"#,
    )
    .unwrap();
    std::os::unix::fs::symlink(
        "../../vendor/shared",
        dir.path().join("services/billing/shared"),
    )
    .unwrap();
    setup::setup_git(dir.path()).unwrap();
    let test = "services/billing/placed/placed_test.go";
    let strict = affected(
        dir.path(),
        &["--changed", "vendor/shared/x.json", "--strict"],
    );
    assert_selects(&strict, &[test], &[]);
    let selected = affected(dir.path(), &["--changed", "vendor/shared/x.json"]);
    assert_selects(&selected, &[test], &[]);
}

/// `--strict` opens a read with a computed path: every test that has one is
/// selected, whatever its strings say.
#[cfg(unix)]
#[test]
fn go_climbing_strings_assume_nothing_under_strict() {
    let dir = fixture("trace_go_climb");
    for path in [
        "apps/admin/package.json",
        "services/legacy/shared/defaults.json",
    ] {
        let selected = affected(dir.path(), &["--changed", path, "--strict"]);
        assert_selects(&selected, &[CLIMB_CONFIG, CLIMB_STORE, CLIMB_HARNESS], &[]);
    }
}

// ---------------------------------------------------------------------------
// Selection: the base, unknown tests, the gate, file names.

/// The branch edits `add.js`; `main` later gets the same edit (a cherry-pick,
/// a squash-merged part of a stack). The changes are those since the merge
/// base, and the base's files are read there too, not at `main`'s tip: `add.js`
/// changed, and its tests are selected.
#[cfg(unix)]
#[test]
fn a_base_that_moved_on_is_compared_at_the_merge_base() {
    let dir = fixture("trace_jest");
    let add = dir.path().join("packages/math/src/add.js");
    let edited = "function add(a, b) {\n  return b + a;\n}\n\nmodule.exports = { add };\n";
    git(dir.path(), &["checkout", "--quiet", "-b", "work"]);
    fs::write(&add, edited).unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "work"]);
    git(dir.path(), &["checkout", "--quiet", "main"]);
    fs::write(&add, edited).unwrap();
    git(
        dir.path(),
        &["commit", "--quiet", "-am", "the same edit on main"],
    );
    git(dir.path(), &["checkout", "--quiet", "work"]);

    let selected = affected(dir.path(), &["--base", "main"]);
    assert_selects(&selected, &[JEST_ADD, JEST_TOTAL], &[JEST_GREET]);
}

// ---------------------------------------------------------------------------
// A runner declared in the root manifest alone, and a task's definition in
// `turbo.json`.

/// The jest fixture with jest declared in the root manifest alone and
/// installed there (`node_modules/jest`, which git ignores): the packages
/// run the root's jest.
#[cfg(unix)]
fn root_jest_fixture() -> tempfile::TempDir {
    let dir = fixture("trace_jest");
    let write = |rel: &str, text: &str| {
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        "package.json",
        r#"{
  "name": "trace-jest",
  "private": true,
  "packageManager": "npm@10.5.0",
  "workspaces": ["packages/*"],
  "devDependencies": {
    "jest": "29.7.0"
  }
}
"#,
    );
    for (name, extra) in [
        ("math", ""),
        ("app", ",\n  \"dependencies\": { \"math\": \"*\" }"),
    ] {
        write(
            &format!("packages/{name}/package.json"),
            &format!(
                "{{\n  \"name\": \"{name}\",\n  \"version\": \"1.0.0\",\n  \"private\": true,\n  \
                 \"main\": \"src/index.js\",\n  \"scripts\": {{ \"test\": \"jest\" }}{extra}\n}}\n"
            ),
        );
    }
    write("package-lock.json", &root_jest_lockfile("29.7.0"));
    write(
        "node_modules/jest/package.json",
        "{ \"name\": \"jest\", \"version\": \"29.7.0\", \"main\": \"build/index.js\" }\n",
    );
    write("node_modules/jest/build/index.js", "module.exports = {};\n");
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "jest at the root"]);
    dir
}

/// The lockfile of [`root_jest_fixture`] with jest at `version`.
#[cfg(unix)]
fn root_jest_lockfile(version: &str) -> String {
    format!(
        r#"{{
  "name": "trace-jest",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {{
    "": {{
      "name": "trace-jest",
      "workspaces": ["packages/*"],
      "devDependencies": {{
        "jest": "{version}"
      }}
    }},
    "node_modules/app": {{
      "resolved": "packages/app",
      "link": true
    }},
    "node_modules/jest": {{
      "version": "{version}",
      "resolved": "https://registry.npmjs.org/jest/-/jest-{version}.tgz",
      "dev": true
    }},
    "node_modules/math": {{
      "resolved": "packages/math",
      "link": true
    }},
    "packages/app": {{
      "name": "app",
      "version": "1.0.0",
      "dependencies": {{
        "math": "*"
      }}
    }},
    "packages/math": {{
      "name": "math",
      "version": "1.0.0"
    }}
  }}
}}
"#
    )
}

#[cfg(unix)]
const JEST_ALL: [&str; 4] = [JEST_GREET, JEST_TOTAL, JEST_ADD, JEST_MUL];

/// The selected tests with the kind of their reason, for the working tree
/// against HEAD.
#[cfg(unix)]
fn selected_with_reasons(dir: &Path, args: &[&str]) -> BTreeMap<String, String> {
    let output = trace(
        dir,
        &[&["affected", "--base", "HEAD", "--json"][..], args].concat(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["affectedTests"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["path"].as_str().unwrap().to_owned(),
                item["reason"]["__typename"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// The version of a runner that only the root manifest declares changes: in
/// the lockfile while the installed package is still the old one, in the
/// lockfile with the new one installed, and in the root manifest alone. Each
/// selects the tests of every package that runs the root's jest, also under
/// `--strict`.
#[cfg(unix)]
#[test]
fn a_runner_declared_at_the_root_selects_the_tests_of_the_packages_that_run_it() {
    let dir = root_jest_fixture();
    let restore = || git(dir.path(), &["checkout", "--quiet", "."]);
    let installed = dir.path().join("node_modules/jest/package.json");
    let installed_at = |version: &str| {
        fs::write(
            &installed,
            format!(
                "{{ \"name\": \"jest\", \"version\": \"{version}\", \"main\": \"build/index.js\" \
                 }}\n"
            ),
        )
        .unwrap();
    };
    let all = |selected: &BTreeMap<String, String>, what: &str| {
        assert_eq!(
            selected.keys().map(String::as_str).collect::<Vec<_>>(),
            JEST_ALL,
            "{what}: {selected:?}"
        );
    };
    // Nothing changed: nothing is selected.
    assert!(selected_with_reasons(dir.path(), &[]).is_empty());

    // The lockfile, with the old jest still installed.
    fs::write(
        dir.path().join("package-lock.json"),
        root_jest_lockfile("29.7.1"),
    )
    .unwrap();
    for args in [&[][..], &["--strict"][..]] {
        all(
            &selected_with_reasons(dir.path(), args),
            "the lockfile, not installed",
        );
    }
    // The lockfile, and the new jest installed.
    installed_at("29.7.1");
    all(
        &selected_with_reasons(dir.path(), &[]),
        "the lockfile, installed",
    );
    installed_at("29.7.0");
    restore();

    // The root manifest alone.
    edit(dir.path(), "package.json", "29.7.0", "29.6.0");
    for args in [&[][..], &["--strict"][..]] {
        all(
            &selected_with_reasons(dir.path(), args),
            "the root manifest",
        );
    }
    restore();

    // A package that declares the runner itself does not run the root's: a
    // change of the root manifest's range selects the tests of the others.
    edit(
        dir.path(),
        "packages/math/package.json",
        "\"private\": true,",
        "\"private\": true,\n  \"devDependencies\": { \"jest\": \"28.1.3\" },",
    );
    let nested = dir.path().join("packages/math/node_modules/jest");
    fs::create_dir_all(nested.join("build")).unwrap();
    fs::write(
        nested.join("package.json"),
        "{ \"name\": \"jest\", \"version\": \"28.1.3\", \"main\": \"build/index.js\" }\n",
    )
    .unwrap();
    fs::write(nested.join("build/index.js"), "module.exports = {};\n").unwrap();
    git(
        dir.path(),
        &["commit", "--quiet", "-am", "math has its own jest"],
    );
    edit(dir.path(), "package.json", "29.7.0", "29.6.0");
    let selected = selected_with_reasons(dir.path(), &[]);
    assert_eq!(
        selected.keys().map(String::as_str).collect::<Vec<_>>(),
        [JEST_GREET, JEST_TOTAL],
        "{selected:?}"
    );
}

/// A change of a test task's definition in `turbo.json` (the variables it
/// gets, what it depends on, what it reads) selects the tests the task
/// starts, as `turbo run` runs the task again. A change of another task, or
/// of how turbo shows a run, selects none.
#[cfg(unix)]
#[test]
fn a_changed_task_definition_in_turbo_json_selects_the_tests_of_the_task() {
    let dir = fixture("trace_jest");
    let config = |text: &str| fs::write(dir.path().join("turbo.json"), text).unwrap();
    let task_changed = |what: &str| {
        let selected = selected_with_reasons(dir.path(), &[]);
        assert_eq!(
            selected.keys().map(String::as_str).collect::<Vec<_>>(),
            JEST_ALL,
            "{what}: {selected:?}"
        );
        for (path, reason) in &selected {
            assert_eq!(reason, "TaskChanged", "{what}: {path}");
        }
    };
    let nothing = |what: &str| {
        let selected = selected_with_reasons(dir.path(), &[]);
        assert!(selected.is_empty(), "{what}: {selected:?}");
    };
    let schema = "\"$schema\": \"https://turborepo.dev/schema.json\"";
    for (what, tasks) in [
        ("env", r#""test": { "env": ["API_URL"] }"#),
        ("dependsOn", r#""test": { "dependsOn": ["^build"] }"#),
        ("inputs", r#""test": { "inputs": ["src/**", "test/**"] }"#),
        ("passThroughEnv", r#""test": { "passThroughEnv": ["CI"] }"#),
        (
            "a package's entry",
            r#""test": {}, "math#test": { "env": ["A"] }"#,
        ),
    ] {
        config(&format!(
            "{{\n  {schema},\n  \"tasks\": {{ {tasks} }}\n}}\n"
        ));
        task_changed(what);
    }
    // The variables of every task.
    config(&format!(
        "{{\n  {schema},\n  \"globalEnv\": [\"NODE_ENV\"],\n  \"tasks\": {{ \"test\": {{}} \
         }}\n}}\n"
    ));
    task_changed("globalEnv");
    // The reason names the config.
    let output = trace(dir.path(), &["affected", "--base", "HEAD", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json["affectedTests"]["items"][0]["reason"]["filePath"], "turbo.json",
        "{json}"
    );
    // Another task, formatting, and how turbo shows the run: no test task changed.
    config(&format!(
        "{{\n  {schema},\n  \"tasks\": {{ \"test\": {{}}, \"lint\": {{ \"env\": [\"A\"] }} \
         }}\n}}\n"
    ));
    nothing("another task");
    config(
        "{ \"$schema\": \"https://turbo.build/schema.json\", \"ui\": \"tui\", \"tasks\": { \
         \"test\": {  } } }\n",
    );
    nothing("the schema and the ui");
}

/// The configuration `turbo trace` ships in, in a pull request's CI run: no
/// debug variable, the base from GitHub Actions (`GITHUB_BASE_REF`) resolved by
/// turbo's SCM layer and compared at the merge base, the caches in the user's
/// cache directory, and the graph put into turbo's cache (CI only).
#[cfg(unix)]
#[test]
fn a_pull_request_run_in_the_shipped_configuration() {
    let dir = fixture("trace_jest");
    git(dir.path(), &["checkout", "--quiet", "-b", "work"]);
    edit_mul(dir.path());
    git(dir.path(), &["commit", "--quiet", "-am", "mul"]);
    git(dir.path(), &["checkout", "--quiet", "main"]);
    fs::write(
        dir.path().join("packages/math/src/add.js"),
        "function add(a, b) {\n  return b + a;\n}\n\nmodule.exports = { add };\n",
    )
    .unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "main moves on"]);
    git(dir.path(), &["checkout", "--quiet", "work"]);
    let cache = dir.path().join(".git/turbo-cache");
    let output = trace_with_env(
        dir.path(),
        &["affected", "--cache-dir", cache.to_str().unwrap()],
        &[
            ("CI", "1"),
            ("GITHUB_ACTIONS", "true"),
            ("GITHUB_BASE_REF", "main"),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let selected: BTreeSet<String> = stdout(&output).lines().map(str::to_owned).collect();
    assert_selects(&selected, &[JEST_MUL, JEST_TOTAL], &[JEST_ADD, JEST_GREET]);
    let err = stderr(&output);
    assert!(
        err.contains("Resolved base ref from GitHub Actions event: main"),
        "{err}"
    );
    assert!(err.contains("put the graph of"), "{err}");
    assert_eq!(cached_artifacts(&cache).len(), 1);
    assert!(machine_cache(dir.path()).is_dir());
    assert!(!dir.path().join(".turbo/trace/cache").exists());
}

/// A jest package without a config file (jest's defaults): the selection does
/// not know which files are its tests, so it lists the files that look like
/// tests as `UnknownTest`, which always run. They are in the output, and
/// `--exit-code` says 1 when a test file itself changed.
#[cfg(unix)]
#[test]
fn tests_the_selection_does_not_know_are_reported() {
    let dir = fixture("trace_jest");
    fs::remove_file(dir.path().join("packages/math/jest.config.js")).unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "jest defaults"]);

    fs::write(
        dir.path().join("packages/math/src/add.js"),
        "function add(a, b) {\n  return b + a;\n}\n\nmodule.exports = { add };\n",
    )
    .unwrap();
    let selected = affected(dir.path(), &["--base", "HEAD"]);
    assert_selects(&selected, &[JEST_ADD, JEST_TOTAL], &[]);

    git(dir.path(), &["checkout", "--quiet", "--", "."]);
    fs::write(
        dir.path().join("packages/math/test/add.test.js"),
        "const { add } = require(\"../src/add\");\n\ntest(\"adds\", () => {\n  expect(add(2, \
         2)).toBe(4);\n});\n",
    )
    .unwrap();
    let output = trace(dir.path(), &["affected", "--base", "HEAD", "--exit-code"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "a changed test file is not selected\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
}

/// jest without a config runs its default `testMatch`: every file below
/// `__tests__`, a bare `test.js` and `spec.js`, and `*.test.js` / `*.spec.js`.
/// The selection does not know these as tests, so they are listed as
/// `UnknownTest` (they always run), and `--exit-code` does not say that nothing
/// needs to run.
#[cfg(unix)]
#[test]
fn jest_default_test_files_without_a_config_are_listed() {
    let dir = fixture("trace_jest");
    let math = dir.path().join("packages/math");
    fs::remove_file(math.join("jest.config.js")).unwrap();
    fs::remove_dir_all(math.join("test")).unwrap();
    let shapes = [
        "packages/math/__tests__/sum.js",
        "packages/math/test.js",
        "packages/math/spec.js",
    ];
    for shape in shapes {
        let path = dir.path().join(shape);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            "const { add } = require(\"./src/add\");\n\ntest(\"adds\", () => {\n  expect(add(1, \
             2)).toBe(3);\n});\n",
        )
        .unwrap();
    }
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "jest defaults"]);

    let output = trace(dir.path(), &["affected", "--base", "HEAD", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["affectedTests"]["items"].as_array().unwrap();
    for shape in shapes {
        let item = items.iter().find(|i| i["path"] == shape);
        assert!(
            item.is_some_and(|i| i["reason"]["__typename"] == "UnknownTest"),
            "{shape}: {json}"
        );
    }
    let output = trace(dir.path(), &["affected", "--base", "HEAD", "--exit-code"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "jest's default test files are not run\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let listed: BTreeSet<String> = stdout(&output).lines().map(str::to_owned).collect();
    assert_selects(&listed, &shapes, &[]);
}

/// With the gate off, `turbo trace` is `turbo run trace`, as before the command
/// existed: a repository's task named `trace` runs.
#[test]
fn a_task_named_trace_still_runs_with_the_gate_off() {
    let dir = fixture("trace_jest");
    fs::write(
        dir.path().join("turbo.json"),
        "{\n  \"tasks\": {\n    \"test\": {},\n    \"trace\": {}\n  }\n}\n",
    )
    .unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "a trace task"]);
    let output = run_turbo_with_env(dir.path(), &["trace", "--dry=json"], &[]);
    assert!(
        output.status.success(),
        "`turbo trace --dry=json` (the task) failed\nstderr:\n{}",
        stderr(&output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        json["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.iter().any(|t| t["taskId"] == "math#trace")),
        "{json}"
    );
}

/// With the gate off, run flags before the word (`turbo --filter math trace`,
/// `turbo --no-daemon trace`) make it `turbo run ... trace` too: the task.
#[test]
fn a_task_named_trace_still_runs_after_a_leading_run_flag_with_the_gate_off() {
    let dir = fixture("trace_jest");
    fs::write(
        dir.path().join("turbo.json"),
        "{\n  \"tasks\": {\n    \"test\": {},\n    \"trace\": {}\n  }\n}\n",
    )
    .unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "a trace task"]);
    for args in [
        &["--filter", "math", "trace", "--dry=json"][..],
        &["-F", "math", "trace", "--dry=json"][..],
        &["--no-daemon", "trace", "--dry=json"][..],
    ] {
        let output = run_turbo_with_env(dir.path(), args, &[]);
        assert!(
            output.status.success(),
            "`turbo {args:?}` (the task) failed\nstderr:\n{}",
            stderr(&output)
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            json["tasks"]
                .as_array()
                .is_some_and(|tasks| tasks.iter().any(|t| t["taskId"] == "math#trace")),
            "{json}"
        );
    }
}

/// `affected` lists a test it does not know as `UnknownTest` (it always runs),
/// and `--explain` says the same of that file.
#[cfg(unix)]
#[test]
fn explain_agrees_with_the_selection_on_a_test_it_does_not_know() {
    let dir = fixture("trace_jest");
    fs::remove_file(dir.path().join("packages/math/jest.config.js")).unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "jest defaults"]);

    let selected = affected(dir.path(), &["--base", "HEAD"]);
    assert_selects(&selected, &[JEST_ADD], &[]);
    let output = trace(
        dir.path(),
        &["affected", "--base", "HEAD", "--explain", JEST_ADD],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        !text.contains(&format!("unaffected {JEST_ADD}")),
        "`affected` lists {JEST_ADD}, --explain says:\n{text}"
    );
}

/// A source file whose name starts with a character outside ASCII (`é.js`) is
/// traced like any other.
#[cfg(unix)]
#[test]
fn a_file_name_that_starts_outside_ascii_does_not_crash() {
    let dir = fixture("trace_jest");
    fs::write(
        dir.path().join("packages/app/src/é.js"),
        "module.exports = { v: 1 };\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("packages/app/test/e.test.js"),
        "const p = require(\"../src/é\");\n\ntest(\"p\", () => {\n  expect(p.v).toBe(1);\n});\n",
    )
    .unwrap();
    git(dir.path(), &["add", "-A"]);
    git(
        dir.path(),
        &["commit", "--quiet", "-m", "a name outside ASCII"],
    );
    fs::write(
        dir.path().join("packages/app/src/é.js"),
        "module.exports = { v: 2 };\n",
    )
    .unwrap();
    let selected = affected(dir.path(), &["--base", "HEAD"]);
    assert_selects(&selected, &["packages/app/test/e.test.js"], &[]);
}

/// `require("../src/q?")` loads `q?.js` in Node's CommonJS loader. The
/// resolver reads `?` as the start of a query and looks for `../src/q`, so the
/// test has no reference to the file and an edit of it selects nothing
/// (deleting it does).
#[cfg(unix)]
#[test]
#[ignore = "known gap: a `?` in a CommonJS specifier is read as a query, so an edit of `q?.js` \
            does not select the test that requires it"]
fn a_file_name_with_a_question_mark_is_followed() {
    let dir = fixture("trace_jest");
    fs::write(
        dir.path().join("packages/app/src/q?.js"),
        "module.exports = { v: 1 };\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("packages/app/test/q.test.js"),
        "const p = require(\"../src/q?\");\n\ntest(\"p\", () => {\n  expect(p.v).toBe(1);\n});\n",
    )
    .unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "a question mark"]);
    fs::write(
        dir.path().join("packages/app/src/q?.js"),
        "module.exports = { v: 2 };\n",
    )
    .unwrap();
    let selected = affected(dir.path(), &["--base", "HEAD"]);
    assert_selects(&selected, &["packages/app/test/q.test.js"], &[]);
}

/// The graph is stored under `.turbo`, which a repository ignores: after a run
/// the work tree is clean, so turbo's own `--affected` sees no change.
#[cfg(unix)]
#[test]
fn a_run_leaves_the_work_tree_clean() {
    let dir = fixture("trace_jest");
    affected(dir.path(), &["--base", "HEAD"]);
    let status = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&status.stdout), "");
}

/// There is no configuration file: a `turbotrace.toml` that does not parse is
/// not read, and the command succeeds.
#[cfg(unix)]
#[test]
fn a_configuration_file_is_not_read() {
    let dir = fixture("trace_jest");
    fs::write(dir.path().join("turbotrace.toml"), "this is [not toml\n").unwrap();
    let output = trace(dir.path(), &["affected", "--base", "HEAD"]);
    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn trace_without_a_subcommand_is_an_error_with_the_gate() {
    let dir = fixture("trace_jest");
    let output = trace(dir.path(), &[]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.contains("turbo trace affected") || err.contains("not supported on Windows"),
        "{err}"
    );
}

#[test]
fn run_is_unchanged_by_the_gate() {
    // The gate is not a task-hash input: a dry run hashes the same with it.
    let dir = fixture("trace_jest");
    let hashes = |env: &[(&str, &str)]| {
        let output = run_turbo_with_env(dir.path(), &["run", "test", "--dry=json"], env);
        assert!(output.status.success(), "{}", stderr(&output));
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| {
                (
                    task["taskId"].as_str().unwrap().to_owned(),
                    task["hash"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<BTreeMap<_, _>>()
    };
    let off = hashes(&[]);
    assert!(!off.is_empty());
    assert_eq!(off, hashes(&[GATE]));
}

// ---------------------------------------------------------------------------
// Storage: the graph in `.turbo/trace`, its caches per machine; the graph
// through turbo's cache.

/// A clone of the committed fixture `src` at `dst` (a second checkout of the
/// same commits, as CI makes).
#[cfg(unix)]
fn clone(src: &Path, dst: &Path) {
    let out = std::process::Command::new("git")
        .args(["clone", "--quiet", "--no-hardlinks"])
        .arg(src)
        .arg(dst)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    git(dst, &["config", "user.email", "turbo-test@example.com"]);
    git(dst, &["config", "user.name", "Turbo Test"]);
}

#[cfg(unix)]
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

/// The same edit in any checkout: `mul` changes, with the file's size kept
/// (a stamp cache would only be fooled by a change it cannot see by size).
#[cfg(unix)]
fn edit_mul(root: &Path) {
    let path = root.join("packages/math/src/mul.js");
    let before = fs::read_to_string(&path).unwrap();
    let after = before.replacen("a * b", "b * a", 1);
    assert_ne!(before, after, "the fixture's mul.js changed");
    assert_eq!(before.len(), after.len());
    fs::write(&path, after).unwrap();
}

#[cfg(unix)]
#[test]
fn the_graph_is_in_dot_turbo_and_its_caches_are_not() {
    let dir = fixture("trace_jest");
    affected(dir.path(), &["--changed", "packages/math/src/add.js"]);
    let graph = dir.path().join(".turbo/trace");
    assert!(graph.join("graph.json").is_file());
    assert!(graph.join("store").is_dir());
    let mut names: Vec<String> = fs::read_dir(&graph)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    // Nothing keyed by this machine's file stamps travels with `.turbo`.
    assert_eq!(names, ["graph.json", "store"], "{names:?}");
    assert!(!dir.path().join(".turbotrace").exists());
    // The caches are in the per-machine directory, one per graph directory.
    let caches: Vec<_> = fs::read_dir(machine_cache(dir.path())).unwrap().collect();
    assert_eq!(caches.len(), 1);
    let cache = caches[0].as_ref().unwrap().path();
    // (The walk cache is not written for a tree edited within two seconds.)
    assert!(cache.join("hashes").is_file(), "no hashes in {cache:?}");
    let named = fs::read_to_string(cache.join("graph-dir")).unwrap();
    assert!(named.trim_end().ends_with(".turbo/trace"), "{named}");
}

#[cfg(unix)]
#[test]
fn dot_turbo_restored_into_a_second_checkout_selects_as_a_cold_build() {
    let first = fixture("trace_jest");
    // A graph built in the first checkout, with its working tree edited.
    edit_mul(first.path());
    let in_first = affected(first.path(), &["--base", "HEAD"]);
    assert_selects(&in_first, &[JEST_MUL, JEST_TOTAL], &[JEST_ADD, JEST_GREET]);

    // A second checkout of the same commit, with the first one's `.turbo`
    // (as `actions/cache` restores it) and another edit.
    let second = tempfile::tempdir().unwrap();
    let second = second.path().join("repo");
    clone(first.path(), &second);
    copy_dir(&first.path().join(".turbo"), &second.join(".turbo"));
    fs::write(
        second.join("packages/math/src/add.js"),
        fs::read_to_string(second.join("packages/math/src/add.js"))
            .unwrap()
            .replacen("a + b", "b + a", 1),
    )
    .unwrap();
    let restored = affected(&second, &["--base", "HEAD"]);

    // A third checkout with the same edit and no `.turbo`: the cold build.
    let third = tempfile::tempdir().unwrap();
    let third = third.path().join("repo");
    clone(first.path(), &third);
    fs::copy(
        second.join("packages/math/src/add.js"),
        third.join("packages/math/src/add.js"),
    )
    .unwrap();
    let cold = affected(&third, &["--base", "HEAD"]);
    assert_eq!(restored, cold);
    assert_selects(&cold, &[JEST_ADD, JEST_TOTAL], &[JEST_MUL, JEST_GREET]);
}

/// The local cache's files of the graph keys (`<hash>.tar.zst`).
#[cfg(unix)]
fn cached_artifacts(cache: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(cache)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".tar.zst"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[cfg(unix)]
#[test]
fn the_graph_travels_through_the_turbo_cache() {
    let scratch = tempfile::tempdir().unwrap();
    let cache = scratch.path().join("turbo-cache");
    let cache_arg = cache.to_str().unwrap();

    // CI on `main`: builds the graph and puts it into the cache.
    let main = fixture("trace_jest");
    let output = trace_with_env(
        main.path(),
        &["affected", "--base", "HEAD", "--cache-dir", cache_arg],
        &[("CI", "1")],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("put the graph of"),
        "{}",
        stderr(&output)
    );
    assert_eq!(cached_artifacts(&cache).len(), 1);
    // Once per commit.
    let output = trace_with_env(
        main.path(),
        &["affected", "--base", "HEAD", "--cache-dir", cache_arg],
        &[("CI", "1")],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        !stderr(&output).contains("put the graph"),
        "{}",
        stderr(&output)
    );
    // Not outside CI.
    let other = scratch.path().join("other-cache");
    let output = trace(
        main.path(),
        &[
            "affected",
            "--base",
            "HEAD",
            "--cache-dir",
            other.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(cached_artifacts(&other).is_empty());

    // A fresh clone with a commit of its own on a branch: the graph of the
    // merge base with `main` comes from the cache.
    let fresh = scratch.path().join("fresh");
    clone(main.path(), &fresh);
    git(&fresh, &["checkout", "--quiet", "-b", "feature"]);
    edit_mul(&fresh);
    git(&fresh, &["commit", "--quiet", "-am", "mul"]);
    let output = trace(
        &fresh,
        &["affected", "--base", "main", "--cache-dir", cache_arg],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("restored the graph of"),
        "{}",
        stderr(&output)
    );
    let restored: BTreeSet<String> = stdout(&output).lines().map(str::to_owned).collect();

    // The same commit, cold: another clone, and a cache that holds nothing.
    let cold = scratch.path().join("cold");
    clone(&fresh, &cold);
    git(&cold, &["branch", "--quiet", "main", "origin/main"]);
    let empty = scratch.path().join("empty-cache");
    let output = trace(
        &cold,
        &[
            "affected",
            "--base",
            "main",
            "--cache-dir",
            empty.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!stderr(&output).contains("restored"), "{}", stderr(&output));
    let cold: BTreeSet<String> = stdout(&output).lines().map(str::to_owned).collect();
    assert_eq!(restored, cold);
    assert_selects(&cold, &[JEST_MUL, JEST_TOTAL], &[JEST_ADD, JEST_GREET]);

    // `--cache=local:w` reads nothing: no restore.
    let unread = scratch.path().join("unread");
    clone(&fresh, &unread);
    git(&unread, &["branch", "--quiet", "main", "origin/main"]);
    let output = trace(
        &unread,
        &[
            "affected",
            "--base",
            "main",
            "--cache-dir",
            cache_arg,
            "--cache=local:w",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!stderr(&output).contains("restored"), "{}", stderr(&output));
}

/// A remote cache that holds the artifacts of the local cache directory
/// `cache`, read-only: `HEAD` and `GET /v8/artifacts/<key>` answer for each of
/// them, and everything else is a 404 (also the batched existence query, as on
/// a server without that endpoint).
#[cfg(unix)]
fn remote_cache_of(cache: &Path) -> httpmock::MockServer {
    let server = httpmock::MockServer::start();
    server.mock(|when, then| {
        when.path("/v8/artifacts/status");
        then.status(200)
            .json_body(serde_json::json!({"status": "enabled"}));
    });
    for name in cached_artifacts(cache) {
        let key = name.strip_suffix(".tar.zst").unwrap().to_owned();
        let body = fs::read(cache.join(&name)).unwrap();
        server.mock(|when, then| {
            when.path(format!("/v8/artifacts/{key}"));
            then.status(200).body(body);
        });
    }
    server
}

/// Every `transport.graph` below `root` (the packed graph's name while it is
/// fetched or put), outside `.git`.
#[cfg(unix)]
fn transport_files(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name() != ".git" {
                    walk(root, &path, out);
                }
            } else if entry.file_name() == "transport.graph" {
                out.push(path.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

/// A test that reads every entry of the repository root: any change selects
/// it, also a file added at the root or below `.turbo`.
#[cfg(unix)]
const JEST_ROOT: &str = "packages/app/test/root.test.js";

/// The `trace_jest` fixture as a repository that does not ignore `.turbo`,
/// with [`JEST_ROOT`], committed on `main`.
#[cfg(unix)]
fn fixture_without_dot_turbo_ignored() -> tempfile::TempDir {
    let dir = fixture("trace_jest");
    fs::write(dir.path().join(".gitignore"), "node_modules/\n.npmrc\n").unwrap();
    fs::write(
        dir.path().join(JEST_ROOT),
        "const { readdirSync, readFileSync } = require('fs');\nconst { join } = \
         require('path');\nconst root = join(__dirname, '../../..');\ntest('root', () => {\n  for \
         (const name of readdirSync(root)) {\n    readFileSync(join(root, name));\n  }\n});\n",
    )
    .unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "root listing"]);
    dir
}

/// The selection of `turbo trace <args>` with `env`, which must succeed, and
/// its stderr.
#[cfg(unix)]
#[track_caller]
fn selected(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (Vec<String>, String) {
    let output = trace_with_env(dir, args, env);
    assert!(output.status.success(), "{}", stderr(&output));
    (
        stdout(&output).lines().map(str::to_owned).collect(),
        stderr(&output),
    )
}

/// The graph of the merge base comes from the remote cache into the graph
/// directory, is installed, and is gone afterwards: the packed graph is in no
/// place of the working tree, and is no change of the repository, which here
/// does not ignore `.turbo`.
#[cfg(unix)]
#[test]
fn the_graph_from_the_remote_cache_is_installed_and_is_not_a_change() {
    let scratch = tempfile::tempdir().unwrap();
    let cache = scratch.path().join("turbo-cache");
    let none = Vec::<String>::new();

    // CI on `main` builds the graph and puts it into the cache.
    let main = fixture_without_dot_turbo_ignored();
    let (tests, err) = selected(
        main.path(),
        &[
            "affected",
            "--base",
            "HEAD",
            "--cache-dir",
            cache.to_str().unwrap(),
        ],
        &[("CI", "1")],
    );
    assert!(err.contains("put the graph of"), "{err}");
    assert_eq!(tests, none);
    assert_eq!(transport_files(main.path()), none);

    // The same artifacts in a remote cache, and a fresh clone that reads only
    // that cache, on a branch with a commit that changes no file.
    let server = remote_cache_of(&cache);
    let api = server.base_url();
    let remote = [
        ("TURBO_API", api.as_str()),
        ("TURBO_TOKEN", "token"),
        ("TURBO_TEAM", "team"),
    ];
    let fresh = scratch.path().join("fresh");
    clone(main.path(), &fresh);
    git(&fresh, &["checkout", "--quiet", "-b", "feature"]);
    git(
        &fresh,
        &["commit", "--quiet", "--allow-empty", "-m", "nothing"],
    );
    let args = ["affected", "--base", "main", "--cache=remote:r"];
    let (tests, err) = selected(&fresh, &args, &remote);
    assert_eq!(tests, none, "{err}");
    assert_eq!(transport_files(&fresh), none);
    assert!(err.contains("restored the graph of"), "{err}");
    // A second run in the same checkout finds the graph.
    let (tests, err) = selected(&fresh, &args, &remote);
    assert_eq!(tests, none, "{err}");
    assert!(!err.contains("restored"), "{err}");

    // A packed graph that an interrupted run left in the graph directory is
    // no change either.
    fs::write(fresh.join(".turbo/trace/transport.graph"), "left behind\n").unwrap();
    let (tests, err) = selected(&fresh, &args, &remote);
    assert_eq!(tests, none, "{err}");
}

/// What the graph's transport writes into turbo's local cache directory is no
/// change of a repository that does not ignore `.turbo`: the entry CI puts
/// there, and the entry a fetch from the remote cache leaves there.
#[cfg(unix)]
#[test]
fn the_cache_entries_of_the_graph_are_not_a_change() {
    let none = Vec::<String>::new();
    let main = fixture_without_dot_turbo_ignored();
    let args = ["affected", "--base", "HEAD"];
    let (tests, err) = selected(main.path(), &args, &[("CI", "1")]);
    assert!(err.contains("put the graph of"), "{err}");
    assert_eq!(tests, none);
    let cache = main.path().join(".turbo/cache");
    assert_eq!(cached_artifacts(&cache).len(), 1);
    // The cache entry is there now, untracked.
    let (tests, err) = selected(main.path(), &args, &[("CI", "1")]);
    assert_eq!(tests, none, "{err}");

    // A fresh clone fetches from the remote cache, and the local cache takes
    // the entry before the changes are read.
    let server = remote_cache_of(&cache);
    let api = server.base_url();
    let remote = [
        ("TURBO_API", api.as_str()),
        ("TURBO_TOKEN", "token"),
        ("TURBO_TEAM", "team"),
    ];
    let scratch = tempfile::tempdir().unwrap();
    let fresh = scratch.path().join("fresh");
    clone(main.path(), &fresh);
    git(&fresh, &["checkout", "--quiet", "-b", "feature"]);
    git(
        &fresh,
        &["commit", "--quiet", "--allow-empty", "-m", "nothing"],
    );
    let args = ["affected", "--base", "main", "--cache=local:rw,remote:r"];
    let (tests, err) = selected(&fresh, &args, &remote);
    assert!(err.contains("restored the graph of"), "{err}");
    assert_eq!(cached_artifacts(&fresh.join(".turbo/cache")).len(), 1);
    assert_eq!(tests, none, "{err}");

    // Another file in the cache directory is a change.
    fs::write(fresh.join(".turbo/cache/notes.txt"), "n\n").unwrap();
    let (tests, _) = selected(&fresh, &args, &remote);
    assert_eq!(tests, [JEST_ROOT]);
}

/// A file of the repository that is named like a cache entry, in turbo's cache
/// directory, is a file like any other: only the entries git does not track
/// are left out of the changes.
#[cfg(unix)]
#[test]
fn a_tracked_file_named_like_a_cache_entry_is_a_change() {
    let none = Vec::<String>::new();
    let main = fixture_without_dot_turbo_ignored();
    let entry = ".turbo/cache/0123456789abcdef-meta.json";
    let args = ["affected", "--base", "main"];
    git(main.path(), &["checkout", "--quiet", "-b", "feature"]);
    let (tests, err) = selected(main.path(), &args, &[]);
    assert_eq!(tests, none, "{err}");

    // Untracked, it is an entry the cache wrote.
    fs::create_dir_all(main.path().join(".turbo/cache")).unwrap();
    fs::write(main.path().join(entry), "{}\n").unwrap();
    let (tests, err) = selected(main.path(), &args, &[]);
    assert_eq!(tests, none, "{err}");

    // Added to the index, and committed, it is a file of the repository.
    git(main.path(), &["add", "-f", entry]);
    let (tests, err) = selected(main.path(), &args, &[]);
    assert_eq!(tests, [JEST_ROOT], "{err}");
    git(main.path(), &["commit", "--quiet", "-m", "a fixture"]);
    let (tests, err) = selected(main.path(), &args, &[]);
    assert_eq!(tests, [JEST_ROOT], "{err}");

    // Tracked at the base only (the branch removed it), and written again: the
    // file of the base changed.
    git(main.path(), &["checkout", "--quiet", "main"]);
    git(main.path(), &["merge", "--quiet", "--ff-only", "feature"]);
    git(main.path(), &["checkout", "--quiet", "feature"]);
    git(main.path(), &["rm", "--quiet", entry]);
    git(main.path(), &["commit", "--quiet", "-m", "no fixture"]);
    fs::create_dir_all(main.path().join(".turbo/cache")).unwrap();
    fs::write(main.path().join(entry), "{\"changed\": true}\n").unwrap();
    let (tests, err) = selected(main.path(), &args, &[]);
    assert_eq!(tests, [JEST_ROOT], "{err}");
}

/// A package whose runner the trace does not cover (mocha): its test task runs
/// whole, and says so.
#[cfg(unix)]
#[test]
fn a_task_of_a_runner_the_trace_does_not_cover_runs_whole() {
    let dir = fixture("trace_jest");
    let math = dir.path().join("packages/math/package.json");
    let manifest = fs::read_to_string(&math).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    json["scripts"]["test"] = "mocha".into();
    fs::write(&math, serde_json::to_string_pretty(&json).unwrap()).unwrap();
    fs::remove_file(dir.path().join("packages/math/jest.config.js")).unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "mocha"]);
    fs::write(
        dir.path().join("packages/app/src/greet.js"),
        fs::read_to_string(dir.path().join("packages/app/src/greet.js")).unwrap() + "\n",
    )
    .unwrap();
    let output = trace(dir.path(), &["affected", "--base", "HEAD", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let tasks: Vec<&str> = json["uncoveredTasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["task"].as_str().unwrap())
        .collect();
    assert_eq!(tasks, ["math#test"], "{json}");
    let output = trace(dir.path(), &["affected", "--base", "HEAD", "--exit-code"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("math#test runs whole"),
        "{}",
        stderr(&output)
    );
}

/// A file that looks like a test but that the package's jest config leaves
/// out of `testMatch` is not known to be no test: it is listed.
#[cfg(unix)]
#[test]
fn a_test_file_outside_the_configured_pattern_is_listed() {
    let dir = fixture("trace_jest");
    let config = dir.path().join("packages/math/jest.config.js");
    let text = fs::read_to_string(&config).unwrap();
    let text = text.replacen("test/**/*.test.js", "test/add.test.js", 1);
    fs::write(&config, text).unwrap();
    git(
        dir.path(),
        &["commit", "--quiet", "-am", "narrow testMatch"],
    );
    fs::write(
        dir.path().join(JEST_MUL),
        fs::read_to_string(dir.path().join(JEST_MUL)).unwrap() + "\n",
    )
    .unwrap();
    let output = trace(dir.path(), &["affected", "--base", "HEAD", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mul = json["affectedTests"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["path"] == JEST_MUL)
        .cloned();
    assert!(mul.is_some(), "{json}");
}

/// `--tests` takes the frameworks `turbo trace` lists tests of; any other is an
/// error (exit code 2 under `--exit-code`), never an empty selection.
#[cfg(unix)]
#[test]
fn tests_takes_only_the_frameworks_it_supports() {
    let dir = fixture("trace_jest");
    for framework in ["playwright", "pytest", "mocha"] {
        let output = trace(
            dir.path(),
            &["affected", "--changed", JEST_MUL, "--tests", framework],
        );
        assert!(!output.status.success(), "--tests {framework} succeeded");
        assert!(
            stderr(&output).contains("unknown test framework"),
            "{}",
            stderr(&output)
        );
        let output = trace(
            dir.path(),
            &[
                "affected",
                "--changed",
                JEST_MUL,
                "--tests",
                framework,
                "--exit-code",
            ],
        );
        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    }
    let selected = affected(dir.path(), &["--changed", JEST_MUL, "--tests", "jest"]);
    assert_selects(&selected, &[JEST_MUL], &[JEST_ADD]);
}

/// pytest is no framework `turbo trace` lists tests of: a task that starts it
/// runs whole, and says so (also when every framework is asked for).
#[cfg(unix)]
#[test]
fn a_pytest_task_runs_whole() {
    let dir = fixture("trace_jest");
    let math = dir.path().join("packages/math/package.json");
    let manifest = fs::read_to_string(&math).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    json["scripts"]["test"] = "pytest".into();
    fs::write(&math, serde_json::to_string_pretty(&json).unwrap()).unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "pytest"]);
    let selection = affected_json(dir.path(), &["--changed", "packages/app/src/greet.js"]);
    assert_eq!(selection.uncovered, ["math#test"]);
}

/// turbo's native packages (`experimentalCargoWorkspaces`,
/// `experimentalPythonWorkspaces`): a crate's tests are those of the crate's
/// `test` task, and the `test` task of a uv project that declares pytest runs
/// whole.
#[cfg(unix)]
#[test]
fn native_packages_have_their_test_tasks() {
    let dir = fixture("cargo_monorepo");
    fs::create_dir_all(dir.path().join("crates/lib-a/tests")).unwrap();
    fs::write(
        dir.path().join("crates/lib-a/tests/it.rs"),
        "#[test]\nfn it() {}\n",
    )
    .unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "a test"]);
    let selection = affected_json(dir.path(), &["--changed", "crates/lib-a/src/lib.rs"]);
    assert_eq!(
        selection
            .tests
            .get("crates/lib-a/tests/it.rs")
            .map(String::as_str),
        Some("lib-a#test"),
        "{:?}",
        selection.tests
    );
    assert!(selection.uncovered.is_empty(), "{:?}", selection.uncovered);

    let dir = fixture("uv_monorepo");
    let app = dir.path().join("python/py-app/pyproject.toml");
    fs::write(
        &app,
        fs::read_to_string(&app).unwrap() + "\n[dependency-groups]\ndev = [\"pytest\"]\n",
    )
    .unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "pytest"]);
    let selection = affected_json(
        dir.path(),
        &["--changed", "python/py-app/src/py_app/__init__.py"],
    );
    assert_eq!(selection.uncovered, ["py-app#test"]);
}

// ---------------------------------------------------------------------------
// Gate on: package scripts that start `go test` (`trace_go_scripts`).
//
// Each service's `test` script starts `go test` another way: `cd app && go
// test ./...` (`billing`), `go -C engine test -race ./...` (`search`),
// `gotestsum … -- -tags=integration ./...` (`queue`, with a module of its own
// in `tools`), `go test ./one/... ./two/...` over a `go.work` (`batch`), a
// shell script file (`mail`) and one without an extension (`ops`). The root's
// `test` script is `turbo run test`, and `tools/lint` is a module in the root
// package.

/// One selected test of `--json`: its package, its task (empty: none) and the
/// type of its reason.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct Row {
    package: String,
    task: String,
    reason: String,
}

#[cfg(unix)]
fn row(package: &str, task: &str, reason: &str) -> Row {
    Row {
        package: package.to_owned(),
        task: task.to_owned(),
        reason: reason.to_owned(),
    }
}

/// `turbo trace affected --json <args>`: the selected tests by path.
#[cfg(unix)]
fn affected_rows(dir: &Path, args: &[&str]) -> BTreeMap<String, Row> {
    let mut words = vec!["affected", "--json"];
    words.extend_from_slice(args);
    let output = trace(dir, &words);
    assert!(
        output.status.success(),
        "turbo trace {words:?} failed\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["uncoveredTasks"]["length"], 0, "{json}");
    json["affectedTests"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["path"].as_str().unwrap().to_owned(),
                Row {
                    package: item["package"].as_str().unwrap().to_owned(),
                    task: item["task"].as_str().unwrap_or_default().to_owned(),
                    reason: item["reason"]["__typename"].as_str().unwrap().to_owned(),
                },
            )
        })
        .collect()
}

#[cfg(unix)]
fn rows(expected: &[(&str, Row)]) -> BTreeMap<String, Row> {
    expected
        .iter()
        .map(|(path, r)| ((*path).to_owned(), row(&r.package, &r.task, &r.reason)))
        .collect()
}

/// Replaces `from` with `to` in the file at `rel`, which has it once.
#[cfg(unix)]
fn edit(root: &Path, rel: &str, from: &str, to: &str) {
    let path = root.join(rel);
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text.matches(from).count(), 1, "{rel}: {from}");
    fs::write(&path, text.replace(from, to)).unwrap();
}

/// A Go test belongs to turbo's package around it, and its task is the script
/// of that package that starts it: also where the script runs `go test` in a
/// directory below the package, which is the Go module.
#[cfg(unix)]
#[test]
fn a_go_test_has_the_task_of_the_script_that_starts_it() {
    let dir = fixture("trace_go_scripts");
    for (changed, test, package) in [
        (
            "services/billing/app/invoice/invoice.go",
            "services/billing/app/invoice/invoice_test.go",
            "billing",
        ),
        (
            "services/search/engine/index/index.go",
            "services/search/engine/index/index_test.go",
            "search",
        ),
        (
            "services/queue/worker/worker.go",
            "services/queue/worker/worker_test.go",
            "queue",
        ),
        (
            "services/batch/two/two.go",
            "services/batch/two/two_test.go",
            "batch",
        ),
        (
            "services/mail/smtp/smtp.go",
            "services/mail/smtp/smtp_test.go",
            "mail",
        ),
        // A script file that is not read command by command: its text names
        // `go test`.
        ("services/ops/ops.go", "services/ops/ops_test.go", "ops"),
    ] {
        assert_eq!(
            affected_rows(dir.path(), &["--changed", changed]),
            rows(&[(
                test,
                row(package, &format!("{package}#test"), "FileChanged")
            )]),
            "{changed}"
        );
        // The filter keeps the tests of the package it names.
        assert_eq!(
            affected(dir.path(), &["--changed", changed, "--filter", package]),
            BTreeSet::from([test.to_owned()]),
            "{changed}"
        );
    }
    // `./...` stays in its module: no script starts the tests of the module
    // below the package's.
    assert_eq!(
        affected_rows(dir.path(), &["--changed", "services/queue/tools/tools.go"]),
        rows(&[(
            "services/queue/tools/tools_test.go",
            row("queue", "", "FileChanged")
        )])
    );
    // The root's `turbo run test` starts the scripts of the other packages:
    // their tests are not the root script's, and no script tests the module in
    // the root package.
    assert_eq!(
        affected_rows(dir.path(), &["--changed", "tools/lint/lint.go"]),
        rows(&[("tools/lint/lint_test.go", row("//", "", "FileChanged"))])
    );
}

/// A script whose text changed can run its tests another way: every test it
/// starts is selected, and no test of another script.
#[cfg(unix)]
#[test]
fn a_changed_script_selects_the_tests_it_starts() {
    let dir = fixture("trace_go_scripts");
    let changed = |package: &str| row(package, &format!("{package}#test"), "TaskChanged");
    for (package, from, to, tests) in [
        (
            "billing",
            "go test ./...",
            "go test -race ./...",
            [
                "services/billing/app/billing_test.go",
                "services/billing/app/invoice/invoice_test.go",
            ],
        ),
        (
            "search",
            "-race",
            "-race -count=1",
            [
                "services/search/engine/index/index_test.go",
                "services/search/engine/search_test.go",
            ],
        ),
        (
            "queue",
            "-tags=integration",
            "-tags=integration,slow",
            [
                "services/queue/queue_test.go",
                "services/queue/worker/worker_test.go",
            ],
        ),
        (
            "batch",
            "go test",
            "go test -short",
            [
                "services/batch/one/one_test.go",
                "services/batch/two/two_test.go",
            ],
        ),
        (
            "mail",
            "./scripts/test.sh",
            "./scripts/test.sh --verbose",
            [
                "services/mail/mail_test.go",
                "services/mail/smtp/smtp_test.go",
            ],
        ),
    ] {
        let manifest = format!("services/{package}/package.json");
        edit(dir.path(), &manifest, from, to);
        let expected = rows(&[(tests[0], changed(package)), (tests[1], changed(package))]);
        assert_eq!(
            affected_rows(dir.path(), &["--base", "HEAD"]),
            expected,
            "{package}"
        );
        // Without a base revision to compare with, the scripts of a changed
        // manifest count as changed (a test next to the manifest is selected
        // as a reader of its directory already).
        git(dir.path(), &["checkout", "--quiet", "--", &manifest]);
        let selected = affected_rows(dir.path(), &["--changed", &manifest]);
        assert_eq!(
            selected.keys().collect::<Vec<_>>(),
            expected.keys().collect::<Vec<_>>(),
            "{package}"
        );
        assert!(
            selected
                .values()
                .all(|r| r.task == format!("{package}#test")),
            "{package}: {selected:?}"
        );
    }

    // Another field of the manifest starts no test differently.
    edit(
        dir.path(),
        "services/billing/package.json",
        "\"version\": \"1.0.0\"",
        "\"version\": \"1.0.1\"",
    );
    assert_eq!(
        affected_rows(dir.path(), &["--base", "HEAD"]),
        BTreeMap::new()
    );
    git(dir.path(), &["checkout", "--quiet", "--", "."]);

    // The shell script file a script runs is the script's command too.
    edit(
        dir.path(),
        "services/mail/scripts/test.sh",
        "go test ./...",
        "go test -race ./...",
    );
    assert_eq!(
        affected_rows(dir.path(), &["--base", "HEAD"]),
        rows(&[
            ("services/mail/mail_test.go", changed("mail")),
            ("services/mail/smtp/smtp_test.go", changed("mail")),
        ])
    );
}

/// The same for a JavaScript runner: `jest` that becomes `jest --ci`.
#[cfg(unix)]
#[test]
fn a_changed_jest_script_selects_the_tests_it_starts() {
    let dir = fixture("trace_jest");
    edit(
        dir.path(),
        "packages/math/package.json",
        "\"test\": \"jest\"",
        "\"test\": \"jest --ci\"",
    );
    let changed = row("math", "math#test", "TaskChanged");
    assert_eq!(
        affected_rows(dir.path(), &["--base", "HEAD"]),
        rows(&[
            (JEST_ADD, row("math", "math#test", "TaskChanged")),
            (JEST_MUL, changed),
        ])
    );
}

// ---------------------------------------------------------------------------
// The Node.js test runner (`node --test`).

const NODE_ADD: &str = "packages/math/test/add.test.js";
const NODE_MUL: &str = "packages/math/test/mul.test.js";
const NODE_INDEX: &str = "packages/math/src/index_test.js";
const NODE_SLUG: &str = "packages/text/src/slug.test.ts";
const NODE_TITLE: &str = "packages/text/src/nested/title.test.ts";
const NODE_SLUG_E2E: &str = "packages/text/e2e/slug.spec.ts";
const NODE_BUILT: &str = "packages/built/src/id.test.ts";
const NODE_COMPUTED: &str = "packages/computed/test/one.test.js";

/// The selection of the Node.js test runner fixture without the files it
/// always lists: the tests of the two packages whose runs are not mapped.
#[cfg(unix)]
fn node_selection(dir: &Path, args: &[&str]) -> JsonSelection {
    let mut selection = affected_json(dir, args);
    for always in [NODE_BUILT, NODE_COMPUTED] {
        assert!(
            selection.tests.remove(always).is_some(),
            "{always} is not listed: {:?}",
            selection.tests
        );
    }
    selection
}

#[cfg(unix)]
fn expect_tests(selection: &JsonSelection, expected: &[(&str, &str)]) {
    let got: Vec<(&str, &str)> = selection
        .tests
        .iter()
        .map(|(path, task)| (path.as_str(), task.as_str()))
        .collect();
    assert_eq!(got, expected);
}

/// A run without file arguments takes the runner's default patterns below the
/// package, a run with a quoted glob the files the glob names: each file is a
/// test with a verdict of its own, of the task whose script names it.
#[cfg(unix)]
#[test]
fn node_test_files_are_the_tests_of_the_script_that_names_them() {
    let dir = fixture("trace_node_test");
    let selection = node_selection(dir.path(), &["--changed", "packages/math/src/mul.js"]);
    expect_tests(
        &selection,
        &[(NODE_INDEX, "math#test"), (NODE_MUL, "math#test")],
    );
    let selection = node_selection(dir.path(), &["--changed", "packages/text/src/slug.ts"]);
    expect_tests(
        &selection,
        &[
            (NODE_SLUG_E2E, "text#test:e2e"),
            (NODE_SLUG, "text#test"),
            (NODE_HEADING, "web#test"),
        ],
    );
    let selection = node_selection(dir.path(), &["--changed", "packages/text/src/title.ts"]);
    expect_tests(&selection, &[(NODE_TITLE, "text#test")]);
    // The tasks of the mapped runs are covered.
    assert_eq!(selection.uncovered, ["built#test", "computed#test"]);
    // The framework has a name for `--tests`.
    let selected = affected(
        dir.path(),
        &[
            "--changed",
            "packages/math/src/add.js",
            "--tests",
            "node-test",
        ],
    );
    assert_selects(&selected, &[NODE_ADD, NODE_MUL, NODE_INDEX], &[NODE_SLUG]);
}

/// What a run loads before every test (`--import`), the env file it reads and
/// a test's snapshot file are inputs of the tests of that run, and of no test
/// of another run of the package.
#[cfg(unix)]
#[test]
fn node_test_preloads_env_files_and_snapshots_are_inputs() {
    let dir = fixture("trace_node_test");
    // A module the preload imports.
    let selection = node_selection(dir.path(), &["--changed", "packages/text/test/locale.mjs"]);
    expect_tests(
        &selection,
        &[(NODE_TITLE, "text#test"), (NODE_SLUG, "text#test")],
    );
    let selection = node_selection(dir.path(), &["--changed", "packages/text/test/setup.mjs"]);
    expect_tests(
        &selection,
        &[(NODE_TITLE, "text#test"), (NODE_SLUG, "text#test")],
    );
    let selected = affected(dir.path(), &["--changed", "packages/text/.env.test"]);
    assert_selects(&selected, &[NODE_TITLE, NODE_SLUG], &[NODE_ADD]);
    let selection = node_selection(
        dir.path(),
        &["--changed", "packages/text/src/slug.test.ts.snapshot"],
    );
    expect_tests(&selection, &[(NODE_SLUG, "text#test")]);
}

/// The command of a script that starts tests is part of how they run: an edit
/// of the script selects the tests the script runs, and no test of another
/// package.
#[cfg(unix)]
#[test]
fn an_edited_test_script_selects_the_tests_it_runs() {
    let dir = fixture("trace_jest");
    let math = dir.path().join("packages/math/package.json");
    let manifest = fs::read_to_string(&math).unwrap();
    assert!(manifest.contains("\"test\": \"jest\""), "{manifest}");
    fs::write(
        &math,
        manifest.replace("\"test\": \"jest\"", "\"test\": \"jest --runInBand\""),
    )
    .unwrap();
    let selected = affected(dir.path(), &["--base", "HEAD"]);
    assert_selects(&selected, &[JEST_ADD, JEST_MUL], &[JEST_GREET]);
}

/// A runner started as a file of `node` (`node ./node_modules/.bin/jest`) is
/// no run of the Node.js test runner: no file becomes a `node-test` test, and
/// the script's task is not reported as one that starts it.
#[cfg(unix)]
#[test]
fn a_runner_started_as_a_node_script_is_no_node_test_run() {
    let dir = fixture("trace_jest");
    let math = dir.path().join("packages/math/package.json");
    let manifest = fs::read_to_string(&math).unwrap();
    fs::write(
        &math,
        manifest.replace(
            "\"test\": \"jest\"",
            "\"test\": \"node ./node_modules/.bin/jest\"",
        ),
    )
    .unwrap();
    git(
        dir.path(),
        &["commit", "--quiet", "-am", "jest as a node script"],
    );
    let output = trace(dir.path(), &["affected", "--changed", JEST_MUL, "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["affectedTests"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{json}");
    assert_eq!(items[0]["path"], JEST_MUL);
    assert_eq!(items[0]["framework"], "jest", "{json}");
    assert_eq!(json["uncoveredTasks"]["length"], 0, "{json}");
}

/// The text of the script is how its tests run: an edit selects the tests of
/// that run.
#[cfg(unix)]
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
    let selection = node_selection(dir.path(), &["--base", "HEAD"]);
    expect_tests(
        &selection,
        &[(NODE_TITLE, "text#test"), (NODE_SLUG, "text#test")],
    );
}

/// A run whose files are build outputs (`tsc && node --test dist/...`) or are
/// named by the environment is not mapped to files: its task runs whole, and
/// the files that look like its tests are always listed.
#[cfg(unix)]
#[test]
fn node_test_runs_that_are_not_mapped_run_whole() {
    let dir = fixture("trace_node_test");
    let output = trace(
        dir.path(),
        &[
            "affected",
            "--changed",
            "packages/math/src/add.js",
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let uncovered: Vec<(&str, &str)> = json["uncoveredTasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["task"].as_str().unwrap(),
                t["description"].as_str().unwrap(),
            )
        })
        .collect();
    let why = "starts the Node.js test runner in a way the trace cannot map to test files";
    assert_eq!(uncovered, [("built#test", why), ("computed#test", why)]);
    for path in [NODE_BUILT, NODE_COMPUTED] {
        let item = json["affectedTests"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["path"] == path)
            .unwrap_or_else(|| panic!("{path} is not listed: {json}"));
        assert_eq!(item["reason"]["__typename"], "UnknownTest", "{item}");
    }

    // The same files named from another task's output directory, with no build in
    // the script itself: none of them is a test the trace knows.
    let built = dir.path().join("packages/built/package.json");
    let manifest = fs::read_to_string(&built).unwrap();
    fs::write(
        &built,
        manifest.replace("tsc -p tsconfig.json && node --test", "node --test"),
    )
    .unwrap();
    git(
        dir.path(),
        &["commit", "--quiet", "-am", "test after build"],
    );
    let output = trace(
        dir.path(),
        &[
            "affected",
            "--changed",
            "packages/math/src/add.js",
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let built = json["uncoveredTasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["task"] == "built#test")
        .unwrap_or_else(|| panic!("built#test is covered: {json}"));
    assert!(
        built["description"]
            .as_str()
            .unwrap()
            .contains("names no source file the trace knows as a test"),
        "{built}"
    );
}

/// A root jest config whose default patterns also match the files of a
/// `node --test` run: the files are tests of both runners. The run's task is
/// the one named for them, and it is covered by the Node.js test runner's
/// tests alone: a selection of jest tests only cannot speak for it.
#[cfg(unix)]
#[test]
fn node_test_files_that_jest_also_claims_keep_the_task_of_their_run() {
    let dir = fixture("trace_node_test");
    fs::write(dir.path().join("jest.config.js"), "module.exports = {};\n").unwrap();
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
    git(dir.path(), &["add", "-A"]);
    git(
        dir.path(),
        &["commit", "--quiet", "-m", "a root jest config"],
    );
    let selection = affected_json(dir.path(), &["--changed", "packages/math/src/mul.js"]);
    assert_eq!(
        selection.tests[NODE_MUL], "math#test",
        "{:?}",
        selection.tests
    );
    assert_eq!(selection.tests[NODE_INDEX], "math#test");
    assert!(!selection.tests.contains_key(NODE_ADD));
    assert_eq!(selection.uncovered, ["built#test", "computed#test"]);
    // Asked for jest alone, the run's task is not covered.
    let selection = affected_json(
        dir.path(),
        &["--changed", "packages/math/src/mul.js", "--tests", "jest"],
    );
    assert!(
        selection.tests.contains_key(NODE_MUL),
        "{:?}",
        selection.tests
    );
    assert!(
        selection.uncovered.contains(&"math#test".to_owned()),
        "{:?}",
        selection.uncovered
    );
}

// ---------------------------------------------------------------------------
// The framework of an item.

/// The items of a `--json` document as (path, framework, task).
#[cfg(unix)]
fn framework_items(dir: &Path, args: &[&str]) -> Vec<(String, String, String)> {
    let mut words = vec!["affected", "--json"];
    words.extend_from_slice(args);
    let output = trace(dir, &words);
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["affectedTests"]["items"].as_array().unwrap();
    assert_eq!(json["affectedTests"]["length"], items.len());
    items
        .iter()
        .map(|item| {
            assert!(item.get("framework").is_some(), "no framework key: {item}");
            let text = |key: &str| item[key].as_str().unwrap_or("-").to_owned();
            (text("path"), text("framework"), text("task"))
        })
        .collect()
}

/// Every item says which framework's run takes the file as a test; a file no
/// framework lists has none.
#[cfg(unix)]
#[test]
fn json_items_name_their_framework() {
    let dir = fixture("trace_jest");
    let items = framework_items(dir.path(), &["--changed", JEST_MUL]);
    assert_eq!(
        items,
        [(
            JEST_MUL.to_owned(),
            "jest".to_owned(),
            "math#test".to_owned()
        )]
    );
    let dir = fixture("trace_vitest");
    let items = framework_items(dir.path(), &["--changed", VITEST_CLAMP]);
    assert_eq!(
        items,
        [(
            VITEST_CLAMP.to_owned(),
            "vitest".to_owned(),
            "core#test".to_owned()
        )]
    );
    let dir = fixture("trace_node_test");
    let items = framework_items(dir.path(), &["--changed", "packages/text/src/title.ts"]);
    let item = |path: &str, framework: &str, task: &str| {
        (path.to_owned(), framework.to_owned(), task.to_owned())
    };
    assert_eq!(
        items,
        [
            item(NODE_BUILT, "-", "built#test"),
            item(NODE_COMPUTED, "-", "computed#test"),
            item(NODE_TITLE, "node-test", "text#test"),
        ]
    );
    // `--explain` says it too.
    let output = trace(
        dir.path(),
        &[
            "affected",
            "--changed",
            "packages/text/src/title.ts",
            "--explain",
            NODE_TITLE,
            NODE_SLUG,
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert_eq!(
        text.matches("  a test of: node-test\n").count(),
        2,
        "{text}"
    );
}

/// A file that two frameworks take is one item per framework, each with the
/// task of that framework's run, and one line in text mode: a consumer that
/// starts one runner filters the items by `framework`.
#[cfg(unix)]
#[test]
fn a_file_two_frameworks_take_is_one_item_per_framework() {
    let dir = fixture("trace_node_test");
    fs::write(dir.path().join("jest.config.js"), "module.exports = {};\n").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(
        dir.path(),
        &["commit", "--quiet", "-m", "a root jest config"],
    );
    let items = framework_items(dir.path(), &["--changed", NODE_MUL]);
    let item = |path: &str, framework: &str, task: &str| {
        (path.to_owned(), framework.to_owned(), task.to_owned())
    };
    assert_eq!(
        items,
        [
            item(NODE_MUL, "jest", "-"),
            item(NODE_MUL, "node-test", "math#test"),
        ]
    );
    let selected = trace(dir.path(), &["affected", "--changed", NODE_MUL]);
    assert_eq!(stdout(&selected), format!("{NODE_MUL}\n"));
}

// ---------------------------------------------------------------------------
// Bins that forward their arguments.

const NODE_HEADING: &str = "packages/web/src/heading.test.ts";
const VITEST_LABEL: &str = "packages/ui/test/label.test.ts";

/// A first-party bin that starts the program named by its first argument with
/// the rest is a prefix of the command: `tool-run node --test ...` and
/// `tool-run vitest run` are the runs behind it, and their tasks are covered.
#[cfg(unix)]
#[test]
fn a_bin_that_forwards_its_arguments_is_a_prefix_of_the_command() {
    let dir = fixture("trace_node_test");
    let selection = node_selection(dir.path(), &["--changed", "packages/web/src/heading.ts"]);
    expect_tests(&selection, &[(NODE_HEADING, "web#test")]);
    assert_eq!(selection.uncovered, ["built#test", "computed#test"]);
    let selection = node_selection(dir.path(), &["--changed", "packages/ui/src/label.ts"]);
    expect_tests(&selection, &[(VITEST_LABEL, "ui#test")]);

    // A bin that picks the program itself is no prefix: nothing says what it
    // starts.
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
    git(
        dir.path(),
        &["commit", "--quiet", "-am", "the bin picks the program"],
    );
    let selection = node_selection(dir.path(), &["--changed", "packages/web/src/heading.ts"]);
    expect_tests(&selection, &[(NODE_HEADING, "")]);
    // No task is known to start the run the script names: its file has no verdict
    // to rely on, and is listed on every change.
    let output = trace(
        dir.path(),
        &[
            "affected",
            "--changed",
            "packages/math/src/add.js",
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let heading = json["affectedTests"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["path"] == NODE_HEADING)
        .unwrap_or_else(|| panic!("{NODE_HEADING} is not listed: {json}"));
    assert_eq!(heading["reason"]["__typename"], "UnknownTest", "{heading}");
}

// ---------------------------------------------------------------------------
// The source of a bin that a test script runs.

/// A first-party bin that a test script runs is part of how the script runs
/// its tests: a change of the bin's source (its entry file, or a file of its
/// package that the entry imports) selects the tests of the scripts that run
/// it, and no other test.
#[cfg(unix)]
#[test]
fn the_source_of_a_bin_a_test_script_runs_selects_the_tests_of_the_script() {
    // A bin that forwards to the runner named first.
    let dir = fixture("trace_node_test");
    let selection = node_selection(dir.path(), &["--changed", "packages/tool-run/bin/run.mjs"]);
    expect_tests(
        &selection,
        &[(VITEST_LABEL, "ui#test"), (NODE_HEADING, "web#test")],
    );

    // A bin that wraps jest.
    let dir = fixture("trace_jest");
    let write = |rel: &str, text: &str| {
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        "packages/jest-ci/package.json",
        "{\n  \"name\": \"jest-ci\",\n  \"version\": \"1.0.0\",\n  \"private\": true,\n  \"bin\": \
         { \"jest-ci\": \"./bin/jest-ci.js\" }\n}\n",
    );
    write(
        "packages/jest-ci/bin/jest-ci.js",
        "#!/usr/bin/env node\nconst { spawnSync } = require('node:child_process');\n\nconst { \
         flags } = require('../src/flags.js');\n\nconst result = spawnSync('jest', [...flags, \
         ...process.argv.slice(2)], { stdio: 'inherit' });\nprocess.exit(result.status ?? 1);\n",
    );
    write(
        "packages/jest-ci/src/flags.js",
        "module.exports = { flags: ['--ci'] };\n",
    );
    let math = dir.path().join("packages/math/package.json");
    let manifest = fs::read_to_string(&math).unwrap();
    assert!(manifest.contains("\"test\": \"jest\""), "{manifest}");
    fs::write(
        &math,
        manifest
            .replace("\"test\": \"jest\"", "\"test\": \"jest-ci\"")
            .replace(
                "\"jest\": \"29.7.0\"",
                "\"jest\": \"29.7.0\",\n    \"jest-ci\": \"*\"",
            ),
    )
    .unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "a jest wrapper"]);
    for changed in [
        "packages/jest-ci/src/flags.js",
        "packages/jest-ci/bin/jest-ci.js",
    ] {
        let selection = affected_json(dir.path(), &["--changed", changed]);
        expect_tests(
            &selection,
            &[(JEST_ADD, "math#test"), (JEST_MUL, "math#test")],
        );
    }
}

/// A first-party bin that hands the runner a file of its own package by a
/// path it builds (`--reporters=<file>`, a preloaded module) loads that file
/// into the run of every test it starts: a change of the file, or of what
/// the file imports, selects the tests of the scripts that run the bin.
#[cfg(unix)]
#[test]
fn a_file_that_a_bin_names_by_a_path_selects_the_tests_of_the_script() {
    let dir = fixture("trace_jest");
    let write = |rel: &str, text: &str| {
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        "packages/jest-ci/package.json",
        "{\n  \"name\": \"jest-ci\",\n  \"version\": \"1.0.0\",\n  \"private\": true,\n  \"bin\": \
         { \"jest-ci\": \"./bin/jest-ci.js\" }\n}\n",
    );
    write(
        "packages/jest-ci/bin/jest-ci.js",
        "#!/usr/bin/env node\nconst { spawnSync } = require('node:child_process');\nconst path = \
         require('node:path');\n\nconst reporter = path.join(__dirname, '..', 'reporters', \
         'summary.js');\nprocess.env.NODE_OPTIONS = `--require \
         ${__dirname}/../support/pre.js`;\nconst result = spawnSync('jest', \
         [`--reporters=${reporter}`, \
         `--testResultsProcessor=${require.resolve('../support/results.js')}`, \
         ...process.argv.slice(2)], { stdio: 'inherit' });\nprocess.exit(result.status ?? 1);\n",
    );
    write(
        "packages/jest-ci/reporters/summary.js",
        "const { format } = require('./format.js');\nmodule.exports = class { onRunComplete() { \
         format(); } };\n",
    );
    write(
        "packages/jest-ci/reporters/format.js",
        "module.exports = { format() {} };\n",
    );
    write(
        "packages/jest-ci/support/pre.js",
        "process.env.PRE = '1';\n",
    );
    write(
        "packages/jest-ci/support/results.js",
        "module.exports = (results) => results;\n",
    );
    // A file of the package that nothing names.
    write(
        "packages/jest-ci/support/unused.js",
        "module.exports = 1;\n",
    );
    let math = dir.path().join("packages/math/package.json");
    let manifest = fs::read_to_string(&math).unwrap();
    fs::write(
        &math,
        manifest
            .replace("\"test\": \"jest\"", "\"test\": \"jest-ci\"")
            .replace(
                "\"jest\": \"29.7.0\"",
                "\"jest\": \"29.7.0\",\n    \"jest-ci\": \"*\"",
            ),
    )
    .unwrap();
    git(dir.path(), &["add", "-A"]);
    git(
        dir.path(),
        &["commit", "--quiet", "-m", "a jest wrapper with a reporter"],
    );
    for changed in [
        "packages/jest-ci/reporters/summary.js",
        "packages/jest-ci/reporters/format.js",
        "packages/jest-ci/support/pre.js",
        "packages/jest-ci/support/results.js",
    ] {
        let selection = affected_json(dir.path(), &["--changed", changed]);
        let selected = test_paths(&selection);
        assert!(
            selected.contains(JEST_ADD) && selected.contains(JEST_MUL),
            "{changed}: {selected:?}"
        );
    }
    let selection = affected_json(
        dir.path(),
        &["--changed", "packages/jest-ci/support/unused.js"],
    );
    assert!(
        !selection.tests.keys().any(|path| path == JEST_ADD),
        "a file nothing names selects no test"
    );
}

/// What can change a `node --test` run from outside its command line: the
/// environment, env files, an `.npmrc`, a build before the run, files that
/// share a process, a bin in front of the runner. Each case asks that the
/// change runs the test: the test is selected, or its task is among those
/// that run whole.
#[cfg(unix)]
mod node_test_inputs_outside_the_command_line {
    use super::*;

    const ADD: &str = "packages/math/test/add.test.js";
    const HEADING: &str = "packages/web/src/heading.test.ts";

    fn put(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn commit(dir: &Path) {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "--quiet", "-m", "probe"]);
    }

    /// The manifest of `packages/math` with these scripts (JSON members).
    fn math_scripts(dir: &Path, scripts: &str) {
        put(
            dir,
            "packages/math/package.json",
            &format!(
                r#"{{ "name": "math", "version": "1.0.0", "private": true, "type": "module", "exports": "./src/index.js", "scripts": {{ {scripts} }} }}"#
            ),
        );
    }

    /// Whether a change of `changed` runs `test`: it is selected, or `task`
    /// runs whole.
    fn runs(dir: &Path, changed: &str, test: &str, task: &str) -> bool {
        let selection = affected_json(dir, &["--changed", changed]);
        selection.tests.contains_key(test) || selection.uncovered.iter().any(|t| t == task)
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

    /// `packages/math` with a TypeScript source whose compiled copy
    /// (`dist/cases/test/shape.js`) the default patterns take, and no source
    /// file of that test the patterns name.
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
        let selection = affected_json(dir.path(), &["--changed", "packages/math/src/value.ts"]);
        assert!(
            selection.uncovered.iter().any(|t| t == "math#test"),
            "math#test is covered and nothing is selected: {:?}",
            selection.tests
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
        let selection = affected_json(dir.path(), &["--changed", "packages/math/src/value.ts"]);
        assert!(
            selection.uncovered.iter().any(|t| t == "math#test"),
            "math#test is covered and nothing is selected: {:?}",
            selection.tests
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
        let selection = affected_json(dir.path(), &["--changed", "packages/math/shared/dep.js"]);
        assert!(
            selection.tests.contains_key("packages/math/test/cases.js")
                || selection
                    .tests
                    .contains_key("packages/math/shared/cases.js")
                || selection.uncovered.iter().any(|t| t == "math#test"),
            "{:?}",
            selection.tests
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
    fn tests_filter_keeps_items_of_other_frameworks() {
        let dir = fixture("trace_node_test");
        put(dir.path(), "jest.config.js", "module.exports = {};\n");
        commit(dir.path());
        for (asked, other) in [("jest", "node-test"), ("node-test", "jest")] {
            let output = trace(
                dir.path(),
                &[
                    "affected",
                    "--json",
                    "--tests",
                    asked,
                    "--changed",
                    "packages/math/src/add.js",
                ],
            );
            assert!(output.status.success(), "{}", stderr(&output));
            let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            let items = json["affectedTests"]["items"].as_array().unwrap();
            assert!(
                items.iter().any(|i| i["framework"] == asked),
                "no {asked} item: {json}"
            );
            assert!(
                !items.iter().any(|i| i["framework"] == other),
                "--tests {asked} lists an item of {other}: {json}"
            );
        }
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

// `--for-runners`: the selection as the runner plugins read it.

/// `turbo trace affected <args>` with `--json` and with `--for-runners`: the
/// second document, after checking that it says what the first says.
/// `dirs` names the directory of each package of the fixture.
#[cfg(unix)]
#[track_caller]
fn for_runners(dir: &Path, args: &[&str], dirs: &[(&str, &str)]) -> serde_json::Value {
    let run = |flag: &'static str| {
        let output = trace(dir, &[&["affected", flag][..], args].concat());
        assert!(output.status.success(), "{flag}: {}", stderr(&output));
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let json = run("--json");
    let doc = run("--for-runners");
    assert_eq!(
        doc.as_object().unwrap().keys().collect::<Vec<_>>(),
        [
            "version",
            "runAll",
            "runWhole",
            "files",
            "unselected",
            "total"
        ]
    );
    assert_eq!(doc["version"], 2);
    let items = json["affectedTests"]["items"].as_array().unwrap();
    let paths: Vec<&serde_json::Value> = items.iter().map(|item| &item["path"]).collect();
    assert_eq!(
        doc["files"].as_array().unwrap().iter().collect::<Vec<_>>(),
        paths
    );
    let all = |item: &serde_json::Value| item["reason"]["__typename"] == "AllTestsChanged";
    assert_eq!(doc["runAll"], items.iter().any(all), "{json}");
    assert_eq!(doc["runAll"], !items.is_empty() && items.iter().all(all));
    let whole: BTreeSet<String> = json["uncoveredTasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| {
            let package = task["package"].as_str().unwrap();
            let (_, dir) = dirs.iter().find(|(name, _)| *name == package).unwrap();
            // The root package's directory is the prefix of every path.
            if dir.is_empty() {
                String::new()
            } else {
                format!("{dir}/")
            }
        })
        .collect();
    // Each runner whose tests are listed has a list, and the lists name
    // directories of uncovered tasks only.
    let lists = doc["runWhole"].as_object().unwrap();
    for runner in ["jest", "vitest", "node-test", "gotest", "cargo-test"] {
        assert!(lists[runner].is_array(), "{runner}: {doc}");
    }
    let listed: BTreeSet<String> = lists
        .values()
        .flat_map(|prefixes| prefixes.as_array().unwrap())
        .map(|prefix| prefix.as_str().unwrap().to_owned())
        .collect();
    assert!(listed.is_subset(&whole), "{doc}");
    let unselected = doc["unselected"].as_array().unwrap();
    assert!(
        unselected.iter().all(|path| !paths.contains(&path)),
        "{doc}"
    );
    assert_eq!(doc["total"], paths.len() + unselected.len());
    doc
}

#[cfg(unix)]
const JEST_DIRS: &[(&str, &str)] = &[("math", "packages/math"), ("app", "packages/app")];

#[cfg(unix)]
#[test]
fn for_runners_lists_the_selected_and_the_unselected_tests() {
    let dir = fixture("trace_jest");
    let args = ["--changed", "packages/math/src/mul.js"];
    let doc = for_runners(dir.path(), &args, JEST_DIRS);
    assert_eq!(
        doc,
        serde_json::json!({
            "version": 2,
            "runAll": false,
            "runWhole": {
                "cargo-test": [],
                "gotest": [],
                "jest": [],
                "node-test": [],
                "vitest": [],
            },
            "files": [JEST_TOTAL, JEST_MUL],
            "unselected": [JEST_GREET, JEST_ADD],
            "total": 4,
        })
    );
    // One line, and the same bytes on a second run.
    let bytes = |_| {
        trace(
            dir.path(),
            &[&["affected", "--for-runners"][..], &args].concat(),
        )
        .stdout
    };
    let first = bytes(());
    assert_eq!(first.iter().filter(|b| **b == b'\n').count(), 1);
    assert_eq!(first, bytes(()));

    // `--filter` narrows both lists: the plugins keep the tests of the other
    // packages, which are in neither.
    let doc = for_runners(
        dir.path(),
        &[&args[..], &["--filter", "app"]].concat(),
        JEST_DIRS,
    );
    assert_eq!(doc["files"], serde_json::json!([JEST_TOTAL]));
    assert_eq!(doc["unselected"], serde_json::json!([JEST_GREET]));

    // It is an output format of its own.
    for other in ["--json", "--explain"] {
        let output = trace(dir.path(), &["affected", "--for-runners", other, JEST_MUL]);
        assert!(!output.status.success(), "{other}");
    }
}

/// Every test must run: another root `turbo.json`, and a base that cannot be
/// read. The files and the total are still there.
#[cfg(unix)]
#[test]
fn for_runners_says_when_every_test_runs() {
    let dir = fixture("trace_jest");
    fs::copy(
        dir.path().join("turbo.json"),
        dir.path().join("custom-turbo.json"),
    )
    .unwrap();
    for args in [
        &[
            "--changed",
            JEST_MUL,
            "--root-turbo-json",
            "custom-turbo.json",
        ][..],
        &["--base", "no-such-ref"][..],
    ] {
        let doc = for_runners(dir.path(), args, JEST_DIRS);
        assert_eq!(doc["runAll"], true, "{args:?}");
        assert_eq!(
            doc["files"],
            serde_json::json!([JEST_GREET, JEST_TOTAL, JEST_ADD, JEST_MUL])
        );
        assert_eq!(doc["unselected"], serde_json::json!([]));
        assert_eq!(doc["total"], 4);
    }
}

/// The lists of `runWhole` of a `--for-runners` document, by runner.
#[cfg(unix)]
fn run_whole(doc: &serde_json::Value) -> BTreeMap<&str, Vec<&str>> {
    doc["runWhole"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(runner, prefixes)| {
            let prefixes = prefixes.as_array().unwrap();
            (
                runner.as_str(),
                prefixes.iter().map(|p| p.as_str().unwrap()).collect(),
            )
        })
        .collect()
}

/// `text` in place of `"private": true,` in the root manifest of the jest
/// fixture.
#[cfg(unix)]
fn root_manifest_with(dir: &Path, text: &str) {
    let root = dir.join("package.json");
    let manifest = fs::read_to_string(&root).unwrap();
    assert!(manifest.contains("\"private\": true,"), "{manifest}");
    fs::write(
        &root,
        manifest.replace(
            "\"private\": true,",
            &format!("\"private\": true,\n  {text}"),
        ),
    )
    .unwrap();
}

#[cfg(unix)]
const JEST_ROOT_DIRS: &[(&str, &str)] = &[
    ("//", ""),
    ("math", "packages/math"),
    ("app", "packages/app"),
];

/// A task of a runner the trace does not cover: its package's directory runs
/// whole for that runner. The runs of jest are not that task's, so the plugin
/// of jest has nothing to keep there.
#[cfg(unix)]
#[test]
fn for_runners_names_the_directory_of_an_uncovered_task_for_its_runner() {
    let dir = fixture("trace_jest");
    let math = dir.path().join("packages/math/package.json");
    let manifest = fs::read_to_string(&math).unwrap();
    fs::write(&math, manifest.replace("\"jest\"", "\"mocha\"")).unwrap();
    fs::remove_file(dir.path().join("packages/math/jest.config.js")).unwrap();
    let doc = for_runners(
        dir.path(),
        &["--changed", "packages/app/src/greet.js"],
        JEST_DIRS,
    );
    let whole = run_whole(&doc);
    assert_eq!(whole["mocha"], ["packages/math/"], "{doc}");
    assert_eq!(whole["jest"], [""; 0], "{doc}");
    assert_eq!(doc["runAll"], false);
}

/// A script of the root package that starts Playwright, as a command, through
/// a shell script, and next to a covered jest script of a package: the root's
/// directory is every path, and it is in Playwright's list alone. The jest
/// runs of the packages keep their selection.
#[cfg(unix)]
#[test]
fn for_runners_keeps_a_root_playwright_script_out_of_the_other_runners() {
    let dir = fixture("trace_jest");
    root_manifest_with(
        dir.path(),
        "\"scripts\": { \"e2e\": \"playwright test\", \"e2e:ci\": \"./scripts/e2e.sh\" },",
    );
    fs::create_dir_all(dir.path().join("scripts")).unwrap();
    fs::write(
        dir.path().join("scripts/e2e.sh"),
        "#!/usr/bin/env bash\nset -e\ncd packages/app\nexec playwright test \"$@\"\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.path().join("scripts/e2e.sh");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // A package with a covered jest script and a Playwright script of its own.
    let app = dir.path().join("packages/app/package.json");
    let manifest = fs::read_to_string(&app).unwrap();
    assert!(manifest.contains("\"test\": \"jest\""), "{manifest}");
    fs::write(
        &app,
        manifest.replace(
            "\"test\": \"jest\"",
            "\"test\": \"jest\",\n    \"test:e2e\": \"playwright test\"",
        ),
    )
    .unwrap();
    let args = ["--changed", "packages/app/src/greet.js"];
    let doc = for_runners(dir.path(), &args, JEST_ROOT_DIRS);
    let whole = run_whole(&doc);
    assert_eq!(whole["playwright"], ["", "packages/app/"], "{doc}");
    for runner in ["jest", "vitest", "node-test", "gotest", "cargo-test"] {
        assert_eq!(whole[runner], [""; 0], "{runner}: {doc}");
    }
    assert_eq!(doc["runAll"], false);
    assert_eq!(doc["files"], serde_json::json!([JEST_GREET]));
    assert_eq!(
        doc["unselected"],
        serde_json::json!([JEST_TOTAL, JEST_ADD, JEST_MUL])
    );
    // The tasks are still listed as tasks that run whole.
    let output = trace(dir.path(), &[&["affected", "--json"][..], &args].concat());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let uncovered: Vec<&str> = json["uncoveredTasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["task"].as_str().unwrap())
        .collect();
    assert_eq!(uncovered, ["//#e2e", "//#e2e:ci", "app#test:e2e"], "{json}");
}

/// A task of the root package that does not say which runner it starts (a
/// script whose text runs a package manager with a test task): a run of any
/// runner may be its run, and the root's directory is every path. Each plugin
/// then drops nothing, though the lists still say what was selected.
#[cfg(unix)]
#[test]
fn for_runners_runs_everything_for_a_root_task_of_no_known_runner() {
    let dir = fixture("trace_jest");
    root_manifest_with(
        dir.path(),
        "\"scripts\": { \"test:some\": \"node scripts/some.mjs\" },",
    );
    fs::create_dir_all(dir.path().join("scripts")).unwrap();
    fs::write(
        dir.path().join("scripts/some.mjs"),
        "import { spawnSync } from 'node:child_process';\nspawnSync('npm', ['run', 'test', \
         '--workspace', process.argv[2]], { stdio: 'inherit' });\n",
    )
    .unwrap();
    let doc = for_runners(
        dir.path(),
        &["--changed", "packages/app/src/greet.js"],
        JEST_ROOT_DIRS,
    );
    let whole = run_whole(&doc);
    for runner in ["jest", "vitest", "node-test", "gotest", "cargo-test"] {
        assert_eq!(whole[runner], [""], "{runner}: {doc}");
    }
    assert_eq!(doc["runAll"], false);
    assert_eq!(doc["files"], serde_json::json!([JEST_GREET]));
    assert_eq!(
        doc["unselected"],
        serde_json::json!([JEST_TOTAL, JEST_ADD, JEST_MUL])
    );
}

/// A root script that runs the script of a package through turbo, where that
/// script starts tests no runner is known for: both tasks run whole, and the
/// directory that runs whole is the package's. The launch is the package
/// script's, wherever it is started from, so the root's directory (every
/// path) is not listed for it.
#[cfg(unix)]
#[test]
fn for_runners_counts_an_uncovered_task_for_the_package_of_its_launch() {
    let dir = fixture("trace_jest");
    root_manifest_with(
        dir.path(),
        "\"scripts\": { \"check\": \"turbo run test:some\" },",
    );
    let app = dir.path().join("packages/app/package.json");
    let manifest = fs::read_to_string(&app).unwrap();
    assert!(manifest.contains("\"test\": \"jest\""), "{manifest}");
    fs::write(
        &app,
        manifest.replace(
            "\"test\": \"jest\"",
            "\"test\": \"jest\",\n    \"test:some\": \"node scripts/some.mjs\"",
        ),
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("packages/app/scripts")).unwrap();
    fs::write(
        dir.path().join("packages/app/scripts/some.mjs"),
        "import { spawnSync } from 'node:child_process';\nspawnSync('npm', ['run', 'test', '--', \
         process.argv[2]], { stdio: 'inherit' });\n",
    )
    .unwrap();
    let args = ["--changed", "packages/math/src/mul.js"];
    let doc = for_runners(dir.path(), &args, JEST_ROOT_DIRS);
    let whole = run_whole(&doc);
    for runner in ["jest", "vitest", "node-test", "gotest", "cargo-test"] {
        assert_eq!(whole[runner], ["packages/app/"], "{runner}: {doc}");
    }
    let output = trace(dir.path(), &[&["affected", "--json"][..], &args].concat());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let uncovered: Vec<&str> = json["uncoveredTasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["task"].as_str().unwrap())
        .collect();
    assert_eq!(uncovered, ["//#check", "app#test:some"], "{json}");
}

/// A script whose text starts Playwright and, on another line, a package
/// manager with a test task: the second launch may be of any runner, so the
/// task counts for every runner, not for Playwright alone.
#[cfg(unix)]
#[test]
fn for_runners_counts_every_launch_of_a_script() {
    let dir = fixture("trace_jest");
    root_manifest_with(
        dir.path(),
        "\"scripts\": { \"check\": \"node scripts/check.mjs\" },",
    );
    fs::create_dir_all(dir.path().join("scripts")).unwrap();
    fs::write(
        dir.path().join("scripts/check.mjs"),
        "import { spawnSync } from 'node:child_process';\nspawnSync('playwright', ['test'], { \
         stdio: 'inherit' });\nspawnSync('npm', ['run', 'test', '--workspaces'], { stdio: \
         'inherit' });\n",
    )
    .unwrap();
    let doc = for_runners(
        dir.path(),
        &["--changed", "packages/app/src/greet.js"],
        JEST_ROOT_DIRS,
    );
    let whole = run_whole(&doc);
    assert_eq!(whole["jest"], [""], "{doc}");
    assert_eq!(whole["vitest"], [""], "{doc}");
}

/// A test the trace does not know (jest's defaults, no config) always runs:
/// it is among the files, never among the unselected ones.
#[cfg(unix)]
#[test]
fn for_runners_lists_an_unknown_test_as_a_file_to_run() {
    let dir = fixture("trace_jest");
    fs::remove_file(dir.path().join("packages/math/jest.config.js")).unwrap();
    let output = trace(
        dir.path(),
        &[
            "affected",
            "--json",
            "--changed",
            "packages/app/src/greet.js",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let unknown: Vec<&str> = json["affectedTests"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["reason"]["__typename"] == "UnknownTest")
        .map(|item| item["path"].as_str().unwrap())
        .collect();
    assert_eq!(unknown, [JEST_ADD, JEST_MUL], "{json}");
    let doc = for_runners(
        dir.path(),
        &["--changed", "packages/app/src/greet.js"],
        JEST_DIRS,
    );
    assert_eq!(
        doc["files"],
        serde_json::json!([JEST_GREET, JEST_ADD, JEST_MUL])
    );
    assert_eq!(doc["unselected"], serde_json::json!([JEST_TOTAL]));
}

/// The tests of several frameworks are in one list, and with `--tests` the
/// packages of the other frameworks run whole.
#[cfg(unix)]
#[test]
fn for_runners_lists_the_tests_of_every_framework_together() {
    let dir = fixture("trace_polyglot");
    let dirs = [
        ("web", "apps/web"),
        ("ledger", "services/ledger"),
        ("rates", "crates/rates"),
    ];
    let args = ["--changed", "services/ledger/money/money.go"];
    let doc = for_runners(dir.path(), &args, &dirs);
    assert_eq!(doc["files"], serde_json::json!([POLY_BOOK, POLY_MONEY]));
    let unselected: Vec<&str> = doc["unselected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|path| path.as_str().unwrap())
        .collect();
    for other in [
        POLY_PRICE,
        POLY_GREETING,
        POLY_RUST_UNIT,
        POLY_RUST_INTEGRATION,
    ] {
        assert!(unselected.contains(&other), "{other}: {doc}");
    }
    let doc = for_runners(
        dir.path(),
        &[&args[..], &["--tests", "gotest"]].concat(),
        &dirs,
    );
    // The tasks of the frameworks that were not asked for run whole, each for
    // its own runner.
    let whole = run_whole(&doc);
    assert_eq!(whole["vitest"], ["apps/web/"], "{doc}");
    assert_eq!(whole["cargo-test"], ["crates/rates/"], "{doc}");
    assert_eq!(whole["gotest"], [""; 0], "{doc}");
}

/// The runner plugins of `@turbo/trace` in a configuration change nothing
/// about which files are tests: a configuration wrapped in `withTurboTrace`
/// and one with the `turboTrace()` plugin are read as before, and the
/// selection is the one without them.
#[cfg(unix)]
#[test]
fn the_runner_plugins_in_a_configuration_do_not_change_the_selection() {
    let dir = fixture("trace_jest");
    let before = affected(dir.path(), &["--changed", "packages/math/src/mul.js"]);
    assert_eq!(
        before,
        BTreeSet::from([JEST_MUL.to_owned(), JEST_TOTAL.to_owned()])
    );
    for package in ["math", "app"] {
        fs::write(
            dir.path()
                .join("packages")
                .join(package)
                .join("jest.config.js"),
            "const { withTurboTrace } = require(\"@turbo/trace/jest\");\n\nmodule.exports = \
             withTurboTrace({\n  testEnvironment: \"node\",\n  testMatch: \
             [\"<rootDir>/test/**/*.test.js\"],\n});\n",
        )
        .unwrap();
    }
    git(dir.path(), &["commit", "--quiet", "-am", "plugins"]);
    let after = affected(dir.path(), &["--changed", "packages/math/src/mul.js"]);
    assert_eq!(after, before);

    let dir = fixture("trace_vitest");
    let before = affected(dir.path(), &["--changed", "packages/web/src/format.ts"]);
    assert_eq!(before, BTreeSet::from([VITEST_FORMAT.to_owned()]));
    for package in ["core", "web"] {
        fs::write(
            dir.path()
                .join("packages")
                .join(package)
                .join("vitest.config.ts"),
            "import { turboTrace } from \"@turbo/trace/vitest\";\nimport { defineConfig } from \
             \"vitest/config\";\n\nexport default defineConfig({\n  plugins: [turboTrace()],\n  \
             test: {\n    include: [\"test/**/*.test.ts\"],\n  },\n});\n",
        )
        .unwrap();
    }
    git(dir.path(), &["commit", "--quiet", "-am", "plugins"]);
    let after = affected(dir.path(), &["--changed", "packages/web/src/format.ts"]);
    assert_eq!(after, before);
}

// ---------------------------------------------------------------------------
// Files that the command of a script makes the runner load.

/// A fixture (`trace_jest`, `trace_vitest`) with the `test` script of one
/// package replaced and files added to it, committed on `main`.
#[cfg(unix)]
fn script_fixture(
    name: &str,
    package: &str,
    script: &str,
    files: &[(&str, &str)],
) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture(name, dir.path()).unwrap();
    let root = dir.path().join("packages").join(package);
    let manifest = root.join("package.json");
    let mut json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
    json["scripts"]["test"] = serde_json::Value::String(script.to_owned());
    fs::write(&manifest, serde_json::to_string_pretty(&json).unwrap()).unwrap();
    for (path, text) in files {
        fs::write(root.join(path), text).unwrap();
    }
    setup::setup_git(dir.path()).unwrap();
    dir
}

/// A setup file, a global setup or teardown module, or a module preloaded
/// through `NODE_OPTIONS`, named by the script that starts jest and not by the
/// configuration: a change of the file, or of a module it imports, selects
/// the tests of the package the script runs, and no test of another package.
#[cfg(unix)]
#[test]
fn a_file_named_by_the_jest_command_selects_the_tests_of_its_run() {
    let files = [
        (
            "extra.js",
            "require(\"./helper\");\nglobal.EXTRA = \"good\";\n",
        ),
        ("helper.js", "global.HELPER = 1;\n"),
    ];
    for script in [
        "jest --setupFilesAfterEnv ./extra.js",
        "jest --setupFiles=./extra.js --ci",
        "jest --ci --setup-files-after-env extra.js",
        "jest --globalSetup ./extra.js",
        "jest --globalTeardown=./extra.js",
        "NODE_OPTIONS=--require=./extra.js jest",
        "NODE_OPTIONS='-r ./extra.js --max-old-space-size=4096' jest --ci",
        "NODE_OPTIONS='--import ./extra.js' jest",
        "cross-env NODE_OPTIONS=--require=./extra.js jest",
        "export NODE_OPTIONS=--require=./extra.js && jest",
    ] {
        let dir = script_fixture("trace_jest", "math", script, &files);
        for changed in ["packages/math/extra.js", "packages/math/helper.js"] {
            for args in [&[][..], &["--strict"][..]] {
                let args = [&["--changed", changed], args].concat();
                let selected = affected(dir.path(), &args);
                assert!(
                    selected.contains(JEST_ADD) && selected.contains(JEST_MUL),
                    "{script}: {args:?}: {selected:?}"
                );
            }
            let selected = affected(dir.path(), &["--changed", changed]);
            assert!(!selected.contains(JEST_GREET), "{script}: {selected:?}");
        }
    }
}

/// Another configuration named by the script, in every spelling jest reads:
/// the tests of the package depend on it, on the setup file it names and on
/// what that file imports.
#[cfg(unix)]
#[test]
fn a_configuration_named_by_the_jest_command_governs_the_tests_of_its_run() {
    let files = [
        (
            "jest.ci.config.js",
            "module.exports = {\n  testEnvironment: \"node\",\n  testMatch: \
             [\"<rootDir>/test/**/*.test.js\"],\n  setupFilesAfterEnv: \
             [\"<rootDir>/ci-setup.js\"],\n};\n",
        ),
        (
            "ci-setup.js",
            "require(\"./helper\");\nglobal.CI_SETUP = \"good\";\n",
        ),
        ("helper.js", "global.HELPER = 1;\n"),
    ];
    for script in [
        "jest --config jest.ci.config.js",
        "jest --config=jest.ci.config.js",
        "jest -c jest.ci.config.js",
        "jest -c=jest.ci.config.js",
        "jest -ic jest.ci.config.js",
        "jest \"--config\" jest.ci.config.js",
        "jest '--config=./jest.ci.config.js'",
        "jest --runInBand --config ./jest.ci.config.js",
    ] {
        let dir = script_fixture("trace_jest", "math", script, &files);
        for changed in [
            "packages/math/jest.ci.config.js",
            "packages/math/ci-setup.js",
            "packages/math/helper.js",
        ] {
            for args in [&[][..], &["--strict"][..]] {
                let args = [&["--changed", changed], args].concat();
                let selected = affected(dir.path(), &args);
                assert!(
                    selected.contains(JEST_ADD) && selected.contains(JEST_MUL),
                    "{script}: {args:?}: {selected:?}"
                );
            }
            let selected = affected(dir.path(), &["--changed", changed]);
            assert!(!selected.contains(JEST_GREET), "{script}: {selected:?}");
        }
    }
}

/// The same for vitest: another configuration, and a module preloaded through
/// `NODE_OPTIONS`.
#[cfg(unix)]
#[test]
fn a_file_named_by_the_vitest_command_selects_the_tests_of_its_run() {
    let files = [
        (
            "vitest.ci.config.ts",
            "import { defineConfig } from \"vitest/config\";\n\nexport default defineConfig({\n  \
             test: {\n    include: [\"test/**/*.test.ts\"],\n    setupFiles: [\"./extra.mjs\"],\n  \
             },\n});\n",
        ),
        (
            "extra.mjs",
            "import \"./helper.mjs\";\nglobalThis.EXTRA = \"good\";\n",
        ),
        ("helper.mjs", "globalThis.HELPER = 1;\n"),
    ];
    for script in [
        "vitest run --config vitest.ci.config.ts",
        "vitest run --config=./vitest.ci.config.ts",
        "vitest run -c vitest.ci.config.ts",
        "NODE_OPTIONS='--import ./extra.mjs' vitest run",
        "NODE_OPTIONS=--require=./extra.mjs vitest run",
    ] {
        let dir = script_fixture("trace_vitest", "core", script, &files);
        for changed in ["packages/core/extra.mjs", "packages/core/helper.mjs"] {
            for args in [&[][..], &["--strict"][..]] {
                let args = [&["--changed", changed], args].concat();
                let selected = affected(dir.path(), &args);
                assert!(
                    selected.contains(VITEST_SLUG) && selected.contains(VITEST_CLAMP),
                    "{script}: {args:?}: {selected:?}"
                );
            }
            let selected = affected(dir.path(), &["--changed", changed]);
            assert!(!selected.contains(VITEST_FORMAT), "{script}: {selected:?}");
        }
    }
}

/// A script of the root manifest that runs a package's configuration with
/// one more setup file: the file is an input of that package's tests.
#[cfg(unix)]
#[test]
fn a_root_script_that_names_a_package_configuration_adds_its_files() {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("trace_jest", dir.path()).unwrap();
    let manifest = dir.path().join("package.json");
    let mut json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
    json["scripts"] = serde_json::json!({
        "test:math": "jest --config packages/math/jest.config.js --setupFiles ./packages/math/extra.js"
    });
    fs::write(&manifest, serde_json::to_string_pretty(&json).unwrap()).unwrap();
    fs::write(
        dir.path().join("packages/math/extra.js"),
        "global.EXTRA = \"good\";\n",
    )
    .unwrap();
    setup::setup_git(dir.path()).unwrap();
    for args in [&[][..], &["--strict"][..]] {
        let args = [&["--changed", "packages/math/extra.js"], args].concat();
        let selected = affected(dir.path(), &args);
        assert!(
            selected.contains(JEST_ADD) && selected.contains(JEST_MUL),
            "{args:?}: {selected:?}"
        );
    }
    let selected = affected(dir.path(), &["--changed", "packages/math/extra.js"]);
    assert!(!selected.contains(JEST_GREET), "{selected:?}");
}

// ---------------------------------------------------------------------------
// Values of a runner's configuration that are computed, or that name
// directories modules are found in.

/// A fixture (`trace_jest`, `trace_vitest`) with files of one package
/// written or replaced, in directories of their own too, committed on
/// `main`.
#[cfg(unix)]
fn package_fixture(name: &str, package: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture(name, dir.path()).unwrap();
    let root = dir.path().join("packages").join(package);
    for (path, text) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    setup::setup_git(dir.path()).unwrap();
    dir
}

/// Asserts that a change of `changed` selects the two tests of the package
/// `math` of `trace_jest`, with and without `--strict`.
#[cfg(unix)]
#[track_caller]
fn assert_selects_the_jest_tests(dir: &Path, changed: &str, case: &str) {
    for args in [&[][..], &["--strict"][..]] {
        let args = [&["--changed", changed], args].concat();
        let selected = affected(dir, &args);
        assert!(
            selected.contains(JEST_ADD) && selected.contains(JEST_MUL),
            "{case}: {args:?}: {selected:?}"
        );
    }
}

/// A setup file whose path a required configuration file joins from the
/// parts of an array (`path.join(__dirname, ...dir, "setup.js")`): jest runs
/// it in every test, and a change of it selects the tests.
#[cfg(unix)]
#[test]
fn a_jest_setup_file_joined_from_a_spread_array_selects_the_tests() {
    let dir = package_fixture(
        "trace_jest",
        "math",
        &[
            (
                "jest.config.js",
                "const base = require(\"./config/jest.base.js\");\nmodule.exports = { ...base };\n",
            ),
            (
                "config/jest.base.js",
                "const path = require(\"node:path\");\nconst dir = [\"..\", \
                 \"support\"];\nmodule.exports = {\n  testEnvironment: \"node\",\n  testMatch: \
                 [\"<rootDir>/test/**/*.test.js\"],\n  setupFiles: [path.join(__dirname, ...dir, \
                 \"setup.js\")],\n};\n",
            ),
            ("support/setup.js", "global.MODE = \"good\";\n"),
        ],
    );
    assert_selects_the_jest_tests(dir.path(), "packages/math/support/setup.js", "spread");
}

/// A snapshot serializer of the configuration is loaded into every test.
#[cfg(unix)]
#[test]
fn a_jest_snapshot_serializer_selects_the_tests() {
    let dir = package_fixture(
        "trace_jest",
        "math",
        &[
            (
                "jest.config.js",
                "module.exports = {\n  testEnvironment: \"node\",\n  testMatch: \
                 [\"<rootDir>/test/**/*.test.js\"],\n  snapshotSerializers: \
                 [\"<rootDir>/support/serializer.js\"],\n};\n",
            ),
            (
                "support/serializer.js",
                "const helper = require(\"./helper\");\nmodule.exports = { test: () => false, \
                 print: () => helper };\n",
            ),
            ("support/helper.js", "module.exports = \"\";\n"),
        ],
    );
    for changed in [
        "packages/math/support/serializer.js",
        "packages/math/support/helper.js",
    ] {
        assert_selects_the_jest_tests(dir.path(), changed, "serializer");
    }
    let selected = affected(
        dir.path(),
        &["--changed", "packages/math/support/serializer.js"],
    );
    assert!(!selected.contains(JEST_GREET), "{selected:?}");
}

/// Jest finds a module that is asked for by a name in the directories of
/// `modulePaths` and in the directories named by `moduleDirectories`: the
/// test that requires it depends on it.
#[cfg(unix)]
#[test]
#[ignore = "the graph does not resolve imports through modulePaths and moduleDirectories: a module \
            found there is not a dependency of its importer. `turbo run` hands such a run every \
            test (the plugin checks the resolved configuration); `turbo trace affected` alone \
            misses the test"]
fn a_module_of_jest_module_paths_or_directories_selects_its_importer() {
    for key in [
        "modulePaths: [\"<rootDir>/support\"]",
        "moduleDirectories: [\"node_modules\", \"support\"]",
    ] {
        let dir = package_fixture(
            "trace_jest",
            "math",
            &[
                (
                    "jest.config.js",
                    &format!(
                        "module.exports = {{\n  testEnvironment: \"node\",\n  testMatch: \
                         [\"<rootDir>/test/**/*.test.js\"],\n  {key},\n}};\n"
                    ),
                ),
                ("support/flagmod.js", "module.exports = \"good\";\n"),
                (
                    "test/add.test.js",
                    "test(\"flag\", () => { expect(require(\"flagmod\")).toBe(\"good\"); });\n",
                ),
            ],
        );
        let selected = affected(
            dir.path(),
            &["--changed", "packages/math/support/flagmod.js"],
        );
        assert!(selected.contains(JEST_ADD), "{key}: {selected:?}");
    }
}

/// Setup files of vitest that the configuration computes: the files of a
/// directory, a file named by an environment variable, the files of a base
/// configuration that is merged in. Nothing says which files they are, so a
/// change in the package selects its tests, whatever plugins the
/// configuration has: a plugin that is known to load nothing makes no other
/// value of the configuration known.
#[cfg(unix)]
#[test]
fn computed_setup_files_of_vitest_select_the_tests() {
    let plugins = [
        ("", ""),
        (
            "import { turboTrace } from \"@turbo/trace/vitest\";\n",
            "plugins: [turboTrace()], ",
        ),
        (
            "import react from \"@vitejs/plugin-react\";\n",
            "plugins: [react()], ",
        ),
    ];
    let forms = [
        (
            "listed",
            "import { readdirSync } from \"node:fs\";\n",
            "defineConfig({ PLUGINS test: { include: [\"test/**/*.test.ts\"], setupFiles: \
             readdirSync(\"support\").map((name) => \"./support/\" + name) } })",
        ),
        (
            "named by a variable",
            "",
            "defineConfig({ PLUGINS test: { include: [\"test/**/*.test.ts\"], setupFiles: \
             process.env.SETUP_FILE ? [process.env.SETUP_FILE] : [] } })",
        ),
        (
            "merged",
            "import { mergeConfig } from \"vitest/config\";\nimport base from \"./config/base\";\n",
            "mergeConfig(base, defineConfig({ PLUGINS test: { include: [\"test/**/*.test.ts\"] } \
             }))",
        ),
    ];
    for (import, plugin) in plugins {
        for (case, imports, config) in forms {
            let dir = package_fixture(
                "trace_vitest",
                "core",
                &[
                    (
                        "vitest.config.ts",
                        &format!(
                            "{imports}{import}import {{ defineConfig }} from \
                             \"vitest/config\";\nexport default {};\n",
                            config.replace("PLUGINS ", plugin)
                        ),
                    ),
                    (
                        "config/base.ts",
                        "import path from \"node:path\";\nconst dir = [\"..\", \
                         \"support\"];\nexport default { test: { setupFiles: \
                         [path.join(__dirname, ...dir, \"setup.ts\")] } };\n",
                    ),
                    ("support/setup.ts", "(globalThis as any).MODE = \"good\";\n"),
                ],
            );
            let selected = affected(dir.path(), &["--changed", "packages/core/support/setup.ts"]);
            assert!(
                selected.contains(VITEST_SLUG) && selected.contains(VITEST_CLAMP),
                "{case}, plugins `{plugin}`: {selected:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// A test that loads the build output of a workspace dependency.

/// `trace_jest` where `math` is entered through build output that git
/// ignores: `manifest` is its `package.json`, `build_task` the `build` entry
/// of `turbo.json`, and `built` says whether a build has left the output in
/// the tree.
#[cfg(unix)]
fn built_dependency_fixture(manifest: &str, build_task: &str, built: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("trace_jest", dir.path()).unwrap();
    let write = |path: &str, text: &str| {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(".gitignore", "node_modules/\n.turbo\n.npmrc\ndist/\n");
    write(
        "turbo.json",
        &format!(
            "{{\n  \"$schema\": \"https://turborepo.dev/schema.json\",\n  \"tasks\": {{\n    \
             \"build\": {build_task},\n    \"test\": {{ \"dependsOn\": [\"^build\"] }}\n  }}\n}}\n"
        ),
    );
    write("packages/math/package.json", manifest);
    write(
        "packages/math/build.js",
        "const fs = require(\"node:fs\");\nfs.mkdirSync(\"dist\", { recursive: true });\nfor \
         (const name of fs.readdirSync(\"src\")) {\n  fs.copyFileSync(`src/${name}`, \
         `dist/${name}`);\n}\n",
    );
    write(
        "packages/math/tsconfig.json",
        "{ \"compilerOptions\": { \"outDir\": \"dist\", \"rootDir\": \"src\", \"allowJs\": true \
         }, \"include\": [\"src\"] }\n",
    );
    write("packages/math/notes.txt", "notes\n");
    if built {
        for name in ["index.js", "add.js", "mul.js"] {
            let text = fs::read_to_string(dir.path().join("packages/math/src").join(name)).unwrap();
            write(&format!("packages/math/dist/{name}"), &text);
        }
    }
    setup::setup_git(dir.path()).unwrap();
    dir
}

/// A package whose manifest names build output as its entry (`main`,
/// `exports`, `module` and `types`), git-ignored, missing in a fresh checkout
/// or left there by a build: a change of the package's sources selects the
/// test of the package that loads it, whether a script builds the output, with
/// or without declared outputs, or the manifest has no build script at all.
/// The test of the importing package that does not load it is not selected.
#[cfg(unix)]
#[test]
fn a_test_that_loads_the_build_output_of_a_dependency_follows_its_sources() {
    let script = r#""scripts": { "build": "node build.js", "test": "jest" }"#;
    let head = r#""name": "math", "version": "1.0.0", "private": true"#;
    let declared = r#"{ "outputs": ["dist/**"] }"#;
    for (what, manifest, build_task) in [
        (
            "main, a build script, declared outputs",
            format!("{{ {head}, \"main\": \"dist/index.js\", {script} }}\n"),
            declared,
        ),
        (
            "main, a build script, no outputs",
            format!("{{ {head}, \"main\": \"dist/index.js\", {script} }}\n"),
            "{}",
        ),
        (
            "exports, a build script, declared outputs",
            format!(
                "{{ {head}, \"exports\": {{ \".\": {{ \"types\": \"./dist/index.d.ts\", \
                 \"default\": \"./dist/index.js\" }} }}, {script} }}\n"
            ),
            declared,
        ),
        (
            "module and types, no build script",
            format!(
                "{{ {head}, \"main\": \"dist/index.js\", \"module\": \"dist/index.mjs\", \
                 \"types\": \"dist/index.d.ts\", \"scripts\": {{ \"test\": \"jest\" }} }}\n"
            ),
            declared,
        ),
    ] {
        for built in [false, true] {
            let dir = built_dependency_fixture(&manifest, build_task, built);
            let what = format!("{what}, built: {built}");
            for args in [&[][..], &["--strict"][..]] {
                let args = [&["--changed", "packages/math/src/add.js"], args].concat();
                let selected = affected(dir.path(), &args);
                assert!(
                    selected.contains(JEST_TOTAL),
                    "{what} {args:?}: {selected:?}"
                );
            }
            let selected = affected(dir.path(), &["--changed", "packages/math/src/add.js"]);
            assert!(!selected.contains(JEST_GREET), "{what}: {selected:?}");
            // An edit in the working tree, as a run in a checkout sees it.
            fs::write(
                dir.path().join("packages/math/src/mul.js"),
                "module.exports = { mul: (a, b) => b * a };\n",
            )
            .unwrap();
            let selected = affected(dir.path(), &["--base", "HEAD"]);
            assert!(selected.contains(JEST_TOTAL), "{what}: {selected:?}");
        }
    }
}

/// A build that the trace reads (`tsc` with its `outDir`) stays the producer
/// of the entry: its sources select the importing test, a file it does not
/// read does not.
#[cfg(unix)]
#[test]
fn a_dependency_built_by_tsc_selects_through_the_project_alone() {
    let manifest = "{ \"name\": \"math\", \"version\": \"1.0.0\", \"private\": true, \"main\": \
                    \"dist/index.js\", \"scripts\": { \"build\": \"tsc\", \"test\": \"jest\" } }\n";
    for built in [false, true] {
        let dir = built_dependency_fixture(manifest, r#"{ "outputs": ["dist/**"] }"#, built);
        let selected = affected(dir.path(), &["--changed", "packages/math/src/add.js"]);
        assert_selects(&selected, &[JEST_TOTAL], &[JEST_GREET]);
        let selected = affected(dir.path(), &["--changed", "packages/math/notes.txt"]);
        assert_selects(&selected, &[], &[JEST_TOTAL, JEST_GREET]);
    }
}

// ---------------------------------------------------------------------------
// Conditional `exports` and `imports` of a workspace package: which branch a
// run takes is decided by its environment (`jsdom` adds `browser`), by
// `customExportConditions`, by a docblock, by vite's `resolve.conditions`. An
// import of the package depends on the file behind every branch.

/// `trace_jest` with `math` exporting one file per condition, and `app`
/// loading a `#platform` of its own by condition. With `linked`, the
/// workspace is installed (the package manager's link to `math`).
#[cfg(unix)]
fn conditional_exports_fixture(linked: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("trace_jest", dir.path()).unwrap();
    let edit = |path: &str, f: &dyn Fn(&mut serde_json::Value)| {
        let path = dir.path().join(path);
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        f(&mut json);
        fs::write(&path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    };
    edit("packages/math/package.json", &|json| {
        json["exports"] = serde_json::json!({
            ".": {
                "types": "./dist/index.d.ts",
                "browser": "./src/browser.js",
                "special": { "import": "./src/special.mjs", "default": "./src/special.js" },
                "default": "./src/index.js"
            }
        });
    });
    edit("packages/app/package.json", &|json| {
        json["imports"] = serde_json::json!({
            "#platform": { "browser": "./src/platform.browser.js", "default": "./src/platform.js" }
        });
    });
    for (path, text) in [
        (
            "packages/math/src/browser.js",
            "module.exports = require(\"./index.js\");\n",
        ),
        (
            "packages/math/src/special.js",
            "module.exports = require(\"./index.js\");\n",
        ),
        (
            "packages/math/src/special.mjs",
            "export * from \"./index.js\";\n",
        ),
        (
            "packages/app/src/platform.js",
            "module.exports = \"node\";\n",
        ),
        (
            "packages/app/src/platform.browser.js",
            "module.exports = \"browser\";\n",
        ),
    ] {
        fs::write(dir.path().join(path), text).unwrap();
    }
    let greet = dir.path().join("packages/app/src/greet.js");
    let text = fs::read_to_string(&greet).unwrap();
    fs::write(&greet, format!("require(\"#platform\");\n{text}")).unwrap();
    if linked {
        fs::create_dir_all(dir.path().join("node_modules")).unwrap();
        std::os::unix::fs::symlink("../packages/math", dir.path().join("node_modules/math"))
            .unwrap();
    }
    setup::setup_git(dir.path()).unwrap();
    dir
}

#[cfg(unix)]
#[test]
fn a_file_behind_an_export_condition_of_a_workspace_package_selects_its_importers() {
    for linked in [true, false] {
        let dir = conditional_exports_fixture(linked);
        for changed in [
            "packages/math/src/browser.js",
            "packages/math/src/special.js",
            "packages/math/src/special.mjs",
            "packages/math/src/index.js",
        ] {
            let selected = affected(dir.path(), &["--changed", changed]);
            assert!(
                selected.contains(JEST_TOTAL),
                "linked {linked}, {changed}: {selected:?}"
            );
            assert!(
                !selected.contains(JEST_GREET),
                "linked {linked}, {changed}: {selected:?}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn a_file_behind_an_import_condition_of_a_package_selects_its_importers() {
    let dir = conditional_exports_fixture(true);
    for changed in [
        "packages/app/src/platform.browser.js",
        "packages/app/src/platform.js",
    ] {
        let selected = affected(dir.path(), &["--changed", changed]);
        assert_selects(&selected, &[JEST_GREET], &[JEST_TOTAL, JEST_ADD]);
    }
}

// ---------------------------------------------------------------------------
// A workspace package without `exports` is entered through a field of its
// manifest: node and jest take `main`, a bundler the first field of a list of
// its configuration (vite's `resolve.mainFields`). An import of the package
// depends on the file behind each of these fields, and on what a `browser`
// object puts in the place of a file.

#[cfg(unix)]
#[test]
fn a_file_behind_a_main_field_of_a_workspace_package_selects_its_importers() {
    for linked in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        setup::copy_fixture("trace_jest", dir.path()).unwrap();
        let manifest = dir.path().join("packages/math/package.json");
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        json["module"] = "./src/module.mjs".into();
        json["browser"] = "./src/browser.js".into();
        json["jsnext:main"] = "./src/next.js".into();
        json["jsnext"] = "./src/old.js".into();
        fs::write(&manifest, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
        for (path, text) in [
            (
                "packages/math/src/module.mjs",
                "export * from \"./index.js\";\n",
            ),
            (
                "packages/math/src/browser.js",
                "module.exports = require(\"./index.js\");\n",
            ),
            (
                "packages/math/src/next.js",
                "module.exports = require(\"./index.js\");\n",
            ),
            (
                "packages/math/src/old.js",
                "module.exports = require(\"./index.js\");\n",
            ),
            // No field names it.
            ("packages/math/src/other.js", "module.exports = 1;\n"),
        ] {
            fs::write(dir.path().join(path), text).unwrap();
        }
        if linked {
            fs::create_dir_all(dir.path().join("node_modules")).unwrap();
            std::os::unix::fs::symlink("../packages/math", dir.path().join("node_modules/math"))
                .unwrap();
        }
        setup::setup_git(dir.path()).unwrap();
        for changed in [
            "packages/math/src/module.mjs",
            "packages/math/src/browser.js",
            "packages/math/src/next.js",
            "packages/math/src/old.js",
            "packages/math/src/index.js",
        ] {
            let selected = affected(dir.path(), &["--changed", changed]);
            assert!(
                selected.contains(JEST_TOTAL),
                "linked {linked}, {changed}: {selected:?}"
            );
            assert!(
                !selected.contains(JEST_GREET),
                "linked {linked}, {changed}: {selected:?}"
            );
        }
        let selected = affected(dir.path(), &["--changed", "packages/math/src/other.js"]);
        assert!(
            !selected.contains(JEST_TOTAL),
            "linked {linked}: {selected:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_file_that_a_browser_field_puts_in_the_place_of_another_selects_its_importers() {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("trace_jest", dir.path()).unwrap();
    let manifest = dir.path().join("packages/math/package.json");
    let mut json: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    json["browser"] = serde_json::json!({
        "./src/index.js": "./src/index.browser.js",
        "./src/mul": "./src/mul.browser.js",
        "./src/none.js": false
    });
    fs::write(&manifest, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    for (path, text) in [
        (
            "packages/math/src/index.browser.js",
            "module.exports = require(\"./add.js\");\n",
        ),
        ("packages/math/src/mul.browser.js", "module.exports = 1;\n"),
    ] {
        fs::write(dir.path().join(path), text).unwrap();
    }
    setup::setup_git(dir.path()).unwrap();
    // The entry of the package, for the test of another package.
    let selected = affected(
        dir.path(),
        &["--changed", "packages/math/src/index.browser.js"],
    );
    assert!(selected.contains(JEST_TOTAL), "{selected:?}");
    assert!(!selected.contains(JEST_GREET), "{selected:?}");
    // A file of the package, for the package's own test that imports the
    // file it replaces by a path.
    let selected = affected(
        dir.path(),
        &["--changed", "packages/math/src/mul.browser.js"],
    );
    assert!(selected.contains(JEST_MUL), "{selected:?}");
    assert!(!selected.contains(JEST_ADD), "{selected:?}");
}

/// A directory inside a workspace package with a manifest of its own (the
/// entry `math/fast` of a package that has no `exports`) is entered through
/// a field of that manifest, like the package itself: a bundler whose list
/// of main fields names `module` in front of `main` loads the file behind
/// `module`. The directory is named by a subpath of the package's name, by
/// a relative path, or by an alias of the configuration.
#[cfg(unix)]
#[test]
fn a_file_behind_a_main_field_of_a_directory_inside_a_workspace_package_selects_its_importers() {
    for (request, mapper) in [
        ("math/fast", ""),
        ("../../math/fast", ""),
        (
            "@fast",
            "moduleNameMapper: { \"^@fast$\": \"<rootDir>/../math/fast\" },",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        setup::copy_fixture("trace_jest", dir.path()).unwrap();
        fs::create_dir_all(dir.path().join("packages/math/fast")).unwrap();
        for (path, text) in [
            (
                "packages/math/fast/package.json",
                "{ \"main\": \"./main.js\", \"module\": \"./esm.mjs\" }\n".to_owned(),
            ),
            (
                "packages/math/fast/main.js",
                "module.exports = require(\"../src/index.js\");\n".to_owned(),
            ),
            (
                "packages/math/fast/esm.mjs",
                "export * from \"../src/index.js\";\n".to_owned(),
            ),
            (
                "packages/app/jest.config.js",
                format!(
                    "module.exports = {{\n  testEnvironment: \"node\",\n  {mapper}\n  testMatch: \
                     [\"<rootDir>/test/**/*.test.js\"],\n}};\n"
                ),
            ),
            (
                "packages/app/src/total.js",
                format!(
                    "const {{ add, mul }} = require(\"{request}\");\nmodule.exports = {{ total: \
                     (price, count, shipping) => add(mul(price, count), shipping) }};\n"
                ),
            ),
        ] {
            fs::write(dir.path().join(path), text).unwrap();
        }
        fs::create_dir_all(dir.path().join("node_modules")).unwrap();
        std::os::unix::fs::symlink("../packages/math", dir.path().join("node_modules/math"))
            .unwrap();
        setup::setup_git(dir.path()).unwrap();
        for changed in ["packages/math/fast/main.js", "packages/math/fast/esm.mjs"] {
            let selected = affected(dir.path(), &["--changed", changed]);
            assert!(
                selected.contains(JEST_TOTAL),
                "{request}, {changed}: {selected:?}"
            );
            assert!(
                !selected.contains(JEST_GREET),
                "{request}, {changed}: {selected:?}"
            );
        }
    }
}

/// A reference that names the file of the directory itself is not one to
/// the directory: no field of the manifest decides what it loads.
#[cfg(unix)]
#[test]
fn a_file_of_a_directory_with_a_manifest_that_is_named_itself_is_followed_alone() {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("trace_jest", dir.path()).unwrap();
    fs::create_dir_all(dir.path().join("packages/math/fast")).unwrap();
    for (path, text) in [
        (
            "packages/math/fast/package.json",
            "{ \"main\": \"./main.js\", \"module\": \"./esm.mjs\" }\n",
        ),
        (
            "packages/math/fast/main.js",
            "module.exports = require(\"../src/index.js\");\n",
        ),
        (
            "packages/math/fast/esm.mjs",
            "export * from \"../src/index.js\";\n",
        ),
        (
            "packages/app/src/total.js",
            "const { add, mul } = require(\"math/fast/main\");\nmodule.exports = { total: (price, \
             count, shipping) => add(mul(price, count), shipping) };\n",
        ),
    ] {
        fs::write(dir.path().join(path), text).unwrap();
    }
    fs::create_dir_all(dir.path().join("node_modules")).unwrap();
    std::os::unix::fs::symlink("../packages/math", dir.path().join("node_modules/math")).unwrap();
    setup::setup_git(dir.path()).unwrap();
    let selected = affected(dir.path(), &["--changed", "packages/math/fast/main.js"]);
    assert!(selected.contains(JEST_TOTAL), "{selected:?}");
    let selected = affected(dir.path(), &["--changed", "packages/math/fast/esm.mjs"]);
    assert!(!selected.contains(JEST_TOTAL), "{selected:?}");
}

// ---------------------------------------------------------------------------
// A reporter that is a file of the repository runs in the runner with every
// test of the project, and one that throws fails the run: the file and what it
// imports are inputs of the project's tests.

#[cfg(unix)]
#[test]
fn a_reporter_file_of_the_repository_selects_the_tests_of_a_jest_project() {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("trace_jest", dir.path()).unwrap();
    for (path, text) in [
        (
            "packages/math/jest.config.js",
            "module.exports = {\n  testEnvironment: \"node\",\n  testMatch: \
             [\"<rootDir>/test/**/*.test.js\"],\n  reporters: [\"default\", \
             [\"<rootDir>/tools/reporter.js\", { verbose: true }]],\n  testResultsProcessor: \
             \"./tools/processor.js\",\n};\n",
        ),
        (
            "packages/math/tools/reporter.js",
            "const { label } = require(\"./label\");\nmodule.exports = class {\n  onRunComplete() \
             {\n    console.log(label);\n  }\n};\n",
        ),
        (
            "packages/math/tools/label.js",
            "module.exports = { label: \"done\" };\n",
        ),
        (
            "packages/math/tools/processor.js",
            "module.exports = (results) => results;\n",
        ),
    ] {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    setup::setup_git(dir.path()).unwrap();
    for changed in [
        "packages/math/tools/reporter.js",
        "packages/math/tools/label.js",
        "packages/math/tools/processor.js",
    ] {
        let selected = affected(dir.path(), &["--changed", changed]);
        assert!(
            [JEST_ADD, JEST_MUL].iter().all(|t| selected.contains(*t)),
            "{changed}: {selected:?}"
        );
        assert!(!selected.contains(JEST_GREET), "{changed}: {selected:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_reporter_file_of_the_repository_selects_the_tests_of_a_vitest_project() {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("trace_vitest", dir.path()).unwrap();
    for (path, text) in [
        (
            "packages/web/vitest.config.ts",
            "import { defineConfig } from \"vitest/config\";\n\nexport default defineConfig({\n  \
             test: {\n    include: [\"test/**/*.test.ts\"],\n    reporters: [\"default\", \
             \"./tools/reporter.ts\"],\n  },\n});\n",
        ),
        (
            "packages/web/tools/reporter.ts",
            "import { label } from \"./label\";\n\nexport default class {\n  onFinished() {\n    \
             console.log(label);\n  }\n}\n",
        ),
        (
            "packages/web/tools/label.ts",
            "export const label = \"done\";\n",
        ),
    ] {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    setup::setup_git(dir.path()).unwrap();
    for changed in [
        "packages/web/tools/reporter.ts",
        "packages/web/tools/label.ts",
    ] {
        let selected = affected(dir.path(), &["--changed", changed]);
        assert_selects(&selected, &[VITEST_FORMAT], &[VITEST_SLUG, VITEST_CLAMP]);
    }
}
