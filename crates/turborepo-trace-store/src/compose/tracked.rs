use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use turborepo_trace_graph::{EdgeAttr, RefKind};

use super::{Graph, NONE};
use crate::{
    normalize::expand_probe,
    paths::join_repo,
    shard::{ArchivedTargetRec, FILE_LEVEL},
};

const LIFECYCLE: &[&str] = &[
    "preinstall",
    "install",
    "postinstall",
    "prepare",
    "prepublish",
    "prepublishOnly",
    "prepack",
    "postpack",
];

const CI_JOB: &str = "gha:";

fn is_script(id: &str) -> bool {
    id.starts_with("task:")
}

fn package_of(id: &str) -> &str {
    let rest = id.strip_prefix("task:").unwrap_or(id);
    rest.rsplit_once('#').map_or(rest, |x| x.0)
}

pub(super) struct Tracked {
    manual: HashSet<u32>,
    walked: Vec<String>,
}

impl Tracked {
    pub(super) fn new(g: &Graph, out: &Path, deps: &[(u32, u32)]) -> Tracked {
        let mut tasks = Vec::new();
        for (si, s) in g.shards.iter().enumerate() {
            for t in s.get().tasks.iter() {
                if let Some(n) = g.file_node(si, t.file.to_native())
                    && g.is_task(n)
                {
                    tasks.push((n.0, t));
                }
            }
        }
        let mut by_name: HashMap<&str, Vec<u32>> = HashMap::new();
        let mut by_package: HashMap<&str, Vec<u32>> = HashMap::new();
        let mut rec_of: HashMap<u32, usize> = HashMap::new();
        for (i, (n, t)) in tasks.iter().enumerate() {
            rec_of.insert(*n, i);
            if is_script(t.id.as_str()) {
                by_name.entry(t.name.as_str()).or_default().push(*n);
                by_package
                    .entry(package_of(t.id.as_str()))
                    .or_default()
                    .push(*n);
            }
        }
        let mut dep_of: HashMap<u32, Vec<u32>> = HashMap::new();
        for &(t, d) in deps {
            dep_of.entry(t).or_default().push(d);
        }
        let readable = tasks.iter().any(|(_, t)| {
            t.id.as_str().starts_with(CI_JOB) && t.runs.iter().any(|r| !r.starts_with("def:"))
        });
        if !readable {
            return Tracked {
                manual: HashSet::new(),
                walked: Vec::new(),
            };
        }
        let mut run: HashSet<u32> = HashSet::new();
        let mut todo: Vec<u32> = Vec::new();
        for (n, t) in &tasks {
            let start = !is_script(t.id.as_str())
                || LIFECYCLE.contains(&t.name.as_str())
                || t.runs
                    .iter()
                    .any(|r| r.starts_with("tests:") || r.starts_with("unknown:"));
            if start && run.insert(*n) {
                todo.push(*n);
            }
        }
        while let Some(n) = todo.pop() {
            let mut next: Vec<u32> = dep_of.get(&n).cloned().unwrap_or_default();
            let t = tasks[rec_of[&n]].1;
            let id = t.id.as_str();
            for r in t.runs.iter() {
                let r = r.as_str();
                if r.starts_with("computed:") {
                    if is_script(id) && package_of(id) != "." {
                        next.extend(by_package.get(package_of(id)).into_iter().flatten());
                    } else {
                        next.extend(by_package.values().flatten());
                    }
                } else if let Some(id) = r.strip_prefix("id:") {
                    next.extend(g.lookup(id));
                } else if let Some((_, name)) = r
                    .strip_prefix("script:")
                    .and_then(|rest| rest.rsplit_once('#'))
                {
                    next.extend(by_name.get(name).into_iter().flatten());
                }
            }
            for m in next {
                if rec_of.contains_key(&m) && run.insert(m) {
                    todo.push(m);
                }
            }
        }
        let manual: HashSet<u32> = tasks
            .iter()
            .filter(|(n, t)| is_script(t.id.as_str()) && !t.outputs.is_empty() && !run.contains(n))
            .map(|(n, _)| *n)
            .collect();
        let walked = if manual.is_empty() {
            Vec::new()
        } else {
            g.manifest
                .files
                .as_deref()
                .and_then(|n| crate::manifest::read_files(&out.join("store"), n))
                .unwrap_or_default()
        };
        Tracked { manual, walked }
    }

    pub(super) fn committed(&self, task: u32, path: &str) -> bool {
        self.manual.contains(&task)
            && self
                .walked
                .binary_search_by(|w| w.as_str().cmp(path))
                .is_ok()
    }

    pub(super) fn passing_probe(&self, g: &Graph, task: u32, n: u32, path: &str) -> bool {
        if !self.manual.contains(&task) {
            return false;
        }
        let node = g.nodes[n as usize];
        if node.shard == NONE {
            return false;
        }
        let a = g.shards[node.shard as usize].get();
        let Some(file) = a.files.get(node.file as usize) else {
            return false;
        };
        let root = a.package.root.as_str();
        let walkups_ok = crate::normalize::walkups_ok(root, a.probes.as_slice());
        let mut scratch = Vec::new();
        let mut any = false;
        for r in file.refs.iter() {
            let looks = r.probes.iter().any(|pi| {
                scratch.clear();
                if !walkups_ok {
                    return false;
                }
                expand_probe(&a.probes[pi.to_native() as usize], &mut scratch);
                scratch
                    .iter()
                    .any(|rel| join_repo(root, rel).as_deref() == Some(path))
            });
            if !looks {
                continue;
            }
            let resolved = if r.index.to_native() == FILE_LEVEL {
                !g.is_pseudo(n as usize)
            } else {
                r.edges.iter().any(|e| {
                    EdgeAttr(e.attr.to_native()).kind() != RefKind::Manifest
                        && !matches!(e.target, ArchivedTargetRec::None)
                })
            };
            if !resolved {
                return false;
            }
            any = true;
        }
        any
    }
}
