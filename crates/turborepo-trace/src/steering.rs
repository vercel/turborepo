use std::collections::{HashMap, VecDeque};

use turborepo_trace_core::glob::Glob;
use turborepo_trace_graph::{
    AffectedOptions, AffectedReport, Cause, Change, ChangeKind, EdgeFilter, Engine, EntryResult,
    GraphView, NodeId, NodeSet, Policy, UncertainSite, Verdict,
};
use turborepo_trace_store::Graph;

type View<'g> = turborepo_trace_graph::Patched<'g, Graph>;

pub(crate) const DEFAULT_GLOBS: &[&str] = &[
    ".github/**",
    "CODEOWNERS",
    "docs/CODEOWNERS",
    "**/.vercel.approvers",
    ".gitattributes",
    ".git-blame-ignore-revs",
    ".editorconfig",
    ".mergify.yml",
    "renovate.json",
    ".renovaterc*",
];

pub(crate) struct Steering {
    globs: Vec<Glob>,
}

impl Steering {
    pub(crate) fn new(extra: &[String], enabled: bool) -> anyhow::Result<Steering> {
        let mut globs = Vec::new();
        if enabled {
            for p in DEFAULT_GLOBS
                .iter()
                .copied()
                .chain(extra.iter().map(String::as_str))
            {
                let p = p.trim_start_matches("./");
                globs.push(Glob::new(p).map_err(|e| anyhow::anyhow!("--steering {p:?}: {e}"))?);
            }
        }
        Ok(Steering { globs })
    }

    pub(crate) fn is_steering(&self, path: &str) -> bool {
        self.globs.iter().any(|g| g.matches(path))
    }

    pub(crate) fn is_steering_dir(&self, dir: &str) -> bool {
        !dir.is_empty() && (self.is_steering(dir) || self.is_steering(&format!("{dir}/_")))
    }

    pub(crate) fn of(&self, changes: &[Change]) -> Vec<Change> {
        if self.globs.is_empty() {
            return Vec::new();
        }
        changes
            .iter()
            .filter(|c| self.is_steering(&c.path))
            .cloned()
            .collect()
    }
}

pub(crate) fn named_dir(dir: &str, pattern: &str) -> String {
    let mut out = dir.trim_end_matches('/').to_owned();
    let mut segs = pattern.split('/').peekable();
    while let Some(s) = segs.next() {
        if segs.peek().is_none() || turborepo_trace_core::glob::is_glob(s) || s == ".." {
            break;
        }
        if s.is_empty() || s == "." {
            continue;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(s);
    }
    out
}

pub(crate) struct SeedPlan {
    /// The nodes the change seeds, each with its cause. A hub is seeded only
    /// when [`Follow::through_hubs`] is set.
    pub seeds: Vec<(NodeId, Cause)>,
    /// What the reverse propagation from the seeds follows.
    pub follow: Follow,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct Follow {
    /// The edges it may cross (in addition to the run's own traversal filter,
    /// such as `--runtime-only`).
    pub edges: EdgeFilter,
    /// Whether it continues from a task node to the nodes that depend on the
    /// task (its dependents and the consumers of its outputs). When
    /// `false`, a reached task is reported and is terminal.
    pub through_tasks: bool,
    /// Whether it enters membership hubs (`members:<dir>/<pattern>`), and so
    /// the tasks whose whole-directory input contains a reached file.
    pub through_hubs: bool,
}

impl Follow {
    pub(crate) const FILES: Follow = Follow {
        edges: EdgeFilter::ALL,
        through_tasks: false,
        through_hubs: false,
    };
}

pub(crate) fn is_workflow_definition(path: &str) -> bool {
    let Some(rest) = path.strip_prefix(".github/") else {
        return false;
    };
    rest.starts_with("workflows/")
        || matches!(rest.rsplit('/').next(), Some("action.yml" | "action.yaml"))
}

pub(crate) fn seed_plan(
    g: &Graph,
    engine: &Engine<'_, View<'_>>,
    st: &Steering,
    change: &Change,
) -> SeedPlan {
    if is_workflow_definition(&change.path) {
        return workflow_seed_plan(g, engine, st, change);
    }
    default_seed_plan(g, engine, st, change)
}

pub(crate) fn workflow_seed_plan(
    g: &Graph,
    engine: &Engine<'_, View<'_>>,
    st: &Steering,
    change: &Change,
) -> SeedPlan {
    let mut plan = default_seed_plan(g, engine, st, change);
    plan.seeds.retain(|(n, _)| !g.is_task(*n));
    plan.follow = Follow::FILES;
    plan
}

pub(crate) fn default_seed_plan(
    g: &Graph,
    engine: &Engine<'_, View<'_>>,
    st: &Steering,
    c: &Change,
) -> SeedPlan {
    let own = || match c.kind {
        ChangeKind::Deleted => Cause::Deleted {
            path: c.path.clone(),
        },
        _ => Cause::Modified {
            path: c.path.clone(),
        },
    };
    let mut seeds: Vec<(NodeId, Cause)> = Vec::new();
    if let Some(n) = g.node_by_path(&c.path) {
        seeds.push((n, own()));
    }
    engine.match_inputs(&c.path, &mut |n| seeds.push((n, own())));
    if matches!(c.kind, ChangeKind::Added | ChangeKind::Deleted) {
        engine.match_probes(&c.path, &mut |n, probe| {
            if g.is_task(n) || st.is_steering(g.path(n)) || st.is_steering(probe) {
                seeds.push((
                    n,
                    match c.kind {
                        ChangeKind::Added => Cause::Probe {
                            added: c.path.clone(),
                            probe: probe.to_owned(),
                        },
                        _ => own(),
                    },
                ));
            }
        });
        engine.match_memberships(&c.path, &mut |n, dir, pattern| {
            if st.is_steering(g.path(n)) || st.is_steering_dir(&named_dir(dir, pattern)) {
                seeds.push((
                    n,
                    Cause::Membership {
                        path: c.path.clone(),
                        kind: c.kind,
                        dir: dir.to_owned(),
                        pattern: pattern.to_owned(),
                    },
                ));
            }
        });
    }
    engine.match_scopes(&c.path, &mut |n, dir, pattern| {
        if st.is_steering(g.path(n)) || st.is_steering_dir(&named_dir(dir, pattern)) {
            seeds.push((
                n,
                Cause::Scope {
                    path: c.path.clone(),
                    kind: c.kind,
                    dir: dir.to_owned(),
                    pattern: pattern.to_owned(),
                },
            ));
        }
    });
    SeedPlan {
        seeds,
        follow: Follow {
            through_tasks: true,
            ..Follow::FILES
        },
    }
}

#[derive(Default)]
pub(crate) struct Reach {
    parent: HashMap<u32, u32>,
    cause: HashMap<u32, Cause>,
}

impl Reach {
    pub(crate) fn len(&self) -> usize {
        self.parent.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.parent.is_empty()
    }

    fn chain(&self, n: NodeId) -> Vec<NodeId> {
        let mut out = vec![n];
        let mut cur = n.0;
        while let Some(&p) = self.parent.get(&cur) {
            if p == cur {
                break;
            }
            out.push(NodeId(p));
            cur = p;
        }
        out.reverse();
        out
    }

    fn absorb(&mut self, parent: HashMap<u32, u32>, causes: Vec<(NodeId, Cause)>) {
        for (&n, &p) in &parent {
            self.parent.entry(n).or_insert(p);
        }
        for (n, c) in causes {
            if self.parent.get(&n.0) == Some(&n.0) {
                self.cause.entry(n.0).or_insert(c);
            }
        }
    }
}

struct Walk<'a, 'g> {
    g: &'g Graph,
    engine: &'a Engine<'g, View<'g>>,
    follow: Follow,
    parent: HashMap<u32, u32>,
    queue: VecDeque<u32>,
}

impl<'a, 'g> Walk<'a, 'g> {
    fn new(engine: &'a Engine<'g, View<'g>>, follow: Follow) -> Self {
        Walk {
            g: engine.graph().base(),
            engine,
            follow,
            parent: HashMap::new(),
            queue: VecDeque::default(),
        }
    }

    fn is_hub(&self, n: NodeId) -> bool {
        self.g.lang(n) == Some(turborepo_trace_store::tasks::MEMBERS_LANG)
    }

    fn enter(&mut self, n: NodeId, from: u32) -> bool {
        if (self.is_hub(n) && !self.follow.through_hubs) || self.parent.contains_key(&n.0) {
            return false;
        }
        self.parent.insert(n.0, from);
        if self.follow.through_tasks || !self.g.is_task(n) {
            self.queue.push_back(n.0);
        }
        true
    }

    fn seed(&mut self, n: NodeId) -> bool {
        self.enter(n, n.0)
    }

    fn run(&mut self) {
        let rev = self.engine.reverse();
        let filter = self.engine.options().traversal;
        while let Some(n) = self.queue.pop_front() {
            let (srcs, attrs) = rev.neighbors(NodeId(n));
            for (&s, &a) in srcs.iter().zip(attrs) {
                if filter.accepts(a) && self.follow.edges.accepts(a) {
                    self.enter(NodeId(s), n);
                }
            }
        }
    }
}

pub(crate) fn reach(engine: &Engine<'_, View<'_>>, st: &Steering, changes: &[Change]) -> Reach {
    let g = engine.graph();
    let mut out = Reach::default();
    for c in changes {
        let plan = seed_plan(g.base(), engine, st, c);
        if plan.seeds.is_empty() {
            continue;
        }
        let mut w = Walk::new(engine, plan.follow);
        let mut causes = Vec::new();
        for (n, why) in plan.seeds {
            if w.seed(n) {
                causes.push((n, why));
            }
        }
        w.run();
        out.absorb(w.parent, causes);
    }
    out
}

pub(crate) fn merge(g: &Graph, reach: &Reach, entries: &NodeSet, report: &mut AffectedReport) {
    if reach.is_empty() {
        return;
    }
    let mut at: HashMap<u32, usize> = report
        .entries
        .iter()
        .enumerate()
        .map(|(i, e)| (e.entry.0, i))
        .collect();
    let mut hit: Vec<u32> = reach
        .parent
        .keys()
        .copied()
        .filter(|&n| entries.contains(NodeId(n)))
        .collect();
    hit.sort_unstable();
    for n in hit {
        let witness = reach.chain(NodeId(n));
        let result = EntryResult {
            entry: NodeId(n),
            verdict: Verdict::Affected,
            cause: reach.cause.get(&witness[0].0).cloned(),
            witness,
            uncertain: None,
        };
        match at.get(&n) {
            Some(&i) if report.entries[i].cause.is_some() => {}
            Some(&i) => report.entries[i] = result,
            None => {
                at.insert(n, report.entries.len());
                report.entries.push(result);
            }
        }
    }
    report.seed_count += reach.cause.len();
    report.reached_count += reach.parent.len();
    report
        .entries
        .sort_by(|a, b| g.path(a.entry).cmp(g.path(b.entry)));
}

pub(crate) fn floor(
    engine: &Engine<'_, View<'_>>,
    st: &Steering,
    opts: &AffectedOptions,
    entries: &NodeSet,
    report: &mut AffectedReport,
) {
    let g = engine.graph();
    let verdict = match opts.policy {
        Policy::Affected => Verdict::Affected,
        Policy::Unknown => Verdict::Unknown,
        Policy::Ignore => return,
    };
    let mut w = Walk::new(engine, Follow::FILES);
    for i in 0..g.node_count() {
        let n = NodeId(i);
        if !g.is_external(n)
            && g.has_uncertainty(n)
            && st.is_steering(g.path(n))
            && g.uncertainties(n).any(|u| opts.triggers(&u, g.lang(n)))
        {
            w.seed(n);
        }
    }
    if w.parent.is_empty() {
        return;
    }
    w.run();
    let sites = Reach {
        parent: w.parent,
        cause: HashMap::new(),
    };
    let have: std::collections::HashSet<u32> = report.entries.iter().map(|e| e.entry.0).collect();
    let mut hit: Vec<u32> = sites
        .parent
        .keys()
        .copied()
        .filter(|&n| entries.contains(NodeId(n)) && !have.contains(&n))
        .collect();
    hit.sort_unstable();
    for n in hit {
        let witness = sites.chain(NodeId(n));
        let site = witness[0];
        let reasons = g
            .uncertainties(site)
            .filter(|u| opts.triggers(u, g.lang(site)))
            .map(|u| (u.kind, u.line, u.detail.to_owned()))
            .collect();
        report.entries.push(EntryResult {
            entry: NodeId(n),
            verdict,
            witness,
            cause: None,
            uncertain: Some(UncertainSite {
                node: site,
                reasons,
                bound: None,
            }),
        });
    }
    report
        .entries
        .sort_by(|a, b| g.path(a.entry).cmp(g.path(b.entry)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_set() {
        let st = Steering::new(&[], true).unwrap();
        for p in [
            ".github/workflows/ci.yml",
            ".github/scripts/x.test.mjs",
            ".github/CODEOWNERS",
            ".github/dependabot.yml",
            "CODEOWNERS",
            "docs/CODEOWNERS",
            ".vercel.approvers",
            "packages/a/.vercel.approvers",
            "packages/a/src/deep/.vercel.approvers",
            ".gitattributes",
            ".git-blame-ignore-revs",
            ".editorconfig",
            ".mergify.yml",
            "renovate.json",
            ".renovaterc",
            ".renovaterc.json5",
        ] {
            assert!(st.is_steering(p), "{p}");
        }
        for p in [
            "README.md",
            "docs/README.md",
            ".gitignore",
            "pnpm-lock.yaml",
            "package.json",
            "packages/a/CODEOWNERS",
            "packages/a/.gitattributes",
            "packages/a/renovate.json",
            "src/.github.ts",
            "github/workflows/ci.yml",
            "turbo.json",
        ] {
            assert!(!st.is_steering(p), "{p}");
        }
        assert!(st.is_steering_dir(".github"));
        assert!(st.is_steering_dir(".github/workflows"));
        assert!(!st.is_steering_dir(""));
        assert!(!st.is_steering_dir("packages/a"));
    }

    #[test]
    fn extra_globs_and_off() {
        let st = Steering::new(&["./tools/ci/**".into(), "OWNERS".into()], true).unwrap();
        assert!(st.is_steering("tools/ci/check.mjs"));
        assert!(st.is_steering("OWNERS"));
        assert!(st.is_steering_dir("tools/ci"));
        let off = Steering::new(&["tools/ci/**".into()], false).unwrap();
        assert!(!off.is_steering(".github/workflows/ci.yml"));
        assert!(!off.is_steering("tools/ci/check.mjs"));
        assert!(Steering::new(&["a/{b".into()], true).is_err());
    }

    #[test]
    fn named_dirs_and_workflow_definitions() {
        assert_eq!(named_dir(".github/workflows", "*.yml"), ".github/workflows");
        assert_eq!(
            named_dir("", ".github/workflows/*.yml"),
            ".github/workflows"
        );
        assert_eq!(named_dir("", "**"), "");
        assert_eq!(named_dir("packages/a", "**"), "packages/a");
        assert_eq!(named_dir(".github", "scripts/**/*.mjs"), ".github/scripts");
        assert_eq!(named_dir("a", "x.json"), "a");
        assert!(is_workflow_definition(".github/workflows/ci.yml"));
        assert!(is_workflow_definition(".github/actions/setup/action.yml"));
        assert!(is_workflow_definition(".github/actions/setup/action.yaml"));
        assert!(!is_workflow_definition(".github/scripts/x.mjs"));
        assert!(!is_workflow_definition(".github/CODEOWNERS"));
        assert!(!is_workflow_definition("packages/a/action.yml"));
    }
}
