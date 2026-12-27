use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use turborepo_turbo_json::SetupRegistry;

use super::{
    DeclarationMap, Ecosystems, Error, LOCK_NAME, Lock, MAX_LOCK_BYTES, MAX_TOOLCHAIN_BYTES,
    NATIVE, RUST_TOOLCHAIN_FILES, StorageError, WriteOutcome, WriterStorage, probe_native_with,
    read_nested, read_optional, records, rust_toolchain,
};
use crate::{
    AdapterId,
    go_discovery::{GO_MOD, GO_WORK, GoRequirements, MAX_MANIFEST_BYTES as GO_LIMIT},
    lock::{
        Tool,
        additional::{self, CatalogRequest},
    },
    python_discovery::PythonRequirement,
    uv_discovery::{self, UvRequirement},
};

const SOURCES: [(&str, usize); 5] = [
    ("package.json", crate::node_discovery::MAX_MANIFEST_BYTES),
    (".nvmrc", crate::version_request::MAX_REQUEST_BYTES),
    (".node-version", crate::version_request::MAX_REQUEST_BYTES),
    (RUST_TOOLCHAIN_FILES[0], MAX_TOOLCHAIN_BYTES),
    (RUST_TOOLCHAIN_FILES[1], MAX_TOOLCHAIN_BYTES),
];
const GO_SOURCES: [(&str, usize); 2] = [(GO_WORK, GO_LIMIT), (GO_MOD, GO_LIMIT)];
type Inputs = BTreeMap<&'static str, Option<Vec<u8>>>;
/// uv and CPython declarations, captured only with Python workspaces enabled.
const PYTHON_SOURCES: [&str; 3] = ["uv.toml", "pyproject.toml", ".python-version"];

/// Read-only expected state for an explicit native resolver transaction.
/// Bound to a caller-selected stable canonical root. No public constructor or
/// mutable fields; provenance is derived from these exact captured inputs.
#[derive(Clone)]
pub struct Snapshot {
    root: PathBuf,
    root_identity: Arc<same_file::Handle>,
    bytes: Option<Vec<u8>>,
    previous: Option<Lock>,
    inputs: Inputs,
    native: DeclarationMap,
    ecosystems: Ecosystems,
    registries: Vec<SetupRegistry>,
    additional: BTreeMap<String, Tool>,
    unresolved: BTreeMap<String, CatalogRequest>,
    incomplete: BTreeMap<String, CatalogRequest>,
}

// Raw manifests may contain unrelated secrets. Never print snapshot contents.
impl fmt::Debug for Snapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Snapshot").finish_non_exhaustive()
    }
}

fn inputs(root: &Path, ecosystems: Ecosystems) -> io::Result<Inputs> {
    let python: &[&'static str] = if ecosystems.python {
        &PYTHON_SOURCES
    } else {
        &[]
    };
    SOURCES
        .into_iter()
        .chain(GO_SOURCES.into_iter().filter(|_| ecosystems.go))
        // Preserve flags/policy and inactive declarations without interpreting
        // config or enabling an adapter. Presence changes also invalidate CAS.
        .chain(
            turborepo_types::CONFIG_FILES
                .map(|file| (file, crate::node_discovery::MAX_MANIFEST_BYTES)),
        )
        .chain(
            python
                .iter()
                .map(|file| (*file, uv_discovery::MAX_CONFIG_BYTES)),
        )
        .map(|(file, limit)| read_optional(root, file, limit).map(|bytes| (file, bytes)))
        .collect()
}

fn captured(inputs: &Inputs, file: &str) -> io::Result<Option<Vec<u8>>> {
    inputs
        .get(file)
        .cloned()
        .ok_or_else(|| io::Error::other("source is not covered by the snapshot"))
}
fn read_uv(inputs: &Inputs) -> Result<Option<UvRequirement>, StorageError> {
    Ok(UvRequirement::read_with(|file, _| captured(inputs, file))?)
}
fn read_python(inputs: &Inputs) -> Result<Option<PythonRequirement>, StorageError> {
    Ok(PythonRequirement::read_with(|file, _| {
        captured(inputs, file)
    })?)
}

impl Snapshot {
    /// Node and package-manager declarations only.
    pub fn capture(root: &Path) -> Result<Self, StorageError> {
        Self::capture_with(root, Ecosystems::default())
    }

    /// No storage initialization, resolver, network, or binary execution.
    /// Rust files remain covered when disabled; Python files are not read.
    pub fn capture_with(root: &Path, ecosystems: Ecosystems) -> Result<Self, StorageError> {
        let root = root
            .canonicalize()
            .map_err(|source| crate::lock::io::StorageError::Io {
                operation: "capture_with",
                source,
            })?;
        let root_identity = Arc::new(same_file::Handle::from_path(&root).map_err(|source| {
            crate::lock::io::StorageError::Io {
                operation: "capture_with",
                source,
            }
        })?);
        let bytes = read_optional(&root, LOCK_NAME, MAX_LOCK_BYTES).map_err(|source| {
            crate::lock::io::StorageError::Io {
                operation: "capture_with",
                source,
            }
        })?;
        let previous = bytes.as_deref().map(Lock::parse).transpose()?;
        let captured =
            inputs(&root, ecosystems).map_err(|source| crate::lock::io::StorageError::Io {
                operation: "capture_with",
                source,
            })?;
        let mut native = probe_native_with(ecosystems, |file, _| {
            captured
                .get(file)
                .cloned()
                .ok_or_else(|| io::Error::other("source is not covered by the snapshot"))
        })?;
        if ecosystems.python {
            if let Some(uv) = read_uv(&captured)? {
                native.insert(AdapterId::Uv.as_str().into(), vec![uv.declaration()]);
            }
            if let Some(python) = read_python(&captured)? {
                native.insert(
                    AdapterId::Python.as_str().into(),
                    vec![python.declaration()],
                );
            }
        }
        let additional::Projection {
            registries,
            tools: additional,
            unresolved,
            incomplete,
        } = project_additional(&root, &captured, previous.as_ref())?;
        // Fail closed on a change observed during unlocked read-only capture.
        // Publication validates again under the stable writer guard.
        if same_file::Handle::from_path(&root).map_err(|source| {
            crate::lock::io::StorageError::Io {
                operation: "capture_with",
                source,
            }
        })? != *root_identity
            || read_optional(&root, LOCK_NAME, MAX_LOCK_BYTES).map_err(|source| {
                crate::lock::io::StorageError::Io {
                    operation: "capture_with",
                    source,
                }
            })? != bytes
            || inputs(&root, ecosystems).map_err(|source| crate::lock::io::StorageError::Io {
                operation: "capture_with",
                source,
            })? != captured
        {
            return Err(StorageError::Conflict);
        }
        Ok(Self {
            root,
            root_identity,
            bytes,
            previous,
            inputs: captured,
            native,
            ecosystems,
            registries,
            additional,
            unresolved,
            incomplete,
        })
    }

    pub(crate) fn repository_root(&self) -> &Path {
        &self.root
    }

    pub fn previous_lock(&self) -> Option<&Lock> {
        self.previous.as_ref()
    }
    pub fn declarations(&self) -> &DeclarationMap {
        &self.native
    }
    pub fn ecosystems(&self) -> Ecosystems {
        self.ecosystems
    }

    /// The root uv request from captured bytes; None when Python is disabled.
    pub fn uv_requirement(&self) -> Result<Option<UvRequirement>, StorageError> {
        if !self.ecosystems.python {
            return Ok(None);
        }
        read_uv(&self.inputs)
    }

    /// The root CPython request from captured bytes; None when disabled.
    pub fn python_requirement(&self) -> Result<Option<PythonRequirement>, StorageError> {
        if !self.ecosystems.python {
            return Ok(None);
        }
        read_python(&self.inputs)
    }

    /// `pyproject.toml`'s `[project] requires-python` from captured bytes,
    /// even when `.python-version` took precedence; None when Python is
    /// disabled or `requires-python` is absent.
    pub fn python_requires_python(&self) -> Result<Option<PythonRequirement>, StorageError> {
        if !self.ecosystems.python {
            return Ok(None);
        }
        Ok(PythonRequirement::read_requires_python_with(|file, _| {
            captured(&self.inputs, file)
        })?)
    }

    /// Exact `setup.additionalTools` lock entries: projected from the captured
    /// root configuration, reused from the captured lock for catalog
    /// declarations it records, or supplied to `with_catalog_tools`.
    pub fn additional_tools(&self) -> &BTreeMap<String, Tool> {
        &self.additional
    }

    /// `setup.registries` from the captured root configuration, in the order
    /// the registries are asked. A recorded catalog entry is reused only
    /// while its registry is among them.
    pub fn registries(&self) -> &[SetupRegistry] {
        &self.registries
    }

    /// A repository file that is not part of the captured state, such as a
    /// registry file, by its portable path relative to the root. No link on
    /// the way can lead the read outside the repository. `None` when the file
    /// does not exist, and a `FileTooLarge` error when it has more than
    /// `limit` bytes.
    pub fn read_repository_file(&self, path: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
        read_nested(&self.root, path, limit)
    }

    /// Catalog declarations that the captured lock does not record or whose
    /// recorded registry is no longer declared, in ID order. Only `turbo
    /// setup` resolves them; to every other consumer they are drift.
    pub fn catalog_requests(&self) -> impl Iterator<Item = &CatalogRequest> {
        self.unresolved.values()
    }

    /// Catalog declarations whose recorded entry lacks a platform that hosts
    /// install on, in ID order: the catalog had no installable download for
    /// it when the entry was resolved. The recorded entry stands for every
    /// consumer. Only `turbo setup --update-lock` resolves these again.
    pub fn incomplete_catalog_requests(&self) -> impl Iterator<Item = &CatalogRequest> {
        self.incomplete.values()
    }

    /// This snapshot with `tools` as the lock entries of its unresolved or
    /// incomplete catalog declarations. Each entry must be the one its
    /// declaration asks for, under the rule that reuses an entry from the
    /// lock, so a resolver cannot lock another tool, version, registry entry,
    /// or artifact shape, or an entry from a registry that is not declared.
    /// No two additional tools may then install one command on a platform.
    pub fn with_catalog_tools(&self, tools: BTreeMap<String, Tool>) -> Result<Self, StorageError> {
        let mut resolved = self.clone();
        for (id, tool) in tools {
            let request = resolved.unresolved.remove(&id);
            let request = request.or_else(|| resolved.incomplete.remove(&id));
            if !request.is_some_and(|request| request.records(&tool, &resolved.registries)) {
                return Err(Error::Invalid(
                    "resolved catalog tool does not match its setup.additionalTools declaration",
                )
                .into());
            }
            resolved.additional.insert(id, tool);
        }
        if let Some(collision) = additional::collision(&resolved.additional) {
            return Err(StorageError::Collision {
                tool: collision.tool.into(),
                other: collision.other.into(),
                executable: collision.executable.into(),
            });
        }
        Ok(resolved)
    }

    /// Whether `lock` records exactly the declared additional tools.
    pub fn matches_additional(&self, lock: &Lock) -> bool {
        self.additional_drift(lock).is_empty()
    }

    /// Additional tool IDs whose locked entry differs from the declaration,
    /// including added and removed declarations and every unresolved catalog
    /// declaration.
    pub fn additional_drift(&self, lock: &Lock) -> BTreeSet<String> {
        let locked: BTreeMap<_, _> = lock
            .tools()
            .iter()
            .filter(|(_, tool)| tool.adapter == AdapterId::Artifact.as_str())
            .collect();
        let ids = locked.keys().copied().chain(self.additional.keys());
        ids.filter(|id| locked.get(*id).copied() != self.additional.get(*id))
            .chain(self.unresolved.keys())
            .cloned()
            .collect()
    }

    /// Resolver inputs come from the captured bytes, never current disk state.
    pub fn node_requirements(&self) -> Result<crate::NodeRequirements, StorageError> {
        crate::NodeRequirements::read_with(|file, _| {
            self.inputs
                .get(file)
                .cloned()
                .ok_or_else(|| io::Error::other("source is not covered by the snapshot"))
                .and_then(|bytes| {
                    bytes
                        .map(String::from_utf8)
                        .transpose()
                        .map_err(io::Error::other)
                })
                .map_err(|error| crate::NodeDiscoveryError::Read(file, error))
        })
        .map_err(StorageError::Node)
    }

    /// Version-manager files at this root, with Volta read from the captured
    /// manifest. Report-only: never resolver input or part of the CAS state.
    pub fn ignored_declarations(&self) -> Vec<crate::version_managers::Ignored> {
        crate::version_managers::discover(
            |file| read_optional(&self.root, file, crate::version_managers::MAX_FILE_BYTES),
            self.inputs.get("package.json").and_then(Option::as_deref),
        )
    }

    /// The enabled root toolchain request, parsed from the captured bytes.
    pub fn rust_toolchain(&self) -> Result<Option<crate::rust_discovery::Toolchain>, StorageError> {
        let Some(declaration) = self
            .native
            .get(AdapterId::Rust.as_str())
            .and_then(|values| values.first())
        else {
            return Ok(None);
        };
        let file = RUST_TOOLCHAIN_FILES
            .into_iter()
            .find(|file| *file == declaration.file)
            .ok_or(StorageError::Declarations)?;
        let bytes = self.inputs.get(file).cloned().flatten();
        Ok(Some(rust_toolchain(
            file,
            bytes.ok_or(StorageError::Declarations)?,
        )?))
    }

    /// Go requirements from the captured bytes; None when Go is disabled.
    pub fn go_requirements(&self) -> Result<Option<GoRequirements>, StorageError> {
        if !self.ecosystems.go {
            return Ok(None);
        }
        Ok(GoRequirements::read_with(|file, _| {
            self.inputs
                .get(file)
                .cloned()
                .ok_or_else(|| io::Error::other("source is not covered by the snapshot"))
        })?)
    }

    pub fn package_manager(
        &self,
    ) -> Result<Option<crate::package_manager::Declaration>, StorageError> {
        let Some(bytes) = self.inputs.get("package.json").and_then(Option::as_deref) else {
            return Ok(None);
        };
        let crate::node_discovery::UniqueJson(value) =
            serde_json::from_slice(bytes).map_err(|_| StorageError::Declarations)?;
        Ok(crate::package_manager::discover_package_manager(&value)?)
    }

    /// Commit a complete validated native candidate only if exact prior lock
    /// and source state still match. Conflicts never resolve/retry implicitly.
    /// The guard serializes setup writers, not arbitrary editors. Sources are
    /// revalidated after staging/flush immediately before promotion; later
    /// editor changes are ordinary declaration drift, not an atomic editor txn.
    pub fn commit(&self, candidate: &Lock) -> Result<WriteOutcome, StorageError> {
        self.commit_checked(candidate, || Ok(()))
    }

    fn matches(&self, guard: &WriterStorage) -> Result<bool, StorageError> {
        // Compare the pinned guard before reading its lock: equal bytes alone
        // cannot authorize a different repository, even when both locks are absent.
        Ok(guard.matches_root(&self.root_identity).map_err(|source| {
            crate::lock::io::StorageError::Io {
                operation: "matches",
                source,
            }
        })? && same_file::Handle::from_path(&self.root).map_err(|source| {
            crate::lock::io::StorageError::Io {
                operation: "matches",
                source,
            }
        })? == *self.root_identity
            && guard
                .read_lock()
                .map_err(|source| crate::lock::io::StorageError::Io {
                    operation: "matches",
                    source,
                })?
                == self.bytes
            && inputs(&self.root, self.ecosystems).map_err(|source| {
                crate::lock::io::StorageError::Io {
                    operation: "matches",
                    source,
                }
            })? == self.inputs)
    }

    /// Hold this writer guard through frozen preparation and inventory
    /// selection.
    pub fn guard(&self) -> Result<WriterStorage, StorageError> {
        let guard = WriterStorage::acquire(&self.root).map_err(|source| {
            crate::lock::io::StorageError::Io {
                operation: "guard",
                source,
            }
        })?;
        self.check_guard(&guard)?;
        Ok(guard)
    }

    pub fn check_guard(&self, guard: &WriterStorage) -> Result<(), StorageError> {
        if !self.matches(guard)? {
            return Err(StorageError::Conflict);
        }
        Ok(())
    }

    /// Read-only revalidation for frozen/no-lock transactions, without storage.
    pub fn ensure_current(&self) -> Result<(), StorageError> {
        if same_file::Handle::from_path(&self.root).map_err(|source| {
            crate::lock::io::StorageError::Io {
                operation: "ensure_current",
                source,
            }
        })? != *self.root_identity
            || read_optional(&self.root, LOCK_NAME, MAX_LOCK_BYTES).map_err(|source| {
                crate::lock::io::StorageError::Io {
                    operation: "ensure_current",
                    source,
                }
            })? != self.bytes
            || inputs(&self.root, self.ecosystems).map_err(|source| {
                crate::lock::io::StorageError::Io {
                    operation: "ensure_current",
                    source,
                }
            })? != self.inputs
        {
            return Err(StorageError::Conflict);
        }
        Ok(())
    }

    /// Advance only the intentional lock replacement, never recapture sources
    /// or root identity. A foreign lock (even with matching declarations)
    /// fails.
    pub fn after_publication(&self, candidate: &Lock) -> Result<Self, StorageError> {
        self.check_native_coverage(Some(candidate))?;
        if !candidate.matches_native(&self.native)? || !self.matches_additional(candidate) {
            return Err(StorageError::Conflict);
        }
        let mut published = self.clone();
        // An equivalent lock was left as is, so its exact bytes stay expected.
        let bytes = candidate.canonical_bytes()?;
        if !records(self.bytes.as_deref(), &bytes) {
            published.bytes = Some(bytes);
        }
        published.previous = Some(candidate.clone());
        published.guard()?;
        Ok(published)
    }

    pub(crate) fn check_native_coverage(
        &self,
        candidate: Option<&Lock>,
    ) -> Result<(), StorageError> {
        // Only canonical native IDs and these fixed input files are covered.
        // Refuse to publish or silently remove aliases/extra sources.
        let python = self.ecosystems.python;
        let covered = |file: &str| {
            SOURCES.iter().any(|(source, _)| file == *source)
                || (python && PYTHON_SOURCES.contains(&file))
                || (self.ecosystems.go && GO_SOURCES.iter().any(|(source, _)| file == *source))
        };
        for lock in candidate.into_iter().chain(self.previous.as_ref()) {
            if lock.tools().iter().any(|(id, tool)| {
                if tool.adapter == AdapterId::Artifact.as_str() {
                    return !additional::covered(id, tool);
                }
                id != &tool.adapter
                    || !AdapterId::parse(&tool.adapter).is_some_and(|id| NATIVE.contains(&id))
                    || (matches!(
                        AdapterId::parse(&tool.adapter),
                        Some(AdapterId::Uv | AdapterId::Python)
                    ) && !python)
                    || (tool.adapter == AdapterId::Go.as_str() && !self.ecosystems.go)
                    || tool
                        .declarations
                        .iter()
                        .any(|source| !covered(&source.file))
            }) {
                return Err(Error::Invalid(
                    "snapshot CAS does not cover this tool identity or source",
                )
                .into());
            }
        }
        Ok(())
    }

    /// Check caller-owned discovery/policy after waiting and after staging,
    /// including unchanged publication. The original source/lock CAS is
    /// retained.
    pub fn commit_checked(
        &self,
        candidate: &Lock,
        mut before_check: impl FnMut() -> io::Result<()>,
    ) -> Result<WriteOutcome, StorageError> {
        self.check_native_coverage(Some(candidate))?;
        if !candidate.matches_native(&self.native)? || !self.matches_additional(candidate) {
            return Err(
                Error::Invalid("candidate provenance does not match captured sources").into(),
            );
        }
        let bytes = candidate.canonical_bytes()?;
        self.ensure_current()?;
        before_check().map_err(|source| crate::lock::io::StorageError::Io {
            operation: "commit_checked",
            source,
        })?;
        let mut guard = WriterStorage::acquire(&self.root).map_err(|source| {
            crate::lock::io::StorageError::Io {
                operation: "commit_checked",
                source,
            }
        })?;
        before_check().map_err(|source| crate::lock::io::StorageError::Io {
            operation: "commit_checked",
            source,
        })?;
        if !self.matches(&guard)? {
            return Err(StorageError::Conflict);
        }
        if records(self.bytes.as_deref(), &bytes) {
            return Ok(WriteOutcome::Unchanged);
        }
        let mut conflict = false;
        let result = guard.replace_checked(&bytes, |guard| {
            before_check()?;
            if !self.matches(guard).map_err(io::Error::other)? {
                conflict = true;
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "setup snapshot changed",
                ));
            }
            Ok(())
        });
        if conflict {
            return Err(StorageError::Conflict);
        }
        result.map_err(|source| crate::lock::io::StorageError::Io {
            operation: "commit_checked",
            source,
        })?;
        Ok(WriteOutcome::Written)
    }
}

/// Additional tools come from the same captured root configuration and lock
/// bytes as the CAS, never from a separate read of current disk state.
fn project_additional(
    root: &Path,
    inputs: &Inputs,
    previous: Option<&Lock>,
) -> Result<additional::Projection, StorageError> {
    let mut configs = turborepo_types::CONFIG_FILES
        .iter()
        .filter_map(|file| Some((*file, inputs.get(file)?.as_deref()?)));
    match (configs.next(), configs.next()) {
        (None, _) => Ok(additional::Projection::default()),
        (Some((file, bytes)), None) => {
            additional::project(root, file, bytes, previous).ok_or(StorageError::Declarations)
        }
        // turbo rejects ambiguous root configuration.
        (Some(_), Some(_)) => Err(StorageError::Declarations),
    }
}

#[cfg(test)]
mod tests;
