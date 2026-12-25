//! Small helpers shared by the parsers.

/// Maps keyed by lockfile content. The standard hasher is randomly seeded, so a
/// crafted lockfile cannot flood a fixed-seed hash table.
pub(crate) type FxHashMap<K, V> = std::collections::HashMap<K, V>;

/// Packages in one lockfile. Above this, parsing fails closed.
pub(crate) const MAX_PACKAGES: usize = 500_000;
/// Dependency edges in one lockfile.
pub(crate) const MAX_EDGES: usize = 4_000_000;

/// Whether `packages` and `edges` fit the parse budget.
pub(crate) fn within_parse_budget(packages: usize, edges: usize) -> bool {
    packages <= MAX_PACKAGES && edges <= MAX_EDGES
}
