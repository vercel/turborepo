//! Built-in ecosystem registration.
//!
//! Each built-in ecosystem is declared once here: its toolchain id, the
//! `futureFlags` key that switches it on, the root manifest that defines its
//! workspace, the wording of its opt-in diagnostic, and the adapter that
//! recognizes that root. The individual implementations live in
//! `turborepo-cargo`, `turborepo-go`, and `turborepo-uv`, behind the
//! repository traits.

use std::sync::{Arc, OnceLock};

use serde_json::Value;
use turbopath::{AbsoluteSystemPath, MAX_CONFIG_FILE_BYTES};
use turborepo_repository::{
    bootstrap::{
        BootstrapError, BootstrapWorkspace, ContributorOptions, EcosystemDeclaration,
        EcosystemDescriptor, Registry, ToolchainBootstrap,
    },
    toolchain::{RepositoryContributor, ToolchainId},
};

/// Every built-in native ecosystem, in registration order. JavaScript is not
/// listed: it has no bootstrap adapter and is always enabled. Its ecosystem
/// implementation is `turborepo-javascript`, registered on graph builders by
/// [`crate::RepositoryLoader`].
pub fn ecosystem_descriptors() -> &'static [EcosystemDescriptor] {
    static DESCRIPTORS: OnceLock<Vec<EcosystemDescriptor>> = OnceLock::new();
    DESCRIPTORS.get_or_init(|| {
        vec![
            EcosystemDescriptor::new(
                ToolchainId::RUST,
                Some(EcosystemDeclaration {
                    future_flag: "experimentalCargoWorkspaces",
                    root_manifest: turborepo_cargo::CARGO_TOML,
                    root_description: "a Cargo workspace",
                    support_noun: "Cargo package",
                    member_noun: "Rust crates",
                }),
                Arc::new(RustBootstrap),
            )
            .with_package_manifests(crate::packages::RUST_MANIFESTS),
            EcosystemDescriptor::new(
                ToolchainId::PYTHON,
                Some(EcosystemDeclaration {
                    future_flag: "experimentalPythonWorkspaces",
                    root_manifest: turborepo_uv::PYPROJECT_TOML,
                    root_description: "a pyproject.toml",
                    support_noun: "Python package",
                    member_noun: "uv workspace members",
                }),
                Arc::new(PythonBootstrap),
            )
            .with_package_manifests(crate::packages::PYTHON_MANIFESTS),
            EcosystemDescriptor::new(
                ToolchainId::GO,
                Some(EcosystemDeclaration {
                    future_flag: "experimentalGoWorkspaces",
                    root_manifest: turborepo_go::GO_WORK,
                    root_description: "a go.work file",
                    support_noun: "Go workspace",
                    member_noun: "Go modules",
                }),
                Arc::new(GoBootstrap),
            )
            .with_package_manifests(crate::packages::GO_MANIFESTS),
        ]
    })
}

/// Enable the built-in ecosystems identified by `enabled`.
/// Unknown IDs are ignored; register their implementation with
/// [`Registry::with_adapter`]. JavaScript is intentionally not a built-in
/// bootstrap adapter.
pub fn registry(enabled: impl IntoIterator<Item = ToolchainId>) -> Registry {
    let enabled = enabled.into_iter().collect::<Vec<_>>();
    Registry::from_descriptors(
        ecosystem_descriptors()
            .iter()
            .filter(|descriptor| enabled.contains(&descriptor.id()))
            .cloned(),
    )
}

/// Interpret a `futureFlags` object, typed or already serialized. Only a
/// boolean `true` enables an ecosystem, and a value that does not serialize
/// to an object enables none; flag names live with the rest of each
/// ecosystem's declaration.
pub fn registry_from_flags(flags: &impl serde::Serialize) -> Registry {
    let flags = serde_json::to_value(flags).ok();
    let flags = flags.as_ref().and_then(Value::as_object);
    Registry::from_descriptors(
        ecosystem_descriptors()
            .iter()
            .filter(|descriptor| {
                flags.is_some_and(|flags| {
                    descriptor
                        .future_flag()
                        .and_then(|flag| flags.get(flag))
                        .and_then(Value::as_bool)
                        == Some(true)
                })
            })
            .cloned(),
    )
}

/// Enable every built-in ecosystem whose root manifest `dir` holds.
pub fn registry_from_root_manifests(dir: &AbsoluteSystemPath) -> Registry {
    Registry::from_descriptors(
        ecosystem_descriptors()
            .iter()
            .filter(|descriptor| descriptor.defines_root(dir))
            .cloned(),
    )
}

struct RustBootstrap;

impl ToolchainBootstrap for RustBootstrap {
    fn id(&self) -> ToolchainId {
        ToolchainId::RUST
    }

    fn probe(
        &self,
        dir: &AbsoluteSystemPath,
    ) -> Result<Option<BootstrapWorkspace>, BootstrapError> {
        let path = dir.join_component(turborepo_cargo::CARGO_TOML);
        let error = |source| BootstrapError::new(self.id(), path.clone(), source);
        let Some(contents) = path
            .read_existing_to_string_bounded(MAX_CONFIG_FILE_BYTES)
            .map_err(|source| error(turborepo_cargo::Error::WorkspaceFileRead(source)))?
        else {
            return Ok(None);
        };
        // Match Cargo's in-process inventory parser, without expanding members.
        let document: toml_edit::DocumentMut = contents
            .parse()
            .map_err(|source| error(turborepo_cargo::Error::ManifestParse(Box::new(source))))?;
        let Some(workspace) = document.get("workspace") else {
            return Ok(None);
        };
        if workspace.as_table().is_none() {
            return Err(error(turborepo_cargo::Error::NotAWorkspace));
        }
        Ok(Some(BootstrapWorkspace::new(
            dir.to_owned(),
            path,
            turborepo_cargo::CargoContributor::new(dir.to_owned()),
        )))
    }

    fn contributor(
        &self,
        dir: &AbsoluteSystemPath,
        options: ContributorOptions,
    ) -> Option<Arc<dyn RepositoryContributor>> {
        Some(turborepo_cargo::CargoContributor::new_with_options(
            dir.to_owned(),
            options.resolve_external_dependencies,
            options.probe_env,
        ))
    }

    fn resolution_diff(
        &self,
    ) -> Option<Arc<dyn turborepo_repository::resolution_diff::ResolutionDiff>> {
        Some(Arc::new(turborepo_cargo::CargoResolutionDiff))
    }
}

struct PythonBootstrap;

impl ToolchainBootstrap for PythonBootstrap {
    fn id(&self) -> ToolchainId {
        ToolchainId::PYTHON
    }

    fn probe(
        &self,
        dir: &AbsoluteSystemPath,
    ) -> Result<Option<BootstrapWorkspace>, BootstrapError> {
        let path = dir.join_component(turborepo_uv::PYPROJECT_TOML);
        if !turborepo_uv::is_workspace_root(dir)
            .map_err(|source| BootstrapError::new(self.id(), path.clone(), source))?
        {
            return Ok(None);
        }
        Ok(Some(BootstrapWorkspace::new(
            dir.to_owned(),
            path,
            turborepo_uv::UvContributor::new(dir.to_owned()),
        )))
    }

    fn contributor(
        &self,
        dir: &AbsoluteSystemPath,
        options: ContributorOptions,
    ) -> Option<Arc<dyn RepositoryContributor>> {
        Some(turborepo_uv::UvContributor::new_with_probe_env(
            dir.to_owned(),
            options.probe_env,
        ))
    }

    fn resolution_diff(
        &self,
    ) -> Option<Arc<dyn turborepo_repository::resolution_diff::ResolutionDiff>> {
        Some(Arc::new(turborepo_uv::UvResolutionDiff))
    }
}

struct GoBootstrap;

impl ToolchainBootstrap for GoBootstrap {
    fn id(&self) -> ToolchainId {
        ToolchainId::GO
    }

    fn probe(
        &self,
        dir: &AbsoluteSystemPath,
    ) -> Result<Option<BootstrapWorkspace>, BootstrapError> {
        let path = dir.join_component(turborepo_go::GO_WORK);
        let Some(contents) = path
            .read_existing_to_string_bounded(MAX_CONFIG_FILE_BYTES)
            .map_err(|source| {
                BootstrapError::new(
                    self.id(),
                    path.clone(),
                    turborepo_go::Error::ManifestRead {
                        path: path.to_string(),
                        source,
                    },
                )
            })?
        else {
            return Ok(None);
        };
        // Share the inventory parser without checking members, their paths,
        // secondary workspaces, or whether the member list is empty.
        turborepo_go::validate_workspace_root(&contents, &path)
            .map_err(|source| BootstrapError::new(self.id(), path.clone(), source))?;
        Ok(Some(BootstrapWorkspace::new(
            dir.to_owned(),
            path,
            turborepo_go::GoContributor::new(dir.to_owned()),
        )))
    }

    fn contributor(
        &self,
        dir: &AbsoluteSystemPath,
        options: ContributorOptions,
    ) -> Option<Arc<dyn RepositoryContributor>> {
        Some(turborepo_go::GoContributor::new_with_probe_env(
            dir.to_owned(),
            options.probe_env,
        ))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value};
    use test_case::test_case;
    use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
    use turborepo_repository::{
        bootstrap::{
            BootstrapWorkspace, ContributorOptions, EcosystemDescriptor, Registry,
            RepositoryBootstrap, RootObservationError,
        },
        toolchain::{self, ToolchainId},
    };

    use super::*;

    fn write(root: &AbsoluteSystemPath, path: &str, contents: &str) {
        let path = AbsoluteSystemPathBuf::from_unknown(root, path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        path.create_with_contents(contents).unwrap();
    }

    fn fixture(root: &AbsoluteSystemPath, id: &ToolchainId) -> &'static str {
        if *id == ToolchainId::RUST {
            write(
                root,
                "Cargo.toml",
                "[workspace]\nmembers = [\"members/*\"]\nexclude = \
                 [\"members/excluded\"]\n[workspace.metadata]\nname = \"workspace\"\n",
            );
            for member in ["owned", "excluded"] {
                write(
                    root,
                    &format!("members/{member}/Cargo.toml"),
                    &format!("[package]\nname = \"{member}\"\nversion = \"0.1.0\"\n"),
                );
            }
            "Cargo.toml"
        } else if *id == ToolchainId::PYTHON {
            write(
                root,
                "pyproject.toml",
                "[tool.uv.workspace]\nmembers = [\"members/*\"]\nexclude = \
                 [\"members/excluded\"]\n[tool.turbo]\nname = \"workspace\"\n",
            );
            for member in ["owned", "excluded"] {
                write(
                    root,
                    &format!("members/{member}/pyproject.toml"),
                    &format!("[project]\nname = \"{member}\"\nversion = \"0.1.0\"\n"),
                );
            }
            "pyproject.toml"
        } else {
            write(root, "go.work", "go 1.22\nuse (\n ./members/owned\n)\n");
            for member in ["owned", "excluded"] {
                write(
                    root,
                    &format!("members/{member}/go.mod"),
                    &format!("module example.com/{member}\ngo 1.22\n"),
                );
            }
            "go.work"
        }
    }

    #[test_case(ToolchainId::RUST, None; "rust_without_package_json")]
    #[test_case(ToolchainId::PYTHON, None; "python_without_package_json")]
    #[test_case(ToolchainId::GO, None; "go_without_package_json")]
    #[test_case(ToolchainId::RUST, Some(r#"{"name":"unrelated"}"#); "rust_with_irrelevant_package_json")]
    #[test_case(ToolchainId::PYTHON, Some(r#"{"name":"unrelated"}"#); "python_with_irrelevant_package_json")]
    #[test_case(ToolchainId::GO, Some(r#"{"name":"unrelated"}"#); "go_with_irrelevant_package_json")]
    #[test_case(ToolchainId::RUST, Some("not JSON"); "rust_with_malformed_package_json")]
    #[test_case(ToolchainId::PYTHON, Some("not JSON"); "python_with_malformed_package_json")]
    #[test_case(ToolchainId::GO, Some("not JSON"); "go_with_malformed_package_json")]
    fn native_membership(id: ToolchainId, package_json: Option<&str>) {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let manifest = fixture(&root, &id);
        if let Some(contents) = package_json {
            // Even malformed JavaScript is irrelevant to native root eligibility.
            write(&root, "package.json", contents);
        }
        let registry = registry([id.clone()]);
        let workspaces = registry.probe(&root).unwrap();
        assert_eq!(workspaces.len(), 1);
        let workspace = &workspaces[0];
        assert_eq!(workspace.id(), id);
        assert_eq!(workspace.root(), &*root);
        assert_eq!(workspace.manifest_path(), &*root.join_component(manifest));
        assert!(workspace.owns(&root).unwrap());
        for path in [
            "members/owned",
            "members/owned/src/deep/file",
            "members/owned/package.json",
        ] {
            assert!(
                workspace
                    .owns(&AbsoluteSystemPathBuf::from_unknown(&root, path))
                    .unwrap(),
                "{path}"
            );
        }
        for path in [
            "members/excluded",
            "members/excluded/src",
            "members/owned-other",
            "unrelated/src",
        ] {
            assert!(
                !workspace
                    .owns(&AbsoluteSystemPathBuf::from_unknown(&root, path))
                    .unwrap(),
                "{path}"
            );
        }
        assert!(!workspace.owns(root.parent().unwrap()).unwrap());
        assert_eq!(
            registry
                .contributor(&id, &root, ContributorOptions::default())
                .unwrap()
                .id(),
            id
        );
        assert!(
            registry
                .contributor(
                    &ToolchainId::new("disabled"),
                    &root,
                    ContributorOptions::default()
                )
                .is_none()
        );
    }

    #[test_case(ToolchainId::RUST; "rust")]
    #[test_case(ToolchainId::PYTHON; "python")]
    #[test_case(ToolchainId::GO; "go")]
    fn native_probe_does_not_read_members(id: ToolchainId) {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        fixture(&root, &id);
        let member_manifest = if id == ToolchainId::RUST {
            "members/owned/Cargo.toml"
        } else if id == ToolchainId::PYTHON {
            "members/owned/pyproject.toml"
        } else {
            "members/owned/go.mod"
        };
        write(&root, member_manifest, "[");
        let workspaces = registry([id.clone()]).probe(&root).unwrap();
        assert!(workspaces[0].owns(&root).unwrap());
        let target = AbsoluteSystemPathBuf::from_unknown(&root, "members/owned/src");
        let error = workspaces[0].owns(&target).unwrap_err();
        assert_eq!(error.toolchain, id);
        assert!(error.source.downcast_ref::<toolchain::Error>().is_some());
    }

    #[test_case(ToolchainId::RUST, "Cargo.toml"; "rust")]
    #[test_case(ToolchainId::PYTHON, "pyproject.toml"; "python")]
    #[test_case(ToolchainId::GO, "go.work"; "go")]
    fn malformed_native_manifests_preserve_errors(id: ToolchainId, manifest: &str) {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        write(&root, manifest, "[");
        let registry = registry([id.clone()]);
        let error = registry.probe(&root).unwrap_err();
        assert_eq!(error.toolchain, id);
        assert_eq!(error.path, root.join_component(manifest));
        let RootObservationError::Bootstrap(observed_error) = RepositoryBootstrap::new(registry)
            .observe(&root)
            .unwrap_err()
        else {
            panic!("common observation must preserve native bootstrap errors");
        };
        assert_eq!(observed_error.toolchain, id);
        assert_eq!(observed_error.path, error.path);
        if id == ToolchainId::RUST {
            assert!(
                error
                    .source
                    .downcast_ref::<turborepo_cargo::Error>()
                    .is_some()
            );
        } else if id == ToolchainId::PYTHON {
            assert!(error.source.downcast_ref::<turborepo_uv::Error>().is_some());
        } else {
            assert!(error.source.downcast_ref::<turborepo_go::Error>().is_some());
            assert!(error.to_string().contains("go.work"));
        }
    }

    #[test_case("unsupported ./member\n"; "unknown_directive")]
    #[test_case("use (\n ./member\n"; "unterminated_block")]
    #[test_case("use ./member ./other\n"; "extra_use_argument")]
    #[test_case("go 1.23\n"; "duplicate_go_directive")]
    #[test_case("use \"./member\n"; "unterminated_quote")]
    fn go_probe_rejects_malformed_root_without_reading_members(directive: &str) {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let manifest = root.join_component(turborepo_go::GO_WORK);
        // The missing member must not hide a subsequent root syntax error.
        write(
            &root,
            turborepo_go::GO_WORK,
            &format!("go 1.22\nuse ./missing\n{directive}"),
        );
        let error = registry([ToolchainId::GO]).probe(&root).unwrap_err();
        assert_eq!(error.toolchain, ToolchainId::GO);
        assert_eq!(error.path, manifest);
        assert!(matches!(
            error.source.downcast_ref::<turborepo_go::Error>(),
            Some(
                turborepo_go::Error::MalformedGoWork { .. }
                    | turborepo_go::Error::UnknownGoWorkDirective { .. }
            )
        ));
        assert!(Registry::default().probe(&root).unwrap().is_empty());
    }

    #[test_case("go 1.22\n"; "no_members")]
    #[test_case("go 1.22\nuse (\n)\n"; "empty_use_block")]
    #[test_case("go 1.22\nuse ./missing\n"; "missing_member")]
    fn go_probe_recognizes_root_before_member_validation(contents: &str) {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        write(&root, turborepo_go::GO_WORK, contents);
        root.join_component("missing").create_dir_all().unwrap();
        let workspaces = registry([ToolchainId::GO]).probe(&root).unwrap();
        assert_eq!(workspaces.len(), 1);
        assert!(workspaces[0].owns(&root).unwrap());
        let error = workspaces[0]
            .owns(&root.join_component("missing"))
            .unwrap_err();
        let toolchain::Error::Failed(native) =
            error.source.downcast_ref::<toolchain::Error>().unwrap()
        else {
            panic!("expected a retained native inventory error");
        };
        let native = native.downcast_ref::<turborepo_go::Error>().unwrap();
        assert!(matches!(
            native,
            turborepo_go::Error::EmptyWorkspace | turborepo_go::Error::MissingGoMod { .. }
        ));
    }

    #[test_case("[project]\nname = 42\n"; "project_type_error")]
    #[test_case("[tool.uv.workspace]\nmembers = [42]\n"; "member_type_error")]
    fn python_probe_preserves_native_root_parser_type_errors(contents: &str) {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        write(&root, turborepo_uv::PYPROJECT_TOML, contents);
        let error = registry([ToolchainId::PYTHON]).probe(&root).unwrap_err();
        assert_eq!(error.toolchain, ToolchainId::PYTHON);
        assert_eq!(
            error.path,
            root.join_component(turborepo_uv::PYPROJECT_TOML)
        );
        assert!(matches!(
            error.source.downcast_ref::<turborepo_uv::Error>(),
            Some(turborepo_uv::Error::ManifestParse { .. })
        ));
    }

    #[test]
    fn flags_are_boolean_and_disabled_manifests_are_not_read() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        // Reading any disabled manifest would fail (they are directories).
        for manifest in ["Cargo.toml", "pyproject.toml", "go.work"] {
            std::fs::create_dir(root.join_component(manifest)).unwrap();
        }
        for value in [
            Value::Bool(false),
            Value::Null,
            Value::String("true".into()),
            Value::Number(1.into()),
        ] {
            let flags = [
                "experimentalCargoWorkspaces",
                "experimentalPythonWorkspaces",
                "experimentalGoWorkspaces",
            ]
            .into_iter()
            .map(|flag| (flag.to_string(), value.clone()))
            .collect::<Map<String, Value>>();
            let registry = registry_from_flags(&flags);
            assert_eq!(registry.enabled_ids().count(), 0);
            assert!(registry.probe(&root).unwrap().is_empty());
        }
        assert!(Registry::default().probe(&root).unwrap().is_empty());
        for (flag, id) in [
            ("experimentalCargoWorkspaces", ToolchainId::RUST),
            ("experimentalPythonWorkspaces", ToolchainId::PYTHON),
            ("experimentalGoWorkspaces", ToolchainId::GO),
        ] {
            let flags = [(flag.to_string(), Value::Bool(true))]
                .into_iter()
                .collect::<Map<String, Value>>();
            let registry = registry_from_flags(&flags);
            assert_eq!(
                registry.enabled_ids().collect::<Vec<_>>(),
                std::slice::from_ref(&id)
            );
            assert_eq!(registry.probe(&root).unwrap_err().toolchain, id);
        }
    }

    #[test]
    fn absent_and_non_workspace_manifests_do_not_recognize_a_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let registry = registry([ToolchainId::RUST, ToolchainId::PYTHON, ToolchainId::GO]);
        assert!(registry.probe(&root).unwrap().is_empty());
        write(&root, "Cargo.toml", "[package]\nname = \"not-workspace\"\n");
        write(
            &root,
            "pyproject.toml",
            "[project]\nname = \"not-workspace\"\n",
        );
        assert!(registry.probe(&root).unwrap().is_empty());
    }

    #[test]
    fn all_enabled_native_roots_are_reported() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let ids = [ToolchainId::RUST, ToolchainId::PYTHON, ToolchainId::GO];
        for id in &ids {
            fixture(&root, id);
        }
        let registry = registry(ids.clone());
        assert_eq!(
            registry
                .probe(&root)
                .unwrap()
                .iter()
                .map(BootstrapWorkspace::id)
                .collect::<Vec<_>>(),
            ids
        );
    }

    /// The opt-in diagnostics are user-facing copy, so moving them into the
    /// declarations must not reword them.
    #[test]
    fn descriptor_help_keeps_its_wording() {
        for (id, help) in [
            (
                ToolchainId::RUST,
                "This repository contains a Cargo workspace, but Cargo package support is not \
                 enabled. Rust crates become packages when \
                 `futureFlags.experimentalCargoWorkspaces` is set in the root turbo.json.",
            ),
            (
                ToolchainId::PYTHON,
                "This repository contains a pyproject.toml, but Python package support is not \
                 enabled. uv workspace members become packages when \
                 `futureFlags.experimentalPythonWorkspaces` is set in the root turbo.json.",
            ),
            (
                ToolchainId::GO,
                "This repository contains a go.work file, but Go workspace support is not \
                 enabled. Go modules become packages when `futureFlags.experimentalGoWorkspaces` \
                 is set in the root turbo.json.",
            ),
        ] {
            let descriptor = ecosystem_descriptors()
                .iter()
                .find(|descriptor| descriptor.id() == id)
                .unwrap();
            assert_eq!(descriptor.disabled_package_help().as_deref(), Some(help));
        }
    }

    /// A caller without configuration reads the same declarations: each root
    /// manifest enables its own ecosystem, and nothing else.
    #[test]
    fn root_manifests_enable_exactly_their_ecosystem() {
        for descriptor in ecosystem_descriptors() {
            let temp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
            fixture(&root, &descriptor.id());
            assert_eq!(
                registry_from_root_manifests(&root)
                    .enabled_ids()
                    .collect::<Vec<_>>(),
                [descriptor.id()],
                "{} root",
                descriptor.id()
            );
        }

        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        assert!(registry_from_root_manifests(&root).is_empty());
        let ids = ecosystem_descriptors()
            .iter()
            .map(EcosystemDescriptor::id)
            .collect::<Vec<_>>();
        for id in &ids {
            fixture(&root, id);
        }
        assert_eq!(
            registry_from_root_manifests(&root)
                .enabled_ids()
                .collect::<Vec<_>>(),
            ids
        );
    }

    #[test]
    fn every_descriptor_matches_builtin_toolchain_metadata() {
        for descriptor in ecosystem_descriptors() {
            let id = descriptor.id();
            assert_eq!(
                descriptor.future_flag(),
                id.future_flag(),
                "descriptor future_flag drifted from BUILTIN_TOOLCHAINS for {id}"
            );
        }
        let resolution_files: Vec<String> = ecosystem_descriptors()
            .iter()
            .filter_map(EcosystemDescriptor::resolution_file)
            .collect();
        assert!(resolution_files.contains(&"Cargo.lock".to_string()));
        assert!(resolution_files.contains(&"uv.lock".to_string()));
    }
}
