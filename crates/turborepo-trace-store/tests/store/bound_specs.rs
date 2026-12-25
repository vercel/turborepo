//! Bound dependencies on a module specifier: what one of them puts in the
//! patch, and what a supplying call site costs on the site's file.
// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use turborepo_trace_core::{Language, RefKind};
use turborepo_trace_graph::{AffectedOptions, Engine, GraphView, NodeId, Patched};
use turborepo_trace_store::{BoundDep, BoundTarget, Externals, Graph, GraphOptions, build};

/// 8x the input may cost this much of the 8x a linear change costs.
const HEADROOM: f64 = 3.0;

fn langs() -> Vec<Arc<dyn Language>> {
    vec![Arc::new(turborepo_trace_lang_js::JsLanguage)]
}

fn write(root: &Path, rel: &str, contents: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, contents).unwrap();
}

fn graph_with_imports(imports: usize) -> (tempfile::TempDir, Graph) {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(r, "package.json", r#"{"name":"root"}"#);
    let mut helper = String::new();
    for _ in 0..imports {
        helper.push_str("import { a } from './m';\n");
    }
    helper.push_str("export const h = 1;\n");
    write(r, "src/helper.ts", &helper);
    write(r, "src/m.ts", "export const a = 1;\n");
    write(
        r,
        "src/supplier.ts",
        "import 'left-pad';\nexport const x = 1;\n",
    );
    let out = r.join(".turbotrace");
    let opts = GraphOptions {
        root: r.to_path_buf(),
        members: crate::support::members(r),
        out: Some(out.clone()),
        externals: Externals::Opaque,
        threads: 2,
        ..Default::default()
    };
    build(&opts, &langs()).unwrap();
    let g = Graph::open(&out).unwrap();
    (t, g)
}

fn nodes(g: &Graph) -> (NodeId, NodeId) {
    (
        g.node_by_path("src/helper.ts").unwrap(),
        g.node_by_path("src/supplier.ts").unwrap(),
    )
}

fn deps(sink: NodeId, supplier: NodeId, callers: usize, spec: &str) -> Vec<BoundDep> {
    (1..=callers)
        .map(|line| BoundDep {
            node: supplier,
            line: line as u32,
            kind: RefKind::Import,
            sink,
            sink_line: 1,
            target: BoundTarget::Spec(spec.to_owned()),
        })
        .collect()
}

#[test]
fn a_specifier_reaches_each_of_its_targets_once() {
    let (_t, g) = graph_with_imports(2);
    let (sink, supplier) = nodes(&g);
    let d = deps(sink, supplier, 3, "./m");
    let (patch, stats) = g.bound_patch(&d, &[], &[]);
    assert_eq!(stats.deps, 3);
    let targets: Vec<&str> = patch
        .edges()
        .filter(|(from, _, _)| *from == supplier)
        .map(|(_, to, _)| g.path(to))
        .collect();
    assert_eq!(targets, ["src/m.ts"]);
}

#[test]
fn a_specifier_the_supplier_names_itself_opens_nothing() {
    let (_t, g) = graph_with_imports(0);
    let (sink, supplier) = nodes(&g);
    let d = deps(sink, supplier, 1, "left-pad");
    let (patch, stats) = g.bound_patch(&d, &[], &[]);
    assert_eq!(stats.opened, 0);
    assert_eq!(patch.edge_count(), 0);
}

/// The load's record sits on the caller, and the caller writes whatever it
/// likes between the parentheses: the load is resolved from the file the value
/// was passed to (a field of the record, not its text).
#[test]
fn a_bound_load_names_the_file_it_is_resolved_from() {
    let (_t, g) = graph_with_imports(0);
    let (sink, supplier) = nodes(&g);
    let d = vec![BoundDep {
        node: supplier,
        line: 2,
        kind: RefKind::Require,
        sink,
        sink_line: 1,
        target: BoundTarget::Open {
            origin: turborepo_trace_core::Origin::Unknown,
            // The delimiting text of a bound record, in the source of the load.
            detail: "require(/*; a value passed to src/m.ts:9 */ name)".to_owned(),
        },
    }];
    let (patch, stats) = g.bound_patch(&d, &[], &[]);
    assert_eq!(stats.opened, 1);
    let bounded = Patched::new(&g, patch);
    let u = bounded
        .uncertainties(supplier)
        .find(|u| u.detail.contains("src/m.ts:9"))
        .expect("the bound record of the caller");
    assert_eq!(u.loading_file, Some(sink));
    // For readers, the record still says where the value was passed to.
    assert!(u.detail.ends_with("a value passed to src/helper.ts:1"));
    let opts = AffectedOptions::default().loads_declared(true);
    assert_eq!(Engine::new(&bounded).loading_files(supplier, &opts), [sink]);
}

fn bind_time(g: &Graph, sink: NodeId, supplier: NodeId, callers: usize, reps: usize) -> Duration {
    let d = deps(sink, supplier, callers, "./m");
    (0..reps)
        .map(|_| {
            let t = Instant::now();
            let patch = std::hint::black_box(g.bound_patch(std::hint::black_box(&d), &[], &[]));
            std::hint::black_box(patch);
            t.elapsed()
        })
        .min()
        .unwrap_or_default()
}

#[test]
fn supplying_call_sites_cost_linear_work() {
    const CALLERS: usize = 4_000;
    let (t1, g1) = graph_with_imports(CALLERS);
    let (t2, g2) = graph_with_imports(8 * CALLERS);
    let (sink1, supplier1) = nodes(&g1);
    let (sink2, supplier2) = nodes(&g2);
    // Each import of the file is its own edge, and each caller is its own
    // dependency, so a scan per caller grows with the square of the input.
    assert!(g1.out_edges(sink1).count() >= CALLERS);
    assert!(g2.out_edges(sink2).count() >= 8 * CALLERS);

    let small = bind_time(&g1, sink1, supplier1, CALLERS, 3)
        .as_secs_f64()
        .max(1e-9);
    let big = bind_time(&g2, sink2, supplier2, 8 * CALLERS, 3).as_secs_f64();
    let ratio = big / small;
    drop((t1, t2));
    assert!(
        ratio <= 8.0 * HEADROOM,
        "binding 8x the callers took {ratio:.1}x the time ({small:.3}s, {big:.3}s)"
    );
}
