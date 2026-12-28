#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, process::Command};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn affected(root: &Path, changed: &str) -> Vec<String> {
    let o = Command::new(support::harness())
        .args(["affected", "--tests", "jest", "--changed", changed])
        .current_dir(root)
        .env_remove("TURBO_TRACE_DEBUG_ENV")
        .env_remove("TURBO_TRACE_DEBUG_LOADS_PACKAGE")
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

const PLAIN: &str = "module.exports = () => require(process.env.WIDGET_PLUGIN);\n";
const ASKED: &str = "const { createRequire } = require('node:module');\nconst path = \
                     require('node:path');\nconst req = createRequire(path.join(__dirname, \
                     'noop.js'));\nmodule.exports = () => req(process.env.WIDGET_PLUGIN);\n";

fn single(loader: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    write(r, "unrelated.txt", "x\n");
    write(r, "src/plugins.js", loader);
    write(
        r,
        "src/plugins.test.js",
        "const path = require('node:path');\nprocess.env.WIDGET_PLUGIN = path.join(__dirname, \
         '..', 'plugins', 'a.js');\nrequire('./plugins');\ntest('p', () => {});\n",
    );
    write(r, "plugins/a.js", "module.exports = 1;\n");
    write(r, "plugins/b.js", "module.exports = 2;\n");
    d
}

fn workspace(loader: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(
        r,
        "pnpm-workspace.yaml",
        "packages:\n  - 'services/*'\n  - 'packages/*'\n",
    );
    write(r, "README.md", "x\n");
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
    write(r, "services/a/src/plugins.js", loader);
    write(
        r,
        "services/a/test/a.test.js",
        "const path = require('node:path');\nprocess.env.WIDGET_PLUGIN = path.join(__dirname, \
         '..', '..', '..', 'packages', 'plug', 'a.js');\nrequire('../src/plugins');\ntest('p', () \
         => {});\n",
    );
    d
}

const T: &str = "services/a/test/a.test.js";

#[test]
fn plain_require_from_the_environment() {
    let d = single(PLAIN);
    assert_eq!(affected(d.path(), "plugins/a.js"), ["src/plugins.test.js"]);
    assert!(affected(d.path(), "unrelated.txt").is_empty());
    assert!(affected(d.path(), "plugins/b.js").is_empty());
    let d = workspace(PLAIN);
    assert_eq!(affected(d.path(), "packages/plug/a.js"), [T]);
    assert!(affected(d.path(), "README.md").is_empty());
}

#[test]
fn asked_load_from_the_environment_keeps_its_module_in_a_workspace() {
    let d = workspace(ASKED);
    assert_eq!(affected(d.path(), "packages/plug/a.js"), [T]);
}

#[test]
fn asked_load_from_the_environment_is_resolved_in_a_workspace() {
    let d = workspace(ASKED);
    assert!(
        affected(d.path(), "README.md").is_empty(),
        "a file of the root package selects the test"
    );
    assert!(
        affected(d.path(), "packages/plug/b.js").is_empty(),
        "a module nothing names selects the test"
    );
}

fn script(load: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    write(r, "unrelated.txt", "x\n");
    write(
        r,
        "pnpm-workspace.yaml",
        "packages:\n  - 'apps/*'\n  - 'packages/*'\n",
    );
    write(
        r,
        "apps/conf/package.json",
        r#"{"name":"conf","version":"1.0.0","scripts":{"seed":"SEED_CONFIG_PATH=../../packages/events/seed.config.ts tsx ../../packages/seeder/src/seed.ts"}}"#,
    );
    write(
        r,
        "packages/seeder/package.json",
        r#"{"name":"seeder","version":"1.0.0"}"#,
    );
    write(
        r,
        "packages/events/package.json",
        r#"{"name":"events","version":"1.0.0"}"#,
    );
    write(
        r,
        "packages/seeder/src/seed.ts",
        &format!(
            "import path from 'node:path';\nimport {{ createRequire }} from 'node:module';\nconst \
             req = createRequire(path.join(__dirname, 'noop.js'));\nconst configPath = \
             process.env.SEED_CONFIG_PATH\n  ? path.resolve(process.cwd(), \
             process.env.SEED_CONFIG_PATH)\n  : './seed.config';\nexport const config = {load};\n"
        ),
    );
    write(
        r,
        "packages/seeder/src/seed.config.ts",
        "export default {};\n",
    );
    write(
        r,
        "packages/seeder/src/seed.test.ts",
        "import './seed';\ntest('s', () => {});\n",
    );
    write(
        r,
        "packages/events/seed.config.ts",
        "import { collections } from './collections';\nexport default { collections };\n",
    );
    write(
        r,
        "packages/events/collections.ts",
        "export const collections = [];\n",
    );
    d
}

const SEED_TEST: &str = "packages/seeder/src/seed.test.ts";

#[test]
fn plain_require_of_a_module_a_package_script_names() {
    let d = script("require(configPath)");
    assert_eq!(
        affected(d.path(), "packages/events/seed.config.ts"),
        [SEED_TEST]
    );
    assert_eq!(
        affected(d.path(), "packages/events/collections.ts"),
        [SEED_TEST]
    );
    assert!(affected(d.path(), "unrelated.txt").is_empty());
}

#[test]
fn asked_load_of_a_module_a_package_script_names() {
    let d = script("req(configPath)");
    assert_eq!(
        affected(d.path(), "packages/events/seed.config.ts"),
        [SEED_TEST]
    );
    assert_eq!(
        affected(d.path(), "packages/events/collections.ts"),
        [SEED_TEST]
    );
}

#[test]
fn asked_load_from_the_environment_in_one_package() {
    let d = single(ASKED);
    assert_eq!(affected(d.path(), "plugins/a.js"), ["src/plugins.test.js"]);
    assert!(
        affected(d.path(), "unrelated.txt").is_empty(),
        "an unrelated change selects the test"
    );
}
