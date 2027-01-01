use std::collections::{BTreeSet, HashMap, HashSet};

use petgraph::visit::EdgeRef;
use proptest::prelude::*;
use turborepo_graph_utils::{Error as GraphError, Walker};

use super::*;
use crate::{Building, TaskDefinitionInfo, TaskInfo};

const MAX_DAG_NODES: usize = 8;
const MAX_CYCLE_NODES: usize = 6;
const DEFAULT_DAG_CASES: u32 = 24;
const DEFAULT_CYCLE_CASES: u32 = 16;
const EXTENDED_DAG_CASES: u32 = 512;
const EXTENDED_CYCLE_CASES: u32 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GeneratedTaskInfo {
    cache: bool,
    persistent: bool,
    interruptible: bool,
}

impl Default for GeneratedTaskInfo {
    fn default() -> Self {
        Self {
            cache: true,
            persistent: false,
            interruptible: false,
        }
    }
}

impl TaskDefinitionInfo for GeneratedTaskInfo {
    fn cache(&self) -> bool {
        self.cache
    }

    fn persistent(&self) -> bool {
        self.persistent
    }

    fn interruptible(&self) -> bool {
        self.interruptible
    }

    fn interactive(&self) -> bool {
        false
    }
}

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

fn dag_spec_for(node_count: usize) -> impl Strategy<Value = GraphSpec> {
    let labels: Vec<usize> = (0..node_count).collect();
    let pairs: Vec<(usize, usize)> = (1..node_count)
        .flat_map(|dependent| (0..dependent).map(move |dependency| (dependent, dependency)))
        .collect();
    (
        Just(labels).prop_shuffle(),
        prop::collection::vec(prop::bool::weighted(0.35), pairs.len()),
    )
        .prop_map(move |(order, kept)| {
            let edges = pairs
                .iter()
                .zip(kept)
                .filter(|&(_, keep)| keep)
                .map(|(&(dependent, dependency), _)| (order[dependent], order[dependency]));
            GraphSpec::new(node_count, edges)
        })
}

fn dag_spec() -> impl Strategy<Value = GraphSpec> {
    (1usize..=MAX_DAG_NODES).prop_flat_map(dag_spec_for)
}

fn generated_task_info() -> impl Strategy<Value = GeneratedTaskInfo> {
    (any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(cache, persistent, interruptible)| {
        GeneratedTaskInfo {
            cache,
            persistent,
            interruptible,
        }
    })
}

fn watch_dag_spec() -> impl Strategy<Value = (GraphSpec, Vec<GeneratedTaskInfo>)> {
    dag_spec().prop_flat_map(|spec| {
        let node_count = spec.node_count;
        (
            Just(spec),
            prop::collection::vec(generated_task_info(), node_count),
        )
    })
}

fn cycle_spec_for(node_count: usize) -> impl Strategy<Value = GraphSpec> {
    let labels: Vec<usize> = (0..node_count).collect();
    (
        dag_spec_for(node_count),
        Just(labels).prop_shuffle(),
        2usize..=node_count,
    )
        .prop_map(move |(dag, cycle_order, cycle_len)| {
            let mut edges = dag.edges;
            for index in 0..cycle_len {
                edges.push((cycle_order[index], cycle_order[(index + 1) % cycle_len]));
            }
            GraphSpec::new(node_count, edges)
        })
}

fn cycle_spec() -> impl Strategy<Value = GraphSpec> {
    (2usize..=MAX_CYCLE_NODES).prop_flat_map(cycle_spec_for)
}

fn self_loop_spec_for(node_count: usize) -> impl Strategy<Value = GraphSpec> {
    (dag_spec_for(node_count), 0..node_count).prop_map(move |(dag, node)| {
        let mut edges = dag.edges;
        edges.push((node, node));
        GraphSpec::new(node_count, edges)
    })
}

fn self_loop_spec() -> impl Strategy<Value = GraphSpec> {
    (1usize..=MAX_DAG_NODES).prop_flat_map(self_loop_spec_for)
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

fn walk_production_order<T: TaskDefinitionInfo + Clone>(
    engine: &TaskGraph<Built, T>,
) -> Result<Vec<usize>, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(|error| format!("failed to build tokio runtime for walker: {error}"))?;
    runtime.block_on(async {
        let graph = engine.task_graph();
        let (walker, mut node_emitter) = Walker::new(graph).walk();
        let mut order = Vec::new();
        let mut saw_root = false;
        while let Some((index, done)) = node_emitter.recv().await {
            let weight = graph
                .node_weight(index)
                .ok_or_else(|| format!("walker emitted missing node {index:?}"))?;
            match weight {
                TaskNode::Root => {
                    if saw_root {
                        return Err("walker emitted root node more than once".to_string());
                    }
                    saw_root = true;
                }
                TaskNode::Task(task) => {
                    let node = parse_task_index(task)
                        .ok_or_else(|| format!("unexpected walker task {task}"))?;
                    order.push(node);
                }
            }
            done.send(true)
                .map_err(|_| format!("walker dropped completion receiver for {weight}"))?;
        }
        walker
            .wait()
            .await
            .map_err(|error| format!("walker failed: {error}"))?;
        if !saw_root {
            return Err("walker never emitted root node".to_string());
        }
        Ok(order)
    })
}

fn check_edges_and_topology<T: TaskDefinitionInfo + Clone>(
    spec: &GraphSpec,
    engine: &TaskGraph<Built, T>,
) -> Result<(), String> {
    let actual_edges = production_edges(engine)?;
    check_edges(spec, &actual_edges)?;
    topological_order(spec.node_count, actual_edges.iter().copied())
        .ok_or_else(|| format!("expected an acyclic graph, got edges {actual_edges:?}"))?;
    let walked_order = walk_production_order(engine)?;
    validate_topological_order(&walked_order, spec.node_count, &actual_edges)
}

fn build_direct_engine_with_info<T: TaskDefinitionInfo + Default + Clone>(
    spec: &GraphSpec,
    infos: &[T],
) -> TaskGraph<Built, T> {
    assert_eq!(
        infos.len(),
        spec.node_count,
        "task info length must match spec node count"
    );
    let mut engine: TaskGraph<Building, T> = TaskGraph::new();
    let ids: Vec<TaskId<'static>> = (0..spec.node_count).map(task_id).collect();
    for (id, info) in ids.iter().zip(infos.iter()) {
        engine.get_index(id);
        engine.add_definition(id.clone(), info.clone());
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

fn build_direct_engine(spec: &GraphSpec) -> TaskGraph<Built, TaskInfo> {
    let infos = vec![TaskInfo::default(); spec.node_count];
    build_direct_engine_with_info(spec, &infos)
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
        if !edges.insert((from, to)) {
            return Err(format!("duplicate graph edge ({from}, {to})"));
        }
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
            let index = parse_task_index(task).ok_or_else(|| format!("unexpected task {task}"))?;
            if !indices.insert(index) {
                return Err(format!("duplicate neighbor {index} for {id}"));
            }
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
    let graph = engine.task_graph();
    for (id, &index) in engine.task_lookup() {
        match graph.node_weight(index) {
            Some(TaskNode::Task(weight)) if weight == id => {}
            other => {
                return Err(format!(
                    "{label}: task_lookup[{id}] points to {other:?} instead of {id}"
                ));
            }
        }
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

    let mut induced_deps = vec![BTreeSet::new(); spec.node_count];
    let mut induced_dependents = vec![BTreeSet::new(); spec.node_count];
    let mut induced_dependents_adj = vec![Vec::new(); spec.node_count];
    for &(from, to) in &expected_edges {
        induced_deps[from].insert(to);
        induced_dependents[to].insert(from);
        induced_dependents_adj[to].push(from);
    }
    let all_packages: HashSet<PackageName> = (0..spec.node_count)
        .map(|node| PackageName::from(format!("p{node}")))
        .collect();
    let actual_pkg_tasks: BTreeSet<TaskId<'static>> = engine
        .task_ids_for_packages(&all_packages)
        .into_iter()
        .collect();
    if actual_pkg_tasks != expected_ids {
        return Err(format!(
            "{label}: task_ids_for_packages differs: expected {expected_ids:?}, got \
             {actual_pkg_tasks:?}"
        ));
    }
    for &node in expected_nodes {
        let id = task_id(node);
        let actual_deps = neighbor_indices(engine, &id, true)?;
        if actual_deps != induced_deps[node] {
            return Err(format!(
                "{label}: pruned dependencies of {id}: expected {:?}, got {actual_deps:?}",
                induced_deps[node]
            ));
        }
        let actual_dependents = neighbor_indices(engine, &id, false)?;
        if actual_dependents != induced_dependents[node] {
            return Err(format!(
                "{label}: pruned dependents of {id}: expected {:?}, got {actual_dependents:?}",
                induced_dependents[node]
            ));
        }
        let pkg = HashSet::from([PackageName::from(format!("p{node}"))]);
        let expected_impacted = mask_indices(&reachable(&induced_dependents_adj, [node]));
        let actual_impacted =
            node_indices(engine.tasks_impacted_by_packages(&pkg).into_iter().cloned())?;
        if actual_impacted != expected_impacted {
            return Err(format!(
                "{label}: pruned tasks_impacted_by_packages(p{node}): expected \
                 {expected_impacted:?}, got {actual_impacted:?}"
            ));
        }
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

fn watch_closure_mask(
    spec: &GraphSpec,
    deps_adj: &[Vec<usize>],
    dependents_adj: &[Vec<usize>],
    infos: &[GeneratedTaskInfo],
    seeds: &[usize],
) -> Vec<bool> {
    let mut seen = reachable(dependents_adj, seeds.iter().copied());
    let mut stack: Vec<usize> = (0..spec.node_count).filter(|&node| seen[node]).collect();
    while let Some(node) = stack.pop() {
        for &dep in &deps_adj[node] {
            if infos[dep].cache && !seen[dep] {
                seen[dep] = true;
                stack.push(dep);
            }
        }
    }
    for (node, flag) in seen.iter_mut().enumerate() {
        if infos[node].persistent && !infos[node].interruptible {
            *flag = false;
        }
    }
    seen
}

fn check_watch_spec(spec: &GraphSpec, infos: &[GeneratedTaskInfo]) -> Result<(), String> {
    let engine = build_direct_engine_with_info(spec, infos);
    let deps_adj = adjacency(spec, false);
    let dependents_adj = adjacency(spec, true);
    for (label, seed_nodes) in subsets(spec.node_count) {
        let seed_ids: HashSet<TaskId<'static>> = seed_nodes.iter().copied().map(task_id).collect();
        let packages: HashSet<PackageName> = seed_nodes
            .iter()
            .map(|&node| PackageName::from(format!("p{node}")))
            .collect();

        let expected_mask =
            watch_closure_mask(spec, &deps_adj, &dependents_adj, infos, &seed_nodes);
        let expected_nodes = mask_indices(&expected_mask);
        let expected_closure = index_set_from_mask(&expected_mask);

        let actual_closure = engine.watch_execution_closure_for_affected(&seed_ids);
        if actual_closure != expected_closure {
            return Err(format!(
                "watch_execution_closure_for_affected({label}): expected {expected_closure:?}, \
                 got {actual_closure:?}"
            ));
        }

        let retained_watch =
            build_direct_engine_with_info(spec, infos).retain_watch_affected_tasks(&seed_ids);
        check_retained_edges(
            spec,
            &retained_watch,
            &expected_nodes,
            &format!("watch retain_watch_affected_tasks({label})"),
        )?;
        if retained_watch.has_non_interruptible_tasks {
            return Err(format!(
                "watch retain_watch_affected_tasks({label}): retained non-interruptible \
                 persistent task"
            ));
        }

        let retained_subgraph =
            build_direct_engine_with_info(spec, infos).create_engine_for_subgraph(&packages);
        check_retained_edges(
            spec,
            &retained_subgraph,
            &expected_nodes,
            &format!("watch create_engine_for_subgraph({label})"),
        )?;
        if retained_subgraph.has_non_interruptible_tasks {
            return Err(format!(
                "watch create_engine_for_subgraph({label}): retained non-interruptible persistent \
                 task"
            ));
        }
    }
    Ok(())
}

fn check_direct_spec(spec: &GraphSpec, expect_acyclic: bool) -> Result<(), String> {
    let engine = build_direct_engine(spec);
    check_read_traversals(spec, &engine)?;
    if expect_acyclic {
        check_edges_and_topology(spec, &engine)?;
    } else {
        let edges = production_edges(&engine)?;
        check_edges(spec, &edges)?;
        if topological_order(spec.node_count, edges.iter().copied()).is_some() {
            return Err(format!(
                "expected a cyclic graph, got acyclic edges {edges:?}"
            ));
        }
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
            check_edges_and_topology(spec, &engine)
        }
        (None, Err(error)) => Err(format!("valid DAG was rejected: {error:?}")),
    }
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
        let repo_root = AbsoluteSystemPathBuf::try_from(repo.path()).unwrap();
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

fn assert_checked(label: &str, result: Result<(), String>) {
    if let Err(message) = result {
        panic!("{label}: {message}");
    }
}

#[test]
fn named_dag_shapes_match_simple_traversals() {
    let fixture = BuilderFixture::new(MAX_DAG_NODES);
    for (name, spec) in named_dag_specs() {
        assert_checked(name, check_direct_spec(&spec, true));
        assert_checked(name, check_builder_spec(&fixture, &spec));
    }
}

#[test]
fn named_cycle_shapes_are_rejected_at_the_task_graph_builder() {
    let fixture = BuilderFixture::new(MAX_DAG_NODES.max(MAX_CYCLE_NODES));
    for (name, spec) in named_cycle_specs() {
        assert_checked(name, check_direct_spec(&spec, false));
        assert_checked(name, check_builder_spec(&fixture, &spec));
    }
}

#[test]
fn generated_dags_match_simple_traversals() {
    proptest!(ProptestConfig::with_cases(DEFAULT_DAG_CASES), |(spec in dag_spec())| {
        prop_assert_eq!(check_direct_spec(&spec, true), Ok(()));
    });
}

#[test]
fn generated_dags_build_through_the_engine_builder() {
    let fixture = BuilderFixture::new(MAX_DAG_NODES);
    proptest!(ProptestConfig::with_cases(DEFAULT_DAG_CASES), |(spec in dag_spec())| {
        prop_assert_eq!(check_builder_spec(&fixture, &spec), Ok(()));
    });
}

#[test]
fn generated_watch_pruning_matches_simple_traversals() {
    proptest!(ProptestConfig::with_cases(DEFAULT_DAG_CASES), |((spec, infos) in watch_dag_spec())| {
        prop_assert_eq!(check_watch_spec(&spec, &infos), Ok(()));
    });
}

#[test]
fn generated_cycles_are_rejected_at_the_task_graph_builder() {
    let fixture = BuilderFixture::new(MAX_CYCLE_NODES);
    proptest!(ProptestConfig::with_cases(DEFAULT_CYCLE_CASES), |(spec in cycle_spec())| {
        prop_assert_eq!(check_direct_spec(&spec, false), Ok(()));
        prop_assert_eq!(check_builder_spec(&fixture, &spec), Ok(()));
    });
}

#[test]
fn generated_self_loops_are_rejected_at_the_task_graph_builder() {
    let fixture = BuilderFixture::new(MAX_DAG_NODES);
    proptest!(ProptestConfig::with_cases(DEFAULT_CYCLE_CASES), |(spec in self_loop_spec())| {
        prop_assert_eq!(check_builder_spec(&fixture, &spec), Ok(()));
    });
}

#[test]
#[ignore = "extended generated DAG exploration; run with --ignored"]
fn extended_generated_dag_exploration() {
    let fixture = BuilderFixture::new(MAX_DAG_NODES);
    proptest!(ProptestConfig::with_cases(EXTENDED_DAG_CASES), |((spec, infos) in watch_dag_spec())| {
        prop_assert_eq!(check_direct_spec(&spec, true), Ok(()));
        prop_assert_eq!(check_watch_spec(&spec, &infos), Ok(()));
        prop_assert_eq!(check_builder_spec(&fixture, &spec), Ok(()));
    });
}

#[test]
#[ignore = "extended generated cycle exploration; run with --ignored"]
fn extended_generated_cycle_exploration() {
    let fixture = BuilderFixture::new(MAX_CYCLE_NODES);
    proptest!(ProptestConfig::with_cases(EXTENDED_CYCLE_CASES), |(spec in cycle_spec())| {
        prop_assert_eq!(check_direct_spec(&spec, false), Ok(()));
        prop_assert_eq!(check_builder_spec(&fixture, &spec), Ok(()));
    });
}

#[test]
#[ignore = "extended generated self-loop exploration; run with --ignored"]
fn extended_generated_self_loop_exploration() {
    let fixture = BuilderFixture::new(MAX_DAG_NODES);
    proptest!(ProptestConfig::with_cases(EXTENDED_CYCLE_CASES), |(spec in self_loop_spec())| {
        prop_assert_eq!(check_builder_spec(&fixture, &spec), Ok(()));
    });
}
