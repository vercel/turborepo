#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};

use turborepo_trace_tasks::{
    Options, Task, TaskSet, discover,
    spec::{Membership, OutputKind, TaskId, TaskSpec},
};

fn test_fs() -> &'static turborepo_trace_core::Fsx {
    Box::leak(Box::new(turborepo_trace_core::Fsx::default()))
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/tasks/data-inputs")
        .canonicalize()
        .expect("fixture dir")
}

fn task<'a>(set: &'a TaskSet, id: &str) -> &'a Task {
    set.get(&id.parse::<TaskId>().unwrap())
        .unwrap_or_else(|| panic!("no task {id}"))
}

fn memberships(set: &TaskSet, root: &Path, id: &str) -> Vec<(String, String, bool)> {
    let t = task(set, id);
    let show = |m: &Membership| {
        let dir = m.dir.strip_prefix(root).unwrap().to_string_lossy();
        (format!("{dir}/{}", m.pattern), m.reason.clone(), m.data)
    };
    let mut out: Vec<_> = t.spec.memberships.iter().map(show).collect();
    for p in &t.spec.parts {
        for m in &p.memberships {
            assert!(out.contains(&show(m)), "{id}: part membership {m:?}");
        }
    }
    out.sort();
    out
}

fn m(path: &str, reason: &str, data: bool) -> (String, String, bool) {
    (path.to_owned(), reason.to_owned(), data)
}

fn rel(root: &Path, paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn a_type_check_only_reads_its_project_and_its_declared_inputs() {
    let root = fixture();
    let ws = common::workspace(&root);
    let set = discover(&ws, &Options::default());

    let id = "task:packages/assets#check-types";
    assert_eq!(
        memberships(&set, &root, id),
        [
            m("packages/assets/**", "turbo inputs", true),
            m("packages/assets/src/**/*", "tsconfig include", true),
        ]
    );
    let spec = &task(&set, id).spec;
    assert_eq!(rel(&root, &spec.inputs), [] as [&str; 0]);
    assert_eq!(
        rel(&root, &spec.data_inputs),
        ["packages/assets/tools/upload.ts", "tsconfig.json"]
    );
    let part = &spec.parts[0];
    assert_eq!(
        (rel(&root, &part.inputs), rel(&root, &part.data_inputs)),
        (vec![], vec!["packages/assets/tools/upload.ts".to_owned()])
    );

    assert_eq!(
        memberships(&set, &root, "task:packages/assets#build"),
        [m("packages/assets/src/**/*", "tsconfig include", false)]
    );
    assert_eq!(
        memberships(&set, &root, "task:packages/lib#build"),
        [m("packages/lib/src/**/*", "tsconfig include", false)]
    );
    let tool = memberships(&set, &root, "task:packages/tool#build");
    assert!(
        !tool.is_empty()
            && tool
                .iter()
                .all(|(p, _, data)| p == "packages/tool/**" && !data),
        "{tool:?}"
    );
}

#[test]
fn tsc_emit_options_decide_what_is_only_read() {
    use turborepo_trace_tasks::registry::{Budget, RecognizeCx, registry};

    let root = fixture();
    let env = std::collections::BTreeMap::new();
    let recognize = |pkg: &str, line: &str| -> TaskSpec {
        let pkg = root.join(pkg);
        let parsed = turborepo_trace_tasks::shell::parse(line, &pkg, &env);
        let __ws_123 =
            turborepo_trace_tasks::sources::Workspace::from_roots(&root, Vec::<String>::new());
        let cx = RecognizeCx {
            workspace: &__ws_123,
            repo_root: &root,
            package_root: &pkg,
            env: &env,
            task_name: None,
            scripts: &[],
            depth: 0,
            budget: &Budget::default(),
            fs: test_fs(),
        };
        let mut spec = TaskSpec::default();
        for c in &parsed.commands {
            registry().recognize(c, &cx, &mut spec);
        }
        spec
    };
    let read_only = |spec: &TaskSpec| -> Vec<bool> {
        spec.memberships
            .iter()
            .filter(|m| m.reason == "tsconfig include")
            .map(|m| m.data)
            .collect()
    };
    assert_eq!(
        read_only(&recognize("packages/lib", "tsc -p tsconfig.json")),
        [false]
    );
    assert_eq!(read_only(&recognize("packages/lib", "tsc")), [false]);
    assert_eq!(
        read_only(&recognize("packages/lib", "tsc --noEmit")),
        [true]
    );
    assert_eq!(
        read_only(&recognize("packages/lib", "tsc -p tsconfig.json --noEmit")),
        [true]
    );
    assert_eq!(
        read_only(&recognize("packages/lib", "tspc --noEmit")),
        [false]
    );

    let spec = recognize("packages/assets", "tsc -p tsconfig.json");
    assert_eq!(
        (rel(&root, &spec.inputs), rel(&root, &spec.data_inputs)),
        (vec![], vec!["packages/assets/tools/upload.ts".to_owned()])
    );
    let spec = recognize(
        "packages/assets",
        "tsc -p tsconfig.json --emitDeclarationOnly false",
    );
    assert_eq!(
        (rel(&root, &spec.inputs), rel(&root, &spec.data_inputs)),
        (vec!["packages/assets/tools/upload.ts".to_owned()], vec![])
    );
    assert_eq!(read_only(&spec), [false]);
}

fn outputs(set: &TaskSet, root: &Path, id: &str) -> Vec<(String, OutputKind, bool)> {
    let mut out: Vec<_> = task(set, id)
        .spec
        .outputs
        .iter()
        .map(|o| {
            let p = o.path.strip_prefix(root).unwrap().to_string_lossy();
            let p = match &o.pattern {
                Some(pat) => format!("{p}/{pat}"),
                None => p.into_owned(),
            };
            (p, o.kind, o.part.is_some())
        })
        .collect();
    out.sort_by(|a, b| (&a.0, a.2).cmp(&(&b.0, b.2)));
    out
}

#[test]
fn a_task_of_tsc_parts_produces_what_its_parts_write() {
    use OutputKind::{Artifact, CacheOnly, Declared};
    let root = fixture();
    let ws = common::workspace(&root);
    let set = discover(&ws, &Options::default());
    let o = |p: &str, kind, part| (p.to_owned(), kind, part);

    assert_eq!(
        outputs(&set, &root, "task:packages/assets#check-types"),
        [
            o("packages/assets/dist", CacheOnly, false),
            o("packages/assets/dist/**/*.d.*ts", Artifact, true),
            o("packages/assets/dist/**/*.d.*ts.map", Artifact, true),
            o("packages/assets/dist/.tsbuildinfo", Artifact, true),
            o(
                "packages/assets/node_modules/.cache/tsc.tsbuildinfo",
                CacheOnly,
                false
            ),
        ]
    );
    assert_eq!(
        outputs(&set, &root, "task:packages/reporting#build"),
        [
            o("packages/reporting/dist", Artifact, true),
            o("packages/reporting/dist/**", CacheOnly, false),
            o("packages/reporting/dist/.tsbuildinfo", Artifact, true),
        ]
    );
    assert_eq!(
        outputs(&set, &root, "task:packages/typed#build"),
        [
            o("packages/typed/dist", Artifact, false),
            o("packages/typed/dist", Artifact, true),
            o("packages/typed/dist/**", Declared, false),
            o("packages/typed/dist/.tsbuildinfo", Artifact, false),
            o("packages/typed/dist/.tsbuildinfo", Artifact, true),
        ]
    );
}
