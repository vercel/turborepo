use semver::{Version, VersionReq};

use super::{BunLockfile, PackageEntry, PackageIdent, PackageKey, PossibleKeyIter, VersionSpec};

pub(super) const LOCKFILE_KEY_SPEC_PREFIX: &str = "lockfile-key:";

impl BunLockfile {
    fn process_package_entry(
        &self,
        entry: &PackageEntry,
        name: &str,
        override_version: &str,
        resolved_version: &str,
    ) -> Result<Option<crate::Package>, crate::Error> {
        let ident = PackageIdent::parse(&entry.ident);

        if ident.is_workspace() {
            return Ok(None);
        }

        if override_version != resolved_version {
            let override_ident = format!("{name}@{override_version}");
            if let Some((_override_key, override_entry)) = self.index.get_by_ident(&override_ident)
            {
                return Ok(Some(self.package_for_entry(override_entry)));
            }
        }

        Ok(Some(self.package_for_entry(entry)))
    }

    fn package_for_entry(&self, entry: &PackageEntry) -> crate::Package {
        let mut version = entry.version().to_string();
        if let Some(patch) = self.data.patched_dependencies.get(&entry.ident) {
            version.push('+');
            version.push_str(patch);
        }
        crate::Package {
            key: entry.ident.to_string(),
            version,
        }
    }

    pub(super) fn resolve_named_entry(
        &self,
        entry_key: &str,
    ) -> Result<Option<crate::Package>, crate::Error> {
        let entry = self
            .data
            .packages
            .get(entry_key)
            .ok_or_else(|| crate::Error::MissingPackage(entry_key.to_string()))?;
        if PackageIdent::parse(&entry.ident).is_workspace() {
            return Ok(None);
        }
        Ok(Some(self.package_for_entry(entry)))
    }

    pub(super) fn version_satisfies_spec(&self, version: &str, version_spec: &str) -> bool {
        let spec = VersionSpec::parse(version_spec);

        match spec {
            VersionSpec::Semver(spec_str) => {
                let Ok(ver) = Version::parse(version) else {
                    return true;
                };

                // A bare version ("2.0.0") is an exact pin in npm and Bun
                // semver, but Cargo's `VersionReq` reads it as the caret range
                // `^2.0.0`. Compare it by precedence instead, so a pin never
                // widens into a range and picks a sibling version that is still
                // within the same major.
                if let Ok(exact) = Version::parse(&spec_str) {
                    return ver.major == exact.major
                        && ver.minor == exact.minor
                        && ver.patch == exact.patch
                        && ver.pre == exact.pre;
                }

                let Ok(req) = VersionReq::parse(&spec_str) else {
                    return true;
                };

                req.matches(&ver)
            }
            _ => true,
        }
    }

    pub(super) fn nested_dependency_entry(
        &self,
        entry_key: &str,
        dependency: &str,
        version: &str,
    ) -> Option<(String, &PackageEntry)> {
        let direct_key = format!("{entry_key}/{dependency}");
        if let Some(entry) = self.data.packages.get(&direct_key) {
            return Some((direct_key, entry));
        }

        let mut current = PackageKey::parse(entry_key);
        while let Some(parent) = current.parent() {
            let ancestor_key = format!("{parent}/{dependency}");
            if let Some(entry) = self.data.packages.get(&ancestor_key) {
                if self.version_satisfies_spec(entry.version(), version) {
                    return Some((ancestor_key, entry));
                }
                break;
            }
            current = PackageKey::parse(&parent);
        }

        None
    }

    pub(super) fn find_matching_version(
        &self,
        workspace_name: &str,
        name: &str,
        version_spec: &str,
        override_version: &str,
        resolved_version: &str,
    ) -> Result<Option<crate::Package>, crate::Error> {
        let has_override = override_version != resolved_version;

        if let Some(entry) = self.index.get_workspace_scoped(workspace_name, name)
            && let Some(pkg) =
                self.process_package_entry(entry, name, override_version, resolved_version)?
            && (has_override || self.version_satisfies_spec(entry.version(), version_spec))
        {
            return Ok(Some(pkg));
        }

        if let Some((_key, entry)) = self.index.find_package(None, name)
            && let Some(pkg) =
                self.process_package_entry(entry, name, override_version, resolved_version)?
            && (has_override || self.version_satisfies_spec(entry.version(), version_spec))
        {
            return Ok(Some(pkg));
        }

        for (lockfile_key, entry) in self.index.nested_candidates(name) {
            if let Some(pkg) =
                self.process_package_entry(entry, name, override_version, resolved_version)?
                && (has_override || self.version_satisfies_spec(entry.version(), version_spec))
            {
                tracing::debug!(
                    "Found matching version {} for {} (spec: {}) in nested entry {}",
                    pkg.version,
                    name,
                    version_spec,
                    lockfile_key
                );
                return Ok(Some(pkg));
            }
        }

        Ok(None)
    }

    pub(super) fn apply_overrides<'a>(&'a self, name: &str, version: &'a str) -> &'a str {
        self.data
            .overrides
            .get(name)
            .and_then(|rule| rule.version())
            .unwrap_or(version)
    }

    pub(super) fn resolve_catalog_version(&self, name: &str, catalog_ref: &str) -> Option<&str> {
        if let Some(stripped) = catalog_ref.strip_prefix("catalog:") {
            if stripped.is_empty() {
                self.data.catalog.get(name).map(|s| s.as_str())
            } else {
                self.data
                    .catalogs
                    .get(stripped)
                    .and_then(|catalog| catalog.get(name).map(|s| s.as_str()))
            }
        } else {
            None
        }
    }

    pub(super) fn package_entry(&self, key: &str) -> Option<(&str, &PackageEntry)> {
        let (key, entry) =
            PossibleKeyIter::new(key).find_map(|k| self.data.packages.get_key_value(k))?;
        Some((key, entry))
    }
}
