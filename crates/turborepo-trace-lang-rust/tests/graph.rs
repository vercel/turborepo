#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use turborepo_trace_core::{
    AnalyzeInput, Externals, Observations, RefKind, Target, Tracer, UncertaintyKind,
};
use turborepo_trace_lang_rust::{FeatureSelection, RustLanguage, RustOptions};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/rust")
        .join(rel)
        .canonicalize()
        .unwrap()
}

fn basic() -> PathBuf {
    fixture("basic")
}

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
    let res = observations(&["app/src/main.rs", "app/src/cli.rs", "app/src/net/mod.rs"]);
    let (_, main, _) = &res[0];
    assert!(
        main.missing.contains(&root.join("app/src/net.rs")),
        "{:?}",
        main.missing
    );
    for (file, obs, _) in &res {
        assert!(
            obs.reads.contains(&root.join("app/Cargo.toml")),
            "{file}: {:?}",
            obs.reads
        );
    }
    let (_, cli, _) = &res[1];
    assert!(!cli.missing.contains(&root.join("app/src/args.rs")));
}

#[test]
fn package_boundaries_stop_at_vendored_registry_and_git_crates() {
    let root = basic();
    let tracer = Tracer::builder()
        .base(&root)
        .cwd(&root)
        .target("x86_64-unknown-linux-gnu")
        .externals(Externals::Stop)
        .language(RustLanguage::new())
        .build()
        .unwrap();
    let files = tracer.analyze(vec![AnalyzeInput {
        path: root.join("app/src/main.rs"),
        cached: None,
    }]);
    let mut resolved = BTreeSet::new();
    let mut external = BTreeSet::new();
    for edge in &files[0].edges {
        for id in &edge.succ {
            if let Ok(rel) = tracer.path_of(*id).strip_prefix(&root) {
                resolved.insert(rel.display().to_string());
            }
        }
        if let Target::External(pkg) = &edge.edge.to {
            external.insert(pkg.to_string());
        }
    }
    assert!(resolved.contains("util/src/lib.rs"), "{resolved:?}");
    assert!(
        resolved.iter().all(|path| !path.starts_with("vendor/")),
        "Externals::Stop must not walk vendored crates: {resolved:?}"
    );
    assert_eq!(external, BTreeSet::from(["regdep".to_owned()]));

    let reg = fixture("registry");
    let tracer = Tracer::builder()
        .base(&reg)
        .cwd(&reg)
        .target("x86_64-unknown-linux-gnu")
        .externals(Externals::Stop)
        .language(RustLanguage::with_cargo_home(reg.join("cargo-home")))
        .build()
        .unwrap();
    let files = tracer.analyze(vec![AnalyzeInput {
        path: reg.join("src/cli.rs"),
        cached: None,
    }]);
    let mut reg_resolved = BTreeSet::new();
    let mut reg_external = BTreeSet::new();
    for edge in &files[0].edges {
        for id in &edge.succ {
            if let Ok(rel) = tracer.path_of(*id).strip_prefix(&reg) {
                reg_resolved.insert(rel.display().to_string());
            }
        }
        if let Target::External(pkg) = &edge.edge.to {
            reg_external.insert(pkg.to_string());
        }
    }
    assert!(
        reg_resolved
            .iter()
            .all(|path| !path.starts_with("cargo-home/")),
        "Externals::Stop must not walk cargo-home crates: {reg_resolved:?}"
    );
    assert_eq!(
        reg_external,
        BTreeSet::from(["dep-a".to_owned(), "dep-b".to_owned(), "gitdep".to_owned(),])
    );
}

#[test]
fn cfg_options_switch_platform_modules_embeds_and_dependencies() {
    let basic_root = basic();
    let basic_targets = |target: &str, all_targets: bool| -> BTreeSet<String> {
        let tracer = Tracer::builder()
            .base(&basic_root)
            .cwd(&basic_root)
            .target(target)
            .all_targets(all_targets)
            .language(RustLanguage::new())
            .build()
            .unwrap();
        let files = tracer.analyze(vec![AnalyzeInput {
            path: basic_root.join("app/src/main.rs"),
            cached: None,
        }]);
        files[0]
            .edges
            .iter()
            .filter(|e| e.edge.kind == RefKind::Mod)
            .flat_map(|e| &e.succ)
            .filter_map(|id| {
                tracer
                    .path_of(*id)
                    .strip_prefix(&basic_root)
                    .ok()
                    .map(|p| p.display().to_string())
            })
            .collect()
    };
    let linux_mods = basic_targets("x86_64-unknown-linux-gnu", false);
    assert!(
        linux_mods.contains("app/src/platform/linux.rs"),
        "{linux_mods:?}"
    );
    assert!(!linux_mods.contains("app/src/win.rs"), "{linux_mods:?}");

    let win_mods = basic_targets("x86_64-pc-windows-msvc", false);
    assert!(
        !win_mods.contains("app/src/platform/linux.rs"),
        "{win_mods:?}"
    );
    assert!(win_mods.contains("app/src/win.rs"), "{win_mods:?}");

    let all_mods = basic_targets("x86_64-unknown-linux-gnu", true);
    assert!(
        all_mods.contains("app/src/platform/linux.rs"),
        "{all_mods:?}"
    );
    assert!(all_mods.contains("app/src/win.rs"), "{all_mods:?}");

    let cond_root = fixture("xlang/conditional");
    let cond_reads = |target: &str, all_targets: bool| -> BTreeSet<String> {
        let tracer = Tracer::builder()
            .base(&cond_root)
            .cwd(&cond_root)
            .target(target)
            .all_targets(all_targets)
            .language(RustLanguage::new())
            .build()
            .unwrap();
        let files = tracer.analyze(vec![AnalyzeInput {
            path: cond_root.join("src/main.rs"),
            cached: None,
        }]);
        files[0]
            .edges
            .iter()
            .filter(|e| e.edge.kind == RefKind::FsRead)
            .flat_map(|e| &e.succ)
            .filter_map(|id| {
                tracer
                    .path_of(*id)
                    .strip_prefix(&cond_root)
                    .ok()
                    .map(|p| p.display().to_string())
            })
            .collect()
    };
    assert_eq!(
        cond_reads("x86_64-unknown-linux-gnu", false),
        BTreeSet::from(["conf/linux.conf".to_owned()])
    );
    assert_eq!(
        cond_reads("x86_64-pc-windows-msvc", false),
        BTreeSet::from(["conf/other.conf".to_owned()])
    );

    let reg = fixture("registry");
    let reg_deps = |target: &str, all_targets: bool| -> BTreeSet<String> {
        let tracer = Tracer::builder()
            .base(&reg)
            .cwd(&reg)
            .target(target)
            .all_targets(all_targets)
            .externals(Externals::Stop)
            .language(RustLanguage::with_cargo_home(reg.join("cargo-home")))
            .build()
            .unwrap();
        let files = tracer.analyze(vec![AnalyzeInput {
            path: reg.join("src/cli.rs"),
            cached: None,
        }]);
        files[0]
            .edges
            .iter()
            .filter_map(|e| match &e.edge.to {
                Target::External(pkg) => Some(pkg.to_string()),
                _ => None,
            })
            .collect()
    };
    assert!(!reg_deps("x86_64-unknown-linux-gnu", false).contains("winonly"));
    assert!(reg_deps("x86_64-pc-windows-msvc", false).contains("winonly"));
    assert!(reg_deps("x86_64-unknown-linux-gnu", true).contains("winonly"));

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("app/src")).unwrap();
    std::fs::create_dir_all(root.join("default_dep/src")).unwrap();
    std::fs::create_dir_all(root.join("extra_dep/src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"default_dep\", \"extra_dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/Cargo.toml"),
        r#"[package]
name = "app"
version = "0.1.0"
edition = "2021"

[features]
default = ["dep:default_dep"]
extra = ["dep:extra_dep"]

[dependencies]
default_dep = { path = "../default_dep", optional = true }
extra_dep = { path = "../extra_dep", optional = true }
"#,
    )
    .unwrap();
    std::fs::write(root.join("app/src/lib.rs"), "pub fn run() {}\n").unwrap();
    std::fs::write(
        root.join("default_dep/Cargo.toml"),
        "[package]\nname = \"default_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(root.join("default_dep/src/lib.rs"), "pub fn d() {}\n").unwrap();
    std::fs::write(
        root.join("extra_dep/Cargo.toml"),
        "[package]\nname = \"extra_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(root.join("extra_dep/src/lib.rs"), "pub fn e() {}\n").unwrap();

    let feature_deps = |selection: FeatureSelection| -> BTreeSet<String> {
        let tracer = Tracer::builder()
            .base(&root)
            .cwd(&root)
            .target("x86_64-unknown-linux-gnu")
            .language(RustLanguage::with_options(RustOptions {
                cargo_home: None,
                features: selection,
            }))
            .build()
            .unwrap();
        let files = tracer.analyze(vec![AnalyzeInput {
            path: root.join("app/src/lib.rs"),
            cached: None,
        }]);
        files[0]
            .edges
            .iter()
            .filter(|e| e.edge.kind == RefKind::Package)
            .flat_map(|e| &e.succ)
            .filter_map(|id| {
                tracer
                    .path_of(*id)
                    .strip_prefix(&root)
                    .ok()
                    .map(|p| p.display().to_string())
            })
            .collect()
    };
    assert_eq!(
        feature_deps(FeatureSelection::default()),
        BTreeSet::from(["default_dep/src/lib.rs".to_owned()])
    );
    assert_eq!(
        feature_deps(FeatureSelection {
            no_default_features: true,
            ..FeatureSelection::default()
        }),
        BTreeSet::new()
    );
    assert_eq!(
        feature_deps(FeatureSelection {
            features: vec!["extra".to_owned()],
            no_default_features: true,
            ..FeatureSelection::default()
        }),
        BTreeSet::from(["extra_dep/src/lib.rs".to_owned()])
    );
    assert_eq!(
        feature_deps(FeatureSelection {
            all_features: true,
            ..FeatureSelection::default()
        }),
        BTreeSet::from([
            "default_dep/src/lib.rs".to_owned(),
            "extra_dep/src/lib.rs".to_owned(),
        ])
    );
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
    assert!(
        alone.1.iter().any(|(d, _)| d.ends_with("util/tests")),
        "{alone:?}"
    );
    assert_eq!(alone, after);
}
