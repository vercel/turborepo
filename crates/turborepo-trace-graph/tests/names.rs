#![allow(clippy::unwrap_used, clippy::expect_used)]

use turborepo_trace_graph::{
    AffectedOptions, Cause, Change, ChangeKind, ChangeSet, Disposition, Effect, Engine, GraphView,
    MemGraph, NameIndex, NodeId, NodeSet, Origin, RefFlags, RefKind, UncertaintyKind, Verdict,
};

struct Fixture {
    g: MemGraph,
    ix: NameIndex,
}

fn fixture() -> Fixture {
    let mut b = MemGraph::builder();
    let reader = b.file("src/reader.ts");
    b.uncertainty(reader, UncertaintyKind::ComputedSpecifier, 7, "p")
        .uncertainty_class(Effect::Read, Origin::Param);
    let helpers = b.file("test/helpers.ts");
    let loader = b.file("src/loader.ts");
    b.uncertainty(loader, UncertaintyKind::ComputedSpecifier, 4, "p")
        .uncertainty_class(Effect::Load, Origin::Param);
    let local = b.file("test/local.ts");
    let build = b.file("scripts/build.ts");
    let pkg = b.package(".", None, "");
    let task = b.add_file("task:pkg#build", pkg, Some("task"), false);
    b.edge(task, build, RefKind::Import);
    let table = b.file("src/table.ts");
    let routes = b.file("data/routes.json");
    b.edge(table, routes, RefKind::FsRead);
    let indirect = b.file("src/indirect.ts");
    let cwd = b.file("src/cwd.ts");
    let own = b.file("src/self.ts");
    let rel = b.file("src/rel.ts");
    b.uncertainty(rel, UncertaintyKind::CwdDependent, 8, "name")
        .uncertainty_class(Effect::Read, Origin::Cwd);
    let glob = b.file("src/glob.ts");
    b.uncertainty(glob, UncertaintyKind::PatternTooBroad, 9, "assets/**")
        .uncertainty_class(Effect::Read, Origin::Unknown);
    let t = |b: &mut turborepo_trace_graph::GraphBuilder, path: &str, deps: &[NodeId]| {
        let n = b.file(path);
        for &d in deps {
            b.edge(n, d, RefKind::Import);
        }
        n
    };
    t(&mut b, "test/a.test.ts", &[reader, helpers]);
    t(&mut b, "test/b.test.ts", &[reader]);
    t(&mut b, "test/c.test.ts", &[helpers]);
    t(&mut b, "test/d.test.ts", &[task, reader]);
    t(&mut b, "test/e.test.ts", &[loader, helpers]);
    t(&mut b, "test/f.test.ts", &[reader, local]);
    let g_test = t(&mut b, "test/g.test.ts", &[reader]);
    b.add_edge(
        g_test,
        turborepo_trace_graph::EdgeSpec::new(Some(helpers), RefKind::Import)
            .flags(RefFlags::TYPE_ONLY),
    );
    t(&mut b, "test/h.test.ts", &[reader, table]);
    t(&mut b, "test/i.test.ts", &[reader, indirect]);
    t(&mut b, "pkg/test/j.test.ts", &[reader, cwd]);
    t(&mut b, "pkg/test/k.test.ts", &[reader, own]);
    t(&mut b, "pkg/test/l.test.ts", &[rel]);
    t(&mut b, "pkg/test/m.test.ts", &[glob]);
    b.file("test/fixtures/a.json");
    let g = b.build().unwrap();
    let mut ix = NameIndex::new();
    ix.add_shape(helpers, "fixtures/a.json", 3);
    ix.add_shape(build, "logos", 9);
    ix.add_location(local, "test", 2);
    ix.add_shape(routes, "handlers/get", 4);
    ix.mark_data(routes);
    ix.add_shape(indirect, "data/routes.json", 2);
    ix.add_cwd_user(cwd, 5);
    ix.add_test_path_user(own, 6);
    ix.add_shape(glob, "assets", 9);
    Fixture { g, ix }
}

fn opts() -> AffectedOptions {
    AffectedOptions::default().named(true)
}

fn entries(g: &MemGraph) -> NodeSet {
    Engine::new(g).query("**/*.test.ts").unwrap().nodes
}

fn cwds(g: &MemGraph) -> impl Fn(NodeId) -> Vec<String> + '_ {
    |n| {
        let dir = g.path(n).rsplit_once('/').map_or("", |x| x.0);
        vec![
            dir.strip_suffix("test")
                .unwrap_or(dir)
                .trim_end_matches('/')
                .to_owned(),
        ]
    }
}

fn named(f: &Fixture, kind: ChangeKind, path: &str) -> Vec<String> {
    let g = &f.g;
    let e = Engine::new(g);
    let mut named: Vec<String> = e
        .named_affected(
            &f.ix,
            &[Change::new(kind, path)],
            &entries(g),
            None,
            &opts(),
            &cwds(g),
            &|_| None,
        )
        .iter()
        .map(|r| g.path(r.entry).to_owned())
        .collect();
    named.sort();
    named
}

fn plain(f: &Fixture, path: &str, o: &AffectedOptions) -> Vec<String> {
    let g = &f.g;
    let mut cs = ChangeSet::new();
    cs.push(ChangeKind::Modified, path);
    let mut v: Vec<String> = Engine::new(g)
        .affected(&cs, &entries(g), o)
        .entries
        .iter()
        .filter(|r| r.verdict == Verdict::Affected)
        .map(|r| g.path(r.entry).to_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn a_named_read_is_not_open() {
    let f = fixture();
    let d = |path: &str, o: &AffectedOptions| {
        let n = f.g.node_by_path(path).unwrap();
        let u = f.g.uncertainties(n).next().unwrap();
        o.disposition(&u, f.g.lang(n))
    };
    for site in ["src/reader.ts", "src/rel.ts", "src/glob.ts"] {
        assert_eq!(
            d(site, &AffectedOptions::default()),
            Disposition::Open,
            "{site}"
        );
        assert_eq!(d(site, &opts()), Disposition::Named, "{site}");
        assert_eq!(d(site, &opts().strict(true)), Disposition::Open, "{site}");
    }
    assert_eq!(d("src/loader.ts", &opts()), Disposition::Open);
}

#[test]
fn an_unrelated_change_selects_only_open_uncertainty() {
    let f = fixture();
    assert_eq!(
        plain(&f, "README.md", &AffectedOptions::default()).len(),
        12
    );
    assert_eq!(plain(&f, "README.md", &opts()), ["test/e.test.ts"]);
    assert!(named(&f, ChangeKind::Modified, "README.md").is_empty());
}

#[test]
fn a_change_to_a_named_path_selects_the_tests_that_load_name_and_read() {
    let f = fixture();
    for kind in [ChangeKind::Modified, ChangeKind::Added, ChangeKind::Deleted] {
        assert_eq!(
            named(&f, kind, "test/fixtures/a.json"),
            ["test/a.test.ts", "test/f.test.ts"],
            "{kind:?}"
        );
    }
    assert_eq!(
        named(&f, ChangeKind::Added, "other/fixtures/a.json"),
        ["test/a.test.ts"]
    );
    let g = &f.g;
    let e = Engine::new(g);
    let all = entries(g);
    let named: Vec<&str> = e
        .named_affected(
            &f.ix,
            &[Change::new(ChangeKind::Added, "other/fixtures/a.json")],
            &all,
            Some(&all),
            &opts(),
            &cwds(g),
            &|_| None,
        )
        .iter()
        .map(|r| g.path(r.entry))
        .collect();
    assert_eq!(named, ["test/a.test.ts"]);
}

#[test]
fn names_do_not_travel_through_tasks() {
    let f = fixture();
    assert!(named(&f, ChangeKind::Modified, "static/logos/x.svg").is_empty());
}

#[test]
fn a_script_passes_its_names_on_through_the_task_that_runs_it() {
    let mut b = MemGraph::builder();
    let pkg = b.package(".", None, "");
    let script = b.file("scripts/build.ts");
    b.uncertainty(script, UncertaintyKind::ComputedSpecifier, 12, "file")
        .uncertainty_class(Effect::Read, Origin::Param);
    let runs = b.add_file("task:pkg#build", pkg, Some("task"), false);
    b.edge(runs, script, RefKind::Import);
    let checks = b.add_file("task:pkg#typecheck", pkg, Some("task"), false);
    b.add_edge(
        checks,
        turborepo_trace_graph::EdgeSpec::new(Some(script), RefKind::FsRead).flags(RefFlags::DATA),
    );
    let ran = b.file("test/ran.test.ts");
    b.edge(ran, runs, RefKind::Import);
    let checked = b.file("test/checked.test.ts");
    b.edge(checked, checks, RefKind::Import);
    let config = b.file("runner.config.ts");
    b.add_edge(
        config,
        turborepo_trace_graph::EdgeSpec::new(Some(script), RefKind::Import).flags(RefFlags::DATA),
    );
    let configured = b.file("test/configured.test.ts");
    b.edge(configured, config, RefKind::Import);
    let g = b.build().unwrap();
    let mut ix = NameIndex::new();
    ix.add_shape(script, "logos", 9);
    let f = Fixture { g, ix };
    assert_eq!(
        named(&f, ChangeKind::Modified, "static/logos/x.svg"),
        ["test/ran.test.ts"]
    );
    assert!(named(&f, ChangeKind::Modified, "static/other/x.svg").is_empty());
}

#[test]
fn data_files_name_paths_for_their_readers() {
    let f = fixture();
    assert_eq!(
        named(&f, ChangeKind::Modified, "svc/handlers/get.ts"),
        ["test/h.test.ts"]
    );
    assert_eq!(
        named(&f, ChangeKind::Modified, "data/routes.json"),
        ["test/i.test.ts"]
    );
    let mut b = MemGraph::builder();
    let n = b.file("src/data.ts");
    b.uncertainty(n, UncertaintyKind::ComputedSpecifier, 4, "row.path")
        .uncertainty_class(Effect::Read, Origin::Data);
    let g = b.build().unwrap();
    let u = g.uncertainties(n).next().unwrap();
    assert_eq!(opts().disposition(&u, g.lang(n)), Disposition::Named);
}

#[test]
fn the_working_directory_and_the_test_directory_are_names_of_the_entry() {
    let f = fixture();
    assert_eq!(
        named(&f, ChangeKind::Added, "pkg/test/data/new.bin"),
        [
            "pkg/test/j.test.ts",
            "pkg/test/k.test.ts",
            "pkg/test/l.test.ts"
        ]
    );
    assert_eq!(
        named(&f, ChangeKind::Modified, "pkg/src/x.ts"),
        ["pkg/test/j.test.ts", "pkg/test/l.test.ts"]
    );
    assert!(named(&f, ChangeKind::Modified, "elsewhere/x.ts").is_empty());
    let mut up = fixture();
    let cwd = up.g.node_by_path("src/cwd.ts").unwrap();
    up.ix.set_ups(cwd, 1);
    assert_eq!(
        named(&up, ChangeKind::Modified, "elsewhere/x.ts"),
        ["pkg/test/j.test.ts"]
    );
    assert_eq!(
        named(&f, ChangeKind::Added, "pkg/assets/deep/x.png"),
        [
            "pkg/test/j.test.ts",
            "pkg/test/l.test.ts",
            "pkg/test/m.test.ts"
        ]
    );
    assert_eq!(
        named(&f, ChangeKind::Added, "other/assets/x.png"),
        ["pkg/test/m.test.ts"]
    );
}

#[test]
fn the_cause_names_the_string_and_the_read() {
    let f = fixture();
    let g = &f.g;
    let e = Engine::new(g);
    let r = e.named_affected(
        &f.ix,
        &[Change::new(ChangeKind::Modified, "test/fixtures/a.json")],
        &entries(g),
        None,
        &opts(),
        &cwds(g),
        &|_| None,
    );
    let a = r
        .iter()
        .find(|r| g.path(r.entry) == "test/a.test.ts")
        .unwrap();
    let chain: Vec<&str> = a.witness.iter().map(|&n| g.path(n)).collect();
    assert_eq!(chain, ["test/helpers.ts", "test/a.test.ts"]);
    assert_eq!(
        a.cause,
        Cause::Named {
            path: "test/fixtures/a.json".to_owned(),
            by: "the string 'fixtures/a.json'".to_owned(),
            line: 3,
            site: "src/reader.ts".to_owned(),
            site_line: 7,
        }
    );
    let mut report = e.affected(&ChangeSet::new(), &entries(g), &opts());
    report.entries = r.into_iter().map(|r| r.into_entry()).collect();
    let mut out = Vec::new();
    turborepo_trace_graph::output::write_affected_explain(g, &report, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains(
            "affected test/a.test.ts: changed test/fixtures/a.json, named by the string \
             'fixtures/a.json' in test/helpers.ts:3 (loaded with the read at src/reader.ts:7, \
             whose path is computed): test/helpers.ts → test/a.test.ts"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "affected test/f.test.ts: changed test/fixtures/a.json, named by its own location \
             (below test/) in test/local.ts:2 (loaded with the read at src/reader.ts:7, whose \
             path is computed): test/local.ts → test/f.test.ts"
        ),
        "{text}"
    );
}

fn cwd_fixture() -> Fixture {
    let mut b = MemGraph::builder();
    let reader = b.file("src/reader.ts");
    b.uncertainty(reader, UncertaintyKind::ComputedSpecifier, 7, "p")
        .uncertainty_class(Effect::Read, Origin::Param);
    let near = b.file("src/near.ts");
    let far = b.file("src/far.ts");
    let mid = b.file("src/mid.ts");
    b.edge(mid, far, RefKind::Import);
    let envs = b.file("src/envs.ts");
    let n = b.file("pkg/sub/test/n.test.ts");
    for d in [reader, near, mid] {
        b.edge(n, d, RefKind::Import);
    }
    let o = b.file("pkg/sub/test/o.test.ts");
    for d in [reader, envs] {
        b.edge(o, d, RefKind::Import);
    }
    let g = b.build().unwrap();
    let mut ix = NameIndex::new();
    ix.add_cwd_user(near, 3);
    ix.add_cwd_user(far, 4);
    ix.set_ups(far, 2);
    ix.add_cwd_dir(envs, "", ".env*", 5);
    ix.add_cwd_dir(envs, "../..", ".env*", 5);
    Fixture { g, ix }
}

#[test]
fn an_entry_is_asked_about_every_working_directory_user_it_loads() {
    let f = cwd_fixture();
    let n = ["pkg/sub/test/n.test.ts".to_owned()];
    assert_eq!(named(&f, ChangeKind::Modified, "pkg/sub/data/x.txt"), n);
    assert_eq!(named(&f, ChangeKind::Modified, "other/x.txt"), n);
}

#[test]
fn directories_on_the_working_directory_name_their_pattern() {
    let f = cwd_fixture();
    let o = "pkg/sub/test/o.test.ts".to_owned();
    let selects = |path: &str| named(&f, ChangeKind::Modified, path).contains(&o);
    assert!(selects("pkg/sub/.env.local"));
    assert!(selects(".env"));
    assert!(!selects("pkg/.env"));
    assert!(!selects("pkg/sub/conf/.env"));
    assert!(!selects("pkg/sub/env.ts"));
}

fn package_fixture() -> Fixture {
    let mut b = MemGraph::builder();
    let root = b.package(".", None, "");
    let pa = b.package("a", None, "pkg/a");
    let pn = b.package("nested", None, "pkg/a/nested");
    let pb = b.package("b", None, "pkg/b");
    let pl = b.package("lib", None, "pkg/lib");
    let pc = b.package("c", None, "pkg/c");
    let pw = b.package("w", None, "pkg/w");
    let ts = Some("js");
    b.add_file("pkg/c/index.ts", pc, ts, false);
    b.add_file("pkg/a/nested/index.ts", pn, ts, false);
    let reader = b.add_file("pkg/lib/reader.ts", pl, ts, false);
    b.uncertainty(reader, UncertaintyKind::ComputedSpecifier, 7, "p")
        .uncertainty_class(Effect::Read, Origin::Param);
    let a_paths = b.add_file("pkg/a/src/paths.ts", pa, ts, false);
    let b_paths = b.add_file("pkg/b/src/paths.ts", pb, ts, false);
    let up = b.add_file("pkg/w/src/up.ts", pw, ts, false);
    let sibling = b.add_file("pkg/w/src/sibling.ts", pw, ts, false);
    let loc = b.add_file("pkg/w/src/loc.ts", pw, ts, false);
    let a_test = b.add_file("pkg/a/test/a.test.ts", pa, ts, false);
    for d in [reader, a_paths] {
        b.edge(a_test, d, RefKind::Import);
    }
    let n_test = b.add_file("pkg/a/nested/test/n.test.ts", pn, ts, false);
    for d in [reader, a_paths] {
        b.edge(n_test, d, RefKind::Import);
    }
    let b_test = b.add_file("pkg/b/test/b.test.ts", pb, ts, false);
    for d in [reader, b_paths] {
        b.edge(b_test, d, RefKind::Import);
    }
    let root_test = b.add_file("test/root.test.ts", root, ts, false);
    for d in [reader, b_paths] {
        b.edge(root_test, d, RefKind::Import);
    }
    let w_test = b.add_file("pkg/w/test/w.test.ts", pw, ts, false);
    for d in [reader, up, sibling, loc] {
        b.edge(w_test, d, RefKind::Import);
    }
    let g = b.build().unwrap();
    let mut ix = NameIndex::new();
    ix.add_shape(a_paths, "fixtures", 3);
    ix.add_shape(b_paths, "fixtures", 3);
    ix.add_cwd_user(up, 4);
    ix.set_ups(up, 2);
    ix.add_cwd_dir(sibling, "../b", "**", 5);
    ix.add_location(loc, "pkg/a/data", 6);
    Fixture { g, ix }
}

fn named_in(f: &Fixture, path: &str, assume: bool) -> Vec<String> {
    let g = &f.g;
    let e = Engine::new(g);
    let cwds = |n: NodeId| {
        vec![
            g.path(n)
                .split_once("/test/")
                .map_or("", |x| x.0)
                .to_owned(),
        ]
    };
    let mut named: Vec<String> = e
        .named_affected(
            &f.ix,
            &[Change::new(ChangeKind::Modified, path)],
            &entries(g),
            None,
            &opts().named_in_package(assume),
            &cwds,
            &|_| None,
        )
        .iter()
        .map(|r| g.path(r.entry).to_owned())
        .collect();
    named.sort();
    named
}

#[test]
fn a_string_names_a_path_only_in_the_package_of_the_entry_or_of_the_read() {
    let f = package_fixture();
    let (n, a, b, r) = (
        "pkg/a/nested/test/n.test.ts",
        "pkg/a/test/a.test.ts",
        "pkg/b/test/b.test.ts",
        "test/root.test.ts",
    );
    let strings = |path: &str, assume: bool| -> Vec<String> {
        let mut v = named_in(&f, path, assume);
        v.retain(|t| !t.starts_with("pkg/w/"));
        v
    };
    let all = [n, a, b, r];
    assert_eq!(strings("pkg/a/fixtures/x.json", true), [n, a]);
    assert_eq!(strings("pkg/b/fixtures/x.json", true), [b]);
    assert_eq!(strings("pkg/lib/fixtures/x.json", true), all);
    assert!(strings("pkg/c/fixtures/x.json", true).is_empty());
    assert_eq!(strings("pkg/a/nested/fixtures/x.json", true), [n, a]);
    assert_eq!(strings("fixtures/x.json", true), [r]);
    assert_eq!(strings("docs/fixtures/x.json", true), [r]);
    for path in [
        "pkg/a/fixtures/x.json",
        "pkg/c/fixtures/x.json",
        "fixtures/x.json",
    ] {
        assert_eq!(strings(path, false), all, "{path}");
    }
    assert!(strings("pkg/a/other/x.json", false).is_empty());
}

#[test]
fn names_that_say_where_they_go_are_not_bounded_by_the_package() {
    let f = package_fixture();
    let w = ["pkg/w/test/w.test.ts"];
    assert_eq!(named_in(&f, "pkg/a/data/x.bin", true), w);
    assert_eq!(named_in(&f, "pkg/b/zz/x.bin", true), w);
    assert_eq!(named_in(&f, "pkg/w/zz/x.bin", true), w);
    assert!(named_in(&f, "zz/x.bin", true).is_empty());
    assert!(named_in(&f, "pkg/c/zz/x.bin", true).is_empty());
    assert_eq!(named_in(&f, "pkg/lib/zz/x.bin", true), w);
    assert_eq!(named_in(&f, "zz/x.bin", false), w);
    assert_eq!(named_in(&f, "pkg/c/zz/x.bin", false), w);
}

fn climb_fixture() -> (Fixture, NodeId) {
    let mut b = MemGraph::builder();
    b.package(".", None, "");
    let pa = b.package("a", None, "svc/a");
    b.package("b", None, "svc/b");
    b.package("web", None, "web");
    let go = Some("go");
    let reader = b.add_file("svc/a/pkg/x/reader.go", pa, go, false);
    b.uncertainty(reader, UncertaintyKind::ComputedSpecifier, 7, "p")
        .uncertainty_class(Effect::Read, Origin::Param);
    let test = b.add_file("svc/a/pkg/x/x_test.go", pa, go, false);
    b.edge(test, reader, RefKind::Import);
    let g = b.build().unwrap();
    let mut ix = NameIndex::new();
    ix.add_shape(test, "package.json", 5);
    for rel in [
        "../package.json",
        "../../package.json",
        "../../../package.json",
    ] {
        ix.add_cwd_climb(test, rel, 5);
    }
    ix.set_ups(test, 5);
    (Fixture { g, ix }, test)
}

#[test]
fn a_string_that_climbs_from_the_working_directory_names_where_it_climbs_to() {
    let (f, _) = climb_fixture();
    let g = &f.g;
    let e = Engine::new(g);
    let entries = Engine::new(g).query("**/*_test.go").unwrap().nodes;
    let cwds = |n: NodeId| vec![g.path(n).rsplit_once('/').map_or("", |x| x.0).to_owned()];
    let named = |path: &str, assume: bool| -> Vec<String> {
        e.named_affected(
            &f.ix,
            &[Change::new(ChangeKind::Modified, path)],
            &entries,
            None,
            &opts().named_in_package(assume),
            &cwds,
            &|_| None,
        )
        .iter()
        .map(|r| match &r.cause {
            Cause::Named { by, .. } => by.clone(),
            other => format!("{other:?}"),
        })
        .collect()
    };
    let at = |up: u32| {
        vec![format!(
            "the string 'package.json' with parent steps, {up} up from the working directory \
             (svc/a/pkg/x/)"
        )]
    };
    assert_eq!(named("svc/package.json", true), at(3));
    for path in [
        "svc/a/pkg/x/sub/package.json",
        "svc/a/other/package.json",
        "svc/a/pkg/package.json",
        "svc/a/package.json",
    ] {
        assert_eq!(named(path, true), ["the string 'package.json'"], "{path}");
    }
    for path in ["package.json", "svc/b/package.json", "web/package.json"] {
        assert!(named(path, true).is_empty(), "{path}");
    }
    assert_eq!(
        named("web/package.json", false),
        ["the string 'package.json'"]
    );
    for path in ["svc/a/zz.txt", "svc/zz.txt"] {
        assert!(named(path, true).is_empty(), "{path}");
    }
    assert_eq!(named("svc/package.json.bak", true), at(3));
}

#[test]
fn the_place_of_a_climbing_string_takes_an_extension_and_its_shape_counts_below() {
    use turborepo_trace_graph::names::{at_place, shape_continues, shape_names};
    for path in [
        "shared/golden",
        "shared/golden/a.json",
        "shared/golden.json",
        "shared/golden.test.json",
        "shared/goldenx.json",
        "shared/golden_v2.json",
        "shared/golden.d/a.json",
    ] {
        assert!(at_place(path, "shared/golden"), "{path}");
    }
    for path in [
        "shared/other.json",
        "shared/gold.json",
        "x/shared/golden.json",
    ] {
        assert!(!at_place(path, "shared/golden"), "{path}");
    }
    assert!(at_place("shared/app.staging.yaml", "shared/app."));
    for rel in [
        "shared/app.staging.yaml",
        "x/shared/app.test.yaml",
        "x/shared/app./y",
    ] {
        assert!(shape_continues(rel, "shared/app."), "{rel}");
    }
    assert!(shape_continues("a/schema.json", "schema"));
    assert!(shape_continues("schemas/v1/a.json", "schema"));
    assert!(!shape_continues("a/xschema.json", "schema"));
    assert!(!shape_continues("shared/ap.yaml", "shared/app."));
    for rel in [
        "apps/web/settings.json",
        "settings.json",
        "x/settings.json/y",
        "web/settings.json.bak",
    ] {
        assert!(shape_names(rel, "settings.json"), "{rel}");
    }
    assert!(shape_names("apps/web/golden.json", "web/golden"));
    assert!(!shape_names("apps/web/settings.yaml", "settings.json"));
    assert!(!shape_names("apps/web/golden.json", "app/golden"));
}
