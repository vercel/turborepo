use std::collections::{BTreeSet, HashMap, HashSet};

use petgraph::visit::EdgeRef;
use turborepo_graph_utils::Error as GraphError;

use super::*;
use crate::{Building, TaskDefinitionInfo, TaskInfo};

const MAX_DAG_NODES: usize = 8;
const MAX_CYCLE_NODES: usize = 6;
const DEFAULT_DAG_CASES: usize = 24;
const DEFAULT_CYCLE_CASES: usize = 16;
const EXTENDED_DAG_CASES: usize = 512;
const EXTENDED_CYCLE_CASES: usize = 256;
const MAX_CASES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
struct GraphSpec {
    node_count: usize,
    edges: Vec<(usize, usize)>,
}

impl GraphSpec {
    fn new(node_count: usize, edges: impl IntoIterator<Item = (usize, usize)>) -> Self {
        let edges: BTreeSet<(usize, usize)> = edges
            .into_iter()
            .filter(|&(from, to)| from < node_count && to < node_count)
            .collect();
        Self {
            node_count,
            edges: edges.into_iter().collect(),
        }
    }

    fn dependencies(&self, node: usize) -> Vec<usize> {
        self.edges
            .iter()
            .filter(|&&(from, _)| from == node)
            .map(|&(_, to)| to)
            .collect()
    }
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        let mut z = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        self.0 = z;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, upper: usize) -> usize {
        (self.next_u64() % upper as u64) as usize
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

fn random_dag(seed: u64) -> GraphSpec {
    let mut rng = Rng::new(seed ^ 0xD6E8_FEB8_6659_FD93);
    let node_count = 1 + rng.below(MAX_DAG_NODES);
    let mut order: Vec<usize> = (0..node_count).collect();
    rng.shuffle(&mut order);
    let density = [15, 35, 60][rng.below(3)];
    let mut edges = Vec::new();
    for later in 1..node_count {
        for earlier in 0..later {
            if rng.below(100) < density {
                edges.push((order[later], order[earlier]));
            }
        }
    }
    GraphSpec::new(node_count, edges)
}

fn random_cycle(seed: u64) -> GraphSpec {
    let mut rng = Rng::new(seed ^ 0xA5A5_5A5A_C3C3_3C3C);
    let node_count = 2 + rng.below(MAX_CYCLE_NODES - 1);
    let mut order: Vec<usize> = (0..node_count).collect();
    rng.shuffle(&mut order);
    let mut edges = Vec::new();
    for later in 1..node_count {
        for earlier in 0..later {
            if rng.below(100) < 25 {
                edges.push((order[later], order[earlier]));
            }
        }
    }
    let cycle_len = 2 + rng.below(node_count - 1);
    let cycle_nodes = &order[..cycle_len];
    for i in 0..cycle_len {
        edges.push((cycle_nodes[i], cycle_nodes[(i + 1) % cycle_len]));
    }
    GraphSpec::new(node_count, edges)
}

fn random_self_loop(seed: u64) -> GraphSpec {
    let base = random_dag(seed);
    let mut rng = Rng::new(seed ^ 0x1357_9BDF_2468_ACE0);
    let node = rng.below(base.node_count);
    let mut edges = base.edges.clone();
    edges.push((node, node));
    GraphSpec::new(base.node_count, edges)
}

fn named_dag_specs() -> Vec<(&'static str, GraphSpec)> {
    vec![
        ("single", GraphSpec::new(1, [])),
        ("chain-3", GraphSpec::new(3, [(0, 1), (1, 2)])),
        (
            "diamond",
            GraphSpec::new(4, [(0, 1), (0, 2), (1, 3), (2, 3)]),
        ),
        (
            "disconnected",
            GraphSpec::new(8, [(0, 1), (1, 2), (3, 4), (3, 5), (4, 6), (5, 6)]),
        ),
        (
            "shared-diamond",
            GraphSpec::new(6, [(0, 2), (0, 3), (1, 2), (1, 3), (4, 0), (4, 1), (5, 2)]),
        ),
    ]
}

fn named_cycle_specs() -> Vec<(&'static str, GraphSpec)> {
    vec![
        ("two-cycle", GraphSpec::new(2, [(0, 1), (1, 0)])),
        ("three-cycle", GraphSpec::new(3, [(0, 1), (1, 2), (2, 0)])),
        ("self-loop", GraphSpec::new(1, [(0, 0)])),
        (
            "cycle-plus-dag",
            GraphSpec::new(5, [(0, 1), (1, 0), (2, 3), (3, 4), (0, 2)]),
        ),
        (
            "cycle-plus-self",
            GraphSpec::new(2, [(0, 1), (1, 0), (0, 0)]),
        ),
    ]
}

fn task_id(node: usize) -> TaskId<'static> {
    TaskId::from_static(format!("p{node}"), "build".to_string())
}

fn parse_task_index(id: &TaskId) -> Option<usize> {
    if id.task() != "build" {
        return None;
    }
    id.package().strip_prefix('p')?.parse().ok()
}

fn adjacency(spec: &GraphSpec, reverse: bool) -> Vec<Vec<usize>> {
    let mut adj = vec![Vec::new(); spec.node_count];
    for &(from, to) in &spec.edges {
        if reverse {
            adj[to].push(from);
        } else {
            adj[from].push(to);
        }
    }
    for neighbors in &mut adj {
        neighbors.sort_unstable();
        neighbors.dedup();
    }
    adj
}

fn reachable(adj: &[Vec<usize>], starts: impl IntoIterator<Item = usize>) -> Vec<bool> {
    let mut seen = vec![false; adj.len()];
    let mut stack: Vec<usize> = starts.into_iter().collect();
    for &start in &stack {
        if let Some(flag) = seen.get_mut(start) {
            *flag = true;
        }
    }
    while let Some(node) = stack.pop() {
        for &next in &adj[node] {
            if !seen[next] {
                seen[next] = true;
                stack.push(next);
            }
        }
    }
    seen
}

fn mask_indices(mask: &[bool]) -> BTreeSet<usize> {
    mask.iter()
        .enumerate()
        .filter(|&(_, &seen)| seen)
        .map(|(index, _)| index)
        .collect()
}

fn index_set_from_mask(mask: &[bool]) -> HashSet<TaskId<'static>> {
    mask_indices(mask).into_iter().map(task_id).collect()
}

fn subsets(node_count: usize) -> Vec<(String, Vec<usize>)> {
    let mut result = vec![("empty".to_string(), Vec::new())];
    if node_count > 0 {
        result.push(("first".to_string(), vec![0]));
        result.push(("last".to_string(), vec![node_count - 1]));
    }
    result.push((
        "evens".to_string(),
        (0..node_count).filter(|index| index % 2 == 0).collect(),
    ));
    if node_count >= 2 {
        result.push(("pair".to_string(), vec![0, node_count / 2]));
    }
    result.push(("all".to_string(), (0..node_count).collect()));
    result
}

fn topological_order(
    node_count: usize,
    edges: impl IntoIterator<Item = (usize, usize)>,
) -> Option<Vec<usize>> {
    let mut prerequisites = vec![0usize; node_count];
    let mut dependents = vec![Vec::new(); node_count];
    let mut seen = BTreeSet::new();
    for (from, to) in edges {
        if from >= node_count || to >= node_count || !seen.insert((from, to)) {
            continue;
        }
        prerequisites[from] += 1;
        dependents[to].push(from);
    }
    let mut ready: BTreeSet<usize> = (0..node_count)
        .filter(|&node| prerequisites[node] == 0)
        .collect();
    let mut order = Vec::with_capacity(node_count);
    while let Some(node) = ready.pop_first() {
        order.push(node);
        for &dependent in &dependents[node] {
            prerequisites[dependent] -= 1;
            if prerequisites[dependent] == 0 {
                ready.insert(dependent);
            }
        }
    }
    (order.len() == node_count).then_some(order)
}

fn validate_topological_order(
    order: &[usize],
    node_count: usize,
    edges: &BTreeSet<(usize, usize)>,
) -> Result<(), String> {
    if order.len() != node_count {
        return Err(format!(
            "topological order covers {} of {node_count} nodes: {order:?}",
            order.len()
        ));
    }
    let mut position = vec![usize::MAX; node_count];
    for (index, &node) in order.iter().enumerate() {
        if node >= node_count || position[node] != usize::MAX {
            return Err(format!(
                "invalid node in topological order: {node} in {order:?}"
            ));
        }
        position[node] = index;
    }
    for &(from, to) in edges {
        if position[to] >= position[from] {
            return Err(format!(
                "dependency {to} is not before dependent {from} in order {order:?}"
            ));
        }
    }
    Ok(())
}

fn check_edges(spec: &GraphSpec, actual_edges: &BTreeSet<(usize, usize)>) -> Result<(), String> {
    let expected_edges: BTreeSet<(usize, usize)> = spec.edges.iter().copied().collect();
    if actual_edges != &expected_edges {
        return Err(format!(
            "edges differ: expected {expected_edges:?}, got {actual_edges:?}"
        ));
    }
    Ok(())
}

fn check_edges_and_topology(
    spec: &GraphSpec,
    actual_edges: &BTreeSet<(usize, usize)>,
) -> Result<(), String> {
    check_edges(spec, actual_edges)?;
    let order = topological_order(spec.node_count, actual_edges.iter().copied())
        .ok_or_else(|| format!("expected an acyclic graph, got edges {actual_edges:?}"))?;
    validate_topological_order(&order, spec.node_count, actual_edges)
}

fn build_direct_engine(spec: &GraphSpec) -> TaskGraph<Built, TaskInfo> {
    let mut engine: TaskGraph<Building, TaskInfo> = TaskGraph::new();
    let ids: Vec<TaskId<'static>> = (0..spec.node_count).map(task_id).collect();
    for id in &ids {
        engine.get_index(id);
        engine.add_definition(id.clone(), TaskInfo::default());
    }
    for &(from, to) in &spec.edges {
        let from_index = engine.get_index(&ids[from]);
        let to_index = engine.get_index(&ids[to]);
        engine.task_graph_mut().add_edge(from_index, to_index, ());
    }
    for (node, id) in ids.iter().enumerate() {
        if spec.dependencies(node).is_empty() {
            engine.connect_to_root(id);
        }
    }
    engine.seal()
}

fn production_edges<T: TaskDefinitionInfo + Clone>(
    engine: &TaskGraph<Built, T>,
) -> Result<BTreeSet<(usize, usize)>, String> {
    let graph = engine.task_graph();
    let mut edges = BTreeSet::new();
    for edge in graph.edge_references() {
        let source = graph
            .node_weight(edge.source())
            .ok_or_else(|| "edge source missing from graph".to_string())?;
        let target = graph
            .node_weight(edge.target())
            .ok_or_else(|| "edge target missing from graph".to_string())?;
        let (TaskNode::Task(from), TaskNode::Task(to)) = (source, target) else {
            continue;
        };
        let from = parse_task_index(from).ok_or_else(|| format!("unexpected graph task {from}"))?;
        let to = parse_task_index(to).ok_or_else(|| format!("unexpected graph task {to}"))?;
        edges.insert((from, to));
    }
    Ok(edges)
}

fn check_node_set<T: TaskDefinitionInfo + Clone>(
    spec: &GraphSpec,
    engine: &TaskGraph<Built, T>,
) -> Result<(), String> {
    let expected: BTreeSet<usize> = (0..spec.node_count).collect();
    let mut actual = BTreeSet::new();
    for id in engine.task_ids() {
        let index = parse_task_index(id).ok_or_else(|| format!("unexpected task {id}"))?;
        if !actual.insert(index) {
            return Err(format!("duplicate task for node {index}"));
        }
    }
    if actual != expected {
        return Err(format!(
            "nodes differ: expected {expected:?}, got {actual:?}"
        ));
    }
    let lookup: BTreeSet<usize> = engine
        .task_lookup()
        .keys()
        .map(|id| parse_task_index(id).ok_or_else(|| format!("unexpected lookup task {id}")))
        .collect::<Result<_, _>>()?;
    if lookup != expected {
        return Err(format!(
            "task_lookup differs: expected {expected:?}, got {lookup:?}"
        ));
    }
    Ok(())
}

fn neighbor_indices<T: TaskDefinitionInfo + Clone>(
    engine: &TaskGraph<Built, T>,
    id: &TaskId<'static>,
    dependencies: bool,
) -> Result<BTreeSet<usize>, String> {
    let nodes = if dependencies {
        engine.dependencies(id)
    } else {
        engine.dependents(id)
    }
    .ok_or_else(|| format!("task {id} missing from graph"))?;
    let mut indices = BTreeSet::new();
    for node in nodes {
        if let TaskNode::Task(task) = node {
            indices
                .insert(parse_task_index(task).ok_or_else(|| format!("unexpected task {task}"))?);
        }
    }
    Ok(indices)
}

fn node_indices(nodes: impl IntoIterator<Item = TaskNode>) -> Result<BTreeSet<usize>, String> {
    let mut indices = BTreeSet::new();
    for node in nodes {
        if let TaskNode::Task(task) = node {
            indices
                .insert(parse_task_index(&task).ok_or_else(|| format!("unexpected task {task}"))?);
        }
    }
    Ok(indices)
}

fn task_indices(ids: impl IntoIterator<Item = TaskId<'static>>) -> Result<BTreeSet<usize>, String> {
    ids.into_iter()
        .map(|id| parse_task_index(&id).ok_or_else(|| format!("unexpected task {id}")))
        .collect()
}

fn check_read_traversals<T: TaskDefinitionInfo + Clone>(
    spec: &GraphSpec,
    engine: &TaskGraph<Built, T>,
) -> Result<(), String> {
    check_node_set(spec, engine)?;
    let deps_adj = adjacency(spec, false);
    let dependents_adj = adjacency(spec, true);

    for node in 0..spec.node_count {
        let id = task_id(node);
        let expected_deps: BTreeSet<usize> = deps_adj[node].iter().copied().collect();
        let actual_deps = neighbor_indices(engine, &id, true)?;
        if actual_deps != expected_deps {
            return Err(format!(
                "direct dependencies of {id}: expected {expected_deps:?}, got {actual_deps:?}"
            ));
        }
        let expected_dependents: BTreeSet<usize> = dependents_adj[node].iter().copied().collect();
        let actual_dependents = neighbor_indices(engine, &id, false)?;
        if actual_dependents != expected_dependents {
            return Err(format!(
                "direct dependents of {id}: expected {expected_dependents:?}, got \
                 {actual_dependents:?}"
            ));
        }

        let expected_down = mask_indices(&reachable(&deps_adj, [node]));
        let actual_down = node_indices(engine.transitive_dependencies(&id).into_iter().cloned())?;
        if actual_down != expected_down {
            return Err(format!(
                "transitive dependencies of {id}: expected {expected_down:?}, got {actual_down:?}"
            ));
        }
        let expected_up = mask_indices(&reachable(&dependents_adj, [node]));
        let actual_up = node_indices(engine.transitive_dependents(&id).into_iter().cloned())?;
        if actual_up != expected_up {
            return Err(format!(
                "transitive dependents of {id}: expected {expected_up:?}, got {actual_up:?}"
            ));
        }
    }

    for (label, seed_nodes) in subsets(spec.node_count) {
        let seed_ids: HashSet<TaskId<'static>> = seed_nodes.iter().copied().map(task_id).collect();
        let expected_dependencies = mask_indices(&reachable(&deps_adj, seed_nodes.iter().copied()));
        let actual_dependencies = task_indices(engine.collect_task_dependencies(&seed_ids))?;
        if actual_dependencies != expected_dependencies {
            return Err(format!(
                "collect_task_dependencies({label}): expected {expected_dependencies:?}, got \
                 {actual_dependencies:?}"
            ));
        }

        let expected_dependents =
            mask_indices(&reachable(&dependents_adj, seed_nodes.iter().copied()));
        let actual_dependents = task_indices(engine.collect_task_dependents(&seed_ids))?;
        if actual_dependents != expected_dependents {
            return Err(format!(
                "collect_task_dependents({label}): expected {expected_dependents:?}, got \
                 {actual_dependents:?}"
            ));
        }

        let packages: HashSet<PackageName> = seed_nodes
            .iter()
            .map(|&node| PackageName::from(format!("p{node}")))
            .collect();
        let actual_impacted = node_indices(
            engine
                .tasks_impacted_by_packages(&packages)
                .into_iter()
                .cloned(),
        )?;
        if actual_impacted != expected_dependents {
            return Err(format!(
                "tasks_impacted_by_packages({label}): expected {expected_dependents:?}, got \
                 {actual_impacted:?}"
            ));
        }

        let affected_mask = reachable(&dependents_adj, seed_nodes.iter().copied());
        let affected_and_dependencies = reachable(
            &deps_adj,
            (0..spec.node_count).filter(|&node| affected_mask[node]),
        );
        let expected_closure: HashSet<TaskId<'static>> =
            index_set_from_mask(&affected_and_dependencies);
        let actual_closure = engine.execution_closure_for_affected(&seed_ids);
        if actual_closure != expected_closure {
            return Err(format!(
                "execution_closure_for_affected({label}): expected {expected_closure:?}, got \
                 {actual_closure:?}"
            ));
        }
        let watch_closure = engine.watch_execution_closure_for_affected(&seed_ids);
        if watch_closure != expected_closure {
            return Err(format!(
                "watch_execution_closure_for_affected({label}): expected {expected_closure:?}, \
                 got {watch_closure:?}"
            ));
        }
    }

    Ok(())
}

fn check_retained_edges<T: TaskDefinitionInfo + Clone>(
    spec: &GraphSpec,
    engine: &TaskGraph<Built, T>,
    expected_nodes: &BTreeSet<usize>,
    label: &str,
) -> Result<(), String> {
    let expected_ids: BTreeSet<TaskId<'static>> =
        expected_nodes.iter().copied().map(task_id).collect();
    let actual_ids: BTreeSet<TaskId<'static>> = engine.task_ids().cloned().collect();
    if actual_ids != expected_ids {
        return Err(format!(
            "{label}: expected tasks {expected_ids:?}, got {actual_ids:?}"
        ));
    }
    let lookup_ids: BTreeSet<TaskId<'static>> = engine.task_lookup().keys().cloned().collect();
    if lookup_ids != expected_ids {
        return Err(format!(
            "{label}: expected lookup {expected_ids:?}, got {lookup_ids:?}"
        ));
    }
    let definition_ids: BTreeSet<TaskId<'static>> =
        engine.task_definitions().keys().cloned().collect();
    if definition_ids != expected_ids {
        return Err(format!(
            "{label}: expected definitions {expected_ids:?}, got {definition_ids:?}"
        ));
    }
    if !engine.tasks().any(|node| *node == TaskNode::Root) {
        return Err(format!("{label}: root node was dropped"));
    }
    let expected_edges: BTreeSet<(usize, usize)> = spec
        .edges
        .iter()
        .copied()
        .filter(|(from, to)| expected_nodes.contains(from) && expected_nodes.contains(to))
        .collect();
    let actual_edges = production_edges(engine)?;
    if actual_edges != expected_edges {
        return Err(format!(
            "{label}: edges differ: expected {expected_edges:?}, got {actual_edges:?}"
        ));
    }
    Ok(())
}

fn check_retains(spec: &GraphSpec) -> Result<(), String> {
    let deps_adj = adjacency(spec, false);
    let dependents_adj = adjacency(spec, true);
    for (label, seed_nodes) in subsets(spec.node_count) {
        let seed_ids: HashSet<TaskId<'static>> = seed_nodes.iter().copied().map(task_id).collect();

        let affected_mask = reachable_closure_mask(spec, &deps_adj, &dependents_adj, &seed_nodes);
        let expected_affected: BTreeSet<usize> = mask_indices(&affected_mask);
        let retained = build_direct_engine(spec).retain_affected_tasks(&seed_ids);
        check_retained_edges(
            spec,
            &retained,
            &expected_affected,
            &format!("retain_affected_tasks({label})"),
        )?;

        let retained_watch = build_direct_engine(spec).retain_watch_affected_tasks(&seed_ids);
        check_retained_edges(
            spec,
            &retained_watch,
            &expected_affected,
            &format!("retain_watch_affected_tasks({label})"),
        )?;

        let dependency_mask = reachable(&deps_adj, seed_nodes.iter().copied());
        let expected_filtered = mask_indices(&dependency_mask);
        let retained_filtered = build_direct_engine(spec).retain_filtered_tasks(&seed_ids);
        check_retained_edges(
            spec,
            &retained_filtered,
            &expected_filtered,
            &format!("retain_filtered_tasks({label})"),
        )?;

        let subset_ids: HashSet<TaskId<'static>> =
            seed_nodes.iter().copied().map(task_id).collect();
        let retained_subset = build_direct_engine(spec).retain_task_subset(&subset_ids);
        let expected_subset: BTreeSet<usize> = seed_nodes.iter().copied().collect();
        check_retained_edges(
            spec,
            &retained_subset,
            &expected_subset,
            &format!("retain_task_subset({label})"),
        )?;

        let packages: HashSet<PackageName> = seed_nodes
            .iter()
            .map(|&node| PackageName::from(format!("p{node}")))
            .collect();
        let retained_subgraph = build_direct_engine(spec).create_engine_for_subgraph(&packages);
        check_retained_edges(
            spec,
            &retained_subgraph,
            &expected_affected,
            &format!("create_engine_for_subgraph({label})"),
        )?;
    }
    Ok(())
}

fn reachable_closure_mask(
    spec: &GraphSpec,
    deps_adj: &[Vec<usize>],
    dependents_adj: &[Vec<usize>],
    seeds: &[usize],
) -> Vec<bool> {
    let affected_mask = reachable(dependents_adj, seeds.iter().copied());
    reachable(
        deps_adj,
        (0..spec.node_count).filter(|&node| affected_mask[node]),
    )
}

fn check_direct_spec(spec: &GraphSpec) -> Result<(), String> {
    let engine = build_direct_engine(spec);
    check_read_traversals(spec, &engine)?;
    let edges = production_edges(&engine)?;
    check_edges(spec, &edges)?;
    if let Some(order) = topological_order(spec.node_count, edges.iter().copied()) {
        validate_topological_order(&order, spec.node_count, &edges)?;
    }
    check_retains(spec)
}

fn expected_cycle_kind(spec: &GraphSpec) -> Option<&'static str> {
    let simple_edges: Vec<(usize, usize)> = spec
        .edges
        .iter()
        .copied()
        .filter(|(from, to)| from != to)
        .collect();
    if topological_order(spec.node_count, simple_edges).is_none() {
        return Some("multi-node-cycle");
    }
    if spec.edges.iter().any(|(from, to)| from == to) {
        return Some("self-loop");
    }
    None
}

fn check_builder_spec(fixture: &BuilderFixture, spec: &GraphSpec) -> Result<(), String> {
    let expected_cycle = expected_cycle_kind(spec);
    let result = fixture.build(spec);
    match (expected_cycle, result) {
        (
            Some("multi-node-cycle"),
            Err(BuilderError::Graph(GraphError::CyclicDependencies { .. })),
        ) => Ok(()),
        (Some("self-loop"), Err(BuilderError::Graph(GraphError::SelfDependency(_)))) => Ok(()),
        (Some(kind), Err(other)) => Err(format!(
            "expected {kind} rejection, got different error {other:?}"
        )),
        (Some(kind), Ok(_)) => Err(format!("expected {kind} rejection, build succeeded")),
        (None, Ok(engine)) => {
            check_read_traversals(spec, &engine)?;
            let edges = production_edges(&engine)?;
            check_edges_and_topology(spec, &edges)
        }
        (None, Err(error)) => Err(format!("valid DAG was rejected: {error:?}")),
    }
}

fn shrink_spec(
    mut spec: GraphSpec,
    check: &impl Fn(&GraphSpec) -> Result<(), String>,
) -> (GraphSpec, String) {
    loop {
        let message = check(&spec).err().unwrap_or_else(|| {
            panic!("shrink_spec called on a passing spec: {spec:?}");
        });
        let mut improved = false;
        for edge_index in 0..spec.edges.len() {
            let mut candidate = spec.clone();
            candidate.edges.remove(edge_index);
            if check(&candidate).is_err() {
                spec = candidate;
                improved = true;
                break;
            }
        }
        if improved {
            continue;
        }
        if spec.node_count > 1 {
            let last = spec.node_count - 1;
            let mut candidate = spec.clone();
            candidate.node_count -= 1;
            candidate
                .edges
                .retain(|&(from, to)| from != last && to != last);
            if check(&candidate).is_err() {
                spec = candidate;
                improved = true;
            }
        }
        if !improved {
            return (spec, message);
        }
    }
}

fn run_case(
    label: &str,
    seed: u64,
    spec: GraphSpec,
    check: impl Fn(&GraphSpec) -> Result<(), String>,
) {
    if check(&spec).is_err() {
        let (minimized, message) = shrink_spec(spec, &check);
        panic!(
            "{label} failed for seed {seed} (replay with TURBO_TASK_GRAPH_SEED={seed}): \
             {message}\nminimized spec: {minimized:?}"
        );
    }
}

#[allow(clippy::disallowed_methods)]
fn configured_seed() -> Option<u64> {
    std::env::var("TURBO_TASK_GRAPH_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
}

#[allow(clippy::disallowed_methods)]
fn configured_cases(default: usize) -> usize {
    std::env::var("TURBO_TASK_GRAPH_CASES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
        .min(MAX_CASES)
}

struct BuilderFixture {
    _repo: TempDir,
    repo_root: AbsoluteSystemPathBuf,
    package_graph: PackageGraph,
    package_count: usize,
}

impl BuilderFixture {
    fn new(package_count: usize) -> Self {
        let repo = TempDir::with_prefix("generated-task-graph").unwrap();
        let repo_root = AbsoluteSystemPathBuf::new(repo.path().to_str().unwrap()).unwrap();
        let mut jsons = HashMap::new();
        for node in 0..package_count {
            let name = format!("p{node}");
            let path = repo_root.join_components(&["packages", &name, "package.json"]);
            let package_json = PackageJson {
                name: Some(Spanned::new(name)),
                dependencies: Some(Default::default()),
                ..Default::default()
            };
            jsons.insert(path, package_json);
        }
        let package_graph = mock_package_graph(&repo_root, jsons);
        Self {
            _repo: repo,
            repo_root,
            package_graph,
            package_count,
        }
    }

    fn build(&self, spec: &GraphSpec) -> Result<TaskGraph<Built, TaskDefinition>, BuilderError> {
        assert!(
            spec.node_count <= self.package_count,
            "spec has more nodes than the fixture packages"
        );
        let mut turbo_jsons = HashMap::new();
        turbo_jsons.insert(
            PackageName::Root,
            turbo_json(json!({ "tasks": { "build": {} } })),
        );
        for node in 0..spec.node_count {
            let depends_on: Vec<String> = spec
                .dependencies(node)
                .into_iter()
                .map(|dependency| format!("p{dependency}#build"))
                .collect();
            turbo_jsons.insert(
                PackageName::from(format!("p{node}")),
                turbo_json(json!({
                    "extends": ["//"],
                    "tasks": {
                        "build": { "dependsOn": depends_on }
                    }
                })),
            );
        }
        let loader = TestTurboJsonLoader::new(turbo_jsons);
        let workspaces: Vec<PackageName> = (0..spec.node_count)
            .map(|node| PackageName::from(format!("p{node}")))
            .collect();
        EngineBuilder::new(&self.repo_root, &self.package_graph, &loader, false)
            .with_tasks(Some(Spanned::new(TaskName::from("build"))))
            .with_workspaces(workspaces)
            .build()
    }
}

fn run_dag_cases(default_cases: usize) {
    for (name, spec) in named_dag_specs() {
        run_case(name, 0, spec, check_direct_spec);
    }
    let seed = configured_seed();
    let cases = if seed.is_some() {
        1
    } else {
        configured_cases(default_cases)
    };
    for index in 0..cases {
        let case_seed = seed.unwrap_or(index as u64);
        let spec = random_dag(case_seed);
        run_case(
            "generated-dag-traversals",
            case_seed,
            spec,
            check_direct_spec,
        );
    }
    let fixture = BuilderFixture::new(MAX_DAG_NODES);
    for index in 0..cases {
        let case_seed = seed.unwrap_or(index as u64);
        let spec = random_dag(case_seed);
        let check = |spec: &GraphSpec| check_builder_spec(&fixture, spec);
        run_case("generated-dag-builder", case_seed, spec, check);
    }
}

fn run_cycle_cases(default_cases: usize) {
    for (name, spec) in named_cycle_specs() {
        run_case(name, 0, spec, check_direct_spec);
    }
    let fixture = BuilderFixture::new(MAX_CYCLE_NODES.max(MAX_DAG_NODES));
    for (name, spec) in named_cycle_specs() {
        let check = |spec: &GraphSpec| check_builder_spec(&fixture, spec);
        run_case(name, 0, spec, check);
    }
    let seed = configured_seed();
    let cases = if seed.is_some() {
        1
    } else {
        configured_cases(default_cases)
    };
    for index in 0..cases {
        let case_seed = seed.unwrap_or(index as u64);
        let spec = random_cycle(case_seed);
        run_case(
            "generated-cycle-direct",
            case_seed,
            spec.clone(),
            check_direct_spec,
        );
        let check = |spec: &GraphSpec| check_builder_spec(&fixture, spec);
        run_case("generated-cycle-builder", case_seed, spec, check);
    }
    for index in 0..cases {
        let case_seed = seed.unwrap_or(index as u64);
        let spec = random_self_loop(case_seed);
        let check = |spec: &GraphSpec| check_builder_spec(&fixture, spec);
        run_case("generated-self-loop-builder", case_seed, spec, check);
    }
}

#[test]
fn generated_dags_match_simple_traversals() {
    run_dag_cases(DEFAULT_DAG_CASES);
}

#[test]
fn generated_cycles_are_rejected_at_the_task_graph_builder() {
    run_cycle_cases(DEFAULT_CYCLE_CASES);
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn extended_generated_task_graph_exploration() {
    run_dag_cases(EXTENDED_DAG_CASES);
    run_cycle_cases(EXTENDED_CYCLE_CASES);
}
