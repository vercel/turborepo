//! A task that records more absolute written paths than the bound still covers
//! the repository files the unrecorded ones may name, including files of a
//! sibling workspace package.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, sync::Arc};

use turborepo_trace_core::Language;
use turborepo_trace_graph::{
    AffectedOptions, ChangeKind, ChangeSet, Engine, GraphView, NodeSet, Verdict,
};
use turborepo_trace_store::{Graph, GraphOptions, build, cache_file};

fn write(root: &Path, rel: &str, contents: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, contents).unwrap();
}

fn affected(g: &Graph, changed: &str, entry: &str) -> Verdict {
    let e = g.node_by_path(entry).expect("entry");
    let mut entries = NodeSet::new(g.node_count());
    entries.insert(e);
    let mut cs = ChangeSet::new();
    cs.push(ChangeKind::Modified, changed.to_owned());
    let rep = Engine::new(g).affected(&cs, &entries, &AffectedOptions::default());
    rep.entries
        .iter()
        .find(|r| r.entry == e)
        .map_or(Verdict::Unaffected, |r| r.verdict)
}

#[test]
fn exhausted_written_paths_cover_a_sibling_package() {
    let t = tempfile::tempdir().unwrap();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, ".gitignore", "node_modules\n.turbotrace\n");
    write(&r, "package.json", r#"{"name":"root","private":true}"#);
    write(&r, "pnpm-workspace.yaml", "packages:\n  - 'packages/*'\n");
    write(
        &r,
        "packages/shared/package.json",
        r#"{"name":"shared","version":"1.0.0"}"#,
    );
    write(&r, "packages/shared/data.ts", "export const data = 1;\n");
    let mut script = String::from("cat");
    for i in 0..=1024 {
        script.push_str(&format!(" /outside/p{i}"));
    }
    script.push_str(" /app/packages/shared/data.ts");
    write(
        &r,
        "packages/app/package.json",
        &format!(r#"{{"name":"app","version":"1.0.0","scripts":{{"read":"{script}"}}}}"#),
    );
    write(&r, "packages/app/src/index.ts", "export const app = 1;\n");
    let out = r.join(".turbotrace");
    let opts = GraphOptions {
        root: r.clone(),
        members: crate::support::members(&r),
        out: Some(out.clone()),
        threads: 2,
        ..Default::default()
    };
    let langs: Vec<Arc<dyn Language>> = vec![Arc::new(turborepo_trace_lang_js::JsLanguage)];
    build(&opts, &langs).unwrap();
    let g = Graph::open(&out).unwrap();
    assert_eq!(
        affected(&g, "packages/shared/data.ts", "task:packages/app#read"),
        Verdict::Affected
    );
}

/// A graph's caches go where `GraphOptions::cache_dir` says, and a graph
/// opened with that directory reads and writes them there: the build's walk and
/// observation caches, and the graph's composed and table caches. Nothing is
/// written below the graph directory's own `cache/`.
#[test]
fn caches_live_in_the_graph_options_cache_directory() {
    let t = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(t.path()).unwrap().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    write(&root, ".gitignore", "node_modules\n.turbotrace\n");
    write(
        &root,
        "package.json",
        r#"{"name":"root","version":"1.0.0"}"#,
    );
    write(&root, "src/a.ts", "export const a = 1;\n");
    crate::support::monorepo::backdate(&root, 60).unwrap();
    let out = t.path().join("graph");
    let cache = t.path().join("machine-cache");
    let opts = GraphOptions {
        root: root.clone(),
        out: Some(out.clone()),
        cache_dir: Some(cache.clone()),
        threads: 2,
        ..Default::default()
    };
    let langs: Vec<Arc<dyn Language>> = vec![Arc::new(turborepo_trace_lang_js::JsLanguage)];
    let mut first = build(&opts, &langs).unwrap();
    first.wait_for_writes();
    for name in [
        cache_file::WALK,
        cache_file::OBS,
        cache_file::HASHES,
        cache_file::MANIFESTS,
    ] {
        assert!(cache.join(name).is_file(), "{name} missing in {cache:?}");
    }
    assert!(
        !out.join("cache").exists(),
        "wrote below the graph directory"
    );

    let second = build(&opts, &langs).unwrap();
    assert!(
        second.walk_cached,
        "the walk cache in the given directory was read"
    );
    drop(second);

    let g = Graph::open_with_cache(&out, &cache).unwrap();
    g.warm();
    drop(g);
    assert!(cache.join(cache_file::COMPOSED).is_file());
    assert!(cache.join(cache_file::TABLES).is_file());
    assert!(
        !out.join("cache").exists(),
        "wrote below the graph directory"
    );
}
