//! Check the features Cargo unifies across members on a manifest change.
//! The base needs manifests, its lockfile and target names, not source code.
//! Never copy Cargo configuration, links or executables from the base. Cargo
//! runs in the current workspace with the same probe environment as the head.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path},
    process::Command,
    time::Duration,
};

use turborepo_trace_graph::{Change, GraphView, Patch};

use super::{TestPlan, UnitGraph};
use crate::lockdiff::Git;

/// Compare the features of each test's complete compilation graph, including
/// build dependencies and third-party crates. The same source can appear in
/// several modes, so keep one entry per unit and ignore Cargo's unit order.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct FeatureUnit<'a>(String, &'a str, &'a str, &'a BTreeSet<String>);

impl UnitGraph {
    fn by_root<'a>(&'a self, root: &Path) -> Option<BTreeMap<String, Vec<FeatureUnit<'a>>>> {
        let mut out = BTreeMap::<String, Vec<_>>::new();
        // A large workspace can have many roots over the same dependencies.
        // If comparing them would take too much work, run all Cargo tests.
        let mut remaining = 1_000_000usize;
        let mut seen = vec![None; self.units.len()];
        let mut pending = Vec::new();
        for &i in &self.roots {
            let src = Path::new(&self.units.get(i)?.target.src_path);
            let key = relative_graph_path(src, root)?;
            let features = out.entry(key).or_default();
            pending.push(i);
            while let Some(index) = pending.pop() {
                remaining = remaining.checked_sub(1)?;
                if seen.get_mut(index)?.replace(i) == Some(i) {
                    continue;
                }
                let unit = self.units.get(index)?;
                if !unit.features.is_empty() {
                    let src = Path::new(&unit.target.src_path);
                    let rel = relative_graph_path(src, root)
                        .unwrap_or_else(|| turborepo_trace_core::fs::graph_path(src).into_owned());
                    features.push(FeatureUnit(
                        rel,
                        &unit.target.name,
                        &unit.mode,
                        &unit.features,
                    ));
                }
                pending.extend(unit.dependencies.iter().map(|d| d.index));
            }
        }
        for features in out.values_mut() {
            features.sort_unstable();
        }
        Some(out)
    }
}

impl TestPlan {
    fn feature_changes(&self, root: &Path, git: &Git) -> Option<BTreeSet<String>> {
        for attempt in 0..3 {
            if let Some(changed) = self.try_feature_changes(root, git) {
                return Some(changed);
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        None
    }

    fn try_feature_changes(&self, root: &Path, git: &Git) -> Option<BTreeSet<String>> {
        let tmp = base_manifests(root, git)?;
        let dir = tmp.path().canonicalize().ok()?;
        let old = UnitGraph::load(root, &dir.join("Cargo.toml"), &self.probe_env).ok()?;
        let before = old.by_root(&dir)?;
        let after = self.graph.by_root(&self.cargo_root)?;
        Some(
            after
                .into_iter()
                .filter_map(|(path, units)| (before.get(&path) != Some(&units)).then_some(path))
                .collect(),
        )
    }

    /// A workspace member can change the feature flags of a different test
    /// binary without changing its source, manifest or lockfile. If either
    /// graph is unavailable, no root can be proved unchanged.
    pub(crate) fn feature_inputs(
        &self,
        root: &Path,
        git: Option<&Git>,
        g: &impl GraphView,
        changes: &[Change],
        patch: &mut Patch,
    ) {
        // The root manifest already reaches the workspace. Member manifests
        // normally only reach their own crate and its dependents. Any one of
        // the changed paths can carry the additional edges for this query.
        let Some(manifest) = changes
            .iter()
            .map(|c| c.path.as_str())
            .find(|p| p.ends_with("/Cargo.toml"))
        else {
            return;
        };
        let changed = git.and_then(|base| self.feature_changes(root, base));
        for path in self.roots.keys() {
            if changed.as_ref().is_none_or(|paths| paths.contains(path))
                && let Some(node) = g.node_by_path(path)
            {
                patch.input(node, manifest);
            }
        }
    }
}

/// A Cargo target path relative to the workspace root it was loaded under,
/// as a graph path. Cargo keeps the spelling it was given, while the root used
/// to compare it may carry Windows' verbatim prefix or different casing.
fn relative_graph_path(path: &Path, root: &Path) -> Option<String> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(turborepo_trace_core::fs::graph_path(rel).into_owned());
    }
    #[cfg(windows)]
    {
        let strip = |p: &Path| {
            let s = p.to_string_lossy().replace('/', "\\");
            let s = s.strip_prefix(r"\\?\").unwrap_or(&s).trim_end_matches('\\');
            s.to_owned()
        };
        let path_s = strip(path);
        let root_s = strip(root);
        if path_s.len() > root_s.len()
            && path_s.as_bytes()[..root_s.len()].eq_ignore_ascii_case(root_s.as_bytes())
            && matches!(path_s.as_bytes().get(root_s.len()), Some(b'\\'))
        {
            return Some(path_s[root_s.len() + 1..].replace('\\', "/"));
        }
    }
    let _ = root;
    None
}

fn base_manifests(root: &Path, git: &Git) -> Option<tempfile::TempDir> {
    let read = git.reader()?;
    let tree = Command::new("git")
        .current_dir(root)
        .args(["ls-tree", "-rz", &git.rev, "--", "."])
        .output()
        .ok()?;
    if !tree.status.success() {
        return None;
    }
    let tmp = tempfile::tempdir().ok()?;
    let mut manifests = Vec::new();
    let mut sources = 0;
    for entry in std::str::from_utf8(&tree.stdout)
        .ok()?
        .split_terminator('\0')
    {
        let (mode, name) = entry.split_once('\t')?;
        let path = Path::new(name);
        let manifest = matches!(path.file_name()?.to_str()?, "Cargo.toml" | "Cargo.lock");
        if !manifest && !name.ends_with(".rs") {
            continue;
        }
        if !mode.starts_with("100") || !path.components().all(|c| matches!(c, Component::Normal(_)))
        {
            return None;
        }
        let target = tmp.path().join(path);
        fs::create_dir_all(target.parent()?).ok()?;
        if manifest {
            manifests.push(name);
            if manifests.len() > 512 {
                return None;
            }
        } else {
            sources += 1;
            if sources > 10000 {
                return None;
            }
            fs::File::create_new(target).ok()?;
        }
    }
    git.preload(&manifests);
    for path in manifests {
        fs::write(tmp.path().join(path), read(path)?).ok()?;
    }
    Some(tmp)
}
