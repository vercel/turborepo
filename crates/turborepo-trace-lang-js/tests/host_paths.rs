#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]

use std::path::{Path, PathBuf};

use turborepo_trace_core::{AnalyzeInput, FileAnalysis, Origin, RefKind, Tracer, UncertaintyKind};
use turborepo_trace_lang_js::JsLanguage;

fn fixture(src: &str, dir: &str) -> String {
    src.replace(&format!("'{dir}"), "'HOST")
        .replace(&format!("`{dir}"), "`HOST")
}

fn listing() -> String {
    fixture(
        include_str!("../../turborepo-trace-testkit/fixtures/host-paths/src/profiles.js"),
        "/tmp",
    )
}

fn shells() -> String {
    fixture(
        include_str!("../../turborepo-trace-testkit/fixtures/host-paths/src/shells.js"),
        "/bin",
    )
}

fn proc() -> String {
    fixture(
        include_str!("../../turborepo-trace-testkit/fixtures/host-paths/src/proc.js"),
        "/proc",
    )
}

const ADDON: &str = include_str!("../../turborepo-trace-testkit/fixtures/host-paths/src/addon.js");

const ROOT_LISTING: &str =
    "pattern_too_broad: directory . is the runtime working directory; not expanded";

struct Lab {
    _dir: tempfile::TempDir,
    top: PathBuf,
}

impl Lab {
    fn new() -> Lab {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let top = dir.path().canonicalize().unwrap();
        let lab = Lab { _dir: dir, top };
        lab.write("repo/package.json", r#"{"name":"r","version":"1.0.0"}"#);
        lab.write("repo/src/data/a.json", "{}");
        lab.write("repo/src/data/b.json", "{}");
        lab.write("host/cache-1/lock", "");
        lab.write("host/a.txt", "");
        lab.write("host/sh", "");
        lab.write("host/41/stat", "");
        lab.write("host/42/stat", "");
        lab.write("host/addon.node", "");
        lab
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.top.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn repo(&self) -> PathBuf {
        self.top.join("repo")
    }

    fn host(&self) -> String {
        self.top.join("host").display().to_string()
    }

    fn below_temp(&self) -> bool {
        let temp = turborepo_trace_core::fs::is_temp_path(&self.top);
        if temp {
            eprintln!(
                "skipped: {} is below a temporary directory",
                self.top.display()
            );
        }
        temp
    }

    fn analyze(&self, name: &str, src: &str, confined: bool) -> Analysis {
        self.write(
            &format!("repo/src/{name}"),
            &src.replace("HOST", &self.host()),
        );
        let repo = self.repo();
        let tracer = Tracer::builder()
            .base(&repo)
            .cwd(&repo)
            .confined(confined)
            .record(true)
            .threads(1)
            .language(JsLanguage)
            .build()
            .unwrap();
        let a = tracer
            .analyze(vec![AnalyzeInput {
                path: repo.join("src").join(name),
                cached: None,
            }])
            .remove(0);
        Analysis {
            top: self.top.clone(),
            tracer,
            a,
        }
    }
}

struct Analysis {
    top: PathBuf,
    tracer: Tracer,
    a: FileAnalysis,
}

impl Analysis {
    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.top)
            .map(|r| r.display().to_string())
            .unwrap_or_else(|_| p.display().to_string())
    }

    fn edges(&self) -> Vec<String> {
        self.a
            .edges
            .iter()
            .filter(|e| e.edge.kind != RefKind::Manifest)
            .map(|e| {
                let mut to: Vec<String> = e
                    .succ
                    .iter()
                    .map(|s| self.rel(&self.tracer.path_of(*s)))
                    .collect();
                to.sort();
                let spec = e
                    .edge
                    .spec
                    .replace(&self.top.display().to_string(), "<lab>");
                let unc = e
                    .edge
                    .uncertainty
                    .as_ref()
                    .map(|u| format!(" [{}]", u.kind.as_str()))
                    .unwrap_or_default();
                format!("{} {spec} -> {}{unc}", e.edge.kind, to.join(" "))
            })
            .collect()
    }

    fn host_targets(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .a
            .edges
            .iter()
            .flat_map(|e| e.succ.iter())
            .map(|s| self.rel(&self.tracer.path_of(*s)))
            .filter(|p| p.starts_with("host"))
            .collect();
        out.sort();
        out.dedup();
        out
    }

    fn host_observations(&self) -> Vec<String> {
        let host = self.top.join("host");
        let mut out = Vec::new();
        for g in &self.a.groups {
            let o = &g.observations;
            let paths = o.missing.iter().chain(&o.reads).chain(&o.path_reads);
            out.extend(paths.filter(|p| p.starts_with(&host)).map(|p| self.rel(p)));
            out.extend(
                o.listings
                    .iter()
                    .filter(|(d, _)| d.starts_with(&host))
                    .map(|(d, pat)| format!("{} {pat}", self.rel(d))),
            );
        }
        out.sort();
        out.dedup();
        out
    }

    fn details(&self) -> Vec<String> {
        self.a
            .edges
            .iter()
            .filter_map(|e| e.edge.uncertainty.as_ref())
            .map(|u| format!("{}: {}", u.kind.as_str(), u.detail))
            .collect()
    }

    fn fingerprint(&self) -> String {
        format!("{:?}\n{:?}", self.a.edges, self.a.groups)
    }
}

#[test]
fn listing_a_host_directory_is_an_external_reference() {
    let lab = Lab::new();
    if lab.below_temp() {
        return;
    }
    let new = lab.analyze("profiles.js", &listing(), true);
    assert_eq!(
        new.edges(),
        [
            "require node:fs/promises -> ",
            "require node:path -> ",
            "fs_read_dir <lab>/host ->  [pattern_too_broad]",
        ]
    );
    assert_eq!(new.host_targets(), [] as [&str; 0]);
    assert_eq!(new.host_observations(), [] as [&str; 0]);
    assert_eq!(new.details(), [ROOT_LISTING]);

    let old = lab.analyze("profiles.js", &listing(), false);
    assert_eq!(
        old.host_targets(),
        [
            "host/41/stat",
            "host/42/stat",
            "host/a.txt",
            "host/addon.node",
            "host/cache-1/lock",
            "host/sh"
        ]
    );
    assert!(!old.host_observations().is_empty());
}

#[test]
fn the_analysis_does_not_depend_on_host_files() {
    let lab = Lab::new();
    let src = [&listing(), &shells(), &proc(), ADDON].join("\n");
    let before = lab.analyze("all.js", &src, true).fingerprint();
    let old_before = lab.analyze("all.js", &src, false).fingerprint();
    for i in 0..40 {
        lab.write(&format!("host/junk-{i}.txt"), "");
    }
    lab.write("host/43/stat", "");
    std::fs::remove_file(lab.top.join("host/sh")).unwrap();
    std::fs::remove_file(lab.top.join("host/addon.node")).unwrap();
    assert_eq!(lab.analyze("all.js", &src, true).fingerprint(), before);
    assert_ne!(lab.analyze("all.js", &src, false).fingerprint(), old_before);
}

#[test]
fn probing_host_files_reaches_no_node() {
    let lab = Lab::new();
    if lab.below_temp() {
        return;
    }
    let new = lab.analyze("shells.js", &shells(), true);
    assert_eq!(
        new.edges(),
        [
            "require node:fs -> ",
            "fs_read <lab>/host/sh | <lab>/host/bash | <lab>/host/dash -> ",
        ]
    );
    assert_eq!(new.host_observations(), [] as [&str; 0]);
    assert_eq!(new.details(), [] as [&str; 0]);
    let old = lab.analyze("shells.js", &shells(), false);
    assert_eq!(old.host_targets(), ["host/sh"]);
}

#[test]
fn a_host_glob_is_not_expanded_and_counts_nothing() {
    let lab = Lab::new();
    if lab.below_temp() {
        return;
    }
    let new = lab.analyze("proc.js", &proc(), true);
    assert_eq!(
        new.edges(),
        [
            "require node:fs -> ",
            "fs_read <lab>/host/*/stat ->  [generated_file]",
            "fs_read_dir <lab>/host ->  [pattern_too_broad]",
        ]
    );
    let details = new.details();
    assert_eq!(details.len(), 2, "{details:?}");
    assert!(
        details[0].starts_with("generated_file: ")
            && details[0].ends_with(&format!(
                "/host/*/stat {}",
                turborepo_trace_core::ReadAssumption::Mount.note()
            )),
        "{details:?}"
    );
    assert_eq!(details[1], ROOT_LISTING);
    assert_eq!(new.host_observations(), [] as [&str; 0]);
    let old = lab.analyze("proc.js", &proc(), false);
    assert!(
        old.details().iter().any(|d| d.ends_with("2 match(es)")),
        "{:?}",
        old.details()
    );
    assert!(old.host_targets().contains(&"host/41/stat".to_owned()));
}

#[test]
fn a_path_of_more_components_than_a_checkout_is_read_as_open() {
    let lab = Lab::new();
    let long = format!("/{}", vec!["a"; 200].join("/"));
    let read =
        format!("const {{ readFileSync }} = require('node:fs');\nreadFileSync('{long}/x.json');\n");
    let new = lab.analyze("long-read.js", &read, true);
    assert_eq!(
        new.edges(),
        [
            "require node:fs -> ".to_owned(),
            format!("fs_read {long}/x.json ->  [pattern_too_broad]"),
        ]
    );
    assert_eq!(
        new.details(),
        [format!(
            "pattern_too_broad: {long}/x.json: more than {} path components or {} bytes of \
             readings is not read as the repository seen from another place",
            turborepo_trace_core::fs::MAX_ELSEWHERE_COMPONENTS,
            turborepo_trace_core::fs::MAX_ELSEWHERE_BYTES
        )]
    );
    assert_eq!(new.host_observations(), [] as [&str; 0]);
    let load = format!("import '{long}/x.js';\n");
    let new = lab.analyze("long-load.js", &load, true);
    assert_eq!(
        new.edges(),
        [format!("import {long}/x.js ->  [pattern_too_broad]")]
    );
    assert_eq!(
        new.details(),
        [format!(
            "pattern_too_broad: {long}/x.js: more than {} path components or {} bytes of readings \
             is not read as the repository seen from another place",
            turborepo_trace_core::fs::MAX_ELSEWHERE_COMPONENTS,
            turborepo_trace_core::fs::MAX_ELSEWHERE_BYTES
        )]
    );
}

#[test]
fn a_module_loaded_from_outside_the_repository_keeps_a_record() {
    let lab = Lab::new();
    let new = lab.analyze("addon.js", ADDON, true);
    let records = new.details();
    assert!(
        records.iter().any(|d| d
            == "unresolved_specifier: /opt/tool/plugin.js is an absolute path: not looked up on \
                the build machine"),
        "{records:?}"
    );
    assert!(
        records
            .iter()
            .any(|d| d.contains("imagecodec-") || d.contains("nativeFile")),
        "{records:?}"
    );
    assert!(new.host_targets().is_empty());

    let tmp = lab.analyze(
        "generated.js",
        "module.exports = require('/tmp/build-out/bundle.cjs');\n",
        true,
    );
    let u: Vec<_> = tmp
        .a
        .edges
        .iter()
        .filter_map(|e| e.edge.uncertainty.as_ref())
        .collect();
    assert_eq!(u.len(), 1, "{u:?}");
    assert_eq!(u[0].kind, UncertaintyKind::ComputedSpecifier);
    assert_eq!(u[0].origin, Origin::Data);
    assert!(
        u[0].detail.contains("temporary directory"),
        "{}",
        u[0].detail
    );
    assert!(u[0].scope.is_none());
}

#[test]
fn paths_inside_the_repository_and_links_out_of_it_still_resolve() {
    let lab = Lab::new();
    turborepo_trace_core::os::symlink(lab.top.join("host"), lab.repo().join("src/linked")).unwrap();
    let src = r#"
const { readdirSync, readFileSync } = require('node:fs');
const path = require('node:path');
module.exports = [
  readdirSync(path.join(__dirname, 'data')),
  readFileSync(path.join(__dirname, 'linked', 'a.txt')),
];
"#;
    let a = lab.analyze("inside.js", src, true);
    assert_eq!(
        a.edges(),
        [
            "require node:fs -> ",
            "require node:path -> ",
            "fs_read_dir data -> repo/src/data/a.json repo/src/data/b.json",
            "fs_read linked/a.txt -> host/a.txt",
        ]
    );
}

#[test]
fn the_directories_above_the_repository_are_the_machine_s() {
    let lab = Lab::new();
    if lab.below_temp() {
        return;
    }
    let top = lab.top.display().to_string();
    let src = "const fs = require('node:fs');\nmodule.exports = [fs.readdirSync('TOP'), \
               fs.readdirSync('/'), (name) => fs.readFileSync('TOP/cache-' + name)];\n";
    let a = lab.analyze("above.js", &src.replace("TOP", &top), true);
    assert_eq!(
        a.edges(),
        [
            "require node:fs -> ",
            "fs_read_dir <lab> ->  [pattern_too_broad]",
            "fs_read_dir / -> ",
            "fs_read <lab>/cache-* ->  [partial_specifier]",
        ]
    );
    assert_eq!(a.details(), [ROOT_LISTING, "partial_specifier: name"]);

    let src = "const fs = require('node:fs');\nconst path = require('node:path');\nmodule.exports \
               = (name) => [\n  fs.readFileSync(path.join(__dirname, '../..', name)),\n  \
               fs.readFileSync('/' + name),\n];\n";
    let a = lab.analyze("climb.js", src, true);
    let d = a.details();
    assert_eq!(d.len(), 2, "{d:?}");
    for d in &d {
        assert!(d.starts_with("pattern_too_broad: "), "{d}");
        assert!(!d.contains(&top), "{d}");
    }
    assert!(
        d[0].ends_with("climbs above the repository root (to ..); not expanded"),
        "{d:?}"
    );
    assert!(
        d[1].ends_with("starts at the filesystem root; not expanded"),
        "{d:?}"
    );
    assert_eq!(a.host_targets(), [] as [&str; 0]);
    assert_eq!(a.host_observations(), [] as [&str; 0]);
}

fn manifest_views(lab: &Lab, rel: &str) -> Vec<String> {
    let repo = lab.repo();
    let tracer = Tracer::builder()
        .base(&repo)
        .cwd(&repo)
        .confined(true)
        .record(true)
        .threads(1)
        .language(JsLanguage)
        .build()
        .unwrap();
    let a = tracer
        .analyze(vec![AnalyzeInput {
            path: repo.join(rel),
            cached: None,
        }])
        .remove(0);
    let mut out: Vec<String> = Vec::new();
    for g in &a.groups {
        let o = &g.observations;
        let all = o.view_reads.iter().chain(&o.loader_reads).chain(
            o.key
                .iter()
                .flat_map(|k| k.view_reads.iter().chain(&k.loader_reads)),
        );
        for p in all {
            out.push(
                p.strip_prefix(&lab.top)
                    .map(|r| r.display().to_string())
                    .unwrap_or_else(|_| p.display().to_string()),
            );
        }
    }
    out.sort();
    out.dedup();
    out
}

const CFG_MANIFEST: &str = r#"{"name":"@cfg/base","version":"1.0.0"}"#;

#[test]
fn a_config_extended_through_a_package_records_the_levels_that_can_answer() {
    let project = |lab: &Lab| {
        lab.write(
            "repo/packages/a/package.json",
            r#"{"name":"a","version":"1.0.0"}"#,
        );
        lab.write(
            "repo/packages/a/tsconfig.json",
            r#"{"extends":"@cfg/base/tsconfig.json"}"#,
        );
        lab.write("repo/packages/a/src/x.ts", "import './y';\n");
        lab.write("repo/packages/a/src/y.ts", "export {};\n");
    };
    let install = |lab: &Lab, dir: &str| {
        lab.write(
            &format!("{dir}node_modules/@cfg/base/package.json"),
            CFG_MANIFEST,
        );
        lab.write(&format!("{dir}node_modules/@cfg/base/tsconfig.json"), "{}");
    };
    let own = "repo/packages/a/node_modules/@cfg/base/package.json";
    let root = "repo/node_modules/@cfg/base/package.json";
    let above = "node_modules/@cfg/base/package.json";

    let lab = Lab::new();
    project(&lab);
    install(&lab, "repo/packages/a/");
    install(&lab, "repo/");
    install(&lab, "");
    let v = manifest_views(&lab, "packages/a/src/x.ts");
    assert!(v.iter().any(|p| p == own), "{v:?}");
    assert!(!v.iter().any(|p| p == root || p == above), "{v:?}");

    let lab = Lab::new();
    project(&lab);
    install(&lab, "repo/");
    install(&lab, "");
    let v = manifest_views(&lab, "packages/a/src/x.ts");
    assert!(v.iter().any(|p| p == root), "{v:?}");
    assert!(!v.iter().any(|p| p == above), "{v:?}");

    let lab = Lab::new();
    project(&lab);
    install(&lab, "");
    let v = manifest_views(&lab, "packages/a/src/x.ts");
    assert!(!v.iter().any(|p| p == above), "{v:?}");
}

#[test]
fn a_package_directory_above_the_repository_is_not_part_of_a_walk_s_record() {
    let silent = r#"{"name":"dep","version":"1.0.0"}"#;
    let lab = Lab::new();
    lab.write("repo/src/node_modules/dep/package.json", silent);
    lab.write("node_modules/dep/package.json", silent);
    lab.write("repo/src/walk.js", "require('dep');\n");
    let v = manifest_views(&lab, "src/walk.js");
    assert!(
        v.iter()
            .any(|p| p == "repo/src/node_modules/dep/package.json"),
        "{v:?}"
    );
    assert!(
        !v.iter().any(|p| p == "node_modules/dep/package.json"),
        "{v:?}"
    );
}
