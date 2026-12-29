#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, process::Command};

use crate::support;

fn copy_dir(from: &Path, to: &Path) {
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dst = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&dst).unwrap();
            copy_dir(&e.path(), &dst);
        } else {
            std::fs::copy(e.path(), dst).unwrap();
        }
    }
}

fn harness(root: &Path, args: &[&str]) -> String {
    let o = Command::new(support::harness())
        .args(args)
        .env("TURBO_TRACE_DEBUG_NAMES", "0")
        .current_dir(root)
        .output()
        .expect("run the harness");
    assert!(
        o.status.success(),
        "harness {args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}

fn affected(root: &Path, changed: &[&str]) -> Vec<String> {
    let mut args = vec!["affected", "--tests", "jest"];
    for c in changed {
        args.push("--changed");
        args.push(c);
    }
    harness(root, &args).lines().map(str::to_owned).collect()
}

#[cfg(unix)]
fn link(root: &Path, from: &str, name: &str, to: &str) {
    let l = root.join(from).join("node_modules").join(name);
    std::fs::create_dir_all(l.parent().unwrap()).unwrap();
    turborepo_trace_core::os::symlink(root.join(to), l).unwrap();
}

#[cfg(unix)]
fn tsc_solution() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../turborepo-trace-testkit/fixtures/tasks/tsc-solution"),
        r,
    );
    link(r, "apps/web", "@acme/icons", "packages/icons");
    link(r, "apps/web", "@acme/patched", "packages/patched");
    link(r, "apps/web", "@acme/ui", "packages/ui");
    link(r, "apps/docs", "@acme/ui", "packages/ui");
    link(r, "packages/ui", "@acme/icons", "packages/icons");
    d
}

const ICON_BUTTON: &str = "apps/web/lib/icon-button.test.ts";
const MATH: &str = "apps/web/lib/math.test.ts";
const VERSION: &str = "apps/web/lib/version.test.ts";
const CARD: &str = "apps/docs/lib/card.test.ts";
const SLUG: &str = "apps/docs/lib/slug.test.ts";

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

#[test]
fn explicit_globs_still_read_rust_source_bytes_with_test_selection() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"demo","scripts":{"validate":"node validate.js"}}"#,
    )
    .unwrap();
    std::fs::write(root.join("validate.js"), "console.log('validate')").unwrap();
    std::fs::write(
        root.join("turbo.json"),
        r#"{"tasks":{"validate":{"inputs":["src/**/*.rs"]}}}"#,
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn value() {}\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    std::fs::write(root.join("src/lib.rs"), "// changed\npub fn value() {}\n").unwrap();
    let output = harness(
        root,
        &[
            "affected",
            "--since",
            "HEAD",
            "--tests",
            "cargo-test",
            "--tasks",
            "task:.#validate",
        ],
    );
    assert!(
        output.lines().any(|line| line == "task:.#validate"),
        "{output}"
    );
}

fn since_head(root: &Path) -> Vec<String> {
    harness(root, &["affected", "--tests", "jest", "--since", "HEAD"])
        .lines()
        .map(str::to_owned)
        .collect()
}

fn edit(root: &Path, rel: &str, from: &str, to: &str) {
    let p = root.join(rel);
    let s = std::fs::read_to_string(&p).unwrap();
    assert!(s.contains(from), "{rel} has no {from:?}");
    std::fs::write(p, s.replace(from, to)).unwrap();
}

#[cfg(unix)]
#[test]
fn tsc_build_outputs_link_to_their_project() {
    let d = tsc_solution();
    let r = d.path();
    assert!(affected(r, &["apps/web/app/page.tsx"]).is_empty());
    assert!(affected(r, &["README.md"]).is_empty());
    assert_eq!(affected(r, &["apps/docs/lib/slug.ts"]), [SLUG]);
    assert_eq!(affected(r, &["apps/web/lib/math.ts"]), [MATH]);

    assert_eq!(
        affected(r, &["packages/icons/src/paths.ts"]),
        [CARD, SLUG, ICON_BUTTON, VERSION]
    );
    assert_eq!(affected(r, &["packages/ui/src/index.ts"]), [CARD, SLUG]);
    git(r, &["init", "-q"]);
    git(r, &["add", "-A"]);
    git(r, &["commit", "-q", "-m", "base"]);
    let all = [CARD, SLUG, ICON_BUTTON, MATH, VERSION];
    for (config, from, to, consumers) in [
        (
            "packages/icons/tsconfig.json",
            "\"rootDir\": \"src\"",
            "\"rootDir\": \"src\", \"strict\": true",
            &[CARD, SLUG, ICON_BUTTON, VERSION][..],
        ),
        (
            "config/ts/library.json",
            "\"declaration\": true,",
            "\"declaration\": true, \"strict\": true,",
            &[CARD, SLUG, ICON_BUTTON, VERSION][..],
        ),
        (
            "config/ts/declarations.json",
            "\"declaration\": true,",
            "\"declaration\": true, \"strict\": true,",
            &[CARD, SLUG][..],
        ),
    ] {
        edit(r, config, from, to);
        assert_eq!(since_head(r), consumers, "{config}");
        edit(r, config, to, from);
        assert_eq!(affected(r, &[config]), all, "{config} without a base");
    }
    std::fs::write(
        r.join("packages/icons/src/extra.ts"),
        "export const x = 1;\n",
    )
    .unwrap();
    assert_eq!(
        affected(r, &["packages/icons/src/extra.ts"]),
        [CARD, SLUG, ICON_BUTTON, VERSION]
    );
    assert_eq!(
        affected(r, &["packages/patched/scripts/patch-dist.js"]),
        [VERSION]
    );
    assert_eq!(affected(r, &["packages/patched/src/index.ts"]), [VERSION]);

    let deps = harness(r, &["deps", "apps/web/lib/icon-button.ts"]);
    assert!(
        deps.lines()
            .any(|l| l == "tsproject:packages/icons/tsconfig.json"),
        "{deps}"
    );
    assert!(!deps.lines().any(|l| l == "task:.#tsc:all"), "{deps}");
    assert!(!deps.lines().any(|l| l.starts_with("apps/docs/")), "{deps}");
    let tasks = harness(
        r,
        &[
            "affected",
            "--tasks",
            "task:.#tsc:all",
            "--changed",
            "apps/web/app/page.tsx",
        ],
    );
    assert_eq!(tasks.trim(), "task:.#tsc:all");
}

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

#[test]
fn only_what_a_task_may_run_or_compile_floors_its_consumers() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["pkg","lib","app"]}"#,
    );
    write(
        r,
        "turbo.json",
        r#"{"tasks":{"codegen":{"outputs":["src/gen/**"]},"build":{"outputs":["dist/**"]}}}"#,
    );
    write(
        r,
        "pkg/package.json",
        r#"{"name":"pkg","version":"1.0.0","scripts":{"codegen":"frobnicate"}}"#,
    );
    write(
        r,
        "pkg/scripts/other.js",
        "const fs = require('fs');\nmodule.exports = function load(p) {\n  return \
         fs.readFileSync(p, 'utf8');\n};\n",
    );
    write(
        r,
        "lib/package.json",
        r#"{"name":"lib","version":"1.0.0","main":"dist/index.js","scripts":{"build":"tsc -p tsconfig.json"}}"#,
    );
    write(
        r,
        "lib/tsconfig.json",
        r#"{"compilerOptions":{"outDir":"dist","rootDir":"src"},"include":["src"]}"#,
    );
    write(
        r,
        "lib/src/index.ts",
        "export const load = (name: string) => require(name);\n",
    );
    write(r, "app/package.json", r#"{"name":"app","version":"1.0.0"}"#);
    write(r, "app/jest.config.js", "module.exports = {};\n");
    write(
        r,
        "app/gen.test.js",
        "const types = require('../pkg/src/gen/types.js');\ntest('t', () => \
         expect(types).toBeDefined());\n",
    );
    write(
        r,
        "app/lib.test.js",
        "const { load } = require('../lib/dist/index.js');\ntest('l', () => \
         expect(load).toBeDefined());\n",
    );
    write(r, "README.md", "x\n");
    assert_eq!(
        affected(r, &["README.md"]),
        ["app/gen.test.js", "app/lib.test.js"]
    );
    write(
        r,
        "pkg/package.json",
        r#"{"name":"pkg","version":"1.0.0","scripts":{"codegen":"tsc -p tsconfig.json"}}"#,
    );
    write(
        r,
        "pkg/tsconfig.json",
        r#"{"compilerOptions":{"noEmit":true,"allowJs":true},"include":["scripts"]}"#,
    );
    assert_eq!(affected(r, &["README.md"]), ["app/lib.test.js"]);
    assert_eq!(
        affected(r, &["pkg/scripts/other.js"]),
        ["app/gen.test.js", "app/lib.test.js"]
    );
}

#[cfg(unix)]
fn data_inputs() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../turborepo-trace-testkit/fixtures/tasks/data-inputs"),
        r,
    );
    for p in ["assets", "reporting", "gen", "lib", "tool", "typed"] {
        link(
            r,
            "apps/web",
            &format!("@acme/{p}"),
            &format!("packages/{p}"),
        );
    }
    d
}

#[cfg(unix)]
#[test]
fn files_a_task_only_reads_do_not_lend_their_uncertainty() {
    const ICON: &str = "apps/web/lib/icon.test.ts";
    const GEN: &str = "apps/web/lib/gen.test.ts";
    const LIB: &str = "apps/web/lib/lib.test.ts";
    const TOOL: &str = "apps/web/lib/tool.test.ts";
    const TYPED: &str = "apps/web/lib/typed.test.ts";
    let d = data_inputs();
    let r = d.path();
    let selected = |changed: &str| affected(r, &[changed]);

    assert_eq!(selected("README.md"), [GEN, LIB, TOOL, TYPED]);

    for file in [
        "packages/assets/src/names.ts",
        "packages/assets/src/names.test.ts",
        "packages/assets/tools/upload.ts",
    ] {
        assert_eq!(selected(file), [GEN, ICON, LIB, TOOL, TYPED], "{file}");
    }
    let script = "packages/assets/scripts/visual/extract.mjs";
    assert_eq!(selected(script), [GEN, LIB, TOOL, TYPED]);
    let tasks = harness(
        r,
        &[
            "affected",
            "--tasks",
            "task:packages/assets#check-types",
            "--changed",
            script,
        ],
    );
    assert_eq!(tasks.trim(), "task:packages/assets#check-types");
    const REPORTING: &str = "apps/web/lib/reporting.test.ts";
    for file in [
        "packages/reporting/src/index.ts",
        "packages/reporting/tsconfig.json",
    ] {
        assert_eq!(selected(file), [GEN, LIB, REPORTING, TOOL, TYPED], "{file}");
    }
}

#[test]
fn committed_outputs_of_a_task_nothing_runs_are_just_files() {
    const TEST: &str = "apps/web/lib/entry.test.ts";
    const GENERATOR: &str = "task:packages/content#generate-types";
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*","apps/*"]}"#,
    );
    write(
        r,
        "turbo.json",
        r#"{"tasks":{"generate-types":{"outputs":["src/types/**"]},"test":{}}}"#,
    );
    write(
        r,
        "packages/content/package.json",
        r#"{"name":"@acme/content","version":"1.0.0","scripts":{"generate-types":"node scripts/generate/index.js"}}"#,
    );
    write(
        r,
        "packages/content/scripts/generate/index.js",
        "const fs = require('node:fs');\nconst { render } = \
         require(process.env.CONTENT_RENDERER);\nfs.writeFileSync('src/types/entry.ts', \
         render());\n",
    );
    let output = "packages/content/src/types/entry.ts";
    write(r, output, "export const entryTypes = ['post'];\n");
    let web_manifest =
        |test: &str| format!(r#"{{"name":"web","private":true,"scripts":{{"test":"{test}"}}}}"#);
    write(r, "apps/web/package.json", &web_manifest("jest"));
    write(r, "apps/web/jest.config.js", "module.exports = {};\n");
    write(
        r,
        TEST,
        "import { entryTypes } from '../../../packages/content/src/types/entry';\ntest('e', () => \
         expect(entryTypes).toContain('post'));\n",
    );
    write(r, "README.md", "x\n");
    let none: [&str; 0] = [];
    let workflow = |steps: &[&str]| {
        let steps: String = steps
            .iter()
            .map(|s| format!("      - run: {s}\n"))
            .collect();
        write(
            r,
            ".github/workflows/ci.yml",
            &format!("on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n{steps}"),
        );
    };

    workflow(&["pnpm --filter web test"]);
    assert_eq!(affected(r, &["README.md"]), none);
    assert_eq!(
        affected(r, &["packages/content/scripts/generate/index.js"]),
        none
    );
    assert_eq!(affected(r, &[output]), [TEST]);
    let deps = harness(r, &["deps", TEST]);
    assert!(!deps.lines().any(|l| l == GENERATOR), "{deps}");
    let tasks = harness(
        r,
        &[
            "affected",
            "--tasks",
            GENERATOR,
            "--changed",
            "packages/content/scripts/generate/index.js",
        ],
    );
    assert_eq!(tasks.trim(), GENERATOR);

    write(
        r,
        "apps/web/package.json",
        &web_manifest("pnpm --filter @acme/content generate-types && jest"),
    );
    assert_eq!(affected(r, &["README.md"]), [TEST]);
    let deps = harness(r, &["deps", TEST]);
    assert!(deps.lines().any(|l| l == GENERATOR), "{deps}");
    write(r, "apps/web/package.json", &web_manifest("jest"));
    assert_eq!(affected(r, &["README.md"]), none);

    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*","apps/*"],"scripts":{"regen":"turbo run generate-types"}}"#,
    );
    assert_eq!(affected(r, &["README.md"]), none);

    workflow(&[
        "pnpm --filter @acme/content generate-types",
        "pnpm --filter web test",
    ]);
    assert_eq!(affected(r, &["README.md"]), [TEST]);
    workflow(&["pnpm --filter web test"]);
    assert_eq!(affected(r, &["README.md"]), none);

    std::fs::remove_file(r.join(output)).unwrap();
    assert_eq!(affected(r, &["README.md"]), [TEST]);

    write(r, output, "export const entryTypes = ['post'];\n");
    std::fs::remove_dir_all(r.join(".github")).unwrap();
    std::fs::remove_dir_all(r.join(".turbo/trace")).unwrap();
    assert_eq!(affected(r, &["README.md"]), [TEST]);
}

#[test]
fn truncated_written_task_path_keeps_task_uncertain() {
    const TEST: &str = "apps/web/lib/entry.test.ts";
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    let deep = format!("/app/{}/script.js", vec!["a"; 65].join("/"));
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*","apps/*"]}"#,
    );
    write(
        r,
        "turbo.json",
        r#"{"tasks":{"build":{"outputs":["dist/**"]},"test":{}}}"#,
    );
    write(
        r,
        "packages/lib/package.json",
        &format!(
            r#"{{"name":"@acme/lib","version":"1.0.0","scripts":{{"build":"node {deep} > dist/out.js"}}}}"#
        ),
    );
    write(
        r,
        "apps/web/package.json",
        r#"{"name":"web","private":true,"scripts":{"test":"jest"}}"#,
    );
    write(r, "apps/web/jest.config.js", "module.exports = {};\n");
    write(
        r,
        TEST,
        "import { value } from '../../../packages/lib/dist/out.js';\ntest('v', () => \
         expect(value).toBe(1));\n",
    );
    write(r, "README.md", "x\n");

    assert_eq!(affected(r, &["README.md"]), [TEST]);
    let g = turborepo_trace_store::Graph::open(&r.join(".turbo/trace")).unwrap();
    let tid =
        turborepo_trace_graph::GraphView::node_by_path(&g, "task:packages/lib#build").unwrap();
    assert!(
        turborepo_trace_graph::GraphView::uncertainties(&g, tid)
            .any(|u| u.kind == turborepo_trace_graph::UncertaintyKind::PatternTooBroad),
        "expected PatternTooBroad uncertainty on truncated task entry"
    );
}
