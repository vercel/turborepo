//! Same-revision parity verification between the full workspace Cargo unit
//! graph and a proposed narrowed invocation.
//!
//! Unlike `cargo/base.rs` (which compares base vs. head manifests to decide
//! whether a commit changed features), this module compares two Cargo unit
//! graphs at the same revision before allowing `--exclude`, `--test`, or
//! `--lib` to narrow the Cargo build graph.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

use super::{CargoSelection, CargoTests, Unit, UnitGraph, cargo_relative};

const MAX_UNITS_VISITED: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(super) enum ParityError {
    #[error("unsupported or empty Cargo unit graph")]
    InvalidGraph,
    #[error("Cargo unit graph exceeded node budget")]
    GraphTooLarge,
    #[error("Cargo unit graph contains a dependency cycle")]
    Cycle,
    #[error("Cargo unit is missing profile metadata")]
    MissingProfile,
    #[error("Cargo root package is missing from workspace metadata")]
    UnknownRootPackage,
    #[error("proposed Cargo build has no expected roots to retain")]
    NoExpectedRoots,
    #[error("proposed Cargo build dropped an expected test root")]
    MissingExpectedRoot,
    #[error("proposed Cargo build changed a retained root or its transitive closure")]
    ClosureMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum NormalizedSource {
    Workspace(String),
    External(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum NormalizedPkgId {
    Path {
        source: NormalizedSource,
        fragment: Option<String>,
    },
    Opaque(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum CanonicalValue {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(String),
    String(String),
    Array(Vec<CanonicalValue>),
    Object(BTreeMap<String, CanonicalValue>),
}

impl CanonicalValue {
    fn from_json(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(v) => Self::Bool(*v),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int(i)
                } else if let Some(u) = n.as_u64() {
                    Self::Uint(u)
                } else {
                    Self::Float(n.to_string())
                }
            }
            serde_json::Value::String(s) => Self::String(s.clone()),
            serde_json::Value::Array(items) => {
                Self::Array(items.iter().map(Self::from_json).collect())
            }
            serde_json::Value::Object(map) => Self::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), Self::from_json(v)))
                    .collect(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct NormalizedTarget {
    source: NormalizedSource,
    name: String,
    kind: Vec<String>,
    crate_types: Vec<String>,
    edition: Option<String>,
    doc: Option<bool>,
    doctest: Option<bool>,
    test: Option<bool>,
    required_features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct DependencyEdge {
    extern_crate_name: Option<String>,
    public: bool,
    noprelude: bool,
    nounused: bool,
    unit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct UnitSignature {
    pkg_id: NormalizedPkgId,
    target: NormalizedTarget,
    mode: String,
    profile: CanonicalValue,
    platform: Option<String>,
    features: BTreeSet<String>,
    dependencies: BTreeSet<DependencyEdge>,
}

#[derive(Default)]
struct UnitInterner {
    signatures: HashMap<UnitSignature, usize>,
}

impl UnitInterner {
    fn intern_roots(&mut self, graph: &UnitGraph, root: &Path) -> Result<Vec<usize>, ParityError> {
        if graph.version != 1 || graph.roots.is_empty() {
            return Err(ParityError::InvalidGraph);
        }
        let mut memo = vec![None; graph.units.len()];
        let mut state = vec![0u8; graph.units.len()]; // 0 = unvisited, 1 = visiting, 2 = done
        let mut remaining = MAX_UNITS_VISITED;
        let mut stack = Vec::new();

        for &root_idx in &graph.roots {
            if root_idx >= graph.units.len() {
                return Err(ParityError::InvalidGraph);
            }
            if state[root_idx] == 2 {
                continue;
            }
            stack.push((root_idx, false));
            while let Some((idx, expanded)) = stack.pop() {
                remaining = remaining.checked_sub(1).ok_or(ParityError::GraphTooLarge)?;
                if expanded {
                    let unit = graph.units.get(idx).ok_or(ParityError::InvalidGraph)?;
                    let sig = build_signature(unit, root, &memo)?;
                    let next_id = self.signatures.len();
                    let id = *self.signatures.entry(sig).or_insert(next_id);
                    memo[idx] = Some(id);
                    state[idx] = 2;
                    continue;
                }
                match state[idx] {
                    2 => continue,
                    1 => return Err(ParityError::Cycle),
                    _ => {}
                }
                state[idx] = 1;
                stack.push((idx, true));
                let unit = graph.units.get(idx).ok_or(ParityError::InvalidGraph)?;
                for dep in &unit.dependencies {
                    if dep.index >= graph.units.len() {
                        return Err(ParityError::InvalidGraph);
                    }
                    match state[dep.index] {
                        2 => {}
                        1 => return Err(ParityError::Cycle),
                        _ => stack.push((dep.index, false)),
                    }
                }
            }
        }

        graph
            .roots
            .iter()
            .map(|&idx| {
                memo.get(idx)
                    .copied()
                    .flatten()
                    .ok_or(ParityError::InvalidGraph)
            })
            .collect()
    }
}

fn normalize_source(src_path: &str, root: &Path) -> NormalizedSource {
    let normalized = turborepo_trace_core::fs::normalize(Path::new(src_path));
    if let Some(rel) = cargo_relative(&normalized, root) {
        NormalizedSource::Workspace(turborepo_trace_core::fs::graph_path(rel).into_owned())
    } else {
        NormalizedSource::External(
            turborepo_trace_core::fs::graph_path(dunce::simplified(&normalized)).into_owned(),
        )
    }
}

fn normalize_pkg_id(pkg_id: &str, root: &Path) -> NormalizedPkgId {
    if let Some(rest) = pkg_id.strip_prefix("path+file://") {
        let (raw_path, fragment) = match rest.split_once('#') {
            Some((path, frag)) => (path, Some(frag.to_owned())),
            None => (rest, None),
        };
        // File URIs on Windows encode drive paths as `/C:/...`.
        let path_text = if raw_path.as_bytes().first() == Some(&b'/')
            && raw_path
                .as_bytes()
                .get(1)
                .is_some_and(u8::is_ascii_alphabetic)
            && raw_path.as_bytes().get(2) == Some(&b':')
        {
            &raw_path[1..]
        } else {
            raw_path
        };
        NormalizedPkgId::Path {
            source: normalize_source(path_text, root),
            fragment,
        }
    } else {
        NormalizedPkgId::Opaque(pkg_id.to_owned())
    }
}

fn build_signature(
    unit: &Unit,
    root: &Path,
    memo: &[Option<usize>],
) -> Result<UnitSignature, ParityError> {
    let profile_json = unit.profile.as_ref().ok_or(ParityError::MissingProfile)?;
    if !profile_json.is_object() {
        return Err(ParityError::MissingProfile);
    }
    let profile = CanonicalValue::from_json(profile_json);

    let target = NormalizedTarget {
        source: normalize_source(&unit.target.src_path, root),
        name: unit.target.name.clone(),
        kind: unit.target.kind.clone(),
        crate_types: unit.target.crate_types.clone(),
        edition: unit.target.edition.clone(),
        doc: unit.target.doc,
        doctest: unit.target.doctest,
        test: unit.target.test,
        required_features: unit.target.required_features.clone(),
    };

    let mut dependencies = BTreeSet::new();
    for dep in &unit.dependencies {
        let child_id = memo
            .get(dep.index)
            .copied()
            .flatten()
            .ok_or(ParityError::InvalidGraph)?;
        dependencies.insert(DependencyEdge {
            extern_crate_name: dep.extern_crate_name.clone(),
            public: dep.public,
            noprelude: dep.noprelude,
            nounused: dep.nounused,
            unit: child_id,
        });
    }

    Ok(UnitSignature {
        pkg_id: normalize_pkg_id(&unit.pkg_id, root),
        target,
        mode: unit.mode.clone(),
        profile,
        platform: unit.platform.clone(),
        features: unit.features.clone(),
        dependencies,
    })
}

/// Verify that every retained root in `proposed` has an identical normalized
/// unit signature and transitive closure in `full`, and that every root
/// expected for `selection` is present in `proposed`.
pub(super) fn verify(
    full: &UnitGraph,
    proposed: &UnitGraph,
    root: &Path,
    members: &HashMap<String, String>,
    selection: &CargoSelection,
) -> Result<(), ParityError> {
    let mut interner = UnitInterner::default();
    let full_ids = interner.intern_roots(full, root)?;
    let proposed_ids = interner.intern_roots(proposed, root)?;

    let mut full_counts = BTreeMap::<usize, usize>::new();
    for &id in &full_ids {
        *full_counts.entry(id).or_default() += 1;
    }

    let mut proposed_counts = BTreeMap::<usize, usize>::new();
    for &id in &proposed_ids {
        *proposed_counts.entry(id).or_default() += 1;
    }

    for (&id, &count) in &proposed_counts {
        if full_counts.get(&id).copied().unwrap_or(0) < count {
            return Err(ParityError::ClosureMismatch);
        }
    }

    let all_integration = !selection.packages.is_empty()
        && selection
            .packages
            .values()
            .all(|tests| matches!(tests, CargoTests::Integration(_)));
    let all_lib_no_doctests = !selection.packages.is_empty()
        && selection
            .packages
            .values()
            .all(|tests| matches!(tests, CargoTests::Library { doctests: false }));

    let mut expected_counts = BTreeMap::<usize, usize>::new();
    for (&root_idx, &id) in full.roots.iter().zip(&full_ids) {
        let unit = full.units.get(root_idx).ok_or(ParityError::InvalidGraph)?;
        let Some(pkg_name) = members.get(&unit.pkg_id) else {
            return Err(ParityError::UnknownRootPackage);
        };
        let Some(tests) = selection.packages.get(pkg_name) else {
            continue;
        };
        let expected = match tests {
            CargoTests::Package => true,
            CargoTests::Integration(names) if all_integration => {
                unit.mode == "test"
                    && unit.target.kind == ["test"]
                    && names.contains(&unit.target.name)
            }
            CargoTests::Integration(_) => true,
            CargoTests::Library { doctests: false } if all_lib_no_doctests => {
                unit.mode == "test" && unit.target.kind == ["lib"]
            }
            CargoTests::Library { .. } => true,
        };
        if expected {
            *expected_counts.entry(id).or_default() += 1;
        }
    }

    if expected_counts.is_empty() {
        return Err(ParityError::NoExpectedRoots);
    }

    for (&id, &count) in &expected_counts {
        if proposed_counts.get(&id).copied().unwrap_or(0) < count {
            return Err(ParityError::MissingExpectedRoot);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn profile() -> Value {
        json!({
            "name": "test",
            "opt_level": "0",
            "lto": "false",
            "codegen_units": null,
            "debuginfo": 2,
            "split_debuginfo": null,
            "debug_assertions": true,
            "overflow_checks": true,
            "rpath": false,
            "incremental": false,
            "panic": "unwind",
            "strip": {"resolved": {"Named": "debuginfo"}},
            "codegen_backend": null
        })
    }

    fn unit(
        pkg_id: &str,
        name: &str,
        kind: &[&str],
        src_path: &str,
        mode: &str,
        features: &[&str],
        deps: Vec<Value>,
    ) -> Value {
        json!({
            "pkg_id": pkg_id,
            "target": {
                "name": name,
                "kind": kind,
                "crate_types": ["lib"],
                "edition": "2021",
                "doc": true,
                "doctest": true,
                "test": true,
                "src_path": src_path
            },
            "profile": profile(),
            "platform": null,
            "mode": mode,
            "features": features,
            "dependencies": deps
        })
    }

    fn parse(v: Value) -> UnitGraph {
        serde_json::from_value(v).expect("valid synthetic unit graph")
    }

    fn base_members() -> HashMap<String, String> {
        HashMap::from([
            (
                "path+file:///repo/client#client@0.1.0".to_owned(),
                "client".to_owned(),
            ),
            (
                "path+file:///repo/provider#provider@0.1.0".to_owned(),
                "provider".to_owned(),
            ),
        ])
    }

    fn client_selection() -> CargoSelection {
        CargoSelection {
            packages: BTreeMap::from([("client".to_owned(), CargoTests::Package)]),
            ..Default::default()
        }
    }

    fn sample_pair(proposed_common_override: impl FnOnce(&mut Value)) -> (UnitGraph, UnitGraph) {
        let common_full = unit(
            "path+file:///common#common@0.1.0",
            "common",
            &["lib"],
            "/common/src/lib.rs",
            "build",
            &["extra"],
            vec![],
        );
        let mut common_proposed = common_full.clone();
        proposed_common_override(&mut common_proposed);

        let full = parse(json!({
            "version": 1,
            "roots": [0, 1],
            "units": [
                unit(
                    "path+file:///repo/client#client@0.1.0",
                    "client",
                    &["lib"],
                    "/repo/client/src/lib.rs",
                    "test",
                    &[],
                    vec![json!({
                        "index": 2,
                        "extern_crate_name": "common_alias",
                        "public": false,
                        "noprelude": false,
                        "nounused": false
                    })]
                ),
                unit(
                    "path+file:///repo/provider#provider@0.1.0",
                    "provider",
                    &["lib"],
                    "/repo/provider/src/lib.rs",
                    "test",
                    &[],
                    vec![json!({
                        "index": 2,
                        "extern_crate_name": "common",
                        "public": false,
                        "noprelude": false,
                        "nounused": false
                    })]
                ),
                common_full
            ]
        }));
        let proposed = parse(json!({
            "version": 1,
            "roots": [0],
            "units": [
                unit(
                    "path+file:///repo/client#client@0.1.0",
                    "client",
                    &["lib"],
                    "/repo/client/src/lib.rs",
                    "test",
                    &[],
                    vec![json!({
                        "index": 1,
                        "extern_crate_name": "common_alias",
                        "public": false,
                        "noprelude": false,
                        "nounused": false
                    })]
                ),
                common_proposed
            ]
        }));
        (full, proposed)
    }

    #[test]
    fn identical_retained_closure_passes() {
        let (full, proposed) = sample_pair(|_| {});
        assert_eq!(
            verify(
                &full,
                &proposed,
                Path::new("/repo"),
                &base_members(),
                &client_selection()
            ),
            Ok(())
        );
    }

    #[test]
    fn rejects_feature_loss_in_dependency_closure() {
        let (full, proposed) = sample_pair(|u| {
            u["features"] = json!([]);
        });
        assert_eq!(
            verify(
                &full,
                &proposed,
                Path::new("/repo"),
                &base_members(),
                &client_selection()
            ),
            Err(ParityError::ClosureMismatch)
        );
    }

    #[test]
    fn rejects_profile_mismatch_in_closure() {
        let (full, proposed) = sample_pair(|u| {
            u["profile"]["opt_level"] = json!("3");
        });
        assert_eq!(
            verify(
                &full,
                &proposed,
                Path::new("/repo"),
                &base_members(),
                &client_selection()
            ),
            Err(ParityError::ClosureMismatch)
        );
    }

    #[test]
    fn rejects_platform_mismatch_in_closure() {
        let (full, proposed) = sample_pair(|u| {
            u["platform"] = json!("x86_64-unknown-linux-gnu");
        });
        assert_eq!(
            verify(
                &full,
                &proposed,
                Path::new("/repo"),
                &base_members(),
                &client_selection()
            ),
            Err(ParityError::ClosureMismatch)
        );
    }

    #[test]
    fn rejects_mode_mismatch_in_closure() {
        let (full, proposed) = sample_pair(|u| {
            u["mode"] = json!("run-custom-build");
        });
        assert_eq!(
            verify(
                &full,
                &proposed,
                Path::new("/repo"),
                &base_members(),
                &client_selection()
            ),
            Err(ParityError::ClosureMismatch)
        );
    }

    #[test]
    fn rejects_target_and_source_mismatch_in_closure() {
        let (full, proposed) = sample_pair(|u| {
            u["target"]["src_path"] = json!("/other/src/lib.rs");
        });
        assert_eq!(
            verify(
                &full,
                &proposed,
                Path::new("/repo"),
                &base_members(),
                &client_selection()
            ),
            Err(ParityError::ClosureMismatch)
        );

        let (full, proposed) = sample_pair(|u| {
            u["target"]["edition"] = json!("2024");
        });
        assert_eq!(
            verify(
                &full,
                &proposed,
                Path::new("/repo"),
                &base_members(),
                &client_selection()
            ),
            Err(ParityError::ClosureMismatch)
        );
    }

    #[test]
    fn rejects_renamed_edge_drift() {
        let (full, mut proposed) = sample_pair(|_| {});
        proposed.units[0].dependencies[0].extern_crate_name = Some("different_alias".to_owned());
        assert_eq!(
            verify(
                &full,
                &proposed,
                Path::new("/repo"),
                &base_members(),
                &client_selection()
            ),
            Err(ParityError::ClosureMismatch)
        );
    }

    #[test]
    fn rejects_missing_profile_fail_closed() {
        let (full, mut proposed) = sample_pair(|_| {});
        proposed.units[1].profile = None;
        assert_eq!(
            verify(
                &full,
                &proposed,
                Path::new("/repo"),
                &base_members(),
                &client_selection()
            ),
            Err(ParityError::MissingProfile)
        );
    }

    #[test]
    fn rejects_dropped_expected_root() {
        let full = parse(json!({
            "version": 1,
            "roots": [0, 1],
            "units": [
                unit(
                    "path+file:///repo/client#client@0.1.0",
                    "client",
                    &["lib"],
                    "/repo/client/src/lib.rs",
                    "test",
                    &[],
                    vec![]
                ),
                unit(
                    "path+file:///repo/client#client@0.1.0",
                    "client",
                    &["lib"],
                    "/repo/client/src/lib.rs",
                    "doctest",
                    &[],
                    vec![]
                )
            ]
        }));
        let proposed = parse(json!({
            "version": 1,
            "roots": [0],
            "units": [
                unit(
                    "path+file:///repo/client#client@0.1.0",
                    "client",
                    &["lib"],
                    "/repo/client/src/lib.rs",
                    "test",
                    &[],
                    vec![]
                )
            ]
        }));
        assert_eq!(
            verify(
                &full,
                &proposed,
                Path::new("/repo"),
                &base_members(),
                &client_selection()
            ),
            Err(ParityError::MissingExpectedRoot)
        );
    }
}
