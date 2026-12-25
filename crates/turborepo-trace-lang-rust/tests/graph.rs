//! Graph mode: per-file analysis with recorded probes,
//! memberships and config reads, as the store and `affected` consume them.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use turborepo_trace_core::{AnalyzeInput, Observations, RefKind, Target, Tracer, UncertaintyKind};
use turborepo_trace_lang_rust::RustLanguage;

fn basic() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/rust/basic")
        .canonicalize()
        .unwrap()
}

/// Per analyzed file: its relative path, all observations, and `(kind, target)`
/// edges.
type FileObs = (String, Observations, Vec<(RefKind, String)>);

fn observations(rels: &[&str]) -> Vec<FileObs> {
    let root = basic();
    let tracer = Tracer::builder()
        .base(&root)
        .cwd(&root)
        .target("x86_64-unknown-linux-gnu")
        .record(true)
        .threads(1)
        .language(RustLanguage::new())
        .build()
        .unwrap();
    let inputs = rels
        .iter()
        .map(|r| AnalyzeInput {
            path: root.join(r),
            cached: None,
        })
        .collect();
    tracer
        .analyze(inputs)
        .into_iter()
        .map(|a| {
            let mut obs = Observations::default();
            for g in &a.groups {
                obs.extend(g.observations.clone());
            }
            let edges = a
                .edges
                .iter()
                .flat_map(|e| {
                    e.succ.iter().map(|s| {
                        let p = tracer.path_of(*s);
                        (
                            e.edge.kind,
                            p.strip_prefix(&root)
                                .map(|r| r.display().to_string())
                                .unwrap_or_default(),
                        )
                    })
                })
                .collect();
            (
                a.path.strip_prefix(&root).unwrap().display().to_string(),
                obs,
                edges,
            )
        })
        .collect()
}

#[test]
fn escaped_module_path_is_the_file_affected_tests_walk() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(root.join("decoy.rs"), "pub fn decoy() {}\n").unwrap();
    std::fs::write(
        root.join("hidden.rs"),
        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn hidden() {}\n}\n",
    )
    .unwrap();
    let lib = root.join("lib.rs");
    std::fs::write(&lib, r#"#[path = "hid\u{6_4}en.rs"] mod decoy;"#).unwrap();
    let tracer = Tracer::builder()
        .base(&root)
        .cwd(&root)
        .confined(true)
        .record(true)
        .language(RustLanguage::new())
        .build()
        .unwrap();
    let files = tracer.analyze(vec![AnalyzeInput {
        path: lib,
        cached: None,
    }]);
    let mods: Vec<_> = files[0]
        .edges
        .iter()
        .filter(|e| e.edge.kind == RefKind::Mod)
        .flat_map(|e| &e.succ)
        .map(|id| tracer.path_of(*id).to_path_buf())
        .collect();
    assert_eq!(mods, [root.join("hidden.rs")]);
    assert!(!mods.contains(&root.join("decoy.rs")));

    std::fs::write(root.join("lib.rs"), r#"#[path = "\u{110000}"] mod decoy;"#).unwrap();
    let tracer = Tracer::builder()
        .base(&root)
        .cwd(&root)
        .confined(true)
        .record(true)
        .language(RustLanguage::new())
        .build()
        .unwrap();
    let files = tracer.analyze(vec![AnalyzeInput {
        path: root.join("lib.rs"),
        cached: None,
    }]);
    let mod_edges: Vec<_> = files[0]
        .edges
        .iter()
        .filter(|e| e.edge.kind == RefKind::Mod)
        .collect();
    assert!(mod_edges.iter().all(|e| e.succ.is_empty()), "{mod_edges:?}");
    assert!(mod_edges.iter().any(|e| {
        e.edge.to == Target::Unresolved
            && e.edge
                .uncertainty
                .as_ref()
                .is_some_and(|u| u.kind == UncertaintyKind::ParseIncomplete)
    }));
    assert!(files[0].edges.iter().all(|e| {
        e.succ
            .iter()
            .all(|id| tracer.path_of(*id).as_ref() != root.join("decoy.rs"))
    }));
}

#[test]
fn pest_grammar_prefers_the_manifest_directory_then_src() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='parser'\nversion='0.1.0'\n",
    )
    .unwrap();
    let path = root.join("src/lib.rs");
    std::fs::write(
        &path,
        r#"#[derive(Parser)]
#[grammar = "syntax.pest"]
#[grammar_inline = "inline"]
struct Parser;"#,
    )
    .unwrap();
    for expected in ["src/syntax.pest", "syntax.pest"] {
        std::fs::write(root.join(expected), "").unwrap();
        let tracer = Tracer::builder()
            .base(&root)
            .cwd(&root)
            .record(true)
            .language(RustLanguage::new())
            .build()
            .unwrap();
        let files = tracer.analyze(vec![AnalyzeInput {
            path: path.clone(),
            cached: None,
        }]);
        let embeds: Vec<_> = files[0]
            .edges
            .iter()
            .filter(|e| e.edge.kind == RefKind::Embed)
            .flat_map(|edge| &edge.succ)
            .map(|id| tracer.path_of(*id).to_path_buf())
            .collect();
        assert_eq!(embeds, [root.join(expected)]);
    }
}

#[test]
fn confined_module_and_embed_lookups_stay_in_the_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().canonicalize().unwrap();
    let root = parent.join("checkout");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(parent.join("outside.rs"), "").unwrap();
    std::fs::write(parent.join("outside.txt"), "").unwrap();
    std::fs::write(root.join("inside.rs"), "").unwrap();
    let path = root.join("lib.rs");
    std::fs::write(
        &path,
        r#"
        #[path = "inside.rs"] mod inside;
        #[path = "../outside.rs"] mod outside;
        const DATA: &str = include_str!("../outside.txt");
    "#,
    )
    .unwrap();
    let tracer = Tracer::builder()
        .base(&root)
        .cwd(&root)
        .confined(true)
        .record(true)
        .language(RustLanguage::new())
        .build()
        .unwrap();
    let files = tracer.analyze(vec![AnalyzeInput { path, cached: None }]);
    let targets: Vec<_> = files[0]
        .edges
        .iter()
        .flat_map(|edge| &edge.succ)
        .map(|id| tracer.path_of(*id).to_path_buf())
        .collect();
    assert!(targets.contains(&root.join("inside.rs")), "{targets:?}");
    for name in ["outside.rs", "outside.txt"] {
        let outside = parent.join(name);
        assert!(!targets.contains(&outside));
        for group in &files[0].groups {
            assert!(!group.observations.missing.contains(&outside));
            assert!(!group.observations.reads.contains(&outside));
        }
    }
}

#[test]
fn probes_and_config_reads_are_recorded_per_file() {
    let root = basic();
    // Two files of the same package: the second hits the memoized package lookup,
    // which must replay the observations.
    let res = observations(&["app/src/main.rs", "app/src/cli.rs", "app/src/net/mod.rs"]);
    let (_, main, edges) = &res[0];
    // `mod net;`: `net.rs` was probed before `net/mod.rs` was found.
    assert!(
        main.missing.contains(&root.join("app/src/net.rs")),
        "{:?}",
        main.missing
    );
    assert!(edges.contains(&(RefKind::Mod, "app/src/net/mod.rs".into())));
    // Crate-root edges: build script, dependency crates, manifests.
    assert!(edges.contains(&(RefKind::Package, "app/build.rs".into())));
    assert!(edges.contains(&(RefKind::Package, "util/src/lib.rs".into())));
    assert!(edges.contains(&(RefKind::Package, "vendor/regdep/src/lib.rs".into())));
    assert!(edges.contains(&(RefKind::Manifest, "Cargo.lock".into())));
    for (file, obs, edges) in &res {
        assert!(
            obs.reads.contains(&root.join("app/Cargo.toml")),
            "{file}: {:?}",
            obs.reads
        );
        assert!(
            edges.contains(&(RefKind::Manifest, "app/Cargo.toml".into())),
            "{file}"
        );
    }
    // `cli.rs` is not a mod-rs file: `mod args;` probes below `cli/`.
    let (_, cli, edges) = &res[1];
    assert!(edges.contains(&(RefKind::Mod, "app/src/cli/args.rs".into())));
    assert!(!cli.missing.contains(&root.join("app/src/args.rs")));
}

#[test]
fn analysis_is_deterministic_across_runs() {
    let a = observations(&["app/src/main.rs", "util/src/lib.rs"]);
    let b = observations(&["app/src/main.rs", "util/src/lib.rs"]);
    for (x, y) in a.iter().zip(&b) {
        assert_eq!(x.0, y.0);
        assert_eq!(x.2, y.2);
        assert_eq!(x.1.missing, y.1.missing);
    }
}

/// What a crate's file records does not depend on the crate that was analyzed
/// first: the workspace's crate graph (built with recording paused) reads every
/// member, and the target discovery of `util` that it runs first must still be
/// recorded for `util`'s own files.
#[test]
fn observations_do_not_depend_on_the_crate_analyzed_first() {
    let sorted = |o: &Observations| {
        let mut missing: Vec<PathBuf> = o.missing.clone();
        missing.sort();
        missing.dedup();
        let mut listings = o.listings.clone();
        listings.sort();
        listings.dedup();
        (missing, listings)
    };
    let alone = observations(&["util/src/lib.rs"]);
    let after = observations(&["app/src/main.rs", "util/src/lib.rs"]);
    assert_eq!(alone[0].0, "util/src/lib.rs");
    assert_eq!(after[1].0, "util/src/lib.rs");
    let (alone, after) = (sorted(&alone[0].1), sorted(&after[1].1));
    // The target directories of `util` are among them.
    assert!(
        alone.1.iter().any(|(d, _)| d.ends_with("util/tests")),
        "{alone:?}"
    );
    assert_eq!(alone, after);
}
