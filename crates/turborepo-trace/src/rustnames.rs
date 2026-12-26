//! Rust files in the names layer ([`crate::names`]): what the query side knows
//! about a Rust file from its path. The names themselves are a fact the Rust
//! plugin records when the file is traced (`turborepo_trace_lang_rust::names`:
//! the strings of the file by the predicate every language shares, where
//! `CARGO_MANIFEST_DIR` goes, the working directory for a file with tests and
//! for `std::env::current_dir`).

#[cfg(feature = "rust")]
use turborepo_scm::GitBase;
use turborepo_trace_graph::{Engine, GraphView, NodeId, NodeSet, RefKind};
use turborepo_trace_store::Graph;

/// An edit confined to `#[cfg(test)]` changes the unit-test build, not the
/// library that downstream crates link. A reader of the file as data
/// observes the bytes, however, so it starts an ordinary walk of its own.
#[cfg(feature = "rust")]
pub(crate) fn scope_test_edits<V: GraphView>(
    root: &std::path::Path,
    engine: &Engine<'_, V>,
    base: &GitBase,
    changes: &mut turborepo_trace_graph::ChangeSet,
) {
    use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};
    use turborepo_trace_graph::ChangeKind;
    use turborepo_trace_lang_rust::names::only_test_module_changed;

    let g = engine.graph();
    let Some(read_base) = base.reader() else {
        return;
    };
    // Bound each revision as a batch, not just individual files. Only ask
    // Git about files that can actually use the test-only walk.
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
        let Ok(text) = read_regular_file_bounded(root.join(path), remaining) else {
            continue;
        };
        remaining -= text.len() as u64;
        if text.contains("#[cfg(test)]") {
            candidates.push((path, n, text));
            if candidates.len() == 64 {
                break;
            }
        }
    }
    let paths: Vec<_> = candidates.iter().map(|(path, _, _)| *path).collect();
    if !base.blobs_fit(&paths, MAX_CONFIG_FILE_BYTES) {
        return;
    }
    base.preload(&paths);
    for (path, n, text) in candidates {
        let Some(old) = read_base(path).and_then(|bytes| String::from_utf8(bytes).ok()) else {
            continue;
        };
        if old.len() as u64 > MAX_CONFIG_FILE_BYTES || !only_test_module_changed(&old, &text) {
            continue;
        }
        // The source also records itself as a resolution input. Do not
        // turn that same edit back into an ordinary whole-file seed.
        changes.spared.push((path.to_owned(), vec![n]));
        let (readers, attrs) = engine.reverse().neighbors(n);
        for (&reader, attr) in readers.iter().zip(attrs) {
            // The test-only walk already follows embeds. Seeding a guarded
            // embed here would turn its reader into a production change.
            if attr.kind() == RefKind::Embed && attr.is_test() {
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
        changes.test_only.insert(n);
    }
}

/// A test target compiles its own module tree with `cfg(test)`. A package
/// dependency (including the same package's library) is compiled without it.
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

/// Files whose computed reads are *all* test-only. An unresolved reference
/// still has an edge with its flags and byte span. Missing or ambiguous
/// provenance must not hide a production read in the same file.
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

/// The Rust files that only a test build has: every declaration that makes
/// one a module is behind `#[cfg(test)]` (`#[cfg(test)] mod tests;` and the
/// modules such a file declares in turn). The file does not say so itself,
/// its declaration does: the edge is marked
/// (`turborepo_trace_graph::EdgeAttr::is_test`). A crate that depends on the
/// file's crate is built without it, so its names count like those of an
/// inline `#[cfg(test)]` module: for the tests of its own crate.
///
/// A module edge is `mod` (and `include!`, which records one). `include_str!`
/// and `include_bytes!` are text embeds: they do not declare the target as a
/// module, so a test that embeds a library root does not make that root
/// test-only. Cargo's library, binary and build-script roots are seeds of a
/// non-test build even when another file references them.
pub(crate) fn test_modules<V: GraphView>(engine: &Engine<'_, V>) -> NodeSet {
    let g = engine.graph();
    let fwd = engine.forward();
    let count = g.node_count();
    let module = |a: turborepo_trace_graph::EdgeAttr| a.kind() == RefKind::Mod;
    // The files that some declaration makes a module.
    let mut declared = NodeSet::new(count);
    for n in 0..count {
        let (targets, attrs) = fwd.neighbors(NodeId(n));
        for (&t, &a) in targets.iter().zip(attrs) {
            if module(a) && t != n {
                declared.insert(NodeId(t));
            }
        }
    }
    // Those a build without tests has: from files nothing declares, and from
    // Cargo's production target roots even when a test references them, over
    // the declarations that are not behind `#[cfg(test)]`.
    let mut live = NodeSet::new(count);
    let mut todo: Vec<u32> = Vec::new();
    for n in 0..count {
        let id = NodeId(n);
        // A linked library or build script can have a custom path. Cargo's
        // package edge still identifies it even if a test also declares it.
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

/// Whether `n` is a Cargo library, binary or build-script root of its crate.
/// Integration tests, benches and examples are crate roots of their own and
/// are not part of a dependent crate's build.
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

/// [`crate_dir`] for any [`GraphView`], so the query side can seed liveness
/// without the store.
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

/// The directory of the crate of the Rust file `n`: what `CARGO_MANIFEST_DIR`
/// is in it, and where `cargo test` runs its tests. `None`: not a Rust file.
///
/// It is the nearest directory at or above the file with a `Cargo.toml` in the
/// graph, else the root of the file's package. A file that a crate takes from
/// below another manifest (`#[path]` into a nested package) is given that
/// manifest's directory.
pub(crate) fn crate_dir(g: &Graph, n: NodeId) -> Option<String> {
    crate_dir_of(g, n)
}

/// The path of the manifest in the directory `dir` (`""`: the root).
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
        // `#[cfg(test)] mod tests;`, and what that file declares in turn.
        edge(parse, tests, attr(RefKind::Mod).test());
        edge(tests, cases, attr(RefKind::Mod));
        edge(tests, data, attr(RefKind::Embed));
        // Declared for tests in one place and for every build in another.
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
        // A test embeds the production root as text. `include!` would also record
        // a test-only `mod` edge; neither makes the root test-only.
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
