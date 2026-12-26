//! Port of pnpm `next_format/read/unbound.rs`: the peers declared below a
//! snapshot that nothing binds, which v9 `transitivePeerDependencies` lists
//! beside the bound ones.

use std::collections::{BTreeSet, HashSet};

use super::{super::tarjan, Graph, Sid};
use crate::pnpm::NextFormatError;

pub(in crate::pnpm::data::next) struct UnboundPeers<'a> {
    below: Vec<HashSet<&'a str>>,
}

impl<'a> Graph<'_, 'a> {
    pub(crate) fn unbound_peers(&self) -> Result<UnboundPeers<'a>, NextFormatError> {
        let own: Vec<Vec<&'a str>> = (0..self.keys.len())
            .map(|sid| self.own_unbound_peers(sid))
            .collect();
        let order = tarjan::components(
            self.keys.len(),
            |sid| self.children[sid].iter().map(|&(_, child)| child).collect(),
            |_| true,
        );
        let mut budget = Budget::of(self);
        let mut below: Vec<HashSet<&'a str>> = vec![HashSet::new(); self.keys.len()];
        for component in &order.components {
            let mut set: HashSet<&'a str> = HashSet::new();
            for &member in component {
                budget.charge(own[member].len())?;
                set.extend(own[member].iter().copied());
                let outside = self.children[member]
                    .iter()
                    .map(|&(_, child)| child)
                    .filter(|child| {
                        order.component_of.get(child) != order.component_of.get(&member)
                    });
                for child in outside {
                    budget.charge(below[child].len())?;
                    set.extend(below[child].iter().copied());
                }
            }
            budget.charge(component.len().saturating_mul(set.len()))?;
            for &member in component {
                below[member].clone_from(&set);
            }
        }
        Ok(UnboundPeers { below })
    }

    pub(crate) fn unbound_below(&self, sid: Sid, unbound: &UnboundPeers<'a>) -> BTreeSet<&'a str> {
        let declared = &self.doc.packages[self.slots[sid].0].peer_ranges;
        unbound.below[sid]
            .iter()
            .copied()
            .filter(|name| !declared.contains_key(name))
            .collect()
    }

    fn own_unbound_peers(&self, sid: Sid) -> Vec<&'a str> {
        let declared = &self.doc.packages[self.slots[sid].0].peer_ranges;
        let entry = self.entry(sid);
        let satisfied = |name: &str| {
            [
                &entry.peer_dependencies,
                &entry.dependencies,
                &entry.optional_dependencies,
            ]
            .into_iter()
            .flatten()
            .any(|map| map.contains_key(name))
        };
        declared
            .keys()
            .copied()
            .filter(|name| !satisfied(name))
            .collect()
    }
}

/// Every snapshot of a peer cycle lists the peers the whole cycle leaves
/// unbound, so a document of linear size restores to a model whose unbound peer
/// entries grow with its square. Each entry the inference appends or copies is
/// charged against a budget that grows with the document, so a cycle wide
/// enough to exhaust memory is refused instead.
struct Budget {
    limit: usize,
    spent: usize,
}

/// Unbound peer entries the inference may record per snapshot, edge and
/// declared peer of the document it reads. Every pnpm v13 lockfile in
/// `lockfile-tests/fixtures` spends under a hundredth of it.
const EXPANSION_BUDGET_FACTOR: usize = 32;

impl Budget {
    fn of(graph: &Graph<'_, '_>) -> Self {
        let edges: usize = graph.children.iter().map(Vec::len).sum();
        let declared: usize = graph
            .doc
            .packages
            .iter()
            .map(|package| package.peer_ranges.len())
            .sum();
        Budget {
            limit: graph
                .keys
                .len()
                .saturating_add(edges)
                .saturating_add(declared)
                .saturating_add(1)
                .saturating_mul(EXPANSION_BUDGET_FACTOR),
            spent: 0,
        }
    }

    fn charge(&mut self, entries: usize) -> Result<(), NextFormatError> {
        self.spent = self.spent.saturating_add(entries);
        if self.spent <= self.limit {
            return Ok(());
        }
        Err(NextFormatError::UnboundPeerExpansion {
            spent: self.spent,
            limit: self.limit,
        })
    }
}
