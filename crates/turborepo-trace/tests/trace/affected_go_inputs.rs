#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::support;

struct Repo {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

fn repo(files: &[(&str, &str)]) -> Repo {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap().join("repo");
    fs::create_dir_all(&root).unwrap();
    for (rel, text) in files {
        write(&root, rel, text);
    }
    Repo { _tmp: tmp, root }
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

impl Repo {
    fn run_with_stdin(&self, args: &[&str], stdin_data: Option<&str>) -> String {
        let mut cmd = Command::new(support::harness());
        cmd.args(args)
            .current_dir(&self.root)
            .env("GOMODCACHE", self.root.join("../modcache"))
            .env_remove("GOFLAGS")
            .env_remove("GOWORK")
            .env_remove("TURBO_TRACE_DEBUG_NAMES")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd.spawn().expect("spawn the harness");
        if let Some(data) = stdin_data {
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(data.as_bytes())
                .unwrap();
        }
        let o = child.wait_with_output().expect("wait for the harness");
        assert!(
            o.status.success(),
            "harness {args:?} failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8(o.stdout).unwrap()
    }

    fn run(&self, args: &[&str]) -> String {
        self.run_with_stdin(args, None)
    }

    fn write(&self, rel: &str, text: &str) {
        write(&self.root, rel, text);
    }

    fn build(&self, extra: &[&str]) {
        let mut args = vec!["graph", "build"];
        args.extend_from_slice(extra);
        self.run(&args);
    }

    fn affected(&self, path: &str) -> Vec<String> {
        self.run(&["affected", "--tests", "gotest", "--changed", path])
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn affected_modified(&self, path: &str) -> Vec<String> {
        self.run_with_stdin(
            &["affected", "--tests", "gotest", "--changed-from", "-"],
            Some(&format!("M\t{path}\n")),
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }
}

#[test]
fn go_package_tests_cover_same_package_external_test_and_exclusions() {
    let r = repo(&[
        ("go.mod", "module example.com/app\n\ngo 1.22\n"),
        (
            "alpha/alpha.go",
            "package alpha\n\nfunc Value() int { return helper() }\n",
        ),
        (
            "alpha/helper.go",
            "package alpha\n\nfunc helper() int { return 1 }\n",
        ),
        (
            "alpha/util_test.go",
            "package alpha\n\nfunc want() int { return 1 }\n",
        ),
        (
            "alpha/alpha_test.go",
            "package alpha\n\nimport \"testing\"\n\nfunc TestValue(t *testing.T) {\n\tif Value() \
             != want() {\n\t\tt.Fatal()\n\t}\n}\n",
        ),
        (
            "alpha/alpha_ext_test.go",
            "package alpha_test\n\nimport \
             (\n\t\"testing\"\n\n\t\"example.com/app/alpha\"\n)\n\nfunc TestExternal(t \
             *testing.T) {\n\tif alpha.Value() != 1 {\n\t\tt.Fatal()\n\t}\n}\n",
        ),
        (
            "alpha/testdata/skip_test.go",
            "package fixture\n\nimport \"testing\"\n\nfunc TestFixture(t *testing.T) {}\n",
        ),
        (
            "alpha/_ignored/skip_test.go",
            "package ignored\n\nimport \"testing\"\n\nfunc TestIgnored(t *testing.T) {}\n",
        ),
        (
            "beta/beta.go",
            "package beta\n\nimport \"example.com/app/alpha\"\n\nfunc Double() int { return \
             alpha.Value() * 2 }\n",
        ),
        (
            "beta/beta_test.go",
            "package beta\n\nimport \"testing\"\n\nfunc TestDouble(t *testing.T) {\n\tif Double() \
             != 2 {\n\t\tt.Fatal()\n\t}\n}\n",
        ),
        (
            "gamma/gamma.go",
            "package gamma\n\nfunc Other() int { return 3 }\n",
        ),
        (
            "gamma/gamma_test.go",
            "package gamma\n\nimport \"testing\"\n\nfunc TestOther(t *testing.T) {\n\tif Other() \
             != 3 {\n\t\tt.Fatal()\n\t}\n}\n",
        ),
    ]);
    r.build(&["--target", "linux/amd64"]);

    let alpha_tests = [
        "alpha/alpha_ext_test.go",
        "alpha/alpha_test.go",
        "alpha/util_test.go",
    ];
    assert_eq!(
        r.affected("alpha/helper.go"),
        [
            "alpha/alpha_ext_test.go",
            "alpha/alpha_test.go",
            "alpha/util_test.go",
            "beta/beta_test.go",
        ]
    );
    assert_eq!(r.affected("alpha/util_test.go"), alpha_tests);
    // `testdata/**` is excluded from test discovery but stays a `TestData`
    // input of the owning package's tests.
    assert_eq!(r.affected("alpha/testdata/skip_test.go"), alpha_tests);
    assert_eq!(r.affected("alpha/_ignored/skip_test.go"), [""; 0]);
    assert_eq!(r.affected("beta/beta.go"), ["beta/beta_test.go"]);
    assert_eq!(r.affected("gamma/gamma.go"), ["gamma/gamma_test.go"]);
}

#[test]
fn go_embed_inputs_select_owning_and_importing_tests() {
    let r = repo(&[
        ("go.mod", "module example.com/app\n\ngo 1.22\n"),
        (
            "assets/assets.go",
            r#"package assets

import "embed"

//go:embed static
var Static embed.FS

//go:embed tmpl/*.html
var Templates embed.FS

//go:embed all:hidden
var Hidden embed.FS
"#,
        ),
        ("assets/static/a.css", "body {}\n"),
        ("assets/static/.dotfile", "skip\n"),
        ("assets/static/_skip/x.txt", "skip\n"),
        ("assets/tmpl/home.html", "<h1>hi</h1>\n"),
        ("assets/tmpl/notes.txt", "plain\n"),
        ("assets/hidden/.secret", "ok\n"),
        ("assets/hidden/_meta.txt", "ok\n"),
        ("assets/testdata/case.json", "{}\n"),
        (
            "assets/assets_test.go",
            r#"package assets

import (
	_ "embed"
	"testing"
)

//go:embed testdata/case.json
var testCase string

func TestAssets(t *testing.T) {
	if len(testCase) == 0 {
		t.Fatal("empty")
	}
}
"#,
        ),
        (
            "app/app_test.go",
            r#"package app

import (
	"testing"

	"example.com/app/assets"
)

func TestApp(t *testing.T) {
	_ = assets.Static
}
"#,
        ),
        (
            "other/other_test.go",
            "package other\n\nimport \"testing\"\n\nfunc TestOther(t *testing.T) {}\n",
        ),
    ]);
    r.build(&["--target", "linux/amd64"]);

    let both = ["app/app_test.go", "assets/assets_test.go"];
    assert_eq!(r.affected("assets/static/a.css"), both);
    assert_eq!(r.affected("assets/tmpl/home.html"), both);
    assert_eq!(r.affected("assets/hidden/.secret"), both);
    assert_eq!(r.affected("assets/hidden/_meta.txt"), both);

    // Dot/underscore files in a non-`all:` embedded directory are not embedded,
    // so modifying them in place does not affect the package; non-matching glob
    // siblings are ignored even as bare changes.
    assert_eq!(r.affected_modified("assets/static/.dotfile"), [""; 0]);
    assert_eq!(r.affected_modified("assets/static/_skip/x.txt"), [""; 0]);
    assert_eq!(r.affected("assets/tmpl/notes.txt"), [""; 0]);

    assert_eq!(
        r.affected("assets/testdata/case.json"),
        ["assets/assets_test.go"]
    );

    r.write("assets/static/sub/new.js", "export const x = 1;\n");
    assert_eq!(r.affected("assets/static/sub/new.js"), both);
}

#[test]
fn go_build_constraints_filter_imported_package_affected_sets() {
    let r = repo(&[
        ("go.mod", "module example.com/app\n\ngo 1.22\n"),
        (
            "plat/common.go",
            "package plat\n\nfunc Name() string { return osName() }\n",
        ),
        (
            "plat/plat_linux.go",
            "package plat\n\nfunc osName() string { return \"linux\" }\n",
        ),
        (
            "plat/plat_darwin.go",
            "package plat\n\nfunc osName() string { return \"darwin\" }\n",
        ),
        (
            "legacyd/dep.go",
            "package legacyd\n\nconst Enabled = true\n",
        ),
        (
            "plat/legacy.go",
            "// +build linux\n\npackage plat\n\nimport _ \"example.com/app/legacyd\"\n",
        ),
        ("integ/dep.go", "package integ\n\nconst Enabled = true\n"),
        (
            "plat/tagged.go",
            "//go:build integration\n\npackage plat\n\nimport _ \"example.com/app/integ\"\n",
        ),
        (
            "ignoreddep/dep.go",
            "package ignoreddep\n\nconst Enabled = true\n",
        ),
        (
            "plat/ignored.go",
            "//go:build ignore\n\npackage main\n\nimport _ \"example.com/app/ignoreddep\"\n\nfunc \
             main() {}\n",
        ),
        (
            "app/app_test.go",
            "package app\n\nimport (\n\t\"testing\"\n\n\t\"example.com/app/plat\"\n)\n\nfunc \
             TestPlat(t *testing.T) {\n\tif plat.Name() == \"\" {\n\t\tt.Fatal()\n\t}\n}\n",
        ),
        (
            "other/other_test.go",
            "package other\n\nimport \"testing\"\n\nfunc TestOther(t *testing.T) {}\n",
        ),
    ]);

    r.build(&["--target", "linux/amd64"]);
    assert_eq!(r.affected("plat/plat_linux.go"), ["app/app_test.go"]);
    assert_eq!(r.affected("legacyd/dep.go"), ["app/app_test.go"]);
    assert_eq!(r.affected("plat/plat_darwin.go"), [""; 0]);
    assert_eq!(r.affected("integ/dep.go"), [""; 0]);
    assert_eq!(r.affected("ignoreddep/dep.go"), [""; 0]);
    // Content-constrained excluded files stay resolution inputs because editing
    // their header can include them in the package.
    assert_eq!(r.affected("plat/tagged.go"), ["app/app_test.go"]);

    r.build(&["--target", "darwin/arm64"]);
    assert_eq!(r.affected("plat/plat_darwin.go"), ["app/app_test.go"]);
    assert_eq!(r.affected("plat/plat_linux.go"), [""; 0]);
    assert_eq!(r.affected("legacyd/dep.go"), [""; 0]);

    r.build(&["--target", "linux/amd64", "--tags", "integration"]);
    assert_eq!(r.affected("integ/dep.go"), ["app/app_test.go"]);
    assert_eq!(r.affected("ignoreddep/dep.go"), [""; 0]);

    r.build(&["--target", "linux/amd64", "--all-targets"]);
    assert_eq!(r.affected("plat/plat_darwin.go"), ["app/app_test.go"]);
}
