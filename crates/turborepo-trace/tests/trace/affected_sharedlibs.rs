//! `affected` for the shared libraries of a native package: every file that
//! loads the package's addon depends on the libraries below the package, also
//! when they are added after the graph was built.
// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::Path,
    process::{Command, Output},
};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(support::harness())
        .args(args)
        .current_dir(root)
        .output()
        .expect("run the harness")
}

fn ok(root: &Path, args: &[&str]) -> String {
    let o = run(root, args);
    assert!(
        o.status.success(),
        "harness {args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}

fn affected(root: &Path, args: &[&str]) -> Vec<String> {
    let mut a = vec!["affected", "--tests", "jest"];
    a.extend_from_slice(args);
    ok(root, &a).lines().map(str::to_owned).collect()
}

/// A native package whose entry is its addon, linked through `node_modules`,
/// and two packages whose tests load it:
///
/// ```text
/// packages/native/package.json  {"main":"build/Release/addon.node"}
/// packages/native/build/Release/addon.node
/// packages/native/lib/libold.so
/// packages/{a,b}/test/{a,b}.test.js   require('native-addon')
/// node_modules/native-addon → ../packages/native
/// ```
fn native_repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","version":"1.0.0","private":true,"workspaces":["packages/*"]}"#,
    );
    write(r, "README.md", "x\n");
    write(
        r,
        "packages/native/package.json",
        r#"{"name":"native-addon","version":"1.0.0","main":"build/Release/addon.node"}"#,
    );
    write(r, "packages/native/build/Release/addon.node", "addon\n");
    write(r, "packages/native/lib/libold.so", "lib\n");
    for p in ["a", "b"] {
        write(
            r,
            &format!("packages/{p}/package.json"),
            &format!(
                r#"{{"name":"{p}","version":"1.0.0","dependencies":{{"native-addon":"1.0.0"}}}}"#
            ),
        );
        write(
            r,
            &format!("packages/{p}/jest.config.js"),
            "module.exports = {};\n",
        );
        write(
            r,
            &format!("packages/{p}/test/{p}.test.js"),
            "require('native-addon');\ntest('t', () => {});\n",
        );
    }
    std::fs::create_dir_all(r.join("node_modules")).unwrap();
    turborepo_trace_core::os::symlink("../packages/native", r.join("node_modules/native-addon"))
        .unwrap();
    d
}

/// A library added below the package's `lib/` directory is an input of every
/// importer: a graph refreshed from the baseline and one built from scratch
/// select the same tests.
#[test]
fn added_shared_library_selects_every_importer() {
    let d = native_repo();
    let r = d.path();
    // One thread traces the importers one after the other: whether the later
    // one meets the shared-library scan of the earlier one is not a matter of
    // timing.
    ok(r, &["graph", "build", "--threads", "1"]);
    write(r, "packages/native/lib/libnew.so", "lib\n");
    let want = ["packages/a/test/a.test.js", "packages/b/test/b.test.js"];
    assert_eq!(
        affected(r, &["--changed", "packages/native/lib/libnew.so"]),
        want,
        "refreshed graph"
    );
    let scratch = tempfile::tempdir().unwrap();
    let cold = scratch.path().join("graph");
    assert_eq!(
        affected(
            r,
            &[
                "--changed",
                "packages/native/lib/libnew.so",
                "--graph",
                cold.to_str().unwrap(),
            ]
        ),
        want,
        "fresh graph"
    );
}
