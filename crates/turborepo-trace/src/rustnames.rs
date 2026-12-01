//! Rust files in the names layer ([`crate::names`]): what the query side knows
//! about a Rust file from its path. The names themselves are a fact the Rust
//! plugin records when the file is traced (`turborepo_trace_lang_rust::names`:
//! the strings of the file by the predicate every language shares, where
//! `CARGO_MANIFEST_DIR` goes, the working directory for a file with tests and
//! for `std::env::current_dir`).

use turborepo_trace_graph::{GraphView, NodeId};
use turborepo_trace_store::Graph;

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
    fn the_manifest_of_a_directory() {
        assert_eq!(manifest_in(""), "Cargo.toml");
        assert_eq!(manifest_in("crates/a"), "crates/a/Cargo.toml");
    }
}
