use turborepo_trace_graph::{
    EdgeAttr, GraphView, NodeId, Patch, Phase, RefFlags, RefKind,
    barrel::mocks::{TAG_HAZARD, TAG_INDEX, TAG_MODULE},
};

use super::{Graph, NONE};
use crate::shard::kind;

const MARK: &str = "mock:";

const MANUAL: &str = "mock:manual ";

impl Graph {
    /// The edges from mocked modules to the manual mocks that files other than
    /// tests register for them (see the module documentation), and their
    /// number. Apply it with [`turborepo_trace_graph::Patched`].
    ///
    /// The patch also tags what this pass over every node's markers finds, so
    /// that `affected` does not make the pass again on every call
    /// ([`turborepo_trace_graph::GraphView::tagged`]): the modules that get an
    /// edge, the files with a `mock:hazard` marker, and per module the
    /// files with its `mock:actual` marker.
    pub fn mock_patch(&self) -> (Patch, usize) {
        let mut patch = Patch::new();
        let mut edges = 0;
        let attr = EdgeAttr::new(RefKind::Require, Phase::Runtime, RefFlags::NONE);
        for (ni, node) in self.nodes.iter().enumerate() {
            if node.shard == NONE {
                continue;
            }
            let a = self.shards[node.shard as usize].get();
            if a.package.kind != kind::FIRST_PARTY {
                continue;
            }
            let file = NodeId(ni as u32);
            for e in self.out_edges(file) {
                if e.to.is_some() {
                    continue;
                }
                let Some(spec) = e.specifier.filter(|s| s.starts_with(MARK)) else {
                    continue;
                };
                if spec.starts_with("mock:hazard ") {
                    patch.tag(file, TAG_HAZARD);
                } else if spec.starts_with("mock:actual ") {
                    patch.tag(file, spec);
                }
                let Some((runner, mock, module)) = parse(spec) else {
                    continue;
                };
                let (Some(m), Some(mm)) = (self.node_by_path(module), self.node_by_path(mock))
                else {
                    continue;
                };
                patch.edge(
                    m,
                    mm,
                    attr,
                    &turborepo_trace_graph::barrel::mocks::lazy::label(runner, file),
                );
                patch.tag(m, TAG_MODULE);
                edges += 1;
            }
        }
        if !self.nodes.is_empty() {
            patch.tag(NodeId(0), TAG_INDEX);
        }
        (patch, edges)
    }

    /// [`Graph::mock_patch`] through the store's cache of derived layers
    /// ([`Graph::carried_patch`]). The last value: read from the cache.
    ///
    /// The layer reads what composition reads and nothing else: which files are
    /// first party, the specifiers of their unresolved edges (the markers),
    /// paths. No line, no span, no hash, no text of a file. So the layer of
    /// the snapshot before an edit that kept the composed graph is this
    /// graph's whatever files changed, and the pass over every edge is not
    /// made again.
    pub fn mock_patch_cached(&self) -> (Patch, usize, bool) {
        let (patch, meta, kept) = self.carried_patch(
            crate::cache_file::DERIVED_MOCKS,
            4,
            |_, _| true,
            || {
                let (p, n) = self.mock_patch();
                (p, vec![n as u64])
            },
        );
        (
            patch,
            meta.first().copied().unwrap_or(0) as usize,
            kept != super::Kept::Computed,
        )
    }
}

pub(crate) fn manual_marker(fw: &str, mock: &str, module: &str) -> String {
    format!(
        "mock:manual {fw} {}:{} {}:{}",
        mock.len(),
        mock,
        module.len(),
        module
    )
}

fn take_counted(s: &str) -> Option<(&str, &str)> {
    let (n, rest) = s.split_once(':')?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: usize = n.parse().ok()?;
    if n > rest.len() || !rest.is_char_boundary(n) {
        return None;
    }
    Some((&rest[..n], &rest[n..]))
}

fn parse(spec: &str) -> Option<(&str, &str, &str)> {
    let rest = spec.strip_prefix(MANUAL)?;
    let (runner, rest) = rest.split_once(' ')?;
    if runner.is_empty() {
        return None;
    }
    if let Some((mock, rest)) = take_counted(rest) {
        let rest = rest.strip_prefix(' ')?;
        let (module, rest) = take_counted(rest)?;
        if rest.is_empty() {
            return Some((runner, mock, module));
        }
        return None;
    }
    if rest.matches(" for ").count() != 1 {
        return None;
    }
    let (mock, module) = rest.split_once(" for ")?;
    if mock.is_empty() || module.is_empty() {
        return None;
    }
    Some((runner, mock, module))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_parse() {
        assert_eq!(
            parse("mock:manual jest src/__mocks__/a b.ts for src/a b.ts"),
            Some(("jest", "src/__mocks__/a b.ts", "src/a b.ts"))
        );
        assert_eq!(
            parse(&manual_marker(
                "jest",
                "src/__mocks__/a for b.ts",
                "src/a for b.ts"
            )),
            Some(("jest", "src/__mocks__/a for b.ts", "src/a for b.ts"))
        );
        assert_eq!(
            parse("mock:manual jest src/__mocks__/a.ts for src/a for b.ts"),
            None
        );
        assert_eq!(parse("mock:actual src/a.ts"), None);
        assert_eq!(parse("mock:manual jest src/a.ts"), None);
    }
}
