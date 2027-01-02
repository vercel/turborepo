#![allow(clippy::needless_range_loop)]

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use proptest::{
    prelude::*,
    test_runner::{
        Config as ProptestConfig, FailurePersistence, FileFailurePersistence, TestRunner,
        contextualize_config,
    },
};
use turborepo_trace_core::glob::Glob;
use turborepo_trace_graph::{
    AffectedOptions, ChangeKind, ChangeSet, EdgeFilter, EdgeSpec, Engine, EngineOptions,
    FloorOrder, GraphView, MemGraph, NameIndex, NamedBy, NodeId, NodeSet, Policy, RefFlags,
    RefKind, UncertaintyKind, Verdict, floor::FloorAssumptions,
};

const DEFAULT_CASES: u32 = 64;
const EXTENDED_CASES: u32 = 512;

fn proptest_config(cases: u32) -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases,
        source_file: Some(file!()),
        ..ProptestConfig::default()
    })
}

const DIRS: [&str; 4] = ["", "a", "a/b", "c"];
const NAMES: [&str; 4] = ["x.ts", "y.json", "z.ts", "w"];
const PATTERNS: [&str; 4] = ["*.ts", "*.json", "**/*.ts", "*"];
const SEGMENTS: [&str; 8] = [
    "a",
    "b",
    "app",
    "app.",
    "app.staging.yaml",
    "get",
    "get.test.ts",
    "schema",
];

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

#[derive(Clone, Debug)]
struct Spec {
    n: usize,
    dirs: Vec<usize>,
    edges: Vec<(usize, Option<usize>, bool)>,
    uncertain: Vec<(usize, bool)>,
    external: Vec<bool>,
    probes: Vec<(usize, usize, usize)>,
    members: Vec<(usize, usize, usize)>,
}

fn spec() -> impl Strategy<Value = Spec> {
    (1usize..40).prop_flat_map(|n| {
        (
            Just(n),
            prop::collection::vec(0..DIRS.len(), n),
            prop::collection::vec(
                (0..n, prop::option::weighted(0.9, 0..n), any::<bool>()),
                0..n * 3,
            ),
            prop::collection::vec((0..n, any::<bool>()), 0..4),
            prop::collection::vec(prop::bool::weighted(0.15), n),
            prop::collection::vec((0..n, 0..DIRS.len(), 0..NAMES.len()), 0..6),
            prop::collection::vec((0..n, 0..DIRS.len(), 0..PATTERNS.len()), 0..4),
        )
            .prop_map(
                |(n, dirs, edges, uncertain, external, probes, members)| Spec {
                    n,
                    dirs,
                    edges,
                    uncertain,
                    external,
                    probes,
                    members,
                },
            )
    })
}

fn path_of(s: &Spec, i: usize) -> String {
    join(DIRS[s.dirs[i]], &format!("f{i}.ts"))
}

fn build(s: &Spec) -> MemGraph {
    let mut b = MemGraph::builder();
    let first = b.package("first", None, "");
    let ext = b.package("ext", Some("1.0.0"), "node_modules/ext");
    for i in 0..s.n {
        let pkg = if s.external[i] { ext } else { first };
        b.add_file(&path_of(s, i), pkg, Some("js"), s.external[i]);
    }
    for &(f, t, type_only) in &s.edges {
        let flags = if type_only {
            RefFlags::TYPE_ONLY
        } else {
            RefFlags::NONE
        };
        b.add_edge(
            NodeId(f as u32),
            EdgeSpec::new(t.map(|t| NodeId(t as u32)), RefKind::Import).flags(flags),
        );
    }
    for &(f, partial) in &s.uncertain {
        let kind = if partial {
            UncertaintyKind::PartialSpecifier
        } else {
            UncertaintyKind::EnvDependent
        };
        b.uncertainty(NodeId(f as u32), kind, 1, "x");
    }
    for &(f, d, name) in &s.probes {
        b.probe(NodeId(f as u32), &join(DIRS[d], NAMES[name]));
    }
    for &(f, d, p) in &s.members {
        b.membership(NodeId(f as u32), DIRS[d], PATTERNS[p]);
    }
    b.build().unwrap()
}

fn engine(g: &MemGraph, skip_type_only: bool) -> Engine<'_, MemGraph> {
    if skip_type_only {
        Engine::with_options(
            g,
            EngineOptions {
                traversal: EdgeFilter::ALL.without_flags(RefFlags::TYPE_ONLY),
                ..Default::default()
            },
        )
    } else {
        Engine::new(g)
    }
}

fn succ(s: &Spec, i: usize, skip_type_only: bool) -> Vec<usize> {
    s.edges
        .iter()
        .filter(|&&(f, _, type_only)| f == i && (!skip_type_only || !type_only))
        .filter_map(|&(_, t, _)| t)
        .collect()
}

fn reach(s: &Spec, from: usize, skip_type_only: bool) -> Vec<bool> {
    let mut seen = vec![false; s.n];
    let mut stack = vec![from];
    seen[from] = true;
    while let Some(x) = stack.pop() {
        for t in succ(s, x, skip_type_only) {
            if !seen[t] {
                seen[t] = true;
                stack.push(t);
            }
        }
    }
    seen
}

fn dist(s: &Spec, from: usize, targets: &[bool], skip_type_only: bool) -> Option<usize> {
    let mut d = vec![usize::MAX; s.n];
    let mut q = VecDeque::from([from]);
    d[from] = 0;
    while let Some(x) = q.pop_front() {
        if targets[x] {
            return Some(d[x]);
        }
        for t in succ(s, x, skip_type_only) {
            if d[t] == usize::MAX {
                d[t] = d[x] + 1;
                q.push_back(t);
            }
        }
    }
    None
}

fn set(n: usize, ids: &[usize]) -> NodeSet {
    NodeSet::from_iter_in(n as u32, ids.iter().map(|&i| NodeId(i as u32)))
}

fn has_edge(g: &MemGraph, from: NodeId, to: NodeId, skip_type_only: bool) -> bool {
    g.out_edges(from).any(|e| {
        e.to == Some(to) && (!skip_type_only || !e.attr.flags().contains(RefFlags::TYPE_ONLY))
    })
}

fn open_site_mask(s: &Spec) -> Vec<bool> {
    (0..s.n)
        .map(|i| !s.external[i] && s.uncertain.iter().any(|&(f, partial)| f == i && !partial))
        .collect()
}

fn check_rdeps_and_deps(
    s: &Spec,
    seeds: &[usize],
    rdeps_depth: Option<u32>,
    deps_depth: Option<u32>,
    skip_type_only: bool,
) -> Result<(), TestCaseError> {
    let g = build(s);
    let e = engine(&g, skip_type_only);
    let seeds: Vec<usize> = seeds.iter().map(|&x| x % s.n).collect();
    let seed_set = set(s.n, &seeds);
    let mut seed_mask = vec![false; s.n];
    for &x in &seeds {
        seed_mask[x] = true;
    }

    let r = e.rdeps(&seed_set, rdeps_depth);
    for v in 0..s.n {
        let naive = dist(s, v, &seed_mask, skip_type_only)
            .is_some_and(|k| rdeps_depth.is_none_or(|dd| k <= dd as usize));
        prop_assert_eq!(r.contains(NodeId(v as u32)), naive, "rdeps node {}", v);
    }

    let d = e.deps(&seed_set, deps_depth);
    let mut targets = vec![false; s.n];
    for v in 0..s.n {
        targets.fill(false);
        targets[v] = true;
        let naive = seeds
            .iter()
            .filter_map(|&x| dist(s, x, &targets, skip_type_only))
            .min()
            .is_some_and(|k| deps_depth.is_none_or(|dd| k <= dd as usize));
        prop_assert_eq!(d.contains(NodeId(v as u32)), naive, "deps node {}", v);
    }
    Ok(())
}

fn check_somepath_and_allpaths(
    s: &Spec,
    a: usize,
    b: usize,
    skip_type_only: bool,
) -> Result<(), TestCaseError> {
    let (a, b) = (a % s.n, b % s.n);
    let g = build(s);
    let e = engine(&g, skip_type_only);
    let p = e.somepath(&set(s.n, &[a]), &set(s.n, &[b]));
    let mut t = vec![false; s.n];
    t[b] = true;
    match (p, dist(s, a, &t, skip_type_only)) {
        (None, None) => {}
        (Some(p), Some(k)) => {
            prop_assert_eq!(p.len(), k + 1);
            prop_assert_eq!(p[0], NodeId(a as u32));
            prop_assert_eq!(*p.last().unwrap(), NodeId(b as u32));
            for w in p.windows(2) {
                prop_assert!(has_edge(&g, w[0], w[1], skip_type_only));
            }
        }
        (p, k) => prop_assert!(false, "somepath {:?} vs naive distance {:?}", p, k),
    }
    let all = e.allpaths(&set(s.n, &[a]), &set(s.n, &[b]));
    let ra = reach(s, a, skip_type_only);
    for v in 0..s.n {
        let naive = ra[v] && reach(s, v, skip_type_only)[b];
        prop_assert_eq!(all.contains(NodeId(v as u32)), naive);
    }
    Ok(())
}

fn check_affected(
    s: &Spec,
    modified: &[usize],
    deleted: &[usize],
    added: &[(usize, usize)],
    deleted_missing: &[(usize, usize)],
    entries: &[usize],
    policy: Policy,
) -> Result<(), TestCaseError> {
    let g = build(s);
    let e = Engine::new(&g);
    let mut cs = ChangeSet::new();
    for &m in modified {
        cs.push(ChangeKind::Modified, path_of(s, m % s.n));
    }
    for &d in deleted {
        cs.push(ChangeKind::Deleted, path_of(s, d % s.n));
    }
    let added: Vec<String> = added
        .iter()
        .map(|&(d, n)| join(DIRS[d], NAMES[n]))
        .collect();
    for p in &added {
        cs.push(ChangeKind::Added, p.as_str());
    }
    let gone: Vec<String> = deleted_missing
        .iter()
        .map(|&(d, n)| join(DIRS[d], NAMES[n]))
        .collect();
    for p in &gone {
        cs.push(ChangeKind::Deleted, p.as_str());
    }
    let entries: Vec<usize> = entries.iter().map(|&x| x % s.n).collect();
    let opts = AffectedOptions::default().policy(policy);
    let rep = e.affected(&cs, &set(s.n, &entries), &opts);

    let mut seed = vec![false; s.n];
    for &m in modified.iter().chain(deleted) {
        seed[m % s.n] = true;
    }
    let deleted_paths: Vec<String> = deleted.iter().map(|&d| path_of(s, d % s.n)).collect();
    let listing_changes: Vec<&String> = added.iter().chain(&gone).chain(&deleted_paths).collect();
    for &(f, d, name) in &s.probes {
        let probe = join(DIRS[d], NAMES[name]);
        if added
            .iter()
            .any(|a| *a == probe || a.starts_with(&format!("{probe}/")))
        {
            seed[f] = true;
        }
    }
    for &(f, d, p) in &s.members {
        let dir = DIRS[d];
        let glob = Glob::new(PATTERNS[p]).unwrap();
        for c in &listing_changes {
            let rest = if dir.is_empty() {
                Some(c.as_str())
            } else {
                c.strip_prefix(&format!("{dir}/"))
            };
            if rest.is_some_and(|r| glob.matches(r)) {
                seed[f] = true;
            }
        }
    }
    let uncertain = open_site_mask(s);

    let mut expect = BTreeMap::new();
    for &en in &entries {
        let closure = reach(s, en, false);
        let v = if (0..s.n).any(|i| closure[i] && seed[i]) {
            Verdict::Affected
        } else if (0..s.n).any(|i| closure[i] && uncertain[i]) {
            match policy {
                Policy::Affected => Verdict::Affected,
                Policy::Unknown => Verdict::Unknown,
                Policy::Ignore => Verdict::Unaffected,
            }
        } else {
            Verdict::Unaffected
        };
        if v != Verdict::Unaffected {
            expect.insert(en, v);
        }
    }
    let got: BTreeMap<usize, Verdict> = rep
        .entries
        .iter()
        .map(|r| (r.entry.0 as usize, r.verdict))
        .collect();
    prop_assert_eq!(&got, &expect);

    for r in &rep.entries {
        let w = &r.witness;
        prop_assert_eq!(*w.last().unwrap(), r.entry);
        for pair in w.windows(2) {
            prop_assert!(has_edge(&g, pair[1], pair[0], false));
        }
        let start = w[0].0 as usize;
        let targets = if r.cause.is_some() { &seed } else { &uncertain };
        prop_assert!(targets[start]);
        prop_assert_eq!(
            Some(w.len() - 1),
            dist(s, r.entry.0 as usize, targets, false)
        );
    }

    let rep2 = e.affected(&cs, &set(s.n, &entries), &opts.clone().after_change(true));
    let mut seed2 = seed.clone();
    for &(f, d, name) in &s.probes {
        let probe = join(DIRS[d], NAMES[name]);
        if gone
            .iter()
            .chain(&deleted_paths)
            .any(|a| *a == probe || a.starts_with(&format!("{probe}/")))
        {
            seed2[f] = true;
        }
    }
    let mut expect2 = BTreeMap::new();
    for &en in &entries {
        let closure = reach(s, en, false);
        let v = if (0..s.n).any(|i| closure[i] && seed2[i]) {
            Verdict::Affected
        } else {
            expect.get(&en).copied().unwrap_or(Verdict::Unaffected)
        };
        if v != Verdict::Unaffected {
            expect2.insert(en, v);
        }
    }
    let got2: BTreeMap<usize, Verdict> = rep2
        .entries
        .iter()
        .map(|r| (r.entry.0 as usize, r.verdict))
        .collect();
    prop_assert_eq!(&got2, &expect2);
    for r in rep2.entries.iter().filter(|r| r.cause.is_some()) {
        prop_assert!(seed2[r.witness[0].0 as usize]);
        prop_assert_eq!(
            Some(r.witness.len() - 1),
            dist(s, r.entry.0 as usize, &seed2, false)
        );
    }
    Ok(())
}

fn verify_floor_report(
    s: &Spec,
    unique_entries: &BTreeSet<usize>,
    r: &turborepo_trace_graph::FloorReport,
    skip_for: impl Fn(usize) -> bool,
) -> Result<(), TestCaseError> {
    let open = open_site_mask(s);
    let mut entry_sites: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    let mut expect_reached: BTreeMap<usize, usize> = BTreeMap::new();
    let mut expect_exclusive: BTreeMap<usize, usize> = BTreeMap::new();

    for &en in unique_entries {
        let closure = reach(s, en, skip_for(en));
        let sites: BTreeSet<usize> = (0..s.n).filter(|&i| closure[i] && open[i]).collect();
        if !sites.is_empty() {
            for &site in &sites {
                *expect_reached.entry(site).or_default() += 1;
            }
            if sites.len() == 1 {
                let only = *sites.iter().next().unwrap();
                *expect_exclusive.entry(only).or_default() += 1;
            }
            entry_sites.insert(en, sites);
        }
    }

    let expect_floor = entry_sites.len();
    prop_assert_eq!(r.entries, unique_entries.len());
    prop_assert_eq!(r.floor, expect_floor);

    let expect_open_sites: BTreeSet<usize> = (0..s.n).filter(|&i| open[i]).collect();
    let got_open_sites: BTreeSet<usize> = r.sites.iter().map(|site| site.node.0 as usize).collect();
    prop_assert_eq!(got_open_sites, expect_open_sites);

    for site in &r.sites {
        let idx = site.node.0 as usize;
        prop_assert!(!s.external[idx]);
        prop_assert_eq!(site.reached, expect_reached.get(&idx).copied().unwrap_or(0));
        prop_assert_eq!(
            site.exclusive,
            expect_exclusive.get(&idx).copied().unwrap_or(0)
        );
    }

    let mut remaining = entry_sites;
    let mut picked = BTreeSet::new();
    for pick in &r.greedy {
        prop_assert!(picked.insert(pick.site), "site picked twice");
        let node = r.sites[pick.site].node.0 as usize;
        let before = remaining.len();
        remaining.retain(|_, sites| {
            sites.remove(&node);
            !sites.is_empty()
        });
        prop_assert_eq!(pick.freed, before - remaining.len());
        prop_assert_eq!(pick.remaining, remaining.len());
    }
    prop_assert_eq!(remaining.len(), 0);
    if expect_floor == 0 {
        prop_assert!(r.greedy.is_empty());
    } else {
        prop_assert_eq!(r.greedy.last().map(|p| p.remaining), Some(0));
    }
    Ok(())
}

fn check_floor(
    s: &Spec,
    entries: &[usize],
    runtime_entries: &[usize],
    skip_type_only: bool,
) -> Result<(), TestCaseError> {
    let g = build(s);
    let e = engine(&g, skip_type_only);
    let opts = AffectedOptions::default();
    let entries_mod: Vec<usize> = entries.iter().map(|&x| x % s.n).collect();
    let unique_entries: BTreeSet<usize> = entries_mod.iter().copied().collect();
    let entry_set = set(s.n, &entries_mod);

    let freed = e.floor(&entry_set, &opts, usize::MAX);
    let weighted = e.floor_with(&entry_set, &opts, FloorOrder::Weighted, usize::MAX);
    prop_assert_eq!(
        (weighted.floor, &weighted.sites, &weighted.classes),
        (freed.floor, &freed.sites, &freed.classes)
    );
    verify_floor_report(s, &unique_entries, &freed, |_| skip_type_only)?;
    verify_floor_report(s, &unique_entries, &weighted, |_| skip_type_only)?;

    let affected_floor = e
        .affected(&ChangeSet::new(), &entry_set, &opts)
        .entries
        .iter()
        .filter(|x| x.verdict == Verdict::Affected && x.uncertain.is_some())
        .count();
    prop_assert_eq!(freed.floor, affected_floor);

    if !skip_type_only {
        let runtime_mod: Vec<usize> = runtime_entries.iter().map(|&x| x % s.n).collect();
        let runtime_set = set(s.n, &runtime_mod);
        let runtime_unique: BTreeSet<usize> = runtime_mod.into_iter().collect();
        let r_run = e.floor_for_runners(
            &entry_set,
            &runtime_set,
            &opts,
            FloorOrder::Freed,
            usize::MAX,
            &FloorAssumptions::default(),
        );
        let expect_runtime = unique_entries.intersection(&runtime_unique).count();
        prop_assert_eq!(r_run.runtime_entries, expect_runtime);
        verify_floor_report(s, &unique_entries, &r_run, |en| {
            runtime_unique.contains(&en)
        })?;
    }
    Ok(())
}

#[derive(Clone, Debug)]
enum NameOp {
    Shape(u32, Vec<usize>),
    Prefix(u32, Vec<usize>),
    Location(u32, Vec<usize>),
    Path(u32, Vec<usize>),
    Everything(u32),
}

fn seg_vec(min: usize, max: usize) -> impl Strategy<Value = Vec<usize>> {
    prop::collection::vec(0..SEGMENTS.len(), min..=max)
}

fn name_op() -> impl Strategy<Value = NameOp> {
    prop_oneof![
        (0u32..6, seg_vec(1, 3)).prop_map(|(n, s)| NameOp::Shape(n, s)),
        (0u32..6, seg_vec(1, 3)).prop_map(|(n, s)| NameOp::Prefix(n, s)),
        (0u32..6, seg_vec(0, 2)).prop_map(|(n, s)| NameOp::Location(n, s)),
        (0u32..6, seg_vec(1, 3)).prop_map(|(n, s)| NameOp::Path(n, s)),
        (0u32..6).prop_map(NameOp::Everything),
    ]
}

fn join_segs(segs: &[usize]) -> String {
    segs.iter()
        .map(|&i| SEGMENTS[i])
        .collect::<Vec<_>>()
        .join("/")
}

fn naive_shape_matches(path: &str, shape: &str) -> bool {
    let segs: Vec<&str> = path.split('/').collect();
    let sh: Vec<&str> = shape.split('/').collect();
    let (n, m) = (segs.len(), sh.len());
    if m == 0 || n < m {
        return false;
    }
    if segs.windows(m).any(|w| w == sh.as_slice()) {
        return true;
    }
    if m >= 2 && segs[n - m..n - 1] == sh[..m - 1] {
        let last = segs[n - 1];
        let want = sh[m - 1];
        return last
            .match_indices('.')
            .any(|(i, _)| i > 0 && &last[..i] == want);
    }
    false
}

fn naive_prefix_matches(path: &str, prefix: &str) -> bool {
    let segs: Vec<&str> = path.split('/').collect();
    (0..segs.len()).any(|i| segs[i..].join("/").starts_with(prefix))
}

fn check_name_index(ops: &[NameOp], queries: &[Vec<usize>]) -> Result<(), TestCaseError> {
    let mut ix = NameIndex::new();
    for op in ops {
        match op {
            NameOp::Shape(n, s) => ix.add_shape(NodeId(*n), &join_segs(s), 1),
            NameOp::Prefix(n, s) => ix.add_prefix(NodeId(*n), &join_segs(s), 1, true),
            NameOp::Location(n, s) => ix.add_location(NodeId(*n), &join_segs(s), 1),
            NameOp::Path(n, s) => ix.add_path(NodeId(*n), &join_segs(s), 1),
            NameOp::Everything(n) => ix.add_everything(NodeId(*n)),
        }
    }

    for q in queries {
        let path = join_segs(q);
        let mut got = BTreeSet::new();
        ix.named(&path, &mut |r, by| {
            let label = match by {
                NamedBy::Shape(s) => s.to_owned(),
                NamedBy::Location(d) => format!("@{d}"),
                NamedBy::Path(p) => format!("={p}"),
                NamedBy::Everything => "*".to_owned(),
            };
            got.insert((r.node.0, label));
        });

        let mut expect = BTreeSet::new();
        for op in ops {
            match op {
                NameOp::Shape(n, s) => {
                    let shape = join_segs(s);
                    if naive_shape_matches(&path, &shape) {
                        expect.insert((*n, shape));
                    }
                }
                NameOp::Prefix(n, s) => {
                    let shape = join_segs(s);
                    if naive_prefix_matches(&path, &shape) {
                        expect.insert((*n, shape));
                    }
                }
                NameOp::Location(n, s) => {
                    let dir = join_segs(s);
                    if dir.is_empty() || path.starts_with(&format!("{dir}/")) {
                        expect.insert((*n, format!("@{dir}")));
                    }
                }
                NameOp::Path(n, s) => {
                    let target = join_segs(s);
                    if path == target {
                        expect.insert((*n, format!("={target}")));
                    }
                }
                NameOp::Everything(n) => {
                    expect.insert((*n, "*".to_owned()));
                }
            }
        }
        prop_assert_eq!(got, expect, "path={:?}", path);
    }
    Ok(())
}

fn check_json_round_trip(s: &Spec) -> Result<(), TestCaseError> {
    let g = build(s);
    let j = g.to_json_string();
    let g2 = MemGraph::from_json_str(&j).unwrap();
    prop_assert_eq!(g2.to_json_string(), j);
    Ok(())
}

proptest! {
    #![proptest_config(proptest_config(DEFAULT_CASES))]

    #[test]
    fn rdeps_and_deps_match_naive(
        s in spec(),
        seeds in prop::collection::vec(0usize..40, 1..4),
        rdeps_depth in prop::option::of(0u32..4),
        deps_depth in prop::option::of(0u32..4),
        skip_type_only in any::<bool>(),
    ) {
        check_rdeps_and_deps(&s, &seeds, rdeps_depth, deps_depth, skip_type_only)?;
    }

    #[test]
    fn somepath_is_a_shortest_valid_path(
        s in spec(),
        a in 0usize..40,
        b in 0usize..40,
        skip_type_only in any::<bool>(),
    ) {
        check_somepath_and_allpaths(&s, a, b, skip_type_only)?;
    }

    #[test]
    fn affected_matches_naive(
        s in spec(),
        modified in prop::collection::vec(0usize..40, 0..3),
        deleted in prop::collection::vec(0usize..40, 0..2),
        added in prop::collection::vec((0..DIRS.len(), 0..NAMES.len()), 0..3),
        deleted_missing in prop::collection::vec((0..DIRS.len(), 0..NAMES.len()), 0..2),
        entries in prop::collection::vec(0usize..40, 1..10),
        policy in prop_oneof![Just(Policy::Affected), Just(Policy::Unknown), Just(Policy::Ignore)],
    ) {
        check_affected(&s, &modified, &deleted, &added, &deleted_missing, &entries, policy)?;
    }

    #[test]
    fn floor_matches_naive(
        s in spec(),
        entries in prop::collection::vec(0usize..40, 0..10),
        runtime_entries in prop::collection::vec(0usize..40, 0..10),
        skip_type_only in any::<bool>(),
    ) {
        check_floor(&s, &entries, &runtime_entries, skip_type_only)?;
    }

    #[test]
    fn name_index_matches_naive(
        ops in prop::collection::vec(name_op(), 1..16),
        queries in prop::collection::vec(seg_vec(1, 4), 1..8),
    ) {
        check_name_index(&ops, &queries)?;
    }

    #[test]
    fn json_round_trips(s in spec()) {
        check_json_round_trip(&s)?;
    }
}

proptest! {
    #![proptest_config(proptest_config(EXTENDED_CASES))]

    #[test]
    #[ignore = "extended proptest exploration"]
    fn rdeps_and_deps_match_naive_extended(
        s in spec(),
        seeds in prop::collection::vec(0usize..40, 1..4),
        rdeps_depth in prop::option::of(0u32..4),
        deps_depth in prop::option::of(0u32..4),
        skip_type_only in any::<bool>(),
    ) {
        check_rdeps_and_deps(&s, &seeds, rdeps_depth, deps_depth, skip_type_only)?;
    }

    #[test]
    #[ignore = "extended proptest exploration"]
    fn somepath_is_a_shortest_valid_path_extended(
        s in spec(),
        a in 0usize..40,
        b in 0usize..40,
        skip_type_only in any::<bool>(),
    ) {
        check_somepath_and_allpaths(&s, a, b, skip_type_only)?;
    }

    #[test]
    #[ignore = "extended proptest exploration"]
    fn affected_matches_naive_extended(
        s in spec(),
        modified in prop::collection::vec(0usize..40, 0..3),
        deleted in prop::collection::vec(0usize..40, 0..2),
        added in prop::collection::vec((0..DIRS.len(), 0..NAMES.len()), 0..3),
        deleted_missing in prop::collection::vec((0..DIRS.len(), 0..NAMES.len()), 0..2),
        entries in prop::collection::vec(0usize..40, 1..10),
        policy in prop_oneof![Just(Policy::Affected), Just(Policy::Unknown), Just(Policy::Ignore)],
    ) {
        check_affected(&s, &modified, &deleted, &added, &deleted_missing, &entries, policy)?;
    }

    #[test]
    #[ignore = "extended proptest exploration"]
    fn floor_matches_naive_extended(
        s in spec(),
        entries in prop::collection::vec(0usize..40, 0..10),
        runtime_entries in prop::collection::vec(0usize..40, 0..10),
        skip_type_only in any::<bool>(),
    ) {
        check_floor(&s, &entries, &runtime_entries, skip_type_only)?;
    }

    #[test]
    #[ignore = "extended proptest exploration"]
    fn name_index_matches_naive_extended(
        ops in prop::collection::vec(name_op(), 1..16),
        queries in prop::collection::vec(seg_vec(1, 4), 1..8),
    ) {
        check_name_index(&ops, &queries)?;
    }

    #[test]
    #[ignore = "extended proptest exploration"]
    fn json_round_trips_extended(s in spec()) {
        check_json_round_trip(&s)?;
    }
}

#[test]
fn failure_persistence_resolves_beside_graph_target_and_replays_saved_seeds() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(
        !manifest_dir
            .join("tests/props.proptest-regressions")
            .exists(),
        "legacy pre-consolidation persistence file should not sit at \
         tests/props.proptest-regressions"
    );
    assert!(manifest_dir.join("tests/graph/main.rs").is_file());
    assert_eq!(proptest_config(DEFAULT_CASES).source_file, Some(file!()));
    let _ = FileFailurePersistence::default().load_persisted_failures2(Some(file!()));

    let dir = tempfile::tempdir().unwrap();
    let graph_dir = dir.path().join("tests/graph");
    fs::create_dir_all(&graph_dir).unwrap();
    fs::write(graph_dir.join("main.rs"), "mod props;\n").unwrap();
    let props_path = graph_dir.join("props.rs");
    fs::write(&props_path, "").unwrap();

    let source_file: &'static str =
        Box::leak(props_path.to_string_lossy().into_owned().into_boxed_str());
    let mut runner = TestRunner::new(ProptestConfig {
        cases: 32,
        source_file: Some(source_file),
        failure_persistence: Some(Box::new(FileFailurePersistence::default())),
        ..ProptestConfig::default()
    });
    assert!(
        runner
            .run(&(0u32..100), |x| {
                prop_assert!(x < 10);
                Ok(())
            })
            .is_err()
    );

    let expected_corpus = dir.path().join("tests/proptest-regressions/props.txt");
    assert!(
        expected_corpus.is_file(),
        "expected FileFailurePersistence::default() to resolve beside tests/graph/main.rs at {}",
        expected_corpus.display()
    );
    let seeds = FileFailurePersistence::default().load_persisted_failures2(Some(source_file));
    assert_eq!(seeds.len(), 1);

    let replayed = AtomicUsize::new(0);
    let mut replay_runner = TestRunner::new(ProptestConfig {
        cases: 0,
        source_file: Some(source_file),
        failure_persistence: Some(Box::new(FileFailurePersistence::default())),
        ..ProptestConfig::default()
    });
    let err = replay_runner
        .run(&(0u32..100), |x| {
            replayed.fetch_add(1, Ordering::Relaxed);
            prop_assert!(x < 10);
            Ok(())
        })
        .unwrap_err();
    assert!(
        replayed.load(Ordering::Relaxed) >= 1,
        "expected persisted seed to replay: {err:?}"
    );
}
