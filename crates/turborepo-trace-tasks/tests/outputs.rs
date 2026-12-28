#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{
    fmt::Write,
    path::{Path, PathBuf},
};

use turborepo_trace_tasks::{
    Options, Task, TaskSet, discover,
    spec::{OutputKind, TaskId},
};

const CRON: &str = "gha:.github/workflows/pin-node.yml#pin-node";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/tasks/outputs")
        .canonicalize()
        .expect("fixture dir")
}

fn set() -> (PathBuf, TaskSet) {
    let root = fixture();
    let ws = common::workspace(&root);
    let set = discover(&ws, &Options::default());
    (root, set)
}

fn task<'a>(set: &'a TaskSet, id: &str) -> &'a Task {
    set.get(&id.parse::<TaskId>().unwrap())
        .unwrap_or_else(|| panic!("no task {id}"))
}

fn outputs(set: &TaskSet, root: &Path, id: &str) -> Vec<(String, OutputKind)> {
    task(set, id)
        .spec
        .outputs
        .iter()
        .map(|o| {
            let p = o.path.strip_prefix(root).unwrap().to_string_lossy();
            let p = match &o.pattern {
                Some(pat) => format!("{p}/{pat}"),
                None => p.into_owned(),
            };
            (p, o.kind)
        })
        .collect()
}

#[test]
fn snapshot() {
    let (root, set) = set();
    let mut out = String::new();
    for t in &set.tasks {
        if t.spec.outputs.is_empty() {
            continue;
        }
        writeln!(out, "{}", t.id).unwrap();
        for o in &t.spec.outputs {
            let p = o.path.strip_prefix(&root).unwrap().to_string_lossy();
            let p = match &o.pattern {
                Some(pat) => format!("{p}/{pat}"),
                None => p.into_owned(),
            };
            let link = if o.links_producer() {
                "links"
            } else {
                "no link"
            };
            writeln!(out, "  {p}  {}  ({link})", o.kind.as_str()).unwrap();
        }
    }
    insta::assert_snapshot!("outputs", out);
}

#[test]
fn ci_job_is_never_a_producer() {
    let (root, set) = set();
    let job = task(&set, CRON);
    assert!(
        job.spec
            .memberships
            .iter()
            .any(|m| m.dir == root && m.pattern == "**"),
        "{:?}",
        job.spec.memberships
    );
    assert_eq!(
        outputs(&set, &root, CRON),
        [
            ("package.json".to_string(), OutputKind::CiSideEffect),
            ("package.json.next".to_string(), OutputKind::CiSideEffect),
        ]
    );
    assert!(job.spec.outputs.iter().all(|o| !o.links_producer()));
    let producers: Vec<String> = set
        .producers_of(&root.join("package.json"))
        .iter()
        .map(|t| t.id.to_string())
        .collect();
    assert!(producers.is_empty(), "{producers:?}");
}

#[test]
fn in_place_edits_do_not_link() {
    let (root, set) = set();
    assert_eq!(
        outputs(&set, &root, "task:.#bump"),
        [
            ("package.json".to_string(), OutputKind::InPlace),
            ("package.json.new".to_string(), OutputKind::Artifact),
        ]
    );
    assert_eq!(
        outputs(&set, &root, "task:.#format"),
        [("src".to_string(), OutputKind::InPlace)]
    );
    assert!(set.producers_of(&root.join("src/index.ts")).is_empty());
    assert_eq!(
        outputs(&set, &root, "task:.#copy-assets"),
        [("dist/logo.svg".to_string(), OutputKind::Artifact)]
    );
}

#[test]
fn generated_and_declared_outputs_link() {
    let (root, set) = set();
    assert_eq!(
        outputs(&set, &root, "task:.#gen"),
        [("src/generated/api.ts".to_string(), OutputKind::Generated)]
    );
    assert_eq!(
        outputs(&set, &root, "task:.#gen-stdout"),
        [(
            "src/generated/api-stdout.ts".to_string(),
            OutputKind::Generated
        )]
    );
    let producers: Vec<String> = set
        .producers_of(&root.join("src/generated/api.ts"))
        .iter()
        .map(|t| t.id.to_string())
        .collect();
    assert_eq!(producers, ["task:.#gen"]);
    assert_eq!(
        outputs(&set, &root, "task:.#build"),
        [("dist/**".to_string(), OutputKind::Declared)]
    );
    assert!(task(&set, "task:.#build").spec.outputs[0].links_producer());
    assert_eq!(
        set.producers_of(&root.join("dist/index.js"))
            .iter()
            .map(|t| t.id.to_string())
            .collect::<Vec<_>>(),
        ["task:.#build"]
    );
}

#[test]
fn docker_build_outputs_are_side_effects() {
    let (root, set) = set();
    assert_eq!(
        outputs(&set, &root, "task:.#image"),
        [("image.id".to_string(), OutputKind::CiSideEffect)]
    );
}

#[test]
fn declared_outputs_are_scoped_to_their_package() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/tasks/turbo-scope")
        .canonicalize()
        .expect("fixture dir");
    let ws = common::workspace(&root);
    let set = discover(&ws, &Options::default());
    let producers = |f: &str| -> Vec<String> {
        set.producers_of(&root.join(f))
            .iter()
            .map(|t| t.id.to_string())
            .collect()
    };
    assert_eq!(
        producers("packages/lib/dist/index.js"),
        ["task:packages/lib#build"]
    );
    assert_eq!(
        producers("packages/lib/dist/.tsbuildinfo"),
        ["task:packages/lib#build"]
    );
    assert_eq!(
        producers("packages/server/dist/main.js"),
        ["task:packages/server#build"]
    );
    assert_eq!(
        producers("packages/server/src/dist/x.js"),
        ["task:packages/server#build"],
        "the in-package part of the glob still links"
    );
    assert_eq!(
        outputs(&set, &root, "task:packages/server#build"),
        [
            ("/**/dist/**/*".to_string(), OutputKind::CacheOnly),
            (
                "packages/server/**/dist/**/*".to_string(),
                OutputKind::Declared
            ),
            ("packages/server/dist/**".to_string(), OutputKind::Declared),
        ]
    );
    let cache = outputs(&set, &root, "task:.#keep-buildinfo");
    assert!(
        cache
            .iter()
            .any(|(p, k)| p == "packages/*/dist/.tsbuildinfo" && *k == OutputKind::CacheOnly),
        "{cache:?}"
    );
    assert!(
        cache.iter().all(|(_, k)| *k == OutputKind::CacheOnly),
        "{cache:?}"
    );
    assert_eq!(producers("stamp.txt"), ["task:.#stamp"]);
    let dev = task(&set, "task:packages/lib#watch:types");
    assert!(dev.spec.persistent);
    assert!(!dev.spec.outputs.is_empty(), "tsc -b writes outputs");
    assert!(
        dev.spec
            .outputs
            .iter()
            .all(|o| o.kind == OutputKind::Persistent && !o.links_producer()),
        "{:?}",
        dev.spec.outputs
    );
}

fn linking_outputs(set: &TaskSet, root: &Path, id: &str) -> Vec<(String, Option<String>)> {
    let rel = |p: &Path| p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
    task(set, id)
        .spec
        .outputs
        .iter()
        .filter(|o| o.links_producer())
        .map(|o| {
            let p = rel(&o.path);
            let p = match &o.pattern {
                Some(pat) => format!("{p}/{pat}"),
                None => p,
            };
            (p, o.part.as_deref().map(rel))
        })
        .collect()
}

#[test]
fn tsc_build_outputs_belong_to_their_project() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/tasks/tsc-solution")
        .canonicalize()
        .expect("fixture dir");
    let ws = common::workspace(&root);
    let set = discover(&ws, &Options::default());
    let part = |p: &str| Some(p.to_string());
    let icons = part("packages/icons/tsconfig.json");
    let patched = part("packages/patched/tsconfig.json");
    let ui = part("packages/ui/tsconfig.json");
    let o = |s: &str| s.to_string();

    let solution = linking_outputs(&set, &root, "task:.#tsc:all");
    assert_eq!(
        solution,
        [
            (
                o("apps/docs/node_modules/.cache/tsc.tsbuildinfo"),
                part("apps/docs/tsconfig.json")
            ),
            (
                o("apps/web/node_modules/.cache/tsc.tsbuildinfo"),
                part("apps/web/tsconfig.json")
            ),
            (o("packages/icons/dist"), icons.clone()),
            (o("packages/icons/dist/.tsbuildinfo"), icons.clone()),
            (o("packages/patched/dist"), patched.clone()),
            (o("packages/patched/dist/.tsbuildinfo"), patched.clone()),
            (o("packages/ui/dist/**/*.d.*ts"), ui.clone()),
            (o("packages/ui/dist/**/*.d.*ts.map"), ui.clone()),
            (o("packages/ui/dist/.tsbuildinfo"), ui.clone()),
        ]
    );
    let t = task(&set, "task:.#tsc:all");
    for dir in [
        "apps/web",
        "apps/docs",
        "packages/icons/src",
        "packages/ui/src",
    ] {
        assert!(
            t.spec.memberships.iter().any(|m| m.dir == root.join(dir)),
            "{dir}: {:?}",
            t.spec.memberships
        );
    }
    let p = t
        .spec
        .parts
        .iter()
        .find(|p| p.path == root.join("packages/ui/tsconfig.json"))
        .expect("ui part");
    assert_eq!(p.kind, "tsproject");
    let rel = |p: &Path| {
        p.strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(
        p.configs.iter().map(|c| rel(c)).collect::<Vec<_>>(),
        [
            "packages/ui/tsconfig.json",
            "config/ts/declarations.json",
            "config/ts/base.json"
        ]
    );
    assert_eq!(
        p.memberships
            .iter()
            .map(|m| format!("{}/{}", rel(&m.dir), m.pattern))
            .collect::<Vec<_>>(),
        ["packages/ui/src/**/*"]
    );
    assert_eq!(
        p.deps.iter().map(|d| rel(d)).collect::<Vec<_>>(),
        ["packages/icons/tsconfig.json"]
    );
    assert!(p.toolchain.iter().any(|t| t.name == "typescript"));

    let web = linking_outputs(&set, &root, "task:apps/web#type-check");
    assert!(
        web.contains(&(o("packages/icons/dist"), icons.clone())),
        "{web:?}"
    );
    assert!(
        !web.iter()
            .any(|(o, p)| o.starts_with("packages/") && p.is_none()),
        "{web:?}"
    );
    let info = o("apps/web/node_modules/.cache/tsc.tsbuildinfo");
    assert!(
        web.contains(&(info, part("apps/web/tsconfig.json"))),
        "{web:?}"
    );
    assert!(web.iter().all(|(_, p)| p.is_some()), "{web:?}");
    let docs = linking_outputs(&set, &root, "task:apps/docs#type-check");
    assert!(
        docs.contains(&(o("packages/ui/dist/**/*.d.*ts"), ui.clone())),
        "{docs:?}"
    );
    assert!(
        docs.contains(&(o("apps/docs/node_modules/.cache/tsc.tsbuildinfo"), None)),
        "{docs:?}"
    );
    assert!(
        !docs
            .iter()
            .any(|(o, p)| o.starts_with("packages/") && p.is_none()),
        "{docs:?}"
    );

    let build = linking_outputs(&set, &root, "task:packages/icons#build");
    assert!(
        build.contains(&(o("packages/icons/dist"), None)),
        "{build:?}"
    );
    assert!(
        task(&set, "task:packages/icons#build")
            .spec
            .parts
            .is_empty(),
        "tsc -p has no parts"
    );
    assert!(
        linking_outputs(&set, &root, "task:packages/ui#build")
            .contains(&(o("packages/ui/dist"), None)),
    );
    let patch = task(&set, "task:packages/patched#build");
    let outs = linking_outputs(&set, &root, "task:packages/patched#build");
    assert!(
        outs.contains(&(o("packages/patched/dist"), None)),
        "{outs:?}"
    );
    assert!(
        outs.contains(&(o("packages/icons/dist"), icons.clone())),
        "{outs:?}"
    );
    assert!(
        !outs
            .iter()
            .any(|(o, p)| o.starts_with("packages/icons/") && p.is_none()),
        "{outs:?}"
    );
    assert!(
        patch
            .spec
            .entries
            .iter()
            .any(|e| e.path == root.join("packages/patched/scripts/patch-dist.js")),
        "{:?}",
        patch.spec.entries
    );
}

#[test]
fn opaque_root_task_keeps_its_outputs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/tasks/tsc-root-opaque")
        .canonicalize()
        .expect("fixture dir");
    let ws = common::workspace(&root);
    let set = discover(&ws, &Options::default());
    let t = task(&set, "task:.#build");
    assert!(t.spec.parts.is_empty(), "{:?}", t.spec.parts);
    assert_eq!(
        linking_outputs(&set, &root, "task:.#build"),
        [("packages/lib/dist".to_string(), None)]
    );
    assert_eq!(
        linking_outputs(&set, &root, "task:.#type-check"),
        [(
            "packages/lib/dist".to_string(),
            Some("packages/lib/tsconfig.json".to_string())
        )]
    );
}

fn write_at(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

#[test]
fn an_inferred_compiler_wrapper_keeps_the_task_as_producer() {
    let root = std::env::temp_dir().join(format!(
        "turbo-wrapper-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    write_at(
        &root,
        "package.json",
        r#"{ "private": true }
"#,
    );
    write_at(
        &root,
        "pnpm-workspace.yaml",
        "packages:\n  - 'packages/*'\n",
    );
    write_at(
        &root,
        "packages/lib/package.json",
        r#"{
  "name": "@acme/lib",
  "bin": { "acme-build": "./build.js" },
  "scripts": { "build": "acme-build -b" }
}
"#,
    );
    write_at(
        &root,
        "packages/lib/tsconfig.json",
        r#"{ "compilerOptions": { "composite": true, "outDir": "dist" }, "include": ["src"] }
"#,
    );
    write_at(&root, "packages/lib/src/index.ts", "export const n = 1;\n");
    write_at(&root, "packages/lib/notes/banner.txt", "/* patched */\n");
    write_at(
        &root,
        "packages/lib/build.js",
        r#"const { spawnSync } = require("child_process");
const fs = require("fs");
spawnSync("tsc", process.argv.slice(2));
const banner = fs.readFileSync(require("path").join(__dirname, "notes/banner.txt"), "utf8");
fs.writeFileSync("dist/index.js", banner);
"#,
    );
    let ws = common::workspace(&root);
    let set = discover(&ws, &Options::default());
    let t = task(&set, "task:packages/lib#build");
    let outs = linking_outputs(&set, &root, "task:packages/lib#build");
    assert!(
        outs.iter()
            .any(|(p, part)| p.contains("dist") && part.is_none()),
        "task should produce its own project output: {outs:?}"
    );
    assert!(
        t.spec
            .entries
            .iter()
            .any(|e| e.path.ends_with("packages/lib/build.js")),
        "{:?}",
        t.spec.entries
    );
    let _ = std::fs::remove_dir_all(&root);
}
