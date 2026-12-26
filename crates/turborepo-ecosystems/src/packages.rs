//! Package boundaries each built-in ecosystem declares for file-oriented
//! repository models.
//!
//! A file-oriented model assigns every file to a first-party package without
//! knowing workspace membership. The ecosystems declare the manifests that
//! define those packages, their precedence within a directory, and the
//! ecosystem-owned name extraction. Package identities use the ecosystem
//! namespaces the trace graph stores (`crates:`, `pypi:`, `go:`), so each
//! ecosystem names its packages in one place. JavaScript workspace membership
//! is supplied by the repository's package graph instead, so it has no manifest
//! declaration here.

use turborepo_repository::toolchain::{PackageBoundary, PackageManifest};

pub(crate) const RUST_MANIFESTS: &[PackageManifest] = &[PackageManifest::new(
    turborepo_cargo::CARGO_TOML,
    0,
    "crates",
    cargo_name,
)];

pub(crate) const PYTHON_MANIFESTS: &[PackageManifest] = &[
    PackageManifest::new(
        turborepo_repository::uv::PYPROJECT_TOML,
        0,
        "pypi",
        python_project_name,
    ),
    PackageManifest::new("setup.py", 1, "pypi", python_setup_name),
];

pub(crate) const GO_MANIFESTS: &[PackageManifest] = &[PackageManifest::new(
    turborepo_repository::go::GO_MOD,
    0,
    "go",
    go_name,
)];

fn dir_name(dir: &str) -> String {
    if dir.is_empty() {
        ".".to_owned()
    } else {
        dir.rsplit('/').next().unwrap_or(dir).to_owned()
    }
}

fn cargo_name(contents: &str, _dir: &str) -> Option<String> {
    turborepo_cargo::manifest_package_name(contents)
}

fn python_project_name(contents: &str, dir: &str) -> Option<String> {
    let name =
        turborepo_repository::uv::manifest_project_name(contents).unwrap_or_else(|| dir_name(dir));
    Some(turborepo_repository::uv::normalize_name(name.trim()))
}

fn python_setup_name(_contents: &str, dir: &str) -> Option<String> {
    Some(turborepo_repository::uv::normalize_name(&dir_name(dir)))
}

fn go_name(contents: &str, dir: &str) -> Option<String> {
    Some(turborepo_repository::go::manifest_module_path(contents).unwrap_or_else(|| dir_name(dir)))
}

/// Whether `file_name` is a package manifest in any built-in ecosystem.
pub fn is_package_manifest(file_name: &str) -> bool {
    crate::ecosystem_descriptors()
        .iter()
        .flat_map(|descriptor| descriptor.package_manifests())
        .any(|manifest| manifest.file_name() == file_name)
}

/// The package `manifest` defines at repository-relative `dir`, when a
/// built-in ecosystem declares it.
pub fn package_for_manifest(manifest: &str, contents: &str, dir: &str) -> Option<PackageBoundary> {
    crate::ecosystem_descriptors()
        .iter()
        .flat_map(|descriptor| descriptor.package_manifests())
        .find(|declared| declared.file_name() == manifest)
        .and_then(|declared| declared.package(contents, dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_ecosystems_declare_package_manifests() {
        for descriptor in crate::ecosystem_descriptors() {
            assert!(
                !descriptor.package_manifests().is_empty(),
                "{} declares no package manifests",
                descriptor.id()
            );
        }
        for manifest in ["Cargo.toml", "go.mod", "pyproject.toml", "setup.py"] {
            assert!(is_package_manifest(manifest), "{manifest}");
        }
        for manifest in ["package.json", "go.work", "Cargo.lock", "pnpm-lock.yaml"] {
            assert!(!is_package_manifest(manifest), "{manifest}");
        }
    }

    #[test]
    fn package_names_come_from_each_ecosystem() {
        let cargo = package_for_manifest(
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
            "crates/app",
        )
        .unwrap();
        assert_eq!(cargo.name, "crates:app");
        assert_eq!(cargo.precedence, 0);
        assert!(package_for_manifest("Cargo.toml", "[workspace]\nmembers = []\n", "").is_none());

        let go =
            package_for_manifest("go.mod", "module example.com/svc\n\ngo 1.22\n", "svc").unwrap();
        assert_eq!(go.name, "go:example.com/svc");
        let malformed = package_for_manifest("go.mod", "module \"\\\u{e9}\"\n", "svc").unwrap();
        assert_eq!(malformed.name, "go:svc");
        let lenient = package_for_manifest(
            "go.mod",
            "module example.com/ok\nignore (\n\t./a\n\t./b\n)\n",
            "ok",
        )
        .unwrap();
        assert_eq!(lenient.name, "go:example.com/ok");

        let project =
            package_for_manifest("pyproject.toml", "[project]\nname = \"My_App\"\n", "web")
                .unwrap();
        assert_eq!(project.name, "pypi:my-app");
        assert_eq!(project.precedence, 0);
        let poetry = package_for_manifest(
            "pyproject.toml",
            "[tool.poetry]\nname = \"Legacy.Addon\"\n",
            "legacy",
        )
        .unwrap();
        assert_eq!(poetry.name, "pypi:legacy-addon");
        let setup = package_for_manifest("setup.py", "", "legacy/older").unwrap();
        assert_eq!(setup.name, "pypi:older");
        assert_eq!(setup.precedence, 1);
    }
}
