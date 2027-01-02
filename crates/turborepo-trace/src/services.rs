use std::collections::{BTreeMap, BTreeSet, HashMap};

use turborepo_trace_graph::{
    AffectedOptions, AffectedReport, Cause, ChangeSet, Engine, EntryResult, GraphView, NodeId,
    NodeSet, Policy, Verdict,
};
use turborepo_trace_store::Graph;

use crate::workflows::Runs;

type View<'g> = turborepo_trace_graph::Patched<'g, Graph>;

#[derive(Clone, Debug)]
pub(crate) struct Hit {
    /// The chain from the changed node to the service's task, both inclusive.
    pub service: Vec<NodeId>,
    /// The task that starts the service and runs the test.
    pub task: NodeId,
    /// Why the first node of the chain changed.
    pub cause: Cause,
}

#[derive(Debug, Default)]
pub(crate) struct Effects {
    /// Tests of tasks that start a changed service.
    pub tests: BTreeMap<NodeId, Hit>,
    /// Readable notes for `--format json` and `--stats`.
    pub notes: Vec<String>,
}

pub(crate) fn effects(
    g: &Graph,
    engine: &Engine<'_, View<'_>>,
    cs: &ChangeSet,
    opts: &AffectedOptions,
) -> Effects {
    let mut fx = Effects::default();
    let mut runs = Runs::new(g);
    let mut starters: Vec<(NodeId, Vec<NodeId>)> = runs
        .tasks()
        .filter_map(|n| {
            let s = runs.own_services(n);
            (!s.is_empty()).then_some((n, s))
        })
        .collect();
    if starters.is_empty() {
        return fx;
    }
    starters.sort_unstable();
    let mut services = NodeSet::new(g.node_count());
    for (_, own) in &starters {
        for &s in own {
            services.insert(s);
        }
    }
    let report = engine.affected(cs, &services, &opts.clone().policy(Policy::Ignore));
    let changed: HashMap<NodeId, &EntryResult> = report
        .entries
        .iter()
        .filter(|e| e.verdict == Verdict::Affected && e.cause.is_some())
        .map(|e| (e.entry, e))
        .collect();
    if changed.is_empty() {
        return fx;
    }
    let index = runs.parent_index();
    let mut roots: BTreeMap<NodeId, NodeId> = BTreeMap::new();
    let mut runs_tests: HashMap<NodeId, bool> = HashMap::new();
    for (starter, own) in &starters {
        let Some(&service) = own.iter().find(|s| changed.contains_key(s)) else {
            continue;
        };
        let mut seen: BTreeSet<NodeId> = BTreeSet::new();
        let mut todo = vec![*starter];
        while let Some(t) = todo.pop() {
            if !seen.insert(t) || seen.len() > 4096 {
                continue;
            }
            let any = *runs_tests.entry(t).or_insert_with(|| runs.of(t).any());
            if any {
                roots.entry(t).or_insert(service);
            } else {
                todo.extend(runs.parents(t, &index));
            }
        }
    }
    let mut unmapped: Option<String> = None;
    for (&task, service) in &roots {
        let hit = changed[service];
        let Some(cause) = hit.cause.clone() else {
            continue;
        };
        let r = runs.of(task);
        if let Some(reason) = r.every_test() {
            unmapped.get_or_insert_with(|| format!("{} ({reason})", g.path(task)));
        }
        for test in runs.tests_of(&r) {
            fx.tests.entry(test).or_insert_with(|| Hit {
                service: hit.witness.clone(),
                task,
                cause: cause.clone(),
            });
        }
    }
    let mut names: Vec<&str> = changed.keys().map(|&s| g.path(s)).collect();
    names.sort_unstable();
    names.truncate(3);
    fx.notes.push(format!(
        "services: {} changed service definition(s) ({}); {} task(s) that start them run {} \
         test(s){}",
        changed.len(),
        names.join(", "),
        roots.len(),
        fx.tests.len(),
        match unmapped {
            Some(u) => format!("; every test, because of a launch that can't be mapped: {u}"),
            None => String::new(),
        }
    ));
    fx
}

impl Effects {
    pub(crate) fn apply(&self, g: &Graph, entries: &NodeSet, report: &mut AffectedReport) {
        if self.tests.is_empty() {
            return;
        }
        let mut at: HashMap<NodeId, usize> = HashMap::new();
        for (i, e) in report.entries.iter().enumerate() {
            at.insert(e.entry, i);
        }
        let mut added = false;
        for (&test, hit) in &self.tests {
            if !entries.contains(test) {
                continue;
            }
            let mut witness = hit.service.clone();
            witness.push(hit.task);
            witness.push(test);
            let result = EntryResult {
                entry: test,
                verdict: Verdict::Affected,
                witness,
                cause: Some(hit.cause.clone()),
                uncertain: None,
            };
            match at.get(&test) {
                Some(&i) if report.entries[i].cause.is_none() => report.entries[i] = result,
                Some(_) => {}
                None => {
                    at.insert(test, report.entries.len());
                    report.entries.push(result);
                    added = true;
                }
            }
        }
        if added {
            report
                .entries
                .sort_by(|a, b| g.path(a.entry).cmp(g.path(b.entry)));
        }
    }
}
