//! Narrow only Rust sources with known owners. Cargo's ordinary crate globs
//! still cover manifests, fixtures, generated inputs and unclassified files.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
};

use turborepo_repository::{
    native_tasks::ScopeNativeTasks, task_contracts::VariantInputExclusions,
};
use turborepo_trace_core::{AnalyzeInput, Externals, RefFlags, RefKind, Tracer, UncertaintyKind};
use turborepo_trace_lang_rust::{RustLanguage, build_script_inputs};

use crate::metadata::{MetadataPackage, metadata_path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Owner {
    Shared,
    Unit,
    Integration,
    Example,
    Doc,
}

impl Owner {
    fn for_task(task: &str) -> Option<Self> {
        match task {
            "test:unit" | "test:lib" => Some(Self::Unit),
            "test:integration" => Some(Self::Integration),
            "test:examples" => Some(Self::Example),
            "test:doc" => Some(Self::Doc),
            _ if task.starts_with("test:bin:") => Some(Self::Unit),
            _ if task.starts_with("test:integration:") => Some(Self::Integration),
            _ => None,
        }
    }
}

/// Cargo configuration can set rustflags, including escaped TOML values.
/// Treat any such configuration conservatively: decode the TOML and fall back
/// to broad crate inputs when the configuration cannot be interpreted.
fn cargo_config_sets_rustflags(root: &Path) -> bool {
    fn has_test_cfg(flags: &str) -> bool {
        let compact: String = flags
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '(' | ')' | '='))
            .collect::<String>()
            .to_ascii_lowercase();
        compact.contains("--cfgtest")
            || compact.contains("cfg(test)")
            || compact.contains("cfg=test")
    }
    fn strings(value: &toml::Value, out: &mut Vec<String>) {
        match value {
            toml::Value::String(value) => out.push(value.clone()),
            toml::Value::Array(values) => {
                for value in values {
                    strings(value, out);
                }
            }
            _ => {}
        }
    }
    fn has_rustflags(value: &toml::Value) -> bool {
        match value {
            toml::Value::Table(table) => table.iter().any(|(key, value)| {
                let key = key.to_ascii_lowercase();
                if key.contains("rustflags") || key.contains("rustdocflags") {
                    let mut flags = Vec::new();
                    strings(value, &mut flags);
                    has_test_cfg(&flags.join(" "))
                } else {
                    has_rustflags(value)
                }
            }),
            _ => false,
        }
    }
    [".cargo/config.toml", ".cargo/config"]
        .into_iter()
        .filter_map(|config| std::fs::read_to_string(root.join(config)).ok())
        .any(|contents| match contents.parse::<toml::Value>() {
            Ok(value) => has_rustflags(&value),
            Err(_) => true,
        })
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Sources {
    roots: Vec<(PathBuf, Owner)>,
    scripts: Vec<(PathBuf, PathBuf)>,
}

impl Sources {
    pub(super) fn from_packages(
        root: &turbopath::AbsoluteSystemPath,
        packages: &[MetadataPackage],
    ) -> Self {
        let mut sources = Self::default();
        for package in packages {
            let Some(manifest) = metadata_path(&package.manifest_path) else {
                return Self::default();
            };
            let Some(dir) = manifest.as_std_path().parent() else {
                return Self::default();
            };
            for target in &package.targets {
                let Some(path) = target.src_path.as_deref().and_then(metadata_path) else {
                    return Self::default();
                };
                if !root.contains(&path)
                    || path
                        .as_std_path()
                        .components()
                        .any(|part| part == std::path::Component::ParentDir)
                {
                    return Self::default();
                }
                let path = path.as_std_path().to_owned();
                let owner = match target.kind.as_slice() {
                    [kind] if kind == "test" => Owner::Integration,
                    [kind] if kind == "example" => Owner::Example,
                    [kind] if kind == "custom-build" => {
                        sources.scripts.push((dir.to_owned(), path.clone()));
                        Owner::Shared
                    }
                    _ => Owner::Shared,
                };
                sources.roots.push((path, owner));
            }
        }
        sources
    }

    pub(super) fn exclusions(
        &self,
        root: &Path,
        tasks: &ScopeNativeTasks,
        environment: &turborepo_repository::toolchain::TaskIOEnvironment,
    ) -> VariantInputExclusions {
        // Build scripts can emit arbitrary compiler cfgs (including cfg(test))
        // for the library consumed by integration tests; keep broad inputs
        // unless those cfgs are soundly modeled.
        if self.roots.is_empty() || !self.scripts.is_empty() {
            return BTreeMap::new();
        }
        // RUSTFLAGS can enable cfg(test) for integration builds, making
        // test-gated modules part of their compiled library.
        if environment.iter().any(|(name, value)| {
            name.contains("RUSTFLAGS")
                && (value.contains("cfg(test)")
                    || value.contains("cfg=test")
                    || value
                        .split(|c: char| c.is_whitespace() || c == '\x1f')
                        .collect::<Vec<_>>()
                        .windows(2)
                        .any(|pair| pair[0] == "--cfg" && pair[1] == "test"))
        }) || cargo_config_sets_rustflags(root)
        {
            return BTreeMap::new();
        }
        let Ok(tracer) = Tracer::builder()
            .base(root)
            .cwd(root)
            .confined(true)
            .all_targets(true)
            .externals(Externals::Stop)
            .language(RustLanguage::new())
            .build()
        else {
            return BTreeMap::new();
        };
        let Some(files) = self.owners(root, &tracer) else {
            return BTreeMap::new();
        };
        let mut result = VariantInputExclusions::new();
        let mut groups = BTreeMap::<Owner, std::sync::Arc<[String]>>::new();
        for task in tasks.tasks() {
            if !task.command().is_some_and(|c| c.expansion_parent.is_some()) {
                continue;
            }
            let Some(owner) = Owner::for_task(task.name()) else {
                continue;
            };
            let excluded = groups.entry(owner).or_insert_with(|| {
                // Doctests can consume sources from documentation comments
                // that the tracer does not index; keep doctest inputs broad.
                if owner == Owner::Doc {
                    return std::sync::Arc::from([]);
                }
                files
                    .iter()
                    .filter(|(_, owners)| !owners.contains(&owner))
                    .map(|(file, _)| format!("!{file}"))
                    .collect()
            });
            result.insert(task.name().to_owned(), excluded.clone());
        }
        result
    }

    fn owners(&self, root: &Path, tracer: &Tracer) -> Option<BTreeMap<String, BTreeSet<Owner>>> {
        // The analyzer confines resolved edges, but initial target paths
        // come from manifests and could themselves point through symlinks.
        let canonical_root = dunce::canonicalize(root).ok()?;
        for (path, _) in &self.roots {
            let expected = canonical_root.join(path.strip_prefix(root).ok()?);
            if dunce::canonicalize(path).ok()? != expected {
                return None;
            }
        }
        let mut protected = Vec::new();
        for (dir, script) in &self.scripts {
            let inputs =
                build_script_inputs(&std::fs::read(script).ok()?, script, tracer.options());
            if !inputs.declares_inputs {
                protected.push(dir.clone());
            }
            for input in inputs.rerun_if_changed {
                let path = dir.join(input.spec.as_literal()?);
                protected.push(turborepo_trace_core::fs::normalize(&path));
            }
        }
        let mut pending = self.roots.clone();
        let mut seen = HashMap::<PathBuf, BTreeSet<Owner>>::new();
        let mut edges = HashMap::<PathBuf, Vec<(PathBuf, bool)>>::new();
        while !pending.is_empty() {
            let mut frontier = Vec::new();
            let mut inputs = Vec::new();
            for (path, owner) in pending.drain(..) {
                let owners = seen.entry(path.clone()).or_default();
                if !owners.insert(owner) {
                    continue;
                }
                if owners.len() == 1 {
                    inputs.push(AnalyzeInput {
                        path: path.clone(),
                        cached: None,
                    });
                }
                frontier.push((path, owner));
            }
            for file in tracer.analyze(inputs) {
                if file.read_error.is_some() || !file.extraction?.diagnostics.is_empty() {
                    return None;
                }
                let next = edges.entry(file.path).or_default();
                for link in file.edges {
                    if matches!(link.edge.kind, RefKind::Manifest | RefKind::Package) {
                        continue;
                    }
                    // An unresolved or truncated embed/read could consume any
                    // source in the crate. Keep the default globs instead of
                    // narrowing inputs under a guess.
                    if matches!(
                        link.edge.kind,
                        RefKind::Embed | RefKind::FsRead | RefKind::FsReadDir | RefKind::Mod
                    ) && link.edge.uncertainty.as_ref().is_some_and(|uncertainty| {
                        matches!(
                            uncertainty.kind,
                            UncertaintyKind::PatternTooBroad | UncertaintyKind::CwdDependent
                        )
                    }) {
                        return None;
                    }
                    if link.succ.is_empty()
                        && matches!(
                            link.edge.kind,
                            RefKind::Embed | RefKind::FsRead | RefKind::FsReadDir | RefKind::Mod
                        )
                    {
                        return None;
                    }
                    // Cargo already supplied all crate roots. Only a module
                    // edge proves ownership. An embed or a runtime read can
                    // make a seemingly private source a shared fixture.
                    for id in link.succ {
                        let path = tracer.path_of(id);
                        if !path.starts_with(root) {
                            continue;
                        }
                        if path.extension().is_none_or(|ext| ext != "rs") {
                            // A #[path] module is Rust source even without a .rs
                            // extension. include! can splice a non-.rs file that
                            // reaches Rust sources; keep default inputs rather
                            // than narrowing under a partial traversal. Literal
                            // data embeds and runtime reads cannot splice Rust
                            // modules, so ordinary fixtures keep isolation.
                            if link.edge.kind == RefKind::Mod {
                                return None;
                            }
                            if link.edge.kind == RefKind::Embed
                                && std::fs::read_to_string(path).is_ok_and(|contents| {
                                    contents.lines().any(|line| {
                                        let line = line.trim_start();
                                        line.starts_with("mod ")
                                            || line.starts_with("pub mod ")
                                            || line.starts_with("include!")
                                            || line.starts_with("#[path")
                                            || line.contains("include!(")
                                    })
                                })
                            {
                                return None;
                            }
                            continue;
                        }
                        if link.edge.kind == RefKind::Mod
                            && link.links.is_empty()
                            && link.edge.uncertainty.is_none()
                        {
                            next.push((
                                path.to_path_buf(),
                                link.edge.flags.contains(RefFlags::TEST),
                            ));
                        } else {
                            pending.push((path.to_path_buf(), Owner::Shared));
                        }
                    }
                }
            }
            for (path, owner) in frontier {
                for (child, test_only) in edges.get(&path)? {
                    let role = if *test_only && owner == Owner::Shared {
                        Owner::Unit
                    } else {
                        owner
                    };
                    pending.push((child.clone(), role));
                }
            }
        }
        let mut result = BTreeMap::new();
        for (path, owners) in seen {
            if owners.contains(&Owner::Shared) || protected.iter().any(|dir| path.starts_with(dir))
            {
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .ok()?
                .to_str()?
                .replace(std::path::MAIN_SEPARATOR, "/");
            // Never let a filename become a glob that excludes other files.
            if relative
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
            {
                result.insert(relative, owners);
            }
        }
        Some(result)
    }
}
