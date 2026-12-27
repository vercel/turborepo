//! Package manager lockfile parsing, analysis, and serialization
//!
//! Parsing and analysis are used to track which external packages a workspace
//! package depends on. This allows Turborepo to not perform a global
//! invalidation on a lockfile change, but instead only the packages which
//! depend on the changed external packages.
//!
//! Serialization is exclusively used by `turbo prune` and is far more error
//! prone than deserialization and analysis.

#![deny(clippy::all)]
#![allow(clippy::disallowed_macros)]
// the pest proc macro adds an empty doc comment.
#![allow(clippy::empty_docs)]

mod berry;
mod bun;
mod cargo;
mod closure_dp;
pub mod diff;
mod error;
pub mod js;
mod npm;
mod pnpm;
mod uv;
mod vlt;
mod yarn1;

use std::{
    any::Any,
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

pub use berry::*;
pub use bun::BunLockfile;
pub use cargo::{
    CargoExternalClosures, Error as CargoLockError, PrunedCargoLock,
    cargo_external_closure_indices, cargo_external_closures, cargo_prune_lock,
};
use dashmap::DashMap;
pub use diff::{
    AffectedPackages, ChangedFields, DirectDep, DirectDepChange, ImporterDiff, ImporterStatus,
    LockDiff, LockfileView, PackageChange, VersionChange, diff, diff_views, view,
};
pub use error::Error;
pub use js::{JsLockfileKind, detect_js, parse_js, parse_js_named};
pub use npm::*;
pub use pnpm::PnpmLockfile;
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use serde::Serialize;
use turbopath::RelativeUnixPathBuf;
pub use uv::{
    Error as UvLockError, PrunedUvLock, UvPackageKey, changed_package_names as uv_changed_packages,
    uv_package_keys, uv_prune_lock,
};
pub use vlt::VltLockfile;
pub use yarn1::Yarn1Lockfile;

// The closure walk visits every edge of every workspace's dependency closure,
// so these caches are probed millions of times on large repos. They use
// FxHash instead of the DoS-resistant default: lockfile contents are developer
// tooling input, not an adversarial hash-flooding vector, and the long string
// keys make SipHash a measurable cost.
//
// Resolutions cache interned package ids (plus a shared `Arc` of the package)
// so a cache hit is a refcount bump instead of cloning the package's strings.
type ResolveCache = DashMap<String, Option<(u32, Arc<Package>)>, FxBuildHasher>;
// Dependency maps are shared behind an `Arc` so cache hits are a refcount bump
// instead of a deep clone of the map. The cache is shared across all
// workspaces, so each package's dependency map would otherwise be cloned once
// per workspace whose closure contains it. Keyed by interned package id to
// avoid re-hashing package key strings on every node visit.
type DepsCache = DashMap<u32, Option<Arc<BTreeMap<String, String>>>, FxBuildHasher>;

/// Assigns dense integer ids to resolved packages. Distinct cache keys (e.g.
/// the same package reached from different workspaces) intern to the same id,
/// letting visited-set checks hash a `u32` instead of two heap strings.
#[derive(Default)]
struct PackageInterner {
    ids: DashMap<Package, (u32, Arc<Package>), FxBuildHasher>,
    next: std::sync::atomic::AtomicU32,
}

impl PackageInterner {
    fn intern(&self, package: Package) -> (u32, Arc<Package>) {
        match self.ids.entry(package) {
            dashmap::mapref::entry::Entry::Occupied(entry) => entry.get().clone(),
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let package = Arc::new(entry.key().clone());
                entry.insert((id, package.clone()));
                (id, package)
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, PartialOrd, Ord, Hash, Serialize)]
pub struct Package {
    pub key: String,
    pub version: String,
}

/// A dependency override rule that differs between two lockfiles, e.g. an
/// entry added to, removed from, or changed in pnpm's `overrides`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChangedOverride {
    /// The package whose dependency the rule rewires, for a scoped rule such
    /// as `parent>target`. `None` means it applies to every dependent.
    pub parent: Option<String>,
    /// The package the rule rewires.
    pub target: String,
}

/// A workspace linked by the lockfile as a dependency of a single consumer
/// workspace (for example, when a registry package's dependency resolves to
/// a local workspace).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinkedWorkspace {
    /// Relative unix path of the linked workspace (e.g.
    /// `"packages/is-number"`).
    pub path: String,
    /// `true` when every lockfile path from the consumer to this workspace
    /// crosses a `dev` dependency edge.
    pub dev_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageSource {
    Registry,
    Git,
    File,
    Link,
    Workspace,
    Patch,
}

pub(crate) fn package_source_from_identifier(identifier: &str) -> PackageSource {
    if identifier.starts_with("patch:") || identifier.contains("patch_hash=") {
        PackageSource::Patch
    } else if identifier.contains("@workspace:") || identifier.starts_with("workspace:") {
        PackageSource::Workspace
    } else if identifier.contains("@link:") || identifier.starts_with("link:") {
        PackageSource::Link
    } else if identifier.contains("@file:")
        || identifier.starts_with("file:")
        || identifier.starts_with("./")
        || identifier.starts_with("../")
    {
        PackageSource::File
    } else if identifier.contains("@git:")
        || identifier.contains("@git+")
        || identifier.contains("@github:")
        || identifier.starts_with("git:")
        || identifier.starts_with("git+")
        || identifier.starts_with("github:")
    {
        PackageSource::Git
    } else {
        PackageSource::Registry
    }
}

/// A trait for exposing common operations for lockfile parsing, analysis, and
/// encoding.
///
/// External packages are identified by key strings which have no shared
/// structure other than being able to uniquely identify a package in the
/// corresponding lockfile. When programming against these keys they should be
/// viewed as a black box and any logic for handling them should live in the
/// specific lockfile implementation which might have additional understanding
/// of them. Using `human_name` can provide a version of the key that is
/// formatted for human viewing. The fact that keys are still represented as
/// `String`s is a vestige of the translation from Go.
///
/// We cannot easily expose lockfiles as a standard
/// graph due to overrides that various lockfile formats support. A dependency
/// of `"package": "1.0.0"` might resolve to a different version depending on
/// how it is imported. See https://pnpm.io/settings#overrides
pub trait Lockfile: Send + Sync + Any + std::fmt::Debug {
    /// Resolve a dependency declaration from a workspace package to a lockfile
    /// key
    fn resolve_package(
        &self,
        workspace_path: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<Package>, Error>;

    /// Given a lockfile key return all (prod/dev/optional) direct dependencies
    /// of that package, including peers whose target is present in the
    /// lockfile even when the peer is optional.
    fn all_dependencies(
        &self,
        key: &str,
    ) -> Result<Option<Cow<'_, BTreeMap<String, String>>>, Error>;

    /// Given a lockfile key return the direct dependencies that must be
    /// installed for it, omitting edges the package manager does not install.
    ///
    /// npm does not install optional peers. Pruning uses this graph so a
    /// hoisted optional peer that is only reachable through such an edge is
    /// not retained. Installed-package analysis uses
    /// [`Lockfile::all_dependencies`] instead.
    fn required_dependencies(
        &self,
        key: &str,
    ) -> Result<Option<Cow<'_, BTreeMap<String, String>>>, Error> {
        self.all_dependencies(key)
    }

    /// Given a list of workspace packages and external packages that are
    /// dependencies of the workspace packages, produce a lockfile that only
    /// references said packages.
    ///
    /// The caller is expected to have calculated the correct `packages` for the
    /// provided `workspace_packages` using `resolve_package` and
    /// `all_dependencies` as otherwise `subgraph` might fail or produce an
    /// incorrect lockfile.
    fn subgraph(
        &self,
        workspace_packages: &[String],
        packages: &[String],
    ) -> Result<Box<dyn Lockfile>, Error>;

    /// Encode the lockfile to a string of bytes that can be written to disk
    fn encode(&self) -> Result<Vec<u8>, Error>;

    /// Workspaces, as unix paths relative to the root, that an install of
    /// `workspace_packages` links to without any of their manifests
    /// necessarily naming them, e.g. a registry package whose dependency the
    /// package manager satisfied with a workspace.
    ///
    /// `subgraph` needs them among its `workspace_packages`. Most formats
    /// only link the workspaces that manifests declare, hence the default.
    fn linked_workspaces(&self, _workspace_packages: &[String]) -> Result<Vec<String>, Error> {
        Ok(Vec::new())
    }

    /// Workspaces the lockfile links as dependencies of a single consumer
    /// workspace `workspace_path` (or `""` for the repository root), including
    /// links reached through external packages.
    ///
    /// Unlike [`Lockfile::linked_workspaces`], this is scoped strictly to
    /// `workspace_path` and does not implicitly include the root importer.
    fn workspace_linked_workspaces(
        &self,
        _workspace_path: &str,
    ) -> Result<Vec<LinkedWorkspace>, Error> {
        Ok(Vec::new())
    }

    /// All patch files referenced in the lockfile
    ///
    /// Useful for identifying any patch files that are referenced by the
    /// lockfile
    fn patches(&self) -> Result<Vec<RelativeUnixPathBuf>, Error> {
        Ok(Vec::new())
    }

    /// Files contributing to a resolved package, relative to the lockfile root.
    /// This only looks up declarations; callers own reading and hashing files.
    fn external_file_inputs(&self, _package: &Package) -> Result<Vec<RelativeUnixPathBuf>, Error> {
        Ok(Vec::new())
    }

    /// Package identifiers that have patches in the lockfile.
    ///
    /// Some package managers store patch paths outside of the lockfile, so
    /// these keys are used to recover the relevant paths from package
    /// manager config.
    fn patch_keys(&self) -> Vec<String> {
        Vec::new()
    }

    /// Determine if there's a global change between two lockfiles
    ///
    /// This generally is only `true` across lockfile version changes or when a
    /// setting changes where it is safer to view everything as changed rather
    /// than try to understand the change.
    fn global_change(&self, other: &dyn Lockfile) -> bool;

    /// Override rules that differ between `previous` and this lockfile.
    ///
    /// An override can rewire a dependency to a version the lockfile already
    /// installs elsewhere, so no workspace's set of resolved packages changes
    /// even though which copy a package gets did. Callers use these rules to
    /// find the workspaces that may be affected anyway.
    fn changed_overrides(&self, _previous: &dyn Lockfile) -> Vec<ChangedOverride> {
        Vec::new()
    }

    /// The package name a lockfile key refers to, when the format encodes one.
    fn package_name<'a>(&self, _key: &'a str) -> Option<&'a str> {
        None
    }

    /// Return any turbo version found in the lockfile
    ///
    /// Used for identifying which version of `turbo` the lockfile references if
    /// no local `turbo` binary is found.
    fn turbo_version(&self) -> Option<String>;

    /// A human friendly version of a lockfile key.
    /// Usually of the form `package@version`, but version might include
    /// additional information to convey difference from other packages in
    /// the lockfile e.g. differing peer dependencies.
    fn human_name(&self, _package: &Package) -> Option<String> {
        None
    }

    /// The source used to resolve a package.
    fn package_source(&self, package: &Package) -> PackageSource {
        package_source_from_identifier(&package.key)
    }

    /// The artifact a lockfile entry installs, when the format records one.
    ///
    /// A key and version do not pin the bytes: an npm entry can point its
    /// `resolved` tarball and `integrity` at different content while keeping
    /// both. Resolution identities carry this so a substituted artifact
    /// invalidates the workspaces that consume it.
    fn artifact_identity(&self, _package: &Package) -> Option<String> {
        None
    }

    /// The package-manager-specific lockfile format version, when exposed by
    /// this lockfile implementation.
    fn format_version(&self) -> Option<String> {
        None
    }

    /// A resolver for transitive dependency edges whose resolution can be
    /// proven identical across workspaces, enabling the shared closure DP
    /// in `all_transitive_closures`. `None` (the default) means the
    /// format cannot make that promise and closures use the per-workspace
    /// walk.
    fn transitive_edge_resolver(&self) -> Option<Box<dyn TransitiveEdgeResolver + '_>> {
        None
    }
}

/// Outcome of resolving a transitive `(name, version)` edge without a
/// workspace context.
pub enum TransitiveEdgeResolution {
    /// Every workspace resolves this edge to the same package (or fails to
    /// resolve it).
    Global(Option<Package>),
    /// Some workspace could resolve this edge differently; the shared DP
    /// must not be used.
    WorkspaceSensitive,
}

/// See [`Lockfile::transitive_edge_resolver`]. Edges are resolved from rayon
/// workers, so resolvers must be shareable across threads.
pub trait TransitiveEdgeResolver: Sync {
    fn resolve_edge(&self, name: &str, version: &str) -> Result<TransitiveEdgeResolution, Error>;

    /// Whether resolution (`resolve_package`, `all_dependencies`, and
    /// `resolve_edge`) is costly enough per call that the shared DP should
    /// run it on rayon workers. Cheap formats lose more to pool round-trips
    /// than they gain.
    fn parallel(&self) -> bool {
        false
    }
}

/// Which dependency edges a closure walk follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DependencyTraversal {
    /// Every edge to a package present in the lockfile, including optional
    /// peers installed by another workspace.
    Installed,
    /// Only edges the package manager must install for the closure's packages.
    Required,
}

fn dependencies_for_traversal<'a, L: Lockfile + ?Sized>(
    lockfile: &'a L,
    key: &str,
    traversal: DependencyTraversal,
) -> Result<Option<Cow<'a, BTreeMap<String, String>>>, Error> {
    match traversal {
        DependencyTraversal::Installed => lockfile.all_dependencies(key),
        DependencyTraversal::Required => lockfile.required_dependencies(key),
    }
}

/// Takes a lockfile, and a map of workspace directory paths -> (package name,
/// version) and calculates the transitive closures for all of them
pub(crate) fn all_transitive_closures<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspaces: HashMap<String, BTreeMap<String, String>>,
    ignore_missing_packages: bool,
) -> Result<HashMap<String, HashSet<Package>>, Error> {
    Ok(
        all_transitive_closures_sorted(lockfile, workspaces, ignore_missing_packages)?
            .into_iter()
            .map(|(ws, closure)| (ws, closure.into_iter().map(|pkg| (*pkg).clone()).collect()))
            .collect(),
    )
}

/// Per-workspace transitive closures keyed by workspace directory, each
/// sorted by `Package`'s `(key, version)` ordering with members shared via
/// `Arc`.
pub type SortedClosures = HashMap<String, Vec<Arc<Package>>>;

/// Like `all_transitive_closures`, but each closure is a `Vec` sorted by
/// `Package`'s `(key, version)` ordering with members shared via `Arc`.
/// The sorted form lets consumers hash or diff closures without re-sorting,
/// and the `Arc` sharing avoids cloning two `String`s per closure member per
/// workspace (shared dependencies are the overwhelming majority in a
/// monorepo).
pub fn all_transitive_closures_sorted<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspaces: HashMap<String, BTreeMap<String, String>>,
    ignore_missing_packages: bool,
) -> Result<SortedClosures, Error> {
    all_transitive_closures_sorted_with(
        lockfile,
        workspaces,
        ignore_missing_packages,
        DependencyTraversal::Installed,
    )
}

fn all_transitive_closures_sorted_with<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspaces: HashMap<String, BTreeMap<String, String>>,
    ignore_missing_packages: bool,
    traversal: DependencyTraversal,
) -> Result<SortedClosures, Error> {
    if let Some(closures) =
        shared_dp_closures(lockfile, &workspaces, ignore_missing_packages, traversal)?
    {
        return Ok(closures.into_sorted());
    }
    legacy_sorted_closures(lockfile, workspaces, ignore_missing_packages, traversal)
}

/// Per-workspace transitive closures in index form: one package table sorted
/// by `Package`'s `(key, version)` ordering, and each workspace's closure as
/// ascending indices into it (so also in that order, duplicate-free).
#[derive(Debug, Default)]
pub struct IndexedClosures {
    /// Every package in any closure, sorted and duplicate-free.
    pub packages: Vec<Arc<Package>>,
    /// Workspace directory -> ascending indices into `packages`.
    pub closures: HashMap<String, Vec<u32>>,
}

impl IndexedClosures {
    /// Materialize each closure as shared `Arc<Package>` members.
    pub(crate) fn into_sorted(self) -> SortedClosures {
        let Self { packages, closures } = self;
        closures
            .into_iter()
            .map(|(ws, ids)| {
                let members = ids
                    .into_iter()
                    .map(|id| Arc::clone(&packages[id as usize]))
                    .collect();
                (ws, members)
            })
            .collect()
    }

    /// Convert the legacy walk's per-workspace closures. They allocate their
    /// members per workspace, so dedupe by value with one hash lookup per
    /// member and sort only the distinct table; ranks are monotone in value,
    /// so each (sorted) closure maps to ascending indices.
    fn from_sorted(closures: SortedClosures) -> Self {
        let mut slot_of: FxHashMap<&Package, u32> = FxHashMap::default();
        let mut unique: Vec<&Arc<Package>> = Vec::new();
        let slots: Vec<(&String, Vec<u32>)> = closures
            .iter()
            .map(|(ws, members)| {
                let ids = members
                    .iter()
                    .map(|member| {
                        *slot_of.entry(member.as_ref()).or_insert_with(|| {
                            unique.push(member);
                            (unique.len() - 1) as u32
                        })
                    })
                    .collect();
                (ws, ids)
            })
            .collect();
        let mut order: Vec<u32> = (0..unique.len() as u32).collect();
        order.sort_unstable_by(|&a, &b| unique[a as usize].cmp(unique[b as usize]));
        let mut rank = vec![0u32; unique.len()];
        for (position, &slot) in order.iter().enumerate() {
            rank[slot as usize] = position as u32;
        }
        let packages = order
            .iter()
            .map(|&slot| Arc::clone(unique[slot as usize]))
            .collect();
        let closures = slots
            .into_iter()
            .map(|(ws, ids)| {
                let ids = ids.into_iter().map(|slot| rank[slot as usize]).collect();
                (ws.clone(), ids)
            })
            .collect();
        Self { packages, closures }
    }
}

/// Like [`all_transitive_closures_sorted`], in index form. Consumers that only
/// need membership (grouping identical closures, building per-closure lists
/// from a per-package table) avoid an `Arc` clone and drop per closure member.
pub fn all_transitive_closures_indexed<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspaces: HashMap<String, BTreeMap<String, String>>,
    ignore_missing_packages: bool,
) -> Result<IndexedClosures, Error> {
    all_transitive_closures_indexed_with(
        lockfile,
        workspaces,
        ignore_missing_packages,
        DependencyTraversal::Installed,
    )
}

/// Like [`all_transitive_closures_indexed`], but follows only the dependencies
/// pruning must install. npm optional peers are omitted.
pub fn required_all_transitive_closures_indexed<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspaces: HashMap<String, BTreeMap<String, String>>,
    ignore_missing_packages: bool,
) -> Result<IndexedClosures, Error> {
    all_transitive_closures_indexed_with(
        lockfile,
        workspaces,
        ignore_missing_packages,
        DependencyTraversal::Required,
    )
}

fn all_transitive_closures_indexed_with<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspaces: HashMap<String, BTreeMap<String, String>>,
    ignore_missing_packages: bool,
    traversal: DependencyTraversal,
) -> Result<IndexedClosures, Error> {
    if let Some(closures) =
        shared_dp_closures(lockfile, &workspaces, ignore_missing_packages, traversal)?
    {
        return Ok(closures);
    }
    Ok(IndexedClosures::from_sorted(legacy_sorted_closures(
        lockfile,
        workspaces,
        ignore_missing_packages,
        traversal,
    )?))
}

/// Shared DP fast path: computes each closure once over the global package
/// graph instead of once per workspace. Only sound when the lockfile proves
/// every transitive edge resolves identically across workspaces; any
/// sensitive edge returns `None` so callers fall through to the legacy walk.
fn shared_dp_closures<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspaces: &HashMap<String, BTreeMap<String, String>>,
    ignore_missing_packages: bool,
    traversal: DependencyTraversal,
) -> Result<Option<IndexedClosures>, Error> {
    if workspaces.len() <= 1 {
        return Ok(None);
    }
    let Some(resolver) = lockfile.transitive_edge_resolver() else {
        return Ok(None);
    };
    closure_dp::all_transitive_closures_dp_indexed(
        lockfile,
        resolver.as_ref(),
        workspaces,
        ignore_missing_packages,
        traversal,
    )
}

fn legacy_sorted_closures<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspaces: HashMap<String, BTreeMap<String, String>>,
    ignore_missing_packages: bool,
    traversal: DependencyTraversal,
) -> Result<SortedClosures, Error> {
    let resolve_cache: ResolveCache = DashMap::default();
    let deps_cache: DepsCache = DashMap::default();
    let interner = PackageInterner::default();
    workspaces
        .into_par_iter()
        .map(|(workspace, unresolved_deps)| {
            let closure = transitive_closure_cached(
                lockfile,
                &workspace,
                unresolved_deps,
                ignore_missing_packages,
                traversal,
                &resolve_cache,
                &deps_cache,
                &interner,
            )?;
            let mut sorted: Vec<Arc<Package>> = closure.into_iter().map(Arc::new).collect();
            sorted.sort_unstable();
            Ok((workspace, sorted))
        })
        .collect()
}

#[tracing::instrument(skip_all)]
pub fn transitive_closure<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspace_path: &str,
    unresolved_deps: BTreeMap<String, String>,
    ignore_missing_packages: bool,
) -> Result<HashSet<Package>, Error> {
    transitive_closure_with(
        lockfile,
        workspace_path,
        unresolved_deps,
        ignore_missing_packages,
        DependencyTraversal::Installed,
    )
}

/// Like [`transitive_closure`], but follows only the dependencies pruning must
/// install. npm optional peers are omitted.
#[tracing::instrument(skip_all)]
pub fn required_transitive_closure<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspace_path: &str,
    unresolved_deps: BTreeMap<String, String>,
    ignore_missing_packages: bool,
) -> Result<HashSet<Package>, Error> {
    transitive_closure_with(
        lockfile,
        workspace_path,
        unresolved_deps,
        ignore_missing_packages,
        DependencyTraversal::Required,
    )
}

fn transitive_closure_with<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspace_path: &str,
    unresolved_deps: BTreeMap<String, String>,
    ignore_missing_packages: bool,
    traversal: DependencyTraversal,
) -> Result<HashSet<Package>, Error> {
    let resolve_cache: ResolveCache = DashMap::default();
    let deps_cache: DepsCache = DashMap::default();
    let interner = PackageInterner::default();
    transitive_closure_cached(
        lockfile,
        workspace_path,
        unresolved_deps,
        ignore_missing_packages,
        traversal,
        &resolve_cache,
        &deps_cache,
        &interner,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "the closure walk threads shared caches and the traversal mode"
)]
fn transitive_closure_cached<L: Lockfile + ?Sized>(
    lockfile: &L,
    workspace_path: &str,
    unresolved_deps: BTreeMap<String, String>,
    ignore_missing_packages: bool,
    traversal: DependencyTraversal,
    resolve_cache: &ResolveCache,
    deps_cache: &DepsCache,
    interner: &PackageInterner,
) -> Result<HashSet<Package>, Error> {
    let mut ctx = ClosureContext {
        lockfile,
        workspace_path,
        traversal,
        resolve_cache,
        deps_cache,
        interner,
        key_buf: String::new(),
    };
    let mut transitive_deps = HashSet::new();
    let mut visited = FxHashSet::default();
    ctx.walk(
        &unresolved_deps,
        &mut transitive_deps,
        &mut visited,
        ignore_missing_packages,
        true,
    )?;
    Ok(transitive_deps)
}

struct ClosureContext<'a, L: Lockfile + ?Sized> {
    lockfile: &'a L,
    workspace_path: &'a str,
    traversal: DependencyTraversal,
    resolve_cache: &'a ResolveCache,
    deps_cache: &'a DepsCache,
    interner: &'a PackageInterner,
    key_buf: String,
}

impl<L: Lockfile + ?Sized> ClosureContext<'_, L> {
    fn make_cache_key(&mut self, workspace_path: Option<&str>, name: &str, specifier: &str) {
        self.key_buf.clear();
        if let Some(wp) = workspace_path {
            self.key_buf
                .reserve(wp.len() + name.len() + specifier.len() + 2);
            self.key_buf.push_str(wp);
            self.key_buf.push('\0');
        } else {
            self.key_buf.reserve(name.len() + specifier.len() + 1);
        }
        self.key_buf.push_str(name);
        self.key_buf.push('\0');
        self.key_buf.push_str(specifier);
    }

    fn resolve_deps(
        &mut self,
        unresolved_deps: &BTreeMap<String, String>,
        ignore_missing_packages: bool,
        _is_workspace_root_deps: bool,
    ) -> Result<Vec<(u32, Arc<Package>)>, Error> {
        let mut newly_resolved = Vec::new();

        for (name, specifier) in unresolved_deps {
            // Always include workspace_path in the cache key because
            // resolve_package() receives it and some lockfile implementations
            // (e.g. Bun) use it for workspace-scoped resolution even for
            // transitive dependencies. Without this, parallel workspace
            // processing in all_transitive_closures() can produce
            // non-deterministic results when one workspace's cached resolution
            // is incorrectly reused by another workspace.
            self.make_cache_key(Some(self.workspace_path), name, specifier);

            let pkg = match self.resolve_cache.get(self.key_buf.as_str()) {
                Some(cached) => cached.clone(),
                None => {
                    let result =
                        match self
                            .lockfile
                            .resolve_package(self.workspace_path, name, specifier)
                        {
                            Ok(pkg) => pkg,
                            Err(Error::MissingWorkspace(_)) if ignore_missing_packages => {
                                self.resolve_cache.insert(self.key_buf.clone(), None);
                                continue;
                            }
                            Err(e) => return Err(e),
                        };
                    let interned = result.map(|pkg| self.interner.intern(pkg));
                    self.resolve_cache
                        .insert(self.key_buf.clone(), interned.clone());
                    interned
                }
            };

            if let Some(pkg) = pkg {
                newly_resolved.push(pkg);
            }
        }

        Ok(newly_resolved)
    }

    fn walk(
        &mut self,
        unresolved_deps: &BTreeMap<String, String>,
        resolved_deps: &mut HashSet<Package>,
        visited: &mut FxHashSet<u32>,
        ignore_missing_packages: bool,
        is_workspace_root_deps: bool,
    ) -> Result<(), Error> {
        // Explicit work stack: a deep dependency chain must not consume the
        // native stack. Push in reverse order so traversal matches the
        // recursive depth-first walk exactly.
        enum Step {
            Resolve(Arc<BTreeMap<String, String>>),
            Visit(u32, Arc<Package>),
        }

        let mut stack = Vec::new();
        let newly_resolved = self.resolve_deps(
            unresolved_deps,
            ignore_missing_packages,
            is_workspace_root_deps,
        )?;
        stack.extend(
            newly_resolved
                .into_iter()
                .rev()
                .map(|(id, pkg)| Step::Visit(id, pkg)),
        );

        while let Some(step) = stack.pop() {
            match step {
                Step::Resolve(deps) => {
                    let newly_resolved = self.resolve_deps(&deps, false, false)?;
                    stack.extend(
                        newly_resolved
                            .into_iter()
                            .rev()
                            .map(|(id, pkg)| Step::Visit(id, pkg)),
                    );
                }
                Step::Visit(id, pkg) => {
                    if !visited.insert(id) {
                        continue;
                    }

                    let all_deps = if let Some(cached) = self.deps_cache.get(&id) {
                        cached.clone()
                    } else {
                        let deps =
                            dependencies_for_traversal(self.lockfile, &pkg.key, self.traversal)?
                                .map(|cow| Arc::new(cow.into_owned()));
                        self.deps_cache.insert(id, deps.clone());
                        deps
                    };

                    resolved_deps.insert((*pkg).clone());
                    if let Some(deps) = all_deps {
                        stack.push(Step::Resolve(deps));
                    }
                }
            }
        }

        Ok(())
    }
}

impl Package {
    pub fn new(key: impl Into<String>, version: impl Into<String>) -> Self {
        let key = key.into();
        let version = version.into();
        Self { key, version }
    }
}

#[cfg(test)]
mod package_source_tests {
    use super::{PackageSource, package_source_from_identifier};

    #[test]
    fn classifies_supported_package_sources() {
        for (identifier, expected) in [
            ("lodash@4.17.21", PackageSource::Registry),
            ("pkg@git+https://example.com/repo.git", PackageSource::Git),
            ("pkg@github:owner/repo", PackageSource::Git),
            ("pkg@file:../pkg", PackageSource::File),
            ("pkg@link:../pkg", PackageSource::Link),
            ("pkg@workspace:packages/pkg", PackageSource::Workspace),
            ("pkg@1.0.0(patch_hash=abc)", PackageSource::Patch),
            ("patch:pkg@npm:1.0.0#./pkg.patch", PackageSource::Patch),
        ] {
            assert_eq!(package_source_from_identifier(identifier), expected);
        }
    }
}
