use semver::{Version, VersionReq};

use super::{BunLockfile, PackageEntry, PackageIdent, PackageKey, PossibleKeyIter, VersionSpec};

/// Marks a specifier that names a lockfile key.
///
/// `all_dependencies` emits one for every dependency it resolved inside a
/// specific installation, so `resolve_package` returns that exact entry instead
/// of searching by version and landing on a sibling installation of the same
/// ident. No package manifest can declare a specifier in this form.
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

        // Filter out workspace mapping entries
        if ident.is_workspace() {
            return Ok(None);
        }

        // Check for overrides
        if override_version != resolved_version {
            let override_ident = format!("{name}@{override_version}");
            if let Some((_override_key, override_entry)) = self.index.get_by_ident(&override_ident)
            {
                return Ok(Some(self.package_for_entry(override_entry)));
            }
        }

        Ok(Some(self.package_for_entry(entry)))
    }

    /// The package a lockfile entry resolves to.
    ///
    /// The `+<patch path>` suffix is for cache identity only: it is not SemVer,
    /// so `find_matching_version` matches ranges against `entry.version()`
    /// rather than this string.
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

    /// Resolve a dependency that named the lockfile key it resolved to.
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

    /// Check if a package version satisfies a version specification.
    ///
    /// Returns true if the version satisfies the spec, false otherwise.
    /// For non-semver specs (tags, catalogs, workspaces), returns true.
    pub(super) fn version_satisfies_spec(&self, version: &str, version_spec: &str) -> bool {
        let spec = VersionSpec::parse(version_spec);

        match spec {
            VersionSpec::Semver(spec_str) => {
                let Ok(ver) = Version::parse(version) else {
                    // If we can't parse the version, be lenient and accept it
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
                    // If we can't parse the requirement, be lenient and accept it
                    return true;
                };

                req.matches(&ver)
            }
            // For non-semver specs (tags, catalogs, workspace), accept any version
            // since validation happens elsewhere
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

        // Walk up the parent chain using PackageKey so scoped package names
        // are handled correctly. A naive split on '/' would treat a top-level
        // scoped key like "@types/webpack" as having parent "@types" and
        // incorrectly return the "@types/webpack" entry itself as a nested
        // entry for a "webpack" dependency.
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

    /// Find a package version that satisfies the given version spec.
    ///
    /// Searches in order:
    /// 1. Workspace-scoped entries
    /// 2. Top-level entries
    /// 3. Nested/aliased entries (by searching all idents)
    pub(super) fn find_matching_version(
        &self,
        workspace_name: &str,
        name: &str,
        version_spec: &str,
        override_version: &str,
        resolved_version: &str,
    ) -> Result<Option<crate::Package>, crate::Error> {
        // When an override is active, the overridden version is authoritative
        // and should always be accepted regardless of the original version spec.
        // For example, if a package declares `"lightningcss": "1.30.2"` but the
        // root package.json overrides it to `"1.30.1"`, the resolved version
        // 1.30.1 must be accepted even though it doesn't satisfy `^1.30.2`.
        let has_override = override_version != resolved_version;

        // Try workspace-scoped first
        if let Some(entry) = self.index.get_workspace_scoped(workspace_name, name)
            && let Some(pkg) =
                self.process_package_entry(entry, name, override_version, resolved_version)?
            && (has_override || self.version_satisfies_spec(entry.version(), version_spec))
        {
            return Ok(Some(pkg));
        }

        // Try hoisted/top-level. The workspace-scoped entry was already tried
        // and rejected above, so skip straight to the hoisted entry instead of
        // letting the scoped lookup answer for it a second time.
        if let Some((_key, entry)) = self.index.find_package(None, name)
            && let Some(pkg) =
                self.process_package_entry(entry, name, override_version, resolved_version)?
            && (has_override || self.version_satisfies_spec(entry.version(), version_spec))
        {
            return Ok(Some(pkg));
        }

        // Search for nested/aliased versions that match.
        // The index pre-filters to entries with '/' in the key whose ident
        // name matches, excluding bundled deps and workspace mappings, so
        // this only visits actual candidates instead of every package.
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
        // Keys carrying a parent range (`"webpack@^4"`) never match a bare
        // name, so only unscoped rules (and their `"."` entry) apply here.
        self.data
            .overrides
            .get(name)
            .and_then(|rule| rule.version())
            .unwrap_or(version)
    }

    /// Resolves a catalog reference to the actual version
    /// Supports both default catalog ("catalog:") and named catalogs
    /// ("catalog:group:")
    pub(super) fn resolve_catalog_version(&self, name: &str, catalog_ref: &str) -> Option<&str> {
        if let Some(stripped) = catalog_ref.strip_prefix("catalog:") {
            if stripped.is_empty() {
                // Default catalog reference: "catalog:"
                self.data.catalog.get(name).map(|s| s.as_str())
            } else {
                // Named catalog reference: "catalog:group:"
                self.data
                    .catalogs
                    .get(stripped)
                    .and_then(|catalog| catalog.get(name).map(|s| s.as_str()))
            }
        } else {
            None
        }
    }

    // Given a specific key for a package, return the most specific key that is
    // present in the lockfile
    pub(super) fn package_entry(&self, key: &str) -> Option<(&str, &PackageEntry)> {
        let (key, entry) =
            PossibleKeyIter::new(key).find_map(|k| self.data.packages.get_key_value(k))?;
        Some((key, entry))
    }
}
