use std::{collections::HashMap, hash::Hash};

use futures::{StreamExt, future::join_all, stream::FuturesUnordered};
use petgraph::{
    Direction,
    visit::{IntoNeighborsDirected, IntoNodeIdentifiers},
};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
};
use tracing::trace;

pub struct Walker<N, S> {
    marker: std::marker::PhantomData<S>,
    cancel: watch::Sender<bool>,
    node_events: mpsc::Receiver<(N, oneshot::Sender<bool>)>,
    join_handles: FuturesUnordered<JoinHandle<()>>,
}

pub struct Start;
pub struct Walking;

pub type WalkMessage<N> = (N, oneshot::Sender<bool>);

impl<N: Eq + Hash + Copy + Send + 'static> Walker<N, Start> {
    /// Create a new graph walker for a DAG that emits nodes only once all of
    /// their dependencies have been processed.
    ///
    /// The graph **must** be a DAG. If the graph contains cycles, the walker
    /// will deadlock: nodes in a cycle each wait indefinitely for their
    /// dependency's completion signal. Cycle detection is the caller's
    /// responsibility — see `validate_graph` in this crate.
    ///
    /// The graph should not be modified after a walker is created as the nodes
    /// emitted might no longer exist or might miss newly added edges.
    pub fn new<G: IntoNodeIdentifiers<NodeId = N> + IntoNeighborsDirected>(graph: G) -> Self {
        let (cancel, cancel_rx) = watch::channel(false);
        let mut txs = HashMap::new();
        let mut rxs = HashMap::new();
        for node in graph.node_identifiers() {
            let (tx, rx) = broadcast::channel::<bool>(1);
            txs.insert(node, tx);
            rxs.insert(node, rx);
        }
        // We will be emitting at most txs.len() nodes so emitting a node should never
        // block
        //
        // Always have at least 1 entry in buffer or this will panic
        let (node_tx, node_rx) = mpsc::channel(std::cmp::max(txs.len(), 1));
        let join_handles = FuturesUnordered::new();
        for node in graph.node_identifiers() {
            let Some(tx) = txs.remove(&node) else {
                trace!("Graph walker node did not have a sender");
                continue;
            };
            let mut cancel_rx = cancel_rx.clone();
            let node_tx = node_tx.clone();
            let mut deps_rx = graph
                .neighbors_directed(node, Direction::Outgoing)
                .filter_map(|dep| match rxs.get(&dep) {
                    Some(rx) => Some(rx.resubscribe()),
                    None => {
                        trace!("Graph walker dependency did not have a receiver");
                        None
                    }
                })
                .collect::<Vec<_>>();

            join_handles.push(tokio::spawn(async move {
                let deps_fut = join_all(deps_rx.iter_mut().map(|rx| rx.recv()));

                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => {
                    }
                    results = deps_fut => {
                        for res in results {
                            match res {
                                Ok(false) => {
                                    tx.send(false).ok();
                                    return;
                                }
                                Ok(true) => (),
                                Err(broadcast::error::RecvError::Closed) => {
                                    return;
                                }
                                Err(broadcast::error::RecvError::Lagged(x)) => {
                                    debug_assert!(false, "A node finished {x} more times than expected");
                                    trace!("A node finished {x} more times than expected");
                                }
                            }
                        }

                        let (callback_tx, callback_rx) = oneshot::channel::<bool>();
                        if node_tx.send((node, callback_tx)).await.is_err() {
                            trace!("Receiver was dropped before walk finished without calling cancel");
                            return;
                        }
                        let Ok(callback_result) = callback_rx.await else {
                            trace!("Callback sender was dropped without sending a finish signal");
                            return;
                        };
                        // Send errors indicate that there are no receivers which
                        // happens when this node has no dependents
                        tx.send(callback_result).ok();
                    }
                }
            }));
        }

        debug_assert!(txs.is_empty());

        Self {
            cancel,
            node_events: node_rx,
            join_handles,
            marker: std::marker::PhantomData,
        }
    }

    /// Start walking the graph and return a channel that emits node
    /// indices once all of the nodes dependencies have finished.
    /// It is up to the caller to use the oneshot channel to mark
    /// a node as being done.
    pub fn walk(self) -> (Walker<N, Walking>, mpsc::Receiver<WalkMessage<N>>) {
        let Self {
            cancel,
            node_events,
            join_handles,
            ..
        } = self;
        let (_unused_tx, unused_node_events) = mpsc::channel(1);
        (
            Walker {
                marker: std::marker::PhantomData,
                cancel,
                node_events: unused_node_events,
                join_handles,
            },
            node_events,
        )
    }
}

impl<N> Walker<N, Walking> {
    /// Cancel the walk
    /// Any nodes that are already in the queue to be emitted will still be
    /// sent, but no new nodes will be sent.
    pub fn cancel(&mut self) -> Result<(), watch::error::SendError<bool>> {
        self.cancel.send(true)
    }

    /// Consumes the watcher and waits for all futures to be finished.
    /// Primarily used after the walk is canceled to ensure all tasks
    /// have been stopped.
    pub async fn wait(self) -> Result<(), tokio::task::JoinError> {
        let Self {
            mut join_handles, ..
        } = self;
        while let Some(result) = join_handles.next().await {
            result?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::{HashMap, HashSet},
        time::Duration,
    };

    use petgraph::{Graph, graph::NodeIndex};
    use proptest::{
        prelude::*,
        test_runner::{Config as ProptestConfig, TestRunner, contextualize_config},
    };

    use super::*;

    const RECV_TIMEOUT: Duration = Duration::from_secs(5);
    const DEFAULT_CASES: u32 = 64;
    const EXTENDED_CASES: u32 = 512;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum NodeOutcome {
        Pass,
        Fail,
        Drop,
    }

    fn resolve_callback(done: oneshot::Sender<bool>, outcome: NodeOutcome) {
        match outcome {
            NodeOutcome::Pass => done.send(true).expect("walker dropped callback receiver"),
            NodeOutcome::Fail => done.send(false).expect("walker dropped callback receiver"),
            NodeOutcome::Drop => drop(done),
        }
    }

    async fn recv_with_timeout<N>(
        rx: &mut mpsc::Receiver<WalkMessage<N>>,
    ) -> Option<WalkMessage<N>> {
        tokio::time::timeout(RECV_TIMEOUT, rx.recv())
            .await
            .expect("walker timed out waiting for node emission or channel close")
    }

    struct WalkDriver {
        walker: Walker<NodeIndex, Walking>,
        rx: mpsc::Receiver<WalkMessage<NodeIndex>>,
        pending: HashMap<NodeIndex, oneshot::Sender<bool>>,
        seen: HashSet<NodeIndex>,
    }

    impl WalkDriver {
        fn new<N, E>(graph: &Graph<N, E>) -> Self {
            let (walker, rx) = Walker::new(graph).walk();
            Self {
                walker,
                rx,
                pending: HashMap::new(),
                seen: HashSet::new(),
            }
        }

        async fn recv_expected(&mut self, expected: &[NodeIndex]) {
            let expected_set: HashSet<NodeIndex> = expected.iter().copied().collect();
            assert_eq!(
                expected_set.len(),
                expected.len(),
                "expected set must not contain duplicate nodes"
            );

            let mut received = HashSet::with_capacity(expected_set.len());
            while received.len() < expected_set.len() {
                let Some((node, done)) = recv_with_timeout(&mut self.rx).await else {
                    panic!(
                        "walker closed channel early: received {received:?}, expected \
                         {expected_set:?}"
                    );
                };
                assert!(
                    self.seen.insert(node),
                    "walker emitted node {node:?} more than once"
                );
                assert!(
                    expected_set.contains(&node),
                    "walker emitted unexpected node {node:?}; expected one of {expected_set:?}"
                );
                received.insert(node);
                self.pending.insert(node, done);
            }
            assert_eq!(received, expected_set);
        }

        async fn assert_none_ready(&mut self) {
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            match self.rx.try_recv() {
                Err(mpsc::error::TryRecvError::Empty) => {}
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    panic!("walker closed channel while pending callbacks were still held");
                }
                Ok((node, _)) => {
                    panic!("walker emitted node {node:?} before its dependencies completed");
                }
            }
        }

        fn complete(&mut self, node: NodeIndex, outcome: NodeOutcome) {
            let done = self
                .pending
                .remove(&node)
                .unwrap_or_else(|| panic!("node {node:?} is not pending"));
            resolve_callback(done, outcome);
        }

        fn cancel(&mut self) {
            self.walker
                .cancel()
                .expect("cancel should succeed while walker tasks are active");
        }

        async fn finish(mut self) -> HashSet<NodeIndex> {
            assert!(
                self.pending.is_empty(),
                "{} pending callbacks were not resolved before finish",
                self.pending.len()
            );
            if let Some((node, _)) = recv_with_timeout(&mut self.rx).await {
                panic!("walker emitted unexpected trailing node {node:?}");
            }
            tokio::time::timeout(RECV_TIMEOUT, self.walker.wait())
                .await
                .expect("walker wait timed out")
                .expect("walker tasks should join cleanly");
            self.seen
        }
    }

    #[tokio::test]
    async fn empty_graph_and_linear_chain_emit_in_dependency_order() {
        let empty: Graph<&str, ()> = Graph::new();
        let driver = WalkDriver::new(&empty);
        assert!(driver.finish().await.is_empty());

        let mut g = Graph::new();
        let a = g.add_node("a");
        let b = g.add_node("b");
        let c = g.add_node("c");
        g.add_edge(a, b, ());
        g.add_edge(b, c, ());

        let mut driver = WalkDriver::new(&g);
        driver.recv_expected(&[c]).await;
        driver.complete(c, NodeOutcome::Pass);
        driver.recv_expected(&[b]).await;
        driver.complete(b, NodeOutcome::Pass);
        driver.recv_expected(&[a]).await;
        driver.complete(a, NodeOutcome::Pass);

        assert_eq!(driver.finish().await, HashSet::from([a, b, c]));
    }

    #[tokio::test]
    async fn join_readiness_holds_ancestor_until_every_dependency_completes() {
        let mut g = Graph::new();
        let a = g.add_node("a");
        let b = g.add_node("b");
        let c = g.add_node("c");
        let d = g.add_node("d");
        let e = g.add_node("e");
        g.add_edge(a, b, ());
        g.add_edge(a, d, ());
        g.add_edge(b, c, ());
        g.add_edge(d, e, ());

        for ((first_leaf, first_mid), (second_leaf, second_mid)) in
            [((c, b), (e, d)), ((e, d), (c, b))]
        {
            let mut driver = WalkDriver::new(&g);
            driver.recv_expected(&[c, e]).await;

            driver.complete(first_leaf, NodeOutcome::Pass);
            driver.recv_expected(&[first_mid]).await;
            driver.complete(first_mid, NodeOutcome::Pass);
            driver.assert_none_ready().await;

            driver.complete(second_leaf, NodeOutcome::Pass);
            driver.recv_expected(&[second_mid]).await;
            driver.assert_none_ready().await;

            driver.complete(second_mid, NodeOutcome::Pass);
            driver.recv_expected(&[a]).await;
            driver.complete(a, NodeOutcome::Pass);

            assert_eq!(driver.finish().await, HashSet::from([a, b, c, d, e]));
        }
    }

    #[tokio::test]
    async fn independent_branches_advance_while_sibling_callback_is_held() {
        let mut g = Graph::new();
        let a = g.add_node("a");
        let b = g.add_node("b");
        let c = g.add_node("c");
        let d = g.add_node("d");
        let e = g.add_node("e");
        g.add_edge(a, b, ());
        g.add_edge(b, c, ());
        g.add_edge(d, e, ());
        g.add_edge(e, c, ());

        for ((active_mid, active_root), (held_mid, held_root)) in
            [((b, a), (e, d)), ((e, d), (b, a))]
        {
            let mut driver = WalkDriver::new(&g);
            driver.recv_expected(&[c]).await;
            driver.complete(c, NodeOutcome::Pass);

            driver.recv_expected(&[b, e]).await;

            driver.complete(active_mid, NodeOutcome::Pass);
            driver.recv_expected(&[active_root]).await;
            driver.complete(active_root, NodeOutcome::Pass);
            driver.assert_none_ready().await;

            driver.complete(held_mid, NodeOutcome::Pass);
            driver.recv_expected(&[held_root]).await;
            driver.complete(held_root, NodeOutcome::Pass);

            assert_eq!(driver.finish().await, HashSet::from([a, b, c, d, e]));
        }
    }

    #[tokio::test]
    async fn failed_and_dropped_callbacks_cancel_transitive_dependents_without_blocking_siblings() {
        let mut g = Graph::new();
        let a = g.add_node("a");
        let b = g.add_node("b");
        let c = g.add_node("c");
        let d = g.add_node("d");
        let e = g.add_node("e");
        let f = g.add_node("f");
        g.add_edge(a, b, ());
        g.add_edge(b, c, ());
        g.add_edge(a, d, ());
        g.add_edge(d, e, ());
        g.add_edge(c, f, ());
        g.add_edge(e, f, ());

        for failure in [NodeOutcome::Fail, NodeOutcome::Drop] {
            let mut driver = WalkDriver::new(&g);
            driver.recv_expected(&[f]).await;
            driver.complete(f, NodeOutcome::Pass);
            driver.recv_expected(&[c, e]).await;

            driver.complete(e, failure);
            driver.complete(c, NodeOutcome::Pass);
            driver.recv_expected(&[b]).await;
            driver.complete(b, NodeOutcome::Pass);
            assert_eq!(driver.finish().await, HashSet::from([f, e, c, b]));

            let mut driver = WalkDriver::new(&g);
            driver.recv_expected(&[f]).await;
            driver.complete(f, NodeOutcome::Pass);
            driver.recv_expected(&[c, e]).await;

            driver.complete(c, NodeOutcome::Pass);
            driver.recv_expected(&[b]).await;
            driver.complete(b, NodeOutcome::Pass);
            driver.assert_none_ready().await;

            driver.complete(e, failure);
            assert_eq!(driver.finish().await, HashSet::from([f, e, c, b]));
        }
    }

    #[tokio::test]
    async fn cancel_while_callbacks_are_held_blocks_new_dependents_and_drains() {
        let mut chain = Graph::new();
        let a = chain.add_node("a");
        let b = chain.add_node("b");
        let c = chain.add_node("c");
        chain.add_edge(a, b, ());
        chain.add_edge(b, c, ());

        let mut driver = WalkDriver::new(&chain);
        driver.recv_expected(&[c]).await;
        driver.cancel();
        driver.complete(c, NodeOutcome::Pass);
        assert_eq!(driver.finish().await, HashSet::from([c]));

        let mut diamond = Graph::new();
        let a = diamond.add_node("a");
        let b = diamond.add_node("b");
        let c = diamond.add_node("c");
        let d = diamond.add_node("d");
        let e = diamond.add_node("e");
        let f = diamond.add_node("f");
        diamond.add_edge(a, b, ());
        diamond.add_edge(b, c, ());
        diamond.add_edge(a, d, ());
        diamond.add_edge(d, e, ());
        diamond.add_edge(c, f, ());
        diamond.add_edge(e, f, ());

        for second_outcome in [NodeOutcome::Pass, NodeOutcome::Drop] {
            let mut driver = WalkDriver::new(&diamond);
            driver.recv_expected(&[f]).await;
            driver.complete(f, NodeOutcome::Pass);
            driver.recv_expected(&[c, e]).await;

            driver.cancel();
            driver.complete(c, NodeOutcome::Pass);
            driver.complete(e, second_outcome);

            assert_eq!(driver.finish().await, HashSet::from([f, c, e]));
        }
    }

    #[tokio::test]
    async fn cancel_drains_already_queued_leaves_without_emitting_dependents() {
        let mut g = Graph::new();
        let a = g.add_node("a");
        let b = g.add_node("b");
        let c = g.add_node("c");
        let d = g.add_node("d");
        let e = g.add_node("e");
        g.add_edge(a, b, ());
        g.add_edge(a, d, ());
        g.add_edge(b, c, ());
        g.add_edge(d, e, ());

        let leaves = HashSet::from([c, e]);
        let (mut walker, mut rx) = Walker::new(&g).walk();

        let (first, first_done) = recv_with_timeout(&mut rx)
            .await
            .expect("walker should emit at least one leaf");
        assert!(
            leaves.contains(&first),
            "first emitted node {first:?} must be a leaf"
        );

        walker.cancel().expect("cancel should succeed");
        first_done.send(true).unwrap();

        let mut seen = HashSet::from([first]);
        while let Some((node, done)) = recv_with_timeout(&mut rx).await {
            assert!(seen.insert(node), "duplicate emission for {node:?}");
            assert!(
                leaves.contains(&node),
                "walker emitted dependent node {node:?} after cancel"
            );
            done.send(true).unwrap();
        }

        tokio::time::timeout(RECV_TIMEOUT, walker.wait())
            .await
            .expect("walker wait timed out after cancel")
            .expect("walker tasks should join cleanly");
    }

    #[tokio::test]
    async fn dropping_receiver_without_cancel_drains_on_wait() {
        let mut g = Graph::new();
        let a = g.add_node("a");
        let b = g.add_node("b");
        let c = g.add_node("c");
        g.add_edge(a, b, ());
        g.add_edge(b, c, ());

        let (walker, mut rx) = Walker::new(&g).walk();
        let (first, first_done) = recv_with_timeout(&mut rx)
            .await
            .expect("leaf should be emitted");
        assert_eq!(first, c);

        drop(rx);
        first_done.send(true).unwrap();

        tokio::time::timeout(RECV_TIMEOUT, walker.wait())
            .await
            .expect("walker wait timed out after receiver drop")
            .expect("walker tasks should join cleanly");
    }

    #[derive(Clone, Debug)]
    struct DagCase {
        node_count: usize,
        // Strictly upper-triangular edges (u, v) with u < v, where u depends on v.
        edges: Vec<(usize, usize)>,
        outcomes: Vec<NodeOutcome>,
        priorities: Vec<u8>,
    }

    fn dag_case_strategy(max_nodes: usize) -> impl Strategy<Value = DagCase> {
        (0usize..=max_nodes).prop_flat_map(|node_count| {
            let edge_slots = node_count * node_count.saturating_sub(1) / 2;
            let edges_strat = proptest::collection::vec(
                prop_oneof![1 => Just(true), 2 => Just(false)],
                edge_slots,
            );
            let outcomes_strat = proptest::collection::vec(
                prop_oneof![
                    4 => Just(NodeOutcome::Pass),
                    1 => Just(NodeOutcome::Fail),
                    1 => Just(NodeOutcome::Drop),
                ],
                node_count,
            );
            let priorities_strat = proptest::collection::vec(any::<u8>(), node_count);

            (edges_strat, outcomes_strat, priorities_strat).prop_map(
                move |(edge_bits, outcomes, priorities)| {
                    let mut edges = Vec::new();
                    let mut bit_idx = 0;
                    for u in 0..node_count {
                        for v in (u + 1)..node_count {
                            if edge_bits[bit_idx] {
                                edges.push((u, v));
                            }
                            bit_idx += 1;
                        }
                    }
                    DagCase {
                        node_count,
                        edges,
                        outcomes,
                        priorities,
                    }
                },
            )
        })
    }

    fn proptest_config(cases: u32) -> ProptestConfig {
        contextualize_config(ProptestConfig {
            cases,
            source_file: Some(file!()),
            ..ProptestConfig::default()
        })
    }

    fn build_dag(case: &DagCase) -> (Graph<usize, ()>, Vec<NodeIndex>, Vec<Vec<usize>>) {
        let mut g = Graph::new();
        let nodes: Vec<NodeIndex> = (0..case.node_count).map(|i| g.add_node(i)).collect();
        let mut deps = vec![Vec::new(); case.node_count];
        for &(u, v) in &case.edges {
            g.add_edge(nodes[u], nodes[v], ());
            deps[u].push(v);
        }
        (g, nodes, deps)
    }

    fn expected_emitted_nodes(case: &DagCase) -> HashSet<usize> {
        let mut deps = vec![Vec::new(); case.node_count];
        for &(u, v) in &case.edges {
            deps[u].push(v);
        }

        // u < v for every edge, so reverse order evaluates dependencies before
        // dependents.
        let mut emitted = vec![false; case.node_count];
        for node in (0..case.node_count).rev() {
            emitted[node] = deps[node]
                .iter()
                .all(|&dep| emitted[dep] && case.outcomes[dep] == NodeOutcome::Pass);
        }

        (0..case.node_count).filter(|&n| emitted[n]).collect()
    }

    fn next_pending_node(
        pending: &HashMap<NodeIndex, oneshot::Sender<bool>>,
        graph: &Graph<usize, ()>,
        priorities: &[u8],
    ) -> NodeIndex {
        *pending
            .keys()
            .min_by_key(|&&ix| {
                let id = graph[ix];
                (priorities[id], id)
            })
            .expect("pending map is non-empty")
    }

    async fn check_dag_walk_case(case: &DagCase) {
        let (g, nodes, deps) = build_dag(case);
        let mut driver = WalkDriver::new(&g);

        let leaves: Vec<NodeIndex> = (0..case.node_count)
            .filter(|&n| deps[n].is_empty())
            .map(|n| nodes[n])
            .collect();
        driver.recv_expected(&leaves).await;

        let mut completed_ok = HashSet::new();
        while !driver.pending.is_empty() {
            let next = next_pending_node(&driver.pending, &g, &case.priorities);
            let id = g[next];
            let outcome = case.outcomes[id];
            driver.complete(next, outcome);

            if outcome == NodeOutcome::Pass {
                completed_ok.insert(id);
                let newly_ready: Vec<NodeIndex> = (0..case.node_count)
                    .filter(|&u| {
                        !driver.seen.contains(&nodes[u])
                            && deps[u].iter().all(|dep| completed_ok.contains(dep))
                    })
                    .map(|u| nodes[u])
                    .collect();
                driver.recv_expected(&newly_ready).await;
            }
        }

        let actual: HashSet<usize> = driver.finish().await.into_iter().map(|ix| g[ix]).collect();
        assert_eq!(actual, expected_emitted_nodes(case));
    }

    async fn check_dag_cancel_case(case: &DagCase, cancel_after: usize, cancel_before_recv: bool) {
        let (g, nodes, deps) = build_dag(case);

        if cancel_before_recv {
            let (mut walker, mut rx) = Walker::new(&g).walk();
            let _ = walker.cancel();

            let mut seen = HashSet::new();
            while let Some((ix, done)) = recv_with_timeout(&mut rx).await {
                let id = g[ix];
                assert!(seen.insert(id), "duplicate emission for node {id}");
                assert!(
                    deps[id].is_empty(),
                    "non-leaf node {id} emitted after immediate cancel"
                );
                done.send(true).unwrap();
            }

            tokio::time::timeout(RECV_TIMEOUT, walker.wait())
                .await
                .expect("walker wait timed out after immediate cancel")
                .expect("walker tasks should join cleanly");
            return;
        }

        let mut driver = WalkDriver::new(&g);
        let leaves: Vec<NodeIndex> = (0..case.node_count)
            .filter(|&n| deps[n].is_empty())
            .map(|n| nodes[n])
            .collect();
        driver.recv_expected(&leaves).await;

        let mut completed_ok = HashSet::new();
        for _ in 0..cancel_after {
            if driver.pending.is_empty() {
                break;
            }
            let next = next_pending_node(&driver.pending, &g, &case.priorities);
            let id = g[next];
            let outcome = case.outcomes[id];
            driver.complete(next, outcome);

            if outcome == NodeOutcome::Pass {
                completed_ok.insert(id);
                let newly_ready: Vec<NodeIndex> = (0..case.node_count)
                    .filter(|&u| {
                        !driver.seen.contains(&nodes[u])
                            && deps[u].iter().all(|dep| completed_ok.contains(dep))
                    })
                    .map(|u| nodes[u])
                    .collect();
                driver.recv_expected(&newly_ready).await;
            }
        }

        if !driver.pending.is_empty() {
            driver.cancel();
            while !driver.pending.is_empty() {
                let next = next_pending_node(&driver.pending, &g, &case.priorities);
                // Resolving held callbacks with Pass checks that cancel prevents
                // newly satisfied dependents from being emitted.
                driver.complete(next, NodeOutcome::Pass);
            }
        }

        let actual = driver.finish().await;
        for ix in actual {
            let id = g[ix];
            assert!(
                deps[id].iter().all(|dep| completed_ok.contains(dep)),
                "node {id} was emitted without all dependencies completed before cancel"
            );
        }
    }

    #[test]
    fn proptest_dag_walk_matches_dependency_oracle() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("build tokio runtime");
        let mut runner = TestRunner::new(proptest_config(DEFAULT_CASES));
        runner
            .run(&dag_case_strategy(8), |case| {
                rt.block_on(check_dag_walk_case(&case));
                Ok(())
            })
            .expect("dag walk property failed");
    }

    #[test]
    fn proptest_dag_walk_cancel_drains_without_releasing_new_dependents() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("build tokio runtime");
        let strategy = (dag_case_strategy(8), 0usize..=8, any::<bool>());
        let mut runner = TestRunner::new(proptest_config(DEFAULT_CASES));
        runner
            .run(&strategy, |(case, cancel_after, cancel_before_recv)| {
                rt.block_on(check_dag_cancel_case(
                    &case,
                    cancel_after,
                    cancel_before_recv,
                ));
                Ok(())
            })
            .expect("dag cancel property failed");
    }

    #[test]
    #[ignore = "extended proptest exploration; run with -- --ignored"]
    fn proptest_dag_walk_extended_exploration() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("build tokio runtime");
        let strategy = (dag_case_strategy(10), 0usize..=10, any::<bool>());
        let mut runner = TestRunner::new(proptest_config(EXTENDED_CASES));
        runner
            .run(&strategy, |(case, cancel_after, cancel_before_recv)| {
                rt.block_on(check_dag_walk_case(&case));
                rt.block_on(check_dag_cancel_case(
                    &case,
                    cancel_after,
                    cancel_before_recv,
                ));
                Ok(())
            })
            .expect("extended dag walk property failed");
    }
}
