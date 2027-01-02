//! Identity of the running `turbo` build.
//!
//! This crate owns the build's version, npm platform package name, and binary
//! file name. Unrelated constants belong in the crate that uses them.

use const_format::formatcp;
use turborepo_platform::{Architecture, OperatingSystem, Platform};

const SCOPED_PACKAGE_SCOPE: &str = "@turbo";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TargetPackage {
    platform_name: &'static str,
    legacy_package_name: &'static str,
    binary_name: &'static str,
}

macro_rules! target_package_entry {
    ($os:literal, $arch:literal, $binary_name:literal) => {{
        const PLATFORM_NAME: &str = formatcp!("{}-{}", $os, $arch);
        TargetPackage {
            platform_name: PLATFORM_NAME,
            legacy_package_name: formatcp!("turbo-{}", PLATFORM_NAME),
            binary_name: $binary_name,
        }
    }};
}

const fn target_package(target: Platform) -> TargetPackage {
    match (target.os(), target.arch()) {
        (OperatingSystem::Windows, Architecture::X64) => {
            target_package_entry!("windows", "64", "turbo.exe")
        }
        (OperatingSystem::Windows, Architecture::Arm64) => {
            target_package_entry!("windows", "arm64", "turbo.exe")
        }
        (OperatingSystem::Windows, Architecture::Unknown) => {
            target_package_entry!("windows", "unknown", "turbo.exe")
        }
        (OperatingSystem::Macos, Architecture::X64) => {
            target_package_entry!("darwin", "64", "turbo")
        }
        (OperatingSystem::Macos, Architecture::Arm64) => {
            target_package_entry!("darwin", "arm64", "turbo")
        }
        (OperatingSystem::Macos, Architecture::Unknown) => {
            target_package_entry!("darwin", "unknown", "turbo")
        }
        (OperatingSystem::Linux, Architecture::X64) => {
            target_package_entry!("linux", "64", "turbo")
        }
        (OperatingSystem::Linux, Architecture::Arm64) => {
            target_package_entry!("linux", "arm64", "turbo")
        }
        (OperatingSystem::Linux, Architecture::Unknown) => {
            target_package_entry!("linux", "unknown", "turbo")
        }
        (OperatingSystem::Unknown, Architecture::X64) => {
            target_package_entry!("unknown", "64", "turbo")
        }
        (OperatingSystem::Unknown, Architecture::Arm64) => {
            target_package_entry!("unknown", "arm64", "turbo")
        }
        (OperatingSystem::Unknown, Architecture::Unknown) => {
            target_package_entry!("unknown", "unknown", "turbo")
        }
    }
}

/// Struct containing helper methods for querying information about the
/// currently running turbo binary.
#[derive(Debug)]
pub struct TurboState;

impl TurboState {
    pub const fn platform_name() -> &'static str {
        target_package(Platform::current()).platform_name
    }

    pub const fn platform_package_name() -> &'static str {
        target_package(Platform::current()).legacy_package_name
    }

    /// Scope segment for `@turbo/{platform}` packages. Split from dir to
    /// avoid `/` in a single `join_components` segment (which debug-asserts).
    pub const fn scoped_platform_package_scope() -> &'static str {
        SCOPED_PACKAGE_SCOPE
    }

    /// Directory segment under the scope (e.g. `"linux-64"`).
    pub const fn scoped_platform_package_dir() -> &'static str {
        Self::platform_name()
    }

    pub const fn binary_name() -> &'static str {
        target_package(Platform::current()).binary_name
    }

    pub fn version() -> &'static str {
        version_from(include_str!("../../../version.txt"))
    }
}

fn version_from(contents: &str) -> &str {
    contents
        .split_once('\n')
        .map_or(contents, |(version, _)| version)
        // On windows we still have a trailing \r
        .trim_end()
}

#[cfg(test)]
mod test {
    use std::{collections::BTreeSet, fs, path::Path};

    use super::*;

    fn shipped_npm_optional_dependencies() -> BTreeSet<String> {
        let manifest_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/turbo/package.json");
        let manifest = fs::read_to_string(&manifest_path)
            .expect("packages/turbo/package.json must be readable from the workspace");
        let after_key = manifest
            .split_once("\"optionalDependencies\"")
            .expect("packages/turbo/package.json must declare optionalDependencies")
            .1;
        let open_brace = after_key
            .find('{')
            .expect("optionalDependencies must be a JSON object");
        let close_brace = after_key[open_brace + 1..]
            .find('}')
            .expect("optionalDependencies object must close");
        let body = &after_key[open_brace + 1..open_brace + 1 + close_brace];
        let mut packages = BTreeSet::new();
        for line in body.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed
                .strip_prefix('"')
                .and_then(|rest| rest.split_once("\":"))
                .map(|(name, _)| name)
                .expect("optionalDependencies entry must have a quoted package name");
            packages.insert(key.to_owned());
        }
        assert!(
            !packages.is_empty(),
            "packages/turbo/package.json must list shipped platform packages"
        );
        packages
    }

    fn assert_join_component_safe(scope: &str, pkg: TargetPackage) {
        assert!(
            scope.starts_with('@'),
            "scope must start with '@' for npm scoped packages"
        );
        for (label, segment) in [
            ("scope", scope),
            ("platform_name", pkg.platform_name),
            ("legacy_package_name", pkg.legacy_package_name),
            ("binary_name", pkg.binary_name),
        ] {
            assert!(
                !segment.is_empty() && !segment.contains(['/', '\\']),
                "{label} segment {segment:?} must be a non-empty single path component"
            );
        }
    }

    #[test]
    fn version_from_strips_line_endings_and_trailing_whitespace() {
        assert_eq!(
            version_from("2.11.18-canary.3\ncanary\n"),
            "2.11.18-canary.3"
        );
        assert_eq!(
            version_from("2.11.18-canary.3\r\ncanary\r\n"),
            "2.11.18-canary.3"
        );
        assert_eq!(version_from("2.11.18-canary.3\r"), "2.11.18-canary.3");
        assert_eq!(version_from("2.11.18-canary.3  \n"), "2.11.18-canary.3");
        assert_eq!(version_from("2.11.18-canary.3"), "2.11.18-canary.3");
        assert_eq!(version_from(""), "");
    }

    #[test]
    fn version_matches_workspace_version_txt_first_line() {
        let version_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../version.txt");
        let contents =
            fs::read_to_string(&version_path).expect("version.txt must exist at workspace root");
        let first_line = contents
            .lines()
            .next()
            .expect("version.txt must contain a version line")
            .trim_end();
        let actual = TurboState::version();

        assert_eq!(actual, first_line);
        assert!(!actual.is_empty());
        assert!(!actual.contains(['\r', '\n']));
        let core = actual.split('-').next().unwrap_or("");
        let numeric_parts: Vec<&str> = core.split('.').collect();
        assert_eq!(
            numeric_parts.len(),
            3,
            "version {actual:?} must start with major.minor.patch"
        );
        assert!(
            numeric_parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())),
            "version {actual:?} must have numeric major.minor.patch components"
        );
    }

    #[test]
    fn supported_targets_match_shipped_npm_and_installer_package_contract() {
        let scope = TurboState::scoped_platform_package_scope();
        assert_eq!(scope, "@turbo");

        let supported_rows = [
            (
                Platform::new(OperatingSystem::Macos, Architecture::X64),
                "darwin-64",
                "@turbo/darwin-64",
                "turbo-darwin-64",
                "turbo",
            ),
            (
                Platform::new(OperatingSystem::Macos, Architecture::Arm64),
                "darwin-arm64",
                "@turbo/darwin-arm64",
                "turbo-darwin-arm64",
                "turbo",
            ),
            (
                Platform::new(OperatingSystem::Linux, Architecture::X64),
                "linux-64",
                "@turbo/linux-64",
                "turbo-linux-64",
                "turbo",
            ),
            (
                Platform::new(OperatingSystem::Linux, Architecture::Arm64),
                "linux-arm64",
                "@turbo/linux-arm64",
                "turbo-linux-arm64",
                "turbo",
            ),
            (
                Platform::new(OperatingSystem::Windows, Architecture::X64),
                "windows-64",
                "@turbo/windows-64",
                "turbo-windows-64",
                "turbo.exe",
            ),
            (
                Platform::new(OperatingSystem::Windows, Architecture::Arm64),
                "windows-arm64",
                "@turbo/windows-arm64",
                "turbo-windows-arm64",
                "turbo.exe",
            ),
        ];

        let mut derived_scoped = BTreeSet::new();
        for (platform, expected_platform, expected_scoped, expected_legacy, expected_binary) in
            supported_rows
        {
            let pkg = target_package(platform);
            assert_eq!(pkg.platform_name, expected_platform);
            assert_eq!(pkg.legacy_package_name, expected_legacy);
            assert_eq!(pkg.binary_name, expected_binary);
            let scoped = format!("{scope}/{}", pkg.platform_name);
            assert_eq!(scoped, expected_scoped);
            assert_join_component_safe(scope, pkg);
            derived_scoped.insert(scoped);
        }

        assert_eq!(derived_scoped, shipped_npm_optional_dependencies());
    }

    #[test]
    fn unsupported_targets_produce_explicit_unknown_fallback_spellings() {
        let scope = TurboState::scoped_platform_package_scope();
        let shipped = shipped_npm_optional_dependencies();

        let fallback_rows = [
            (
                Platform::new(OperatingSystem::Windows, Architecture::Unknown),
                "windows-unknown",
                "@turbo/windows-unknown",
                "turbo-windows-unknown",
                "turbo.exe",
            ),
            (
                Platform::new(OperatingSystem::Macos, Architecture::Unknown),
                "darwin-unknown",
                "@turbo/darwin-unknown",
                "turbo-darwin-unknown",
                "turbo",
            ),
            (
                Platform::new(OperatingSystem::Linux, Architecture::Unknown),
                "linux-unknown",
                "@turbo/linux-unknown",
                "turbo-linux-unknown",
                "turbo",
            ),
            (
                Platform::new(OperatingSystem::Unknown, Architecture::X64),
                "unknown-64",
                "@turbo/unknown-64",
                "turbo-unknown-64",
                "turbo",
            ),
            (
                Platform::new(OperatingSystem::Unknown, Architecture::Arm64),
                "unknown-arm64",
                "@turbo/unknown-arm64",
                "turbo-unknown-arm64",
                "turbo",
            ),
            (
                Platform::new(OperatingSystem::Unknown, Architecture::Unknown),
                "unknown-unknown",
                "@turbo/unknown-unknown",
                "turbo-unknown-unknown",
                "turbo",
            ),
        ];

        for (platform, expected_platform, expected_scoped, expected_legacy, expected_binary) in
            fallback_rows
        {
            let pkg = target_package(platform);
            assert_eq!(pkg.platform_name, expected_platform);
            assert_eq!(pkg.legacy_package_name, expected_legacy);
            assert_eq!(pkg.binary_name, expected_binary);
            let scoped = format!("{scope}/{}", pkg.platform_name);
            assert_eq!(scoped, expected_scoped);
            assert!(
                !shipped.contains(&scoped),
                "fallback package {scoped} must not alias a shipped npm package"
            );
            assert_join_component_safe(scope, pkg);
        }
    }

    #[test]
    fn current_host_build_identity_matches_shipped_host_contract() {
        const PLATFORM: &str = TurboState::platform_name();
        const LEGACY_PACKAGE: &str = TurboState::platform_package_name();
        const SCOPE: &str = TurboState::scoped_platform_package_scope();
        const DIR: &str = TurboState::scoped_platform_package_dir();
        const BINARY: &str = TurboState::binary_name();

        let expected = target_package(Platform::current());
        assert_eq!(PLATFORM, expected.platform_name);
        assert_eq!(LEGACY_PACKAGE, expected.legacy_package_name);
        assert_eq!(SCOPE, "@turbo");
        assert_eq!(DIR, PLATFORM);
        assert_eq!(BINARY, expected.binary_name);
        assert_join_component_safe(SCOPE, expected);

        let scoped = format!("{SCOPE}/{DIR}");
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        assert_eq!(
            (PLATFORM, scoped.as_str(), LEGACY_PACKAGE, BINARY),
            ("linux-64", "@turbo/linux-64", "turbo-linux-64", "turbo")
        );
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        assert_eq!(
            (PLATFORM, scoped.as_str(), LEGACY_PACKAGE, BINARY),
            (
                "linux-arm64",
                "@turbo/linux-arm64",
                "turbo-linux-arm64",
                "turbo"
            )
        );
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        assert_eq!(
            (PLATFORM, scoped.as_str(), LEGACY_PACKAGE, BINARY),
            ("darwin-64", "@turbo/darwin-64", "turbo-darwin-64", "turbo")
        );
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        assert_eq!(
            (PLATFORM, scoped.as_str(), LEGACY_PACKAGE, BINARY),
            (
                "darwin-arm64",
                "@turbo/darwin-arm64",
                "turbo-darwin-arm64",
                "turbo"
            )
        );
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        assert_eq!(
            (PLATFORM, scoped.as_str(), LEGACY_PACKAGE, BINARY),
            (
                "windows-64",
                "@turbo/windows-64",
                "turbo-windows-64",
                "turbo.exe"
            )
        );
        #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
        assert_eq!(
            (PLATFORM, scoped.as_str(), LEGACY_PACKAGE, BINARY),
            (
                "windows-arm64",
                "@turbo/windows-arm64",
                "turbo-windows-arm64",
                "turbo.exe"
            )
        );
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "aarch64"),
            all(target_os = "macos", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "windows", target_arch = "x86_64"),
            all(target_os = "windows", target_arch = "aarch64"),
        ))]
        assert!(shipped_npm_optional_dependencies().contains(&scoped));

        #[cfg(not(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "aarch64"),
            all(target_os = "macos", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "windows", target_arch = "x86_64"),
            all(target_os = "windows", target_arch = "aarch64"),
        )))]
        assert!(
            PLATFORM.contains("unknown"),
            "non-shipped host should produce an unknown platform fallback, got {PLATFORM}"
        );
    }
}
