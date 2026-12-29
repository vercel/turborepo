#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, process::Command};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn affected(root: &Path, changed: &str, extra: &[&str]) -> Vec<String> {
    let o = Command::new(support::harness())
        .args(["affected", "--tests", "jest", "--changed", changed])
        .args(extra)
        .current_dir(root)
        .env_remove("TURBO_TRACE_DEBUG_ENV")
        .env_remove("TURBO_TRACE_DEBUG_LOADS_PACKAGE")
        .env_remove("TURBO_TRACE_DEBUG_BIND")
        .output()
        .expect("run the harness");
    assert!(
        o.status.success(),
        "turbotrace failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mut v: Vec<String> = String::from_utf8(o.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    v.sort();
    v
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Place {
    Plain,
    Idiom,
    IdiomInline,
    Filename,
    IdiomLet,
    Beside,
    Elsewhere,
    Unknown,
}

const PLACES: [Place; 8] = [
    Place::Plain,
    Place::Idiom,
    Place::IdiomInline,
    Place::Filename,
    Place::IdiomLet,
    Place::Beside,
    Place::Elsewhere,
    Place::Unknown,
];

impl Place {
    fn loader(self, request: &str) -> (&'static str, String) {
        const CJS: &str = "const { createRequire } = require('node:module');\nconst path = \
                           require('node:path');\n";
        const ESM: &str =
            "import { createRequire } from 'node:module';\nimport path from 'node:path';\n";
        match self {
            Place::Plain => (
                "plugins.js",
                format!("{CJS}module.exports = () => require({request});\n"),
            ),
            Place::Idiom => (
                "plugins.mjs",
                format!(
                    "{ESM}const require = createRequire(import.meta.url);\nexport default () => \
                     require({request});\n"
                ),
            ),
            Place::IdiomInline => (
                "plugins.mjs",
                format!("{ESM}export default () => createRequire(import.meta.url)({request});\n"),
            ),
            Place::Filename => (
                "plugins.js",
                format!(
                    "{CJS}const req = createRequire(__filename);\nmodule.exports = () => \
                     req({request});\n"
                ),
            ),
            Place::IdiomLet => (
                "plugins.mjs",
                format!(
                    "{ESM}let req = createRequire(import.meta.url);\nexport default () => \
                     req({request});\n"
                ),
            ),
            Place::Beside => (
                "plugins.js",
                format!(
                    "{CJS}const req = createRequire(path.join(__dirname, \
                     'noop.js'));\nmodule.exports = () => req({request});\n"
                ),
            ),
            Place::Elsewhere => (
                "plugins.js",
                format!(
                    "{CJS}const req = createRequire(path.join(__dirname, '..', 'plugins', \
                     'noop.js'));\nmodule.exports = () => req({request});\n"
                ),
            ),
            Place::Unknown => (
                "plugins.js",
                format!(
                    "{CJS}const req = createRequire(path.join(process.cwd(), \
                     'noop.js'));\nmodule.exports = () => req({request});\n"
                ),
            ),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Value {
    Absolute,
    Relative,
    Bare,
    Resolved,
}

const VALUES: [Value; 4] = [
    Value::Absolute,
    Value::Relative,
    Value::Bare,
    Value::Resolved,
];

impl Value {
    fn assignment(self) -> &'static str {
        match self {
            Value::Absolute => {
                "process.env.WIDGET_PLUGIN = path.join(__dirname, '..', 'plugins', 'a.js');"
            }
            Value::Relative => "process.env.WIDGET_PLUGIN = './a.js';",
            Value::Bare => "process.env.WIDGET_PLUGIN = 'widget-plugin';",
            Value::Resolved => "process.env.WIDGET_PLUGIN = 'plugins/a.js';",
        }
    }

    fn request(self) -> &'static str {
        match self {
            Value::Resolved => "path.resolve(process.cwd(), process.env.WIDGET_PLUGIN)",
            _ => "process.env.WIDGET_PLUGIN",
        }
    }
}

const TEST: &str = "src/plugins.test.js";

fn single(place: Place, value: Value) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    let (name, text) = place.loader(value.request());
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    write(r, "unrelated.txt", "x\n");
    write(r, &format!("src/{name}"), &text);
    write(
        r,
        TEST,
        &format!(
            "const path = require('node:path');\n{}\nrequire('./{name}');\ntest('p', () => \
             {{}});\n",
            value.assignment()
        ),
    );
    write(r, "src/a.js", "module.exports = 0;\n");
    write(r, "plugins/a.js", "module.exports = 1;\n");
    write(r, "plugins/b.js", "module.exports = 2;\n");
    d
}

fn outcome(place: Place, value: Value, extra: &[&str]) -> String {
    let d = single(place, value);
    let hit = |changed: &str| !affected(d.path(), changed, extra).is_empty();
    let hits = [
        hit("plugins/a.js"),
        hit("src/a.js"),
        hit("plugins/b.js"),
        hit("unrelated.txt"),
    ];
    match hits {
        [true, false, false, false] => "plugins/a.js".to_owned(),
        [false, true, false, false] => "src/a.js".to_owned(),
        [true, true, true, true] => "open".to_owned(),
        [false, false, false, false] => "nothing".to_owned(),
        other => format!("{other:?}"),
    }
}

#[test]
#[ignore = "prints the table of cases"]
fn table() {
    for place in PLACES {
        for value in VALUES {
            println!(
                "TABLE {place:?} x {value:?}: default {} | strict {}",
                outcome(place, value, &[]),
                outcome(place, value, &["--strict"])
            );
        }
    }
}

const OWN: [Place; 6] = [
    Place::Plain,
    Place::Idiom,
    Place::IdiomInline,
    Place::Filename,
    Place::IdiomLet,
    Place::Beside,
];

#[test]
fn an_absolute_value_is_resolved_from_any_place() {
    for place in PLACES {
        assert_eq!(
            outcome(place, Value::Absolute, &[]),
            "plugins/a.js",
            "{place:?}"
        );
    }
}

#[test]
fn a_relative_value_is_searched_from_the_files_directory() {
    for place in OWN {
        assert_eq!(
            outcome(place, Value::Relative, &[]),
            "src/a.js",
            "{place:?}"
        );
    }
}

#[test]
fn a_relative_value_is_searched_from_a_known_place_elsewhere() {
    assert_eq!(
        outcome(Place::Elsewhere, Value::Relative, &[]),
        "plugins/a.js"
    );
}

#[test]
fn a_relative_value_from_an_unknown_place_stays_open() {
    assert_eq!(outcome(Place::Unknown, Value::Relative, &[]), "open");
    assert_eq!(
        outcome(Place::Unknown, Value::Relative, &["--strict"]),
        "open"
    );
}

#[test]
fn a_bare_value_stays_open() {
    for place in PLACES {
        assert_eq!(outcome(place, Value::Bare, &[]), "open", "{place:?}");
    }
}

#[test]
fn a_value_resolved_where_it_is_asked_is_resolved_from_any_place() {
    for place in PLACES {
        assert_eq!(
            outcome(place, Value::Resolved, &[]),
            "plugins/a.js",
            "{place:?}"
        );
    }
}

#[test]
fn an_open_load_is_bounded_by_the_declared_packages() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    let (name, text) = Place::Unknown.loader(Value::Relative.request());
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(
        r,
        "pnpm-workspace.yaml",
        "packages:\n  - 'services/*'\n  - 'packages/*'\n",
    );
    write(
        r,
        "packages/plug/package.json",
        r#"{"name":"@x/plug","version":"1.0.0","dependencies":{}}"#,
    );
    write(r, "packages/plug/a.js", "module.exports = 1;\n");
    write(
        r,
        "services/a/package.json",
        r#"{"name":"svc-a","version":"1.0.0","dependencies":{}}"#,
    );
    write(r, "services/a/jest.config.js", "module.exports = {};\n");
    write(r, &format!("services/a/src/{name}"), &text);
    write(r, "services/a/src/a.js", "module.exports = 0;\n");
    write(r, "services/a/other.js", "module.exports = 3;\n");
    write(
        r,
        "services/a/test/a.test.js",
        &format!(
            "{}\nrequire('../src/{name}');\ntest('p', () => {{}});\n",
            Value::Relative.assignment()
        ),
    );
    const T: &str = "services/a/test/a.test.js";
    assert_eq!(affected(r, "services/a/other.js", &[]), [T]);
    assert_eq!(affected(r, "services/a/src/a.js", &[]), [T]);
    assert!(affected(r, "packages/plug/a.js", &[]).is_empty());
    assert_eq!(affected(r, "packages/plug/a.js", &["--strict"]), [T]);
}

#[test]
fn a_known_place_in_another_package() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "README.md", "x\n");
    write(
        r,
        "pnpm-workspace.yaml",
        "packages:\n  - 'services/*'\n  - 'packages/*'\n",
    );
    write(
        r,
        "packages/plug/package.json",
        r#"{"name":"@x/plug","version":"1.0.0","dependencies":{}}"#,
    );
    write(r, "packages/plug/a.js", "module.exports = 1;\n");
    write(r, "packages/plug/b.js", "module.exports = 2;\n");
    write(
        r,
        "services/a/package.json",
        r#"{"name":"svc-a","version":"1.0.0","dependencies":{}}"#,
    );
    write(r, "services/a/jest.config.js", "module.exports = {};\n");
    write(
        r,
        "services/a/src/plugins.js",
        "const { createRequire } = require('node:module');\nconst path = \
         require('node:path');\nconst req = createRequire(path.join(__dirname, '..', '..', '..', \
         'packages', 'plug', 'noop.js'));\nmodule.exports = () => \
         req(process.env.WIDGET_PLUGIN);\n",
    );
    write(r, "services/a/src/a.js", "module.exports = 0;\n");
    write(
        r,
        "services/a/test/a.test.js",
        "process.env.WIDGET_PLUGIN = './a.js';\nrequire('../src/plugins');\ntest('p', () => {});\n",
    );
    const T: &str = "services/a/test/a.test.js";
    assert_eq!(affected(r, "packages/plug/a.js", &[]), [T]);
    assert!(affected(r, "packages/plug/b.js", &[]).is_empty());
    assert!(affected(r, "services/a/src/a.js", &[]).is_empty());
    assert!(affected(r, "README.md", &[]).is_empty());
}

const HELPER: &str = "export function getEnv(name: string, fallback: string): string {\n  const \
                      value = process.env[name];\n  if (!value) {\n    return fallback;\n  }\n  \
                      return value;\n}\n";

fn helper(prelude: &str, load: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    write(r, "unrelated.txt", "x\n");
    write(r, "lib/env.ts", HELPER);
    write(
        r,
        "src/plugins.ts",
        &format!(
            "import {{ createRequire }} from 'node:module';\nimport path from \
             'node:path';\nimport {{ getEnv }} from '../lib/env';\n{prelude}const FALLBACK = \
             path.join(__dirname, 'default.js');\nexport const load = (other: string, c: boolean) \
             => {load};\n"
        ),
    );
    write(
        r,
        "src/plugins.test.ts",
        "import path from 'node:path';\nimport { load } from \
         './plugins';\nprocess.env.WIDGET_PLUGIN = path.join(__dirname, '..', 'plugins', \
         'a.js');\ntest('p', () => { load(process.argv[2], true); });\n",
    );
    write(r, "src/default.js", "module.exports = 0;\n");
    write(r, "plugins/a.js", "module.exports = 1;\n");
    write(r, "plugins/b.js", "module.exports = 2;\n");
    d
}

const HELPER_TEST: &str = "src/plugins.test.ts";

#[test]
fn a_helper_call_asked_of_a_require_function_is_resolved() {
    for (what, prelude, load) in [
        (
            "the file's own require",
            "",
            "require(getEnv('WIDGET_PLUGIN', FALLBACK))",
        ),
        (
            "a function made for a place beside the file",
            "const req = createRequire(path.join(__dirname, 'noop.js'));\n",
            "req(getEnv('WIDGET_PLUGIN', FALLBACK))",
        ),
    ] {
        let d = helper(prelude, load);
        let r = d.path();
        assert_eq!(affected(r, "plugins/a.js", &[]), [HELPER_TEST], "{what}");
        assert_eq!(affected(r, "src/default.js", &[]), [HELPER_TEST], "{what}");
        assert!(affected(r, "plugins/b.js", &[]).is_empty(), "{what}");
        assert!(affected(r, "unrelated.txt", &[]).is_empty(), "{what}");
    }
}

#[test]
fn a_resolved_helper_call_keeps_the_record_of_another_alternative() {
    for (what, prelude, load) in [
        (
            "the file's own require",
            "",
            "require(c ? getEnv('WIDGET_PLUGIN', FALLBACK) : other)",
        ),
        (
            "a function made for a place beside the file",
            "const req = createRequire(path.join(__dirname, 'noop.js'));\n",
            "req(c ? getEnv('WIDGET_PLUGIN', FALLBACK) : other)",
        ),
    ] {
        let d = helper(prelude, load);
        let r = d.path();
        assert_eq!(affected(r, "plugins/a.js", &[]), [HELPER_TEST], "{what}");
        assert_eq!(affected(r, "unrelated.txt", &[]), [HELPER_TEST], "{what}");
    }
}
