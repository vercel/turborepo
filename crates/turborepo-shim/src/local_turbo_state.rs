#![allow(clippy::disallowed_methods)]

use std::{
    env, fs,
    path::{Path, PathBuf},
};

use camino::Utf8PathBuf;
use dunce::canonicalize as fs_canonicalize;
use semver::Version;
use serde::Deserialize;
use tracing::debug;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, MAX_CONFIG_FILE_BYTES, read_regular_file_bounded,
};
use turborepo_build_info::TurboState;
use turborepo_repository::package_json::PackageJson;

/// Structure that holds information on an existing local turbo install
#[derive(Debug)]
pub(crate) struct LocalTurboState {
    bin_path: PathBuf,
    version: String,
}

impl LocalTurboState {
    pub(crate) fn version(&self) -> &str {
        &self.version
    }

    pub(crate) fn binary(&self) -> &Path {
        &self.bin_path
    }
    // Hoisted strategy:
    // - `bun install`
    // - `npm install`
    // - `yarn`
    // - `yarn install --flat`
    // - berry (nodeLinker: "node-modules")
    //
    // This also supports people directly depending upon the platform version.
    fn generate_hoisted_path(root_path: &AbsoluteSystemPath) -> Option<AbsoluteSystemPathBuf> {
        Some(root_path.join_component("node_modules"))
    }

    // Nested strategy:
    // - `npm install --install-strategy=shallow` (`npm install --global-style`)
    // - `npm install --install-strategy=nested` (`npm install --legacy-bundling`)
    // - berry (nodeLinker: "pnpm")
    //
    // Returns `node_modules/turbo/node_modules` — the caller appends
    // package-specific segments. This works for both legacy
    // (`turbo-{platform}`) and scoped (`@turbo/{platform}`) packages since
    // `join_components` handles multi-segment paths correctly.
    fn generate_nested_path(root_path: &AbsoluteSystemPath) -> Option<AbsoluteSystemPathBuf> {
        Some(root_path.join_components(&["node_modules", "turbo", "node_modules"]))
    }

    // Linked strategy:
    // - `pnpm install`
    // - `npm install --install-strategy=linked`
    fn generate_linked_path(root_path: &AbsoluteSystemPath) -> Option<AbsoluteSystemPathBuf> {
        // root_path/node_modules/turbo is a symlink. Canonicalize the symlink to what
        // it points to. We do this _before_ traversing up to the parent,
        // because on Windows, if you canonicalize a path that ends with `/..`
        // it traverses to the parent directory before it follows the symlink,
        // leading to the wrong place. We could separate the Windows
        // implementation, but this workaround works for other platforms as
        // well.
        let turbo_path = root_path.as_path().join("node_modules").join("turbo");

        match fs_canonicalize(&turbo_path) {
            Ok(canonical_path) => match canonical_path.parent() {
                Some(parent) => AbsoluteSystemPathBuf::try_from(parent).ok(),
                None => None,
            },
            Err(_) => {
                // On Windows, canonicalize can fail with permission errors even when
                // the symlink is valid. Try using read_link instead.
                #[cfg(target_os = "windows")]
                {
                    match fs::read_link(turbo_path.as_std_path()) {
                        Ok(link_target) => {
                            // The link target is relative to the symlink location
                            // e.g., ".pnpm/turbo@1.0.0/node_modules/turbo"
                            // We need to resolve it relative to node_modules directory
                            let node_modules =
                                PathBuf::from(root_path.as_path().as_str()).join("node_modules");
                            let resolved = node_modules.join(&link_target);

                            resolved
                                .parent()
                                .and_then(|parent| AbsoluteSystemPathBuf::try_from(parent).ok())
                        }
                        Err(_) => None,
                    }
                }

                #[cfg(not(target_os = "windows"))]
                {
                    None
                }
            }
        }
    }

    fn get_unplugged_base_path(
        root_path: &AbsoluteSystemPath,
        yarn_rc_filename: Option<&str>,
    ) -> Utf8PathBuf {
        let yarn_rc_filename = yarn_rc_filename.unwrap_or(".yarnrc.yml");
        let yarn_rc_filepath = root_path.as_path().join(yarn_rc_filename);

        let yarn_rc_yaml_string =
            match read_regular_file_bounded(&yarn_rc_filepath, MAX_CONFIG_FILE_BYTES) {
                Ok(contents) => contents,
                Err(error) => {
                    debug!("Not reading Yarn configuration: {error}");
                    String::new()
                }
            };
        let yarn_rc: YarnRc = serde_yaml_ng::from_str(&yarn_rc_yaml_string).unwrap_or_default();

        root_path.as_path().join(yarn_rc.pnp_unplugged_folder)
    }

    // Unplugged strategy (Berry 2.1+): Berry encodes the package identity in
    // the unplugged directory name. For scoped `@turbo/linux-64` the dir is
    // `@turbo-linux-64-npm-{version}-{hash}`, for legacy `turbo-linux-64` it
    // is `turbo-linux-64-npm-{version}-{hash}`.
    fn find_in_unplugged(
        unplugged_base_path: &Utf8PathBuf,
        package_prefix: &str,
    ) -> Option<AbsoluteSystemPathBuf> {
        unplugged_base_path
            .read_dir_utf8()
            .ok()
            .and_then(|mut read_dir| {
                read_dir.find_map(|item| match item {
                    Ok(entry) => {
                        let file_name = entry.file_name();
                        if file_name.starts_with(package_prefix) {
                            AbsoluteSystemPathBuf::new(
                                unplugged_base_path.join(file_name).join("node_modules"),
                            )
                            .ok()
                        } else {
                            None
                        }
                    }
                    Err(_) => None,
                })
            })
    }

    /// Try to resolve a local turbo binary at a specific root + package path.
    /// Returns `None` if the binary doesn't exist or the package metadata is
    /// unreadable — the caller should try the next candidate.
    fn try_probe_binary(
        root: &AbsoluteSystemPath,
        package_path: &[&str],
        binary_name: &str,
    ) -> Option<Self> {
        let mut bin_components: Vec<&str> = Vec::with_capacity(package_path.len() + 2);
        bin_components.extend_from_slice(package_path);
        bin_components.extend_from_slice(&["bin", binary_name]);

        let bin_path = root.join_components(&bin_components);
        let bin_path = match fs_canonicalize(&bin_path) {
            Ok(p) => p,
            Err(_) => {
                debug!("No local turbo binary found at: {}", bin_path);
                return None;
            }
        };

        let mut json_components: Vec<&str> = Vec::with_capacity(package_path.len() + 1);
        json_components.extend_from_slice(package_path);
        json_components.push("package.json");
        let resolved_package_json_path = root.join_components(&json_components);

        let Some(platform_package_json) = PackageJson::load(&resolved_package_json_path).ok()
        else {
            debug!(
                "Failed to load package.json at: {}",
                resolved_package_json_path
            );
            return None;
        };
        let Some(local_version) = platform_package_json.version else {
            debug!(
                "No version field in package.json at: {}",
                resolved_package_json_path
            );
            return None;
        };

        debug!("Local turbo path: {}", bin_path.display());
        debug!("Local turbo version: {}", &local_version);
        Some(Self {
            bin_path,
            version: local_version,
        })
    }

    pub(crate) fn infer(root_path: &AbsoluteSystemPath) -> Option<Self> {
        let yarn_rc_filename = env::var("YARN_RC_FILENAME").ok();
        Self::infer_with_yarn_rc(root_path, yarn_rc_filename.as_deref())
    }

    fn infer_with_yarn_rc(
        root_path: &AbsoluteSystemPath,
        yarn_rc_filename: Option<&str>,
    ) -> Option<Self> {
        let binary_name = TurboState::binary_name();

        let scoped_path: &[&str] = &[
            TurboState::scoped_platform_package_scope(),
            TurboState::scoped_platform_package_dir(),
        ];
        let legacy_path: &[&str] = &[TurboState::platform_package_name()];
        let package_paths: &[&[&str]] = &[scoped_path, legacy_path];

        let search_functions = [
            Self::generate_hoisted_path,
            Self::generate_nested_path,
            Self::generate_linked_path,
        ];

        for root in search_functions
            .iter()
            .filter_map(|search_function| search_function(root_path))
        {
            for package_path in package_paths {
                if let Some(state) = Self::try_probe_binary(&root, package_path, binary_name) {
                    return Some(state);
                }
            }
        }

        let unplugged_base_path = Self::get_unplugged_base_path(root_path, yarn_rc_filename);
        for package_path in package_paths {
            // Berry unplugged dirs use `{name}-npm-{version}-{hash}`.
            // For scoped `@turbo/linux-64` this becomes `@turbo-linux-64-npm-...`.
            let unplugged_prefix = package_path.join("-");
            if let Some(root) = Self::find_in_unplugged(&unplugged_base_path, &unplugged_prefix)
                && let Some(state) = Self::try_probe_binary(&root, package_path, binary_name)
            {
                return Some(state);
            }
        }

        None
    }

    /// Managed dispatch may not turn an installed but broken pin into absence.
    /// Initial Node/pnpm repositories use the node_modules strategies, not PnP.
    pub(crate) fn infer_managed(root: &AbsoluteSystemPath) -> Result<Option<Self>, std::io::Error> {
        let paths: &[&[&str]] = &[
            &[
                TurboState::scoped_platform_package_scope(),
                TurboState::scoped_platform_package_dir(),
            ],
            &[TurboState::platform_package_name()],
        ];
        for base in [
            Self::generate_hoisted_path,
            Self::generate_nested_path,
            Self::generate_linked_path,
        ]
        .into_iter()
        .filter_map(|strategy| strategy(root))
        {
            for path in paths {
                let package = base.join_components(path);
                match fs::symlink_metadata(package.as_std_path()) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                    Ok(_) => {
                        return Self::try_probe_binary(&base, path, TurboState::binary_name())
                            .map(Some)
                            .ok_or_else(|| {
                                std::io::Error::other(
                                    "installed native CLI is damaged; repair or upgrade the pin",
                                )
                            });
                    }
                }
            }
        }
        for path in ["node_modules/turbo", "node_modules/.bin/turbo"] {
            match fs::symlink_metadata(root.as_std_path().join(path)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
                Ok(_) => {
                    return Err(std::io::Error::other(
                        "installed repository CLI cannot be resolved; repair or upgrade the pin",
                    ));
                }
            }
        }
        Ok(None)
    }

    /// Check to see if the detected local executable is the one currently
    /// running.
    pub(crate) fn local_is_self(&self) -> bool {
        std::env::current_exe().is_ok_and(|current_exe| {
            fs_canonicalize(current_exe)
                .is_ok_and(|canonical_current_exe| canonical_current_exe == self.bin_path)
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct YarnRc {
    pnp_unplugged_folder: Utf8PathBuf,
}

impl Default for YarnRc {
    fn default() -> Self {
        Self {
            pnp_unplugged_folder: [".yarn", "unplugged"].iter().collect(),
        }
    }
}

pub fn turbo_version_has_shim(version: &str) -> bool {
    if let Ok(version) = Version::parse(version) {
        if version.major == 1 {
            return version.minor >= 7;
        }
        version.major > 1
    } else {
        true
    }
}

#[cfg(test)]
mod test {
    use proptest::prelude::*;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;

    #[test_case("1.7.0-canary.0", true; "canary")]
    #[test_case("1.7.0-canary.1", true; "newer_canary")]
    #[test_case("1.7.1-canary.6", true; "newer_minor_canary")]
    #[test_case("1.7.0", true; "release")]
    #[test_case("1.6.3", false; "old")]
    #[test_case("1.6.2-canary.1", false; "old_canary")]
    #[test_case("1.8.0", true; "new")]
    #[test_case("2.1.0", true; "new major")]
    #[test_case("*", true; "star")]
    #[test_case("2.0", true; "version 2 0")]
    #[test_case("latest", true; "latest")]
    #[test_case("canary", true; "canary tag")]
    fn test_skip_infer_version_constraint(version: &str, expected: bool) {
        assert_eq!(turbo_version_has_shim(version), expected);
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PackageKind {
        Scoped,
        Legacy,
    }

    impl PackageKind {
        fn components(self) -> Vec<&'static str> {
            match self {
                Self::Scoped => vec![
                    TurboState::scoped_platform_package_scope(),
                    TurboState::scoped_platform_package_dir(),
                ],
                Self::Legacy => vec![TurboState::platform_package_name()],
            }
        }

        fn unplugged_dir_name(self, version: &str) -> String {
            let prefix = self.components().join("-");
            format!("{prefix}-npm-{version}-520925a700")
        }

        fn pnpm_store_dir(self, version: &str) -> String {
            match self {
                Self::Scoped => format!(
                    "{}+{}@{version}",
                    TurboState::scoped_platform_package_scope(),
                    TurboState::scoped_platform_package_dir()
                ),
                Self::Legacy => format!("{}@{version}", TurboState::platform_package_name()),
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Layout {
        Hoisted,
        Nested,
        Linked,
        Unplugged,
        UnpluggedMoved,
        UnpluggedEnvMoved,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CandidateSlot {
        HoistedScoped,
        HoistedLegacy,
        NestedScoped,
        NestedLegacy,
        LinkedScoped,
        LinkedLegacy,
        UnpluggedScoped,
        UnpluggedLegacy,
    }

    impl CandidateSlot {
        const ALL: [Self; 8] = [
            Self::HoistedScoped,
            Self::HoistedLegacy,
            Self::NestedScoped,
            Self::NestedLegacy,
            Self::LinkedScoped,
            Self::LinkedLegacy,
            Self::UnpluggedScoped,
            Self::UnpluggedLegacy,
        ];

        const MANAGED: [Self; 6] = [
            Self::HoistedScoped,
            Self::HoistedLegacy,
            Self::NestedScoped,
            Self::NestedLegacy,
            Self::LinkedScoped,
            Self::LinkedLegacy,
        ];

        fn layout(self) -> Layout {
            match self {
                Self::HoistedScoped | Self::HoistedLegacy => Layout::Hoisted,
                Self::NestedScoped | Self::NestedLegacy => Layout::Nested,
                Self::LinkedScoped | Self::LinkedLegacy => Layout::Linked,
                Self::UnpluggedScoped | Self::UnpluggedLegacy => Layout::Unplugged,
            }
        }

        fn package(self) -> PackageKind {
            match self {
                Self::HoistedScoped
                | Self::NestedScoped
                | Self::LinkedScoped
                | Self::UnpluggedScoped => PackageKind::Scoped,
                Self::HoistedLegacy
                | Self::NestedLegacy
                | Self::LinkedLegacy
                | Self::UnpluggedLegacy => PackageKind::Legacy,
            }
        }

        fn version(self) -> &'static str {
            match self {
                Self::HoistedScoped => "2.0.1",
                Self::HoistedLegacy => "2.0.2",
                Self::NestedScoped => "2.0.3",
                Self::NestedLegacy => "2.0.4",
                Self::LinkedScoped => "2.0.5",
                Self::LinkedLegacy => "2.0.6",
                Self::UnpluggedScoped => "2.0.7",
                Self::UnpluggedLegacy => "2.0.8",
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SlotState {
        Absent,
        Valid,
        MissingBinary,
        MissingPackageJson,
        MalformedPackageJson,
        MissingVersion,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PinMarker {
        None,
        TurboDir,
        DotBinFile,
        #[cfg(unix)]
        DanglingTurboLink,
        #[cfg(unix)]
        DanglingDotBinLink,
    }

    fn create_dir_link(target: &Path, link: &Path) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent)?;
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)?;
        }
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()?;
            assert!(
                status.success(),
                "mklink /J failed for {} -> {}",
                link.display(),
                target.display()
            );
        }
        Ok(())
    }

    fn write_package_state(
        nm_root: &AbsoluteSystemPath,
        package_kind: PackageKind,
        version: &str,
        state: SlotState,
    ) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
        if state == SlotState::Absent {
            return Ok(None);
        }

        let package_path = package_kind.components();
        let pkg_dir = nm_root.join_components(&package_path);
        pkg_dir.create_dir_all()?;

        let bin_path = if state != SlotState::MissingBinary {
            let bin_file = pkg_dir.join_components(&["bin", TurboState::binary_name()]);
            bin_file.ensure_dir()?;
            bin_file.create_with_contents("")?;
            Some(fs_canonicalize(&bin_file)?)
        } else {
            None
        };

        let json_file = pkg_dir.join_component("package.json");
        match state {
            SlotState::Absent | SlotState::MissingPackageJson => {}
            SlotState::Valid | SlotState::MissingBinary => {
                json_file.create_with_contents(format!(
                    r#"{{"name": "test-turbo", "version": "{version}"}}"#,
                ))?;
            }
            SlotState::MalformedPackageJson => {
                json_file.create_with_contents("not valid json")?;
            }
            SlotState::MissingVersion => {
                json_file.create_with_contents(r#"{"name": "test-turbo"}"#)?;
            }
        }

        Ok(bin_path)
    }

    fn install_slot(
        root: &AbsoluteSystemPath,
        layout: Layout,
        package_kind: PackageKind,
        version: &str,
        state: SlotState,
    ) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
        if state == SlotState::Absent {
            return Ok(None);
        }

        match layout {
            Layout::Hoisted => {
                let nm = root.join_component("node_modules");
                write_package_state(&nm, package_kind, version, state)
            }
            Layout::Nested => {
                let nm = root.join_components(&["node_modules", "turbo", "node_modules"]);
                write_package_state(&nm, package_kind, version, state)
            }
            Layout::Linked => {
                let pnpm_store = root.join_components(&["node_modules", ".pnpm"]);
                let pnpm_turbo_nm = pnpm_store.join_components(&["turbo@1.0.0", "node_modules"]);
                let pnpm_turbo_dir = pnpm_turbo_nm.join_component("turbo");
                pnpm_turbo_dir.create_dir_all()?;

                let top_turbo = root.join_components(&["node_modules", "turbo"]);
                if fs::symlink_metadata(top_turbo.as_std_path()).is_err() {
                    create_dir_link(pnpm_turbo_dir.as_std_path(), top_turbo.as_std_path())?;
                }

                let pkg_store_nm = pnpm_store
                    .join_components(&[&package_kind.pnpm_store_dir(version), "node_modules"]);
                let bin_path = write_package_state(&pkg_store_nm, package_kind, version, state)?;

                let pkg_components = package_kind.components();
                let store_pkg_dir = pkg_store_nm.join_components(&pkg_components);
                let sibling_link = pnpm_turbo_nm.join_components(&pkg_components);
                if fs::symlink_metadata(sibling_link.as_std_path()).is_err() {
                    create_dir_link(store_pkg_dir.as_std_path(), sibling_link.as_std_path())?;
                }
                Ok(bin_path)
            }
            Layout::Unplugged | Layout::UnpluggedMoved | Layout::UnpluggedEnvMoved => {
                let unplugged_folder: &[&str] = match layout {
                    Layout::Unplugged => &[".yarn", "unplugged"],
                    Layout::UnpluggedMoved => {
                        root.join_component(".yarnrc.yml").create_with_contents(
                            "nodeLinker: pnp\npnpUnpluggedFolder: ./.moved/unplugged\n",
                        )?;
                        &[".moved", "unplugged"]
                    }
                    Layout::UnpluggedEnvMoved => {
                        root.join_component(".notyarnrc.yml").create_with_contents(
                            "nodeLinker: pnp\npnpUnpluggedFolder: ./.moved/unplugged\n",
                        )?;
                        &[".moved", "unplugged"]
                    }
                    _ => unreachable!(),
                };
                let dir_name = package_kind.unplugged_dir_name(version);
                let mut components: Vec<&str> = unplugged_folder.to_vec();
                components.push(&dir_name);
                components.push("node_modules");
                let unplugged_nm = root.join_components(&components);
                write_package_state(&unplugged_nm, package_kind, version, state)
            }
        }
    }

    fn install_pin_marker(
        root: &AbsoluteSystemPath,
        marker: PinMarker,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match marker {
            PinMarker::None => {}
            PinMarker::TurboDir => {
                let turbo_dir = root.join_components(&["node_modules", "turbo"]);
                if fs::symlink_metadata(turbo_dir.as_std_path()).is_err() {
                    turbo_dir.create_dir_all()?;
                }
            }
            PinMarker::DotBinFile => {
                let dot_bin = root.join_components(&["node_modules", ".bin", "turbo"]);
                dot_bin.ensure_dir()?;
                dot_bin.create_with_contents("")?;
            }
            #[cfg(unix)]
            PinMarker::DanglingTurboLink => {
                let turbo_link = root.join_components(&["node_modules", "turbo"]);
                if fs::symlink_metadata(turbo_link.as_std_path()).is_err() {
                    turbo_link.ensure_dir()?;
                    std::os::unix::fs::symlink(
                        root.join_component("does-not-exist").as_std_path(),
                        turbo_link.as_std_path(),
                    )?;
                }
            }
            #[cfg(unix)]
            PinMarker::DanglingDotBinLink => {
                let dot_bin = root.join_components(&["node_modules", ".bin", "turbo"]);
                dot_bin.ensure_dir()?;
                std::os::unix::fs::symlink(
                    root.join_component("does-not-exist").as_std_path(),
                    dot_bin.as_std_path(),
                )?;
            }
        }
        Ok(())
    }

    fn materialize_slots(
        root: &AbsoluteSystemPath,
        slot_states: &[SlotState; 8],
        marker: PinMarker,
    ) -> Result<[Option<PathBuf>; 8], Box<dyn std::error::Error>> {
        let mut bins: [Option<PathBuf>; 8] = Default::default();
        // Install Linked before Nested so node_modules/turbo is the pnpm
        // symlink when both layouts coexist; Nested then populates
        // node_modules/turbo/node_modules inside the linked target.
        for idx in [4, 5, 0, 1, 2, 3, 6, 7] {
            let slot = CandidateSlot::ALL[idx];
            bins[idx] = install_slot(
                root,
                slot.layout(),
                slot.package(),
                slot.version(),
                slot_states[idx],
            )?;
        }
        install_pin_marker(root, marker)?;
        Ok(bins)
    }

    #[test_case(Layout::Hoisted, PackageKind::Scoped, None ; "hoisted scoped")]
    #[test_case(Layout::Hoisted, PackageKind::Legacy, None ; "hoisted legacy")]
    #[test_case(Layout::Nested, PackageKind::Scoped, None ; "nested scoped")]
    #[test_case(Layout::Nested, PackageKind::Legacy, None ; "nested legacy")]
    #[test_case(Layout::Linked, PackageKind::Scoped, None ; "linked scoped")]
    #[test_case(Layout::Linked, PackageKind::Legacy, None ; "linked legacy")]
    #[test_case(Layout::Unplugged, PackageKind::Scoped, None ; "unplugged scoped")]
    #[test_case(Layout::Unplugged, PackageKind::Legacy, None ; "unplugged legacy")]
    #[test_case(Layout::UnpluggedMoved, PackageKind::Scoped, None ; "unplugged moved scoped")]
    #[test_case(Layout::UnpluggedMoved, PackageKind::Legacy, None ; "unplugged moved legacy")]
    #[test_case(Layout::UnpluggedEnvMoved, PackageKind::Scoped, Some(".notyarnrc.yml") ; "unplugged env moved scoped")]
    #[test_case(Layout::UnpluggedEnvMoved, PackageKind::Legacy, Some(".notyarnrc.yml") ; "unplugged env moved legacy")]
    fn test_infer_discovers_every_layout(
        layout: Layout,
        package_kind: PackageKind,
        yarn_rc_filename: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("turbo_infer")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        let expected_bin = install_slot(root, layout, package_kind, "2.3.4", SlotState::Valid)?;

        let Some(result) = LocalTurboState::infer_with_yarn_rc(root, yarn_rc_filename) else {
            panic!("local turbo state should be inferred for {layout:?} {package_kind:?}");
        };
        assert_eq!(result.version(), "2.3.4");
        assert_eq!(Some(result.binary().to_path_buf()), expected_bin);
        Ok(())
    }

    #[test]
    fn test_infer_empty_dir_returns_none() -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("turbo_infer")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        assert!(LocalTurboState::infer_with_yarn_rc(root, None).is_none());
        assert!(LocalTurboState::infer_managed(root)?.is_none());
        Ok(())
    }

    #[test_case(SlotState::MissingBinary ; "missing binary")]
    #[test_case(SlotState::MissingPackageJson ; "missing package json")]
    #[test_case(SlotState::MalformedPackageJson ; "malformed package json")]
    #[test_case(SlotState::MissingVersion ; "missing version")]
    fn test_damaged_higher_precedence_falls_through_in_infer_but_fails_closed_in_managed(
        damage: SlotState,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for (higher_idx, lower_idx) in [(0, 1), (1, 2), (3, 4), (5, 6)] {
            let tmpdir = TempDir::with_prefix("turbo_infer")?;
            let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
            let mut states = [SlotState::Absent; 8];
            states[higher_idx] = damage;
            states[lower_idx] = SlotState::Valid;
            let bins = materialize_slots(root, &states, PinMarker::None)?;

            let lower = CandidateSlot::ALL[lower_idx];
            let Some(inferred) = LocalTurboState::infer_with_yarn_rc(root, None) else {
                panic!("infer must fall through {damage:?} at slot {higher_idx} to {lower:?}");
            };
            assert_eq!(inferred.version(), lower.version());
            assert_eq!(Some(inferred.binary().to_path_buf()), bins[lower_idx]);

            let managed = LocalTurboState::infer_managed(root);
            let Err(err) = managed else {
                panic!("infer_managed must fail closed for {damage:?} at slot {higher_idx}");
            };
            assert!(
                err.to_string().contains("installed native CLI is damaged"),
                "unexpected managed error: {err}"
            );
        }
        Ok(())
    }

    #[test_case(PinMarker::TurboDir ; "node_modules turbo dir")]
    #[test_case(PinMarker::DotBinFile ; "node_modules dot bin turbo")]
    #[cfg_attr(unix, test_case(PinMarker::DanglingTurboLink ; "dangling node_modules turbo link"))]
    #[cfg_attr(unix, test_case(PinMarker::DanglingDotBinLink ; "dangling dot bin turbo link"))]
    fn test_unresolvable_pin_markers_fail_closed_in_managed(
        marker: PinMarker,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("turbo_infer")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        install_pin_marker(root, marker)?;

        assert!(LocalTurboState::infer_with_yarn_rc(root, None).is_none());
        let Err(err) = LocalTurboState::infer_managed(root) else {
            panic!("infer_managed must refuse unresolvable pin marker {marker:?}");
        };
        assert!(
            err.to_string()
                .contains("installed repository CLI cannot be resolved"),
            "unexpected managed error for {marker:?}: {err}"
        );
        Ok(())
    }

    #[test]
    fn test_infer_managed_ignores_unplugged_pnp_install() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmpdir = TempDir::with_prefix("turbo_infer")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        install_slot(
            root,
            Layout::Unplugged,
            PackageKind::Scoped,
            "2.1.0",
            SlotState::Valid,
        )?;

        assert_eq!(
            LocalTurboState::infer_with_yarn_rc(root, None)
                .as_ref()
                .map(LocalTurboState::version),
            Some("2.1.0")
        );
        assert!(LocalTurboState::infer_managed(root)?.is_none());
        Ok(())
    }

    fn slot_state_strategy() -> impl Strategy<Value = SlotState> {
        prop_oneof![
            4 => Just(SlotState::Absent),
            2 => Just(SlotState::Valid),
            1 => Just(SlotState::MissingBinary),
            1 => Just(SlotState::MissingPackageJson),
            1 => Just(SlotState::MalformedPackageJson),
            1 => Just(SlotState::MissingVersion),
        ]
    }

    fn pin_marker_strategy() -> impl Strategy<Value = PinMarker> {
        #[cfg(unix)]
        {
            prop_oneof![
                3 => Just(PinMarker::None),
                1 => Just(PinMarker::TurboDir),
                1 => Just(PinMarker::DotBinFile),
                1 => Just(PinMarker::DanglingTurboLink),
                1 => Just(PinMarker::DanglingDotBinLink),
            ]
        }
        #[cfg(not(unix))]
        {
            prop_oneof![
                3 => Just(PinMarker::None),
                1 => Just(PinMarker::TurboDir),
                1 => Just(PinMarker::DotBinFile),
            ]
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_selection_precedence_and_managed_fail_closed(
            slot_states in prop::array::uniform8(slot_state_strategy()),
            marker in pin_marker_strategy(),
        ) {
            let tmpdir = TempDir::with_prefix("turbo_infer_prop")
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let root = AbsoluteSystemPath::from_std_path(tmpdir.path())
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let bins = materialize_slots(root, &slot_states, marker)
                .map_err(|err| TestCaseError::fail(err.to_string()))?;

            let expected_infer = CandidateSlot::ALL
                .iter()
                .enumerate()
                .find(|(idx, _)| slot_states[*idx] == SlotState::Valid);
            let actual_infer = LocalTurboState::infer_with_yarn_rc(root, None);
            match (expected_infer, actual_infer) {
                (Some((idx, slot)), Some(actual)) => {
                    prop_assert_eq!(actual.version(), slot.version());
                    prop_assert_eq!(Some(actual.binary().to_path_buf()), bins[idx].clone());
                }
                (None, None) => {}
                (expected, actual) => {
                    prop_assert!(
                        false,
                        "infer mismatch: expected {:?}, got {:?}",
                        expected.map(|(_, s)| s),
                        actual
                    );
                }
            }

            let first_managed = CandidateSlot::MANAGED
                .iter()
                .enumerate()
                .find(|(idx, _)| slot_states[*idx] != SlotState::Absent);
            let actual_managed = LocalTurboState::infer_managed(root);
            match (first_managed, actual_managed) {
                (Some((idx, slot)), Ok(Some(actual))) => {
                    prop_assert_eq!(slot_states[idx], SlotState::Valid);
                    prop_assert_eq!(actual.version(), slot.version());
                    prop_assert_eq!(Some(actual.binary().to_path_buf()), bins[idx].clone());
                }
                (Some((idx, _)), Err(err)) => {
                    prop_assert_ne!(slot_states[idx], SlotState::Valid);
                    prop_assert!(
                        err.to_string().contains("installed native CLI is damaged"),
                        "unexpected error: {err}"
                    );
                }
                (None, Ok(None)) => {
                    prop_assert_eq!(marker, PinMarker::None);
                }
                (None, Err(err)) => {
                    prop_assert_ne!(marker, PinMarker::None);
                    prop_assert!(
                        err.to_string()
                            .contains("installed repository CLI cannot be resolved"),
                        "unexpected error: {err}"
                    );
                }
                (expected, actual) => {
                    prop_assert!(
                        false,
                        "infer_managed mismatch: first_managed={:?} marker={:?} actual={:?}",
                        expected.map(|(idx, s)| (s, slot_states[idx])),
                        marker,
                        actual
                    );
                }
            }
        }
    }

    fn write_yarn_rc(
        root: &AbsoluteSystemPath,
        contents: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        root.join_component(".yarnrc.yml")
            .create_with_contents(contents)?;
        Ok(())
    }

    fn default_unplugged_base_path(root: &AbsoluteSystemPath) -> Utf8PathBuf {
        root.as_path().join(".yarn/unplugged")
    }

    #[test]
    fn test_unplugged_base_path_honours_yarn_rc() -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("turbo_infer")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        write_yarn_rc(root, "pnpUnpluggedFolder: .custom-unplugged\n")?;

        assert_eq!(
            LocalTurboState::get_unplugged_base_path(root, None),
            root.as_path().join(".custom-unplugged")
        );
        Ok(())
    }

    #[test]
    fn test_unplugged_base_path_honours_custom_yarn_rc_filename()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("turbo_infer")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        root.join_component(".notyarnrc.yml")
            .create_with_contents("pnpUnpluggedFolder: ./.moved/unplugged\n")?;

        assert_eq!(
            LocalTurboState::get_unplugged_base_path(root, Some(".notyarnrc.yml")),
            root.as_path().join("./.moved/unplugged")
        );
        assert_eq!(
            LocalTurboState::get_unplugged_base_path(root, None),
            default_unplugged_base_path(root)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_unplugged_base_path_follows_linked_yarn_rc() -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("turbo_infer")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        let elsewhere = tmpdir.path().join("outside.yml");
        std::fs::write(&elsewhere, "pnpUnpluggedFolder: .linked-unplugged\n")?;
        std::os::unix::fs::symlink(&elsewhere, root.join_component(".yarnrc.yml").as_std_path())?;

        assert_eq!(
            LocalTurboState::get_unplugged_base_path(root, None),
            root.as_path().join(".linked-unplugged")
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_unplugged_base_path_ignores_stream_linked_yarn_rc()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("turbo_infer")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        std::os::unix::fs::symlink(
            "/dev/zero",
            root.join_component(".yarnrc.yml").as_std_path(),
        )?;

        assert_eq!(
            LocalTurboState::get_unplugged_base_path(root, None),
            default_unplugged_base_path(root)
        );
        Ok(())
    }

    #[test]
    fn test_unplugged_base_path_ignores_oversized_yarn_rc() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmpdir = TempDir::with_prefix("turbo_infer")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        let mut contents = String::from("pnpUnpluggedFolder: .custom-unplugged\n");
        contents.push_str(&"#".repeat(MAX_CONFIG_FILE_BYTES as usize + 1));
        write_yarn_rc(root, &contents)?;

        assert_eq!(
            LocalTurboState::get_unplugged_base_path(root, None),
            default_unplugged_base_path(root)
        );
        Ok(())
    }
}
