//! Graph mode on the fixture through the library API:
//! per-reference observations (probes, directory memberships, reads) and opaque
//! module identities.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use turborepo_trace_core::{AnalyzeInput, Observations, RefKind, Tracer, fs::normalize};
use turborepo_trace_lang_go::{GoLanguage, GoOptions, GoRoot, identity};

fn basic() -> PathBuf {
    normalize(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../turborepo-trace-testkit/fixtures/go/basic"),
    )
}

fn tracer(root: &Path) -> Tracer {
    Tracer::builder()
        .base(root)
        .cwd(root)
        .target("linux/amd64")
        .record(true)
        .language(GoLanguage::new(GoOptions {
            modcache: Some(root.join("modcache")),
            goroot: GoRoot::None,
            cgo: Some(true),
            workspace: Some(true),
            ..GoOptions::default()
        }))
        .build()
        .unwrap()
}

/// Observations of every reference whose edges include one of `kind`, merged.
fn observed(fa: &turborepo_trace_core::FileAnalysis, spec: &str) -> Observations {
    let mut o = Observations::default();
    for g in &fa.groups {
        if fa.edges[g.edges.clone()]
            .iter()
            .any(|e| &*e.edge.spec == spec)
        {
            o.extend(g.observations.clone());
        }
    }
    o
}

#[test]
fn records_probes_memberships_and_identities() {
    let root = basic();
    let t = tracer(&root);
    let out = t.analyze(vec![AnalyzeInput {
        path: root.join("main.go"),
        cached: None,
    }]);
    let fa = &out[0];

    // The import of a first-party package: its directory is a membership, and the
    // module lookup probed for go.mod files below the module root.
    let util = observed(fa, "example.com/basic/internal/util");
    assert!(
        util.listings
            .contains(&(root.join("internal/util"), "*".to_string())),
        "{util:?}"
    );
    assert!(util.reads.contains(&root.join("go.mod")), "{util:?}");
    // Files excluded by a build constraint are read inputs (their constraint may
    // change).
    assert!(util.reads.contains(&root.join("internal/util/tagged.go")));
    assert!(util.reads.contains(&root.join("internal/util/ignored.go")));

    // A module cache package: probes for the vendor directory (not vendored) and
    // the package's directory membership.
    let dep = observed(fa, "github.com/Upper/dep/sub");
    assert!(
        dep.missing.contains(&root.join("vendor/modules.txt")),
        "{dep:?}"
    );
    let sub_dir = root.join("modcache/github.com/!upper/dep@v1.2.0/sub");
    assert!(dep.listings.contains(&(sub_dir.clone(), "*".to_string())));

    // Embed patterns are memberships relative to the package directory, matched
    // directories are `**` memberships.
    let tmpl = observed(fa, "tmpl");
    assert!(tmpl.listings.contains(&(root.clone(), "tmpl".to_string())));
    assert!(
        tmpl.listings
            .contains(&(root.join("tmpl"), "**".to_string()))
    );
    let missing = observed(fa, "missing/*.txt");
    assert!(
        missing
            .listings
            .contains(&(root.clone(), "missing/*.txt".to_string()))
    );

    // The same observations are reported again by a second file using the memoized
    // steps.
    let out2 = t.analyze(vec![AnalyzeInput {
        path: root.join("version.go"),
        cached: None,
    }]);
    let pkg = &out2[0].groups.last().unwrap().observations;
    assert!(
        pkg.listings.contains(&(root.clone(), "*".to_string())),
        "{pkg:?}"
    );

    // Opaque identity of the module cache target, with its go.sum hash.
    let sums = identity::load_sums(t.fs(), &root);
    let sub = fa
        .edges
        .iter()
        .find(|e| &*e.edge.spec == "github.com/Upper/dep/sub" && e.edge.kind == RefKind::Import)
        .unwrap();
    let file = t.path_of(sub.succ[0]);
    // The fixture's module cache is not below `pkg/mod`, so name it.
    assert!(identity::module_identity(t.fs(), &file, Some(&sums)).is_none());
    let mc = root.join("modcache");
    let id = identity::module_identity_in(t.fs(), &file, Some(&mc), Some(&sums)).unwrap();
    assert_eq!(id.key(), "github.com/Upper/dep@v1.2.0");
    assert_eq!(id.root, mc.join("github.com/!upper/dep@v1.2.0"));
    assert_eq!(
        id.sum.as_deref(),
        Some("h1:UPPERDEPZIPHASH0000000000000000000000000000=")
    );
    // First-party files have no module identity.
    assert!(identity::module_identity(t.fs(), &root.join("main.go"), Some(&sums)).is_none());
}

#[test]
fn vendored_identity_from_trace() {
    let root = normalize(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../turborepo-trace-testkit/fixtures/go/vendored"),
    );
    let t = tracer(&root);
    let trace = t.trace(&[root.join("main.go")]).unwrap();
    let pkg = root.join("vendor/github.com/v/dep/pkg/pkg.go");
    assert!(trace.files().any(|f| f == pkg));
    let sums = identity::load_sums(t.fs(), &root);
    let id = identity::module_identity(t.fs(), &pkg, Some(&sums)).unwrap();
    assert_eq!(id.key(), "github.com/v/dep@v1.0.0");
    assert_eq!(
        id.sum.as_deref(),
        Some("h1:VENDORDEPHASH000000000000000000000000000000=")
    );
    assert!(trace.files().any(|f| f == root.join("vendor/modules.txt")));
}

#[test]
fn byte_escaped_utf8_asset_outside_testdata_is_selected() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    std::fs::create_dir_all(root.join("assets")).unwrap();
    let asset = root.join("assets").join("é.txt");
    std::fs::write(&asset, "x").unwrap();
    std::fs::write(root.join("go.mod"), "module example.com/app\n\ngo 1.22\n").unwrap();
    std::fs::write(
        root.join("app_test.go"),
        "package app\nimport \"os\"\nfunc TestA(t *testing.T) \
         {\n\tos.ReadFile(\"assets/\\xc3\\xa9.txt\")\n\tos.ReadFile(\"assets/\\303\\251.txt\")\n}\\
         \
         n",
    )
    .unwrap();
    let trace = tracer(root).trace(&[root.join("app_test.go")]).unwrap();
    assert!(
        trace.files().any(|f| f == asset),
        "hex and octal escapes must name assets/é.txt, not a different path: {:?}",
        trace.files().collect::<Vec<_>>()
    );
}

#[test]
fn workspace_wildcard_target_is_in_the_test_closure() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::create_dir_all(root.join("forks/x")).unwrap();
    std::fs::create_dir_all(root.join("other")).unwrap();
    std::fs::write(
        root.join("go.work"),
        "go 1.22\n\nuse ./app\n\nreplace example.com/x => ./forks/x\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/go.mod"),
        "module example.com/app\n\ngo 1.22\n\nrequire example.com/x v1.0.0\n\nreplace \
         example.com/x v1.0.0 => ../other\n",
    )
    .unwrap();
    std::fs::write(root.join("forks/x/go.mod"), "module example.com/x\n").unwrap();
    std::fs::write(root.join("forks/x/x.go"), "package x\n").unwrap();
    std::fs::write(root.join("other/x.go"), "package x\n").unwrap();
    std::fs::write(
        root.join("app/app_test.go"),
        "package app\nimport \"example.com/x\"\nfunc TestA(t *testing.T) {\n\t_ = x.V\n}\n",
    )
    .unwrap();
    let trace = tracer(root).trace(&[root.join("app/app_test.go")]).unwrap();
    let files: Vec<_> = trace.files().map(|p| p.to_path_buf()).collect();
    assert!(
        files.iter().any(|f| f == &root.join("forks/x/x.go")),
        "workspace target must be selected, got {files:?}"
    );
    assert!(
        files.iter().all(|f| f != &root.join("other/x.go")),
        "module exact replace must not hide the workspace target: {files:?}"
    );
}

#[test]
fn package_members_are_listed_on_the_hub_only() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    std::fs::write(root.join("go.mod"), "module example.com/p\n\ngo 1.22\n").unwrap();
    for name in ["a.go", "b.go", "c.go"] {
        std::fs::write(root.join(name), "package p\n").unwrap();
    }
    for i in 0..64 {
        std::fs::write(root.join(format!("extra{i}.go")), "package p\n").unwrap();
    }
    let tr = tracer(root);
    let out = tr.analyze(vec![
        AnalyzeInput {
            path: root.join("a.go"),
            cached: None,
        },
        AnalyzeInput {
            path: root.join("b.go"),
            cached: None,
        },
        AnalyzeInput {
            path: root.join("c.go"),
            cached: None,
        },
    ]);
    let package_succs = |fa: &turborepo_trace_core::FileAnalysis| -> usize {
        fa.edges
            .iter()
            .filter(|e| e.edge.kind == RefKind::Package && e.edge.spec.as_ref() == "package")
            .map(|e| e.succ.len())
            .sum()
    };
    // a.go is the hub: it lists the other 66 files. b.go and c.go point at the
    // hub.
    assert!(package_succs(&out[0]) == 66, "{:?}", out[0].edges);
    assert_eq!(package_succs(&out[1]), 1, "{:?}", out[1].edges);
    assert_eq!(package_succs(&out[2]), 1, "{:?}", out[2].edges);
}
