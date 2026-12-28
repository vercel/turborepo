#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use turborepo_trace_core::{
    Language,
    env::{EnvAlt, EnvBase, EnvName, EnvPart, EnvTerm},
};
use turborepo_trace_graph::{GraphView, Origin, Patched};
use turborepo_trace_store::{EnvAnswer, EnvDecl, Graph, GraphOptions, build};

fn write(root: &Path, rel: &str, contents: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, contents).unwrap();
}

fn graph(r: &Path) -> Graph {
    let out = r.join(".turbotrace");
    let opts = GraphOptions {
        root: r.to_path_buf(),
        members: crate::support::members(r),
        out: Some(out.clone()),
        threads: 2,
        ..Default::default()
    };
    let langs: Vec<Arc<dyn Language>> = vec![Arc::new(turborepo_trace_lang_js::JsLanguage)];
    build(&opts, &langs).unwrap();
    Graph::open(&out).unwrap()
}

const CLIENT: &str = "import { readFileSync } from 'node:fs';\nconst pricesPath = \
                      process.env.PRICES_FIXTURE;\nexport const prices = pricesPath\n  ? \
                      JSON.parse(readFileSync(pricesPath, 'utf8'))\n  : undefined;\n";

const SERVER: &str = "import { scratchFile } from './scratch';\nexport class PriceBook {\n  \
                      constructor(private readonly catalogFile = scratchFile({ prefix: 'prices-' \
                      })) {}\n  async childEnv() {\n    return { PRICES_FIXTURE: this.catalogFile \
                      };\n  }\n}\n";

fn repo() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(r, ".gitignore", ".turbotrace\n");
    write(r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(r, "src/client.ts", CLIENT);
    write(r, "fixtures/prices.json", "{}\n");
    t
}

fn depends_on(g: &impl GraphView, from: &str, path: &str) -> bool {
    let n = g.node_by_path(from).unwrap();
    let target = g.node_by_path(path);
    g.inputs(n).any(|i| i == path) || (target.is_some() && g.out_edges(n).any(|e| e.to == target))
}

fn env_records(g: &impl GraphView, path: &str) -> usize {
    let n = g.node_by_path(path).unwrap();
    g.uncertainties(n)
        .filter(|u| u.origin == Origin::Env)
        .count()
}

#[test]
fn assigned_fixture_becomes_an_edge_and_the_record_goes() {
    let t = repo();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(
        &r,
        "test/setup.ts",
        "import path from 'node:path';\nprocess.env.PRICES_FIXTURE = path.join(__dirname, \
         '../fixtures/prices.json');\n",
    );
    let g = graph(&r);
    assert_eq!(env_records(&g, "src/client.ts"), 1);
    let (patch, stats) = g.env_patch(&[]);
    assert_eq!((stats.uses, stats.resolved), (1, 1), "{stats:?}");
    let p = Patched::new(&g, patch);
    assert_eq!(env_records(&p, "src/client.ts"), 0);
    assert!(depends_on(&p, "src/client.ts", "fixtures/prices.json"));
    assert!(!depends_on(&g, "src/client.ts", "fixtures/prices.json"));
    let client = p.node_by_path("src/client.ts").unwrap();
    assert!(p.inputs(client).any(|i| i == "test/setup.ts"));
}

#[test]
fn unevaluable_assignment_keeps_the_record_until_an_evaluator_answers() {
    let t = repo();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, "server/prices.ts", SERVER);
    write(
        &r,
        "server/scratch.ts",
        "import { randomUUID } from 'node:crypto';\nimport path from 'node:path';\nexport \
         function scratchFile({ prefix }: { prefix?: string } = {}): string {\n  return \
         path.resolve(__dirname, '../.scratch', `${prefix ?? ''}${randomUUID()}`);\n}\n",
    );
    let g = graph(&r);
    let (patch, stats) = g.env_patch(&[]);
    assert_eq!((stats.uses, stats.resolved), (1, 0), "{stats:?}");
    let p = Patched::new(&g, patch);
    assert_eq!(env_records(&p, "src/client.ts"), 1);
    let client = p.node_by_path("src/client.ts").unwrap();
    assert!(p.inputs(client).any(|i| i == "server/prices.ts"));

    let server = g.node_by_path("server/prices.ts").unwrap();
    let helper = g.node_by_path("server/scratch.ts").unwrap();
    let text = std::fs::read_to_string(r.join("server/prices.ts")).unwrap();
    let asked = std::cell::RefCell::new(Vec::new());
    let oracle = |n, span: [u32; 2]| {
        asked
            .borrow_mut()
            .push((n, text[span[0] as usize..span[1] as usize].to_owned()));
        Some(EnvAnswer {
            alts: vec![
                EnvAlt::Term(EnvTerm {
                    base: EnvBase::Root,
                    parts: vec![EnvPart::Lit(".scratch/prices-".to_owned()), EnvPart::Wild],
                }),
                EnvAlt::Term(EnvTerm::str("/tmp/prices")),
            ],
            files: vec![helper],
        })
    };
    let (patch, stats) = g.env_patch_with(&[], &oracle);
    assert_eq!(stats.resolved, 1, "{stats:?}");
    assert_eq!(
        *asked.borrow(),
        [(server, "this.catalogFile".to_owned())],
        "asked for the assigned expression"
    );
    let p = Patched::new(&g, patch);
    assert_eq!(env_records(&p, "src/client.ts"), 0);
    assert!(p.inputs(client).any(|i| i == "server/scratch.ts"));
    let members: Vec<(String, String)> = p
        .memberships(client)
        .map(|m| (m.dir.to_owned(), m.pattern.to_owned()))
        .collect();
    assert!(
        members.contains(&(".scratch".to_owned(), "prices-*{,/**}".to_owned())),
        "{members:?}"
    );
}

const CHAIN_READER: &str = "import { readFileSync } from 'node:fs';\nexport const prices = \
                            JSON.parse(readFileSync(process.env.CHAIN_A1!, 'utf8'));\n";

fn chain_files() -> String {
    let mut s = String::new();
    for i in 1..8 {
        s.push_str(&format!(
            "process.env.CHAIN_A{i} = process.env.CHAIN_A{};\n",
            i + 1
        ));
    }
    s.push_str(
        "process.env.CHAIN_A8 = require('node:path').join(__dirname, '../fixtures/prices.json');\n",
    );
    s
}

fn chain_graph(files: usize) -> (tempfile::TempDir, Graph) {
    let t = tempfile::tempdir().unwrap();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, ".gitignore", ".turbotrace\n");
    write(&r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(&r, "fixtures/prices.json", "{}\n");
    write(&r, "test/reader.ts", CHAIN_READER);
    for i in 0..files {
        write(&r, &format!("test/setup{i}.ts"), &chain_files());
    }
    let g = graph(&r);
    (t, g)
}

#[test]
fn a_chain_of_assignments_shared_by_many_files_resolves_once() {
    let mut elapsed = Vec::new();
    for files in [1, 20] {
        let (_t, g) = chain_graph(files);
        let started = Instant::now();
        let (patch, stats) = g.env_patch(&[]);
        elapsed.push(started.elapsed());
        assert_eq!((stats.uses, stats.resolved), (1, 1), "{stats:?}");
        let p = Patched::new(&g, patch);
        assert_eq!(env_records(&p, "test/reader.ts"), 0);
        assert!(depends_on(&p, "test/reader.ts", "fixtures/prices.json"));
    }
    assert!(elapsed[1] < Duration::from_secs(10), "{elapsed:?}");
}

fn cycle_files() -> String {
    let mut s = String::new();
    for i in 1..8 {
        s.push_str(&format!(
            "process.env.CHAIN_A{i} = process.env.CHAIN_A{};\n",
            i + 1
        ));
    }
    s.push_str("process.env.CHAIN_A8 = process.env.CHAIN_A1;\n");
    s
}

#[test]
fn an_exhausted_step_budget_keeps_the_files_that_assign_the_variable() {
    let t = tempfile::tempdir().unwrap();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, ".gitignore", ".turbotrace\n");
    write(&r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(&r, "fixtures/prices.json", "{}\n");
    write(&r, "test/reader.ts", CHAIN_READER);
    for i in 0..6 {
        write(&r, &format!("test/setup{i}.ts"), &cycle_files());
    }
    write(
        &r,
        "test/zz-direct.ts",
        "process.env.CHAIN_A1 = require('node:path').join(__dirname, '../fixtures/prices.json');\n",
    );
    let g = graph(&r);
    let (patch, stats) = g.env_patch(&[]);
    assert_eq!((stats.uses, stats.resolved), (1, 0), "{stats:?}");
    let p = Patched::new(&g, patch);
    let assignments = (0..6)
        .map(|i| format!("test/setup{i}.ts"))
        .chain(["test/zz-direct.ts".to_owned()]);
    for f in assignments {
        assert!(depends_on(&p, "test/reader.ts", &f), "{f} is an input");
    }
}

#[test]
fn a_spent_budget_keeps_the_files_a_skipped_expression_reads() {
    let t = tempfile::tempdir().unwrap();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, ".gitignore", ".turbotrace\n");
    write(&r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(&r, "fixtures/prices.json", "{}\n");
    write(&r, "test/reader.ts", CHAIN_READER);
    for i in 0..12 {
        write(&r, &format!("test/cycle{i:02}.ts"), &cycle_files());
    }
    write(
        &r,
        "test/zz-late.ts",
        "process.env.CHAIN_A1 = process.env.CHAIN_LATE;\n",
    );
    write(
        &r,
        "test/zz-value.ts",
        "process.env.CHAIN_LATE = require('node:path').join(__dirname, \
         '../fixtures/prices.json');\n",
    );
    let g = graph(&r);
    let (patch, stats) = g.env_patch(&[]);
    assert_eq!((stats.uses, stats.resolved), (1, 0), "{stats:?}");
    let p = Patched::new(&g, patch);
    assert!(depends_on(&p, "test/reader.ts", "test/zz-late.ts"));
    assert!(depends_on(&p, "test/reader.ts", "test/zz-value.ts"));
}

#[test]
fn a_spent_budget_recovers_a_variable_the_walk_never_reached() {
    let t = tempfile::tempdir().unwrap();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, ".gitignore", ".turbotrace\n");
    write(&r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(&r, "fixtures/prices.json", "{}\n");
    write(
        &r,
        "test/reader.ts",
        "import { readFileSync } from 'node:fs';\nexport const prices = \
         JSON.parse(readFileSync(process.env.CHAIN_A1 || process.env.CHAIN_INDEP, 'utf8'));\n",
    );
    for i in 0..12 {
        write(&r, &format!("test/cycle{i:02}.ts"), &cycle_files());
    }
    write(
        &r,
        "test/zz-indep.ts",
        "process.env.CHAIN_INDEP = require('node:path').join(__dirname, \
         '../fixtures/prices.json');\n",
    );
    let g = graph(&r);
    let (patch, stats) = g.env_patch(&[]);
    assert_eq!((stats.uses, stats.resolved), (1, 0), "{stats:?}");
    let p = Patched::new(&g, patch);
    assert!(depends_on(&p, "test/reader.ts", "test/zz-indep.ts"));
}

#[test]
fn a_spent_budget_recovers_a_variable_a_helper_binds_from_an_argument() {
    let t = tempfile::tempdir().unwrap();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, ".gitignore", ".turbotrace\n");
    write(&r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(&r, "fixtures/prices.json", "{}\n");
    write(
        &r,
        "test/helper.ts",
        "export function getEnv(key: string): string | undefined {\n  return \
         process.env[key];\n}\n",
    );
    write(
        &r,
        "test/reader.ts",
        "import { readFileSync } from 'node:fs';\nimport { getEnv } from './helper';\nexport \
         const prices = JSON.parse(readFileSync(getEnv('CHAIN_A1') || getEnv('CHAIN_INDEP'), \
         'utf8'));\n",
    );
    for i in 0..12 {
        write(&r, &format!("test/cycle{i:02}.ts"), &cycle_files());
    }
    write(
        &r,
        "test/zz-indep.ts",
        "process.env.CHAIN_INDEP = require('node:path').join(__dirname, \
         '../fixtures/prices.json');\n",
    );
    let g = graph(&r);
    let (patch, stats) = g.env_patch(&[]);
    assert_eq!((stats.uses, stats.resolved), (1, 0), "{stats:?}");
    let p = Patched::new(&g, patch);
    assert!(depends_on(&p, "test/reader.ts", "test/zz-indep.ts"));
}

#[test]
fn a_spent_budget_recovers_a_variable_a_nested_helper_binds() {
    let t = tempfile::tempdir().unwrap();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, ".gitignore", ".turbotrace\n");
    write(&r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(&r, "fixtures/prices.json", "{}\n");
    write(
        &r,
        "test/helper.ts",
        "export function getEnv(key: string): string | undefined {\n  return \
         process.env[key];\n}\nexport function pathFor(key: string): string | undefined {\n  \
         return process.env['GLOBAL_PATH'] || getEnv(key);\n}\n",
    );
    write(
        &r,
        "test/reader.ts",
        "import { readFileSync } from 'node:fs';\nimport { getEnv, pathFor } from \
         './helper';\nexport const prices = JSON.parse(readFileSync(getEnv('CHAIN_A1') || \
         pathFor('CHAIN_INDEP'), 'utf8'));\n",
    );
    for i in 0..12 {
        write(&r, &format!("test/cycle{i:02}.ts"), &cycle_files());
    }
    write(
        &r,
        "test/zz-indep.ts",
        "process.env.CHAIN_INDEP = require('node:path').join(__dirname, \
         '../fixtures/prices.json');\n",
    );
    let g = graph(&r);
    let (patch, stats) = g.env_patch(&[]);
    assert_eq!((stats.uses, stats.resolved), (1, 0), "{stats:?}");
    let p = Patched::new(&g, patch);
    assert!(depends_on(&p, "test/reader.ts", "test/zz-indep.ts"));
}

#[test]
fn a_spent_budget_recovers_a_variable_a_cross_file_nested_helper_binds() {
    let t = tempfile::tempdir().unwrap();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, ".gitignore", ".turbotrace\n");
    write(&r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(&r, "fixtures/prices.json", "{}\n");
    write(
        &r,
        "test/getenv.ts",
        "export function getEnv(key: string): string | undefined {\n  return \
         process.env[key];\n}\n",
    );
    write(
        &r,
        "test/helper.ts",
        "import { getEnv } from './getenv';\nexport function pathFor(key: string): string | \
         undefined {\n  return process.env['GLOBAL_PATH'] || getEnv(key);\n}\n",
    );
    write(
        &r,
        "test/reader.ts",
        "import { readFileSync } from 'node:fs';\nimport { getEnv } from './getenv';\nimport { \
         pathFor } from './helper';\nexport const prices = \
         JSON.parse(readFileSync(getEnv('CHAIN_A1') || pathFor('CHAIN_INDEP'), 'utf8'));\n",
    );
    for i in 0..12 {
        write(&r, &format!("test/cycle{i:02}.ts"), &cycle_files());
    }
    write(
        &r,
        "test/zz-indep.ts",
        "process.env.CHAIN_INDEP = require('node:path').join(__dirname, \
         '../fixtures/prices.json');\n",
    );
    let g = graph(&r);
    let (patch, stats) = g.env_patch(&[]);
    assert_eq!((stats.uses, stats.resolved), (1, 0), "{stats:?}");
    let p = Patched::new(&g, patch);
    assert!(depends_on(&p, "test/reader.ts", "test/zz-indep.ts"));
}

#[test]
fn a_spent_budget_assembles_a_variable_name_from_an_argument() {
    let t = tempfile::tempdir().unwrap();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, ".gitignore", ".turbotrace\n");
    write(&r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(&r, "fixtures/prices.json", "{}\n");
    write(
        &r,
        "test/getenv.ts",
        "export function getEnv(key: string): string | undefined {\n  return \
         process.env[key];\n}\n",
    );
    write(
        &r,
        "test/helper.ts",
        "import { getEnv } from './getenv';\nexport function pathFor(key: string): string | \
         undefined {\n  return process.env['GLOBAL_PATH'] || getEnv('CHAIN_' + key);\n}\n",
    );
    write(
        &r,
        "test/reader.ts",
        "import { readFileSync } from 'node:fs';\nimport { getEnv } from './getenv';\nimport { \
         pathFor } from './helper';\nexport const prices = \
         JSON.parse(readFileSync(getEnv('CHAIN_A1') || pathFor('INDEP'), 'utf8'));\n",
    );
    for i in 0..12 {
        write(&r, &format!("test/cycle{i:02}.ts"), &cycle_files());
    }
    write(
        &r,
        "test/zz-indep.ts",
        "process.env.CHAIN_INDEP = require('node:path').join(__dirname, \
         '../fixtures/prices.json');\n",
    );
    let g = graph(&r);
    let (patch, stats) = g.env_patch(&[]);
    assert_eq!((stats.uses, stats.resolved), (1, 0), "{stats:?}");
    let p = Patched::new(&g, patch);
    assert!(depends_on(&p, "test/reader.ts", "test/zz-indep.ts"));
}

#[test]
fn a_spent_budget_deduplicates_helper_expansion() {
    let t = tempfile::tempdir().unwrap();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, ".gitignore", ".turbotrace\n");
    write(&r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(&r, "fixtures/prices.json", "{}\n");
    write(
        &r,
        "test/getenv.ts",
        "export function getEnv(key: string): string | undefined {\n  return \
         process.env[key];\n}\n",
    );
    write(
        &r,
        "test/bad.ts",
        "export function bad(): string | undefined {\n  return undefined;\n}\n",
    );
    for level in 0..=7 {
        let body = if level == 7 {
            "return bad() || process.env['X'];".to_owned()
        } else {
            let branches: String = (0..32).map(|i| format!(" || next('branch-{i}')")).collect();
            format!("return bad(){branches} || process.env['X'];")
        };
        let imports = if level == 7 {
            "import { bad } from './bad';".to_owned()
        } else {
            format!(
                "import {{ bad }} from './bad';\nimport {{ h{} as next }} from './h{}';",
                level + 1,
                level + 1
            )
        };
        write(
            &r,
            &format!("test/h{level}.ts"),
            &format!(
                "{imports}\nexport function h{level}(): string | undefined {{\n  {body}\n}}\n"
            ),
        );
    }
    write(
        &r,
        "test/reader.ts",
        "import { readFileSync } from 'node:fs';\nimport { getEnv } from './getenv';\nimport { h0 \
         } from './h0';\nexport const prices = JSON.parse(readFileSync(getEnv('CHAIN_A1') || \
         h0(), 'utf8'));\n",
    );
    for i in 0..12 {
        write(&r, &format!("test/cycle{i:02}.ts"), &cycle_files());
    }
    write(
        &r,
        "test/zz-x.ts",
        "process.env.X = require('node:path').join(__dirname, '../fixtures/prices.json');\n",
    );
    let g = graph(&r);
    let started = Instant::now();
    let (patch, stats) = g.env_patch(&[]);
    let elapsed = started.elapsed();
    assert_eq!((stats.uses, stats.resolved), (1, 0), "{stats:?}");
    assert!(stats.helpers >= 9, "{stats:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    let p = Patched::new(&g, patch);
    assert!(depends_on(&p, "test/reader.ts", "test/zz-x.ts"));
}

#[test]
fn a_spent_budget_takes_the_files_and_variables_an_oracle_answer_names() {
    let t = tempfile::tempdir().unwrap();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(&r, ".gitignore", ".turbotrace\n");
    write(&r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(&r, "fixtures/prices.json", "{}\n");
    write(&r, "test/reader.ts", CHAIN_READER);
    for i in 0..12 {
        write(&r, &format!("test/cycle{i:02}.ts"), &cycle_files());
    }
    write(
        &r,
        "test/scratch.ts",
        "import { randomUUID } from 'node:crypto';\nimport path from 'node:path';\nexport \
         function scratchFile({ prefix }: { prefix?: string } = {}): string {\n  return \
         path.resolve(__dirname, '../.scratch', `${prefix ?? ''}${randomUUID()}`);\n}\n",
    );
    write(
        &r,
        "test/zz-unknown.ts",
        "import { scratchFile } from './scratch';\nexport class PriceBook {\n  \
         constructor(private readonly catalogFile = scratchFile({ prefix: 'prices-' })) {}\n  \
         async childEnv() {\n    return { CHAIN_A1: this.catalogFile };\n  }\n}\n",
    );
    write(
        &r,
        "test/zz-extra.ts",
        "process.env.CHAIN_EXTRA = require('node:path').join(__dirname, \
         '../fixtures/prices.json');\n",
    );
    let g = graph(&r);
    let scratch = g.node_by_path("test/scratch.ts").unwrap();
    let oracle = |_, _: [u32; 2]| {
        Some(EnvAnswer {
            alts: vec![EnvAlt::Term(EnvTerm {
                base: EnvBase::Str,
                parts: vec![EnvPart::Var(EnvName::Name("CHAIN_EXTRA".to_owned()))],
            })],
            files: vec![scratch],
        })
    };
    let (patch, stats) = g.env_patch_with(&[], &oracle);
    assert_eq!((stats.uses, stats.resolved), (1, 0), "{stats:?}");
    let p = Patched::new(&g, patch);
    assert!(depends_on(&p, "test/reader.ts", "test/scratch.ts"));
    assert!(depends_on(&p, "test/reader.ts", "test/zz-extra.ts"));
}

#[test]
fn declared_values_and_known_variables() {
    let t = repo();
    let r = std::fs::canonicalize(t.path()).unwrap();
    write(
        &r,
        "scripts/report.ts",
        "import fs from 'node:fs';\nimport path from 'node:path';\nexport const a = \
         fs.readFileSync(path.join(process.env.GITHUB_WORKSPACE!, \
         'fixtures/prices.json'));\nexport const b = fs.readFileSync(path.join(process.env.HOME!, \
         '.config/tool.json'));\n",
    );
    let g = graph(&r);
    let decls = [EnvDecl {
        name: "PRICES_FIXTURE".to_owned(),
        values: vec!["fixtures/*.json".to_owned()],
    }];
    let (patch, stats) = g.env_patch(&decls);
    assert_eq!((stats.uses, stats.resolved), (3, 3), "{stats:?}");
    let p = Patched::new(&g, patch);
    let client = p.node_by_path("src/client.ts").unwrap();
    assert!(depends_on(&p, "src/client.ts", "fixtures/prices.json"));
    assert!(
        p.memberships(client)
            .any(|m| m.dir == "fixtures" && m.pattern == "*.json")
    );
    assert!(depends_on(&p, "scripts/report.ts", "fixtures/prices.json"));
    assert!(!depends_on(&g, "scripts/report.ts", "fixtures/prices.json"));
    let report = p.node_by_path("scripts/report.ts").unwrap();
    assert_eq!(
        p.memberships(report).count(),
        g.memberships(report).count(),
        "nothing for the path below HOME"
    );
    assert_eq!(p.probes(report).count(), g.probes(report).count());
}
