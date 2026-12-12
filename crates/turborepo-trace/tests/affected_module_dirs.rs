//! `affected` end to end for a read of a directory next to a module that the
//! module system found
//! (`cpSync(join(dirname(require.resolve('pkg/package.json')), 'assets'), out)`
//! in a configuration every test of an app loads). Where the directory really
//! is decides what the read depends on
//! (`turborepo_trace_lang_js::resolve::located`): the files of a package of
//! the repository, the lockfile entry of an installed package, or an open
//! record that `lint` reports.
// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::{path::Path, process::Command};

const TEST: &str = "apps/web/test/a.test.js";
const RULE: &str = "unexpanded-module-read";

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

/// A symbolic link at `at` (relative to the root) to `target` (as the link
/// spells it).
fn link(root: &Path, target: impl AsRef<Path>, at: &str) {
    let p = root.join(at);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    turborepo_trace_core::os::symlink(target, p).unwrap();
}

fn harness(root: &Path, args: &[&str]) -> String {
    let o = Command::new(support::harness())
        .args(args)
        .current_dir(root)
        .output()
        .expect("run the harness");
    assert!(
        matches!(o.status.code(), Some(0 | 1)),
        "harness {args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}

fn affected_with(root: &Path, changed: &str, extra: &[&str]) -> Vec<String> {
    let mut args = vec!["affected", "--tests", "jest", "--changed", changed];
    args.extend_from_slice(extra);
    harness(root, &args).lines().map(str::to_owned).collect()
}

fn affected(root: &Path, changed: &str) -> Vec<String> {
    affected_with(root, changed, &[])
}

/// The uncertainties the test reaches and the assumptions made for it.
fn explain(root: &Path) -> String {
    harness(
        root,
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            "README.md",
            "--explain",
            TEST,
        ],
    )
}

/// The findings of the rule: `(message, reached, exclusive, bounded)`.
fn findings(root: &Path) -> Vec<(String, u64, u64, bool)> {
    let out = harness(root, &["lint", "--tests", "jest", "--format", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["rule"] == RULE)
        .map(|f| {
            assert_eq!(f["file"], "apps/web/jest.config.mjs", "{f}");
            (
                f["message"].as_str().unwrap().to_owned(),
                f["cost"]["reached"].as_u64().unwrap(),
                f["cost"]["exclusive"].as_u64().unwrap(),
                f["cost"]["bounded"] == true,
            )
        })
        .collect()
}

/// The configuration of `apps/web`: copies the directory `assets` of
/// `some-pkg`, found through its manifest.
const CONFIG: &str = "import { createRequire } from 'node:module';
import path from 'node:path';
import fs from 'node:fs';
const require = createRequire(import.meta.url);
const dir = path.dirname(require.resolve('some-pkg/package.json'));
fs.cpSync(path.join(dir, 'assets'), path.join(import.meta.dirname, '.cache'), { recursive: true });
export default {};
";

/// [`CONFIG`] with another expression for the directory that is copied.
fn config(copied: &str) -> String {
    CONFIG.replace("path.join(dir, 'assets')", copied)
}

/// How `some-pkg` is there.
#[derive(Copy, Clone, Debug, PartialEq)]
enum Pkg {
    /// A registry package the lockfile pins; nothing installed.
    Absent,
    /// Installed in a store, linked from the app's `node_modules`.
    Store,
    /// Installed in the root `node_modules`.
    Hoisted,
    /// Installed in the root `node_modules`; no lockfile entry names it.
    Unlisted,
    /// A package of the repository (`packages/some-pkg`), linked from the app's
    /// `node_modules`.
    Workspace,
    /// The same, with nothing installed.
    WorkspaceAbsent,
    /// A copy of the directory `vendor/some-pkg` (`file:`), in a store.
    FileCopy,
    /// A copy of the workspace package `packages/some-pkg` (injected), in a
    /// store.
    Injected,
}

const MANIFEST: &str = r#"{"name":"some-pkg","version":"1.0.0"}"#;

/// The files of `some-pkg` below `dir`.
fn package(root: &Path, dir: &str) {
    write(root, &format!("{dir}/package.json"), MANIFEST);
    write(root, &format!("{dir}/index.js"), "module.exports = 1;\n");
    write(root, &format!("{dir}/assets/a.txt"), "a\n");
    write(root, &format!("{dir}/assets/deep/b.txt"), "b\n");
}

/// A registry package `name`, installed in the root `node_modules`.
fn hoisted(root: &Path, name: &str) {
    let dir = format!("node_modules/{name}");
    write(
        root,
        &format!("{dir}/package.json"),
        &format!(r#"{{"name":"{name}","version":"1.0.0"}}"#),
    );
    write(root, &format!("{dir}/assets/a.txt"), "a\n");
}

/// A pnpm lockfile: `web` is what the importer `apps/web` has for `some-pkg`
/// (`(specifier, version)`), `packages` the entries (`(key, resolution)`).
fn lock(web: Option<(&str, &str)>, packages: &[(&str, &str)]) -> String {
    let mut s =
        String::from("lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n\n  apps/other: {}\n");
    s.push_str("\n  apps/web:\n    dependencies:\n");
    s.push_str("      other-pkg:\n        specifier: 1.0.0\n        version: 1.0.0\n");
    if let Some((specifier, version)) = web {
        s.push_str(&format!(
            "      some-pkg:\n        specifier: {specifier}\n        version: {version}\n"
        ));
    }
    s.push_str("\n  packages/some-pkg: {}\n\npackages:\n");
    s.push_str("\n  other-pkg@1.0.0:\n    resolution: {integrity: sha512-other}\n");
    for (key, resolution) in packages {
        s.push_str(&format!("\n  {key}:\n    resolution: {resolution}\n"));
    }
    s.push_str("\nsnapshots:\n\n  other-pkg@1.0.0: {}\n");
    for (key, _) in packages {
        s.push_str(&format!("\n  {key}: {{}}\n"));
    }
    s
}

/// A workspace with the app `apps/web` (one jest test, `jest.config.mjs` with
/// the text `config`), the app `apps/other` and `some-pkg` as `pkg` says.
fn repo(pkg: Pkg, config: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, ".gitignore", "node_modules\n.turbo\n.cache\n");
    write(r, "package.json", r#"{"name":"root","private":true}"#);
    write(
        r,
        "pnpm-workspace.yaml",
        "packages:\n  - 'apps/*'\n  - 'packages/*'\n",
    );
    write(r, "README.md", "x\n");
    write(r, "apps/README.md", "x\n");
    write(
        r,
        "apps/other/package.json",
        r#"{"name":"other","version":"1.0.0"}"#,
    );
    write(r, "apps/other/src/x.js", "module.exports = 1;\n");
    let range = match pkg {
        Pkg::Workspace | Pkg::WorkspaceAbsent | Pkg::Injected => "workspace:*",
        Pkg::FileCopy => "file:../../vendor/some-pkg",
        _ => "1.0.0",
    };
    write(
        r,
        "apps/web/package.json",
        &format!(
            r#"{{"name":"web","version":"1.0.0","dependencies":{{"other-pkg":"1.0.0","some-pkg":"{range}"}}}}"#
        ),
    );
    write(r, "apps/web/jest.config.mjs", config);
    write(r, "apps/web/notes.txt", "x\n");
    write(r, "apps/web/src/a.js", "module.exports = 1;\n");
    write(
        r,
        "apps/web/test/a.test.js",
        "const a = require('../src/a');\ntest('a', () => {\n  expect(a).toBe(1);\n});\n",
    );
    let registry = [("some-pkg@1.0.0", "{integrity: sha512-some}")];
    let store = "node_modules/.pnpm/some-pkg@1.0.0/node_modules/some-pkg";
    let copy = |source: &str| {
        let dir = format!(
            "node_modules/.pnpm/some-pkg@file+{}/node_modules/some-pkg",
            source.replace('/', "+")
        );
        package(r, source);
        package(r, &dir);
        link(
            r,
            Path::new("../../..").join(&dir),
            "apps/web/node_modules/some-pkg",
        );
        let key = format!("some-pkg@file:{source}");
        let resolution = format!("{{directory: {source}, type: directory}}");
        lock(
            Some((range, &format!("file:{source}"))),
            &[(&key, &resolution)],
        )
    };
    let text = match pkg {
        Pkg::Absent => lock(Some(("1.0.0", "1.0.0")), &registry),
        Pkg::Store => {
            package(r, store);
            link(
                r,
                Path::new("../../..").join(store),
                "apps/web/node_modules/some-pkg",
            );
            lock(Some(("1.0.0", "1.0.0")), &registry)
        }
        Pkg::Hoisted => {
            package(r, "node_modules/some-pkg");
            lock(Some(("1.0.0", "1.0.0")), &registry)
        }
        Pkg::Unlisted => {
            package(r, "node_modules/some-pkg");
            lock(None, &[])
        }
        Pkg::Workspace | Pkg::WorkspaceAbsent => {
            package(r, "packages/some-pkg");
            if pkg == Pkg::Workspace {
                link(
                    r,
                    "../../../packages/some-pkg",
                    "apps/web/node_modules/some-pkg",
                );
            }
            lock(Some(("workspace:*", "link:../../packages/some-pkg")), &[])
        }
        Pkg::FileCopy => copy("vendor/some-pkg"),
        Pkg::Injected => copy("packages/some-pkg"),
    };
    write(r, "pnpm-lock.yaml", &text);
    d
}

/// An installed registry package: the read is taken to stay in the tree its
/// lockfile entry stands for, like the read next to a package that is not
/// installed. Nothing below the app's parent directory selects the test through
/// the configuration; the lockfile does.
#[test]
fn a_directory_of_an_installed_package_stays_in_its_lockfile_entry() {
    for pkg in [Pkg::Store, Pkg::Hoisted, Pkg::Absent] {
        let d = repo(pkg, CONFIG);
        let r = d.path();
        for unrelated in ["apps/README.md", "apps/other/src/x.js", "README.md"] {
            assert!(
                affected(r, unrelated).is_empty(),
                "{pkg:?}: {unrelated} selects {:?}\n{}",
                affected(r, unrelated),
                explain(r)
            );
        }
        assert_eq!(affected(r, "pnpm-lock.yaml"), [TEST], "{pkg:?}");
        assert_eq!(affected(r, "apps/web/jest.config.mjs"), [TEST], "{pkg:?}");
        assert!(findings(r).is_empty(), "{pkg:?}: {:?}", findings(r));
        // The assumption is stated, and `--strict` does not make it.
        let why = explain(r);
        assert!(
            why.contains("unresolved_specifier")
                && why.contains(
                    "the read is taken to stay in the package tree of the lockfile entry of \
                     'some-pkg'"
                ),
            "{pkg:?}: {why}"
        );
        assert_eq!(
            affected_with(r, "apps/README.md", &["--strict"]),
            [TEST],
            "{pkg:?}"
        );
    }
}

/// A package of the repository, reached through its link: the files below the
/// directory are what the read depends on, as for a literal path.
#[test]
fn a_directory_of_a_workspace_package_is_its_files() {
    let d = repo(Pkg::Workspace, CONFIG);
    let r = d.path();
    for file in [
        "packages/some-pkg/assets/a.txt",
        "packages/some-pkg/assets/deep/b.txt",
        "packages/some-pkg/assets/new.txt",
    ] {
        assert_eq!(affected(r, file), [TEST], "{file}\n{}", explain(r));
    }
    for unrelated in [
        "packages/some-pkg/index.js",
        "apps/README.md",
        "apps/other/src/x.js",
        "README.md",
    ] {
        assert!(affected(r, unrelated).is_empty(), "{unrelated}");
    }
    assert!(findings(r).is_empty(), "{:?}", findings(r));
    // The same copy written as a literal path.
    let literal = repo(
        Pkg::Workspace,
        &config("path.join(import.meta.dirname, '../../packages/some-pkg/assets')"),
    );
    assert_eq!(
        affected(literal.path(), "packages/some-pkg/assets/a.txt"),
        [TEST]
    );
}

/// The same package with nothing installed: the lockfile links the importer to
/// the package's directory, which bounds the read.
#[test]
fn a_workspace_package_that_is_not_installed_bounds_the_read() {
    let d = repo(Pkg::WorkspaceAbsent, CONFIG);
    let r = d.path();
    assert_eq!(
        affected(r, "packages/some-pkg/assets/a.txt"),
        [TEST],
        "{}",
        explain(r)
    );
    assert_eq!(affected(r, "packages/some-pkg/assets/new.txt"), [TEST]);
    for unrelated in ["apps/README.md", "apps/other/src/x.js", "README.md"] {
        assert!(affected(r, unrelated).is_empty(), "{unrelated}");
    }
    assert!(
        explain(r).contains("(scope packages/some-pkg/**)"),
        "{}",
        explain(r)
    );
}

/// A relative part that climbs out of a package of the repository into the
/// package next to it: the read is a read of that other package's files,
/// with the package linked and with nothing installed, and under `--strict`
/// as by default. The directory of the package the module is in does not
/// bound it.
#[test]
fn a_path_that_leaves_a_workspace_package_is_not_bounded_by_it() {
    for pkg in [Pkg::WorkspaceAbsent, Pkg::Workspace] {
        let d = repo(pkg, &config("path.join(dir, '..', 'other-pkg', 'assets')"));
        let r = d.path();
        write(
            r,
            "packages/other-pkg/package.json",
            r#"{"name":"other-pkg","version":"1.0.0"}"#,
        );
        write(r, "packages/other-pkg/assets/a.txt", "a\n");
        for extra in [&[][..], &["--strict"][..]] {
            assert_eq!(
                affected_with(r, "packages/other-pkg/assets/a.txt", extra),
                [TEST],
                "{pkg:?} {extra:?}\n{}",
                explain(r)
            );
        }
        assert!(
            !explain(r).contains("(scope packages/some-pkg/**)"),
            "{pkg:?}\n{}",
            explain(r)
        );
    }
}

/// A path next to the entry of a package of the repository that is not
/// installed: where the entry is, is what the package's `main` says, so the
/// directory of the package does not bound the read.
#[test]
fn a_path_next_to_the_entry_of_a_workspace_package_that_is_not_installed_is_open() {
    let d = repo(
        Pkg::WorkspaceAbsent,
        &CONFIG.replace("some-pkg/package.json", "some-pkg"),
    );
    let r = d.path();
    for extra in [&[][..], &["--strict"][..]] {
        assert_eq!(
            affected_with(r, "packages/some-pkg/assets/a.txt", extra),
            [TEST],
            "{extra:?}\n{}",
            explain(r)
        );
    }
    assert!(
        !explain(r).contains("(scope packages/some-pkg/**)"),
        "{}",
        explain(r)
    );
}

/// An installed copy of a directory of the repository (`file:`, an injected
/// workspace package): the lockfile entry does not pin what the copy holds, it
/// names the directory the copy is made from, and that directory bounds the
/// read.
#[test]
fn an_installed_copy_of_a_repository_directory_is_bounded_by_its_source() {
    for (pkg, source) in [
        (Pkg::FileCopy, "vendor/some-pkg"),
        (Pkg::Injected, "packages/some-pkg"),
    ] {
        let d = repo(pkg, CONFIG);
        let r = d.path();
        for file in ["assets/a.txt", "assets/new.txt"] {
            assert_eq!(
                affected(r, &format!("{source}/{file}")),
                [TEST],
                "{pkg:?} {file}\n{}",
                explain(r)
            );
        }
        for unrelated in ["apps/README.md", "apps/other/src/x.js", "README.md"] {
            assert!(affected(r, unrelated).is_empty(), "{pkg:?} {unrelated}");
        }
        assert!(
            explain(r).contains(&format!("(scope {source}/**)")),
            "{pkg:?}: {}",
            explain(r)
        );
    }
}

/// An installed package that no lockfile entry of the importer names: what its
/// directory holds is not known from the lockfile. The record is open, and
/// `lint` reports it with the tests only it holds.
#[test]
fn an_installed_package_the_lockfile_does_not_pin_is_open() {
    let d = repo(Pkg::Unlisted, CONFIG);
    let r = d.path();
    for any in ["README.md", "apps/other/src/x.js"] {
        assert_eq!(affected(r, any), [TEST], "{any}\n{}", explain(r));
    }
    let found = findings(r);
    assert_eq!(found.len(), 1, "{found:?}");
    let (message, reached, exclusive, bounded) = &found[0];
    assert!(
        message.contains("the lockfile does not pin what the installed package 'some-pkg' holds"),
        "{message}"
    );
    assert_eq!((*reached, *exclusive, *bounded), (1, 1, false));

    // The lockfile's answer is checked again by a refresh: a graph built while the
    // entry pinned the package is not kept when the entry goes.
    let d = repo(Pkg::Hoisted, CONFIG);
    let r = d.path();
    assert!(affected(r, "README.md").is_empty(), "{}", explain(r));
    write(r, "pnpm-lock.yaml", &lock(None, &[]));
    assert_eq!(affected(r, "README.md"), [TEST], "{}", explain(r));
    write(
        r,
        "pnpm-lock.yaml",
        &lock(
            Some(("1.0.0", "1.0.0")),
            &[("some-pkg@1.0.0", "{integrity: sha512-some}")],
        ),
    );
    assert!(affected(r, "README.md").is_empty(), "{}", explain(r));
}

/// A relative part that climbs out of the package the module was found in, and
/// a module that leads out of the repository: the record stays, and `lint`
/// reports it.
#[test]
fn a_path_that_leaves_the_package_keeps_its_record() {
    let d = repo(
        Pkg::Hoisted,
        &config("path.join(dir, '..', 'other-pkg', 'assets')"),
    );
    let r = d.path();
    hoisted(r, "other-pkg");
    let found = findings(r);
    assert_eq!(found.len(), 1, "{found:?}\n{}", explain(r));
    assert!(found[0].0.contains("is not expanded"), "{found:?}");
    assert_eq!((found[0].1, found[0].3), (1, true), "{found:?}");
    assert!(explain(r).contains("pattern_too_broad"), "{}", explain(r));

    // The package is a link to a directory outside the repository.
    let outside = tempfile::tempdir().unwrap();
    package(outside.path(), "some-pkg");
    let d = repo(Pkg::Absent, CONFIG);
    let r = d.path();
    link(
        r,
        outside.path().canonicalize().unwrap().join("some-pkg"),
        "node_modules/some-pkg",
    );
    let found = findings(r);
    assert_eq!(found.len(), 1, "{found:?}\n{}", explain(r));
    assert!(found[0].0.contains("is not expanded"), "{found:?}");
}

/// The package is there and the directory is not: a probe. The directory
/// appearing selects the test.
#[test]
fn a_missing_directory_is_a_probe() {
    let d = repo(Pkg::Workspace, CONFIG);
    let r = d.path();
    std::fs::remove_dir_all(r.join("packages/some-pkg/assets")).unwrap();
    assert_eq!(
        affected(r, "packages/some-pkg/assets/a.txt"),
        [TEST],
        "{}",
        explain(r)
    );
    assert!(affected(r, "apps/README.md").is_empty());
    assert!(findings(r).is_empty(), "{:?}", findings(r));
}

/// `require.resolve` with a start: a directory of the repository is decided as
/// without one; for an installed package found from another place, the lockfile
/// entry of the file's importer is not known to be the one that stands for it,
/// and the record stays.
#[test]
fn a_search_from_another_place() {
    let copied = |start: &str| {
        config(&format!(
            "path.join(path.dirname(require.resolve('some-pkg/package.json', {{ paths: [{start}] \
             }})), 'assets')"
        ))
    };
    let d = repo(Pkg::Workspace, &copied("import.meta.dirname"));
    let r = d.path();
    assert_eq!(
        affected(r, "packages/some-pkg/assets/a.txt"),
        [TEST],
        "{}",
        explain(r)
    );
    assert!(affected(r, "apps/other/src/x.js").is_empty());
    // From the directory of another package, which finds the hoisted one.
    let d = repo(
        Pkg::Hoisted,
        &copied("path.join(import.meta.dirname, '../other')"),
    );
    let found = findings(d.path());
    assert_eq!(found.len(), 1, "{found:?}\n{}", explain(d.path()));
    assert!(found[0].0.contains("is not expanded"), "{found:?}");
}

/// `import.meta.resolve` finds the module with the conditions of an import.
#[test]
fn a_directory_next_to_import_meta_resolve() {
    let copied = "fileURLToPath(new URL('./assets', import.meta.resolve('some-pkg/package.json')))";
    let text = format!(
        "import {{ fileURLToPath }} from 'node:url';\n{}",
        config(copied)
    );
    let d = repo(Pkg::Workspace, &text);
    let r = d.path();
    assert_eq!(
        affected(r, "packages/some-pkg/assets/a.txt"),
        [TEST],
        "{}",
        explain(r)
    );
    assert!(affected(r, "apps/README.md").is_empty());
    let d = repo(Pkg::Store, &text);
    let r = d.path();
    assert!(affected(r, "apps/README.md").is_empty(), "{}", explain(r));
    assert!(findings(r).is_empty(), "{:?}", findings(r));
    assert!(
        explain(r).contains("lockfile entry of 'some-pkg'"),
        "{}",
        explain(r)
    );
}

/// A value with two reaching definitions: each is decided by itself, and the
/// reference keeps the record of a branch that is not bounded.
#[test]
fn every_value_of_a_conditional_directory_is_decided() {
    let both = "path.join(process.env.KIT ? dir : \
                path.dirname(require.resolve('other-pkg/package.json')), 'assets')";
    let d = repo(Pkg::Workspace, &config(both));
    let r = d.path();
    hoisted(r, "other-pkg");
    assert_eq!(
        affected(r, "packages/some-pkg/assets/a.txt"),
        [TEST],
        "{}",
        explain(r)
    );
    assert!(affected(r, "apps/README.md").is_empty(), "{}", explain(r));
    assert!(findings(r).is_empty(), "{:?}", findings(r));
    assert!(
        explain(r).contains("lockfile entry of 'other-pkg'"),
        "{}",
        explain(r)
    );

    // One branch climbs out of its package.
    let one = "path.join(process.env.KIT ? dir : \
               path.join(path.dirname(require.resolve('other-pkg/package.json')), '..', 'third'), \
               'assets')";
    let d = repo(Pkg::Workspace, &config(one));
    let r = d.path();
    hoisted(r, "other-pkg");
    hoisted(r, "third");
    assert_eq!(affected(r, "packages/some-pkg/assets/a.txt"), [TEST]);
    let found = findings(r);
    assert_eq!(found.len(), 1, "{found:?}\n{}", explain(r));
}

/// A path with a computed part below the directory: every file it can name is
/// below the directory its literal start names.
#[test]
fn a_pattern_below_the_directory_reads_the_directory() {
    let read = "fs.readFileSync(path.join(dir, 'assets', process.env.NAME + '.txt'))";
    let text = CONFIG.replace(
        "fs.cpSync(path.join(dir, 'assets'), path.join(import.meta.dirname, '.cache'), { \
         recursive: true });",
        &format!("{read};"),
    );
    assert!(text.contains(read));
    let d = repo(Pkg::Workspace, &text);
    let r = d.path();
    assert_eq!(
        affected(r, "packages/some-pkg/assets/a.txt"),
        [TEST],
        "{}",
        explain(r)
    );
    assert!(affected(r, "packages/some-pkg/index.js").is_empty());
    assert!(affected(r, "apps/README.md").is_empty());
    let d = repo(Pkg::Store, &text);
    let r = d.path();
    assert!(affected(r, "apps/README.md").is_empty(), "{}", explain(r));
    assert!(findings(r).is_empty(), "{:?}", findings(r));
}

/// The directory of the file's own package, found through a module (a link to
/// itself): it is not expanded as a whole, and it bounds the read.
#[test]
fn the_own_package_directory_bounds_the_read() {
    let d = repo(
        Pkg::Absent,
        &config("path.dirname(require.resolve('web/package.json'))"),
    );
    let r = d.path();
    link(r, "..", "apps/web/node_modules/web");
    assert_eq!(affected(r, "apps/web/notes.txt"), [TEST], "{}", explain(r));
    assert!(affected(r, "apps/README.md").is_empty(), "{}", explain(r));
    assert!(affected(r, "apps/other/src/x.js").is_empty());
    assert!(explain(r).contains("(scope apps/web/**)"), "{}", explain(r));
}

/// The parent step applied to the module's path is no step from the file's
/// location: with a read whose path is computed in the same file, the
/// configuration names what is below its own directory, and nothing below the
/// directory above it.
#[test]
fn the_directory_of_a_module_does_not_raise_the_location() {
    let text = format!("{CONFIG}fs.readFileSync(globalThis.pick());\n");
    let d = repo(Pkg::Workspace, &text);
    let r = d.path();
    // The location of the configuration names its own directory.
    assert_eq!(affected(r, "apps/web/notes.txt"), [TEST], "{}", explain(r));
    for above in ["apps/README.md", "apps/other/src/x.js"] {
        assert!(
            affected(r, above).is_empty(),
            "{above}: {:?}\n{}",
            affected_with(r, above, &["--explain", TEST]),
            explain(r)
        );
    }
}
