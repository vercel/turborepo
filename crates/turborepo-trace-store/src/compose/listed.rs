use turborepo_trace_core::glob::{expand_braces, is_glob, split_static_prefix};
use turborepo_trace_graph::{Adjacency, EdgeAttr, NodeId, RefFlags, RefKind};

use super::Graph;

pub(super) const LISTED_LINK: u32 = 1 << 30;

pub(super) fn listed_attr() -> EdgeAttr {
    EdgeAttr::new(
        RefKind::Import,
        turborepo_trace_graph::Phase::Runtime,
        RefFlags::LISTED,
    )
}

pub(super) fn unplaced(path: &str) -> bool {
    path.split('/').any(|c| {
        c.contains('`')
            || c.match_indices('$').any(|(i, _)| {
                c[i + 1..]
                    .chars()
                    .next()
                    .is_some_and(|n| n == '{' || n == '(' || n == '_' || n.is_ascii_alphanumeric())
            })
    })
}

pub(super) fn names_output(pattern: &str, rel: &str, out_pattern: Option<&str>) -> bool {
    let mut at = rel.trim_end_matches('/').to_owned();
    if let Some(op) = out_pattern {
        let (prefix, _) = split_static_prefix(op);
        if !prefix.is_empty() {
            if !at.is_empty() {
                at.push('/');
            }
            at.push_str(prefix);
        }
    }
    if at.is_empty() {
        return true;
    }
    let name = at.rsplit('/').next().unwrap_or(&at);
    expand_braces(pattern).iter().any(|alt| {
        let alt = alt.strip_prefix("./").unwrap_or(alt);
        let (prefix, _) = split_static_prefix(alt);
        let leads_in = !prefix.is_empty()
            && (prefix == at
                || prefix
                    .strip_prefix(at.as_str())
                    .is_some_and(|r| r.starts_with('/')));
        leads_in || alt.split('/').any(|seg| seg == name && !is_glob(seg))
    })
}

impl Graph {
    pub(super) fn mark_byte_reads(&mut self, produced: &[u32]) {
        let n = self.nodes.len();
        let (off, to, attrs) = self.fwd.parts();
        let regenerated = |t: usize| produced.binary_search(&(t as u32)).is_ok();
        let bit = (RefFlags::BYTES.bits() as u16) << 8;
        let mut marked: Vec<EdgeAttr> = attrs.to_vec();
        let mut any = false;
        for i in 0..n {
            if self.is_pseudo(i) {
                continue;
            }
            for k in off[i] as usize..off[i + 1] as usize {
                let t = to[k] as usize;
                if matches!(marked[k].kind(), RefKind::FsRead | RefKind::FsReadDir)
                    && !marked[k].flags().contains(RefFlags::LOCATED)
                    && !self.is_pseudo(t)
                    && !regenerated(t)
                {
                    marked[k] = EdgeAttr(marked[k].0 | bit);
                    any = true;
                }
            }
        }
        if any {
            let (off, to) = (off.to_vec(), to.to_vec());
            self.fwd = Adjacency::from_parts(off, to, marked);
        }
    }

    /// The number of traversal edges carrying `flag` (tests, statistics).
    pub fn flagged_edges(&self, flag: RefFlags) -> usize {
        (0..self.nodes.len() as u32)
            .map(|i| {
                self.fwd
                    .neighbors(NodeId(i))
                    .1
                    .iter()
                    .filter(|a| a.flags().contains(flag))
                    .count()
            })
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::names_output;

    #[test]
    fn a_listing_names_an_output_by_its_literal_path_or_name() {
        assert!(names_output("dist/**/*.js", "dist", None));
        assert!(names_output(".next/types/**/*.ts", ".next", None));
        assert!(!names_output("**/*.ts", "", Some(".next/types/**")));
        assert!(names_output(".next/types/**/*.ts", "", Some(".next/**")));
        assert!(names_output(
            "packages/ui/dist/*.js",
            "packages/ui",
            Some("dist/**")
        ));
        assert!(names_output("**/dist/*.js", "packages/ui/dist", None));
        assert!(names_output(
            "*/*/dist/index.{js,mjs}",
            "packages/ui",
            Some("dist/**")
        ));
        assert!(names_output(
            "src/generated/client.ts",
            "src/generated/client.ts",
            None
        ));
        assert!(!names_output("**", "$OUT/pnpm-workspace.yaml", None));
        assert!(!names_output("*/*", "packages/ui", Some("dist/**")));
        assert!(!names_output(
            "*/*/package.json",
            "packages/ui",
            Some("dist/**")
        ));
        assert!(!names_output("**/*.ts", "packages/ui/dist", None));
        assert!(!names_output("src/**/*.ts", "src/generated", None));
        assert!(!names_output("packages/ui/*", "packages/ui/dist", None));
        assert!(!names_output("**/__mocks__/**", "packages/ui/dist", None));
        assert!(!names_output("packages/*/src/**", "packages/ui/dist", None));
    }
}
