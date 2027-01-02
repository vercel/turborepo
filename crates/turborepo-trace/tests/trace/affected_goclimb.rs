#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use turborepo_trace::{
    ExitCode,
    commands::{AffectedCmd, GraphLoc, LintCmd, affected, lint},
};

const CLIMB_CONFIG: &str = "services/billing/config/config_test.go";
const CLIMB_STORE: &str = "services/billing/store/store_test.go";
const CLIMB_HARNESS: &str = "services/billing/harness/harness_test.go";

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dst = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dst);
        } else {
            fs::copy(entry.path(), &dst).unwrap();
        }
    }
}

struct Repo {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

fn climb_fixture_with(files: &[(&str, &str)]) -> Repo {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap().join("repo");
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../turborepo-tests/integration/fixtures/trace_go_climb");
    copy_dir(&src, &root);
    for (rel, text) in files {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    Repo { _tmp: tmp, root }
}

impl Repo {
    fn loc(&self) -> GraphLoc {
        GraphLoc {
            root: Some(self.root.clone()),
            cwd: Some(self.root.clone()),
            ..Default::default()
        }
    }

    fn affected(&self, changed: &str, strict: bool) -> BTreeSet<String> {
        let mut out = Vec::new();
        let code = affected(
            AffectedCmd {
                tests: vec!["gotest".to_owned()],
                strict,
                changed: vec![changed.to_owned()],
                loc: self.loc(),
                ..Default::default()
            },
            &(),
            &mut out,
        )
        .expect("run affected");
        assert_eq!(code, ExitCode::SUCCESS);
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn explain(&self, changed: &str, test: &str) -> String {
        let mut out = Vec::new();
        let code = affected(
            AffectedCmd {
                tests: vec!["gotest".to_owned()],
                changed: vec![changed.to_owned()],
                explain: vec![test.to_owned()],
                loc: self.loc(),
                ..Default::default()
            },
            &(),
            &mut out,
        )
        .expect("run explain");
        assert_eq!(code, ExitCode::SUCCESS);
        String::from_utf8(out).unwrap()
    }

    fn lint(&self) -> String {
        let mut out = Vec::new();
        let code = lint(
            LintCmd {
                tests: vec!["gotest".to_owned()],
                loc: self.loc(),
                ..Default::default()
            },
            &mut out,
        )
        .expect("run lint");
        assert_eq!(code, ExitCode::SUCCESS);
        String::from_utf8(out).unwrap()
    }
}

#[track_caller]
fn assert_selects(selected: &BTreeSet<String>, expected: &[&str], not_expected: &[&str]) {
    for path in expected {
        assert!(selected.contains(*path), "expected {path} in {selected:?}");
    }
    for path in not_expected {
        assert!(
            !selected.contains(*path),
            "did not expect {path} in {selected:?}"
        );
    }
}

#[test]
fn climbing_strings_bound_locations_explain_and_strict() {
    let r = climb_fixture_with(&[]);

    let selected = r.affected("apps/admin/package.json", false);
    assert_selects(&selected, &[CLIMB_HARNESS], &[CLIMB_CONFIG, CLIMB_STORE]);

    let selected = r.affected("package.json", false);
    assert_selects(&selected, &[CLIMB_CONFIG], &[]);

    let selected = r.affected("shared/defaults.json", false);
    assert_selects(&selected, &[CLIMB_CONFIG, CLIMB_HARNESS], &[CLIMB_STORE]);

    let text = r.explain("shared/defaults.json", CLIMB_CONFIG);
    assert!(
        text.contains(
            "the string 'shared/defaults.json' with parent steps, 3 up from the working directory \
             (services/billing/config/)"
        ),
        "{text}"
    );

    let selected = r.affected("services/legacy/shared/defaults.json", false);
    assert_selects(&selected, &[CLIMB_HARNESS], &[CLIMB_CONFIG, CLIMB_STORE]);

    let selected = r.affected(
        "services/billing/config/testdata/shared/defaults.json",
        false,
    );
    assert_selects(&selected, &[CLIMB_CONFIG, CLIMB_HARNESS, CLIMB_STORE], &[]);

    // `filepath.Join("testdata/golden", "../../../../../apps/admin/settings.json")`
    // from `services/billing/store` reaches `apps/admin/settings.json`.
    let selected = r.affected("apps/admin/settings.json", false);
    assert_selects(&selected, &[CLIMB_STORE, CLIMB_HARNESS], &[CLIMB_CONFIG]);

    let selected = r.affected("apps/web/settings.json", false);
    assert_selects(&selected, &[CLIMB_HARNESS], &[CLIMB_CONFIG, CLIMB_STORE]);

    let text = r.explain("apps/admin/settings.json", CLIMB_STORE);
    assert!(
        text.contains("assumed: a Go string with parent steps"),
        "{text}"
    );

    for path in [
        "apps/admin/package.json",
        "services/legacy/shared/defaults.json",
    ] {
        let strict = r.affected(path, true);
        assert_selects(&strict, &[CLIMB_CONFIG, CLIMB_STORE, CLIMB_HARNESS], &[]);
    }
}

#[test]
fn climbing_strings_completions_and_base_movement() {
    let golden = "services/billing/golden/golden_test.go";
    let prefix = "services/billing/prefix/prefix_test.go";
    let stem = "services/billing/stem/stem_test.go";
    let suffix = "services/billing/suffix/suffix_test.go";
    let twice = "services/billing/twice/twice_test.go";
    let split = "services/billing/split/split_test.go";
    let looped = "services/billing/looped/looped_test.go";
    let walked = "services/billing/walked/a/b/c/walked_test.go";
    let tabled = "services/billing/tabled/a/b/tabled_test.go";
    let sibling = "services/billing/sibling/sibling_test.go";
    let sibling_dir = "services/billing/siblingdir/siblingdir_test.go";
    let located = "services/billing/located/located_test.go";
    let rooted = "services/billing/rooted/a/b/rooted_test.go";

    let r = climb_fixture_with(&[
        ("shared/golden.json", "{}\n"),
        (
            golden,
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
        ("shared/app.staging.yaml", "a: 1\n"),
        (
            prefix,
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
        ("schema.json", "{}\n"),
        (
            stem,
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
        ("shared/case_golden.json", "{}\n"),
        (
            suffix,
            r#"package suffix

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
        (
            twice,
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
        ),
        (
            split,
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
        ),
        (
            looped,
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
        ),
        (
            walked,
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
        ),
        (
            tabled,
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
        ),
        (
            "services/billing/sibling/paths.go",
            "package sibling\n\nconst Root = \"../..\"\n",
        ),
        (
            sibling,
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
        (
            "services/billing/siblingdir/paths.go",
            "package siblingdir\n\nconst Fixtures = \"../../../fixtures\"\n",
        ),
        (
            sibling_dir,
            r#"package siblingdir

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
        (
            "services/billing/located/help_test.go",
            r#"package located

import (
	"path/filepath"
	"runtime"
)

func servicesDir() string {
	_, file, _, _ := runtime.Caller(0)
	return filepath.Join(filepath.Dir(file), "..", "..")
}
"#,
        ),
        (
            located,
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
            rooted,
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
    ]);

    for (changed, expected) in [
        ("shared/golden.json", &[golden][..]),
        ("shared/app.staging.yaml", &[prefix][..]),
        ("schema.json", &[stem][..]),
        ("shared/case_golden.json", &[suffix][..]),
        (
            "shared/defaults.json",
            &[
                twice,
                split,
                looped,
                walked,
                tabled,
                sibling,
                sibling_dir,
                located,
                rooted,
            ][..],
        ),
    ] {
        let strict = r.affected(changed, true);
        assert_selects(&strict, expected, &[]);
        let selected = r.affected(changed, false);
        assert_selects(&selected, expected, &[]);
    }
}

#[test]
fn climbing_string_on_a_base_in_a_nested_package() {
    let r = climb_fixture_with(&[
        ("go.mod", "module example.com/rootmod\n\ngo 1.22\n"),
        (
            "read/read.go",
            "package read\n\nimport \"os\"\n\nfunc Load(path string) ([]byte, error) {\n\treturn \
             os.ReadFile(path)\n}\n",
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
    ]);
    let strict = r.affected("apps/web/settings.json", true);
    assert_selects(&strict, &["apps_test.go"], &[]);
    let selected = r.affected("apps/web/settings.json", false);
    assert_selects(&selected, &["apps_test.go"], &[]);
}

#[test]
fn chdir_in_test_main_t_chdir_temp_dir_and_lint() {
    let moved_load = "services/billing/moved/moved_test.go";
    let moved_lit = "services/billing/movedlit/movedlit_test.go";
    let tchdir = "services/billing/tchdir/tchdir_test.go";
    let rooted = "services/billing/rooted/rooted_test.go";
    let tmpwd = "services/billing/tmpwd/tmpwd_test.go";

    let r = climb_fixture_with(&[
        ("shared/x.json", "{}\n"),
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
            moved_load,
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
        (
            "services/billing/movedlit/main_test.go",
            r#"package movedlit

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
            moved_lit,
            r#"package movedlit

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
        (
            tchdir,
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
        ),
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
            rooted,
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
        (
            tmpwd,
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
    ]);

    let strict = r.affected("shared/defaults.json", true);
    assert_selects(&strict, &[moved_load, moved_lit, tchdir], &[]);
    let selected = r.affected("shared/defaults.json", false);
    assert_selects(&selected, &[moved_load, moved_lit, tchdir], &[]);

    let why = r.explain("shared/defaults.json", tchdir);
    assert!(
        why.contains("shared/defaults.json") && why.contains("tchdir_test.go:9"),
        "{why}"
    );

    let strict_x = r.affected("shared/x.json", true);
    assert_selects(&strict_x, &[rooted], &[tmpwd]);
    let selected_x = r.affected("shared/x.json", false);
    assert_selects(&selected_x, &[rooted], &[tmpwd]);

    let tmp_in = r.affected("services/billing/tmpwd/testdata/in.json", false);
    assert_selects(&tmp_in, &[tmpwd], &[]);

    let lint = r.lint();
    assert!(
        lint.contains("services/billing/moved/main_test.go:9")
            && lint.contains("go-working-directory")
            && lint.contains("still held to that package"),
        "{lint}"
    );
    assert!(!lint.contains("tmpwd_test.go"), "{lint}");
}

#[test]
fn imported_helper_location_and_init_chdir_are_assumed_until_strict() {
    let helper_test = "services/billing/based/deep/deep_test.go";
    let init_test = "services/billing/inited/deep/deep_test.go";

    let r = climb_fixture_with(&[
        (
            "services/billing/testutil/testutil.go",
            r#"package testutil

import (
	"path/filepath"
	"runtime"
)

func Root() string {
	_, file, _, _ := runtime.Caller(0)
	return filepath.Join(filepath.Dir(file), "..")
}
"#,
        ),
        (
            helper_test,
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
        (
            "services/billing/testinit/init.go",
            r#"package testinit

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
            init_test,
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
    ]);

    let strict = r.affected("shared/defaults.json", true);
    assert_selects(&strict, &[helper_test, init_test], &[]);

    let selected = r.affected("shared/defaults.json", false);
    assert_selects(&selected, &[], &[helper_test, init_test]);

    for test in [helper_test, init_test] {
        let text = r.explain("shared/defaults.json", test);
        assert!(
            text.contains("a directory another package finds from its own location")
                && text.contains("os.Chdir in the init of an imported package"),
            "{test}: {text}"
        );
    }
}

#[cfg(unix)]
#[test]
fn climbing_strings_follow_linked_directories_and_places() {
    let linked = "services/billing/linked/linked_test.go";
    let placed = "services/billing/placed/placed_test.go";
    let r = climb_fixture_with(&[
        ("vendor/shared/x.json", "{}\n"),
        (
            linked,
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
        ),
        (
            placed,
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
        ),
    ]);
    std::os::unix::fs::symlink(
        "../../../shared",
        r.root.join("services/billing/linked/data"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        "../../vendor/shared",
        r.root.join("services/billing/shared"),
    )
    .unwrap();

    let strict = r.affected("shared/defaults.json", true);
    assert_selects(&strict, &[linked], &[]);
    let selected = r.affected("shared/defaults.json", false);
    assert_selects(&selected, &[linked], &[]);

    let strict = r.affected("vendor/shared/x.json", true);
    assert_selects(&strict, &[placed], &[]);
    let selected = r.affected("vendor/shared/x.json", false);
    assert_selects(&selected, &[placed], &[]);
}
