//! Adapts a `turborepo-lockfiles` parse into the engine's neutral model.
//!
//! The crate no longer parses JavaScript lockfiles itself: format detection
//! stays here, parsing and resolution live in `turborepo-lockfiles`, and this
//! module maps that crate's normalized view into the model the trace engine
//! queries.

use std::{collections::BTreeMap, sync::Arc};

use turborepo_lockfiles::{
    Lockfile as CoreLockfile,
    diff::{LockfileView, ViewDepKind, ViewTarget},
};

use crate::{
    Error, Result,
    model::{
        CatalogEntry, DepEdge, DepKind, Importer, LockedPackage, Lockfile, LockfileFormat,
        LockfileMeta, PackageFlags, Platform, Target,
    },
};

/// Maps a `turborepo-lockfiles` error into the engine's parse error.
pub(crate) fn map_error(format: LockfileFormat, error: turborepo_lockfiles::Error) -> Error {
    Error::Unsupported(format!("{format} lockfile: {error}"))
}

/// Maps a parse error, keeping the npm lockfile version the input names when
/// the shared loader refuses it.
pub(crate) fn map_parse_error(
    format: LockfileFormat,
    error: turborepo_lockfiles::Error,
    contents: &str,
) -> Error {
    if matches!(
        (format, &error),
        (
            LockfileFormat::Npm,
            turborepo_lockfiles::Error::UnsupportedNpmVersion
        )
    ) && let Some(version) = npm_lockfile_version(contents)
    {
        return Error::UnsupportedVersion { format, version };
    }
    map_error(format, error)
}

fn npm_lockfile_version(contents: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(contents).ok()?;
    match value.get("lockfileVersion")? {
        serde_json::Value::Number(number) => Some(number.to_string()),
        serde_json::Value::String(version) => Some(version.clone()),
        _ => None,
    }
}

/// Reads a parsed core lockfile into the engine's neutral model.
pub(crate) fn from_core(format: LockfileFormat, core: &dyn CoreLockfile) -> Result<Lockfile> {
    let view = turborepo_lockfiles::view(core).map_err(|error| map_error(format, error))?;
    let version = core.format_version().unwrap_or_default();
    Ok(build(format, version, view))
}

fn build(format: LockfileFormat, version: String, view: LockfileView) -> Lockfile {
    let packages = view
        .packages()
        .iter()
        .map(|p| {
            let mut pkg = LockedPackage::new(p.id.clone(), p.name.clone(), p.version.clone());
            pkg.integrity = p.integrity.clone();
            pkg.resolution = p.resolution.clone();
            pkg.patch = p.patch.clone();
            pkg.dependencies = p.dependencies.iter().map(edge).collect();
            let mut flags = PackageFlags::empty();
            if p.flags.dev {
                flags |= PackageFlags::DEV;
            }
            if p.flags.optional {
                flags |= PackageFlags::OPTIONAL;
            }
            if p.flags.peer {
                flags |= PackageFlags::PEER;
            }
            if p.flags.bundled {
                flags |= PackageFlags::BUNDLED;
            }
            pkg.flags = flags;
            pkg.platform = Platform {
                os: p.platform.os.clone(),
                cpu: p.platform.cpu.clone(),
                libc: p.platform.libc.clone(),
            };
            pkg
        })
        .collect();
    let importers = view
        .importers()
        .iter()
        .map(|imp| Importer {
            path: imp.path.clone(),
            name: imp.name.clone(),
            dependencies: imp.dependencies.iter().map(edge).collect(),
        })
        .collect();
    let meta = LockfileMeta {
        overrides: view.meta().overrides.clone(),
        catalogs: view
            .meta()
            .catalogs
            .iter()
            .map(|(catalog, entries)| {
                (
                    catalog.clone(),
                    entries
                        .iter()
                        .map(|(name, entry)| {
                            (
                                name.clone(),
                                CatalogEntry {
                                    specifier: entry.specifier.clone(),
                                    version: entry.version.clone(),
                                },
                            )
                        })
                        .collect::<BTreeMap<_, _>>(),
                )
            })
            .collect(),
        patched_dependencies: view.meta().patched_dependencies.clone(),
    };
    let mut lock = Lockfile::from_parts(format, version, packages, importers, meta);
    let descriptors: BTreeMap<String, Arc<str>> = view
        .descriptors()
        .iter()
        .map(|(descriptor, id)| (descriptor.clone(), Arc::from(id.as_str())))
        .collect();
    lock.set_descriptors(descriptors);
    lock
}

fn edge(edge: &turborepo_lockfiles::diff::ViewEdge) -> DepEdge {
    DepEdge {
        name: edge.name.clone(),
        kind: match edge.kind {
            ViewDepKind::Prod => DepKind::Prod,
            ViewDepKind::Dev => DepKind::Dev,
            ViewDepKind::Optional => DepKind::Optional,
            ViewDepKind::Peer => DepKind::Peer,
        },
        target: match &edge.target {
            ViewTarget::Package(id) => Target::Package(id.clone()),
            ViewTarget::Importer(path) => Target::Importer(path.clone()),
            ViewTarget::Unresolved(range) => Target::Unresolved(range.clone()),
        },
        specifier: edge.specifier.clone(),
    }
}
