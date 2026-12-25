//! Root `setup` policy for `turbo setup`.
//!
//! The policy is optional. Without it, `turbo setup` infers what to prepare
//! from native declaration files, and a committed `turbo.lock` alone makes a
//! repository managed. Root `tools` and `dependencies`
//! apply to every toolchain; a key named by a canonical toolchain ID overrides
//! them for that toolchain. `additionalTools` declares tools that no built-in
//! adapter manages, `registries` names where their downloads are looked up,
//! and `mirrors` names where setup downloads from.

use std::{collections::BTreeMap, sync::Arc};

use biome_deserialize_macros::Deserializable;
use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;
use turborepo_repository::toolchain::ToolchainId;
use turborepo_spanned::{Spanned, WithMetadata};

pub use self::{
    additional_tools::{
        AdditionalTool, AdditionalToolSource, ArtifactFormat, ArtifactPlatform, RawAdditionalTool,
        RawAdditionalToolArtifact, RawAdditionalToolDeclaration, command_name,
        derived_artifact_violation,
    },
    mirrors::{RawSetupMirrors, SetupMirrors, mirror_url},
    registries::{
        BUILTIN_REGISTRY, BuiltinRegistry, RawSetupRegistry, RawSetupRegistryDeclaration,
        SetupRegistry, registry_package,
    },
};
use crate::{error::Error, future_flags::FutureFlags};

mod additional_tools;
mod mirrors;
mod registries;

/// How `turbo setup` prepares a toolchain's tools. `managed` provisions the
/// locked version for this repository. `skip` neither
/// provisions nor verifies the tool, which also skips the toolchain's
/// dependencies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserializable, JsonSchema, TS)]
pub enum ToolPolicy {
    #[serde(rename = "managed")]
    Managed,
    #[serde(rename = "skip")]
    Skip,
}

/// How `turbo setup` prepares a toolchain's dependencies. `locked` installs
/// them from the committed ecosystem lockfile without changing it. `skip`
/// does not install them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserializable, JsonSchema, TS)]
pub enum DependencyPolicy {
    #[serde(rename = "locked")]
    Locked,
    #[serde(rename = "skip")]
    Skip,
}

/// Setup policy for one toolchain. Omitted values use the root `setup`
/// values, then the inferred default.
#[derive(Clone, Debug, Default, Serialize, Deserializable, JsonSchema)]
#[schemars(rename = "ToolchainSetupPolicy")]
#[deserializable(unknown_fields = "deny")]
pub struct RawToolchainSetupPolicy {
    /// How `turbo setup` prepares this toolchain's tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Spanned<ToolPolicy>>,
    /// How `turbo setup` prepares this toolchain's dependencies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dependencies: Option<Spanned<DependencyPolicy>>,
}

/// Repository policy for `turbo setup`. Only allowed in the root turbo.json
/// and requires `futureFlags.experimentalSetup`.
///
/// Optional: without it, `turbo setup` infers what to prepare from native
/// declaration files, and detected tools are managed. Root `tools` and
/// `dependencies` apply to every toolchain. A toolchain key overrides them
/// for that toolchain.
#[derive(Clone, Debug, Default, Serialize, Deserializable, JsonSchema)]
#[schemars(rename = "SetupPolicy")]
#[deserializable(unknown_fields = "deny")]
pub struct RawSetupPolicy {
    /// How `turbo setup` prepares tools for every toolchain.
    ///
    /// - `"managed"`: Provision the locked version for this repository.
    /// - `"skip"`: Neither provision nor verify the tool, which also skips the
    ///   toolchain's dependencies.
    ///
    /// Without `setup`, `turbo setup` infers what to prepare from native
    /// declaration files, and detected tools are managed. Toolchain keys
    /// override root values.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Spanned<ToolPolicy>>,
    /// How `turbo setup` prepares dependencies for every toolchain.
    ///
    /// - `"locked"`: Install from the committed ecosystem lockfile without
    ///   changing it.
    /// - `"skip"`: Do not install dependencies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dependencies: Option<Spanned<DependencyPolicy>>,
    /// Setup policy for the JavaScript toolchain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub javascript: Option<Spanned<RawToolchainSetupPolicy>>,
    /// Setup policy for the Rust toolchain. Requires
    /// `futureFlags.experimentalCargoWorkspaces`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rust: Option<Spanned<RawToolchainSetupPolicy>>,
    /// Setup policy for the Python toolchain. Requires
    /// `futureFlags.experimentalPythonWorkspaces`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub python: Option<Spanned<RawToolchainSetupPolicy>>,
    /// Setup policy for the Go toolchain. Requires
    /// `futureFlags.experimentalGoWorkspaces`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub go: Option<Spanned<RawToolchainSetupPolicy>>,
    /// The registries that `turbo setup` asks where an additional tool comes
    /// from, in order. `"aqua"` is the registry built into `turbo`, and an
    /// object names a registry file in this repository. Without `registries`,
    /// only `"aqua"` is asked. Leave `"aqua"` out to block it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registries: Option<Vec<Spanned<RawSetupRegistry>>>,
    /// Tools that no built-in adapter manages, keyed by tool ID. Each declares
    /// an exact version. `turbo setup` finds the downloads in the registries,
    /// or uses the explicit per-platform artifacts a tool declares. It locks,
    /// verifies, and installs them without running tool-provided scripts.
    #[serde(rename = "additionalTools", skip_serializing_if = "Option::is_none")]
    pub additional_tools: Option<BTreeMap<String, Spanned<RawAdditionalTool>>>,
    /// Credential-free HTTPS mirrors for setup downloads. `turbo.lock` keeps
    /// the official URLs, and environment variables override these values.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirrors: Option<Spanned<RawSetupMirrors>>,
    /// Toolchain IDs in the order `turbo setup` installs their dependencies,
    /// one at a time. Without it, every toolchain's installer runs at the
    /// same time. Set it when one ecosystem's install needs another's
    /// dependencies, such as a Python build hook that runs npm. It must list
    /// each of the repository's toolchains exactly once; a missing, unknown,
    /// or repeated toolchain is an error.
    #[serde(
        rename = "dependencyInstallOrder",
        skip_serializing_if = "Option::is_none"
    )]
    pub dependency_install_order: Option<Vec<String>>,
}

/// Repository-configured setup values for one toolchain. `None` means the
/// repository did not configure the value, so setup infers it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolchainSetupPolicy {
    pub tools: Option<ToolPolicy>,
    pub dependencies: Option<DependencyPolicy>,
}

/// The validated root `setup` policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupPolicy {
    defaults: ToolchainSetupPolicy,
    overrides: BTreeMap<ToolchainId, ToolchainSetupPolicy>,
    registries: Vec<SetupRegistry>,
    additional_tools: BTreeMap<String, AdditionalTool>,
    mirrors: SetupMirrors,
    dependency_install_order: Option<Vec<ToolchainId>>,
}

impl Default for SetupPolicy {
    fn default() -> Self {
        Self {
            defaults: ToolchainSetupPolicy::default(),
            overrides: BTreeMap::new(),
            registries: default_registries(),
            additional_tools: BTreeMap::new(),
            mirrors: SetupMirrors::default(),
            dependency_install_order: None,
        }
    }
}

/// Without `setup.registries`, only the built-in registry is asked.
fn default_registries() -> Vec<SetupRegistry> {
    vec![SetupRegistry::Aqua]
}

impl SetupPolicy {
    /// Validates a root `setup` value. An absent value is the empty policy.
    pub fn from_raw(
        raw: Option<&Spanned<RawSetupPolicy>>,
        future_flags: &FutureFlags,
    ) -> Result<Self, Error> {
        let Some(raw) = raw else {
            return Ok(Self::default());
        };
        if !future_flags.experimental_setup {
            let (span, text) = raw.span_and_text("turbo.json");
            return Err(Error::SetupRequiresFlag { span, text });
        }
        let raw = raw.as_inner();
        let defaults = ToolchainSetupPolicy {
            tools: raw.tools.as_ref().map(|tools| *tools.as_inner()),
            dependencies: raw.dependencies.as_ref().map(|deps| *deps.as_inner()),
        };
        check_dependencies(defaults.tools, raw.dependencies.as_ref())?;

        let mut overrides = BTreeMap::new();
        for (id, toolchain) in [
            (ToolchainId::JAVASCRIPT, &raw.javascript),
            (ToolchainId::RUST, &raw.rust),
            (ToolchainId::PYTHON, &raw.python),
            (ToolchainId::GO, &raw.go),
        ] {
            let Some(toolchain) = toolchain else {
                continue;
            };
            if let Some(flag) = missing_flag(&id, future_flags) {
                let (span, text) = toolchain.span_and_text("turbo.json");
                return Err(Error::SetupToolchainRequiresFlag {
                    key: id.as_str().to_string(),
                    flag,
                    span,
                    text,
                });
            }
            let toolchain = toolchain.as_inner();
            let tools = toolchain.tools.as_ref().map(|tools| *tools.as_inner());
            check_dependencies(tools.or(defaults.tools), toolchain.dependencies.as_ref())?;
            let policy = ToolchainSetupPolicy {
                tools,
                dependencies: toolchain.dependencies.as_ref().map(|deps| *deps.as_inner()),
            };
            overrides.insert(id, policy);
        }

        let registries = match raw.registries.as_deref() {
            Some(raw) => registries::validate(raw)?,
            None => default_registries(),
        };
        let additional_tools =
            additional_tools::validate(raw.additional_tools.as_ref(), &registries)?;
        Ok(Self {
            defaults,
            overrides,
            registries,
            additional_tools,
            mirrors: mirrors::validate(raw.mirrors.as_ref())?,
            dependency_install_order: (raw.dependency_install_order.as_ref()).map(|order| {
                order
                    .iter()
                    .map(|id| ToolchainId::new(id.clone()))
                    .collect()
            }),
        })
    }

    /// The repository policy for `toolchain`. A toolchain value takes
    /// precedence over the root value. Skipped tools also skip dependencies
    /// unless the toolchain sets `dependencies` itself.
    pub fn toolchain(&self, toolchain: &ToolchainId) -> ToolchainSetupPolicy {
        let local = self.overrides.get(toolchain).copied().unwrap_or_default();
        let tools = local.tools.or(self.defaults.tools);
        let dependencies = local.dependencies.or(if tools == Some(ToolPolicy::Skip) {
            Some(DependencyPolicy::Skip)
        } else {
            self.defaults.dependencies
        });
        ToolchainSetupPolicy {
            tools,
            dependencies,
        }
    }

    /// The registries that resolve an additional tool, in the order they are
    /// asked. Without `setup.registries`, only the built-in one.
    pub fn registries(&self) -> &[SetupRegistry] {
        &self.registries
    }

    /// Validated `additionalTools` declarations, keyed by tool ID.
    pub fn additional_tools(&self) -> &BTreeMap<String, AdditionalTool> {
        &self.additional_tools
    }

    /// Validated `setup.mirrors` bases.
    pub fn mirrors(&self) -> &SetupMirrors {
        &self.mirrors
    }

    /// `dependencyInstallOrder` as written, when the repository set it. Setup
    /// checks it against the toolchains it finds.
    pub fn dependency_install_order(&self) -> Option<&[ToolchainId]> {
        self.dependency_install_order.as_deref()
    }

    /// Whether the repository configured any setup value.
    pub fn is_configured(&self) -> bool {
        !self.additional_tools.is_empty()
            || self.registries != default_registries()
            || self.mirrors != SetupMirrors::default()
            || self.dependency_install_order.is_some()
            || self.defaults != ToolchainSetupPolicy::default()
            || self
                .overrides
                .values()
                .any(|policy| *policy != ToolchainSetupPolicy::default())
    }
}

/// The workspace flag that gates `toolchain`, when it is disabled.
fn missing_flag(toolchain: &ToolchainId, flags: &FutureFlags) -> Option<&'static str> {
    match toolchain.as_str() {
        "rust" if !flags.experimental_cargo_workspaces => Some("experimentalCargoWorkspaces"),
        "python" if !flags.experimental_python_workspaces => Some("experimentalPythonWorkspaces"),
        "go" if !flags.experimental_go_workspaces => Some("experimentalGoWorkspaces"),
        _ => None,
    }
}

fn check_dependencies(
    tools: Option<ToolPolicy>,
    dependencies: Option<&Spanned<DependencyPolicy>>,
) -> Result<(), Error> {
    match dependencies {
        Some(dependencies)
            if tools == Some(ToolPolicy::Skip)
                && *dependencies.as_inner() == DependencyPolicy::Locked =>
        {
            let (span, text) = dependencies.span_and_text("turbo.json");
            Err(Error::SetupLockedDependenciesWithSkippedTools { span, text })
        }
        _ => Ok(()),
    }
}

impl WithMetadata for RawToolchainSetupPolicy {
    fn add_text(&mut self, text: Arc<str>) {
        self.tools.add_text(text.clone());
        self.dependencies.add_text(text);
    }

    fn add_path(&mut self, path: Arc<str>) {
        self.tools.add_path(path.clone());
        self.dependencies.add_path(path);
    }
}

impl RawSetupPolicy {
    fn toolchains_mut(&mut self) -> impl Iterator<Item = &mut Spanned<RawToolchainSetupPolicy>> {
        [
            &mut self.javascript,
            &mut self.rust,
            &mut self.python,
            &mut self.go,
        ]
        .into_iter()
        .flatten()
    }
}

impl WithMetadata for RawSetupPolicy {
    fn add_text(&mut self, text: Arc<str>) {
        self.tools.add_text(text.clone());
        self.dependencies.add_text(text.clone());
        for toolchain in self.toolchains_mut() {
            toolchain.add_text(text.clone());
            toolchain.value.add_text(text.clone());
        }
        for registry in self.registries.iter_mut().flatten() {
            registry.add_text(text.clone());
            registry.value.add_text(text.clone());
        }
        for tool in self
            .additional_tools
            .iter_mut()
            .flat_map(|tools| tools.values_mut())
        {
            tool.add_text(text.clone());
            tool.value.add_text(text.clone());
        }
        if let Some(mirrors) = &mut self.mirrors {
            mirrors.add_text(text.clone());
            mirrors.value.add_text(text);
        }
    }

    fn add_path(&mut self, path: Arc<str>) {
        self.tools.add_path(path.clone());
        self.dependencies.add_path(path.clone());
        for toolchain in self.toolchains_mut() {
            toolchain.add_path(path.clone());
            toolchain.value.add_path(path.clone());
        }
        for registry in self.registries.iter_mut().flatten() {
            registry.add_path(path.clone());
            registry.value.add_path(path.clone());
        }
        for tool in self
            .additional_tools
            .iter_mut()
            .flat_map(|tools| tools.values_mut())
        {
            tool.add_path(path.clone());
            tool.value.add_path(path.clone());
        }
        if let Some(mirrors) = &mut self.mirrors {
            mirrors.add_path(path.clone());
            mirrors.value.add_path(path);
        }
    }
}

#[cfg(test)]
mod tests;
