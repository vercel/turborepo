//! nub support.
//!
//! nub (<https://nub.dev>) is a Rust CLI that augments the user's installed
//! Node and ships a pnpm-compatible package-manager command surface. Unlike the
//! other supported package managers, nub's native `nub.lock` uses the pnpm v9
//! format, and nub is also lockfile-compatible with whatever package manager
//! the project already uses (npm, pnpm, yarn, or bun). For that reason nub is
//! recognized ONLY through the `packageManager` field in `package.json`
//! (`"nub@x.y.z"`) or `devEngines.packageManager` — never from the presence of
//! a lockfile. A bare lockfile (nub's or any other) alone does not imply nub.
//!
//! Because Turborepo needs a parsed lockfile for pruning and cache hashing, the
//! composed package manager keeps nub's binary family and the lockfile format
//! present in the repository, and lockfile-related operations use that format.
//! That parsing happens once nub is detected via the field; the lockfile name
//! is never itself a detection signal.

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, MAX_METADATA_FILE_BYTES};

use crate::package_manager::{
    bun,
    javascript::LockfileFormat,
    pnpm::{self, PnpmVersion},
    yarn,
    yarn::YarnDetector,
};

pub const LOCKFILE: &str = "nub.lock";
pub const LEGACY_LOCKFILE: &str = "lock.yaml";

/// Returns the native nub lockfile present in the repository, preferring the
/// current filename over the legacy filename.
pub fn native_lockfile_path(repo_root: &AbsoluteSystemPath) -> Option<AbsoluteSystemPathBuf> {
    [LOCKFILE, LEGACY_LOCKFILE]
        .into_iter()
        .map(|lockfile| repo_root.join_component(lockfile))
        .find(|lockfile| lockfile.exists())
}

/// Determine which package manager's lockfile is present in the repository
/// root, in priority order. Defaults to npm when no lockfile is found yet (e.g.
/// a fresh nub project before the first install), matching nub's npm-compatible
/// default lockfile.
pub fn underlying_lockfile_manager(repo_root: &AbsoluteSystemPath) -> LockfileFormat {
    if repo_root.join_component(bun::LOCKFILE).exists() {
        LockfileFormat::Bun
    } else if let Some(lockfile_path) = native_lockfile_path(repo_root) {
        lockfile_path
            .read_bounded(MAX_METADATA_FILE_BYTES)
            .map(|contents| pnpm::detect_from_lockfile_contents(&contents))
            .unwrap_or(LockfileFormat::Pnpm(PnpmVersion::Pnpm7And8))
    } else if repo_root.join_component(pnpm::LOCKFILE).exists() {
        pnpm::detect_from_lockfile(repo_root)
            .unwrap_or(LockfileFormat::Pnpm(PnpmVersion::Pnpm7And8))
    } else if repo_root.join_component(yarn::LOCKFILE).exists() {
        YarnDetector::new(repo_root)
            .detect_from_lockfile()
            .map(|manager| manager.lockfile_format())
            .unwrap_or(LockfileFormat::Yarn)
    } else {
        // npm's lockfile, or no lockfile at all -> treat as npm.
        LockfileFormat::Npm
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_package_manager::Family;
    use turborepo_spanned::Spanned;

    use super::*;
    use crate::{
        package_json::PackageJson,
        package_manager::{JsPackageManager, npm},
    };

    #[test]
    fn test_nub_detected_only_via_package_manager_field() {
        let dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();

        // A bare npm lockfile alone must NOT be detected as nub.
        repo_root.join_component(npm::LOCKFILE).create().unwrap();
        let detected = JsPackageManager::detect_package_manager(&repo_root).unwrap();
        assert_eq!(detected, JsPackageManager::npm());

        // The `packageManager` field is the nub signal.
        let package_json = PackageJson {
            package_manager: Some(Spanned::new("nub@0.1.0".to_string())),
            ..Default::default()
        };
        let pm =
            JsPackageManager::read_or_detect_package_manager(&package_json, &repo_root).unwrap();
        assert_eq!(pm.family(), Family::Nub);
    }

    #[test]
    fn test_native_lockfile_without_field_is_not_nub() {
        let dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();

        // A native `nub.lock` with NO `packageManager` field must NOT be
        // detected as nub: nub is recognized only via the field. With no other
        // recognized lockfile present, detection finds no package manager.
        repo_root
            .join_component(LOCKFILE)
            .create_with_contents("lockfileVersion: '9.0'\n")
            .unwrap();
        let detected = JsPackageManager::detect_package_manager(&repo_root);
        assert!(
            !matches!(detected, Ok(ref pm) if pm.family() == Family::Nub),
            "a bare nub.lock must not be detected as nub, got {detected:?}"
        );

        // The same repo IS nub once the field is present.
        let package_json = PackageJson {
            package_manager: Some(Spanned::new("nub@0.1.0".to_string())),
            ..Default::default()
        };
        let pm =
            JsPackageManager::read_or_detect_package_manager(&package_json, &repo_root).unwrap();
        assert_eq!(pm.family(), Family::Nub);
    }

    #[test]
    fn test_nub_underlying_lockfile_resolution() {
        let dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();

        // No lockfile yet -> npm default.
        assert_eq!(underlying_lockfile_manager(&repo_root), LockfileFormat::Npm);

        repo_root.join_component(pnpm::LOCKFILE).create().unwrap();
        assert_eq!(
            underlying_lockfile_manager(&repo_root),
            LockfileFormat::Pnpm(PnpmVersion::Pnpm7And8)
        );

        // bun takes priority when multiple are present.
        repo_root.join_component(bun::LOCKFILE).create().unwrap();
        assert_eq!(underlying_lockfile_manager(&repo_root), LockfileFormat::Bun);
    }

    #[test]
    fn test_nub_underlying_lockfile_detects_berry() {
        let dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();

        repo_root
            .join_component(yarn::LOCKFILE)
            .create_with_contents(
                "__metadata:\n  version: 6\n  cacheKey: 8\n\n\"@pkg/foo@npm:1.0.0\":\n  version: \
                 1.0.0\n",
            )
            .unwrap();

        assert_eq!(
            underlying_lockfile_manager(&repo_root),
            LockfileFormat::Berry
        );
    }

    #[test]
    fn test_nub_underlying_lockfile_detects_pnpm9() {
        let dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();

        repo_root
            .join_component(pnpm::LOCKFILE)
            .create_with_contents("lockfileVersion: '9.0'\n")
            .unwrap();

        assert_eq!(
            underlying_lockfile_manager(&repo_root),
            LockfileFormat::Pnpm(PnpmVersion::Pnpm9)
        );
    }

    #[test]
    fn test_nub_underlying_native_lockfile_detects_pnpm9() {
        let dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();

        repo_root
            .join_component(LOCKFILE)
            .create_with_contents("lockfileVersion: '9.0'\n")
            .unwrap();

        assert_eq!(
            underlying_lockfile_manager(&repo_root),
            LockfileFormat::Pnpm(PnpmVersion::Pnpm9)
        );
    }

    #[test]
    fn test_nub_underlying_legacy_lockfile_detects_pnpm9() {
        let dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();

        repo_root
            .join_component(LEGACY_LOCKFILE)
            .create_with_contents("lockfileVersion: '9.0'\n")
            .unwrap();

        assert_eq!(
            underlying_lockfile_manager(&repo_root),
            LockfileFormat::Pnpm(PnpmVersion::Pnpm9)
        );
    }

    #[test]
    fn test_native_lockfile_path_prefers_current_filename() {
        let dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();

        repo_root.join_component(LEGACY_LOCKFILE).create().unwrap();
        repo_root.join_component(LOCKFILE).create().unwrap();

        assert_eq!(
            native_lockfile_path(&repo_root),
            Some(repo_root.join_component(LOCKFILE))
        );
    }
}
