pub(crate) type FxHashMap<K, V> = std::collections::HashMap<K, V>;

pub(crate) const MAX_PACKAGES: usize = 500_000;
pub(crate) const MAX_EDGES: usize = 4_000_000;

pub(crate) fn within_parse_budget(packages: usize, edges: usize) -> bool {
    packages <= MAX_PACKAGES && edges <= MAX_EDGES
}
