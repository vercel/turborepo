//! vlt lockfile (`vlt-lock.json`) support.
//!
//! The lockfile stores the install graph directly:
//!
//! - `nodes` maps a dependency id to `[flags, name, integrity?, resolved?,
//!   ...]`. Only external packages are listed, the root and the workspaces are
//!   not.
//! - `edges` maps `"<from id> <dependency name>"` to `"<type> <spec> <to id>"`.
//!   The target is the id of a node, the id of the root or of a workspace
//!   (which are not in `nodes`), or `MISSING` for an optional dependency that
//!   was not installed.
//!
//! A node id already tells packages that resolved differently apart (version,
//! registry, peer context), so an edge to a node names exactly one package
//! and resolution never has to guess from a name and a range. An edge to a
//! workspace is not a package here: vlt writes one whenever a dependency is
//! satisfied by a workspace, including for a dependency of a registry
//! package. See [`Lockfile::linked_workspaces`] and [`Lockfile::subgraph`]
//! for how those are kept when pruning.

use std::{
    any::Any,
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
};

use serde::{
    Serialize,
    ser::{SerializeMap, Serializer},
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::{LinkedWorkspace, Lockfile, Package, PackageSource};

/// The only `lockfileVersion` vlt reads or writes.
const LOCKFILE_VERSION: u64 = 1;
/// Dependency id of the project root.
const ROOT_IMPORTER: &str = "file~_d";
const WORKSPACE_PREFIX: &str = "workspace~";
const NODES_HEADER: &str = "  \"nodes\": {";
/// The top-level keys vlt writes, in the order it writes them.
const LOCKFILE_VERSION_KEY: &str = "lockfileVersion";
const OPTIONS_KEY: &str = "options";
const NODES_KEY: &str = "nodes";
const EDGES_KEY: &str = "edges";
const KNOWN_KEYS: [&str; 4] = [LOCKFILE_VERSION_KEY, OPTIONS_KEY, NODES_KEY, EDGES_KEY];
/// Slots of a node this module reads. The rest is carried as is.
const NODE_FLAGS: usize = 0;
const NODE_NAME: usize = 1;
const NODE_INTEGRITY: usize = 2;
const NODE_RESOLVED: usize = 3;
const NODE_LOCATION: usize = 4;
/// Bits of a node's flags. Any other bit (vlt has one for Brotli tarballs)
/// is kept untouched.
const FLAG_OPTIONAL: u64 = 1;
const FLAG_DEV: u64 = 2;
/// Dependency types an edge can have.
const EDGE_DEV: &str = "dev";
const EDGE_OPTIONAL: &str = "optional";
const EDGE_PEER_OPTIONAL: &str = "peerOptional";

#[derive(Debug, Error)]
pub enum Error {
    #[error(
        "Unsupported vlt lockfile version: {0}. This version of turbo reads lockfile version \
         {supported}. A newer version of turbo may be required.",
        supported = LOCKFILE_VERSION
    )]
    UnsupportedVersion(String),
    #[error("Invalid vlt lockfile: {0}")]
    Invalid(String),
    #[error(
        "vlt-lock.json links '{from}' to the workspace '{workspace}', which is not part of the \
         pruned output"
    )]
    MissingWorkspace { from: String, workspace: String },
}

/// One `"<from id> <name>": "<type> <spec> <to id>"` entry. Ids and names
/// hold no spaces while a spec may (`>=1 <2`), so the key splits on its first
/// space and the target follows the last space of the value.
#[derive(Debug, Clone)]
struct Edge {
    key: String,
    value: String,
    from_len: usize,
    to_start: usize,
}

impl Edge {
    fn new(key: String, value: String) -> Result<Self, Error> {
        let invalid = || {
            Error::Invalid(format!(
                "unexpected edge '{}': '{}'",
                redact_url_bearing(&key),
                redact_url_bearing(&value),
            ))
        };
        let from_len = key.find(' ').ok_or_else(invalid)?;
        let to_start = value.rfind(' ').ok_or_else(invalid)? + 1;
        Ok(Self {
            key,
            value,
            from_len,
            to_start,
        })
    }

    fn from(&self) -> &str {
        &self.key[..self.from_len]
    }

    /// The name the dependency is declared under.
    fn name(&self) -> &str {
        &self.key[self.from_len + 1..]
    }

    fn to(&self) -> &str {
        &self.value[self.to_start..]
    }

    /// The dependency type: `prod`, `dev`, `optional`, `peer` or
    /// `peerOptional`.
    fn kind(&self) -> &str {
        self.value.split(' ').next().unwrap_or_default()
    }
}

#[derive(Debug)]
pub struct VltLockfile {
    /// Top-level keys in document order. The four keys vlt writes are always
    /// in here, anything else is found in `other` and written back as is.
    key_order: Vec<String>,
    lockfile_version: Value,
    options: Map<String, Value>,
    // `nodes` and `edges` stay in document order: `serde_json` is built with
    // `preserve_order`. vlt sorts them with a locale aware comparison, and
    // keeping the order means a subgraph is written the way vlt would write
    // it without redoing that sort.
    nodes: Map<String, Value>,
    edges: Vec<Edge>,
    other: Map<String, Value>,
    edges_from: HashMap<String, Vec<usize>>,
}

impl VltLockfile {
    pub fn load(content: &[u8]) -> Result<Self, crate::Error> {
        let Value::Object(document) = serde_json::from_slice::<Value>(content)? else {
            return Err(Error::Invalid("expected an object".into()).into());
        };
        let object = |key: &str, value: Value| match value {
            Value::Object(entries) => Ok(entries),
            _ => Err(Error::Invalid(format!("`{key}` must be an object"))),
        };

        let mut key_order = Vec::with_capacity(document.len().max(KNOWN_KEYS.len()));
        let mut lockfile_version = Value::Null;
        let mut options = Map::new();
        let mut nodes = Map::new();
        let mut edges = Vec::new();
        let mut other = Map::new();
        for (key, value) in document {
            match key.as_str() {
                LOCKFILE_VERSION_KEY => lockfile_version = value,
                OPTIONS_KEY => options = object(OPTIONS_KEY, value)?,
                NODES_KEY => nodes = object(NODES_KEY, value)?,
                EDGES_KEY => {
                    edges = object(EDGES_KEY, value)?
                        .into_iter()
                        .map(|(key, value)| match value {
                            Value::String(value) => Edge::new(key, value),
                            _ => Err(Error::Invalid(format!(
                                "edge '{}' must be a string",
                                redact_url_bearing(&key)
                            ))),
                        })
                        .collect::<Result<_, _>>()?;
                }
                _ => {
                    other.insert(key.clone(), value);
                }
            }
            key_order.push(key);
        }
        // vlt writes all four keys. Without one of them there is no order to
        // keep, so they go first, the way vlt lays them out.
        if KNOWN_KEYS
            .iter()
            .any(|key| !key_order.iter().any(|seen| seen == key))
        {
            key_order.retain(|key| !KNOWN_KEYS.contains(&key.as_str()));
            key_order.splice(0..0, KNOWN_KEYS.map(str::to_owned));
        }

        // vlt only reads the version it writes, anything else is a format this
        // module knows nothing about.
        if lockfile_version != LOCKFILE_VERSION {
            let found = serde_json::to_string(&lockfile_version)?;
            return Err(Error::UnsupportedVersion(found).into());
        }
        // Everything past the flags is optional, and carried without a look.
        for (id, node) in &nodes {
            let flags = node.get(NODE_FLAGS).and_then(Value::as_u64);
            if !node.is_array() || flags.is_none() {
                return Err(Error::Invalid(format!(
                    "node '{}' must be an array that starts with its flags",
                    redact_url_bearing(id)
                ))
                .into());
            }
        }

        Ok(Self::new(
            key_order,
            lockfile_version,
            options,
            nodes,
            edges,
            other,
        ))
    }

    fn new(
        key_order: Vec<String>,
        lockfile_version: Value,
        options: Map<String, Value>,
        nodes: Map<String, Value>,
        edges: Vec<Edge>,
        other: Map<String, Value>,
    ) -> Self {
        let mut edges_from: HashMap<String, Vec<usize>> = HashMap::with_capacity(nodes.len());
        for (index, edge) in edges.iter().enumerate() {
            match edges_from.get_mut(edge.from()) {
                Some(indices) => indices.push(index),
                None => {
                    edges_from.insert(edge.from().to_owned(), vec![index]);
                }
            }
        }
        Self {
            key_order,
            lockfile_version,
            options,
            nodes,
            edges,
            other,
            edges_from,
        }
    }

    /// The package behind a dependency id, `None` for anything that is not an
    /// external package: `MISSING`, the root or a workspace.
    fn package(&self, id: &str) -> Option<Package> {
        let node = self.nodes.get(id)?;
        Some(Package {
            key: id.to_owned(),
            version: node_version(id, node),
        })
    }

    fn edges_of(&self, id: &str) -> impl Iterator<Item = &Edge> {
        self.edges_from
            .get(id)
            .into_iter()
            .flatten()
            .map(|index| &self.edges[*index])
    }

    /// The edge an importer declares under this dependency name.
    fn importer_edge(&self, importer: &str, name: &str) -> Option<&Edge> {
        self.edges_of(importer).find(|edge| edge.name() == name)
    }

    /// Ids of the nodes reachable from the importers without crossing an
    /// edge of one of these types. Importers other than the given ones are
    /// never walked through, they are not nodes.
    fn reachable_without(&self, importers: &HashSet<String>, kinds: &[&str]) -> HashSet<String> {
        let mut reached: HashSet<String> = HashSet::new();
        let mut queue: Vec<&str> = importers.iter().map(String::as_str).collect();
        while let Some(id) = queue.pop() {
            for edge in self.edges_of(id) {
                if kinds.contains(&edge.kind()) {
                    continue;
                }
                let to = edge.to();
                if self.nodes.contains_key(to) && !reached.contains(to) {
                    reached.insert(to.to_owned());
                    queue.push(to);
                }
            }
        }
        reached
    }

    /// Sets the `dev` and `optional` flags of every node the way vlt does: a
    /// node is dev (or optional) only when each path from an importer crosses
    /// a dev (or optional) edge. Removing a workspace can leave a package with
    /// nothing but such paths.
    fn recompute_flags(&mut self, importers: &HashSet<String>) {
        let non_dev = self.reachable_without(importers, &[EDGE_DEV]);
        let non_optional = self.reachable_without(importers, &[EDGE_OPTIONAL, EDGE_PEER_OPTIONAL]);
        for (id, node) in self.nodes.iter_mut() {
            // `load` checked that every node starts with its flags
            let Some(flags) = node.get_mut(NODE_FLAGS) else {
                continue;
            };
            let Some(current) = flags.as_u64() else {
                continue;
            };
            let mut updated = current & !(FLAG_DEV | FLAG_OPTIONAL);
            if !non_dev.contains(id) {
                updated |= FLAG_DEV;
            }
            if !non_optional.contains(id) {
                updated |= FLAG_OPTIONAL;
            }
            *flags = updated.into();
        }
    }

    /// `options` without the catalogs. A catalog edit only moves the edges
    /// that reference the entry, which the changed packages already show.
    ///
    /// Everything else is treated as global, which is conservative for
    /// `registries`: vlt only writes the aliases the graph uses, so the first
    /// dependency from a new registry adds an entry here.
    fn resolution_options(&self) -> HashMap<&str, &Value> {
        self.options
            .iter()
            .filter(|(key, _)| *key != "catalog" && *key != "catalogs")
            .map(|(key, value)| (key.as_str(), value))
            .collect()
    }
}

/// The lockfile as vlt lays it out, serialized without copying it.
struct Document<'a>(&'a VltLockfile);

impl Serialize for Document<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let lockfile = self.0;
        let mut document = serializer.serialize_map(Some(lockfile.key_order.len()))?;
        for key in &lockfile.key_order {
            match key.as_str() {
                LOCKFILE_VERSION_KEY => {
                    document.serialize_entry(key, &lockfile.lockfile_version)?
                }
                OPTIONS_KEY => document.serialize_entry(key, &lockfile.options)?,
                NODES_KEY => document.serialize_entry(key, &lockfile.nodes)?,
                EDGES_KEY => document.serialize_entry(key, &Edges(&lockfile.edges))?,
                _ => document.serialize_entry(key, &lockfile.other.get(key))?,
            }
        }
        document.end()
    }
}

struct Edges<'a>(&'a [Edge]);

impl Serialize for Edges<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut edges = serializer.serialize_map(Some(self.0.len()))?;
        for edge in self.0 {
            edges.serialize_entry(&edge.key, &edge.value)?;
        }
        edges.end()
    }
}

impl VltLockfile {
    pub(crate) fn diff_view(&self) -> crate::diff::LockfileView {
        use crate::diff::{
            LockfileView, ViewDepKind, ViewEdge, ViewFlags, ViewImporter, ViewMeta, ViewPackage,
            ViewTarget, normalize_importer_path,
        };

        let edge_kind = |kind: &str| match kind {
            "dev" => ViewDepKind::Dev,
            "optional" => ViewDepKind::Optional,
            "peer" | "peerOptional" => ViewDepKind::Peer,
            _ => ViewDepKind::Prod,
        };
        let target = |to: &str| -> ViewTarget {
            if self.nodes.contains_key(to) {
                ViewTarget::Package(to.to_string())
            } else if to == ROOT_IMPORTER {
                ViewTarget::Importer(".".to_string())
            } else if let Some(path) = workspace_path(to) {
                ViewTarget::Importer(normalize_importer_path(&path))
            } else {
                ViewTarget::Unresolved(to.to_string())
            }
        };
        let edges = |from: &str| -> Vec<ViewEdge> {
            self.edges_of(from)
                .map(|edge| ViewEdge {
                    name: edge.name().to_string(),
                    kind: edge_kind(edge.kind()),
                    target: target(edge.to()),
                    specifier: None,
                })
                .collect()
        };

        let mut packages = Vec::new();
        for (id, node) in &self.nodes {
            let flags = node.get(NODE_FLAGS).and_then(Value::as_u64).unwrap_or(0);
            let name = node
                .get(NODE_NAME)
                .and_then(Value::as_str)
                .unwrap_or(id.as_str());
            let version = if id.starts_with("remote~") {
                node_version(id, node)
            } else {
                id_version(id)
            };
            let mut pkg = ViewPackage::new(id.clone(), name, version);
            pkg.integrity = node
                .get(NODE_INTEGRITY)
                .and_then(Value::as_str)
                .map(str::to_string);
            pkg.resolution = node
                .get(NODE_RESOLVED)
                .and_then(Value::as_str)
                .map(str::to_string);
            pkg.dependencies = edges(id);
            pkg.flags = ViewFlags {
                dev: flags & FLAG_DEV != 0,
                optional: flags & FLAG_OPTIONAL != 0,
                peer: false,
                bundled: false,
            };
            packages.push(pkg);
        }

        let mut importer_ids: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::from([ROOT_IMPORTER.to_string()]);
        for edge in &self.edges {
            if edge.from() == ROOT_IMPORTER || edge.from().starts_with(WORKSPACE_PREFIX) {
                importer_ids.insert(edge.from().to_string());
            }
        }
        let mut importers = Vec::new();
        for id in importer_ids {
            let path = if id == ROOT_IMPORTER {
                ".".to_string()
            } else {
                workspace_path(&id).unwrap_or_else(|| ".".to_string())
            };
            let mut imp = ViewImporter::new(&path);
            imp.dependencies = edges(&id);
            importers.push(imp);
        }
        LockfileView::from_parts(packages, importers, Default::default(), ViewMeta::default())
    }
}

impl Lockfile for VltLockfile {
    #[tracing::instrument(skip_all)]
    fn resolve_package(
        &self,
        workspace_path: &str,
        name: &str,
        _version: &str,
    ) -> Result<Option<Package>, crate::Error> {
        // `all_dependencies` hands out dependency ids, which already name the
        // package no matter which workspace asks.
        if let Some(package) = self.package(name) {
            return Ok(Some(package));
        }
        // Otherwise this is a dependency declared by a workspace. A workspace
        // without dependencies has no edges, so an unknown one is not an
        // error.
        Ok(self
            .importer_edge(&importer_id(workspace_path), name)
            .and_then(|edge| self.package(edge.to())))
    }

    #[tracing::instrument(skip_all)]
    fn all_dependencies(
        &self,
        key: &str,
    ) -> Result<Option<Cow<'_, BTreeMap<String, String>>>, crate::Error> {
        if !self.nodes.contains_key(key) {
            return Ok(None);
        }
        let dependencies = self
            .edges_of(key)
            .filter_map(|edge| self.package(edge.to()))
            .map(|package| (package.key, package.version))
            .collect();
        Ok(Some(Cow::Owned(dependencies)))
    }

    fn transitive_edge_resolver(&self) -> Option<Box<dyn crate::TransitiveEdgeResolver + '_>> {
        Some(Box::new(VltEdgeResolver { lockfile: self }))
    }

    /// vlt satisfies a dependency with a workspace whenever the name and the
    /// range match, for a dependency of a registry package as well. It also
    /// installs the optional peers of a workspace. Neither shows up as a
    /// dependency between two workspaces, so they are reported here.
    fn linked_workspaces(
        &self,
        workspace_packages: &[String],
    ) -> Result<Vec<String>, crate::Error> {
        let importers = importers(workspace_packages);
        let reached = self.reachable_without(&importers, &[]);
        let mut linked: Vec<String> = self
            .edges
            .iter()
            .filter(|edge| {
                // A dev dependency on a workspace is the caller's call:
                // `turbo prune --production` leaves those behind.
                (importers.contains(edge.from()) && edge.kind() != EDGE_DEV)
                    || reached.contains(edge.from())
            })
            .filter(|edge| !importers.contains(edge.to()))
            .filter_map(|edge| workspace_path(edge.to()))
            .collect();
        linked.sort_unstable();
        linked.dedup();
        Ok(linked)
    }

    fn workspace_linked_workspaces(
        &self,
        consumer_workspace_path: &str,
    ) -> Result<Vec<LinkedWorkspace>, crate::Error> {
        let importer = importer_id(consumer_workspace_path);
        let single_importer = HashSet::from([importer.clone()]);
        let reached_all = self.reachable_without(&single_importer, &[]);
        let reached_non_dev = self.reachable_without(&single_importer, &[EDGE_DEV]);

        // Map linked workspace unix path -> whether at least one non-dev path reaches
        // it.
        let mut linked: BTreeMap<String, bool> = BTreeMap::new();
        for edge in &self.edges {
            let from_importer = edge.from() == importer;
            if !from_importer && !reached_all.contains(edge.from()) {
                continue;
            }
            if edge.to() == importer {
                continue;
            }
            let Some(target_path) = workspace_path(edge.to()) else {
                continue;
            };
            let non_dev = if from_importer {
                edge.kind() != EDGE_DEV
            } else {
                reached_non_dev.contains(edge.from()) && edge.kind() != EDGE_DEV
            };
            linked
                .entry(target_path)
                .and_modify(|has_non_dev| *has_non_dev |= non_dev)
                .or_insert(non_dev);
        }

        Ok(linked
            .into_iter()
            .map(|(path, has_non_dev)| LinkedWorkspace {
                path,
                dev_only: !has_non_dev,
            })
            .collect())
    }

    /// The lockfile `vlt install` writes for a project that is left with
    /// `workspace_packages`: the root, these workspaces, and every node one of
    /// them reaches.
    ///
    /// The nodes are found by walking the edges rather than taken from
    /// `packages` alone, since vlt installs things the workspace closures do
    /// not cover, such as the optional peers of a workspace.
    fn subgraph(
        &self,
        workspace_packages: &[String],
        packages: &[String],
    ) -> Result<Box<dyn Lockfile>, crate::Error> {
        for package in packages {
            if !self.nodes.contains_key(package) {
                return Err(crate::Error::MissingPackage(package.clone()));
            }
        }
        let importers = importers(workspace_packages);
        let mut retained = self.reachable_without(&importers, &[]);
        retained.extend(packages.iter().cloned());

        let mut edges = Vec::with_capacity(self.edges.len());
        for edge in &self.edges {
            let from_importer = importers.contains(edge.from());
            if !from_importer && !retained.contains(edge.from()) {
                continue;
            }
            let to = edge.to();
            if to.starts_with(WORKSPACE_PREFIX) && !importers.contains(to) {
                // An importer's edge to a workspace that is left behind goes
                // with it: `turbo prune --production` drops the declaration
                // from the pruned package.json as well. A package has no
                // manifest to fix, it would be installed without the link.
                if from_importer {
                    continue;
                }
                return Err(Error::MissingWorkspace {
                    from: redact_url_bearing(edge.from()).into_owned(),
                    workspace: workspace_path(to).unwrap_or_else(|| to.to_owned()),
                }
                .into());
            }
            edges.push(edge.clone());
        }
        let nodes = self
            .nodes
            .iter()
            .filter(|(id, _)| retained.contains(id.as_str()))
            .map(|(id, node)| (id.clone(), node.clone()))
            .collect();

        let mut pruned = Self::new(
            self.key_order.clone(),
            self.lockfile_version.clone(),
            self.options.clone(),
            nodes,
            edges,
            self.other.clone(),
        );
        pruned.recompute_flags(&importers);
        Ok(Box::new(pruned))
    }

    fn encode(&self) -> Result<Vec<u8>, crate::Error> {
        Ok(single_line_nodes(serde_json::to_string_pretty(&Document(self))?).into_bytes())
    }

    fn global_change(&self, other: &dyn Lockfile) -> bool {
        let any_other = other as &dyn Any;
        if let Some(other) = any_other.downcast_ref::<Self>() {
            self.lockfile_version != other.lockfile_version
                || self.resolution_options() != other.resolution_options()
        } else {
            true
        }
    }

    fn turbo_version(&self) -> Option<String> {
        let edge = self.importer_edge(ROOT_IMPORTER, "turbo")?;
        if !self.nodes.contains_key(edge.to()) {
            return None;
        }
        let version = id_version(edge.to());
        semver::Version::parse(&version).ok()?;
        Some(version)
    }

    fn human_name(&self, package: &Package) -> Option<String> {
        let name = self.nodes.get(&package.key)?.get(NODE_NAME)?.as_str()?;
        let version = if package.key.starts_with("remote~") {
            package.version.clone()
        } else {
            id_version(&package.key)
        };
        Some(format!("{name}@{version}"))
    }

    fn package_source(&self, package: &Package) -> PackageSource {
        match package.key.split('~').next() {
            Some("git") => PackageSource::Git,
            Some("file") => PackageSource::File,
            Some("workspace") => PackageSource::Workspace,
            _ => PackageSource::Registry,
        }
    }

    fn format_version(&self) -> Option<String> {
        serde_json::to_string(&self.lockfile_version).ok()
    }
}

/// Proves per-edge workspace independence for the shared closure DP.
///
/// Transitive edges come from `all_dependencies`, which only emits dependency
/// ids found in `nodes`. `resolve_package` returns such an id as is, without
/// looking at the workspace, so every workspace resolves the edge the same
/// way. Anything else is a declared dependency name and depends on who asks.
struct VltEdgeResolver<'a> {
    lockfile: &'a VltLockfile,
}

impl crate::TransitiveEdgeResolver for VltEdgeResolver<'_> {
    fn resolve_edge(
        &self,
        name: &str,
        _version: &str,
    ) -> Result<crate::TransitiveEdgeResolution, crate::Error> {
        Ok(match self.lockfile.package(name) {
            Some(package) => crate::TransitiveEdgeResolution::Global(Some(package)),
            None => crate::TransitiveEdgeResolution::WorkspaceSensitive,
        })
    }
}

/// Dependency ids of the root and of the workspaces at these paths.
fn importers(workspace_packages: &[String]) -> HashSet<String> {
    let mut importers: HashSet<String> = workspace_packages
        .iter()
        .map(|path| importer_id(path))
        .collect();
    importers.insert(ROOT_IMPORTER.to_owned());
    importers
}

/// Dependency id of the root (`""` or `.`) or of the workspace at this path.
/// The path has to be a unix one, the way vlt writes it on every platform.
fn importer_id(workspace_path: &str) -> String {
    match workspace_path {
        "" | "." => ROOT_IMPORTER.to_owned(),
        path => format!("{WORKSPACE_PREFIX}{}", encode_id_part(path)),
    }
}

/// The path of the workspace a dependency id names, `None` for any other id.
fn workspace_path(id: &str) -> Option<String> {
    let path = id.strip_prefix(WORKSPACE_PREFIX)?;
    Some(decode_id_part(path.split('~').next().unwrap_or_default()))
}

/// Escapes one part of a dependency id the way vlt does: `/` becomes `+` and
/// characters that are unsafe in a path or reserved by the id syntax become
/// `_` followed by a letter.
fn encode_id_part(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for ch in part.chars() {
        match ch {
            '/' => out.push('+'),
            '_' => out.push_str("__"),
            '+' => out.push_str("_p"),
            '\\' => out.push_str("_b"),
            ':' => out.push_str("_c"),
            '~' => out.push_str("_t"),
            '<' => out.push_str("_l"),
            '>' => out.push_str("_g"),
            '"' => out.push_str("_q"),
            '|' => out.push_str("_i"),
            '?' => out.push_str("_m"),
            '*' => out.push_str("_a"),
            ' ' => out.push_str("_s"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("_{:02X}", ch as u32)),
            ch => out.push(ch),
        }
    }
    if out.ends_with('.') {
        out.pop();
        out.push_str("_d");
    }
    out
}

/// Reverses [`encode_id_part`]. Like vlt, anything after a `_` that is not
/// an escape leaves the `_` as it is.
fn decode_id_part(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    let mut chars = part.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '+' => out.push('/'),
            '_' => {
                let literal = match chars.peek() {
                    Some('_') => Some('_'),
                    Some('p') => Some('+'),
                    Some('b') => Some('\\'),
                    Some('c') => Some(':'),
                    Some('t') => Some('~'),
                    Some('l') => Some('<'),
                    Some('g') => Some('>'),
                    Some('q') => Some('"'),
                    Some('i') => Some('|'),
                    Some('m') => Some('?'),
                    Some('a') => Some('*'),
                    Some('d') => Some('.'),
                    Some('s') => Some(' '),
                    _ => None,
                };
                if let Some(literal) = literal {
                    chars.next();
                    out.push(literal);
                    continue;
                }
                // `_XX`: a control character written as two hex digits, the
                // first of which is `0` or `1`.
                let mut ahead = chars.clone();
                let control = match (ahead.next(), ahead.next()) {
                    (Some(high @ ('0' | '1')), Some(low)) if low.is_ascii_hexdigit() => high
                        .to_digit(16)
                        .zip(low.to_digit(16))
                        .and_then(|(high, low)| char::from_u32(high * 16 + low)),
                    _ => None,
                };
                match control {
                    Some(control) => {
                        chars = ahead;
                        out.push(control);
                    }
                    None => out.push('_'),
                }
            }
            ch => out.push(ch),
        }
    }
    out
}

/// Redact URL-bearing identifiers or edge text before formatting into errors
/// so signed tarball URLs or credentials are never disclosed in diagnostics.
fn redact_url_bearing(value: &str) -> Cow<'_, str> {
    if value.contains("remote~") || value.contains("://") || value.contains("_c++") {
        let mut hasher = Sha256::new();
        hasher.update(b"vlt-redacted-v1\0");
        hasher.update(value.as_bytes());
        Cow::Owned(format!("<redacted#{}>", hex_prefix(hasher.finalize(), 8)))
    } else {
        Cow::Borrowed(value)
    }
}

fn hex_prefix(digest: impl AsRef<[u8]>, bytes: usize) -> String {
    let slice = &digest.as_ref()[..bytes.min(digest.as_ref().len())];
    let mut out = String::with_capacity(slice.len() * 2);
    for byte in slice {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn hash_optional_json(hasher: &mut Sha256, value: Option<&Value>) {
    match value {
        None | Some(Value::Null) => hasher.update([0u8]),
        Some(Value::String(s)) => {
            hasher.update([1u8]);
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
        }
        Some(other) => {
            let encoded = other.to_string();
            hasher.update([2u8]);
            hasher.update((encoded.len() as u64).to_le_bytes());
            hasher.update(encoded.as_bytes());
        }
    }
}

/// Canonical fingerprint of the installer-relevant node metadata (`integrity`,
/// `resolved`, `location`). Returns `None` when none of those slots are set.
fn node_metadata_fingerprint(node: &Value) -> Option<String> {
    let integrity = node.get(NODE_INTEGRITY);
    let resolved = node.get(NODE_RESOLVED);
    let location = node.get(NODE_LOCATION);
    let has_any = [integrity, resolved, location]
        .iter()
        .any(|slot| !matches!(slot, None | Some(Value::Null)));
    if !has_any {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(b"vlt-node-meta-v1\0");
    hash_optional_json(&mut hasher, integrity);
    hash_optional_json(&mut hasher, resolved);
    hash_optional_json(&mut hasher, location);
    Some(hex_prefix(hasher.finalize(), 16))
}

/// The version identity of a node for lockfile hashing and affected checks:
/// combines the version from its id with a canonical SHA-256 fingerprint of
/// `integrity`, `resolved`, and `location` so replacing tarball bytes or a
/// download source under the same id always invalidates task cache keys
/// without exposing signed URLs or credentials.
fn node_version(id: &str, node: &Value) -> String {
    if id.starts_with("remote~") {
        let mut hasher = Sha256::new();
        hasher.update(b"vlt-remote-v1\0");
        hasher.update((id.len() as u64).to_le_bytes());
        hasher.update(id.as_bytes());
        hash_optional_json(&mut hasher, node.get(NODE_INTEGRITY));
        hash_optional_json(&mut hasher, node.get(NODE_RESOLVED));
        hash_optional_json(&mut hasher, node.get(NODE_LOCATION));
        return format!("remote#{}", hex_prefix(hasher.finalize(), 16));
    }
    let base = id_version(id);
    match node_metadata_fingerprint(node) {
        Some(fp) => format!("{base}#{fp}"),
        None => base,
    }
}

/// The version a dependency id points at: the semver version of a registry
/// package, otherwise what identifies the package for its type (git
/// selector, file path or tarball url).
fn id_version(id: &str) -> String {
    let mut parts = id.split('~');
    match parts.next() {
        // `~<registry>~<name>@<version>`, with an optional peer context after.
        Some("") => {
            let specifier = decode_id_part(parts.nth(1).unwrap_or_default());
            match specifier.rsplit_once('@') {
                Some((_, version)) => version.to_owned(),
                None => specifier,
            }
        }
        // `git~<remote>~<selector>`
        Some("git") => decode_id_part(parts.nth(1).unwrap_or_default()),
        // `file~<path>`, `remote~<url>`, `workspace~<path>`
        _ => decode_id_part(parts.next().unwrap_or_default()),
    }
}

/// vlt pretty prints the lockfile, then puts every node on a single line. The
/// second step is a plain text replacement over everything after the `nodes`
/// key, redone here as is so the output is byte for byte what vlt writes.
fn single_line_nodes(json: String) -> String {
    let json = json + "\n";
    let mut parts = json.split(NODES_HEADER);
    let mut out = String::with_capacity(json.len());
    out.push_str(parts.next().unwrap_or_default());
    for part in parts {
        out.push_str(NODES_HEADER);
        out.push_str(&part.replace("\n      ", "").replace("\n    ]", "]"));
    }
    out
}

#[cfg(test)]
mod test {
    use pretty_assertions::assert_eq;
    use test_case::test_case;

    use super::*;

    // Written by `vlt install` for a project with the workspaces `apps/web`,
    // `packages/a` and `packages/b`.
    const LOCKFILE: &str = r#"{
  "lockfileVersion": 1,
  "options": {
    "registries": {
      "npm": "https://registry.npmjs.org/"
    }
  },
  "nodes": {
    "~npm~@sindresorhus+is@7.2.0": [2,"@sindresorhus/is","sha512-P1Cz1dWaFfR4IR+U13mqqiGsLFf1KbayybWwdd2vfctdV6hDpUkgCY0nKOLLTMSoRd/jJNjtbqzf13K8DCCXQw==","https://registry.npmjs.org/@sindresorhus/is/-/is-7.2.0.tgz"],
    "~npm~is-buffer@1.1.6": [0,"is-buffer","sha512-NcdALwpXkTm5Zvvbk7owOUSvVvBKDgKP5/ewfXEznmQFfs4ZRmanOeKBTjRVjka3QFoN6XJ+9F3USqfHqTaU5w==","https://registry.npmjs.org/is-buffer/-/is-buffer-1.1.6.tgz"],
    "~npm~is-even@1.0.0": [0,"is-even","sha512-LEhnkAdJqic4Dbqn58A0y52IXoHWlsueqQkKfMfdEnIYG8A1sm/GHidKkS6yvXlMoRrkM34csHnXQtOqcb+Jzg==","https://registry.npmjs.org/is-even/-/is-even-1.0.0.tgz"],
    "~npm~is-number@3.0.0": [0,"is-number","sha512-4cboCqIpliH+mAvFNegjZQ4kgKc3ZUhQVr3HvWbSh5q3WH2v82ct+T2Y1hdU5Gdtorx/cLifQjqCbL7bpznLTg==","https://registry.npmjs.org/is-number/-/is-number-3.0.0.tgz"],
    "~npm~is-number@6.0.0": [0,"is-number","sha512-Wu1VHeILBK8KAWJUAiSZQX94GmOE45Rg6/538fKwiloUu21KncEkYGPqob2oSZ5mUT73vLGrHQjKw3KMPwfDzg==","https://registry.npmjs.org/is-number/-/is-number-6.0.0.tgz"],
    "~npm~is-odd@0.1.2": [0,"is-odd","sha512-Ri7C2K7o5IrUU9UEI8losXJCCD/UtsaIrkR5sxIcFg4xQ9cRJXlWA5DQvTE0yDc0krvSNLsRGXN11UPS6KyfBw==","https://registry.npmjs.org/is-odd/-/is-odd-0.1.2.tgz"],
    "~npm~is-odd@3.0.1": [0,"is-odd","sha512-CQpnWPrDwmP1+SMHXZhtLtJv90yiyVfluGsX5iNCVkrhQtU3TQHsUWPG9wkdk9Lgd5yNpAg9jQEo90CBaXgWMA==","https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz"],
    "~npm~kind-of@3.2.2": [0,"kind-of","sha512-NOW9QQXMoZGg/oqnVNoNTTIFEIid1627WCffUBJEdMxYApq7mNE7CpzucIPc+ZQg25Phej7IJSmX3hO+oblOtQ==","https://registry.npmjs.org/kind-of/-/kind-of-3.2.2.tgz"],
    "~npm~left-pad@1.3.0": [0,"left-pad","sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQGinBN9yTQT3bFlCBy/aVx2HrNcqQGsdot8ghrjyrvMCoEA==","https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz"],
    "~npm~turbo-darwin-64@2.5.4": [3,"turbo-darwin-64","sha512-ah6YnH2dErojhFooxEzmvsoZQTMImaruZhFPfMKPBq8sb+hALRdvBNLqfc8NWlZq576FkfRZ/MSi4SHvVFT9PQ==","https://registry.npmjs.org/turbo-darwin-64/-/turbo-darwin-64-2.5.4.tgz",null,null,null,{  "os": [    "darwin"  ],  "cpu": [    "x64"  ]}],
    "~npm~turbo-darwin-arm64@2.5.4": [3,"turbo-darwin-arm64","sha512-2+Nx6LAyuXw2MdXb7pxqle3MYignLvS7OwtsP9SgtSBaMlnNlxl9BovzqdYAgkUW3AsYiQMJ/wBRb7d+xemM5A==","https://registry.npmjs.org/turbo-darwin-arm64/-/turbo-darwin-arm64-2.5.4.tgz",null,null,null,{  "os": [    "darwin"  ],  "cpu": [    "arm64"  ]}],
    "~npm~turbo-linux-64@2.5.4": [3,"turbo-linux-64","sha512-5May2kjWbc8w4XxswGAl74GZ5eM4Gr6IiroqdLhXeXyfvWEdm2mFYCSWOzz0/z5cAgqyGidF1jt1qzUR8hTmOA==","https://registry.npmjs.org/turbo-linux-64/-/turbo-linux-64-2.5.4.tgz",null,null,null,{  "os": [    "linux"  ],  "cpu": [    "x64"  ]}],
    "~npm~turbo-linux-arm64@2.5.4": [3,"turbo-linux-arm64","sha512-/2yqFaS3TbfxV3P5yG2JUI79P7OUQKOUvAnx4MV9Bdz6jqHsHwc9WZPpO4QseQm+NvmgY6ICORnoVPODxGUiJg==","https://registry.npmjs.org/turbo-linux-arm64/-/turbo-linux-arm64-2.5.4.tgz",null,null,null,{  "os": [    "linux"  ],  "cpu": [    "arm64"  ]}],
    "~npm~turbo-windows-64@2.5.4": [3,"turbo-windows-64","sha512-EQUO4SmaCDhO6zYohxIjJpOKRN3wlfU7jMAj3CgcyTPvQR/UFLEKAYHqJOnJtymbQmiiM/ihX6c6W6Uq0yC7mA==","https://registry.npmjs.org/turbo-windows-64/-/turbo-windows-64-2.5.4.tgz",null,null,null,{  "os": [    "win32"  ],  "cpu": [    "x64"  ]}],
    "~npm~turbo-windows-arm64@2.5.4": [3,"turbo-windows-arm64","sha512-oQ8RrK1VS8lrxkLriotFq+PiF7iiGgkZtfLKF4DDKsmdbPo0O9R2mQxm7jHLuXraRCuIQDWMIw6dpcr7Iykf4A==","https://registry.npmjs.org/turbo-windows-arm64/-/turbo-windows-arm64-2.5.4.tgz",null,null,null,{  "os": [    "win32"  ],  "cpu": [    "arm64"  ]}],
    "~npm~turbo@2.5.4": [2,"turbo","sha512-kc8ZibdRcuWUG1pbYSBFWqmIjynlD8Lp7IB6U3vIzvOv9VG+6Sp8bzyeBWE3Oi8XV5KsQrznyRTBPvrf99E4mA==","https://registry.npmjs.org/turbo/-/turbo-2.5.4.tgz",null,null,null,null,{  "turbo": "bin/turbo"}]
  },
  "edges": {
    "file~_d turbo": "dev 2.5.4 ~npm~turbo@2.5.4",
    "workspace~apps+web left-pad": "prod ^1.3.0 ~npm~left-pad@1.3.0",
    "workspace~apps+web @fixture/a": "prod workspace:* workspace~packages+a",
    "workspace~packages+a is-odd": "prod ^3.0.1 ~npm~is-odd@3.0.1",
    "workspace~packages+a @fixture/b": "prod workspace:* workspace~packages+b",
    "workspace~packages+b @sindresorhus/is": "dev ^7.0.0 ~npm~@sindresorhus+is@7.2.0",
    "workspace~packages+b is-even": "prod ^1.0.0 ~npm~is-even@1.0.0",
    "~npm~is-even@1.0.0 is-odd": "prod ^0.1.2 ~npm~is-odd@0.1.2",
    "~npm~is-number@3.0.0 kind-of": "prod ^3.0.2 ~npm~kind-of@3.2.2",
    "~npm~is-odd@0.1.2 is-number": "prod ^3.0.0 ~npm~is-number@3.0.0",
    "~npm~is-odd@3.0.1 is-number": "prod ^6.0.0 ~npm~is-number@6.0.0",
    "~npm~kind-of@3.2.2 is-buffer": "prod ^1.1.5 ~npm~is-buffer@1.1.6",
    "~npm~turbo@2.5.4 turbo-darwin-64": "optional 2.5.4 ~npm~turbo-darwin-64@2.5.4",
    "~npm~turbo@2.5.4 turbo-darwin-arm64": "optional 2.5.4 ~npm~turbo-darwin-arm64@2.5.4",
    "~npm~turbo@2.5.4 turbo-linux-64": "optional 2.5.4 ~npm~turbo-linux-64@2.5.4",
    "~npm~turbo@2.5.4 turbo-linux-arm64": "optional 2.5.4 ~npm~turbo-linux-arm64@2.5.4",
    "~npm~turbo@2.5.4 turbo-windows-64": "optional 2.5.4 ~npm~turbo-windows-64@2.5.4",
    "~npm~turbo@2.5.4 turbo-windows-arm64": "optional 2.5.4 ~npm~turbo-windows-arm64@2.5.4"
  }
}
"#;

    fn lockfile() -> VltLockfile {
        VltLockfile::load(LOCKFILE.as_bytes()).unwrap()
    }

    fn with_options(options: &str) -> VltLockfile {
        let contents = format!(
            r#"{{"lockfileVersion": 1, "options": {options}, "nodes": {{}}, "edges": {{}}}}"#
        );
        VltLockfile::load(contents.as_bytes()).unwrap()
    }

    #[test]
    fn test_roundtrip() {
        let encoded = lockfile().encode().unwrap();
        assert_eq!(std::str::from_utf8(&encoded).unwrap(), LOCKFILE);
    }

    #[test_case("", "turbo", Some(("~npm~turbo@2.5.4", "2.5.4")); "root dependency")]
    #[test_case(".", "turbo", Some(("~npm~turbo@2.5.4", "2.5.4")); "root as a dot")]
    #[test_case("packages/a", "is-odd", Some(("~npm~is-odd@3.0.1", "3.0.1")); "workspace dependency")]
    #[test_case("packages/b", "@sindresorhus/is", Some(("~npm~@sindresorhus+is@7.2.0", "7.2.0")); "scoped dependency")]
    #[test_case("packages/a", "@fixture/b", None; "workspace link")]
    #[test_case("packages/a", "left-pad", None; "declared by another workspace")]
    #[test_case("packages/missing", "is-odd", None; "unknown workspace")]
    #[test_case("apps/web", "~npm~is-odd@0.1.2", Some(("~npm~is-odd@0.1.2", "0.1.2")); "dependency id")]
    fn test_resolve_package(workspace: &str, name: &str, expected: Option<(&str, &str)>) {
        let package = lockfile().resolve_package(workspace, name, "*").unwrap();
        match (package, expected) {
            (Some(pkg), Some((expected_key, expected_base))) => {
                assert_eq!(pkg.key, expected_key);
                assert!(
                    pkg.version.starts_with(&format!("{expected_base}#")),
                    "expected version starting with '{expected_base}#', got '{}'",
                    pkg.version
                );
            }
            (None, None) => {}
            (actual, expected) => panic!("expected {expected:?}, got {actual:?}"),
        }
    }

    #[test]
    fn test_all_dependencies() {
        let lockfile = lockfile();
        let dependencies = lockfile
            .all_dependencies("~npm~is-even@1.0.0")
            .unwrap()
            .unwrap()
            .into_owned();
        assert_eq!(dependencies.len(), 1);
        let version = dependencies.get("~npm~is-odd@0.1.2").unwrap();
        assert!(
            version.starts_with("0.1.2#"),
            "expected version starting with '0.1.2#', got '{version}'"
        );
        // optional dependencies are followed as well
        assert_eq!(
            lockfile
                .all_dependencies("~npm~turbo@2.5.4")
                .unwrap()
                .unwrap()
                .len(),
            6
        );
        assert!(
            lockfile
                .all_dependencies("~npm~left-pad@1.3.0")
                .unwrap()
                .unwrap()
                .is_empty()
        );
        // importers and unknown ids are not packages
        assert!(lockfile.all_dependencies("file~_d").unwrap().is_none());
        assert!(lockfile.all_dependencies("left-pad").unwrap().is_none());
    }

    fn closures() -> HashMap<String, HashSet<Package>> {
        let workspace = |dependencies: &[(&str, &str)]| {
            dependencies
                .iter()
                .map(|(name, spec)| (name.to_string(), spec.to_string()))
                .collect::<BTreeMap<_, _>>()
        };
        crate::all_transitive_closures(
            &lockfile(),
            HashMap::from([
                ("".to_owned(), workspace(&[("turbo", "2.5.4")])),
                (
                    "apps/web".to_owned(),
                    workspace(&[("@fixture/a", "workspace:*"), ("left-pad", "^1.3.0")]),
                ),
                (
                    "packages/a".to_owned(),
                    workspace(&[("@fixture/b", "workspace:*"), ("is-odd", "^3.0.1")]),
                ),
                (
                    "packages/b".to_owned(),
                    workspace(&[("@sindresorhus/is", "^7.0.0"), ("is-even", "^1.0.0")]),
                ),
            ]),
            false,
        )
        .unwrap()
    }

    fn keys(closure: &HashSet<Package>) -> Vec<&str> {
        let mut keys: Vec<_> = closure.iter().map(|package| package.key.as_str()).collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn test_transitive_closures() {
        let closures = closures();
        assert_eq!(
            keys(&closures["packages/a"]),
            ["~npm~is-number@6.0.0", "~npm~is-odd@3.0.1"]
        );
        // the other `is-odd`, reached through `is-even`
        assert_eq!(
            keys(&closures["packages/b"]),
            [
                "~npm~@sindresorhus+is@7.2.0",
                "~npm~is-buffer@1.1.6",
                "~npm~is-even@1.0.0",
                "~npm~is-number@3.0.0",
                "~npm~is-odd@0.1.2",
                "~npm~kind-of@3.2.2",
            ]
        );
        assert_eq!(keys(&closures["apps/web"]), ["~npm~left-pad@1.3.0"]);
        assert_eq!(closures[""].len(), 7);
    }

    /// What `vlt install --frozen-lockfile` expects of a lockfile: an edge
    /// ends at a node of the lockfile, at one of the importers, or nowhere.
    fn assert_closed(pruned: &dyn Lockfile, workspaces: &[&str]) {
        let pruned = (pruned as &dyn Any).downcast_ref::<VltLockfile>().unwrap();
        let workspaces: Vec<String> = workspaces.iter().map(|w| w.to_string()).collect();
        let importers = importers(&workspaces);
        for edge in &pruned.edges {
            assert!(
                edge.to() == "MISSING"
                    || pruned.nodes.contains_key(edge.to())
                    || importers.contains(edge.to()),
                "'{}' points at '{}', which is not in the lockfile",
                edge.key,
                edge.to()
            );
            assert!(
                pruned.nodes.contains_key(edge.from()) || importers.contains(edge.from()),
                "'{}' starts at something that is not in the lockfile",
                edge.key
            );
        }
    }

    fn encoded(lockfile: &dyn Lockfile) -> String {
        String::from_utf8(lockfile.encode().unwrap()).unwrap()
    }

    #[test]
    fn test_subgraph() {
        let closures = closures();
        let packages: Vec<String> = ["", "packages/a", "packages/b"]
            .iter()
            .flat_map(|workspace| &closures[*workspace])
            .map(|package| package.key.clone())
            .collect();
        let pruned = lockfile()
            .subgraph(
                &["packages/a".to_owned(), "packages/b".to_owned()],
                &packages,
            )
            .unwrap();
        assert_closed(pruned.as_ref(), &["packages/a", "packages/b"]);
        // Only `apps/web` used `left-pad`. Nothing else moves: the entries
        // keep the order vlt gave them and no flag changes.
        let expected: String = LOCKFILE
            .split_inclusive('\n')
            .filter(|line| !line.contains("left-pad") && !line.contains("workspace~apps+web"))
            .collect();
        assert_eq!(encoded(pruned.as_ref()), expected);
    }

    #[test]
    fn test_subgraph_without_workspace_dependency() {
        // `apps/web` without `packages/a`, which `--production` leaves behind
        // when it is a devDependency
        let pruned = lockfile()
            .subgraph(
                &["apps/web".to_owned()],
                &["~npm~left-pad@1.3.0".to_owned()],
            )
            .unwrap();
        assert_closed(pruned.as_ref(), &["apps/web"]);
        let encoded = encoded(pruned.as_ref());
        assert!(encoded.contains(r#""workspace~apps+web left-pad""#));
        assert!(!encoded.contains("workspace~packages+a"));
    }

    // Written by `vlt install` (1.9.0) for workspaces where `ui` has an
    // optional peer, `req` a required one, and `app` uses `is-odd`, whose
    // `is-number` dependency vlt satisfies with the workspace of that name.
    const LINKS_LOCKFILE: &str = r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~is-odd@3.0.1": [0,"is-odd"],
    "~npm~kind-of@6.0.3": [0,"kind-of"],
    "~npm~left-pad@1.3.0": [1,"left-pad"]
  },
  "edges": {
    "workspace~packages+app is-odd": "prod ^3.0.1 ~npm~is-odd@3.0.1",
    "workspace~packages+req kind-of": "peer ^6.0.3 ~npm~kind-of@6.0.3",
    "workspace~packages+ui left-pad": "peerOptional ^1.3.0 ~npm~left-pad@1.3.0",
    "~npm~is-odd@3.0.1 is-number": "prod ^6.0.0 workspace~packages+is-number"
  }
}
"#;

    fn links_lockfile() -> VltLockfile {
        VltLockfile::load(LINKS_LOCKFILE.as_bytes()).unwrap()
    }

    fn workspaces(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| path.to_string()).collect()
    }

    #[test]
    fn test_subgraph_keeps_what_importers_reach() {
        // The closure of `ui` is empty: an optional peer is not one of its
        // dependencies. vlt installs it all the same.
        let pruned = links_lockfile()
            .subgraph(&workspaces(&["packages/ui"]), &[])
            .unwrap();
        assert_closed(pruned.as_ref(), &["packages/ui"]);
        assert_eq!(
            encoded(pruned.as_ref()),
            r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~left-pad@1.3.0": [1,"left-pad"]
  },
  "edges": {
    "workspace~packages+ui left-pad": "peerOptional ^1.3.0 ~npm~left-pad@1.3.0"
  }
}
"#
        );
    }

    #[test_case(&["packages/app"], &["packages/is-number"]; "through a registry package")]
    #[test_case(&["packages/app", "packages/is-number"], &[]; "already there")]
    #[test_case(&["packages/ui", "packages/req"], &[]; "nothing linked")]
    #[test_case(&[], &[]; "root only")]
    fn test_linked_workspaces(importers: &[&str], expected: &[&str]) {
        assert_eq!(
            links_lockfile()
                .linked_workspaces(&workspaces(importers))
                .unwrap(),
            workspaces(expected)
        );
    }

    #[test]
    fn test_workspace_linked_workspaces_scoped_per_consumer() {
        let lockfile = VltLockfile::load(
            br#"{
                "lockfileVersion": 1,
                "nodes": {
                    "~npm~is-odd@3.0.1": [0, "is-odd"],
                    "~npm~dev-runner@1.0.0": [2, "dev-runner"],
                    "~npm~root-tool@1.0.0": [2, "root-tool"]
                },
                "edges": {
                    "file~_d root-tool": "dev ^1.0.0 ~npm~root-tool@1.0.0",
                    "~npm~root-tool@1.0.0 root-helper": "prod ^1.0.0 workspace~packages+root-helper",
                    "workspace~packages+app is-odd": "prod ^3.0.1 ~npm~is-odd@3.0.1",
                    "workspace~packages+app dev-runner": "dev ^1.0.0 ~npm~dev-runner@1.0.0",
                    "~npm~is-odd@3.0.1 is-number": "prod ^6.0.0 workspace~packages+is-number",
                    "~npm~dev-runner@1.0.0 test-helper": "prod ^1.0.0 workspace~packages+test-helper"
                }
            }"#,
        )
        .unwrap();

        // Non-root consumer sees its own prod and dev-only transitive workspace links,
        // and does NOT inherit root's linked workspaces.
        assert_eq!(
            lockfile
                .workspace_linked_workspaces("packages/app")
                .unwrap(),
            vec![
                LinkedWorkspace {
                    path: "packages/is-number".to_owned(),
                    dev_only: false,
                },
                LinkedWorkspace {
                    path: "packages/test-helper".to_owned(),
                    dev_only: true,
                },
            ]
        );
        // Root sees only its own linked workspaces.
        assert_eq!(
            lockfile.workspace_linked_workspaces("").unwrap(),
            vec![LinkedWorkspace {
                path: "packages/root-helper".to_owned(),
                dev_only: true,
            }]
        );
        // Unrelated workspace sees none.
        assert_eq!(
            lockfile
                .workspace_linked_workspaces("packages/other")
                .unwrap(),
            vec![]
        );
    }

    #[test]
    fn test_linked_workspaces_of_importers() {
        let lockfile = VltLockfile::load(
            br#"{
                "lockfileVersion": 1,
                "edges": {
                    "workspace~app devtool": "dev workspace:* workspace~devtool",
                    "workspace~app lib": "prod workspace:* workspace~my__libs+lib",
                    "workspace~app theme": "peerOptional workspace:* workspace~theme"
                }
            }"#,
        )
        .unwrap();
        // every link but a dev one, which `--production` leaves behind
        assert_eq!(
            lockfile.linked_workspaces(&workspaces(&["app"])).unwrap(),
            workspaces(&["my_libs/lib", "theme"])
        );
    }

    #[test]
    fn test_subgraph_with_linked_workspace() {
        let lockfile = links_lockfile();
        let pruned = lockfile
            .subgraph(
                &workspaces(&["packages/app", "packages/is-number"]),
                &["~npm~is-odd@3.0.1".to_owned()],
            )
            .unwrap();
        assert_closed(pruned.as_ref(), &["packages/app", "packages/is-number"]);
        assert!(encoded(pruned.as_ref()).contains(
            r#""~npm~is-odd@3.0.1 is-number": "prod ^6.0.0 workspace~packages+is-number""#
        ));

        // without the workspace `is-odd` would be installed with a
        // dependency missing
        let error = lockfile
            .subgraph(
                &workspaces(&["packages/app"]),
                &["~npm~is-odd@3.0.1".to_owned()],
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "vlt-lock.json links '~npm~is-odd@3.0.1' to the workspace 'packages/is-number', which \
             is not part of the pruned output"
        );
    }

    #[test]
    fn test_subgraph_recomputes_flags() {
        let lockfile = VltLockfile::load(
            br#"{
                "lockfileVersion": 1,
                "nodes": {
                    "~npm~a@1.0.0": [0, "a"],
                    "~npm~b@1.0.0": [4, "b"],
                    "~npm~c@1.0.0": [0, "c"],
                    "~npm~d@1.0.0": [1, "d"]
                },
                "edges": {
                    "workspace~app a": "prod ^1 ~npm~a@1.0.0",
                    "workspace~tool a": "dev ^1 ~npm~a@1.0.0",
                    "workspace~tool d": "optional ^1 ~npm~d@1.0.0",
                    "~npm~a@1.0.0 b": "prod ^1 ~npm~b@1.0.0",
                    "~npm~a@1.0.0 c": "peerOptional ^1 ~npm~c@1.0.0",
                    "~npm~d@1.0.0 c": "prod ^1 ~npm~c@1.0.0"
                }
            }"#,
        )
        .unwrap();
        let flags = |workspaces: &[&str]| {
            let workspaces: Vec<String> = workspaces.iter().map(|w| w.to_string()).collect();
            let packages: Vec<String> = lockfile.nodes.keys().cloned().collect();
            let pruned = lockfile.subgraph(&workspaces, &packages).unwrap();
            assert_closed(
                pruned.as_ref(),
                &workspaces.iter().map(String::as_str).collect::<Vec<_>>(),
            );
            let pruned = (pruned.as_ref() as &dyn Any)
                .downcast_ref::<VltLockfile>()
                .unwrap();
            pruned
                .nodes
                .values()
                .map(|node| node[NODE_FLAGS].to_string())
                .collect::<Vec<_>>()
                .join(" ")
        };
        // with `app`, `a` and `b` have a production path; `c` is optional
        // either way and `d` is only an optional dependency
        assert_eq!(flags(&["app", "tool"]), "0 4 1 1");
        // without it they are left with the dev path of `tool`, and the other
        // bit of `b` is kept
        assert_eq!(flags(&["tool"]), "2 6 1 1");
    }

    #[test]
    fn test_subgraph_unknown_package() {
        let result = lockfile().subgraph(&[], &["~npm~nope@1.0.0".to_owned()]);
        assert!(
            matches!(result, Err(crate::Error::MissingPackage(key)) if key == "~npm~nope@1.0.0")
        );
    }

    #[test_case(r#"{"registries": {"npm": "https://registry.npmjs.org/"}}"#, false; "same options")]
    #[test_case(r#"{"registries": {"npm": "https://example.com/"}}"#, true; "registry")]
    #[test_case(r##"{"modifiers": {"#a": "2"}, "registries": {"npm": "https://registry.npmjs.org/"}}"##, true; "modifiers")]
    #[test_case(r#"{"catalog": {"a": "^2"}, "registries": {"npm": "https://registry.npmjs.org/"}}"#, false; "catalog")]
    #[test_case(r#"{"catalogs": {"dev": {"a": "^2"}}, "registries": {"npm": "https://registry.npmjs.org/"}}"#, false; "named catalogs")]
    fn test_global_change(options: &str, expected: bool) {
        assert_eq!(lockfile().global_change(&with_options(options)), expected);
    }

    #[test]
    fn test_global_change_ignores_key_order() {
        let options = |registries: &str| {
            with_options(&format!(
                r#"{{"registries": {registries}, "registry": "https://example.com/"}}"#
            ))
        };
        let reordered = with_options(
            r#"{"registry": "https://example.com/", "registries": {"b": "https://b/", "a": "https://a/"}}"#,
        );
        assert!(!options(r#"{"a": "https://a/", "b": "https://b/"}"#).global_change(&reordered));
        assert!(options(r#"{"a": "https://a/", "b": "https://c/"}"#).global_change(&reordered));
    }

    #[test]
    fn test_global_change_other_format() {
        assert!(lockfile().global_change(&crate::NpmLockfile::default()));
    }

    #[test]
    fn test_turbo_version() {
        assert_eq!(lockfile().turbo_version().as_deref(), Some("2.5.4"));
        assert_eq!(with_options("{}").turbo_version(), None);
    }

    #[test]
    fn test_package_info() {
        let lockfile = lockfile();
        let package = lockfile
            .resolve_package("packages/b", "@sindresorhus/is", "^7.0.0")
            .unwrap()
            .unwrap();
        assert_eq!(
            lockfile.human_name(&package).as_deref(),
            Some("@sindresorhus/is@7.2.0")
        );
        assert_eq!(lockfile.package_source(&package), PackageSource::Registry);
        assert_eq!(lockfile.format_version().as_deref(), Some("1"));
    }

    #[test_case("git~github_ca+b~main", PackageSource::Git; "git")]
    #[test_case("file~vendor+a", PackageSource::File; "file")]
    #[test_case("remote~https_c++example.com+a.tgz", PackageSource::Registry; "remote tarball")]
    fn test_package_source(key: &str, expected: PackageSource) {
        let package = Package {
            key: key.to_owned(),
            version: id_version(key),
        };
        assert_eq!(lockfile().package_source(&package), expected);
    }

    #[test_case(r#"{"lockfileVersion": 2, "nodes": {}, "edges": {}}"#, "Unsupported vlt lockfile version: 2. This version of turbo reads lockfile version 1. A newer version of turbo may be required."; "newer version")]
    #[test_case(r#"{"nodes": {}, "edges": {}}"#, "Unsupported vlt lockfile version: null. This version of turbo reads lockfile version 1. A newer version of turbo may be required."; "no version")]
    #[test_case(r#"[]"#, "Invalid vlt lockfile: expected an object"; "not an object")]
    #[test_case(r#"{"lockfileVersion": 1, "nodes": []}"#, "Invalid vlt lockfile: `nodes` must be an object"; "nodes")]
    #[test_case(r#"{"lockfileVersion": 1, "edges": []}"#, "Invalid vlt lockfile: `edges` must be an object"; "edges")]
    #[test_case(r#"{"lockfileVersion": 1, "options": []}"#, "Invalid vlt lockfile: `options` must be an object"; "options")]
    #[test_case(r#"{"lockfileVersion": 1, "nodes": {"~npm~a@1.0.0": "a"}}"#, "Invalid vlt lockfile: node '~npm~a@1.0.0' must be an array that starts with its flags"; "node shape")]
    #[test_case(r#"{"lockfileVersion": 1, "nodes": {"~npm~a@1.0.0": ["0", "a"]}}"#, "Invalid vlt lockfile: node '~npm~a@1.0.0' must be an array that starts with its flags"; "node flags")]
    #[test_case(r#"{"lockfileVersion": 1, "edges": {"a b": 1}}"#, "Invalid vlt lockfile: edge 'a b' must be a string"; "edge value")]
    #[test_case(r#"{"lockfileVersion": 1, "edges": {"a": "prod * b"}}"#, "Invalid vlt lockfile: unexpected edge 'a': 'prod * b'"; "edge key")]
    #[test_case(r#"{"lockfileVersion": 1, "edges": {"a b": "prod"}}"#, "Invalid vlt lockfile: unexpected edge 'a b': 'prod'"; "edge target")]
    fn test_invalid_lockfile(contents: &str, expected: &str) {
        let error = VltLockfile::load(contents.as_bytes()).unwrap_err();
        assert_eq!(error.to_string(), expected);
    }

    #[test]
    fn test_spec_with_spaces() {
        let lockfile = VltLockfile::load(
            br#"{
                "lockfileVersion": 1,
                "nodes": {"~npm~a@1.5.0": [0, "a"]},
                "edges": {"file~_d a": "prod >=1 <2 ~npm~a@1.5.0", "file~_d b": "optional * MISSING"}
            }"#,
        )
        .unwrap();
        let package = lockfile
            .resolve_package("", "a", ">=1 <2")
            .unwrap()
            .unwrap();
        assert_eq!(package.key, "~npm~a@1.5.0");
        assert_eq!(lockfile.resolve_package("", "b", "*").unwrap(), None);
    }

    #[test]
    fn test_unknown_keys_are_kept_in_place() {
        let contents = r#"{
  "lockfileVersion": 1,
  "future": {
    "a": [
      1
    ]
  },
  "options": {},
  "nodes": {},
  "edges": {}
}
"#;
        let lockfile = VltLockfile::load(contents.as_bytes()).unwrap();
        assert_eq!(encoded(&lockfile), contents);
        let pruned = lockfile.subgraph(&[], &[]).unwrap();
        assert_eq!(encoded(pruned.as_ref()), contents);
    }

    #[test]
    fn test_git_version_follows_the_locked_commit() {
        let lockfile = |commit: &str| {
            VltLockfile::load(
                format!(
                    r#"{{
                        "lockfileVersion": 1,
                        "nodes": {{"git~github_ca+b~main": [0, "b", null, "git+ssh://git@github.com/a/b.git#{commit}"]}},
                        "edges": {{"file~_d b": "prod github:a/b#main git~github_ca+b~main"}}
                    }}"#
                )
                .as_bytes(),
            )
            .unwrap()
        };
        let package = |commit: &str| {
            lockfile(commit)
                .resolve_package("", "b", "github:a/b#main")
                .unwrap()
                .unwrap()
        };
        let before = package("1111111111111111111111111111111111111111");
        let after = package("2222222222222222222222222222222222222222");
        assert_eq!(before.key, after.key);
        assert!(before.version.starts_with("main#"));
        assert!(!before.version.contains("git+ssh://"));
        assert_ne!(before.version, after.version);
    }

    #[test]
    fn test_node_identity_changes_on_integrity_or_resolved_replacement() {
        let resolve = |integrity: &str, resolved: &str| {
            let lf = VltLockfile::load(
                format!(
                    r#"{{
                        "lockfileVersion": 1,
                        "nodes": {{"~npm~left-pad@1.3.0": [0, "left-pad", "{integrity}", "{resolved}"]}},
                        "edges": {{"file~_d left-pad": "prod ^1.3.0 ~npm~left-pad@1.3.0"}}
                    }}"#
                )
                .as_bytes(),
            )
            .unwrap();
            lf.resolve_package("", "left-pad", "^1.3.0")
                .unwrap()
                .unwrap()
        };

        let original = resolve(
            "sha512-original==",
            "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz",
        );
        let replaced_integrity = resolve(
            "sha512-tampered==",
            "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz",
        );
        let replaced_source = resolve(
            "sha512-original==",
            "https://evil.example.com/left-pad-1.3.0.tgz",
        );

        assert_eq!(original.key, replaced_integrity.key);
        assert_eq!(original.key, replaced_source.key);
        assert_ne!(original.version, replaced_integrity.version);
        assert_ne!(original.version, replaced_source.version);
        assert_ne!(replaced_integrity.version, replaced_source.version);
    }

    #[test]
    fn test_remote_signed_urls_are_redacted() {
        let secret = "super-secret-signature-token";
        let remote_id = format!("remote~https_c++private.example.com+pkg.tgz_mtoken={secret}");
        let lf = VltLockfile::load(
            format!(
                r#"{{
                    "lockfileVersion": 1,
                    "nodes": {{"{remote_id}": [0, "pkg", "sha512-abc", "https://private.example.com/pkg.tgz?token={secret}"]}},
                    "edges": {{"file~_d pkg": "prod https://private.example.com/pkg.tgz?token={secret} {remote_id}"}}
                }}"#
            )
            .as_bytes(),
        )
        .unwrap();
        let pkg = lf.resolve_package("", "pkg", "*").unwrap().unwrap();
        assert!(!pkg.version.contains(secret));
        assert!(!pkg.version.contains("private.example.com"));
        let human = lf.human_name(&pkg).unwrap();
        assert!(!human.contains(secret));
        assert!(!human.contains("private.example.com"));

        // Invalid edge and node errors must also redact URL-bearing ids.
        let bad_node_err = VltLockfile::load(
            format!(r#"{{"lockfileVersion": 1, "nodes": {{"{remote_id}": "bad"}}}}"#).as_bytes(),
        )
        .unwrap_err();
        assert!(!bad_node_err.to_string().contains(secret));
        assert!(!bad_node_err.to_string().contains("private.example.com"));

        let bad_edge_err = VltLockfile::load(
            format!(r#"{{"lockfileVersion": 1, "edges": {{"{remote_id}": "prod"}}}}"#).as_bytes(),
        )
        .unwrap_err();
        assert!(!bad_edge_err.to_string().contains(secret));
        assert!(!bad_edge_err.to_string().contains("private.example.com"));
    }

    #[test]
    fn test_empty_lockfile() {
        let encoded = with_options("{}").encode().unwrap();
        assert_eq!(
            std::str::from_utf8(&encoded).unwrap(),
            "{\n  \"lockfileVersion\": 1,\n  \"options\": {},\n  \"nodes\": {},\n  \"edges\": \
             {}\n}\n"
        );
    }

    #[test_case("", "file~_d"; "root")]
    #[test_case(".", "file~_d"; "root as a dot")]
    #[test_case("packages/a", "workspace~packages+a"; "nested")]
    #[test_case("my_pkgs/a+b c", "workspace~my__pkgs+a_pb_sc"; "escaped")]
    #[test_case("packages/a.", "workspace~packages+a_d"; "trailing dot")]
    // callers hand over unix paths, a backslash is part of a name
    #[test_case("packages\\a", "workspace~packages_ba"; "backslash")]
    fn test_importer_id(path: &str, expected: &str) {
        assert_eq!(importer_id(path), expected);
        if !path.is_empty() {
            let (_, encoded) = expected.split_once('~').unwrap();
            assert_eq!(decode_id_part(encoded), path);
        }
    }

    #[test_case("~npm~is-odd@3.0.1", "3.0.1"; "registry")]
    #[test_case("~~is-odd@3.0.1", "3.0.1"; "default registry")]
    #[test_case("~http_c++vlt.sh+~x@1.2.3", "1.2.3"; "registry url")]
    #[test_case("file~..+vendor+a", "../vendor/a"; "file outside the project")]
    #[test_case("~npm~@sindresorhus+is@7.2.0", "7.2.0"; "scoped")]
    #[test_case("~npm~@affordances+md@0.5.0~peer.1e31dcefde560160", "0.5.0"; "peer context")]
    #[test_case("~jsr~@jsr+std____semver@1.0.8", "1.0.8"; "other registry")]
    #[test_case("~npm~a@1.0.0-beta.1_pbuild.5", "1.0.0-beta.1+build.5"; "build metadata")]
    #[test_case("git~git_pssh_c++host.com+x.git~branch", "branch"; "git selector")]
    #[test_case("git~github_ca+b~", ""; "git default branch")]
    #[test_case("file~vendor+a", "vendor/a"; "file")]
    #[test_case("remote~https_c++example.com+a.tgz", "https://example.com/a.tgz"; "remote tarball")]
    fn test_id_version(id: &str, expected: &str) {
        assert_eq!(id_version(id), expected);
    }

    #[test_case("a_0Ab", "a\nb"; "control character")]
    #[test_case("a_1Fb", "a\u{1f}b"; "last control character")]
    #[test_case("a_zb", "a_zb"; "unknown escape")]
    #[test_case("a_", "a_"; "trailing underscore")]
    // vlt only reads `_0X` and `_1X` as hex
    #[test_case("a_2Fb", "a_2Fb"; "hex past the control characters")]
    #[test_case("a_e5", "a_e5"; "hex letter first")]
    #[test_case("a_+5", "a_/5"; "sign is not a digit")]
    #[test_case("a_1", "a_1"; "half an escape")]
    fn test_decode_id_part(encoded: &str, expected: &str) {
        assert_eq!(decode_id_part(encoded), expected);
    }

    #[test]
    fn test_encode_control_character() {
        assert_eq!(encode_id_part("a\nb"), "a_0Ab");
    }
}
