#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, process::Command};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn run_env(root: &Path, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut c = Command::new(support::harness());
    c.args(args)
        .current_dir(root)
        .env("TURBO_TRACE_DEBUG_HINTS", root.join("hints.toml"));
    for (k, v) in env {
        c.env(k, v);
    }
    let o = c.output().expect("run the harness");
    (
        o.status.code().expect("exit code"),
        String::from_utf8(o.stdout).unwrap(),
        String::from_utf8(o.stderr).unwrap(),
    )
}

fn run(root: &Path, args: &[&str]) -> (i32, String, String) {
    run_env(root, args, &[])
}

fn lint(root: &Path, extra: &[&str]) -> (i32, String) {
    let mut args = vec!["lint", "--tests", "jest"];
    args.extend_from_slice(extra);
    let (code, out, err) = run(root, &args);
    assert!(code == 0 || code == 1, "harness {args:?}: {err}");
    (code, out)
}

fn lint_json(root: &Path, extra: &[&str]) -> (i32, serde_json::Value) {
    let mut args = vec!["--format", "json"];
    args.extend_from_slice(extra);
    let (code, out) = lint(root, &args);
    (code, serde_json::from_str(&out).expect("json"))
}

const LOAD: &str = "exports.load = function (name) {\n  return require(name);\n};\n";
const MESSAGE: &str =
    "the specifier is the parameter `name` of `exports.load`: any module can be loaded here";
const KEY: &str = "computed_specifier/param: name; parameter exports.load#0";
const FIX: &str = "give the specifier a literal prefix: `import(`./handlers/${name}`)` or \
                   `require(path.join(__dirname, 'handlers', name))`";
const BASELINE: &str = "lint-baseline.json";

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    write(r, "src/load.js", LOAD);
    write(
        r,
        "src/prefix.js",
        "const path = require('path');\nexports.a = (name) => \
         import(`./handlers/${name}`);\nexports.b = (name) => require(path.join(__dirname, \
         'handlers', name));\nconst HANDLERS = { a: () => import('./handlers/a') };\nexports.c = \
         (name) => HANDLERS[name]();\n",
    );
    write(r, "src/handlers/a.js", "module.exports = 1;\n");
    write(r, "src/plain.js", "module.exports = 1;\n");
    for (t, deps) in [
        ("a", &["load", "prefix"][..]),
        ("b", &["load"]),
        ("c", &["plain"]),
    ] {
        let mut src = String::new();
        for dep in deps {
            src.push_str(&format!("require('../src/{dep}');\n"));
        }
        src.push_str(&format!("test('{t}', () => {{}});\n"));
        write(r, &format!("test/{t}.test.js"), &src);
    }
    write(r, "docs/readme.txt", "x");
    d
}

fn add_other(r: &Path) {
    write(
        r,
        "src/other.js",
        "exports.other = function (mod) {\n  return require(mod);\n};\n",
    );
    write(
        r,
        "test/c.test.js",
        "require('../src/plain');\nrequire('../src/other');\ntest('c', () => {});\n",
    );
}

#[test]
fn an_unconstrained_load_is_a_new_finding() {
    let d = repo();
    let r = d.path();
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 1, "{out}");
    let lines: Vec<&str> = out.lines().collect();
    let (head, fix) = (
        format!("src/load.js:2  unconstrained-load  {MESSAGE}"),
        format!("  fix: {FIX}"),
    );
    assert_eq!(
        lines,
        [
            head.as_str(),
            "  holds 2 tests on the floor (2 only this site)",
            fix.as_str(),
            "       or check it before the load: `if (!name.startsWith('./handlers/')) throw …` \
             (turbo trace then bounds the load to that directory)",
            "",
            "1 new, 0 baselined, 0 suppressed, 0 stale; 2 of 3 tests on the floor",
        ],
        "{out}"
    );
    assert!(!out.contains("src/prefix.js"), "{out}");

    let (code, all, _) = run(r, &["lint"]);
    assert_eq!((code, all.as_str()), (1, out.as_str()));
    let (code, _, err) = run(r, &["lint", "--no-refresh", "--stats"]);
    assert_eq!(code, 1);
    assert!(
        err.lines()
            .any(|l| l.starts_with("lint: 1 finding(s) from 3 rule(s), 3 entr(ies);")),
        "{err}"
    );
}

#[test]
fn baseline_round_trip() {
    let d = repo();
    let r = d.path();
    let (code, out) = lint(r, &["--update-baseline"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out,
        "lint-baseline.json: 1 finding(s) written as 1 entr(ies)\n"
    );
    assert_eq!(
        std::fs::read_to_string(r.join(BASELINE)).unwrap(),
        format!(
            "{{\n  \"version\": 1,\n  \"entries\": [\n    {{ \"rule\": \"unconstrained-load\", \
             \"file\": \"src/load.js\", \"key\": \"{KEY}\", \"count\": 1 }}\n  ]\n}}\n"
        )
    );
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 0, "{out}");
    let row = format!("       2  src/load.js:2  unconstrained-load  {MESSAGE}");
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        [
            "baselined: 1 finding(s) accepted by lint-baseline.json, by the tests they hold on \
             the floor",
            row.as_str(),
            "",
            "0 new, 1 baselined, 0 suppressed, 0 stale; 2 of 3 tests on the floor",
        ],
        "{out}"
    );
    assert_eq!(lint(r, &["--no-baseline"]).0, 1);

    write(r, "src/load.js", &format!("// loads plugins\n\n{LOAD}"));
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("  src/load.js:4  unconstrained-load  "),
        "{out}"
    );

    add_other(r);
    let (code, v) = lint_json(r, &[]);
    assert_eq!(code, 1, "{v}");
    let status: Vec<(&str, &str)> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["file"].as_str().unwrap(), f["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        status,
        [("src/load.js", "baselined"), ("src/other.js", "new")]
    );
    assert_eq!(v["summary"]["new"], 1);
    assert_eq!(v["summary"]["baselined"], 1);
    let (_, out) = lint(r, &[]);
    assert!(
        out.starts_with("src/other.js:2  unconstrained-load  "),
        "{out}"
    );
    assert!(
        out.contains("1 new, 1 baselined, 0 suppressed, 0 stale; 3 of 3 tests"),
        "{out}"
    );

    write(
        r,
        "src/load.js",
        "exports.load = function (name) {\n  require(name);\n  return require(name);\n};\n",
    );
    let (_, v) = lint_json(r, &[]);
    let status: Vec<(u64, &str)> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["file"] == "src/load.js")
        .map(|f| (f["line"].as_u64().unwrap(), f["status"].as_str().unwrap()))
        .collect();
    assert_eq!(status, [(2, "baselined"), (3, "new")], "{v}");
    write(r, "src/load.js", LOAD);

    assert_eq!(lint(r, &["--update-baseline"]).0, 0);
    assert_eq!(lint(r, &[]).0, 0);
    write(
        r,
        "src/load.js",
        "exports.load = function () {\n  return require('./plain');\n};\n",
    );
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains(
            "stale baseline entries: lint-baseline.json lists findings that are gone. Update the \
             baseline and commit the file."
        ),
        "{out}"
    );
    assert!(
        out.contains(&format!("  src/load.js  unconstrained-load  {KEY}\n")),
        "{out}"
    );
    assert!(
        out.contains("0 new, 1 baselined, 0 suppressed, 1 stale; 1 of 3 tests"),
        "{out}"
    );
    let (_, v) = lint_json(r, &[]);
    assert_eq!(
        v["stale"],
        serde_json::json!([{
            "rule": "unconstrained-load", "file": "src/load.js", "key": KEY, "count": 1,
            "severity": "error",
        }])
    );
    assert_eq!(v["summary"]["ok"], false);
    assert_eq!(lint(r, &["--update-baseline"]).0, 0);
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 0, "{out}");
    assert!(
        !std::fs::read_to_string(r.join(BASELINE))
            .unwrap()
            .contains("src/load.js")
    );

    assert_eq!(lint(r, &["--baseline", "elsewhere.json"]).0, 1);
    assert_eq!(
        lint(r, &["--baseline", "elsewhere.json", "--update-baseline"]).0,
        0
    );
    assert_eq!(lint(r, &["--baseline", "elsewhere.json"]).0, 0);
    write(r, "broken.json", "{\"version\": 9, \"entries\": []}\n");
    let (code, _, err) = run(r, &["lint", "--baseline", "broken.json"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("broken.json") && err.contains("format version 9"),
        "{err}"
    );
}

#[test]
fn suppression_comments() {
    let d = repo();
    let r = d.path();
    write(
        r,
        "src/load.js",
        "exports.load = function (name) {\n  // turbo-trace-ignore unconstrained-load: plugins \
         are installed by the user\n  return require(name);\n};\n",
    );
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out,
        "0 new, 0 baselined, 1 suppressed, 0 stale; 2 of 3 tests on the floor\n"
    );
    let (_, v) = lint_json(r, &[]);
    let f = &v["findings"][0];
    assert_eq!(f["status"], "suppressed");
    assert_eq!(f["reason"], "plugins are installed by the user");
    assert_eq!(f["line"], 3);
    assert_eq!(v["summary"]["suppressed"], 1);
    assert_eq!(v["summary"]["ok"], true);
    let (_, out) = lint(r, &["--update-baseline"]);
    assert_eq!(
        out,
        "lint-baseline.json: 0 finding(s) written as 0 entr(ies); 1 suppressed finding(s) are not \
         in the baseline\n"
    );
    std::fs::remove_file(r.join(BASELINE)).unwrap();
    let (code, selected, _) = run(
        r,
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            "docs/readme.txt",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(
        selected.lines().collect::<Vec<_>>(),
        ["test/a.test.js", "test/b.test.js"]
    );

    write(
        r,
        "src/load.js",
        "exports.load = function (name) {\n  return require(name); /* turbo-trace-ignore \
         unconstrained-load: see above */\n};\n",
    );
    assert_eq!(lint(r, &[]).0, 0);

    write(
        r,
        "src/load.js",
        "exports.load = function (name) {\n  // turbo-trace-ignore unconstrained-load\n  return \
         require(name);\n};\n",
    );
    let (code, v) = lint_json(r, &[]);
    assert_eq!(code, 1, "{v}");
    let got: Vec<(&str, u64, &str, &str)> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["rule"].as_str().unwrap(),
                f["line"].as_u64().unwrap(),
                f["severity"].as_str().unwrap(),
                f["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("invalid-suppression", 2, "error", "new"),
            ("unconstrained-load", 3, "error", "new"),
        ]
    );
    assert!(
        v["findings"][0]["message"]
            .as_str()
            .unwrap()
            .contains("needs a reason"),
        "{v}"
    );
    assert_eq!(lint(r, &["--update-baseline"]).0, 0);
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.starts_with("src/load.js:2  invalid-suppression  "),
        "{out}"
    );
    assert!(
        out.contains("1 new, 1 baselined, 0 suppressed, 0 stale"),
        "{out}"
    );
    let (code, _, err) = run(r, &["lint", "--rule", "invalid-suppression=off"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("`invalid-suppression` is not a rule that can be configured"),
        "{err}"
    );
    std::fs::remove_file(r.join(BASELINE)).unwrap();

    write(
        r,
        "src/load.js",
        "exports.load = function (name) {\n  // turbo-trace-ignore unconstrained-loads: typo\n  \
         return require(name);\n};\n",
    );
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 1);
    assert!(
        out.contains(
            "src/load.js:2  invalid-suppression  a suppression names the unknown rule \
             `unconstrained-loads`"
        ),
        "{out}"
    );

    write(
        r,
        "src/load.js",
        "// turbo-trace-ignore unconstrained-load: nothing here\nexports.load = function (name) \
         {\n  // turbo-trace-ignore unconstrained-load: plugins\n  return require(name);\n};\n",
    );
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        [
            "warnings (they do not fail the check):",
            "src/load.js:1  unused-suppression  this suppression matches no `unconstrained-load` \
             finding on its line or the next",
            "  fix: remove the comment",
            "",
            "1 new, 0 baselined, 1 suppressed, 0 stale; 2 of 3 tests on the floor",
        ],
        "{out}"
    );
}

#[test]
fn rules_are_switched_by_flag_and_by_config() {
    let d = repo();
    let r = d.path();
    let (code, out) = lint(r, &["--rule", "unconstrained-load=off"]);
    assert_eq!(
        (code, out.as_str()),
        (0, "0 new, 0 baselined, 0 suppressed, 0 stale\n")
    );
    let (code, out) = lint(r, &["--rule", "unconstrained-load=warn"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.starts_with(
            "warnings (they do not fail the check):\nsrc/load.js:2  unconstrained-load  "
        ),
        "{out}"
    );
    let (code, _, err) = run(r, &["lint", "--rule", "no-such-rule=error"]);
    assert_eq!(code, 1);
    assert!(
        err.contains(
            "unknown rule `no-such-rule`: the rules are unconstrained-load, unconstrained-read, \
             unresolved-reference"
        ),
        "{err}"
    );
    let (code, _, err) = run(r, &["lint", "--rule", "unconstrained-load=fatal"]);
    assert_eq!(code, 1);
    assert!(err.contains("expected off, warn or error"), "{err}");
    let (code, _, err) = run(r, &["lint", "--rule", "unconstrained-load"]);
    assert_eq!(code, 1);
    assert!(err.contains("expected <rule>=off|warn|error"), "{err}");

    write(
        r,
        "hints.toml",
        "[lint]\nbaseline = \"ci/lint-baseline.json\"\ntests = [\"jest\"]\nexclude = \
         [\"src/legacy/**\"]\n\n[lint.rules]\nunconstrained-load = \"warn\"\nunconstrained-read = \
         \"off\"\n",
    );
    let (code, out, err) = run(r, &["lint"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        out.starts_with("warnings (they do not fail the check):\nsrc/load.js:2  "),
        "{out}"
    );
    let (code, rules, _) = run(r, &["lint", "--list-rules"]);
    assert_eq!(code, 0);
    let rules: Vec<Vec<&str>> = rules
        .lines()
        .map(|l| l.split_whitespace().take(2).collect())
        .collect();
    assert_eq!(
        rules,
        [
            ["unconstrained-load", "warn"],
            ["unconstrained-read", "off"],
            ["unresolved-reference", "off"],
            ["undeclared-dependency", "off"],
            ["test-pattern-above-root", "warn"],
            ["go-working-directory", "warn"],
            ["cwd-path-explained", "off"]
        ]
    );
    let error = ["--rule", "unconstrained-load=error"];
    assert_eq!(lint(r, &error).0, 1);
    let (_, out) = lint(r, &["--update-baseline"]);
    assert!(
        out.starts_with("ci/lint-baseline.json: 1 finding(s) written"),
        "{out}"
    );
    assert!(r.join("ci/lint-baseline.json").is_file() && !r.join(BASELINE).exists());
    assert_eq!(lint(r, &error).0, 0);
    write(
        r,
        "src/load.js",
        "exports.load = () => require('./plain');\n",
    );
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains(&format!(
            "  src/load.js  unconstrained-load  {KEY}  (warning)\n"
        )),
        "{out}"
    );
    assert_eq!(lint(r, &error).0, 1);
    let (code, out) = lint(r, &["--rule", "unconstrained-load=off"]);
    assert_eq!(
        (code, out.as_str()),
        (0, "0 new, 0 baselined, 0 suppressed, 0 stale\n")
    );
    write(r, "src/load.js", LOAD);

    write(r, "src/legacy/old.js", "exports.old = (m) => require(m);\n");
    write(
        r,
        "test/c.test.js",
        "require('../src/plain');\nrequire('../src/legacy/old');\ntest('c', () => {});\n",
    );
    let (code, out) = lint(r, &error);
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains("src/legacy/old.js"), "{out}");
    assert!(
        out.contains("0 new, 1 baselined, 0 suppressed, 0 stale; 3 of 3 tests"),
        "{out}"
    );
    std::fs::remove_file(r.join("ci/lint-baseline.json")).unwrap();
    let (code, out) = lint(r, &[error[0], error[1], "--exclude", "src/*.js"]);
    assert_eq!(
        (code, out.as_str()),
        (
            0,
            "0 new, 0 baselined, 0 suppressed, 0 stale; 3 of 3 tests on the floor\n"
        )
    );

    let (code, selected, err) = run(
        r,
        &["affected", "--tests", "jest", "--changed", "src/plain.js"],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        selected.lines().any(|l| l == "test/c.test.js"),
        "{selected}"
    );
    let (code, floor, err) = run(r, &["floor", "--tests", "jest"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        floor.starts_with("uncertainty floor: 3 of 3 entries"),
        "{floor}"
    );

    write(r, "hints.toml", "[lint.rules]\nno-such-rule = \"error\"\n");
    let (code, _, err) = run(r, &["lint"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("hints.toml: unknown rule `no-such-rule`"),
        "{err}"
    );
    write(r, "hints.toml", "[lint]\nbaselin = \"x.json\"\n");
    let (code, _, err) = run(r, &["lint"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("hints.toml") && err.contains("baselin"),
        "{err}"
    );
}

#[test]
fn reads_are_a_separate_rule_that_is_off_by_default() {
    let d = repo();
    let r = d.path();
    write(
        r,
        "src/plain.js",
        "const fs = require('fs');\nexports.read = (p) => fs.readFileSync(p, 'utf8');\n",
    );
    let names_off = [("TURBO_TRACE_DEBUG_NAMES", "0")];
    let json = |extra: &[&str], env: &[(&str, &str)]| -> serde_json::Value {
        let mut args = vec!["lint", "--tests", "jest", "--format", "json"];
        args.extend_from_slice(extra);
        let (_, out, err) = run_env(r, &args, env);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}{err}"))
    };
    let rules = |v: &serde_json::Value| -> Vec<(String, String)> {
        v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["rule"].as_str().unwrap().to_owned(),
                    f["file"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let load = ("unconstrained-load".to_owned(), "src/load.js".to_owned());
    let read = ("unconstrained-read".to_owned(), "src/plain.js".to_owned());
    assert_eq!(rules(&json(&[], &names_off)), std::slice::from_ref(&load));
    let on = ["--rule", "unconstrained-read=error"];
    let v = json(&on, &names_off);
    assert_eq!(rules(&v), [load.clone(), read]);
    let f = &v["findings"][1];
    assert_eq!(f["line"], 2);
    assert_eq!(
        f["key"],
        "computed_specifier/param: p; parameter exports.read#0"
    );
    assert_eq!(
        f["message"],
        "the path is the parameter `p` of `exports.read`: any file can be read here"
    );
    assert_eq!(f["cost"], serde_json::json!({"reached": 1, "exclusive": 1}));
    assert!(
        f["fix"]
            .as_str()
            .unwrap()
            .starts_with("give the path a literal directory")
    );
    assert_eq!(rules(&json(&on, &[])), [load]);
}

#[test]
fn unresolved_references_are_a_rule_of_their_own() {
    let d = repo();
    let r = d.path();
    write(
        r,
        "scripts/run.sh",
        "#!/bin/sh\n. ./scripts/missing-env.sh\n",
    );
    write(
        r,
        "test/c.test.js",
        "const { execFileSync } = require('child_process');\nconst path = \
         require('path');\ntest('c', () => { execFileSync(path.join(__dirname, \
         '../scripts/run.sh')); });\n",
    );
    let (_, v) = lint_json(r, &[]);
    let of = |v: &serde_json::Value, rule: &str| -> Vec<String> {
        v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["rule"] == rule)
            .map(|f| f["file"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(of(&v, "unconstrained-load"), ["src/load.js"], "{v}");
    assert!(of(&v, "unresolved-reference").is_empty(), "{v}");
    let (code, v) = lint_json(r, &["--rule", "unresolved-reference=error"]);
    assert_eq!(code, 1);
    assert_eq!(of(&v, "unconstrained-load"), ["src/load.js"], "{v}");
    for f in v["findings"].as_array().unwrap() {
        if f["rule"] == "unresolved-reference" {
            assert!(
                f["message"]
                    .as_str()
                    .unwrap()
                    .contains("names nothing turbo trace can find"),
                "{f}"
            );
            assert!(
                f["key"]
                    .as_str()
                    .unwrap()
                    .starts_with("unresolved_specifier/")
            );
        }
    }
}

#[test]
fn json_and_github_formats() {
    let d = repo();
    let r = d.path();
    add_other(r);
    let (code, v) = lint_json(r, &[]);
    assert_eq!(code, 1);
    assert_eq!(v["version"], 1);
    assert_eq!(
        v["summary"],
        serde_json::json!({
            "ok": false, "new": 2, "errors": 2, "warnings": 0, "baselined": 0, "suppressed": 0,
            "stale": 0, "tests": 3, "floor": 3,
        })
    );
    assert_eq!(v["stale"], serde_json::json!([]));
    assert_eq!(
        v["findings"][0],
        serde_json::json!({
            "rule": "unconstrained-load",
            "severity": "error",
            "status": "new",
            "file": "src/load.js",
            "line": 2,
            "key": KEY,
            "message": MESSAGE,
            "cost": {"reached": 2, "exclusive": 2},
            "fix": format!("{FIX}\nor check it before the load: `if (!name.startsWith('./handlers/')) throw …` (turbo trace then bounds the load to that directory)"),
        })
    );
    assert_eq!(v["findings"][1]["file"], "src/other.js");
    assert_eq!(
        v["findings"][1]["cost"],
        serde_json::json!({"reached": 1, "exclusive": 1})
    );
    assert_eq!(v["findings"].as_array().unwrap().len(), 2);

    let (code, out) = lint(r, &["--format", "github"]);
    assert_eq!(code, 1);
    let (first, second) = (
        format!(
            "::error file=src/load.js,line=2,title=turbo trace unconstrained-load::{MESSAGE}. \
             Holds 2 tests. Fix: {FIX}"
        ),
        format!(
            "::error file=src/other.js,line=2,title=turbo trace unconstrained-load::the specifier \
             is the parameter `mod` of `exports.other`: any module can be loaded here. Holds 1 \
             test. Fix: {FIX}"
        ),
    );
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        [
            first.as_str(),
            second.as_str(),
            "2 new, 0 baselined, 0 suppressed, 0 stale; 3 of 3 tests on the floor",
        ],
        "{out}"
    );
    assert_eq!(lint(r, &["--update-baseline"]).0, 0);
    write(
        r,
        "src/other.js",
        "// turbo-trace-ignore unconstrained-load: nothing here\nexports.other = () => \
         require('./plain');\nexports.more = (m) => require(m);\n",
    );
    let (code, out) = lint(r, &["--format", "github"]);
    assert_eq!(code, 1);
    let more = format!(
        "::error file=src/other.js,line=3,title=turbo trace unconstrained-load::the specifier is \
         the parameter `m` of `exports.more`: any module can be loaded here. Holds 1 test. Fix: \
         {FIX}"
    );
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        [
            "::warning file=src/other.js,line=1,title=turbo trace unused-suppression::this \
             suppression matches no `unconstrained-load` finding on its line or the next. Fix: \
             remove the comment",
            more.as_str(),
            "::error file=lint-baseline.json,title=turbo trace stale baseline entry::The baseline \
             lists a finding that is gone: src/other.js  unconstrained-load  \
             computed_specifier/param: mod; parameter exports.other#0. Update the baseline and \
             commit the file.",
            "2 new, 1 baselined, 0 suppressed, 1 stale; 3 of 3 tests on the floor",
        ],
        "{out}"
    );
}

#[test]
fn a_check_before_the_load_is_no_finding_unless_its_prefix_names_too_much() {
    let d = repo();
    let r = d.path();
    write(
        r,
        "src/load.js",
        "exports.load = function (name) {\n  if (typeof name !== 'string' || \
         !name.startsWith('./handlers/')) throw new Error('outside');\n  return \
         require(name);\n};\n",
    );
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains("src/load.js"), "{out}");

    write(
        r,
        "src/load.js",
        "const NAMES = { a: './handlers/a', one: './plain' };\nconst ALLOWED = ['./handlers/a', \
         './plain'];\nexports.load = function (name) {\n  if (ALLOWED.includes(name)) return \
         require(name);\n  return require(NAMES[name]);\n};\n",
    );
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains("src/load.js"), "{out}");
    write(
        r,
        "src/load.js",
        "const NAMES = { a: './handlers/a', gone: './handlers/gone' };\nexports.load = function \
         (name) {\n  return require(NAMES[name]);\n};\n",
    );
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 0, "{out}");
    write(
        r,
        "src/load.js",
        "exports.load = function (name) {\n  if (typeof name !== 'string' || \
         !name.startsWith('./handlers/')) throw new Error('outside');\n  return \
         require(name);\n};\n",
    );

    write(r, "src/handlers/b.js", "module.exports = 2;\n");
    write(r, "src/handlers/c.js", "module.exports = 3;\n");
    let (code, _, err) = run(r, &["graph", "build", "--max-glob", "2"]);
    assert_eq!(code, 0, "{err}");
    let (code, v) = lint_json(r, &["--no-refresh"]);
    assert_eq!(code, 1, "{v}");
    let f = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["file"] == "src/load.js")
        .unwrap_or_else(|| panic!("{v}"));
    assert_eq!(f["rule"], "unconstrained-load");
    let message = f["message"].as_str().unwrap();
    assert!(
        message.starts_with("the load is held to a pattern that is not expanded"),
        "{message}"
    );
    assert!(
        f["fix"]
            .as_str()
            .unwrap()
            .starts_with("name one directory in the prefix or the check"),
        "{f}"
    );
}

#[cfg(unix)]
fn workspace() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(
        r,
        "pnpm-workspace.yaml",
        "packages:\n  - 'services/*'\n  - 'packages/*'\n",
    );
    let packages: [(&str, &str, &[&str]); 5] = [
        ("packages/h", "@x/h", &[]),
        ("packages/dep", "@x/dep", &[]),
        ("packages/far", "@x/far", &[]),
        ("services/c", "svc-c", &["@x/h"]),
        ("services/d", "svc-d", &["@x/h", "@x/dep"]),
    ];
    for (dir, name, deps) in packages {
        let list: Vec<String> = deps
            .iter()
            .map(|d| format!(r#""{d}":"workspace:*""#))
            .collect();
        write(
            r,
            &format!("{dir}/package.json"),
            &format!(
                r#"{{"name":"{name}","version":"1.0.0","dependencies":{{{}}}}}"#,
                list.join(",")
            ),
        );
        for dep in deps {
            let target = packages.iter().find(|p| p.1 == *dep).unwrap().0;
            let link = r.join(dir).join("node_modules").join(dep);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            turborepo_trace_core::os::symlink(r.join(target), link).unwrap();
        }
    }
    write(r, "packages/h/src/load.js", LOAD);
    write(
        r,
        "packages/h/src/only.js",
        "exports.only = function (mod) {\n  return require(mod);\n};\n",
    );
    write(r, "packages/dep/index.js", "module.exports = 1;\n");
    write(r, "packages/far/index.js", "module.exports = 2;\n");
    for (s, more) in [("c", "require('@x/h/src/only.js');\n"), ("d", "")] {
        write(
            r,
            &format!("services/{s}/jest.config.js"),
            "module.exports = {};\n",
        );
        write(
            r,
            &format!("services/{s}/test/{s}.test.js"),
            &format!("require('@x/h/src/load.js');\n{more}test('{s}', () => {{}});\n"),
        );
    }
    d
}

#[cfg(unix)]
#[test]
fn lint_uncertainty_and_affected_agree_under_every_switch() {
    let d = workspace();
    let r = d.path();
    write(
        r,
        "packages/h/src/read.js",
        "const fs = require('fs');\nexports.read = function (p) {\n  return fs.readFileSync(p, \
         'utf8');\n};\n",
    );
    write(
        r,
        "services/d/test/d.test.js",
        "require('@x/h/src/load.js');\nconst { read } = require('@x/h/src/read.js');\ntest('d', \
         () => { read(process.env.DATA); });\n",
    );
    let service = |s: &str, manifest: &str, config: &str, test: &str| {
        write(r, &format!("services/{s}/package.json"), manifest);
        write(r, &format!("services/{s}/jest.config.js"), config);
        write(r, &format!("services/{s}/test/{s}.test.js"), test);
    };
    let plain = |s: &str| format!(r#"{{"name":"svc-{s}","version":"1.0.0"}}"#);
    service(
        "e",
        &plain("e"),
        "module.exports = { resolver: './resolver.js' };\n",
        "test('e', () => {});\n",
    );
    write(
        r,
        "services/e/resolver.js",
        "module.exports = (request, options) => options.defaultResolver(request, options);\n",
    );
    service(
        "f",
        &plain("f"),
        "module.exports = {};\n",
        "require('../app/main');\ntest('f', () => {});\n",
    );
    write(
        r,
        "services/f/app/jsconfig.json",
        r#"{"extends": "./.generated/tsconfig.json"}"#,
    );
    write(r, "services/f/app/main.js", "module.exports = 1;\n");
    service(
        "g",
        r#"{"name":"svc-g","version":"1.0.0","dependencies":{"left-pad":"^1"}}"#,
        "module.exports = {};\n",
        "const { createRequire } = require('module');\nconst inner = \
         createRequire(require.resolve('left-pad'))('./inner.js');\ntest('g', () => { inner; });\n",
    );
    write(
        r,
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\nimporters:\n  .: {}\n  services/g:\n    dependencies:\n      left-pad:\n        specifier: ^1\n        version: 1.3.0\npackages:\n  left-pad@1.3.0:\n    resolution: {integrity: sha512-pad}\nsnapshots:\n  left-pad@1.3.0: {}\n",
    );
    service(
        "k",
        &plain("k"),
        "module.exports = {};\n",
        "require('../tools');\ntest('k', () => {});\n",
    );
    write(
        r,
        "services/k/tools.js",
        "const path = require('path');\nconst { execSync } = require('child_process');\nconst { \
         read } = require('./reader');\nconst root = path.resolve(__dirname, '..', \
         '..');\nexports.status = () => execSync('git status --porcelain', { cwd: root \
         });\nexports.own = (name) => read(path.join(__dirname, 'data', name));\n",
    );
    write(
        r,
        "services/k/reader.js",
        "exports.read = (p) => require('fs').readFileSync(p, 'utf8');\n",
    );
    write(r, "services/k/data/x.txt", "x\n");
    let mut frameworks = vec!["--tests", "jest"];
    if false {
        frameworks.extend(["--tests", "pytest"]);
        write(r, "pytest.ini", "[pytest]\n");
        write(
            r,
            "app/pyproject.toml",
            "[project]\nname = \"app\"\nversion = \"1.0\"\ndependencies = [\"psycopg>=3\"]\n",
        );
        write(r, "app/__init__.py", "");
        write(
            r,
            "app/db.py",
            "import psycopg\n\n\ndef connect():\n    return psycopg.connect()\n",
        );
        write(
            r,
            "tests/test_db.py",
            "from app.db import connect\n\n\ndef test_db():\n    assert connect\n",
        );
    }
    let count = |text: &str, before: &str| -> (usize, usize) {
        let (head, _) = text.rsplit_once(before).unwrap_or_else(|| panic!("{text}"));
        let mut words = head.split_whitespace().rev();
        let total = words.next().unwrap().parse().unwrap();
        assert_eq!(words.next(), Some("of"), "{text}");
        (words.next().unwrap().parse().unwrap(), total)
    };
    let python = usize::from(false);
    let switches: [(&str, &str, usize, usize); 11] = [
        ("", "", 0, 0),
        ("TURBO_TRACE_DEBUG_NAMES", "0", 2, 0),
        ("TURBO_TRACE_DEBUG_NAMES_PACKAGE", "0", 0, 0),
        ("TURBO_TRACE_DEBUG_NAMES_TASK_RUNNER", "0", 0, 0),
        ("TURBO_TRACE_DEBUG_LOADS_PACKAGE", "0", 3, 0),
        ("TURBO_TRACE_DEBUG_LOADS_STEP", "0", 0, 0),
        ("TURBO_TRACE_DEBUG_ANCHORS_OFF", "child", 0, 1),
        ("TURBO_TRACE_DEBUG_FW_LOADS", "0", 1, 0),
        ("TURBO_TRACE_DEBUG_LOCATED_PACKAGE", "0", 0, 0),
        ("TURBO_TRACE_DEBUG_TSCONFIG_PROBED", "0", 1, 0),
        ("TURBO_TRACE_DEBUG_PY_DECLARED", "0", python, 0),
    ];
    let mut seen = Vec::new();
    let mut declared = Vec::new();
    for (i, (switch, value, ..)) in switches.iter().enumerate() {
        let env: &[(&str, &str)] = if switch.is_empty() {
            &[]
        } else {
            &[(switch, value)]
        };
        let graph = format!(".tt-{i}");
        let run = |command: &str, more: &[&str]| {
            let mut args = vec![command, "--graph", graph.as_str()];
            args.extend(&frameworks);
            args.extend(more);
            run_env(r, &args, env)
        };
        let (code, out, err) = run("lint", &[]);
        assert!(code == 0 || code == 1, "{switch}: {err}");
        let lint = count(&out, " tests on the floor");
        let (code, out, err) = run("floor", &[]);
        assert_eq!(code, 0, "{switch}: {err}");
        assert!(out.starts_with("uncertainty floor: "), "{out}");
        let floor = count(out.lines().next().unwrap(), " entries");
        let (code, out, err) = run("floor", &["--json"]);
        assert_eq!(code, 0, "{switch}: {err}");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        declared.push(v["records"]["declared"].as_u64().unwrap_or(0));
        let (code, out, err) = run("affected", &["--changed", "no/such/file"]);
        assert_eq!(code, 0, "{switch}: {err}");
        assert_eq!(lint, floor, "{switch}: lint and uncertainty");
        assert!(out.lines().count() >= lint.0, "{switch}: {out}");
        seen.push((lint.0, out.lines().count() - lint.0));
    }
    let expected: Vec<(usize, usize)> = switches.iter().map(|s| (s.2, s.3)).collect();
    assert_eq!(
        seen, expected,
        "(floor, selected by a change of nothing beyond it) per switch"
    );
    assert_eq!(declared[8], declared[0] + 1, "{declared:?}");
    let json = |env: &[(&str, &str)]| {
        let args = ["lint", "--tests", "jest", "--format", "json", "--rule"];
        let mut args = args.to_vec();
        args.extend([
            "unconstrained-read=warn",
            "--rule",
            "unresolved-reference=warn",
        ]);
        let (code, out, err) = run_env(r, &args, env);
        assert!(code == 0 || code == 1, "{err}");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        v["findings"].clone()
    };
    let findings = json(&[]);
    assert!(!findings.as_array().unwrap().is_empty());
    assert_eq!(
        findings,
        json(&[("TURBO_TRACE_DEBUG_NAMES_TASK_RUNNER", "0")])
    );
}

#[cfg(unix)]
#[test]
fn a_load_bounded_by_the_declared_packages_is_still_an_unconstrained_load() {
    let d = workspace();
    let r = d.path();
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 1, "{out}");
    let lines: Vec<&str> = out.lines().collect();
    let load = format!(
        "packages/h/src/load.js:2  unconstrained-load  {MESSAGE}; bounded to packages/h/ and the \
         packages it declares (1 of 6), and to the package of each test and what that declares"
    );
    let fix = format!("  fix: {FIX}");
    assert_eq!(
        lines[..4],
        [
            load.as_str(),
            "  reached by 2 tests, each selected when the change affects a package the load can \
             reach (1 reach no other unconstrained site)",
            fix.as_str(),
            "       or check it before the load: `if (!name.startsWith('./handlers/')) throw …` \
             (turbo trace then bounds the load to that directory)",
        ],
        "{out}"
    );
    assert!(
        out.contains(
            "packages/h/src/only.js:2  unconstrained-load  the specifier is the parameter `mod` \
             of `exports.only`: any module can be loaded here; bounded to packages/h/ and the \
             packages it declares (1 of 6), and to the package of each test and what that \
             declares\n  reached by 1 test, each selected when the change affects a package the \
             load can reach (0 reach no other unconstrained site)\n"
        ),
        "{out}"
    );
    let (code, closure, err) = run_env(
        r,
        &["lint", "--tests", "jest"],
        &[("TURBO_TRACE_DEBUG_LOADS_STEP", "0")],
    );
    assert_eq!(code, 1, "{closure}{err}");
    assert!(
        closure.contains(
            "; bounded to the packages each test's package depends on (tests of 2 packages reach \
             it, which depend on 4 of 6 packages)\n"
        ),
        "{closure}"
    );
    assert!(
        closure.contains("; bounded to the packages services/c/ depends on (2 of 6)\n"),
        "{closure}"
    );
    assert_eq!(
        lines.last().copied(),
        Some("2 new, 0 baselined, 0 suppressed, 0 stale; 0 of 2 tests on the floor"),
        "{out}"
    );
    let (_, v) = lint_json(r, &[]);
    assert_eq!(
        v["findings"][0]["cost"],
        serde_json::json!({"reached": 2, "exclusive": 1, "bounded": true})
    );
    assert_eq!(v["findings"][0]["key"], KEY);
    assert_eq!(v["summary"]["floor"], 0);

    const OPEN: &[(&str, &str)] = &[("TURBO_TRACE_DEBUG_LOADS_PACKAGE", "0")];
    let (code, open, err) = run_env(r, &["lint", "--tests", "jest"], OPEN);
    assert_eq!(code, 1, "{open}{err}");
    assert!(
        open.starts_with(&format!(
            "packages/h/src/load.js:2  unconstrained-load  {MESSAGE}\n  holds 2 tests on the \
             floor (1 only this site)\n"
        )),
        "{open}"
    );
    assert!(
        open.ends_with("2 new, 0 baselined, 0 suppressed, 0 stale; 2 of 2 tests on the floor\n"),
        "{open}"
    );
    let (code, _, err) = run_env(r, &["lint", "--tests", "jest", "--update-baseline"], OPEN);
    assert_eq!(code, 0, "{err}");
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.ends_with("0 new, 2 baselined, 0 suppressed, 0 stale; 0 of 2 tests on the floor\n"),
        "{out}"
    );
    std::fs::remove_file(r.join(BASELINE)).unwrap();
    write(
        r,
        "packages/h/src/only.js",
        "exports.only = function (mod) {\n  // turbo-trace-ignore unconstrained-load: plugins are \
         named by the caller\n  return require(mod);\n};\n",
    );
    let (code, out) = lint(r, &[]);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.ends_with("1 new, 0 baselined, 1 suppressed, 0 stale; 0 of 2 tests on the floor\n"),
        "{out}"
    );
}

#[cfg(unix)]
#[test]
fn undeclared_dependencies_are_a_rule_that_is_off_by_default() {
    let d = workspace();
    let r = d.path();
    for f in ["load", "only"] {
        write(
            r,
            &format!("packages/h/src/{f}.js"),
            "module.exports = 1;\n",
        );
    }
    write(r, "packages/far/data.json", "{}\n");
    write(r, "packages/far/types.ts", "export type T = number;\n");
    write(
        r,
        "services/c/src/reach.js",
        "const far = require('../../../packages/far/index.js');\nconst again = \
         require('../../../packages/far');\nconst fs = require('fs');\nconst path = \
         require('path');\nmodule.exports = [far, again, fs.readFileSync(path.join(__dirname, \
         '../../../packages/far/data.json'), 'utf8')];\n",
    );
    write(
        r,
        "services/c/src/types.ts",
        "import type { T } from '../../../packages/far/types';\nexport type U = T;\n",
    );
    write(
        r,
        "services/d/src/ok.js",
        "module.exports = [require('@x/dep'), require('../../../packages/dep/index.js')];\n",
    );
    write(
        r,
        "services/c/test/c.test.js",
        "require('@x/h/src/load.js');\nrequire('../src/reach');\ntest('c', () => {});\n",
    );

    let (code, out) = lint(r, &[]);
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains("undeclared-dependency"), "{out}");

    const ON: &[&str] = &["--rule", "undeclared-dependency=error"];
    let (code, out) = lint(r, ON);
    assert_eq!(code, 1, "{out}");
    let load = "services/c/src/reach.js:1  undeclared-dependency  loads packages/far/index.js of \
                packages/far/ (`../../../packages/far/index.js`, a relative path): services/c/ \
                does not declare `@x/far` (nor does a package it depends on); test selection \
                assumes that a file reaches only its own package and the packages it declares\n  \
                fix: declare the dependency: add `@x/far` to `dependencies` (or `devDependencies` \
                for a test or a tool) in services/c/package.json\n       or do not reach into \
                another package: import what it exports by its name once it is declared, or move \
                the shared code into a package both declare\n";
    assert!(out.contains(load), "{out}");
    assert!(
        out.contains(
            "services/c/src/reach.js:2  undeclared-dependency  loads packages/far/index.js of \
             packages/far/ (`../../../packages/far`, a relative path)"
        ),
        "{out}"
    );
    assert!(
        out.contains(
            "services/c/src/reach.js:5  undeclared-dependency  reads packages/far/data.json of \
             packages/far/ ("
        ),
        "{out}"
    );
    assert!(
        out.contains(
            "       or do not reach into another package: have that package export the data"
        ),
        "{out}"
    );
    assert!(
        out.contains(
            "services/c/src/types.ts:1  undeclared-dependency  imports the types of \
             packages/far/types.ts of packages/far/ (`../../../packages/far/types`, a relative \
             path)"
        ),
        "{out}"
    );
    assert!(
        out.contains(
            "add `@x/far` to `devDependencies` in services/c/package.json (types are erased, so a \
             dev dependency is enough)"
        ),
        "{out}"
    );
    assert!(!out.contains("services/d/"), "{out}");
    assert!(
        out.contains("\n4 new, 0 baselined, 0 suppressed, 0 stale; 0 of 2 tests on the floor\n"),
        "{out}"
    );

    let (code, out) = lint(r, &[ON[0], ON[1], "--update-baseline"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("4 finding(s) written as 3 entr(ies)"), "{out}");
    let baseline = std::fs::read_to_string(r.join(BASELINE)).unwrap();
    assert!(
        baseline.contains(r#"{ "rule": "undeclared-dependency", "file": "services/c/src/reach.js", "key": "loads packages/far/ (relative path)", "count": 2 }"#),
        "{baseline}"
    );
    assert!(
        baseline.contains(r#""key": "types packages/far/ (relative path)""#),
        "{baseline}"
    );
    assert_eq!(lint(r, ON).0, 0);
    write(
        r,
        "services/c/src/reach.js",
        "\n\nconst far = require('../../../packages/far/index.js');\nconst again = \
         require('../../../packages/far');\nconst third = \
         require('../../../packages/far/index');\nconst fs = require('fs');\nconst path = \
         require('path');\nmodule.exports = [far, again, third, \
         fs.readFileSync(path.join(__dirname, '../../../packages/far/data.json'), 'utf8')];\n",
    );
    let (code, out) = lint(r, ON);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("\n1 new, 4 baselined, 0 suppressed, 0 stale; 0 of 2 tests on the floor\n"),
        "{out}"
    );
    write(
        r,
        "services/c/package.json",
        r#"{"name":"svc-c","version":"1.0.0","dependencies":{"@x/h":"workspace:*","@x/far":"workspace:*"}}"#,
    );
    let (code, out) = lint(r, ON);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("\n0 new, 0 baselined, 0 suppressed, 3 stale; 0 of 2 tests on the floor\n"),
        "{out}"
    );
    let (code, _) = lint(r, &["--rule", "undeclared-dependency=warn"]);
    assert_eq!(code, 0);
    assert_eq!(lint(r, &[]).0, 0);
}

#[test]
fn a_test_pattern_that_matches_through_a_directory_above_the_root_is_reported() {
    let d = tempfile::tempdir().unwrap();
    let r = &d.path().canonicalize().unwrap().join("elsewhere/src/repo");
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"version":"1.0.0","workspaces":["*"]}"#,
    );
    for (dir, config) in [
        ("only", "{ testMatch: ['**/elsewhere/**'] }"),
        ("regex", "{ testRegex: 'elsewhere.*[.]js$' }"),
        ("inside", "{ testMatch: ['**/src/**/*.js'] }"),
        ("ignored", "{ testPathIgnorePatterns: ['/src/'] }"),
        ("rooted", "{ testMatch: ['<rootDir>/src/**/*.js'] }"),
        ("plain", "{}"),
    ] {
        write(
            r,
            &format!("{dir}/package.json"),
            &format!(r#"{{"name":"{dir}","version":"1.0.0"}}"#),
        );
        write(
            r,
            &format!("{dir}/jest.config.js"),
            &format!("module.exports = {config};\n"),
        );
        write(r, &format!("{dir}/lib.js"), "module.exports = 1;\n");
        for t in ["src/a.js", "checks/one.js", "checks/b.test.js"] {
            write(
                r,
                &format!("{dir}/{t}"),
                "require('../lib');\ntest('t', () => {});\n",
            );
        }
    }
    let (code, v) = lint_json(r, &[]);
    assert_eq!(code, 0, "{v}");
    let found: Vec<(&str, &str, &str)> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["rule"] == "test-pattern-above-root")
        .map(|f| {
            (
                f["file"].as_str().unwrap(),
                f["key"].as_str().unwrap(),
                f["severity"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("ignored/jest.config.js", "/src/", "warn"),
            ("inside/jest.config.js", "**/src/**/*.js", "warn"),
            ("only/jest.config.js", "**/elsewhere/**", "warn"),
            ("regex/jest.config.js", "elsewhere.*[.]js$", "warn"),
        ],
        "{v}"
    );
    let message = |file: &str| -> String {
        v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["file"] == file)
            .unwrap()["message"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        message("inside/jest.config.js"),
        "the test pattern `**/src/**/*.js` matches through `src` above the checkout: which files \
         are tests depends on where the repository is checked out (4 file(s) are tests here and \
         none in a checkout elsewhere, 0 are tests elsewhere and none here; for example \
         inside/checks/b.test.js)"
    );
    assert_eq!(
        message("ignored/jest.config.js"),
        "the pattern `/src/`, which leaves files out, matches through `src` above the checkout: \
         which files are tests depends on where the repository is checked out (0 file(s) are \
         tests here and none in a checkout elsewhere, 1 are tests elsewhere and none here; for \
         example ignored/checks/b.test.js)"
    );
    assert!(
        message("only/jest.config.js").starts_with(
            "the test pattern `**/elsewhere/**` matches through `elsewhere` above the checkout: "
        ),
        "{}",
        message("only/jest.config.js")
    );
    let (_, v) = lint_json(r, &["--rule", "test-pattern-above-root=off"]);
    assert!(
        !v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["rule"] == "test-pattern-above-root"),
        "{v}"
    );
    let (code, out, err) = run(
        r,
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            "inside/lib.js",
            "--explain",
            "inside/checks/one.js",
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains(
            "assumed: inside/checks/one.js is a jest test here and none in a checkout elsewhere: \
             the test pattern `**/src/**/*.js` matches through `src` above the checkout \
             (inside/jest.config.js); which files are tests depends on where the repository is \
             checked out"
        ),
        "{out}"
    );
    assert!(out.contains("affected inside/checks/one.js"), "{out}");
    let (code, out, err) = run(
        r,
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            "ignored/lib.js",
            "--explain",
            "ignored/checks/b.test.js",
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains(
            "assumed: ignored/checks/b.test.js is no jest test here and one in a checkout \
             elsewhere: the pattern `/src/`, which leaves files out, matches through `src` above \
             the checkout (ignored/jest.config.js)"
        ),
        "{out}"
    );
    assert!(
        out.contains("affected ignored/checks/b.test.js: an unknown test"),
        "{out}"
    );
}

#[test]
fn a_pattern_written_from_the_root_is_not_told_to_be_written_from_the_root() {
    let d = tempfile::tempdir().unwrap();
    let mut reported = Vec::new();
    for place in ["c++/repo", "a[x]/repo", "p(q)/repo", "x{y}/repo"] {
        let r = &d.path().canonicalize().unwrap().join(place);
        write(r, "package.json", r#"{"name":"p","version":"1.0.0"}"#);
        write(
            r,
            "jest.config.js",
            "module.exports = { testMatch: ['<rootDir>/src/**/*.test.js'], \
             testPathIgnorePatterns: ['<rootDir>/src/dist/'] };\n",
        );
        write(r, "lib.js", "module.exports = 1;\n");
        for t in ["src/a.test.js", "src/dist/b.test.js"] {
            write(r, t, "require('../lib');\ntest('t', () => {});\n");
        }
        let (code, v) = lint_json(r, &[]);
        assert_eq!(code, 0, "{v}");
        for f in v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["rule"] == "test-pattern-above-root")
        {
            let fix = f["fix"].as_str().unwrap();
            assert!(
                f["key"].as_str().unwrap().starts_with("<rootDir>"),
                "{place}: {f}"
            );
            assert!(
                !fix.contains("Write the pattern from the project root"),
                "{place}: {f}"
            );
            assert!(fix.contains("pattern syntax"), "{place}: {f}");
            reported.push(place);
        }
    }
    eprintln!("reported at: {reported:?}");
}
