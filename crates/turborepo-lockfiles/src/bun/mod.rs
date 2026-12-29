mod data;
mod de;
mod emit;
mod id;
mod index;
mod lockfile;
mod parse;
mod resolve;
mod ser;
mod subgraph;
#[cfg(test)]
mod test;
mod types;

pub use data::BunLockfile;
pub(crate) use data::Error;
use id::PossibleKeyIter;
use index::PackageIndex;
pub(crate) use types::{PackageIdent, PackageKey, VersionSpec};

type Map<K, V> = std::collections::BTreeMap<K, V>;
type BTreeSet<T> = std::collections::BTreeSet<T>;

pub(super) const MAX_INSTALL_DEPTH: usize = 256;
pub(super) const MAX_RESOLVE_STEPS: usize = 2_000_000;

pub(super) use data::{BunLockfileData, LockfileVersion, PackageEntry, PackageInfo, RootInfo};
#[cfg(test)]
pub(super) use data::{OverrideValue, WorkspaceEntry};

pub(crate) fn is_git_or_github_package(ident: &str) -> bool {
    ident.contains("@git+") || ident.contains("@github:")
}

pub(crate) fn is_tarball_or_url_package(ident: &str) -> bool {
    ident.contains("@https://") || ident.contains("@http://")
}
