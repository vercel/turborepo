//! Rust files in the names layer ([`crate::names`]): what the query side knows
//! about a Rust file from its path. The names themselves are a fact the Rust
//! plugin records when the file is traced (`turborepo_trace_lang_rust::names`:
//! the strings of the file by the predicate every language shares, where
//! `CARGO_MANIFEST_DIR` goes, the working directory for a file with tests and
//! for `std::env::current_dir`).

use turborepo_trace_graph::{Engine, GraphView, NodeId, NodeSet, RefKind};
use turborepo_trace_store::Graph;

/// The Rust files that only a test build has: every declaration that makes
/// one a module is behind `#[cfg(test)]` (`#[cfg(test)] mod tests;` and the
/// modules such a file declares in turn). The file does not say so itself,
/// its declaration does: the edge is marked
/// (`turborepo_trace_graph::EdgeAttr::is_test`). A crate that depends on the
/// file's crate is built without it, so its names count like those of an
/// inline `#[cfg(test)]` module: for the tests of its own crate.
pub(crate) fn test_modules<V: GraphView>(engine: &Engine<'_, V>) -> NodeSet {
    let g = engine.graph();
    let fwd = engine.forward();
    let count = g.node_count();
    let module =
        |a: turborepo_trace_graph::EdgeAttr| matches!(a.kind(), RefKind::Mod | RefKind::Embed);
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
    // Those a build without tests has: from the files nothing declares (crate
    // roots), over the declarations that are not behind `#[cfg(test)]`.
    let mut live = NodeSet::new(count);
    let mut todo: Vec<u32> = (0..count)
        .filter(|&n| !declared.contains(NodeId(n)))
        .collect();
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

/// The directory of the crate of the Rust file `n`: what `CARGO_MANIFEST_DIR`
/// is in it, and where `cargo test` runs its tests. `None`: not a Rust file.
///
/// It is the nearest directory at or above the file with a `Cargo.toml` in the
/// graph, else the root of the file's package. A file that a crate takes from
/// below another manifest (`#[path]` into a nested package) is given that
/// manifest's directory.
pub(crate) fn crate_dir(g: &Graph, n: NodeId) -> Option<String> {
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
    fn the_manifest_of_a_directory() {
        assert_eq!(manifest_in(""), "Cargo.toml");
        assert_eq!(manifest_in("crates/a"), "crates/a/Cargo.toml");
    }
}
