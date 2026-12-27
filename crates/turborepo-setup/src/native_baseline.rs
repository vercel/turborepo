//! Clone-local resolution bookkeeping, never execution authorization. The
//! selection lives in the repository's user record; previous native
//! provenance is semantic data, not a replacement disk lock.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::{
    AdapterId, NodeRequirements,
    lock::{Installation, Lock, Snapshot},
    node_provision::NodePlan,
    package_manager::{self, Declaration, Manager},
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid or unsupported native resolution record")]
    Invalid,
    #[error(
        "unsupported native baseline gap at package.json#devEngines.runtime[{0}]; this record \
         format does not retain ignored non-Node runtime entries"
    )]
    RuntimeArrayGap(usize),
    #[error(transparent)]
    Storage(#[from] crate::lock::StorageError),
}

/// Validated bounded semantic data, never a capability.
pub struct NativeRecord {
    selection: Lock,
    /// The selection's canonical lock bytes, as the user record keeps them.
    bytes: Vec<u8>,
    node: NodeRequirements,
    manager: Option<Declaration>,
}

impl NativeRecord {
    /// Reject unsupported record provenance before resolution or writer/storage
    /// initialization. Uses captured declarations, never rereads raw manifests.
    pub fn preflight(snapshot: &Snapshot) -> Result<(), Error> {
        snapshot.ensure_current()?;
        if !snapshot
            .declarations()
            .contains_key(AdapterId::Node.as_str())
            || snapshot.declarations().keys().any(|id| {
                !matches!(
                    AdapterId::parse(id),
                    Some(AdapterId::Node | AdapterId::Npm | AdapterId::Pnpm)
                )
            })
        {
            return Err(Error::Invalid);
        }
        let (_, manager) = provenance(snapshot.declarations())?;
        if let Some(manager) = manager {
            validated(crate::js_resolution::exact_manager(&manager))?;
            if manager
                .package_manager
                .iter()
                .chain(&manager.dev_engines)
                .any(|r| {
                    r.integrity
                        .as_ref()
                        .is_some_and(|pin| pin.algorithm != "sha256")
                })
            {
                return Err(Error::Invalid);
            }
        }
        snapshot.ensure_current()?;
        Ok(())
    }

    pub fn from_snapshot(snapshot: &Snapshot, selection: &Lock) -> Result<Self, Error> {
        snapshot.ensure_current()?;
        if !validated(selection.matches_native(snapshot.declarations()))? {
            return Err(Error::Invalid);
        }
        let native = Self::decode(&validated(selection.canonical_bytes())?)?;
        snapshot.ensure_current()?;
        Ok(native)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn selection(&self) -> &Lock {
        &self.selection
    }
    pub fn node_requirements(&self) -> &NodeRequirements {
        &self.node
    }
    pub fn package_manager(&self) -> Option<&Declaration> {
        self.manager.as_ref()
    }

    /// The selection a user record holds, validated as strictly as setup
    /// produced it.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let selection = validated(Lock::parse(bytes))?;
        if validated(selection.canonical_bytes())? != bytes
            || !selection.tools().contains_key(AdapterId::Node.as_str())
            || selection.tools().iter().any(|(id, tool)| {
                id != &tool.adapter
                    || !matches!(
                        AdapterId::parse(id),
                        Some(AdapterId::Node | AdapterId::Npm | AdapterId::Pnpm)
                    )
            })
        {
            return Err(Error::Invalid);
        }
        let declarations = selection
            .tools()
            .iter()
            .map(|(id, tool)| (id.clone(), tool.declarations.clone()))
            .collect();
        let (node, manager) = provenance(&declarations)?;
        let tool = &selection.tools()[AdapterId::Node.as_str()];
        let version = validated(semver::Version::parse(&tool.version))?;
        if !node.matches_locked_version(&version) {
            return Err(Error::Invalid);
        }
        let Installation::Managed { artifacts } = &tool.installation else {
            return Err(Error::Invalid);
        };
        for platform in artifacts.keys() {
            validated(NodePlan::from_lock(&selection, *platform))?;
        }
        if let Some(manager) = &manager {
            let id = match manager.manager {
                Manager::Pnpm => AdapterId::Pnpm.as_str(),
                Manager::Npm => AdapterId::Npm.as_str(),
                _ => return Err(Error::Invalid),
            };
            let tool = selection.tools().get(id).ok_or(Error::Invalid)?;
            if selection.tools().len() != 2
                || validated(crate::js_resolution::exact_manager(manager))? != tool.version
            {
                return Err(Error::Invalid);
            }
            match &tool.installation {
                // Node-bundled npm is bound to Node's own bytes; NpmPlan checks
                // that binding wherever a platform is selected.
                Installation::Bundled { owner }
                    if id == AdapterId::Npm.as_str() && owner == AdapterId::Node.as_str() => {}
                Installation::Managed { .. } => {
                    validated(crate::js_resolution::validate_registry(tool, manager))?;
                }
                _ => return Err(Error::Invalid),
            }
            // SHA-512 cannot be proven from archive SHA-256 bookkeeping. Never
            // invent byte-verification evidence for an unsupported record.
            if manager
                .package_manager
                .iter()
                .chain(&manager.dev_engines)
                .any(|r| {
                    r.integrity
                        .as_ref()
                        .is_some_and(|pin| pin.algorithm != "sha256")
                })
            {
                return Err(Error::Invalid);
            }
        }
        Ok(Self {
            selection,
            bytes: bytes.to_vec(),
            node,
            manager,
        })
    }
}

// Reconstruct only native declaration fields, never raw manifests, secrets or
// disk inputs. Existing discovery revalidates grammar, OR/onFail and integrity;
// exact provenance round-trip rejects invented fields, normalization and holes.
fn provenance(
    declarations: &crate::lock::DeclarationMap,
) -> Result<(NodeRequirements, Option<Declaration>), Error> {
    let mut manifest = json!({});
    let mut files = BTreeMap::new();
    for (id, sources) in declarations {
        for source in sources {
            if id == AdapterId::Node.as_str()
                && matches!(source.file.as_str(), ".nvmrc" | ".node-version")
                && source.field.is_none()
            {
                files.insert(
                    source.file.clone(),
                    source.request.clone().ok_or(Error::Invalid)?,
                );
                continue;
            }
            if source.file != "package.json" {
                return Err(Error::Invalid);
            }
            let field = source.field.as_deref().ok_or(Error::Invalid)?;
            if id == AdapterId::Node.as_str() {
                if field == "engines.node" {
                    put(&mut manifest, &["engines", "node"], json!(source.request))?;
                } else {
                    let rest = field
                        .strip_prefix("devEngines.runtime")
                        .ok_or(Error::Invalid)?;
                    let (mut path, suffix) = if let Some(rest) = rest.strip_prefix('[') {
                        let (index, suffix) = rest.split_once(']').ok_or(Error::Invalid)?;
                        (vec!["devEngines", "runtime", index], suffix)
                    } else {
                        (vec!["devEngines", "runtime"], rest)
                    };
                    put(
                        &mut manifest,
                        &[path.clone(), vec!["name"]].concat(),
                        json!("node"),
                    )?;
                    match (suffix, &source.request) {
                        ("", None) => {}
                        (".version" | ".onFail", Some(request)) => {
                            path.push(&suffix[1..]);
                            put(&mut manifest, &path, json!(request))?;
                        }
                        _ => return Err(Error::Invalid),
                    }
                }
            } else {
                let path: Vec<_> = field
                    .strip_prefix('/')
                    .ok_or(Error::Invalid)?
                    .split('/')
                    .collect();
                // Round-trip below also rejects unrelated/unknown pointers.
                put(&mut manifest, &path, json!(source.request))?;
            }
        }
    }
    if let Some(entries) = manifest
        .pointer("/devEngines/runtime")
        .and_then(Value::as_array)
        && let Some(index) = entries.iter().position(Value::is_null)
    {
        return Err(Error::RuntimeArrayGap(index));
    }
    let text = validated(serde_json::to_string(&manifest))?;
    files.insert("package.json".into(), text.clone());
    let actual = validated(crate::lock::probe_native_with(
        Default::default(),
        |file, _| Ok(files.get(file).map(|s| s.as_bytes().to_vec())),
    ))?;
    if actual.len() != declarations.len()
        || actual.iter().any(|(id, sources)| {
            declarations.get(id).is_none_or(|expected| {
                expected.len() != sources.len()
                    || sources.iter().any(|source| !expected.contains(source))
            })
        })
    {
        return Err(Error::Invalid);
    }
    let node = validated(NodeRequirements::from_sources(
        Some(&text),
        files.get(".nvmrc").map(String::as_str),
        files.get(".node-version").map(String::as_str),
    ))?;
    let manager = validated(package_manager::discover_package_manager(&manifest))?;
    Ok((node, manager))
}

// Keep untrusted schema/adapter diagnostics opaque; retain CAS errors
// separately.
fn validated<T, E>(result: Result<T, E>) -> Result<T, Error> {
    result.map_err(|_| Error::Invalid)
}

fn put(value: &mut Value, path: &[&str], leaf: Value) -> Result<(), Error> {
    let Some((key, tail)) = path.split_first() else {
        if !value.is_null() && *value != leaf {
            return Err(Error::Invalid);
        }
        *value = leaf;
        return Ok(());
    };
    let child = if key.bytes().all(|b| b.is_ascii_digit()) {
        let index: usize = validated(key.parse())?;
        if index >= 64 || index.to_string() != *key {
            return Err(Error::Invalid);
        }
        if value.is_null() {
            *value = json!([]);
        }
        let array = value.as_array_mut().ok_or(Error::Invalid)?;
        array.resize(array.len().max(index + 1), Value::Null);
        &mut array[index]
    } else {
        if value.is_null() {
            *value = json!({});
        }
        value
            .as_object_mut()
            .ok_or(Error::Invalid)?
            .entry(*key)
            .or_insert(Value::Null)
    };
    put(child, tail, leaf)
}

#[cfg(all(test, unix))]
mod tests;
