//! Listing external dependencies, and asking for one identity's dependents,
//! stays proportional to what was asked for instead of expanding every root
//! dependency into every workspace.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::{BTreeMap, HashMap},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde_json::json;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_repository::{
    discovery::{DiscoveryResponse, Error as DiscoveryError, PackageDiscovery},
    external_resolution::ExternalPackageIdentity,
    package_graph::PackageGraph,
    package_json::PackageJson,
    package_manager::JsPackageManager,
};

const WORKSPACES: usize = 500;

const EXTERNALS: usize = 500;

/// Ceiling for the state one external dependency question may retain, where a
/// dependent set per identity costs about 30 MB at this size.
const BUDGET: usize = 8 * 1024 * 1024;

/// The live heap, and its high-water mark, so one call can be measured.
struct Counted;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

impl Counted {
    fn add(n: usize) {
        let live = LIVE.fetch_add(n, Ordering::Relaxed) + n;
        PEAK.fetch_max(live, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            Self::add(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            Self::add(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(p, layout) }
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, layout, new) };
        if !q.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            Self::add(new);
        }
        q
    }
}

#[global_allocator]
static GLOBAL: Counted = Counted;

fn measure<T>(work: impl FnOnce() -> T) -> (T, usize) {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let value = work();
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    (value, peak)
}

struct NoDiscovery;

impl PackageDiscovery for NoDiscovery {
    async fn discover_packages(&self) -> Result<DiscoveryResponse, DiscoveryError> {
        Ok(DiscoveryResponse {
            package_manager: JsPackageManager::npm(),
            workspaces: vec![],
        })
    }

    async fn discover_packages_blocking(&self) -> Result<DiscoveryResponse, DiscoveryError> {
        self.discover_packages().await
    }
}

/// Resolves every `ext-<n>` the synthetic root package declares.
#[derive(Debug)]
struct WideLockfile;

impl turborepo_lockfiles::Lockfile for WideLockfile {
    fn resolve_package(
        &self,
        _workspace_path: &str,
        name: &str,
        _version: &str,
    ) -> std::result::Result<Option<turborepo_lockfiles::Package>, turborepo_lockfiles::Error> {
        let declared = (0..EXTERNALS).any(|index| name == format!("ext-{index}"));
        Ok(declared.then(|| turborepo_lockfiles::Package::new(name.to_string(), "1")))
    }

    fn all_dependencies(
        &self,
        _key: &str,
    ) -> std::result::Result<
        Option<std::borrow::Cow<'_, BTreeMap<String, String>>>,
        turborepo_lockfiles::Error,
    > {
        Ok(Some(std::borrow::Cow::Owned(BTreeMap::new())))
    }

    fn subgraph(
        &self,
        _workspace_packages: &[String],
        _packages: &[String],
    ) -> std::result::Result<Box<dyn turborepo_lockfiles::Lockfile>, turborepo_lockfiles::Error>
    {
        unreachable!("the tests only read external dependency state")
    }

    fn encode(&self) -> std::result::Result<Vec<u8>, turborepo_lockfiles::Error> {
        unreachable!("the tests only read external dependency state")
    }

    fn global_change(&self, _other: &dyn turborepo_lockfiles::Lockfile) -> bool {
        unreachable!("the tests only read external dependency state")
    }

    fn turbo_version(&self) -> Option<String> {
        None
    }
}

/// A repository where every workspace inherits the root package's
/// dependencies, and the root declares [`EXTERNALS`] of them.
async fn wide_repository() -> PackageGraph {
    let root =
        AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
    let mut root_dependencies = serde_json::Map::new();
    for index in 0..EXTERNALS {
        root_dependencies.insert(format!("ext-{index}"), json!("1"));
    }
    let mut package_jsons = HashMap::new();
    for index in 0..WORKSPACES {
        package_jsons.insert(
            root.join_components(&[&format!("package_{index}"), "package.json"]),
            PackageJson::from_value(json!({ "name": format!("pkg-{index}") })).unwrap(),
        );
    }

    PackageGraph::builder(
        &root,
        PackageJson::from_value(json!({ "name": "root", "dependencies": root_dependencies }))
            .unwrap(),
    )
    .with_package_discovery(NoDiscovery)
    .with_package_jsons(Some(package_jsons))
    .with_lockfile(Some(Box::new(WideLockfile)))
    .build()
    .await
    .unwrap()
}

fn assert_within_budget(peak: usize, question: &str) {
    assert!(
        peak < BUDGET,
        "{question} retained {} MB over {WORKSPACES} workspaces and {EXTERNALS} root \
         dependencies, over the {} MB budget",
        peak / (1024 * 1024),
        BUDGET / (1024 * 1024)
    );
}

#[tokio::test]
async fn external_dependency_state_stays_proportional_to_what_was_asked() {
    let listing_graph = wide_repository().await;
    let (identities, listing_peak) = measure(|| listing_graph.external_package_identities().len());
    assert_eq!(identities, EXTERNALS);
    assert_within_budget(listing_peak, "listing external dependencies");

    let dependents_graph = wide_repository().await;
    let identity = ExternalPackageIdentity::new("ext-0", "1");
    let (dependents, dependents_peak) = measure(|| {
        dependents_graph
            .internal_dependencies_for_external_identity(&identity)
            .expect("a declared identity has dependents")
    });
    assert!(dependents.len() > WORKSPACES);
    assert_within_budget(dependents_peak, "asking for one identity's dependents");
}
