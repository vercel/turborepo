//! Per-tool provisioning adapters. Each tool's locked plan implements
//! [`ToolAdapter`], so provisioning prepares, stages, and accounts for every
//! tool through one interface.

use std::{any::Any, future::Future, path::Path, pin::Pin};

use turborepo_setup::{
    AdapterId, Preparation,
    artifact_provision::{ArtifactPlan, ArtifactTransport},
    bun_provision::BunPlan,
    go_provision::GoPlan,
    node_provision::NodePlan,
    npm_provision::NpmPlan,
    pnpm_provision::{PnpmPlan, PreparedPnpm},
    python_provision::PythonPlan,
    rust_provision::RustPlan,
    rustup_provision::RustupPlan,
    uv_provision::UvPlan,
    yarn_provision::YarnPlan,
};
use turborepo_tool_install::{SetupSession, Tool};

use super::{Error, provision::Transports};

/// Future returned by [`ToolAdapter::prepare`].
pub type PrepareFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<Box<dyn PreparedTool>>, Error>> + 'a>>;

/// A verified tool tree prepared for this run, ready to stage.
pub trait PreparedTool: Send + Sync {
    /// Verified bytes transferred for this preparation.
    fn downloaded_bytes(&self) -> u64;
    /// Stage one inventory tool into the destination tree.
    fn stage(&self, tool: &Tool, destination: &Path) -> Result<(), turborepo_tool_install::Error>;
    /// Concrete prepared handle for the one cross-tool preparation (rustup
    /// supplies the installer Rust executes).
    fn as_any(&self) -> &dyn Any;
}

/// One tool's locked provisioning mechanics.
pub trait ToolAdapter: Send + Sync {
    /// The adapter identifier this tool's lock selections use.
    fn id(&self) -> AdapterId;
    /// The inventory tool this plan installs or exposes.
    fn inventory_tool(&self) -> &Tool;
    /// Prepare this tool's verified tree for the shared installation.
    fn prepare<'a, 's>(&'a self, context: &'a PrepareContext<'a, 's>) -> PrepareFuture<'a>;
}

/// Everything a preparation reads besides its own plan.
pub struct PrepareContext<'a, 's> {
    pub session: &'a SetupSession<'s>,
    pub desired: &'a [Tool],
    pub transports: &'a Transports,
    pub preparation: Preparation,
    pub artifact: Option<&'a ArtifactTransport>,
    /// The verified rustup installer, once rustup has prepared.
    pub rustup: Option<&'a Path>,
}

macro_rules! prepared_tool {
    ($($prepared:ty),* $(,)?) => {
        $(impl PreparedTool for $prepared {
            fn downloaded_bytes(&self) -> u64 {
                <$prepared>::downloaded_bytes(self)
            }

            fn stage(
                &self,
                tool: &Tool,
                destination: &Path,
            ) -> Result<(), turborepo_tool_install::Error> {
                <$prepared>::stage(self, tool, destination)
            }

            fn as_any(&self) -> &dyn Any {
                self
            }
        })*
    };
}

prepared_tool!(
    turborepo_setup::node_provision::PreparedNode,
    PreparedPnpm,
    turborepo_setup::bun_provision::PreparedBun,
    turborepo_setup::uv_provision::PreparedUv,
    turborepo_setup::python_provision::PreparedPython,
    turborepo_setup::rustup_provision::PreparedRustup,
    turborepo_setup::rust_provision::PreparedRust,
    turborepo_setup::go_provision::PreparedGo,
    turborepo_setup::artifact_provision::PreparedArtifact,
);

macro_rules! tool_adapter {
    ($plan:ty, $id:ident, $transport:ident, $error:expr $(,)?) => {
        impl ToolAdapter for $plan {
            fn id(&self) -> AdapterId {
                AdapterId::$id
            }

            fn inventory_tool(&self) -> &Tool {
                <$plan>::inventory_tool(self)
            }

            fn prepare<'a, 's>(&'a self, context: &'a PrepareContext<'a, 's>) -> PrepareFuture<'a> {
                Box::pin(async move {
                    let prepared = <$plan>::prepare(
                        self,
                        context.session,
                        context.desired,
                        &context.transports.$transport,
                        context.preparation,
                    )
                    .await
                    .map_err($error)?;
                    Ok(prepared.map(|prepared| Box::new(prepared) as Box<dyn PreparedTool>))
                })
            }
        }
    };
}

tool_adapter!(NodePlan, Node, node, Error::Node);
tool_adapter!(PnpmPlan, Pnpm, pnpm, Error::Registry);
tool_adapter!(NpmPlan, Npm, pnpm, Error::Registry);
tool_adapter!(YarnPlan, Yarn, pnpm, Error::Registry);
tool_adapter!(BunPlan, Bun, bun, Error::Bun);
tool_adapter!(UvPlan, Uv, uv, Error::Uv);
tool_adapter!(PythonPlan, Python, python, Error::Python);
tool_adapter!(RustupPlan, Rustup, rustup, Error::Rustup);
tool_adapter!(GoPlan, Go, go, Error::Go);

impl ToolAdapter for RustPlan {
    fn id(&self) -> AdapterId {
        AdapterId::Rust
    }

    fn inventory_tool(&self) -> &Tool {
        RustPlan::inventory_tool(self)
    }

    fn prepare<'a, 's>(&'a self, context: &'a PrepareContext<'a, 's>) -> PrepareFuture<'a> {
        Box::pin(async move {
            let rustup = context.rustup.ok_or_else(|| {
                Error::Rust(turborepo_setup::rust_provision::Error::InventoryMismatch)
            })?;
            let prepared = RustPlan::prepare(
                self,
                context.session,
                context.desired,
                rustup,
                &context.transports.rustup,
                context.preparation,
            )
            .await
            .map_err(Error::Rust)?;
            Ok(prepared.map(|prepared| Box::new(prepared) as Box<dyn PreparedTool>))
        })
    }
}

impl ToolAdapter for ArtifactPlan {
    fn id(&self) -> AdapterId {
        AdapterId::Artifact
    }

    fn inventory_tool(&self) -> &Tool {
        ArtifactPlan::inventory_tool(self)
    }

    fn prepare<'a, 's>(&'a self, context: &'a PrepareContext<'a, 's>) -> PrepareFuture<'a> {
        Box::pin(async move {
            let Some(transport) = context.artifact else {
                return Ok(None);
            };
            let prepared = ArtifactPlan::prepare(
                self,
                context.session,
                context.desired,
                transport,
                context.preparation,
            )
            .await
            .map_err(Error::Artifact)?;
            Ok(prepared.map(|prepared| Box::new(prepared) as Box<dyn PreparedTool>))
        })
    }
}

#[cfg(test)]
mod tests {
    use turborepo_setup::lock::{Lock, Platform};

    use super::*;

    #[test]
    fn adapters_report_the_lock_identity_and_inventory_tool() {
        let sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let json = serde_json::json!({
            "schemaVersion": 0,
            "tools": {
                "node": {
                    "adapter": "node",
                    "version": "24.0.0",
                    "declarations": [{ "file": ".nvmrc", "request": "24.0.0" }],
                    "installation": { "kind": "managed", "artifacts": { "linux-x64-gnu": {
                        "distribution": {
                            "url": "https://nodejs.org/dist/v24.0.0/node-v24.0.0-linux-x64.tar.gz",
                            "sha256": sha,
                            "format": "tar-gz",
                            "rootPrefix": "node-v24.0.0-linux-x64",
                            "executables": { "node": "bin/node" }
                        }
                    } } }
                },
                "acme-lint": {
                    "adapter": "artifact",
                    "version": "1.0.0",
                    "declarations": [{ "file": "package.json", "request": "acme-lint@1.0.0" }],
                    "installation": { "kind": "managed", "artifacts": { "linux-x64-gnu": {
                        "artifact": {
                            "url": "https://example.com/acme-lint-1.0.0",
                            "sha256": sha,
                            "format": "binary",
                            "executables": { "acme-lint": "acme-lint" }
                        }
                    } } }
                }
            }
        });
        let lock = Lock::parse(&serde_json::to_vec(&json).unwrap()).unwrap();
        let node = NodePlan::from_lock(&lock, Platform::LinuxX64Gnu).unwrap();
        let adapter: &dyn ToolAdapter = &node;
        assert_eq!(adapter.id(), AdapterId::Node);
        assert_eq!(adapter.inventory_tool().id, "node");
        let artifacts = ArtifactPlan::from_lock(&lock, Platform::LinuxX64Gnu).unwrap();
        let adapter: &dyn ToolAdapter = &artifacts[0];
        assert_eq!(adapter.id(), AdapterId::Artifact);
        assert_eq!(adapter.inventory_tool().id, "acme-lint");
    }
}
