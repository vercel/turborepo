#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, process::Command};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn run(root: &Path, args: &[&str], env: &[(&str, &str)]) -> String {
    let mut c = Command::new(support::harness());
    c.args(["affected", "--tests", "jest"])
        .args(args)
        .current_dir(root);
    for (k, v) in env {
        c.env(k, v);
    }
    let o = c.output().expect("run the harness");
    assert!(
        o.status.success(),
        "turbotrace affected failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}

fn affected(root: &Path, changed: &str, env: &[(&str, &str)]) -> Vec<String> {
    run(root, &["--changed", changed], env)
        .lines()
        .map(str::to_owned)
        .collect()
}

const OFF: &[(&str, &str)] = &[("TURBO_TRACE_DEBUG_NAMES_TASK_RUNNER", "0")];

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(
        r,
        "pnpm-workspace.yaml",
        "packages:\n  - 'apps/*'\n  - 'packages/*'\n",
    );
    write(
        r,
        "turbo.json",
        r#"{"tasks":{"build":{"outputs":["dist/**"]}}}"#,
    );
    write(
        r,
        "packages/reader/package.json",
        r#"{"name":"reader","version":"1.0.0"}"#,
    );
    write(
        r,
        "packages/reader/index.js",
        "const fs = require('fs');\nexports.readText = function (p) {\n  return \
         fs.readFileSync(p, 'utf8');\n};\n",
    );
    let build = "const fs = require('fs');\nconst path = require('path');\nconst { readText } = \
                 require('../reader/index.js');\nconst name = process.argv[2] || \
                 'a.json';\nreadText('fixtures/' + name);\nfs.mkdirSync(path.join(__dirname, \
                 'dist'), { recursive: true });\nfs.writeFileSync(path.join(__dirname, 'dist', \
                 'index.js'), 'module.exports = 1;\\n');\n";
    for (pkg, script) in [
        ("built", "node build.js"),
        ("moved", "cd scripts && node ../build.js"),
    ] {
        write(
            r,
            &format!("packages/{pkg}/package.json"),
            &format!(
                r#"{{"name":"{pkg}","version":"1.0.0","main":"dist/index.js","scripts":{{"build":"{script}"}}}}"#
            ),
        );
        write(r, &format!("packages/{pkg}/build.js"), build);
        write(r, &format!("packages/{pkg}/fixtures/a.json"), "{}\n");
        write(
            r,
            &format!("packages/{pkg}/scripts/fixtures/a.json"),
            "{}\n",
        );
    }
    write(
        r,
        "apps/web/package.json",
        r#"{"name":"web","version":"1.0.0"}"#,
    );
    write(r, "apps/web/jest.config.js", "module.exports = {};\n");
    write(r, "apps/web/fixtures/a.json", "{}\n");
    write(
        r,
        "apps/web/test/web.test.js",
        "const built = require('../../../packages/built/dist/index.js');\ntest('t', () => { \
         expect(built).toBe(1); });\n",
    );
    write(
        r,
        "apps/web/test/moved.test.js",
        "const built = require('../../../packages/moved/dist/index.js');\ntest('t', () => { \
         expect(built).toBe(1); });\n",
    );
    write(
        r,
        "apps/web/test/script.test.js",
        "test('t', () => { require('../../../packages/built/build.js'); });\n",
    );
    d
}

const WEB: &str = "apps/web/test/web.test.js";
const MOVED: &str = "apps/web/test/moved.test.js";
const SCRIPT: &str = "apps/web/test/script.test.js";

#[test]
fn a_build_script_reads_where_its_task_runs() {
    let d = repo();
    let r = d.path();
    let got = (
        affected(r, "packages/built/fixtures/a.json", &[]),
        affected(r, "packages/built/fixtures/a.json", OFF),
        affected(r, "apps/web/fixtures/a.json", &[]),
        affected(r, "apps/web/fixtures/a.json", OFF),
    );
    let v = |x: &[&str]| x.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        got,
        (
            v(&[SCRIPT, WEB]),
            v(&[]),
            v(&[MOVED, SCRIPT]),
            v(&[MOVED, SCRIPT, WEB]),
        )
    );
}

#[test]
fn the_reason_names_the_task() {
    let d = repo();
    let r = d.path();
    let out = run(
        r,
        &[
            "--changed",
            "packages/built/fixtures/b.json",
            "--explain",
            WEB,
        ],
        &[],
    );
    assert!(
        out.contains("packages/built/fixtures/b.json") && out.contains("task:packages/built#build"),
        "{out}"
    );
}
