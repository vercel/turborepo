//! A normalized, format-neutral view of a lockfile and its per-package diff.
//!
//! [`view`] reads a [`Lockfile`] implementation into a [`LockfileView`]:
//! every locked package with its content identity and outgoing edges, every
//! importer with its direct dependencies, and yarn descriptor aliases.
//! [`diff_views`] compares two views and reports added, removed and changed
//! packages, per-importer resolution changes, and the package sets whose
//! content identity or transitive closure changed.
//!
//! The engine's per-package diff (formerly in `turborepo-trace-lockfile`) and
//! Turborepo's JavaScript lockfiles share these semantics, so a lockfile
//! version or resolver rule is implemented once in this crate.

use std::{
    any::Any,
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

use bitflags::bitflags;
use fixedbitset::FixedBitSet;
use rustc_hash::FxHashMap;

use crate::{
    BerryLockfile, BunLockfile, Error, Lockfile, NpmLockfile, PnpmLockfile, VltLockfile,
    Yarn1Lockfile,
};

/// A dependency kind in the normalized view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ViewDepKind {
    /// `dependencies`.
    Prod,
    /// `devDependencies`.
    Dev,
    /// `optionalDependencies`.
    Optional,
    /// `peerDependencies`.
    Peer,
}

/// A dependency target in the normalized view.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ViewTarget {
    /// A locked package, by normalized id.
    Package(String),
    /// A workspace importer, by normalized path.
    Importer(String),
    /// Not resolved by the lockfile (declared range).
    Unresolved(String),
}

/// One outgoing dependency edge.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ViewEdge {
    /// Dependency name.
    pub name: String,
    /// Dependency kind.
    pub kind: ViewDepKind,
    /// Resolution target.
    pub target: ViewTarget,
    /// Declared range or specifier, where recorded.
    pub specifier: Option<String>,
}

/// Install flags recorded for a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct ViewFlags {
    /// Only reachable through optional dependencies.
    pub dev: bool,
    /// Only reachable through dev dependencies.
    pub optional: bool,
    /// npm `peer: true`.
    pub peer: bool,
    /// npm `inBundle`.
    pub bundled: bool,
}

/// Platform constraints recorded for a package.
#[derive(Debug, Clone, PartialEq, Eq, Default, Hash, PartialOrd, Ord)]
pub struct ViewPlatform {
    /// `os` values.
    pub os: Vec<String>,
    /// `cpu` values.
    pub cpu: Vec<String>,
    /// `libc` values.
    pub libc: Vec<String>,
}

/// One normalized locked package.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ViewPackage {
    /// Package id.
    pub id: String,
    /// Package name.
    pub name: String,
    /// Package version.
    pub version: String,
    /// Content hash.
    pub integrity: Option<String>,
    /// Non-registry resolution reference.
    pub resolution: Option<String>,
    /// Patch hash.
    pub patch: Option<String>,
    /// Outgoing edges.
    pub dependencies: Vec<ViewEdge>,
    /// Install flags.
    pub flags: ViewFlags,
    /// Platform constraints.
    pub platform: ViewPlatform,
}

impl ViewPackage {
    pub(crate) fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            version: version.into(),
            integrity: None,
            resolution: None,
            patch: None,
            dependencies: Vec::new(),
            flags: ViewFlags::default(),
            platform: ViewPlatform::default(),
        }
    }
}

/// One normalized workspace importer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ViewImporter {
    /// Importer path.
    pub path: String,
    /// Package name.
    pub name: Option<String>,
    /// Direct dependencies.
    pub dependencies: Vec<ViewEdge>,
}

impl ViewImporter {
    pub(crate) fn new(path: &str) -> Self {
        Self {
            path: normalize_importer_path(path),
            name: None,
            dependencies: Vec::new(),
        }
    }
}

/// One catalog entry in the normalized view.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ViewCatalogEntry {
    /// Declared range.
    pub specifier: String,
    /// Resolved version.
    pub version: String,
}

/// Lockfile metadata carried in the normalized view.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ViewMeta {
    /// Overrides / resolutions, selector to replacement.
    pub overrides: BTreeMap<String, String>,
    /// pnpm catalogs.
    pub catalogs: BTreeMap<String, BTreeMap<String, ViewCatalogEntry>>,
    /// Patched dependencies.
    pub patched_dependencies: BTreeMap<String, String>,
}

/// A normalized lockfile view used by the per-package diff.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LockfileView {
    packages: Vec<ViewPackage>,
    importers: Vec<ViewImporter>,
    descriptors: BTreeMap<String, Arc<str>>,
    meta: ViewMeta,
}

impl LockfileView {
    /// Creates a view, normalizing order and merging duplicate package ids and
    /// importer paths.
    pub(crate) fn from_parts(
        mut packages: Vec<ViewPackage>,
        mut importers: Vec<ViewImporter>,
        descriptors: BTreeMap<String, Arc<str>>,
        meta: ViewMeta,
    ) -> Self {
        for package in &mut packages {
            normalize_edges(&mut package.dependencies);
        }
        merge_same_id(&mut packages);
        for importer in &mut importers {
            importer.path = normalize_importer_path(&importer.path);
            normalize_edges(&mut importer.dependencies);
        }
        merge_same_importer(&mut importers);
        Self {
            packages,
            importers,
            descriptors,
            meta,
        }
    }

    /// Packages, sorted by id.
    pub fn packages(&self) -> &[ViewPackage] {
        &self.packages
    }

    /// Importers, sorted by path.
    pub fn importers(&self) -> &[ViewImporter] {
        &self.importers
    }

    /// Yarn descriptor (`name@range`) to shared package id.
    pub fn descriptors(&self) -> &BTreeMap<String, Arc<str>> {
        &self.descriptors
    }

    /// Lockfile-level metadata.
    pub fn meta(&self) -> &ViewMeta {
        &self.meta
    }

    /// The package with `id`.
    pub fn package(&self, id: &str) -> Option<&ViewPackage> {
        self.packages
            .binary_search_by(|p| p.id.as_str().cmp(id))
            .ok()
            .map(|i| &self.packages[i])
    }
}

fn cmp_package(a: &ViewPackage, b: &ViewPackage) -> Ordering {
    a.id.cmp(&b.id)
        .then_with(|| a.name.cmp(&b.name))
        .then_with(|| a.version.cmp(&b.version))
        .then_with(|| a.integrity.cmp(&b.integrity))
        .then_with(|| a.resolution.cmp(&b.resolution))
        .then_with(|| a.patch.cmp(&b.patch))
}

fn merge_same_id(packages: &mut Vec<ViewPackage>) {
    if packages.is_empty() {
        return;
    }
    packages.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| cmp_package(a, b)));
    let mut w = 0;
    for r in 1..packages.len() {
        if packages[r].id == packages[w].id {
            let later = std::mem::take(&mut packages[r].dependencies);
            packages[w].dependencies.extend(later);
            packages[w].flags.dev |= packages[r].flags.dev;
            packages[w].flags.optional |= packages[r].flags.optional;
            packages[w].flags.peer |= packages[r].flags.peer;
            packages[w].flags.bundled |= packages[r].flags.bundled;
        } else {
            normalize_edges(&mut packages[w].dependencies);
            w += 1;
            if w != r {
                packages.swap(w, r);
            }
        }
    }
    normalize_edges(&mut packages[w].dependencies);
    packages.truncate(w + 1);
}

fn merge_same_importer(importers: &mut Vec<ViewImporter>) {
    if importers.is_empty() {
        return;
    }
    importers.sort_by(|a, b| a.path.cmp(&b.path));
    let mut w = 0;
    for r in 1..importers.len() {
        if importers[r].path == importers[w].path {
            let later_name = importers[r].name.take();
            let later = std::mem::take(&mut importers[r].dependencies);
            importers[w].dependencies.extend(later);
            if importers[w].name.is_none() {
                importers[w].name = later_name;
            }
        } else {
            normalize_edges(&mut importers[w].dependencies);
            w += 1;
            if w != r {
                importers.swap(w, r);
            }
        }
    }
    normalize_edges(&mut importers[w].dependencies);
    importers.truncate(w + 1);
}

fn normalize_edges(edges: &mut Vec<ViewEdge>) {
    edges.sort();
    edges.dedup_by(|a, b| a.name == b.name && a.kind == b.kind && a.target == b.target);
}

/// Normalizes an importer path: `""`, `"."` and `"./"` become `"."`; `./a/b/`
/// becomes `a/b`; backslashes become slashes; `.` and `..` components are
/// folded.
pub(crate) fn normalize_importer_path(path: &str) -> String {
    let b = path.as_bytes();
    let already_normal = !b.is_empty()
        && path != "."
        && !b.contains(&b'\\')
        && b[0] != b'/'
        && b[b.len() - 1] != b'/'
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..");
    if already_normal || path == "." {
        return path.to_string();
    }
    let path = path.replace('\\', "/");
    let mut out: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if matches!(out.last(), Some(c) if *c != "..") {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            c => out.push(c),
        }
    }
    if out.is_empty() {
        ".".to_string()
    } else {
        out.join("/")
    }
}

pub(crate) fn join_importer_path(base: &str, rel: &str) -> String {
    if base == "." || base.is_empty() {
        normalize_importer_path(rel)
    } else {
        normalize_importer_path(&format!("{base}/{rel}"))
    }
}

pub(crate) fn split_name_at(s: &str) -> Option<(&str, &str)> {
    let from = usize::from(s.starts_with('@'));
    let at = s[from..].find('@')? + from;
    Some((&s[..at], &s[at + 1..]))
}

pub(crate) fn strip_paren_suffix(s: &str) -> &str {
    match s.find('(') {
        Some(i) => &s[..i],
        None => s,
    }
}

pub(crate) fn pnpm_patch_hash(id: &str) -> Option<&str> {
    let i = id.find("(patch_hash=")?;
    let rest = &id[i + "(patch_hash=".len()..];
    Some(&rest[..rest.find(')').unwrap_or(rest.len())])
}

pub(crate) fn split_descriptors(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i] == b' ' || b[i] == b',') {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        if b[i] == b'"' {
            let mut d = String::new();
            i += 1;
            while i < b.len() && b[i] != b'"' {
                if b[i] == b'\\' && i + 1 < b.len() {
                    i += 1;
                }
                let ch_len = utf8_len(b[i]);
                d.push_str(&s[i..i + ch_len]);
                i += ch_len;
            }
            i += 1;
            out.push(d);
        } else {
            let start = i;
            while i < b.len() && b[i] != b',' {
                i += 1;
            }
            out.push(s[start..i].trim().to_string());
        }
    }
    out
}

fn utf8_len(first: u8) -> usize {
    match first {
        0..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

/// Reads a lockfile implementation into its normalized view.
pub fn view(lockfile: &dyn Lockfile) -> Result<LockfileView, Error> {
    let any = lockfile as &dyn Any;
    if let Some(lockfile) = any.downcast_ref::<PnpmLockfile>() {
        return Ok(lockfile.diff_view());
    }
    if let Some(lockfile) = any.downcast_ref::<NpmLockfile>() {
        return Ok(lockfile.diff_view());
    }
    if let Some(lockfile) = any.downcast_ref::<Yarn1Lockfile>() {
        return Ok(lockfile.diff_view());
    }
    if let Some(lockfile) = any.downcast_ref::<BerryLockfile>() {
        return Ok(lockfile.diff_view());
    }
    if let Some(lockfile) = any.downcast_ref::<BunLockfile>() {
        return lockfile.diff_view();
    }
    if let Some(lockfile) = any.downcast_ref::<VltLockfile>() {
        return Ok(lockfile.diff_view());
    }
    Err(Error::UnsupportedLockfile(format!(
        "{lockfile:?} does not support a per-package diff"
    )))
}

bitflags! {
    /// Which fields of a package with the same id differ.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct ChangedFields: u8 {
        /// `version`.
        const VERSION = 1;
        /// `integrity`.
        const INTEGRITY = 1 << 1;
        /// `resolution`.
        const RESOLUTION = 1 << 2;
        /// `patch`.
        const PATCH = 1 << 3;
        /// Outgoing dependency edges.
        const DEPENDENCIES = 1 << 4;
        /// Flags or platform constraints.
        const METADATA = 1 << 5;
        /// `name`.
        const NAME = 1 << 6;
    }
}

/// A package present under the same id in both views, with differing fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageChange {
    /// The shared id.
    pub id: String,
    /// Package name in the new view.
    pub name: String,
    /// Old version.
    pub old_version: String,
    /// New version.
    pub new_version: String,
    /// What differs.
    pub fields: ChangedFields,
}

/// Per package name: versions removed and added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionChange {
    /// Package name.
    pub name: String,
    /// Versions present only in the old view.
    pub removed: Vec<String>,
    /// Versions present only in the new view.
    pub added: Vec<String>,
}

/// One side of a direct dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectDep {
    /// Declared kind.
    pub kind: ViewDepKind,
    /// Resolution target.
    pub target: ViewTarget,
    /// Resolved version when the target is a package.
    pub version: Option<String>,
}

/// A direct dependency whose resolution changed, or that was added or removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectDepChange {
    /// Dependency name.
    pub name: String,
    /// Old resolution (`None`: added).
    pub old: Option<DirectDep>,
    /// New resolution (`None`: removed).
    pub new: Option<DirectDep>,
}

/// Whether an importer exists on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImporterStatus {
    /// Only in the new view.
    Added,
    /// Only in the old view.
    Removed,
    /// In both.
    Present,
}

/// Changes for one importer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImporterDiff {
    /// Importer path.
    pub path: String,
    /// Presence.
    pub status: ImporterStatus,
    /// Direct dependencies whose resolution changed, were added or removed.
    pub changed: Vec<DirectDepChange>,
    /// Direct dependency names (new side) whose resolved closure changed.
    pub affected: Vec<String>,
}

/// The change-impact package sets. Ids refer to the new view, except
/// `removed_identities`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AffectedPackages {
    /// New packages with a new content identity.
    pub identity_changed: BTreeSet<String>,
    /// New packages whose closure changed (superset of `identity_changed`).
    pub closure_changed: BTreeSet<String>,
    /// Old packages whose content identity is gone.
    pub removed_identities: BTreeSet<String>,
}

/// The difference between two normalized lockfile views.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LockDiff {
    /// Ids only in the new view.
    pub added: Vec<String>,
    /// Ids only in the old view.
    pub removed: Vec<String>,
    /// Ids in both whose fields differ.
    pub changed: Vec<PackageChange>,
    /// Version-set changes per package name.
    pub version_changes: Vec<VersionChange>,
    /// Importers with changed/affected direct dependencies or added/removed.
    pub importers: Vec<ImporterDiff>,
    affected: AffectedPackages,
}

impl LockDiff {
    /// The identity-changed and closure-changed package sets.
    pub fn affected_packages(&self) -> &AffectedPackages {
        &self.affected
    }

    /// Whether nothing changed.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.changed.is_empty()
            && self.importers.is_empty()
            && self.affected.closure_changed.is_empty()
            && self.affected.removed_identities.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct IdentityKey<'l> {
    name: &'l str,
    version: &'l str,
    source: Option<&'l str>,
    patch: Option<&'l str>,
}

fn identity(p: &ViewPackage) -> IdentityKey<'_> {
    IdentityKey {
        name: &p.name,
        version: &p.version,
        source: p.integrity.as_deref().or(p.resolution.as_deref()),
        patch: p.patch.as_deref(),
    }
}

struct Identities {
    old: Vec<u32>,
    new: Vec<u32>,
    in_old: Vec<bool>,
    in_new: Vec<bool>,
}

fn identities(old: &LockfileView, new: &LockfileView) -> Identities {
    fn intern<'a>(
        table: &mut FxHashMap<IdentityKey<'a>, u32>,
        packages: &'a [ViewPackage],
    ) -> Vec<u32> {
        packages
            .iter()
            .map(|p| {
                let next = table.len() as u32;
                *table.entry(identity(p)).or_insert(next)
            })
            .collect()
    }
    let mut table: FxHashMap<IdentityKey<'_>, u32> = FxHashMap::default();
    table.reserve(old.packages.len() + 64);
    let old_ids = intern(&mut table, &old.packages);
    let new_ids = intern(&mut table, &new.packages);
    let n = table.len();
    let mut in_old = vec![false; n];
    let mut in_new = vec![false; n];
    for &i in &old_ids {
        in_old[i as usize] = true;
    }
    for &i in &new_ids {
        in_new[i as usize] = true;
    }
    Identities {
        old: old_ids,
        new: new_ids,
        in_old,
        in_new,
    }
}

struct Classes {
    old: Vec<u32>,
    new: Vec<u32>,
}

type ClassEdge = (u32, u8, u32);

fn class_edges<'l>(
    lock: &'l LockfileView,
    id_to_index: &HashMap<&str, u32>,
    strings: &mut FxHashMap<&'l str, u32>,
) -> Vec<Vec<ClassEdge>> {
    let mut intern = |s: &'l str| {
        let next = strings.len() as u32;
        *strings.entry(s).or_insert(next)
    };
    lock.packages
        .iter()
        .map(|p| {
            p.dependencies
                .iter()
                .map(|e| {
                    let name = intern(e.name.as_str());
                    match &e.target {
                        ViewTarget::Package(id) => match id_to_index.get(id.as_str()) {
                            Some(&target) => (name, 0, target),
                            None => (name, 1, intern(id.as_str())),
                        },
                        ViewTarget::Importer(p) => (name, 2, intern(p.as_str())),
                        ViewTarget::Unresolved(s) => (name, 3, intern(s.as_str())),
                    }
                })
                .collect()
        })
        .collect()
}

// Worklist refinement. `None` when the graph would force more than a linear
// amount of work; the caller then treats every closure as changed.
fn classes<'l>(old: &'l LockfileView, new: &'l LockfileView, ids: &Identities) -> Option<Classes> {
    let old_by_id: HashMap<&str, u32> = old
        .packages
        .iter()
        .enumerate()
        .map(|(i, p)| (p.id.as_str(), i as u32))
        .collect();
    let new_by_id: HashMap<&str, u32> = new
        .packages
        .iter()
        .enumerate()
        .map(|(i, p)| (p.id.as_str(), i as u32))
        .collect();
    let mut strings: FxHashMap<&'l str, u32> = FxHashMap::default();
    let sides = [
        class_edges(old, &old_by_id, &mut strings),
        class_edges(new, &new_by_id, &mut strings),
    ];
    let mut class = [ids.old.clone(), ids.new.clone()];
    let mut rev = [
        vec![Vec::<u32>::new(); class[0].len()],
        vec![Vec::<u32>::new(); class[1].len()],
    ];
    let mut edge_count = 0usize;
    for side in 0..2 {
        for (src, edges) in sides[side].iter().enumerate() {
            edge_count += edges.len();
            for &(_, kind, target) in edges {
                if kind == 0 {
                    let t = target as usize;
                    if t < rev[side].len() {
                        rev[side][t].push(src as u32);
                    }
                }
            }
        }
    }
    let n = class[0].len() + class[1].len();
    let budget = 64usize.saturating_mul(n.saturating_add(edge_count).saturating_add(1));
    let mut work = 0usize;
    let mut next_id = ids.in_old.len() as u32;
    let mut size: HashMap<u32, usize> = HashMap::new();
    for classes in &class {
        for &c in classes {
            *size.entry(c).or_default() += 1;
        }
    }
    type Members = Vec<(u8, u32)>;
    let mut batch = Members::with_capacity(n);
    for (side, classes) in class.iter().enumerate() {
        batch.extend((0..classes.len()).map(|i| (side as u8, i as u32)));
    }
    let mut queued = [vec![false; class[0].len()], vec![false; class[1].len()]];
    while !batch.is_empty() {
        let mut groups: HashMap<u32, HashMap<Vec<u32>, Members>> = HashMap::new();
        let mut dirty_count: HashMap<u32, usize> = HashMap::new();
        for (side_u, i_u) in batch.drain(..) {
            queued[side_u as usize][i_u as usize] = false;
            let side = side_u as usize;
            let i = i_u as usize;
            let edges = &sides[side][i];
            work += 1 + edges.len();
            if work > budget {
                return None;
            }
            let mut sig = Vec::with_capacity(edges.len() * 3);
            for &(name, kind, target) in edges {
                let target = if kind == 0 {
                    class[side][target as usize]
                } else {
                    target
                };
                sig.extend([name, u32::from(kind), target]);
            }
            let cid = class[side][i];
            *dirty_count.entry(cid).or_default() += 1;
            groups
                .entry(cid)
                .or_default()
                .entry(sig)
                .or_default()
                .push((side_u, i_u));
        }
        let mut moved: Vec<(u8, u32)> = Vec::new();
        for (cid, by_sig) in groups {
            let full =
                dirty_count.get(&cid).copied().unwrap_or(0) == size.get(&cid).copied().unwrap_or(0);
            let keep = if full && by_sig.len() > 1 {
                by_sig
                    .iter()
                    .max_by_key(|(_, members)| members.len())
                    .map(|(sig, _)| sig.clone())
            } else if full {
                continue;
            } else {
                None
            };
            for (sig, members) in by_sig {
                if keep.as_ref().is_some_and(|k| k == &sig) {
                    continue;
                }
                let new_id = next_id;
                next_id = next_id.saturating_add(1);
                if let Some(left) = size.get_mut(&cid) {
                    *left = left.saturating_sub(members.len());
                }
                size.insert(new_id, members.len());
                for (side_u, i_u) in members {
                    class[side_u as usize][i_u as usize] = new_id;
                    moved.push((side_u, i_u));
                }
            }
        }
        for (side_u, i_u) in moved {
            for &src in &rev[side_u as usize][i_u as usize] {
                work += 1;
                if work > budget {
                    return None;
                }
                if !std::mem::replace(&mut queued[side_u as usize][src as usize], true) {
                    batch.push((side_u, src));
                }
            }
        }
    }
    let [old, new] = class;
    Some(Classes { old, new })
}

/// Computes the diff from `old` to `new`.
pub fn diff_views(old: &LockfileView, new: &LockfileView) -> LockDiff {
    let ids = identities(old, new);
    let mut out = LockDiff::default();
    let mut same_id: Vec<Option<usize>> = vec![None; new.packages.len()];
    let (mut i, mut j) = (0, 0);
    let (op, np) = (&old.packages, &new.packages);
    while i < op.len() || j < np.len() {
        match merge_order(op.get(i).map(|p| &p.id), np.get(j).map(|p| &p.id)) {
            Ordering::Less => {
                out.removed.push(op[i].id.clone());
                i += 1;
            }
            Ordering::Greater => {
                out.added.push(np[j].id.clone());
                j += 1;
            }
            Ordering::Equal => {
                same_id[j] = Some(i);
                let (a, b) = (&op[i], &np[j]);
                let mut fields = ChangedFields::empty();
                fields.set(ChangedFields::NAME, a.name != b.name);
                fields.set(ChangedFields::VERSION, a.version != b.version);
                fields.set(ChangedFields::INTEGRITY, a.integrity != b.integrity);
                fields.set(ChangedFields::RESOLUTION, a.resolution != b.resolution);
                fields.set(ChangedFields::PATCH, a.patch != b.patch);
                fields.set(
                    ChangedFields::DEPENDENCIES,
                    !same_edges(&a.dependencies, &b.dependencies),
                );
                fields.set(
                    ChangedFields::METADATA,
                    a.flags != b.flags || a.platform != b.platform,
                );
                if !fields.is_empty() {
                    out.changed.push(PackageChange {
                        id: b.id.clone(),
                        name: b.name.clone(),
                        old_version: a.version.clone(),
                        new_version: b.version.clone(),
                        fields,
                    });
                }
                i += 1;
                j += 1;
            }
        }
    }
    let mut versions: BTreeMap<&str, (BTreeSet<&str>, BTreeSet<&str>)> = BTreeMap::new();
    for p in op {
        versions.entry(&p.name).or_default().0.insert(&p.version);
    }
    for p in np {
        versions.entry(&p.name).or_default().1.insert(&p.version);
    }
    for (name, (a, b)) in versions {
        if a != b {
            out.version_changes.push(VersionChange {
                name: name.to_string(),
                removed: a.difference(&b).map(|s| s.to_string()).collect(),
                added: b.difference(&a).map(|s| s.to_string()).collect(),
            });
        }
    }
    match classes(old, new, &ids) {
        Some(classes) => {
            let (affected, reached) = affected_views(old, new, &ids, &classes, &same_id);
            out.affected = affected;
            out.importers = importer_diffs(old, new, &ids, &classes, &reached);
            out
        }
        None => conservative_closures(out, old, new, &ids),
    }
}

/// Computes the per-package diff from two lockfile implementations.
pub fn diff(old: &dyn Lockfile, new: &dyn Lockfile) -> Result<LockDiff, Error> {
    let old = view(old)?;
    let new = view(new)?;
    Ok(diff_views(&old, &new))
}

fn conservative_closures(
    mut out: LockDiff,
    old: &LockfileView,
    new: &LockfileView,
    ids: &Identities,
) -> LockDiff {
    let mut affected = AffectedPackages::default();
    for (j, p) in new.packages.iter().enumerate() {
        if !ids.in_old[ids.new[j] as usize] {
            affected.identity_changed.insert(p.id.clone());
        }
        affected.closure_changed.insert(p.id.clone());
    }
    for (i, p) in old.packages.iter().enumerate() {
        if !ids.in_new[ids.old[i] as usize] {
            affected.removed_identities.insert(p.id.clone());
        }
    }
    let mut importers = Vec::new();
    let mut push = |path: String, status: ImporterStatus, edges: &[ViewEdge]| {
        let mut names: Vec<String> = edges.iter().map(|e| e.name.clone()).collect();
        names.sort();
        names.dedup();
        if status != ImporterStatus::Present || !names.is_empty() {
            importers.push(ImporterDiff {
                path,
                status,
                changed: Vec::new(),
                affected: names,
            });
        }
    };
    let (oi, ni) = (&old.importers, &new.importers);
    let (mut i, mut j) = (0, 0);
    while i < oi.len() || j < ni.len() {
        match merge_order(oi.get(i).map(|x| &x.path), ni.get(j).map(|x| &x.path)) {
            Ordering::Less => {
                push(
                    oi[i].path.clone(),
                    ImporterStatus::Removed,
                    &oi[i].dependencies,
                );
                i += 1;
            }
            Ordering::Greater => {
                push(
                    ni[j].path.clone(),
                    ImporterStatus::Added,
                    &ni[j].dependencies,
                );
                j += 1;
            }
            Ordering::Equal => {
                let mut edges = oi[i].dependencies.clone();
                edges.extend(ni[j].dependencies.iter().cloned());
                push(ni[j].path.clone(), ImporterStatus::Present, &edges);
                i += 1;
                j += 1;
            }
        }
    }
    out.affected = affected;
    out.importers = importers;
    out
}

fn merge_order(a: Option<&String>, b: Option<&String>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => a.cmp(b),
        (Some(_), None) => Ordering::Less,
        (None, _) => Ordering::Greater,
    }
}

fn same_edges(a: &[ViewEdge], b: &[ViewEdge]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.name == y.name && x.kind == y.kind && x.target == y.target)
}

fn affected_views(
    old: &LockfileView,
    new: &LockfileView,
    ids: &Identities,
    classes: &Classes,
    same_id: &[Option<usize>],
) -> (AffectedPackages, FixedBitSet) {
    let mut old_classes = FixedBitSet::with_capacity(
        classes
            .old
            .iter()
            .chain(&classes.new)
            .max()
            .map_or(0, |&m| m as usize + 1),
    );
    for &c in &classes.old {
        old_classes.insert(c as usize);
    }
    let mut result = AffectedPackages::default();
    let mut seeds = Vec::new();
    for (j, p) in new.packages.iter().enumerate() {
        let ident = ids.new[j];
        if !ids.in_old[ident as usize] {
            result.identity_changed.insert(p.id.clone());
            seeds.push(j);
            continue;
        }
        let unchanged = match same_id[j].filter(|&i| ids.old[i] == ident) {
            Some(i) => classes.old[i] == classes.new[j],
            None => old_classes.contains(classes.new[j] as usize),
        };
        if !unchanged {
            seeds.push(j);
        }
    }
    for (i, p) in old.packages.iter().enumerate() {
        if !ids.in_new[ids.old[i] as usize] {
            result.removed_identities.insert(p.id.clone());
        }
    }
    let reached = reach(new, &seeds, true);
    result.closure_changed = reached.ones().map(|i| new.packages[i].id.clone()).collect();
    (result, reached)
}

fn reach(view: &LockfileView, seeds: &[usize], reverse: bool) -> FixedBitSet {
    let mut seen = FixedBitSet::with_capacity(view.packages.len());
    let mut stack: Vec<usize> = Vec::new();
    for &s in seeds {
        if !seen.put(s) {
            stack.push(s);
        }
    }
    let by_id: HashMap<&str, usize> = view
        .packages
        .iter()
        .enumerate()
        .map(|(i, p)| (p.id.as_str(), i))
        .collect();
    if !reverse {
        while let Some(n) = stack.pop() {
            for e in &view.packages[n].dependencies {
                if let ViewTarget::Package(id) = &e.target
                    && let Some(&t) = by_id.get(id.as_str())
                    && !seen.put(t)
                {
                    stack.push(t);
                }
            }
        }
    } else {
        let mut rev: Vec<Vec<usize>> = vec![Vec::new(); view.packages.len()];
        for (src, p) in view.packages.iter().enumerate() {
            for e in &p.dependencies {
                if let ViewTarget::Package(id) = &e.target
                    && let Some(&t) = by_id.get(id.as_str())
                {
                    rev[t].push(src);
                }
            }
        }
        while let Some(n) = stack.pop() {
            for &src in &rev[n] {
                if !seen.put(src) {
                    stack.push(src);
                }
            }
        }
    }
    seen
}

fn direct(view: &LockfileView, e: &ViewEdge) -> DirectDep {
    let version = match &e.target {
        ViewTarget::Package(id) => view.package(id).map(|p| p.version.clone()),
        _ => None,
    };
    DirectDep {
        kind: e.kind,
        target: e.target.clone(),
        version,
    }
}

fn key(e: &ViewEdge) -> (&str, ViewDepKind) {
    (e.name.as_str(), e.kind)
}

fn importer_diffs(
    old: &LockfileView,
    new: &LockfileView,
    ids: &Identities,
    classes: &Classes,
    reached: &FixedBitSet,
) -> Vec<ImporterDiff> {
    let (oi, ni) = (&old.importers, &new.importers);
    let mut out = Vec::new();
    let old_by_id: HashMap<&str, usize> = old
        .packages
        .iter()
        .enumerate()
        .map(|(i, p)| (p.id.as_str(), i))
        .collect();
    let new_by_id: HashMap<&str, usize> = new
        .packages
        .iter()
        .enumerate()
        .map(|(i, p)| (p.id.as_str(), i))
        .collect();
    let target_index =
        |packages: &LockfileView, by_id: &HashMap<&str, usize>, e: &ViewEdge| -> Option<usize> {
            match &e.target {
                ViewTarget::Package(id) => by_id.get(id.as_str()).copied(),
                _ => {
                    let _ = packages;
                    None
                }
            }
        };
    let (mut i, mut j) = (0, 0);
    while i < oi.len() || j < ni.len() {
        let (a, b, status) =
            match merge_order(oi.get(i).map(|x| &x.path), ni.get(j).map(|x| &x.path)) {
                Ordering::Less => {
                    i += 1;
                    (Some(i - 1), None, ImporterStatus::Removed)
                }
                Ordering::Greater => {
                    j += 1;
                    (None, Some(j - 1), ImporterStatus::Added)
                }
                Ordering::Equal => {
                    i += 1;
                    j += 1;
                    (Some(i - 1), Some(j - 1), ImporterStatus::Present)
                }
            };
        let path = match (a, b) {
            (_, Some(b)) => ni[b].path.clone(),
            (Some(a), None) => oi[a].path.clone(),
            (None, None) => continue,
        };
        let a_edges = a.map_or(&[][..], |x| oi[x].dependencies.as_slice());
        let b_edges = b.map_or(&[][..], |x| ni[x].dependencies.as_slice());
        let mut changed = Vec::new();
        let mut repointed = FixedBitSet::with_capacity(b_edges.len());
        let (mut x, mut y) = (0, 0);
        while x < a_edges.len() || y < b_edges.len() {
            let ord = match (a_edges.get(x), b_edges.get(y)) {
                (Some(ea), Some(eb)) => key(ea).cmp(&key(eb)),
                (Some(_), None) => Ordering::Less,
                (None, _) => Ordering::Greater,
            };
            let (pa, pb) = match ord {
                Ordering::Less => (Some(x), None),
                Ordering::Greater => (None, Some(y)),
                Ordering::Equal => (Some(x), Some(y)),
            };
            x += usize::from(pa.is_some());
            y += usize::from(pb.is_some());
            let same = match (pa, pb) {
                (Some(pa), Some(pb)) => {
                    let ta = target_index(old, &old_by_id, &a_edges[pa]);
                    let tb = target_index(new, &new_by_id, &b_edges[pb]);
                    match (ta, tb) {
                        (Some(ta), Some(tb)) => {
                            let same = ids.old[ta] == ids.new[tb];
                            if same && classes.old[ta] != classes.new[tb] {
                                repointed.insert(pb);
                            }
                            same
                        }
                        _ => a_edges[pa].target == b_edges[pb].target,
                    }
                }
                _ => false,
            };
            if !same {
                let name = match (pa, pb) {
                    (Some(k), _) => a_edges[k].name.clone(),
                    (None, Some(k)) => b_edges[k].name.clone(),
                    (None, None) => unreachable!("merge-join yields at least one side"),
                };
                changed.push(DirectDepChange {
                    name,
                    old: pa.map(|k| direct(old, &a_edges[k])),
                    new: pb.map(|k| direct(new, &b_edges[k])),
                });
            }
        }
        let mut affected: Vec<String> = b_edges
            .iter()
            .enumerate()
            .filter(|&(k, e)| {
                repointed.contains(k)
                    || target_index(new, &new_by_id, e).is_some_and(|t| reached.contains(t))
            })
            .map(|(_, e)| e.name.clone())
            .collect();
        affected.dedup();
        if status != ImporterStatus::Present || !changed.is_empty() || !affected.is_empty() {
            out.push(ImporterDiff {
                path,
                status,
                changed,
                affected,
            });
        }
    }
    out
}
