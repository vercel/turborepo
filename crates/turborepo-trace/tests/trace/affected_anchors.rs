#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, process::Command};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn affected(root: &Path, graph: &str, changed: &str, env: &[(&str, &str)]) -> Vec<String> {
    let mut c = Command::new(support::harness());
    c.args([
        "affected",
        "--tests",
        "jest",
        "--graph",
        graph,
        "--changed",
        changed,
    ])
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
    String::from_utf8(o.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn explain(root: &Path, graph: &str, changed: &str, entry: &str) -> String {
    let o = Command::new(support::harness())
        .args([
            "affected",
            "--tests",
            "jest",
            "--graph",
            graph,
            "--changed",
            changed,
            "--explain",
            entry,
        ])
        .current_dir(root)
        .output()
        .expect("run the harness");
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "docs/guide.md", "guide\n");
    write(r, ".env.test", "A=1\n");
    for p in [
        "reader", "settings", "config", "certs", "roots", "plain", "other", "known",
    ] {
        write(
            r,
            &format!("packages/{p}/package.json"),
            &format!(r#"{{"name":"{p}","version":"1.0.0"}}"#),
        );
    }
    write(
        r,
        "packages/reader/index.js",
        "const fs = require('fs');\nexports.readText = function (p) {\n  return \
         fs.readFileSync(p, 'utf8');\n};\n",
    );
    write(
        r,
        "packages/settings/index.ts",
        "export function envOr(key: string, otherwise: string): string {\n  const found = \
         process.env[key];\n  if (!found) {\n    return otherwise;\n  }\n  return found;\n}\n",
    );
    write(
        r,
        "packages/other/index.js",
        "exports.pick = function () {\n  return globalThis.where;\n};\n",
    );
    write(
        r,
        "packages/config/env.js",
        "const { resolve } = require('path');\nconst flow = require('dotenv-flow');\nconst dirs = \
         [\n  process.cwd(),\n  resolve(process.cwd(), '..', '..'),\n  resolve(__dirname, '..', \
         '..'),\n];\nfor (const dir of dirs) {\n  flow.config({ path: dir, node_env: 'test' \
         });\n}\n",
    );
    write(
        r,
        "packages/certs/open.ts",
        "import { join, isAbsolute } from 'path';\nimport { envOr } from '../settings';\nimport { \
         readText } from '../reader';\nconst certDir = envOr('CERT_DIR', '/etc/certs');\nexport \
         function open() {\n  const abs = isAbsolute(certDir) ? certDir : join(__dirname, '..', \
         '..', certDir);\n  return readText(abs);\n}\n",
    );
    write(r, "etc/certs/k1", "cert\n");
    for i in 0..520 {
        write(r, &format!("data/bulk/f{i}.txt"), "x\n");
    }
    write(
        r,
        "packages/roots/index.js",
        "const { resolve } = require('path');\nconst { readText } = \
         require('../reader');\nexports.ROOT = resolve(__dirname, '..', '..');\nexports.read = \
         readText;\n",
    );
    write(
        r,
        "packages/plain/open.js",
        "const { join } = require('path');\nconst { pick } = require('../other');\nconst { \
         readText } = require('../reader');\nexports.open = function () {\n  return \
         readText(join(__dirname, '..', '..', pick()));\n};\n",
    );
    write(
        r,
        "packages/known/index.js",
        "const path = require('path');\nconst { readText } = require('../reader');\nconst B = \
         __dirname;\nexports.known = function () {\n  for (const r of ['st' + 'uff' + '/' + 'da' \
         + 'ta']) {\n    readText(B === null ? r : path.join(B, '..', '..', r));\n  }\n};\n",
    );
    write(r, "stuff/data", "d\n");
    write(r, "stuff/other", "o\n");
    write(
        r,
        "services/d/test/d.test.js",
        "const { known } = require('../../../packages/known');\ntest('d', () => { known(); });\n",
    );
    for s in ["a", "b", "c", "d"] {
        write(
            r,
            &format!("services/{s}/package.json"),
            &format!(r#"{{"name":"svc-{s}","version":"1.0.0"}}"#),
        );
        write(
            r,
            &format!("services/{s}/jest.config.js"),
            "module.exports = {};\n",
        );
    }
    write(
        r,
        "services/a/test/a.test.js",
        "require('../../../packages/config/env');\nconst { open } = \
         require('../../../packages/certs/open');\ntest('a', () => { open(); });\n",
    );
    write(r, "services/a/.env.local", "B=2\n");
    write(r, "services/a/notes.txt", "n\n");
    write(r, "services/.env", "C=3\n");
    write(
        r,
        "services/b/test/b.test.js",
        "const { ROOT, read } = require('../../../packages/roots');\ntest('b', () => { read(ROOT \
         + '/x'); });\n",
    );
    write(
        r,
        "services/c/test/c.test.js",
        "const { open } = require('../../../packages/plain/open');\ntest('c', () => { open(); \
         });\n",
    );
    d
}

const A: &str = "services/a/test/a.test.js";
const B: &str = "services/b/test/b.test.js";
const C: &str = "services/c/test/c.test.js";
const D: &str = "services/d/test/d.test.js";

#[test]
fn an_escaping_file_path_names_the_file() {
    let d = repo();
    let r = d.path();
    assert!(
        affected(
            r,
            ".tt-coarse",
            "stuff/other",
            &[("TURBO_TRACE_DEBUG_ANCHORS", "0")]
        )
        .contains(&D.to_owned())
    );
    assert!(affected(r, ".tt", "stuff/data", &[]).contains(&D.to_owned()));
    assert!(
        !affected(r, ".tt", "stuff/other", &[]).contains(&D.to_owned()),
        "{}",
        explain(r, ".tt", "stuff/other", D)
    );
}

#[test]
fn a_followed_location_names_where_it_goes() {
    let d = repo();
    let r = d.path();
    assert_eq!(
        affected(
            r,
            ".tt-coarse",
            "docs/guide.md",
            &[("TURBO_TRACE_DEBUG_ANCHORS", "0")]
        ),
        [A, B, C, D]
    );
    assert_eq!(
        affected(r, ".tt", "docs/guide.md", &[]),
        [A, B, C],
        "{}",
        explain(r, ".tt", "docs/guide.md", A)
    );
    assert_eq!(affected(r, ".tt", "services/a/notes.txt", &[]), [A, B, C]);
    assert_eq!(affected(r, ".tt", "etc/certs/k1", &[]), [A, B, C]);
}

#[test]
fn directories_handed_to_dotenv_flow_name_env_files() {
    let d = repo();
    let r = d.path();
    write(
        r,
        A,
        "require('../../../packages/config/env'); require('../../../packages/reader'); test('a', \
         () => {});",
    );
    assert!(affected(r, ".tt", ".env.test", &[]).contains(&A.to_owned()));
    assert!(affected(r, ".tt", "services/a/.env.local", &[]).contains(&A.to_owned()));
    assert!(
        !affected(r, ".tt", "services/.env", &[]).contains(&A.to_owned()),
        "{}",
        explain(r, ".tt", "services/.env", A)
    );
}

#[test]
fn a_root_that_is_no_read_names_nothing() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "docs/guide.md", "x\n");
    write(
        r,
        "lib/reader.js",
        "exports.read = (p) => require('fs').readFileSync(p, 'utf8');\n",
    );
    write(
        r,
        "services/a/package.json",
        r#"{"name":"a","version":"1.0.0"}"#,
    );
    write(r, "services/a/jest.config.js", "module.exports = {};\n");
    write(r, "services/a/data/x.txt", "x\n");
    write(
        r,
        "services/a/tools.js",
        "const path = require('path');\nconst { execSync } = require('child_process');\nconst { \
         read } = require('../../lib/reader');\nconst root = path.resolve(__dirname, '..', \
         '..');\nexports.rel = (f) => path.relative(root, f);\nexports.status = () => \
         execSync('git status --porcelain', { cwd: root });\nexports.inside = (f) => { if \
         (!f.startsWith(root)) throw new Error(`not below ${root}`); };\nexports.own = (name) => \
         read(path.join(__dirname, 'data', name));\n",
    );
    write(
        r,
        "services/a/up.js",
        "const path = require('path');\nconst { read } = \
         require('../../lib/reader');\nexports.top = (name) => read(path.join(process.cwd(), \
         '..', '..', name));\n",
    );
    const TOOLS: &str = "services/a/test/a.test.js";
    const UP: &str = "services/a/test/b.test.js";
    write(r, TOOLS, "require('../tools');\ntest('a', () => {});\n");
    write(r, UP, "require('../up');\ntest('b', () => {});\n");
    assert_eq!(
        affected(r, ".tt", "docs/guide.md", &[]),
        [UP],
        "{}",
        explain(r, ".tt", "docs/guide.md", TOOLS)
    );
    assert!(
        explain(r, ".tt", "docs/guide.md", UP)
            .contains("the working directory (the repository root)")
    );
    assert_eq!(
        affected(r, ".tt", "services/a/data/x.txt", &[]),
        [TOOLS, UP]
    );
    assert_eq!(
        affected(
            r,
            ".tt-off",
            "docs/guide.md",
            &[(
                "TURBO_TRACE_DEBUG_ANCHORS_OFF",
                "relative,child,tests,message"
            )]
        ),
        [TOOLS, UP]
    );
}

fn affected_with(
    root: &Path,
    graph: &str,
    changed: &str,
    more: &[&str],
    env: &[(&str, &str)],
) -> Vec<String> {
    let mut c = Command::new(support::harness());
    c.args([
        "affected",
        "--tests",
        "jest",
        "--graph",
        graph,
        "--changed",
        changed,
    ])
    .args(more)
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
    String::from_utf8(o.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_child_process_is_outside_the_model_for_every_caller() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "docs/guide.md", "x\n");
    write(
        r,
        "scripts/check.js",
        "require('fs').readFileSync(require('path').join(__dirname, '..', 'docs', 'guide.md'));\n",
    );
    write(
        r,
        "services/a/package.json",
        r#"{"name":"a","version":"1.0.0"}"#,
    );
    write(r, "services/a/jest.config.js", "module.exports = {};\n");
    write(r, "services/a/data/x.txt", "x\n");
    write(
        r,
        "services/a/tools/plain.js",
        "const { execSync } = require('child_process');\nexports.run = () => execSync('node \
         ../../scripts/check.js');\n",
    );
    write(
        r,
        "services/a/tools/rooted.js",
        "const path = require('path');\nconst { execSync, spawnSync } = \
         require('child_process');\nconst root = path.resolve(__dirname, '..', '..', \
         '..');\nexports.status = () => execSync('git status --porcelain', { cwd: root \
         });\nexports.lint = () => spawnSync('pnpm', ['run', 'lint'], { cwd: root });\n",
    );
    write(
        r,
        "services/a/tools/any.js",
        "const path = require('path');\nconst { spawnSync } = require('child_process');\nconst \
         root = path.resolve(__dirname, '..', '..', '..');\nexports.run = (cmd, args) => \
         spawnSync(cmd, args, { cwd: root });\n",
    );
    write(
        r,
        "services/a/tools/reads.js",
        "const path = require('path');\nconst { execSync } = require('child_process');\nconst { \
         read } = require('./reader');\nconst root = path.resolve(__dirname, '..', '..', \
         '..');\nexports.status = () => execSync('git status --porcelain', { cwd: root \
         });\nexports.own = (name) => read(path.join(__dirname, '..', 'data', name));\n",
    );
    write(
        r,
        "services/a/tools/reader.js",
        "exports.read = (p) => require('fs').readFileSync(p, 'utf8');\n",
    );
    const READS: &str = "services/a/test/reads.test.js";
    for name in ["plain", "rooted", "any", "reads"] {
        write(
            r,
            &format!("services/a/test/{name}.test.js"),
            &format!("require('../tools/{name}');\ntest('{name}', () => {{}});\n"),
        );
    }
    let none: [&str; 0] = [];
    let off = [("TURBO_TRACE_DEBUG_ANCHORS_OFF", "child")];
    for changed in ["docs/guide.md", "scripts/check.js"] {
        for (graph, env) in [(".tt", &[][..]), (".tt-off", &off[..])] {
            let default = affected_with(r, graph, changed, &[], env);
            if env.is_empty() {
                assert_eq!(default, none, "{changed} {graph}");
            } else {
                assert_eq!(default, [READS], "{changed} {graph}");
            }
            assert_eq!(
                affected_with(r, graph, changed, &["--strict"], env),
                [READS],
                "{changed} {graph} --strict"
            );
        }
    }
    assert_eq!(
        affected_with(r, ".tt", "services/a/data/x.txt", &[], &[]),
        [READS]
    );
}
