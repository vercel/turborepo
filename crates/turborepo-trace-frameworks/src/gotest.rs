//! The `go test` adapter.
//!
//! A project per module (`go.mod`). `go test` compiles a test file together
//! with its whole package directory, so a test's inputs are:
//!
//! | Input | Shape |
//! |---|---|
//! | every file of the package directory: the package's `.go` files, the `_test.go` files of the package and of its external `_test` package, cgo/assembly/object files | entries (traced as Go entries, so their imports are followed), plus a `(pkg dir, "*")` membership: an added or deleted file changes the package |
//! | `testdata/**` (`go test` runs in the package directory, and `testdata` is the convention for test fixtures) | entries for the files (contents) plus a `(pkg dir/testdata, "**")` membership; a probe when `testdata` is missing |
//! | imports of every `_test.go` file of the directory | module-request entries resolved from the package directory (the Go resolver maps them to package files) |
//! | `go.mod`, `go.sum`, the governing `go.work`/`go.work.sum`, `vendor/modules.txt` | project config files |
//!
//! Files are selected for every target (`lang-go` with `all_targets`): CI may
//! run the same test on several platforms, so a change to `x_windows.go`
//! affects the test everywhere it could build. Discovery is `*_test.go` below
//! the module root, skipping `testdata`, `vendor`, directories starting with
//! `.` or `_`, and nested modules (as `./...` does).
//!
//! Roles: package files are [`InputRole::CompiledWithTest`], `testdata` files
//! [`InputRole::TestData`], imports of the test files
//! [`InputRole::ImportedByTest`]. The module is the project's and every test's
//! [`crate::PackageRef`] (`go`, module path).

use std::path::{Path, PathBuf};

use turborepo_trace_core::{Fsx, Platform, UncertaintyKind, fsx};
use turborepo_trace_lang_go::{
    BuildContext, header::scan_go_header, modules::is_bundled_std, package::package_files,
};

use crate::{
    Framework, ModuleResolver,
    inputs::{
        FrameworkInputs, FrameworkUncertainty, GlobalInputs, InputRef, InputRole, MembershipSpec,
        PackageRef, Project, ResolutionOverrides, SnapshotPolicy, Target, TestDiscovery,
        TestInputs, TestPattern,
    },
};

/// The `go test` adapter.
#[derive(Copy, Clone, Debug, Default)]
pub struct GoTest;

const CONFIG_NAMES: &[&str] = &["go.mod"];

/// Maximum number of `testdata` files listed as entries; above it the
/// membership alone stands for them and an uncertainty is reported.
const MAX_TESTDATA: usize = 10_000;

/// Whether a directory is skipped by `./...` patterns.
fn skipped_dir(name: &str) -> bool {
    name == "testdata" || name == "vendor" || name.starts_with('.') || name.starts_with('_')
}

fn module_path(fs: &Fsx, go_mod: &Path) -> Option<String> {
    let src = fs.read_to_string(go_mod).ok()?;
    turborepo_trace_lockfile::gosum::parse_go_mod(&src)
        .ok()?
        .module
}

/// The `go.work` above `dir` (nearest), if any.
fn go_work_above(fs: &Fsx, dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .map(|d| d.join("go.work"))
        .find(|w| fs.is_file(w))
}

/// The most nested-module directories collected for one module. Past it the
/// listing is incomplete: excludes are not treated as the full set, and the
/// load reports an uncertainty so selection does not skip the module's tests.
const MAX_NESTED_MODULES: usize = 8_192;

/// Directories of nested modules below `root` (not `root` itself), for
/// discovery excludes: the ones `./...` would reach (not below a skipped
/// directory), outermost only. The second value is set when the walk hit
/// [`MAX_NESTED_MODULES`] and stopped collecting.
///
/// The `go.mod` files below the root say which they are, and the walk asks for
/// those alone ([`fsx::walk_files_matching`]): a caller that keeps the result
/// (the load of the module, for every Go file below it) depends on that
/// listing, not on the entries of every directory of the module.
///
/// Outermost directories are the ones no earlier path in sorted order prefixes.
/// After sorting, the last kept path is the only one that can still prefix the
/// next, so nested paths drop in one pass and sibling modules stay.
fn nested_modules(fs: &Fsx, root: &Path) -> (Vec<PathBuf>, bool) {
    nested_modules_limited(fs, root, MAX_NESTED_MODULES)
}

fn nested_modules_limited(fs: &Fsx, root: &Path, limit: usize) -> (Vec<PathBuf>, bool) {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut truncated = false;
    fs.walk_files_matching(root, "**/go.mod", &mut |p| {
        if truncated {
            return;
        }
        if dirs.len() >= limit {
            truncated = true;
            return;
        }
        let Some(dir) = p.parent().filter(|d| *d != root) else {
            return;
        };
        let skipped = dir.strip_prefix(root).is_ok_and(|rel| {
            rel.components()
                .any(|c| skipped_dir(&c.as_os_str().to_string_lossy()))
        });
        if !skipped {
            dirs.push(dir.to_path_buf());
        }
    });
    (outermost_dirs(dirs), truncated)
}

/// The outermost directories of `dirs`: a path nested under an earlier one is
/// dropped. `dirs` need not be sorted.
fn outermost_dirs(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dirs.sort();
    dirs.dedup();
    let mut kept: Vec<PathBuf> = Vec::new();
    for d in dirs {
        // Do not pop a sibling. `/mod/a` is outermost even when `/mod/c` follows.
        if kept.last().is_some_and(|top| d.starts_with(top)) {
            continue;
        }
        kept.push(d);
    }
    kept
}

/// Walks directories below `root` as `./...` does; `f` returns whether to
/// descend.
fn walk_go_dirs(fs: &Fsx, root: &Path, f: &mut dyn FnMut(&Path) -> bool) {
    fn go(fs: &Fsx, dir: &Path, depth: usize, f: &mut dyn FnMut(&Path) -> bool) {
        if depth > 64 || !f(dir) {
            return;
        }
        let Some(entries) = fs.read_dir(dir) else {
            return;
        };
        for d in entries.into_iter().filter(|(_, d)| *d).map(|(p, _)| p) {
            let name = d.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !skipped_dir(name) && !fsx::skip_dir(name) {
                go(fs, &d, depth + 1, f);
            }
        }
    }
    go(fs, root, 0, f);
}

/// Collects `testdata` entries up to [`MAX_TESTDATA`] and counts the overflow.
/// Once the entry cap is reached the deduplication set is no longer grown: no
/// further path can become an entry, so retaining it would only copy a large
/// fixture tree's path set.
struct TestdataEntries<'a> {
    out: &'a mut Vec<InputRef>,
    seen: std::collections::HashSet<PathBuf>,
    count: usize,
    truncated: bool,
}

impl TestdataEntries<'_> {
    fn new(out: &mut Vec<InputRef>) -> TestdataEntries<'_> {
        TestdataEntries {
            out,
            seen: std::collections::HashSet::new(),
            count: 0,
            truncated: false,
        }
    }

    fn visit(&mut self, p: &Path) {
        if self.count < MAX_TESTDATA {
            if !self.seen.insert(p.to_path_buf()) {
                return;
            }
            self.out.push(InputRef {
                role: InputRole::TestData,
                target: Target::Path(p.to_path_buf()),
            });
        } else if self.seen.contains(p) {
            return;
        } else {
            self.truncated = true;
        }
        self.count += 1;
    }
}

impl GoTest {
    /// The build context tests are selected for: the host, every target
    /// included.
    fn build_context() -> BuildContext {
        let mut cx = BuildContext::new(Platform::host());
        cx.all_targets = true;
        cx
    }
}

impl Framework for GoTest {
    fn id(&self) -> &'static str {
        "gotest"
    }

    /// `go test` runs the tests of a package in the package's directory.
    fn test_cwds(&self, _project: &Project, test: &Path) -> Vec<PathBuf> {
        test.parent().map(Path::to_path_buf).into_iter().collect()
    }

    fn config_file_names(&self) -> &'static [&'static str] {
        CONFIG_NAMES
    }

    fn is_config_file(&self, path: &Path, _fs: &Fsx) -> bool {
        path.file_name().is_some_and(|n| n == "go.mod")
    }

    fn discover(&self, root: &Path, fs: &Fsx) -> Vec<PathBuf> {
        let mut out = Vec::new();
        walk_go_dirs(fs, root, &mut |d| {
            let m = d.join("go.mod");
            if fs.is_file(&m) {
                out.push(m);
            }
            true
        });
        out
    }

    fn config_for(&self, test: &Path, fs: &Fsx) -> Option<PathBuf> {
        test.parent()?
            .ancestors()
            .map(|d| d.join("go.mod"))
            .find(|m| fs.is_file(m))
    }

    fn load(&self, config: &Path, fs: &Fsx) -> FrameworkInputs {
        let root = config.parent().unwrap_or(Path::new("/")).to_path_buf();
        let mut uncertainties = Vec::new();
        let module = module_path(fs, config);
        let package = module.as_ref().map(|m| PackageRef {
            ecosystem: "go",
            name: m.clone(),
            version: None,
            root: root.clone(),
        });
        let name = module.unwrap_or_else(|| {
            uncertainties.push(FrameworkUncertainty {
                kind: UncertaintyKind::ParseIncomplete,
                file: config.to_path_buf(),
                line: 0,
                field: Some("module".into()),
                detail: "go.mod has no readable module path".into(),
            });
            root.display().to_string()
        });
        let mut config_files = vec![config.to_path_buf()];
        let mut probes = Vec::new();
        let sum = root.join("go.sum");
        if fs.is_file(&sum) {
            config_files.push(sum);
        } else {
            probes.push(sum);
        }
        if let Some(w) = go_work_above(fs, &root) {
            let ws = w.with_file_name("go.work.sum");
            if fs.is_file(&ws) {
                config_files.push(ws);
            }
            config_files.push(w);
        }
        let modules_txt = root.join("vendor/modules.txt");
        if fs.is_file(&modules_txt) {
            config_files.push(modules_txt);
        }
        let mut exclude = vec![
            TestPattern::Glob("**/testdata/**".into()),
            TestPattern::Glob("vendor/**".into()),
            TestPattern::Glob("**/.*/**".into()),
            TestPattern::Glob("**/_*/**".into()),
        ];
        let (nested, nested_truncated) = nested_modules(fs, &root);
        if nested_truncated {
            uncertainties.push(FrameworkUncertainty {
                kind: UncertaintyKind::PatternTooBroad,
                file: config.to_path_buf(),
                line: 0,
                field: Some("nested modules".into()),
                detail: format!(
                    "more than {MAX_NESTED_MODULES} nested modules under {}; discovery excludes \
                     are incomplete, so this module's tests are not skipped",
                    root.display()
                ),
            });
        }
        for n in nested {
            if let Ok(rel) = n.strip_prefix(&root) {
                exclude.push(TestPattern::Glob(format!("{}/**", rel.display())));
            }
        }
        let project = Project {
            name,
            config_file: Some(config.to_path_buf()),
            root_dir: root.clone(),
            global: GlobalInputs {
                config_files,
                probes,
                package,
                ..GlobalInputs::default()
            },
            resolution: ResolutionOverrides::default(),
            discovery: TestDiscovery {
                roots: vec![root.clone()],
                include: vec![TestPattern::Glob("**/*_test.go".into())],
                exclude,
                glob_base: Some(root),
                extensions: vec!["go".into()],
                absolute: false,
                choice: None,
                spec: None,
            },
            snapshots: SnapshotPolicy::Default,
            uncertainties: Vec::new(),
            ..Project::default()
        };
        FrameworkInputs {
            framework: "gotest",
            config_file: Some(config.to_path_buf()),
            projects: vec![project],
            uncertainties,
        }
    }

    fn test_inputs(
        &self,
        project: &Project,
        test: &Path,
        src: &[u8],
        _resolver: &dyn ModuleResolver,
        fs: &Fsx,
    ) -> TestInputs {
        let mut out = TestInputs {
            test: test.to_path_buf(),
            package: project.global.package.clone(),
            ..TestInputs::default()
        };
        let Some(dir) = test.parent() else {
            return out;
        };
        // (The scanner asks the cache itself.)
        let pf = fs.direct(|cache| package_files(cache, dir, &Self::build_context()));
        // The whole package directory, every target.
        let mut files: Vec<&PathBuf> = pf
            .go
            .iter()
            .chain(&pf.tests)
            .chain(&pf.other)
            .chain(pf.conditional.iter().map(|c| &c.path))
            .filter(|p| p.as_path() != test)
            .collect();
        files.sort();
        files.dedup();
        out.entries.extend(files.into_iter().map(|p| InputRef {
            role: InputRole::CompiledWithTest,
            target: Target::Path(p.clone()),
        }));
        out.memberships.push(MembershipSpec {
            dir: dir.to_path_buf(),
            pattern: "*".into(),
            reason: "go test compiles every file of the package directory".into(),
        });
        // testdata/**.
        let td = dir.join("testdata");
        if fs.is_dir(&td) {
            let (n, truncated) = {
                let mut entries = TestdataEntries::new(&mut out.entries);
                if !fs.walk_files(&td, &mut |p| entries.visit(p)) {
                    entries.truncated = true;
                    // Once the entry cap is reached, a retry cannot add entries
                    // and would only recount paths the first pass retained.
                    if entries.count < MAX_TESTDATA {
                        fs.walk_real_files(&td, &mut |p| entries.visit(p));
                    }
                }
                (entries.count, entries.truncated)
            };
            if truncated {
                out.uncertainties.push(FrameworkUncertainty {
                    kind: UncertaintyKind::PatternTooBroad,
                    file: test.to_path_buf(),
                    line: 0,
                    field: None,
                    detail: format!(
                        "{} has {n} files; the first {MAX_TESTDATA} are entries, the membership \
                         covers the rest",
                        td.display()
                    ),
                });
            }
            out.memberships.push(MembershipSpec {
                dir: td,
                pattern: "**".into(),
                reason: "go test fixtures (testdata)".into(),
            });
        } else {
            out.probes.push(td);
        }
        // Imports of every test file of the directory (the given source for the test
        // itself, which may be unsaved or not yet on disk).
        let mut imports: Vec<String> = pf.test_imports.clone();
        imports.extend(scan_go_header(src).imports);
        for c in pf.conditional.iter().filter(|c| {
            c.path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with("_test.go"))
        }) {
            if let Some(h) = turborepo_trace_lang_go::package::read_go_header(&c.path) {
                imports.extend(h.imports);
            }
        }
        imports.sort();
        imports.dedup();
        for imp in imports {
            if imp == "C" || is_bundled_std(&imp) {
                continue;
            }
            out.entries.push(InputRef {
                role: InputRole::ImportedByTest,
                target: Target::Module {
                    request: imp,
                    from_dir: dir.to_path_buf(),
                },
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SimpleResolver;

    fn fs() -> Fsx {
        Fsx::new(std::sync::Arc::new(turborepo_trace_core::DirCache::new()))
    }

    fn fixture() -> PathBuf {
        fsx::normalize(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../turborepo-trace-testkit/fixtures/go/basic"),
        )
    }

    #[test]
    fn project_and_discovery() {
        let root = fixture();
        let found = GoTest.discover(&root, &fs());
        assert!(found.contains(&root.join("go.mod")));
        assert!(found.contains(&root.join("lib/go.mod")));
        let inputs = GoTest.load(&root.join("go.mod"), &fs());
        let p = &inputs.projects[0];
        assert_eq!(p.name, "example.com/basic");
        assert!(p.global.config_files.contains(&root.join("go.sum")));
        let tests = p.discovery.enumerate(&fs());
        let rel: Vec<_> = tests
            .iter()
            .map(|t| {
                t.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        // Nested modules (lib/, the fake module cache) and testdata are not this
        // project's.
        assert_eq!(
            rel,
            [
                "internal/util/export_test.go",
                "internal/util/util_test.go",
                "main_test.go"
            ]
        );
        assert_eq!(
            GoTest.config_for(&root.join("internal/util/util_test.go"), &fs()),
            Some(root.join("go.mod"))
        );
    }

    #[test]
    fn test_inputs_cover_package_testdata_and_imports() {
        let root = fixture();
        let inputs = GoTest.load(&root.join("go.mod"), &fs());
        let test = root.join("internal/util/util_test.go");
        let src = fs().read(&test).unwrap();
        let ti = GoTest.test_inputs(
            &inputs.projects[0],
            &test,
            &src,
            &SimpleResolver::default(),
            &fs(),
        );
        let paths: Vec<String> = ti
            .entries
            .iter()
            .filter_map(|e| match &e.target {
                Target::Path(p) => Some(p.strip_prefix(&root).unwrap().display().to_string()),
                Target::Module { .. } => None,
            })
            .collect();
        assert_eq!(
            paths,
            [
                "internal/util/asm_amd64.s",
                "internal/util/asm_arm64.s",
                "internal/util/export_test.go",
                "internal/util/ignored.go",
                "internal/util/tagged.go",
                "internal/util/util.go",
                "internal/util/util_darwin_arm64.go",
                "internal/util/util_linux.go",
                "internal/util/util_windows.go",
                "internal/util/testdata/golden.txt",
            ]
        );
        let modules: Vec<&str> = ti
            .entries
            .iter()
            .filter_map(|e| match &e.target {
                Target::Module { request, .. } => Some(request.as_str()),
                Target::Path(_) => None,
            })
            .collect();
        assert_eq!(modules, ["example.com/basic/internal/util"]);
        let m: Vec<_> = ti
            .memberships
            .iter()
            .map(|m| {
                (
                    m.dir.strip_prefix(&root).unwrap().display().to_string(),
                    m.pattern.as_str(),
                )
            })
            .collect();
        assert_eq!(
            m,
            [
                ("internal/util".to_string(), "*"),
                ("internal/util/testdata".to_string(), "**")
            ]
        );
        assert!(ti.probes.is_empty());
        // A package without testdata probes for it.
        let main_test = root.join("main_test.go");
        let ti = GoTest.test_inputs(
            &inputs.projects[0],
            &main_test,
            &fs().read(&main_test).unwrap(),
            &SimpleResolver::default(),
            &fs(),
        );
        assert_eq!(ti.probes, [root.join("testdata")]);
    }

    #[test]
    fn testdata_entries_bound_dedup_after_the_cap() {
        let mut out = Vec::new();
        let mut entries = TestdataEntries::new(&mut out);
        // Duplicates under the cap are not listed twice.
        entries.visit(Path::new("/t/duplicate"));
        entries.visit(Path::new("/t/duplicate"));
        assert_eq!(entries.out.len(), 1);
        assert_eq!(entries.count, 1);
        for i in 1..MAX_TESTDATA {
            entries.visit(Path::new(&format!("/t/f{i}")));
        }
        assert_eq!(entries.out.len(), MAX_TESTDATA);
        assert_eq!(entries.seen.len(), MAX_TESTDATA);
        assert!(!entries.truncated);
        for i in 0..10 {
            entries.visit(Path::new(&format!("/t/overflow{i}")));
        }
        assert_eq!(entries.out.len(), MAX_TESTDATA);
        assert!(entries.truncated);
        assert_eq!(entries.seen.len(), MAX_TESTDATA);
        assert_eq!(entries.count, MAX_TESTDATA + 10);
        // A retained path visited again after the cap is not counted twice.
        entries.visit(Path::new("/t/f1"));
        assert_eq!(entries.count, MAX_TESTDATA + 10);
    }

    #[test]
    fn test_inputs_does_not_recount_retained_testdata_on_retry() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        std::fs::write(root.join("go.mod"), "module example.com/large\n\ngo 1.22\n").unwrap();
        let test = root.join("main_test.go");
        std::fs::write(&test, "package main\n").unwrap();
        let td = root.join("testdata");
        std::fs::create_dir_all(&td).unwrap();
        for i in 0..=MAX_TESTDATA {
            std::fs::write(td.join(format!("f{i}")), []).unwrap();
        }
        // An empty chain past MAX_DEPTH makes the bounded walk incomplete,
        // which triggers the real-tree retry.
        let mut deep = td.join("deep");
        for _ in 0..65 {
            deep = deep.join("deep");
        }
        std::fs::create_dir_all(&deep).unwrap();

        let inputs = GoTest.load(&root.join("go.mod"), &fs());
        let src = fs().read(&test).unwrap();
        let ti = GoTest.test_inputs(
            &inputs.projects[0],
            &test,
            &src,
            &SimpleResolver::default(),
            &fs(),
        );
        let testdata = ti
            .entries
            .iter()
            .filter(|e| e.role == InputRole::TestData)
            .count();
        assert_eq!(testdata, MAX_TESTDATA);
        let detail = ti
            .uncertainties
            .iter()
            .find(|u| u.kind == UncertaintyKind::PatternTooBroad)
            .map(|u| u.detail.as_str())
            .unwrap();
        assert!(
            detail.contains(&format!("{} files", MAX_TESTDATA + 1)),
            "{detail}"
        );
        assert!(
            !detail.contains(&format!("{} files", 2 * MAX_TESTDATA + 2)),
            "{detail}"
        );
    }

    #[test]
    fn registered() {
        assert!(crate::framework("gotest").is_some());
    }

    #[test]
    fn nested_module_excludes_keep_outermost_only() {
        let root = PathBuf::from("/mod");
        let dirs = outermost_dirs(vec![
            root.join("a"),
            root.join("a/b"),
            root.join("c"),
            root.join("c/d/e"),
            root.join("a"),
        ]);
        assert_eq!(dirs, [root.join("a"), root.join("c")]);
    }

    #[test]
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    fn nested_module_budget_is_an_uncertainty() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        std::fs::write(root.join("go.mod"), "module example.com/root\n").unwrap();
        for i in 0..3 {
            let dir = root.join(format!("m{i}"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("go.mod"), format!("module example.com/m{i}\n")).unwrap();
        }
        let inputs = GoTest.load(&root.join("go.mod"), &fs());
        assert!(
            inputs.uncertainties.is_empty(),
            "{:?}",
            inputs.uncertainties
        );
        let excludes: Vec<&str> = inputs.projects[0]
            .discovery
            .exclude
            .iter()
            .filter_map(|p| match p {
                TestPattern::Glob(g) => Some(g.as_str()),
                TestPattern::Regex(_) => None,
            })
            .collect();
        assert!(
            excludes.iter().any(|g| g.starts_with("m0/")),
            "{excludes:?}"
        );
        assert!(
            excludes.iter().any(|g| g.starts_with("m1/")),
            "{excludes:?}"
        );
        assert!(
            excludes.iter().any(|g| g.starts_with("m2/")),
            "{excludes:?}"
        );
        let (kept, truncated) = nested_modules_limited(&fs(), root, 1);
        assert!(truncated);
        assert!(kept.len() <= 1, "{kept:?}");
    }
}
