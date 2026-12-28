use std::collections::{HashMap, HashSet};

use turborepo_trace_graph::{GraphView, NodeId, NodeSet};
use turborepo_trace_store::Graph;

const HAND_RUN: &[&str] = &["dev", "start", "serve", "preview", "watch", "fix"];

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

pub(crate) fn hand_run(name: &str) -> bool {
    name.split([':', '-', '_', '.', '/'])
        .any(|seg| HAND_RUN.contains(&seg))
}

fn automated(g: &Graph) -> HashSet<u32> {
    let tasks = g.tasks();
    let mut by_name: HashMap<&str, Vec<u32>> = HashMap::new();
    let mut rec_of: HashMap<u32, usize> = HashMap::new();
    for (i, (n, t)) in tasks.iter().enumerate() {
        rec_of.insert(n.0, i);
        if t.id.as_str().starts_with("task:") {
            by_name.entry(t.name.as_str()).or_default().push(n.0);
        }
    }
    let mut run: HashSet<u32> = HashSet::new();
    let mut todo: Vec<u32> = Vec::new();
    for (n, t) in &tasks {
        let id = t.id.as_str();
        if (id.starts_with("gha:") || LIFECYCLE.contains(&t.name.as_str())) && run.insert(n.0) {
            todo.push(n.0);
        }
    }
    while let Some(n) = todo.pop() {
        let t = tasks[rec_of[&n]].1;
        let mut next: Vec<u32> = Vec::new();
        for d in t.deps.iter() {
            next.extend(g.node_by_path(d.as_str()).map(|x| x.0));
        }
        for r in t.runs.iter() {
            let r = r.as_str();
            if let Some(id) = r.strip_prefix("id:") {
                next.extend(g.node_by_path(id).map(|x| x.0));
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
    run
}

pub(crate) fn collect(g: &Graph, globs: &[String], all: bool) -> NodeSet {
    let mut set = NodeSet::new(g.node_count());
    if globs.is_empty() {
        return set;
    }
    let mut auto: Option<HashSet<u32>> = None;
    for (n, t) in g.tasks() {
        let id = g.path(n);
        let short = id.split_once(':').map_or(id, |(_, r)| r);
        let matches = |p: &String| {
            turborepo_trace_core::glob::matches(p, short)
                || (p.contains(':') && turborepo_trace_core::glob::matches(p, id))
        };
        let exact = globs.iter().any(|p| {
            let name = p.rsplit_once('#').map_or(p.as_str(), |x| x.1);
            (!turborepo_trace_core::glob::is_glob(p)
                || (p.contains('#') && !turborepo_trace_core::glob::is_glob(name)))
                && matches(p)
        });
        if !exact && !globs.iter().any(matches) {
            continue;
        }
        if all
            || exact
            || !hand_run(t.name.as_str())
            || auto.get_or_insert_with(|| automated(g)).contains(&n.0)
        {
            set.insert(NodeId(n.0));
        }
    }
    set
}

#[cfg(test)]
mod tests {
    use super::hand_run;

    #[test]
    fn names_of_tasks_run_by_hand() {
        for name in [
            "dev",
            "dev:types",
            "start",
            "spec-watch",
            "test:watch",
            "unused:fix",
            "format-fix",
            "serve",
        ] {
            assert!(hand_run(name), "{name}");
        }
        for name in [
            "build",
            "test",
            "typecheck",
            "unused",
            "lint:env",
            "fixture:read",
            "devices-report",
            "restart-check",
            "ci:build",
            "lint",
            "format",
        ] {
            assert!(!hand_run(name), "{name}");
        }
    }
}
