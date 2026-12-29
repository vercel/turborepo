#[cfg(feature = "rust")]
use turborepo_scm::GitBase;
use turborepo_trace_graph::{Engine, GraphView, NodeId, NodeSet, RefKind};
use turborepo_trace_store::Graph;

#[cfg(feature = "rust")]
pub(crate) fn scope_source_edits<V: GraphView>(
    root: &std::path::Path,
    engine: &Engine<'_, V>,
    base: &GitBase,
    changes: &mut turborepo_trace_graph::ChangeSet,
    graph: &Graph,
    probe_env: Option<&turborepo_repository::toolchain::ProbeEnv>,
) {
    use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};
    use turborepo_trace_graph::{ChangeKind, SourceEdit};
    use turborepo_trace_lang_rust::names::{only_test_module_changed, runtime_equivalent};

    let g = engine.graph();
    let Some(read_base) = base.reader() else {
        return;
    };
    let targets = graph.tests(Some("cargo-test"));
    let links = base.links_at_base();
    let mut remaining = MAX_CONFIG_FILE_BYTES;
    let mut candidates = Vec::new();
    for c in &changes.files {
        if c.kind != ChangeKind::Modified || !c.path.ends_with(".rs") {
            continue;
        }
        let path = c.path.as_str();
        let Some(n) = g.node_by_path(path) else {
            continue;
        };
        // An arbitrary .rs fixture is data until Cargo or a module edge
        // identifies it as a source input.
        if g.lang(n) != Some("rust")
            || (!production_target_root(g, n)
                && !targets.contains(&n)
                && !engine
                    .reverse()
                    .neighbors(n)
                    .1
                    .iter()
                    .any(|edge| edge.kind() == RefKind::Mod))
        {
            continue;
        }
        if links.iter().any(|link| link == path) {
            continue;
        }
        let Ok(text) = read_regular_file_bounded(root.join(path), remaining) else {
            continue;
        };
        remaining -= text.len() as u64;
        candidates.push((path, n, text));
        if candidates.len() == 512 {
            break;
        }
    }
    let paths: Vec<_> = candidates.iter().map(|(path, _, _)| *path).collect();
    if !base.blobs_fit(&paths, MAX_CONFIG_FILE_BYTES) {
        return;
    }
    if paths.is_empty() {
        return;
    }
    base.preload(&paths);
    let observations = Observations::new(graph, engine);
    let mut doc_lints = std::collections::HashMap::new();
    let compiler_flags = std::cell::LazyCell::new(|| compiler_enforces_docs(root, probe_env));
    for (path, n, text) in candidates {
        let Some(old) = read_base(path).and_then(|bytes| String::from_utf8(bytes).ok()) else {
            continue;
        };
        if old.len() as u64 > MAX_CONFIG_FILE_BYTES {
            continue;
        }
        let (readers, attrs) = engine.reverse().neighbors(n);
        let test_reader = readers
            .iter()
            .zip(attrs)
            .any(|(_, attr)| attr.kind() == RefKind::Embed && attr.is_test());
        if ["///", "//!", "/**", "/*!"]
            .iter()
            .any(|marker| old.contains(marker) || text.contains(marker))
        {
            let Some(dir) = crate_dir_of(g, n) else {
                continue;
            };
            if *compiler_flags
                || observations.docs.contains(&g.package(n))
                || *doc_lints
                    .entry(dir.clone())
                    .or_insert_with(|| cargo_enforces_docs(root, g, &dir))
            {
                continue;
            }
        }
        let local_type = |module: &str, name: &str| {
            if module.is_empty()
                || !module
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return false;
            }
            let Some((parent, _)) = path.rsplit_once('/') else {
                return false;
            };
            let sibling = format!("{parent}/{module}.rs");
            let Some(id) = g.node_by_path(&sibling) else {
                return false;
            };
            g.package(id) == g.package(n)
                && observations
                    .types
                    .get(&id)
                    .is_some_and(|names| names.contains(name))
                && {
                    let (parents, attrs) = engine.reverse().neighbors(n);
                    parents.iter().zip(attrs).any(|(&parent, attr)| {
                        attr.kind() == RefKind::Mod
                            && !observations.remapped.contains(&NodeId(parent))
                            && g.out_edges(NodeId(parent))
                                .any(|e| e.kind() == RefKind::Mod && e.to == Some(id))
                    })
                }
        };
        let effect = if old != text
            && (runtime_equivalent(&old, &text)
                || (!observations.sensitive.contains(&g.package(n))
                    && turborepo_trace_lang_rust::names::test_equivalent(&old, &text, &local_type)))
        {
            // A test-only reader observes the bytes in its test build; keep
            // that seed in test scope instead of promoting it to production.
            if test_reader {
                SourceEdit::Tests
            } else {
                SourceEdit::Text
            }
        } else if targets.contains(&n)
            && !production_target_root(g, n)
            && !attrs
                .iter()
                .any(|a| matches!(a.kind(), RefKind::Mod | RefKind::Package))
            && turborepo_trace_lang_rust::functions::only_test_bodies_changed(&old, &text)
        {
            SourceEdit::TestBody
        } else if only_test_module_changed(&old, &text) {
            SourceEdit::Tests
        } else {
            continue;
        };
        changes.source_edits.insert(n, effect);
        changes.spared.push((path.to_owned(), vec![n]));
        for (&reader, attr) in readers.iter().zip(attrs) {
            if effect != SourceEdit::Text && attr.kind() == RefKind::Embed && attr.is_test() {
                continue;
            }
            // Updating an existing test body doesn't change membership of
            // any task glob. The actual harness remains a test seed.
            if effect == SourceEdit::TestBody && attr.kind() == RefKind::FsReadDir {
                continue;
            }
            if effect != SourceEdit::Tests && g.lang(NodeId(reader)) == Some("task-members") {
                continue;
            }
            if !matches!(attr.kind(), RefKind::Mod | RefKind::Package) {
                changes.seeds.push((
                    NodeId(reader),
                    turborepo_trace_graph::Cause::Modified {
                        path: path.to_owned(),
                    },
                ));
            }
        }
    }
}

#[cfg(feature = "rust")]
fn compiler_enforces_docs(
    root: &std::path::Path,
    probe_env: Option<&turborepo_repository::toolchain::ProbeEnv>,
) -> bool {
    use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};
    use turborepo_trace_lang_rust::manifest::{config_enforces_docs, flags_enforce_docs};
    let Ok(absolute) = turbopath::AbsoluteSystemPathBuf::try_from(root) else {
        return true;
    };
    let default_env = turborepo_repository::toolchain::ProbeEnv::default();
    let probe = probe_env.unwrap_or(&default_env);
    let enforced = |(key, value): (&str, &str)| {
        (key.ends_with("RUSTFLAGS") || key.ends_with("RUSTDOCFLAGS")) && flags_enforce_docs(value)
    };
    turborepo_cargo::has_external_cargo_config(&absolute, probe)
        || probe.vars().any(enforced)
        || turborepo_env::EnvironmentVariableMap::infer()
            .iter()
            .any(|(key, value)| enforced((key, value)))
        || [".cargo/config.toml", ".cargo/config"]
            .iter()
            .any(|config| {
                let path = root.join(config);
                if matches!(path.try_exists(), Ok(false)) {
                    return false;
                }
                read_regular_file_bounded(path, MAX_CONFIG_FILE_BYTES)
                    .map_or(true, |text| config_enforces_docs(&text))
            })
}

#[cfg(feature = "rust")]
fn cargo_enforces_docs(root: &std::path::Path, graph: &impl GraphView, dir: &str) -> bool {
    use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};
    let mut current = dir;
    let mut remaining = MAX_CONFIG_FILE_BYTES;
    loop {
        let path = manifest_in(current);
        if current == dir || graph.node_by_path(&path).is_some() {
            let Ok(text) = read_regular_file_bounded(root.join(&path), remaining) else {
                return true;
            };
            remaining -= text.len() as u64;
            if let Some(enforced) =
                turborepo_trace_lang_rust::manifest::enforces_docs(&text, current != dir)
            {
                return enforced;
            }
        }
        if current.is_empty() {
            return true;
        }
        current = current.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
}

#[cfg(feature = "rust")]
#[derive(Default)]
struct Observations {
    remapped: std::collections::HashSet<NodeId>,
    types: std::collections::HashMap<NodeId, std::collections::HashSet<String>>,
    sensitive: std::collections::HashSet<turborepo_trace_graph::PackageId>,
    docs: std::collections::HashSet<turborepo_trace_graph::PackageId>,
}

#[cfg(feature = "rust")]
impl Observations {
    fn new<V: GraphView>(graph: &Graph, engine: &Engine<'_, V>) -> Self {
        use std::collections::{HashMap, HashSet};

        use turborepo_trace_core::Fact;
        use turborepo_trace_lang_rust::names::Observer;
        let g = engine.graph();
        let mut result = Self::default();
        let mut callers = HashSet::new();
        let mut hooks = HashSet::new();
        let mut locations = HashSet::new();
        for (node, observation) in graph.map_facts(Observer::TAG, &|node, raw| {
            Some((node, Observer::decode(raw)?))
        }) {
            let package = g.package(node);
            match observation {
                Observer::Remapped => {
                    result.remapped.insert(node);
                }
                Observer::LocalType(name) => {
                    result.types.entry(node).or_default().insert(name);
                }
                Observer::Position => {
                    result.sensitive.insert(package);
                }
                Observer::Caller | Observer::Derive => {
                    callers.insert(package);
                }
                Observer::Hook => {
                    hooks.insert(node);
                }
                Observer::Location => {
                    locations.insert(node);
                }
                Observer::Docs => {
                    result.docs.insert(package);
                }
            }
        }
        // Cargo edges connect target roots. Group modules by package so a
        // sibling of the calling module can supply the observer too.
        let mut dependencies = HashMap::new();
        let mut dependents = HashMap::new();
        for from in (0..g.node_count()).map(NodeId) {
            if g.lang(from) != Some("rust") || g.is_external(from) {
                continue;
            }
            let (targets, attrs) = engine.forward().neighbors(from);
            for (&target, attr) in targets.iter().zip(attrs) {
                if !matches!(attr.kind(), RefKind::Mod | RefKind::Package) {
                    continue;
                }
                let (a, b) = (g.package(from), g.package(NodeId(target)));
                if a != b {
                    dependencies.entry(a).or_insert_with(HashSet::new).insert(b);
                    dependents.entry(b).or_insert_with(HashSet::new).insert(a);
                }
            }
        }
        // A caller-location helper observes its dependents. A panic hook
        // observes the dependencies of the consumer that installs it.
        let ancestors = |mut sites: HashSet<NodeId>| {
            let mut pending: Vec<_> = sites.iter().copied().collect();
            while let Some(id) = pending.pop() {
                let (readers, attrs) = engine.reverse().neighbors(id);
                for (&reader, attr) in readers.iter().zip(attrs) {
                    if attr.kind() == RefKind::Mod && sites.insert(NodeId(reader)) {
                        pending.push(NodeId(reader));
                    }
                }
            }
            sites
        };
        let panic_sites = ancestors(hooks)
            .intersection(&ancestors(locations))
            .map(|&id| g.package(id))
            .collect::<HashSet<_>>();
        for (mut seen, edges) in [(callers, dependents), (panic_sites, dependencies)] {
            let mut pending: Vec<_> = seen.iter().copied().collect();
            while let Some(package) = pending.pop() {
                for &next in edges.get(&package).into_iter().flatten() {
                    if seen.insert(next) {
                        pending.push(next);
                    }
                }
            }
            result.sensitive.extend(seen);
        }
        result
    }
}

pub(crate) fn target_modules<V: GraphView>(engine: &Engine<'_, V>, root: NodeId) -> NodeSet {
    let mut modules = engine.empty();
    modules.insert(root);
    let mut pending = vec![root];
    let edges = engine.forward();
    while let Some(file) = pending.pop() {
        let (targets, attrs) = edges.neighbors(file);
        for (&target, attr) in targets.iter().zip(attrs) {
            if matches!(attr.kind(), RefKind::Mod | RefKind::Embed)
                && modules.insert(NodeId(target))
            {
                pending.push(NodeId(target));
            }
        }
    }
    modules
}

pub(crate) fn test_readers<V: GraphView>(
    engine: &Engine<'_, V>,
    opts: &turborepo_trace_graph::AffectedOptions,
    test_modules: &NodeSet,
) -> NodeSet {
    use turborepo_trace_graph::Disposition;
    let g = engine.graph();
    let mut readers = engine.empty();
    for n in engine.named_sites(opts) {
        if !g.path(n).ends_with(".rs") {
            continue;
        }
        if test_modules.contains(n) {
            readers.insert(n);
            continue;
        }
        let mut tests = std::collections::HashMap::new();
        for e in g.out_edges(n) {
            if let Some(span) = e.span {
                *tests.entry(span).or_insert(true) &= e.attr.is_test();
            }
        }
        if g.uncertainties(n)
            .filter(|u| engine.disposition_of(n, u, opts) == Disposition::Named)
            .all(|u| u.span.is_some_and(|span| tests.get(&span) == Some(&true)))
        {
            readers.insert(n);
        }
    }
    readers
}

pub(crate) fn test_modules<V: GraphView>(engine: &Engine<'_, V>) -> NodeSet {
    let g = engine.graph();
    let fwd = engine.forward();
    let count = g.node_count();
    let module = |a: turborepo_trace_graph::EdgeAttr| a.kind() == RefKind::Mod;
    let mut declared = NodeSet::new(count);
    for n in 0..count {
        let (targets, attrs) = fwd.neighbors(NodeId(n));
        for (&t, &a) in targets.iter().zip(attrs) {
            if module(a) && t != n {
                declared.insert(NodeId(t));
            }
        }
    }
    let mut live = NodeSet::new(count);
    let mut todo: Vec<u32> = Vec::new();
    for n in 0..count {
        let id = NodeId(n);
        let linked = declared.contains(id)
            && engine
                .reverse()
                .neighbors(id)
                .1
                .iter()
                .any(|a| a.kind() == RefKind::Package);
        if linked || production_target_root(g, id) {
            if declared.contains(id) {
                live.insert(id);
            }
            todo.push(n);
        } else if !declared.contains(id) {
            todo.push(n);
        }
    }
    while let Some(n) = todo.pop() {
        let (targets, attrs) = fwd.neighbors(NodeId(n));
        for (&t, &a) in targets.iter().zip(attrs) {
            if module(a) && !a.is_test() && declared.contains(NodeId(t)) && live.insert(NodeId(t)) {
                todo.push(t);
            }
        }
    }
    NodeSet::from_iter_in(
        count,
        declared
            .iter()
            .filter(|&n| !live.contains(n) && g.path(n).ends_with(".rs")),
    )
}

fn production_target_root<V: GraphView>(g: &V, n: NodeId) -> bool {
    let Some(dir) = crate_dir_of(g, n) else {
        return false;
    };
    let path = g.path(n);
    let rel = if dir.is_empty() {
        path
    } else {
        let Some(rest) = path
            .strip_prefix(dir.as_str())
            .and_then(|r| r.strip_prefix('/'))
        else {
            return false;
        };
        rest
    };
    match rel {
        "src/lib.rs" | "src/main.rs" | "build.rs" => true,
        _ => {
            let Some(rest) = rel.strip_prefix("src/bin/") else {
                return false;
            };
            (!rest.is_empty() && !rest.contains('/') && rest.ends_with(".rs"))
                || (rest.ends_with("/main.rs") && rest.matches('/').count() == 1)
        }
    }
}

fn crate_dir_of<V: GraphView>(g: &V, n: NodeId) -> Option<String> {
    let path = g.path(n);
    if !path.ends_with(".rs") {
        return None;
    }
    let mut dir = path.rsplit_once('/').map_or("", |x| x.0);
    loop {
        if g.node_by_path(&manifest_in(dir)).is_some() {
            return Some(dir.to_owned());
        }
        if dir.is_empty() {
            break;
        }
        dir = dir.rsplit_once('/').map_or("", |x| x.0);
    }
    Some(
        g.package_info(g.package(n))
            .root
            .trim_matches('/')
            .to_owned(),
    )
}

pub(crate) fn crate_dir(g: &Graph, n: NodeId) -> Option<String> {
    crate_dir_of(g, n)
}

fn manifest_in(dir: &str) -> String {
    if dir.is_empty() {
        "Cargo.toml".to_owned()
    } else {
        format!("{dir}/Cargo.toml")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_files_that_only_a_test_build_has() {
        use turborepo_trace_graph::{EdgeAttr, MemGraph, RefFlags};
        let mut b = MemGraph::builder();
        let lib = b.file("a/src/lib.rs");
        let parse = b.file("a/src/parse.rs");
        let tests = b.file("a/src/parse/tests.rs");
        let cases = b.file("a/src/parse/tests/cases.rs");
        let shared = b.file("a/src/shared.rs");
        let data = b.file("a/src/parse/tests/data.json");
        let attr = |kind: RefKind| EdgeAttr::new(kind, kind.default_phase(), RefFlags::NONE);
        let mut edge = |from, to, attr: EdgeAttr| {
            b.add_edge_raw(from, Some(to), attr, 0, None, None);
        };
        edge(lib, parse, attr(RefKind::Mod));
        edge(parse, tests, attr(RefKind::Mod).test());
        edge(tests, cases, attr(RefKind::Mod));
        edge(tests, data, attr(RefKind::Embed));
        edge(parse, shared, attr(RefKind::Mod).test());
        edge(lib, shared, attr(RefKind::Mod));
        let g = b.build().unwrap();
        let engine = Engine::new(&g);
        let only: Vec<&str> = test_modules(&engine).iter().map(|n| g.path(n)).collect();
        assert_eq!(only, ["a/src/parse/tests.rs", "a/src/parse/tests/cases.rs"]);
    }

    #[test]
    fn an_embedded_library_root_stays_in_the_production_build() {
        use turborepo_trace_graph::{EdgeAttr, MemGraph, Phase, RefFlags};
        let mut b = MemGraph::builder();
        let loader = b.package("loader", None, "loader");
        let report = b.package("report", None, "report");
        let other = b.package("other", None, "other");
        b.add_file("loader/Cargo.toml", loader, None, false);
        b.add_file("report/Cargo.toml", report, None, false);
        b.add_file("other/Cargo.toml", other, None, false);
        let lib = b.add_file("loader/src/lib.rs", loader, Some("rust"), false);
        let parse = b.add_file("loader/src/parse.rs", loader, Some("rust"), false);
        let tests = b.add_file("loader/src/parse/tests.rs", loader, Some("rust"), false);
        let embed = b.add_file("other/tests/embed.rs", other, Some("rust"), false);
        let dep = b.add_file("report/src/lib.rs", report, Some("rust"), false);
        let attr = |kind: RefKind| EdgeAttr::new(kind, kind.default_phase(), RefFlags::NONE);
        b.add_edge_raw(lib, Some(parse), attr(RefKind::Mod), 0, None, None);
        b.add_edge_raw(parse, Some(tests), attr(RefKind::Mod).test(), 0, None, None);
        b.add_edge_raw(
            embed,
            Some(lib),
            EdgeAttr::new(RefKind::Embed, Phase::Build, RefFlags::NONE),
            0,
            None,
            None,
        );
        b.add_edge_raw(embed, Some(lib), attr(RefKind::Mod).test(), 0, None, None);
        let custom = b.add_file("other/custom.rs", other, Some("rust"), false);
        b.add_edge_raw(
            embed,
            Some(custom),
            attr(RefKind::Mod).test(),
            0,
            None,
            None,
        );
        b.add_edge_raw(dep, Some(custom), attr(RefKind::Package), 0, None, None);
        let g = b.build().unwrap();
        let engine = Engine::new(&g);
        let only: Vec<&str> = test_modules(&engine).iter().map(|n| g.path(n)).collect();
        assert_eq!(only, ["loader/src/parse/tests.rs"]);
        assert!(production_target_root(&g, lib));
        assert!(!production_target_root(&g, embed));
    }

    #[test]
    fn the_manifest_of_a_directory() {
        assert_eq!(manifest_in(""), "Cargo.toml");
        assert_eq!(manifest_in("crates/a"), "crates/a/Cargo.toml");
    }
}
