use serde::{Serialize, ser::SerializeTuple};

use super::{PackageEntry, is_git_or_github_package, is_tarball_or_url_package};

impl Serialize for PackageEntry {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let is_git = is_git_or_github_package(&self.ident);
        let is_url = is_tarball_or_url_package(&self.ident);

        let mut len = 1;
        if self.root.is_some() {
            len += 1;
        } else {
            if self.registry.is_some() && !is_git && !is_url {
                len += 1;
            }
            if self.info.is_some() {
                len += 1;
            }
            if let Some(checksum) = &self.checksum
                && (!is_url || !checksum.is_empty())
            {
                len += 1;
                if is_git && self.integrity.is_some() {
                    len += 1;
                }
            }
        }

        let mut tuple = serializer.serialize_tuple(len)?;
        tuple.serialize_element(&self.ident)?;

        if let Some(root) = &self.root {
            tuple.serialize_element(root)?;
            return tuple.end();
        }

        if let Some(registry) = &self.registry
            && !is_git
            && !is_url
        {
            tuple.serialize_element(registry)?;
        }

        if let Some(info) = &self.info {
            tuple.serialize_element(info)?;
        };

        if let Some(checksum) = &self.checksum
            && (!is_url || !checksum.is_empty())
        {
            tuple.serialize_element(checksum)?;
            if is_git && let Some(integrity) = &self.integrity {
                tuple.serialize_element(integrity)?;
            }
        }

        tuple.end()
    }
}

#[cfg(test)]
mod test {
    use std::sync::OnceLock;

    use serde_json::json;
    use test_case::test_case;

    use super::*;
    use crate::bun::{PackageInfo, RootInfo, WorkspaceEntry};

    macro_rules! fixture {
        ($name:ident, $kind:ty, $cons:expr) => {
            fn $name() -> &'static $kind {
                static ONCE: OnceLock<$kind> = OnceLock::new();
                ONCE.get_or_init(|| $cons)
            }
        };
    }

    fixture!(
        basic_workspace,
        WorkspaceEntry,
        WorkspaceEntry {
            name: "bun-test".into(),
            dev_dependencies: Some(
                Some(("turbo".to_string(), "^2.3.3".to_string()))
                    .into_iter()
                    .collect()
            ),
            ..Default::default()
        }
    );

    fixture!(
        workspace_with_version,
        WorkspaceEntry,
        WorkspaceEntry {
            name: "docs".into(),
            version: Some("0.1.0".into()),
            ..Default::default()
        }
    );

    fixture!(
        registry_pkg,
        PackageEntry,
        PackageEntry {
            ident: "is-odd@3.0.1".into(),
            registry: Some("".into()),
            info: Some(PackageInfo {
                dependencies: Some(("is-number".into(), "^6.0.0".into()))
                    .into_iter()
                    .collect(),
                dev_dependencies: Some(("is-bigint".into(), "1.1.0".into()))
                    .into_iter()
                    .collect(),
                peer_dependencies: Some(("is-even".into(), "1.0.0".into()))
                    .into_iter()
                    .collect(),
                optional_peers: Some("is-even".into()).into_iter().collect(),
                optional_dependencies: Some(("is-regexp".into(), "1.0.0".into()))
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
            checksum: Some("sha".into()),
            integrity: None,
            root: None,
        }
    );

    fixture!(
        workspace_pkg,
        PackageEntry,
        PackageEntry {
            ident: "docs".into(),
            info: Some(PackageInfo {
                dependencies: Some(("is-odd".into(), "3.0.1".into()))
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
            registry: None,
            checksum: None,
            integrity: None,
            root: None,
        }
    );

    fixture!(
        root_pkg,
        PackageEntry,
        PackageEntry {
            ident: "some-package@root:".into(),
            root: Some(RootInfo {
                bin: Some("bin".into()),
                bin_dir: Some("binDir".into()),
            }),
            info: None,
            registry: None,
            checksum: None,
            integrity: None,
        }
    );

    fixture!(
        github_pkg,
        PackageEntry,
        PackageEntry {
            ident: "@tanstack/react-store@github:TanStack/store#24a971c".into(),
            registry: None,
            info: Some(PackageInfo {
                dependencies: Some(("@tanstack/store".into(), "0.7.0".into()))
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
            checksum: Some("24a971c".into()),
            integrity: None,
            root: None,
        }
    );

    fixture!(
        git_pkg,
        PackageEntry,
        PackageEntry {
            ident: "my-package@git+https://github.com/user/repo#abc123".into(),
            registry: None,
            info: Some(PackageInfo {
                dependencies: Some(("lodash".into(), "4.17.21".into()))
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
            checksum: Some("abc123".into()),
            integrity: None,
            root: None,
        }
    );

    fixture!(
        file_pkg,
        PackageEntry,
        PackageEntry {
            ident: "@api/sdk@file:apps/api/.api/apis/sdk".into(),
            registry: None,
            info: Some(PackageInfo {
                dependencies: Some(("is-odd".into(), "^3.0.1".into()))
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
            checksum: None,
            integrity: None,
            root: None,
        }
    );

    fixture!(
        link_pkg,
        PackageEntry,
        PackageEntry {
            ident: "my-pkg@link:../../local-pkg".into(),
            registry: None,
            info: Some(PackageInfo::default()),
            checksum: None,
            integrity: None,
            root: None,
        }
    );

    fixture!(
        github_pkg_with_corrupted_registry,
        PackageEntry,
        PackageEntry {
            ident: "@tanstack/react-store@github:TanStack/store#24a971c".into(),
            registry: Some("".into()),
            info: Some(PackageInfo {
                dependencies: Some(("@tanstack/store".into(), "0.7.0".into()))
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
            checksum: Some("24a971c".into()),
            integrity: None,
            root: None,
        }
    );

    fixture!(
        workspace_with_bin,
        WorkspaceEntry,
        WorkspaceEntry {
            name: "cli".into(),
            bin: Some(json!({"cli": "bin/cli.js"})),
            ..Default::default()
        }
    );

    fixture!(
        root_workspace_without_name,
        WorkspaceEntry,
        WorkspaceEntry::default()
    );

    fixture!(
        root_pkg_with_object_bin,
        PackageEntry,
        PackageEntry {
            ident: "some-package@root:".into(),
            root: Some(RootInfo {
                bin: Some(json!({"some-package": "cli.js"})),
                bin_dir: None,
            }),
            info: None,
            registry: None,
            checksum: None,
            integrity: None,
        }
    );

    fixture!(
        git_pkg_with_integrity,
        PackageEntry,
        PackageEntry {
            ident: "my-package@git+https://github.com/user/repo#abc123".into(),
            registry: None,
            info: Some(PackageInfo::default()),
            checksum: Some("abc123".into()),
            integrity: Some("sha512-integrity".into()),
            root: None,
        }
    );

    fixture!(
        registry_pkg_ignores_integrity,
        PackageEntry,
        PackageEntry {
            ident: "is-odd@3.0.1".into(),
            registry: Some("".into()),
            info: Some(PackageInfo::default()),
            checksum: Some("sha".into()),
            integrity: Some("ignored".into()),
            root: None,
        }
    );

    fixture!(
        local_tarball_pkg,
        PackageEntry,
        PackageEntry {
            ident: "bar@./vendor/bar-0.0.2.tgz".into(),
            registry: None,
            info: Some(PackageInfo::default()),
            checksum: Some("sha512-bar".into()),
            integrity: None,
            root: None,
        }
    );

    #[test_case(json!({"name": "bun-test", "devDependencies": {"turbo": "^2.3.3"}}), basic_workspace() ; "basic")]
    #[test_case(json!({"name": "docs", "version": "0.1.0"}), workspace_with_version() ; "with version")]
    #[test_case(json!(["is-odd@3.0.1", "", {"dependencies": {"is-number": "^6.0.0"}, "devDependencies": {"is-bigint": "1.1.0"}, "peerDependencies": {"is-even": "1.0.0"}, "optionalDependencies": {"is-regexp": "1.0.0"}, "optionalPeers": ["is-even"]}, "sha"]), registry_pkg() ; "registry package")]
    #[test_case(json!(["docs", {"dependencies": {"is-odd": "3.0.1"}}]), workspace_pkg() ; "workspace package")]
    #[test_case(json!(["some-package@root:", {"bin": "bin", "binDir": "binDir"}]), root_pkg() ; "root package")]
    #[test_case(json!(["@tanstack/react-store@github:TanStack/store#24a971c", {"dependencies": {"@tanstack/store": "0.7.0"}}, "24a971c"]), github_pkg() ; "github package")]
    #[test_case(json!(["my-package@git+https://github.com/user/repo#abc123", {"dependencies": {"lodash": "4.17.21"}}, "abc123"]), git_pkg() ; "git package")]
    #[test_case(json!(["@api/sdk@file:apps/api/.api/apis/sdk", {"dependencies": {"is-odd": "^3.0.1"}}]), file_pkg() ; "file package")]
    #[test_case(json!(["my-pkg@link:../../local-pkg", {}]), link_pkg() ; "link package")]
    #[test_case(json!(["@tanstack/react-store@github:TanStack/store#24a971c", {"dependencies": {"@tanstack/store": "0.7.0"}}, "24a971c"]), github_pkg_with_corrupted_registry() ; "github package with corrupted registry stripped")]
    #[test_case(json!({"name": "cli", "bin": {"cli": "bin/cli.js"}}), workspace_with_bin() ; "workspace entry with bin")]
    #[test_case(json!({}), root_workspace_without_name() ; "root workspace entry without name")]
    #[test_case(json!(["some-package@root:", {"bin": {"some-package": "cli.js"}}]), root_pkg_with_object_bin() ; "root package with object bin")]
    #[test_case(json!(["my-package@git+https://github.com/user/repo#abc123", {}, "abc123", "sha512-integrity"]), git_pkg_with_integrity() ; "git package with integrity")]
    #[test_case(json!(["is-odd@3.0.1", "", {}, "sha"]), registry_pkg_ignores_integrity() ; "registry package ignores integrity")]
    #[test_case(json!(["bar@./vendor/bar-0.0.2.tgz", {}, "sha512-bar"]), local_tarball_pkg() ; "local tarball package")]
    fn test_serialization<T: Serialize + PartialEq + std::fmt::Debug>(
        expected: serde_json::Value,
        input: &T,
    ) {
        let actual = serde_json::to_value(input).unwrap();
        assert_eq!(actual, expected);
    }
}
