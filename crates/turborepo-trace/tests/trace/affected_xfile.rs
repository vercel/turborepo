#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::Path,
    process::{Command, Output},
    time::{Duration, Instant},
};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn run_env(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut c = Command::new(support::harness());
    c.args(args)
        .current_dir(root)
        .env("TURBO_TRACE_DEBUG_BIND", "1")
        .env("TURBO_TRACE_DEBUG_HINTS", root.join("hints.toml"));
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().expect("run the harness")
}

fn lines_env(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Vec<String> {
    let o = run_env(root, args, env);
    assert!(
        o.status.success(),
        "harness {args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn affected(root: &Path, changed: &str) -> Vec<String> {
    lines_env(
        root,
        &["affected", "--tests", "jest", "--changed", changed],
        &[],
    )
}

#[test]
fn direct_file_parameter_uses_the_callers_path() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    write(root, "package.json", r#"{"name":"app","version":"1.0.0"}"#);
    write(root, "jest.config.js", "module.exports = {};");
    write(
        root,
        "src/read.ts",
        "import fs from 'node:fs'; export function read(p: string) {return fs.readFileSync(p, \
         'utf8');}",
    );
    for key in ["a", "b"] {
        write(root, &format!("data/{key}.txt"), key);
        write(
            root,
            &format!("test/{key}.test.ts"),
            &format!(
                "import {{ read }} from '../src/read'; import {{ join }} from 'node:path'; \
                 test('data/a.txt', () => \
                 expect(read(join(__dirname,'../data/{key}.txt'))).toBe('{key}'));"
            ),
        );
    }
    let args = ["affected", "--tests", "jest", "--changed", "data/a.txt"];
    assert_eq!(
        affected_unbound(root, "data/a.txt"),
        ["test/a.test.ts", "test/b.test.ts"]
    );
    let default = [("TURBO_TRACE_DEBUG_BIND", "")];
    assert_eq!(lines_env(root, &args, &default), ["test/a.test.ts"]);
    write(
        root,
        "test/b.test.ts",
        "import { read } from '../src/read'; import { join } from 'node:path'; \
         read(join(__dirname,'../data/a.txt'));",
    );
    assert_eq!(
        lines_env(root, &args, &default),
        ["test/a.test.ts", "test/b.test.ts"]
    );
}

#[test]
fn a_reader_called_through_a_namespace_can_receive_an_environment_path() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    write(root, "package.json", r#"{"name":"app","version":"1.0.0"}"#);
    write(root, "jest.config.js", "module.exports = {};");
    write(
        root,
        "src/read.ts",
        "import fs from 'node:fs'; export function read(p: string) {return fs.readFileSync(p);}",
    );
    write(root, "src/index.ts", "export * from './read';");
    write(
        root,
        "test/direct.test.ts",
        "import { read } from '../src/read'; read(process.env.FILE);",
    );
    write(
        root,
        "test/dynamic.test.ts",
        "import * as api from '../src'; api[process.env.KEY](process.env.FILE);",
    );
    write(
        root,
        "src/other.ts",
        "export function other(){return 'other.txt'}",
    );
    write(
        root,
        "test/computed.test.ts",
        "import { read } from '../src/read'; import {other} from '../src/other'; read(other());",
    );
    write(root, "test/other.test.ts", "test('other', () => {});");
    write(root, "data/input.txt", "ok");
    assert_eq!(
        lines_env(
            root,
            &["affected", "--tests", "jest", "--changed", "data/input.txt"],
            &[("TURBO_TRACE_DEBUG_BIND", "")]
        ),
        ["test/direct.test.ts", "test/dynamic.test.ts"]
    );
}

fn affected_unbound(root: &Path, changed: &str) -> Vec<String> {
    lines_env(
        root,
        &["affected", "--tests", "jest", "--changed", changed],
        &[("TURBO_TRACE_DEBUG_BIND", "0")],
    )
}

const HELPER: &str = r#"import { existsSync } from 'fs';
import { join } from 'path';

const TABLES = {
  'svc-a': 'services/svc-a/src/routes',
  'svc-b': 'services/svc-b/src/routes.ts',
};

export type ServiceName = keyof typeof TABLES;

function ownTable(): string | undefined {
  const own = join(process.cwd(), 'src', 'routes.ts');
  if (existsSync(own)) {
    return `${process.cwd()}/src/routes`;
  }
}

export function collectTables(extra: ServiceName[] = []) {
  const paths = new Set<string>();
  const local = ownTable();
  if (local) {
    paths.add(local);
  }
  for (const name of extra) {
    if (!TABLES[name]) {
      throw new Error(`no table for `);
    }
    paths.add(TABLES[name]);
  }
  let merged: unknown[] = [];
  for (const tablePath of paths) {
    const loaded = require(tablePath);
    merged = [...merged, ...loaded.routes];
  }
  return { routes: merged };
}

interface Opts {
  extraRoutes?: ServiceName[];
  seed?: boolean;
}

export function startService(opts: Opts = {}) {
  const { extraRoutes = [] } = opts;
  const definition = collectTables(extraRoutes);
  return { definition, seed: opts.seed ?? true };
}
"#;

fn helper_repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(
        r,
        "packages/helpers/package.json",
        r#"{"name":"helpers","version":"1.0.0"}"#,
    );
    write(
        r,
        "packages/helpers/jest.config.js",
        "module.exports = {\n  moduleNameMapper: { '^services/(.*)$': \
         '<rootDir>/../../services/$1' },\n};\n",
    );
    write(
        r,
        "packages/helpers/index.ts",
        "export * from './start-service';\n",
    );
    write(r, "packages/helpers/start-service.ts", HELPER);
    for s in ["svc-a", "svc-b"] {
        write(
            r,
            &format!("services/{s}/package.json"),
            &format!(r#"{{"name":"{s}","version":"1.0.0"}}"#),
        );
    }
    write(
        r,
        "services/svc-a/src/routes.ts",
        "import { handler } from './handler';\nexport const routes = [handler];\n",
    );
    write(
        r,
        "services/svc-a/src/handler.ts",
        "export const handler = () => 1;\n",
    );
    write(
        r,
        "services/svc-b/src/routes.ts",
        "export const routes = [];\n",
    );
    write(
        r,
        "packages/x/package.json",
        r#"{"name":"x","version":"1.0.0"}"#,
    );
    write(r, "packages/x/jest.config.js", "module.exports = {};\n");
    write(
        r,
        "packages/x/test/a.test.ts",
        "import { startService } from '../../helpers';\nconst { definition } = startService({ \
         extraRoutes: ['svc-a'] });\ntest('a', () => { expect(definition).toBeDefined(); });\n",
    );
    write(
        r,
        "packages/x/test/b.test.ts",
        "import { startService } from '../../helpers';\nconst { definition } = startService({ \
         extraRoutes: ['svc-b'], seed: false });\ntest('b', () => { \
         expect(definition).toBeDefined(); });\n",
    );
    write(
        r,
        "packages/x/test/c.test.ts",
        "import { startService } from '../../helpers';\nconst { definition } = \
         startService();\ntest('c', () => { expect(definition).toBeDefined(); });\n",
    );
    write(
        r,
        "packages/x/test/plain.test.ts",
        "test('plain', () => {});\n",
    );
    write(r, "README.md", "x\n");
    d
}

const A: &str = "packages/x/test/a.test.ts";
const B: &str = "packages/x/test/b.test.ts";
const C: &str = "packages/x/test/c.test.ts";

#[test]
fn a_key_selects_the_route_module_at_the_caller() {
    let d = helper_repo();
    let r = d.path();
    assert_eq!(
        affected_unbound(r, "services/svc-a/src/routes.ts"),
        [A, B, C]
    );
    assert_eq!(
        affected_unbound(r, "services/svc-b/src/routes.ts"),
        [A, B, C]
    );
    assert_eq!(affected(r, "services/svc-a/src/routes.ts"), [A]);
    assert_eq!(affected(r, "services/svc-a/src/handler.ts"), [A]);
    assert_eq!(affected(r, "services/svc-b/src/routes.ts"), [B]);
    assert_eq!(affected(r, "packages/helpers/start-service.ts"), [A, B, C]);
    assert!(affected(r, "README.md").is_empty());
}

#[test]
fn a_step_budget_that_runs_out_closes_nothing() {
    let d = helper_repo();
    let r = d.path();
    let changes = [
        "services/svc-a/src/routes.ts",
        "services/svc-a/src/handler.ts",
        "services/svc-b/src/routes.ts",
        "packages/helpers/start-service.ts",
        "README.md",
    ];
    let run = |changed: &str, steps: &str| -> (Vec<String>, bool) {
        let o = run_env(
            r,
            &[
                "affected",
                "--tests",
                "jest",
                "--changed",
                changed,
                "--stats",
            ],
            &[("TURBO_TRACE_DEBUG_BIND_STEPS", steps)],
        );
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let exhausted = String::from_utf8_lossy(&o.stderr).contains("budget exhausted");
        let out = String::from_utf8(o.stdout).unwrap();
        (out.lines().map(str::to_owned).collect(), exhausted)
    };
    let answers: Vec<(Vec<String>, Vec<String>)> = changes
        .iter()
        .map(|c| (affected(r, c), affected_unbound(r, c)))
        .collect();
    let mut budgets: Vec<u32> = (1..=24).collect();
    let mut n = 24u32;
    while n < 100_000 {
        n += n / 2;
        budgets.push(n);
    }
    let (mut spent, mut whole) = (0, 0);
    for steps in budgets {
        let steps = steps.to_string();
        for (changed, (bound, unbound)) in changes.iter().zip(&answers) {
            let (got, exhausted) = run(changed, &steps);
            for t in bound {
                assert!(
                    got.contains(t),
                    "{steps} step(s), {changed}: {t} is not selected ({got:?})"
                );
            }
            for t in &got {
                assert!(
                    unbound.contains(t),
                    "{steps} step(s), {changed}: {t} is selected ({got:?})"
                );
            }
            if exhausted {
                spent += 1;
            } else {
                whole += 1;
                assert_eq!(&got, bound, "{steps} step(s), {changed}");
            }
        }
    }
    assert!(spent > 0 && whole > 0, "{spent} spent, {whole} whole");
    let (got, exhausted) = run("services/svc-b/src/routes.ts", "1");
    assert!(exhausted);
    assert_eq!(got, [A, B, C]);
}

fn repeated_imports(declarations: usize, calls: usize) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(
        r,
        "packages/helpers/package.json",
        r#"{"name":"helpers","version":"1.0.0"}"#,
    );
    write(
        r,
        "packages/helpers/start-service.ts",
        "const TABLES = {\n  'svc-a': 'services/svc-a/src/routes',\n  'svc-b': \
         'services/svc-b/src/routes',\n};\nexport type ServiceName = keyof typeof TABLES;\nexport \
         function startService(name: ServiceName) {\n  const tablePath = TABLES[name];\n  return \
         require(tablePath);\n}\n",
    );
    write(
        r,
        "packages/x/package.json",
        r#"{"name":"x","version":"1.0.0"}"#,
    );
    write(r, "packages/x/jest.config.js", "module.exports = {};\n");
    for s in ["svc-a", "svc-b"] {
        write(
            r,
            &format!("services/{s}/src/routes.ts"),
            "export const routes = [];\n",
        );
    }
    let mut src = String::new();
    for i in 0..declarations {
        src.push_str(&format!(
            "import {{ startService as s{i} }} from '../../helpers/start-service';\n"
        ));
    }
    for i in 0..calls {
        src.push_str(&format!("s{i}('svc-a');\n"));
    }
    write(r, "packages/x/test/repeated.test.ts", &src);
    write(r, "README.md", "x\n");
    d
}

const REPEATED: &str = "packages/x/test/repeated.test.ts";

fn repeated_imports_time(n: usize) -> Duration {
    let d = repeated_imports(n, n);
    let t = Instant::now();
    let out = affected(d.path(), "packages/helpers/start-service.ts");
    let took = t.elapsed();
    assert!(out.contains(&REPEATED.to_owned()), "n={n}: {out:?}");
    took
}

#[test]
fn a_file_past_the_bound_is_still_selected_for_what_the_export_reaches() {
    let d = repeated_imports(4, 1);
    let r = d.path();
    assert_eq!(affected(r, "services/svc-a/src/routes.ts"), [REPEATED]);
    assert!(affected(r, "services/svc-b/src/routes.ts").is_empty());
    let d = repeated_imports(512, 1);
    let r = d.path();
    assert_eq!(affected(r, "services/svc-a/src/routes.ts"), [REPEATED]);
    assert_eq!(affected(r, "services/svc-b/src/routes.ts"), [REPEATED]);
}

#[test]
fn repeated_imports_do_not_cost_the_square_of_the_file() {
    let small = (0..3).map(|_| repeated_imports_time(512)).min().unwrap();
    let big = (0..3)
        .map(|_| repeated_imports_time(16 * 512))
        .min()
        .unwrap();
    let ratio = big.as_secs_f64() / small.as_secs_f64().max(1e-9);
    assert!(
        ratio <= 24.0,
        "a 16x larger file costs {ratio:.1}x the query ({small:?} then {big:?})"
    );
}

#[test]
fn new_callers_are_bound_on_refresh() {
    let d = helper_repo();
    let r = d.path();
    assert_eq!(affected(r, "services/svc-b/src/routes.ts"), [B]);
    write(
        r,
        "packages/x/test/d.test.ts",
        "import { collectTables } from '../../helpers';\nconst definition = \
         collectTables([process.argv[2] as any]);\ntest('d', () => { \
         expect(definition).toBeDefined(); });\n",
    );
    const D: &str = "packages/x/test/d.test.ts";
    assert_eq!(affected(r, "services/svc-b/src/routes.ts"), [B, D]);
    assert_eq!(affected(r, "services/svc-a/src/routes.ts"), [A, D]);
    write(
        r,
        "packages/x/test/e.test.ts",
        "import { startService } from '../../helpers';\nconst variants = \
         [startService];\ntest('e', () => { variants.forEach((s) => s()); });\n",
    );
    const E: &str = "packages/x/test/e.test.ts";
    assert_eq!(affected(r, "services/svc-b/src/routes.ts"), [B, D, E]);
    write(
        r,
        "packages/x/test/b.test.ts",
        "import { startService } from '../../helpers';\nconst { definition } = startService({ \
         seed: false });\ntest('b', () => { expect(definition).toBeDefined(); });\n",
    );
    assert_eq!(affected(r, "services/svc-b/src/routes.ts"), [D, E]);
}

#[test]
fn an_escape_in_the_helper_keeps_the_table_on_the_helper() {
    let d = helper_repo();
    let r = d.path();
    assert_eq!(affected(r, "services/svc-a/src/routes.ts"), [A]);
    write(
        r,
        "packages/helpers/start-service.ts",
        &HELPER.replace(
            "interface Opts {",
            "export const registry = [collectTables];\n\ninterface Opts {",
        ),
    );
    assert_eq!(affected(r, "services/svc-a/src/routes.ts"), [A, B, C]);
    write(r, "packages/helpers/start-service.ts", HELPER);
    assert_eq!(affected(r, "services/svc-a/src/routes.ts"), [A]);
}

const RUNNER: &str = r#"interface Options {
  configPath: string;
  tags: string[];
}

export async function generateEntrypoint(options: Options) {
  const content = await generateSource(options, 'out');
  return { content };
}

export async function generateSource(options: Options, moduleDirectory: string) {
  const config = require(options.configPath);
  return JSON.stringify({ config, moduleDirectory, tags: options.tags });
}
"#;

fn runner_repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(
        r,
        "packages/runner/package.json",
        r#"{"name":"runner","version":"1.0.0"}"#,
    );
    write(
        r,
        "packages/runner/jest.config.js",
        "module.exports = {};\n",
    );
    write(r, "packages/runner/generate.ts", RUNNER);
    write(
        r,
        "packages/runner/test/known.test.ts",
        "import { join } from 'path';\nimport { generateEntrypoint } from \
         '../generate';\ntest('known', async () => {\n  await generateEntrypoint({ configPath: \
         join(__dirname, 'fixtures/routes.ts'), tags: [] });\n});\n",
    );
    write(
        r,
        "packages/runner/test/fixtures/routes.ts",
        "import { endpoint } from './endpoint';\nexport const routes = [endpoint];\n",
    );
    write(
        r,
        "packages/runner/test/fixtures/endpoint.ts",
        "export const endpoint = () => 1;\n",
    );
    write(
        r,
        "packages/runner/test/other.test.ts",
        "import * as generate from '../generate';\ntest('other', () => { expect(typeof \
         generate).toBe('object'); });\n",
    );
    write(r, "README.md", "x\n");
    d
}

const KNOWN: &str = "packages/runner/test/known.test.ts";
const OTHER: &str = "packages/runner/test/other.test.ts";

#[test]
fn a_module_path_parameter_belongs_to_the_caller() {
    let d = runner_repo();
    let r = d.path();
    assert_eq!(affected_unbound(r, "README.md"), [KNOWN, OTHER]);
    assert_eq!(affected(r, "README.md"), [OTHER]);
    assert_eq!(
        affected(r, "packages/runner/test/fixtures/endpoint.ts"),
        [KNOWN, OTHER]
    );
    write(
        r,
        "packages/runner/test/other.test.ts",
        "import { generateSource } from '../generate';\ntest('other', () => { expect(typeof \
         generateSource).toBe('function'); });\n",
    );
    assert_eq!(affected(r, "README.md"), [OTHER]);
    write(
        r,
        "packages/runner/test/other.test.ts",
        "import '../generate';\ntest('other', () => {});\n",
    );
    assert!(affected(r, "README.md").is_empty());
    assert_eq!(
        affected(r, "packages/runner/test/fixtures/endpoint.ts"),
        [KNOWN]
    );
    write(
        r,
        "packages/runner/test/argv.test.ts",
        "import { generateEntrypoint } from '../generate';\ntest('argv', async () => {\n  await \
         generateEntrypoint({ configPath: process.argv[2], tags: [] });\n});\n",
    );
    assert_eq!(
        affected(r, "README.md"),
        ["packages/runner/test/argv.test.ts"]
    );
}

#[test]
fn the_floor_report_shows_bound_records_on_the_supplier() {
    let d = runner_repo();
    let r = d.path();
    let out = lines_env(r, &["floor", "--tests", "jest"], &[]).join("\n");
    assert!(out.contains("uncertainty floor: 1 of 2 entries"), "{out}");
    assert!(out.contains("packages/runner/test/other.test.ts"), "{out}");
    assert!(!out.contains("packages/runner/generate.ts\n"), "{out}");
    let off = lines_env(
        r,
        &["floor", "--tests", "jest"],
        &[("TURBO_TRACE_DEBUG_BIND", "0")],
    )
    .join("\n");
    assert!(off.contains("uncertainty floor: 2 of 2 entries"), "{off}");
}

const MARKED: &str = r#"interface Options {
  configPath?: string;
}

export function loadConfig(options: Options) {
  return require(options['\u0000array']);
}
"#;

fn marked_property_repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(
        r,
        "packages/loader/package.json",
        r#"{"name":"loader","version":"1.0.0"}"#,
    );
    write(
        r,
        "packages/loader/jest.config.js",
        "module.exports = {};\n",
    );
    write(r, "packages/loader/load.ts", MARKED);
    write(
        r,
        "packages/loader/test/known.test.ts",
        "import { loadConfig } from '../load';\nconst configPath = \
         './fixtures/routes.ts';\ntest('known', () => {\n  loadConfig({ '\\u0000array': \
         configPath });\n});\n",
    );
    write(
        r,
        "packages/loader/fixtures/routes.ts",
        "import { endpoint } from './endpoint';\nexport const routes = [endpoint];\n",
    );
    write(
        r,
        "packages/loader/fixtures/endpoint.ts",
        "export const endpoint = () => 1;\n",
    );
    write(
        r,
        "packages/loader/test/other.test.ts",
        "import '../load';\ntest('other', () => {});\n",
    );
    write(r, "README.md", "x\n");
    d
}

#[test]
fn a_property_named_like_the_array_marker_is_a_property() {
    let d = marked_property_repo();
    let r = d.path();
    const KNOWN: &str = "packages/loader/test/known.test.ts";
    assert_eq!(affected(r, "packages/loader/fixtures/endpoint.ts"), [KNOWN]);
    assert!(affected(r, "README.md").is_empty());
}

fn summaries_repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    write(
        r,
        "lib/paths.ts",
        "import { join } from 'path';\nexport function configPath(name: string) {\n  return \
         join(__dirname, 'configs', `${name}.js`);\n}\nexport const DEFAULT = join(__dirname, \
         'configs', 'default.js');\n",
    );
    for c in ["prod", "default", "other"] {
        write(r, &format!("lib/configs/{c}.js"), "module.exports = {};\n");
    }
    write(
        r,
        "app/load.ts",
        "import { configPath, DEFAULT } from '../lib/paths';\nexport const prod = \
         require(configPath('prod'));\nexport const fallback = require(DEFAULT);\n",
    );
    write(
        r,
        "app/test/load.test.ts",
        "import { prod } from '../load';\ntest('load', () => { expect(prod).toBeDefined(); });\n",
    );
    write(r, "README.md", "x\n");
    d
}

#[test]
fn results_of_calls_and_constants_of_other_files() {
    let d = summaries_repo();
    let r = d.path();
    const T: &str = "app/test/load.test.ts";
    assert_eq!(affected_unbound(r, "README.md"), [T]);
    assert!(affected(r, "README.md").is_empty());
    assert_eq!(affected(r, "lib/configs/prod.js"), [T]);
    assert_eq!(affected(r, "lib/configs/default.js"), [T]);
    write(
        r,
        "lib/paths.ts",
        "import { join } from 'path';\nexport function configPath(name: string) {\n  return \
         join(__dirname, 'configs', 'other.js');\n}\nexport const DEFAULT = join(__dirname, \
         'configs', 'default.js');\n",
    );
    assert_eq!(affected(r, "lib/configs/other.js"), [T]);
    assert!(affected(r, "lib/configs/prod.js").is_empty());
}

#[test]
fn the_bound_patch_is_kept_with_the_graph() {
    let d = helper_repo();
    let r = d.path();
    let run = |changed: &str| {
        let o = run_env(
            r,
            &[
                "affected",
                "--tests",
                "jest",
                "--changed",
                changed,
                "--stats",
            ],
            &[],
        );
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        let bound = err
            .lines()
            .find(|l| l.starts_with("bound:"))
            .unwrap_or_else(|| panic!("no bound line in {err}"))
            .to_owned();
        (String::from_utf8(o.stdout).unwrap(), bound)
    };
    let (first, line) = run("services/svc-a/src/routes.ts");
    assert!(!line.contains("(cached)"), "{line}");
    assert!(line.contains("site(s) closed"), "{line}");
    let (second, line) = run("services/svc-a/src/routes.ts");
    assert!(line.contains("(cached)"), "{line}");
    assert_eq!(first, second);
    assert_eq!(first.lines().collect::<Vec<_>>(), [A]);
    let (other, line) = run("services/svc-b/src/routes.ts");
    assert!(line.contains("(cached)"), "{line}");
    assert_eq!(other.lines().collect::<Vec<_>>(), [B]);
    write(
        r,
        C,
        "import { startService } from '../../helpers';\nconst { definition } = startService({ \
         extraRoutes: ['svc-b'] });\ntest('c', () => { expect(definition).toBeDefined(); });\n",
    );
    let (after, line) = run("services/svc-b/src/routes.ts");
    assert!(!line.contains("(cached)"), "{line}");
    assert_eq!(after.lines().collect::<Vec<_>>(), [B, C]);
    let cache = std::fs::read_dir(r)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .chain([r.join(".turbo/trace")])
        .find_map(|p| {
            let f = p.join("cache/derived-bound");
            f.exists().then_some(f)
        });
    if let Some(f) = cache {
        let mut b = std::fs::read(&f).unwrap();
        let n = b.len();
        b.truncate(n - 3);
        std::fs::write(&f, &b).unwrap();
        let (again, line) = run("services/svc-b/src/routes.ts");
        assert!(!line.contains("(cached)"), "{line}");
        assert_eq!(again, after);
    }
}

fn copy_dir(from: &Path, to: &Path, skip: &str) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        if e.file_name() == skip {
            continue;
        }
        let (p, t) = (e.path(), to.join(e.file_name()));
        if p.is_dir() {
            copy_dir(&p, &t, "");
        } else {
            std::fs::copy(&p, &t).unwrap();
        }
    }
}

fn store_only(root: &Path) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    copy_dir(&root.join(".turbo/trace"), d.path(), "cache");
    d
}

fn kept_is_derived_from_nothing(r: &Path, what: &str) -> (&'static str, bool) {
    let o = run_env(
        r,
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            "README.md",
            "--stats",
        ],
        &[],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    let line = err
        .lines()
        .find(|l| l.starts_with("bound:"))
        .unwrap_or_else(|| panic!("{what}: no bound line in {err}"));
    let how = if line.contains("(cached)") {
        "cached"
    } else if line.contains("(kept across the edit)") {
        "kept"
    } else if line.contains("replayed") {
        "replayed"
    } else {
        "bound"
    };
    let reused = err
        .lines()
        .any(|l| l.starts_with("load:") && l.contains("composed parts reused"));
    let scratch = [("TURBO_TRACE_DEBUG_DERIVED_CACHE", "0")];
    let export = ["graph", "export", "--format", "ndjson"];
    let kept = lines_env(r, &export, &[]);
    assert!(kept.iter().any(|l| l.contains("bound: ")), "{what}");
    assert_eq!(kept, lines_env(r, &export, &scratch), "{what}: the graph");
    let fresh = store_only(r);
    let dir = fresh.path().to_str().unwrap();
    let fresh_export = [
        "graph",
        "export",
        "--format",
        "ndjson",
        "--graph",
        dir,
        "--no-refresh",
    ];
    assert_eq!(
        kept,
        lines_env(r, &fresh_export, &scratch),
        "{what}: the graph, against the same shards composed from nothing"
    );
    for changed in [
        "services/svc-a/src/routes.ts",
        "services/svc-b/src/routes.ts",
    ] {
        let args = ["affected", "--tests", "jest", "--changed", changed];
        let selected = lines_env(r, &args, &[]);
        assert_eq!(selected, lines_env(r, &args, &scratch), "{what}: {changed}");
        let fresh_args = [
            "affected",
            "--tests",
            "jest",
            "--changed",
            changed,
            "--graph",
            dir,
            "--no-refresh",
        ];
        assert_eq!(
            selected,
            lines_env(r, &fresh_args, &scratch),
            "{what}: {changed}, against the same shards composed from nothing"
        );
    }
    (how, reused)
}

#[test]
fn a_replayed_run_is_the_run_bound_from_nothing() {
    let d = helper_repo();
    let r = d.path();
    let reused = std::cell::Cell::new(false);
    let step = |what: &str| -> &'static str {
        let (how, kept) = kept_is_derived_from_nothing(r, what);
        reused.set(kept);
        how
    };
    let caller = |arg: &str| {
        format!(
            "import {{ startService }} from '../../helpers';\nconst {{ definition }} = \
             startService({arg});\ntest('t', () => {{ expect(definition).toBeDefined(); }});\n"
        )
    };
    assert_eq!(step("the first query"), "bound");
    assert!(!reused.get(), "the first open composes");
    assert_eq!(step("nothing changed"), "cached");
    assert!(!reused.get(), "an unchanged graph reads its own caches");
    write(
        r,
        A,
        &format!("{}// a comment\n", caller("{ extraRoutes: ['svc-a'] }")),
    );
    assert_eq!(step("a comment in a caller"), "replayed");
    assert!(
        reused.get(),
        "a comment keeps every reference: the composed graph is kept, and the recorded run is \
         replayed against it"
    );
    write(r, "README.md", "y\n");
    assert_ne!(step("a file that is no code"), "bound");
    write(
        r,
        "packages/x/test/plain.test.ts",
        "test('plain', () => { expect(1).toBe(1); });\n",
    );
    assert_eq!(step("a test that does not use the helper"), "kept");
    assert!(reused.get());
    write(
        r,
        "packages/x/test/plain.test.ts",
        "// a line above\ntest('plain', () => { expect(1).toBe(1); });\n",
    );
    assert_eq!(step("a line above, in that test"), "kept");
    write(r, "packages/x/src/unrelated.ts", "export const z = 1;\n");
    assert_eq!(step("a new file nothing imports"), "replayed");
    write(
        r,
        "services/svc-a/src/handler.ts",
        "export const handler = () => 2;\n",
    );
    step("a module a bound site loads");
    write(r, C, &caller("{ extraRoutes: ['svc-b'] }"));
    assert_eq!(step("a caller passes another key"), "bound");
    write(r, C, &format!("\n{}", caller("{ extraRoutes: ['svc-b'] }")));
    assert_eq!(step("a call moves to another line"), "bound");
    assert!(
        reused.get(),
        "a line above the references changes nothing composition reads: the composed graph is \
         kept, while the facts of the caller changed and the run is bound again"
    );
    write(
        r,
        "packages/helpers/start-service.ts",
        &HELPER.replace(
            "'svc-b': 'services/svc-b/src/routes.ts'",
            "'svc-b': 'services/svc-a/src/routes'",
        ),
    );
    assert_eq!(step("the callee's table"), "bound");
    write(r, "packages/helpers/start-service.ts", HELPER);
    assert_eq!(step("the callee's table, back"), "bound");
    write(
        r,
        "packages/x/test/d.test.ts",
        "import { collectTables } from '../../helpers';\nconst definition = \
         collectTables([process.argv[2] as any]);\ntest('d', () => { \
         expect(definition).toBeDefined(); });\n",
    );
    assert_eq!(step("a new caller"), "bound");
    assert!(!reused.get(), "a new file: composed again");
    std::fs::remove_file(r.join("packages/x/test/d.test.ts")).unwrap();
    assert_eq!(step("the caller is deleted"), "bound");
    std::fs::remove_file(r.join(B)).unwrap();
    assert_eq!(step("another caller is deleted"), "bound");
    write(r, B, &caller("{ extraRoutes: ['svc-b'], seed: false }"));
    assert_eq!(step("and comes back"), "bound");
    write(
        r,
        "hints.toml",
        "[[hint]]\nfiles = \"packages/helpers/start-service.ts\"\ndepends-on = \
         [\"services/svc-b/src/routes.ts\"]\n",
    );
    step("a hint");
    write(
        r,
        "hints.toml",
        "[[hint]]\nfiles = \"packages/x/test/c.test.ts\"\ndepends-on = \
         [\"services/svc-a/src/**\"]\n",
    );
    step("another hint");
    std::fs::remove_file(r.join("hints.toml")).unwrap();
    step("no hint");
    assert_eq!(step("nothing changed again"), "cached");
    let kept = r.join(".turbo/trace/cache/xfile-trace");
    let mut b = std::fs::read(&kept).expect("the recorded run is kept with the graph");
    let n = b.len();
    b.truncate(n - 2);
    std::fs::write(&kept, &b).unwrap();
    write(
        r,
        A,
        &format!(
            "{}// another comment\n",
            caller("{ extraRoutes: ['svc-a'] }")
        ),
    );
    assert_eq!(step("a comment, with a damaged recorded run"), "bound");
    write(
        r,
        A,
        &format!(
            "{}// a third comment\n",
            caller("{ extraRoutes: ['svc-a'] }")
        ),
    );
    assert_eq!(step("a comment again"), "replayed");
}

#[test]
fn edit_sequences_keep_the_graph_the_shards_give() {
    const FILES: [&str; 8] = [
        A,
        B,
        C,
        "packages/helpers/start-service.ts",
        "packages/helpers/index.ts",
        "services/svc-a/src/routes.ts",
        "services/svc-a/src/handler.ts",
        "packages/x/test/plain.test.ts",
    ];
    const ARGS: [&str; 4] = [
        "",
        "{ extraRoutes: ['svc-a'] }",
        "{ extraRoutes: ['svc-b'] }",
        "{ extraRoutes: ['svc-a', 'svc-b'] }",
    ];
    const EXTRA: &str = "packages/x/test/e.test.ts";
    let caller = |arg: &str| {
        format!(
            "import {{ startService }} from '../../helpers';\nconst {{ definition }} = \
             startService({arg});\ntest('t', () => {{ expect(definition).toBeDefined(); }});\n"
        )
    };
    let mut seen = std::collections::BTreeSet::new();
    for seed in 1..=3u64 {
        let d = helper_repo();
        let r = d.path();
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ((x >> 11) % n as u64) as usize
        };
        kept_is_derived_from_nothing(r, &format!("seed {seed}: the first query"));
        for i in 0..8 {
            let kind = next(8);
            let file = FILES[next(FILES.len())];
            let text = std::fs::read_to_string(r.join(file)).unwrap();
            let what = match kind {
                0..=2 => {
                    write(r, file, &format!("// above\n{text}"));
                    format!("a line above everything in {file}")
                }
                3..=5 => {
                    write(r, file, &format!("{text}\nexport const added{i} = {i};\n"));
                    format!("a line below everything in {file}")
                }
                6 => {
                    let (c, arg) = ([B, C][next(2)], ARGS[next(ARGS.len())]);
                    write(r, c, &caller(arg));
                    format!("{c} passes {arg:?}")
                }
                _ => {
                    if r.join(EXTRA).exists() {
                        std::fs::remove_file(r.join(EXTRA)).unwrap();
                        "a caller is deleted".to_owned()
                    } else {
                        write(r, EXTRA, &caller(ARGS[next(ARGS.len())]));
                        "a new caller".to_owned()
                    }
                }
            };
            let what = format!("seed {seed}, step {i}: {what}");
            seen.insert(kept_is_derived_from_nothing(r, &what));
        }
    }
    for want in [
        ("kept", true),
        ("replayed", true),
        ("bound", true),
        ("bound", false),
    ] {
        assert!(
            seen.contains(&want),
            "no step with the bound layer {} and the composed graph {}: {seen:?}",
            want.0,
            if want.1 { "kept" } else { "composed again" }
        );
    }
}

#[test]
fn a_closed_table_lends_no_names() {
    let d = helper_repo();
    let r = d.path();
    write(
        r,
        "packages/helpers/load.ts",
        "const MODS = {\n  a: 'services/svc-a/src/routes',\n  b: \
         'services/svc-b/src/routes.ts',\n};\nexport function load(key: keyof typeof MODS) {\n  \
         return require(MODS[key]);\n}\n",
    );
    write(
        r,
        "packages/x/test/d.test.ts",
        "import fs from 'fs';\nimport { load } from '../../helpers/load';\nconst routes = \
         load('a');\nconst extra = fs.readFileSync((globalThis as any).somePath, \
         'utf8');\ntest('d', () => { expect(routes).toBeDefined(); expect(extra).toBeDefined(); \
         });\n",
    );
    const D: &str = "packages/x/test/d.test.ts";
    assert!(affected(r, "services/svc-a/src/routes.ts").contains(&D.to_owned()));
    let why = || {
        let o = run_env(
            r,
            &[
                "affected",
                "--tests",
                "jest",
                "--changed",
                "services/svc-b/src/routes.ts",
                "--explain",
                "packages/x/test/d.test.ts",
                "--stats",
            ],
            &[("TURBO_TRACE_DEBUG_BIND_DEBUG", "helpers")],
        );
        format!(
            "{}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };
    assert!(
        !affected(r, "services/svc-b/src/routes.ts").contains(&D.to_owned()),
        "{}",
        why()
    );
    assert!(
        lines_env(
            r,
            &[
                "affected",
                "--tests",
                "jest",
                "--changed",
                "services/svc-b/src/routes.ts"
            ],
            &[("TURBO_TRACE_DEBUG_BIND_NAMES", "0")],
        )
        .contains(&D.to_owned())
    );
    assert!(affected_unbound(r, "services/svc-b/src/routes.ts").contains(&D.to_owned()));
    write(
        r,
        "packages/helpers/load.ts",
        "const MODS = {\n  a: 'services/svc-a/src/routes',\n  b: \
         'services/svc-b/src/routes.ts',\n};\nexport const DEFAULT = \
         'services/svc-b/src/routes.ts';\nexport function load(key: keyof typeof MODS) {\n  \
         return require(MODS[key]);\n}\n",
    );
    assert!(affected(r, "services/svc-b/src/routes.ts").contains(&D.to_owned()));
}

fn closing_repo(open_table: bool) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    let escape = if open_table {
        "export const registry = [load];\n"
    } else {
        ""
    };
    write(
        r,
        "lib/load.ts",
        &format!(
            "const MODS = {{ a: './mods/a.ts', b: './mods/b.ts' }};\nexport function load(key: \
             keyof typeof MODS) {{\n  return require(MODS[key]);\n}}\n{escape}"
        ),
    );
    write(r, "lib/mods/a.ts", "export const a = 1;\n");
    write(r, "lib/mods/b.ts", "export const b = 2;\n");
    write(
        r,
        "test/load.test.ts",
        "import fs from 'fs';\nimport { load } from '../lib/load';\nconst m = load('a');\nconst \
         extra = fs.readFileSync((globalThis as any).somePath, 'utf8');\ntest('load', () => {{\n  \
         expect(m).toBeDefined();\n  expect(extra).toBeDefined();\n}});\n",
    );
    d
}

fn direct_affected(root: &Path, changed: &str) -> Vec<String> {
    let cmd = turborepo_trace::commands::AffectedCmd {
        tests: vec!["jest".to_owned()],
        changed: vec![changed.to_owned()],
        loc: turborepo_trace::commands::GraphLoc {
            root: Some(root.to_path_buf()),
            graph: None,
            members: Default::default(),
            cwd: Some(root.to_path_buf()),
            cache_base: None,
        },
        ..Default::default()
    };
    let mut out = Vec::new();
    turborepo_trace::commands::affected(cmd, &(), &mut out).unwrap();
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn concurrent_selections_keep_their_own_closed_tables() {
    const TEST: &str = "test/load.test.ts";
    for round in 0..4 {
        let closed = closing_repo(false);
        let open = closing_repo(true);
        let (a, b) = (closed.path(), open.path());
        let (got_a, got_b) = std::thread::scope(|s| {
            let ha = s.spawn(|| direct_affected(a, "lib/mods/b.ts"));
            let hb = s.spawn(|| direct_affected(b, "lib/mods/b.ts"));
            (ha.join().unwrap(), hb.join().unwrap())
        });
        assert!(
            got_a.is_empty(),
            "round {round}: the closed table lent a name: {got_a:?}"
        );
        assert_eq!(
            got_b,
            [TEST],
            "round {round}: the open table's name was suppressed: {got_b:?}"
        );
    }
}
