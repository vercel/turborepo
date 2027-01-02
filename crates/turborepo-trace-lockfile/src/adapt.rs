use std::collections::BTreeMap;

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

pub(crate) fn map_error(format: LockfileFormat, error: turborepo_lockfiles::Error) -> Error {
    Error::Unsupported(format!("{format} lockfile: {error}"))
}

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
    lock.set_descriptors(view.descriptors().clone());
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{LockfileKind, parse};

    #[test]
    fn map_parse_error_extracts_npm_version_and_falls_back_otherwise() {
        for (src, expected) in [
            (r#"{"lockfileVersion": 1}"#, "1"),
            (r#"{"lockfileVersion": "1"}"#, "1"),
            (r#"{"lockfileVersion": -1}"#, "-1"),
        ] {
            let err = map_parse_error(
                LockfileFormat::Npm,
                turborepo_lockfiles::Error::UnsupportedNpmVersion,
                src,
            );
            assert!(
                matches!(
                    err,
                    Error::UnsupportedVersion {
                        format: LockfileFormat::Npm,
                        ref version,
                    } if version == expected
                ),
                "{src}: {err}"
            );
        }

        for src in [
            r#"{"lockfileVersion": true}"#,
            r#"{"packages": {}}"#,
            "not json",
        ] {
            let err = map_parse_error(
                LockfileFormat::Npm,
                turborepo_lockfiles::Error::UnsupportedNpmVersion,
                src,
            );
            assert!(matches!(err, Error::Unsupported(_)), "{src}: {err}");
        }

        let err = map_parse_error(
            LockfileFormat::Pnpm,
            turborepo_lockfiles::Error::UnsupportedNpmVersion,
            r#"{"lockfileVersion": 1}"#,
        );
        assert!(
            matches!(err, Error::Unsupported(ref message) if message.starts_with("pnpm lockfile:")),
            "{err}"
        );
    }

    #[test]
    fn from_core_preserves_package_flags_and_platform_fields() {
        let src = r#"{
  "lockfileVersion": 3,
  "packages": {
    "": {
      "name": "root",
      "dependencies": { "native": "1.0.0" },
      "devDependencies": { "dev-tool": "1.0.0" }
    },
    "node_modules/native": {
      "version": "1.0.0",
      "integrity": "sha512-native==",
      "optional": true,
      "peer": true,
      "inBundle": true,
      "os": ["linux"],
      "cpu": ["x64", "arm64"],
      "libc": ["glibc"]
    },
    "node_modules/dev-tool": {
      "version": "1.0.0",
      "integrity": "sha512-dev==",
      "dev": true
    }
  }
}"#;
        let lock = parse(LockfileKind::Npm, src).unwrap();

        let native = lock.package("node_modules/native").unwrap();
        assert_eq!(
            native.flags,
            PackageFlags::OPTIONAL | PackageFlags::PEER | PackageFlags::BUNDLED
        );
        assert_eq!(native.platform.os, ["linux"]);
        assert_eq!(native.platform.cpu, ["arm64", "x64"]);
        assert_eq!(native.platform.libc, ["glibc"]);

        let dev_tool = lock.package("node_modules/dev-tool").unwrap();
        assert_eq!(dev_tool.flags, PackageFlags::DEV);
    }
}
