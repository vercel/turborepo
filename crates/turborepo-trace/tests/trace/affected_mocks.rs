#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, process::Command};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn run(root: &Path, args: &[&str], env: &[(&str, &str)]) -> String {
    let o = Command::new(support::harness())
        .args(args)
        .envs(env.iter().copied())
        .current_dir(root)
        .output()
        .expect("run the harness");
    assert!(
        o.status.success(),
        "harness {args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}

const JEST: &str = "module.exports = { testMatch: ['**/test/**/*.test.ts'] };\n";
const VITEST: &str = "export default { test: { include: ['test/**/*.test.ts'] } };\n";

fn repo(config: (&str, &str), test: &str, extra: &[(&str, &str)]) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, ".gitignore", ".turbo/trace/\n");
    write(r, config.0, config.1);
    write(r, "src/deep.ts", "export const d = 1;\n");
    write(
        r,
        "src/m.ts",
        "import { d } from './deep';\nexport const v = d;\n",
    );
    write(
        r,
        "src/user.ts",
        "import { v } from './m';\nexport const use = () => v;\n",
    );
    write(
        r,
        "test/a.test.ts",
        &format!("import {{ use }} from '../src/user';\n{test}\ntest('a', () => {{ use(); }});\n"),
    );
    for (p, text) in extra {
        write(r, p, text);
    }
    d
}

fn selected(root: &Path, runner: &str, changed: &str, env: &[(&str, &str)]) -> Vec<String> {
    run(
        root,
        &["affected", "--tests", runner, "--changed", changed],
        env,
    )
    .lines()
    .map(str::to_owned)
    .collect()
}

const FACTORY: &str = "jest.mock('../src/m', () => ({ v: 2 }));";
const TEST: &str = "test/a.test.ts";

#[test]
fn a_replaced_module_does_not_select_the_test() {
    let d = repo(("jest.config.js", JEST), FACTORY, &[]);
    let r = d.path();
    for changed in ["src/m.ts", "src/deep.ts"] {
        assert!(selected(r, "jest", changed, &[]).is_empty(), "{changed}");
        assert_eq!(
            selected(r, "jest", changed, &[("TURBO_TRACE_DEBUG_MOCKS", "0")]),
            [TEST],
            "{changed}"
        );
    }
    for changed in ["src/user.ts", TEST] {
        assert_eq!(selected(r, "jest", changed, &[]), [TEST], "{changed}");
    }
    let why = run(
        r,
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            "src/deep.ts",
            "--explain",
            TEST,
        ],
        &[],
    );
    assert!(
        why.contains(
            "not selected through src/m.ts: replaced by the mock at test/a.test.ts:2 (loaded by \
             src/user.ts)"
        ),
        "{why}"
    );
    let json = run(
        r,
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            "src/deep.ts",
            "--format",
            "json",
        ],
        &[],
    );
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        v["pruning"]["mock_skipped"][0]["module"], "src/m.ts",
        "{json}"
    );
    assert_eq!(v["pruning"]["mock_skipped"][0]["mock"], "test/a.test.ts:2");
}

#[test]
fn what_loads_the_real_module_keeps_the_test_selected() {
    for undo in [
        "jest.mock('../src/m', () => ({ ...jest.requireActual('../src/m'), w: 1 }));",
        "jest.mock('../src/m', () => { const real = jest.requireActual<typeof \
         import('../src/m')>('../src/m'); return real; });",
        "jest.mock('../src/m');",
        "jest.doMock('../src/m', () => ({ v: 2 }));",
        "beforeAll(() => { jest.mock('../src/m', () => ({ v: 2 })); });",
        "if (process.env.X) { jest.mock('../src/m', () => ({ v: 2 })); }",
        "jest.mock('../src/m', factory);",
        "jest.mock('../src/m', () => ({ v: 2 }));\njest.unmock('../src/m');",
        "jest.mock('../src/m', () => ({ v: 2 }));\nafterAll(() => jest.dontMock('../src/m'));",
        "jest.mock('../src/m', () => ({ v: 2 }));\nconst real = jest.requireActual('../src/m');",
        "jest.mock('../src/m', () => ({ v: 2 }));\njest.doMock('../src/m');",
        "jest.mock('../src/m', () => ({ v: 2 }));\njest.unmock(name);",
        "jest.mock('../src/m', () => ({ v: 2 }));\nconst { requireActual } = jest;",
        "jest.mock('../src/m', () => ({ v: 2 }));\njest.enableAutomock();",
    ] {
        let d = repo(("jest.config.js", JEST), undo, &[]);
        assert_eq!(
            selected(d.path(), "jest", "src/deep.ts", &[]),
            [TEST],
            "{undo}"
        );
    }
    for keep in [
        "jest.mock('../src/m', () => ({ v: 2 }));\nbeforeEach(() => jest.resetModules());",
        "jest.mock('../src/m', () => ({ v: 2 }));\njest.isolateModules(() => { \
         require('../src/user'); });",
        "jest.mock('../src/m', () => ({ v: 2 }));\nbeforeEach(() => { jest.doMock('../src/m', () \
         => ({ v: 3 })); });",
        "const mockV = 2;\njest.mock('../src/m', () => ({ get v() { return mockV; } }));",
        "jest.mock('../src/m', () => ({ v: 2 }), { virtual: true });",
    ] {
        let d = repo(("jest.config.js", JEST), keep, &[]);
        assert!(
            selected(d.path(), "jest", "src/deep.ts", &[]).is_empty(),
            "{keep}"
        );
    }
}

#[test]
fn another_way_to_the_change_keeps_the_test_selected() {
    let d = repo(
        ("jest.config.js", JEST),
        "import { o } from '../src/other';\njest.mock('../src/m', () => ({ v: 2 }));",
        &[(
            "src/other.ts",
            "import { d } from './deep';\nexport const o = d;\n",
        )],
    );
    assert_eq!(selected(d.path(), "jest", "src/deep.ts", &[]), [TEST]);
    assert!(selected(d.path(), "jest", "src/m.ts", &[]).is_empty());
    for helper in [
        "export const real = () => jest.requireActual('./m');\n",
        "export const undo = (name: string) => jest.unmock(name);\n",
    ] {
        let d = repo(
            ("jest.config.js", JEST),
            "import '../src/helper';\njest.mock('../src/m', () => ({ v: 2 }));",
            &[("src/helper.ts", helper)],
        );
        assert_eq!(
            selected(d.path(), "jest", "src/deep.ts", &[]),
            [TEST],
            "{helper}"
        );
    }
    let d = repo(
        ("jest.config.js", JEST),
        "jest.mock('../src/m', () => require('../src/fake'));",
        &[("src/fake.ts", "export const v = 3;\n")],
    );
    assert_eq!(selected(d.path(), "jest", "src/fake.ts", &[]), [TEST]);
    assert!(selected(d.path(), "jest", "src/deep.ts", &[]).is_empty());
}

#[test]
fn a_module_that_one_of_two_projects_mocks_is_still_loaded() {
    let setup = [(
        "test/setup.ts",
        "jest.mock('../src/m', () => ({ v: 2 }));\n",
    )];
    let project = |name: &str, setup: bool| {
        format!(
            "{{ displayName: '{name}', testMatch: ['**/test/**/*.test.ts']{} }}",
            if setup {
                ", setupFiles: ['<rootDir>/test/setup.ts']"
            } else {
                ""
            }
        )
    };
    let config = |b_mocks: bool| {
        format!(
            "module.exports = {{ projects: [{}, {}] }};\n",
            project("a", true),
            project("b", b_mocks)
        )
    };
    let d = repo(("jest.config.js", &config(false)), "", &setup);
    assert_eq!(selected(d.path(), "jest", "src/deep.ts", &[]), [TEST]);
    let d = repo(("jest.config.js", &config(true)), "", &setup);
    assert!(selected(d.path(), "jest", "src/deep.ts", &[]).is_empty());
    let d = repo(("jest.config.js", &config(false)), "", &setup);
    assert!(
        selected(
            d.path(),
            "jest",
            "src/deep.ts",
            &[("TURBO_TRACE_DEBUG_FW_PROJECTS", "first")]
        )
        .is_empty()
    );
}

#[test]
fn manual_mocks_and_setup_files() {
    let d = repo(
        ("jest.config.js", JEST),
        "jest.mock('../src/m');",
        &[("src/__mocks__/m.ts", "export const v = 5;\n")],
    );
    assert!(selected(d.path(), "jest", "src/deep.ts", &[]).is_empty());
    assert_eq!(
        selected(d.path(), "jest", "src/__mocks__/m.ts", &[]),
        [TEST]
    );
    let setup = "module.exports = { testMatch: ['**/test/**/*.test.ts'], setupFiles: \
                 ['<rootDir>/test/setup.ts'] };\n";
    let d = repo(
        ("jest.config.js", setup),
        "",
        &[(
            "test/setup.ts",
            "jest.mock('../src/m', () => ({ v: 2 }));\n",
        )],
    );
    assert!(selected(d.path(), "jest", "src/deep.ts", &[]).is_empty());
    let why = run(
        d.path(),
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            "src/deep.ts",
            "--explain",
            TEST,
        ],
        &[],
    );
    assert!(
        why.contains("replaced by the mock at test/setup.ts:1"),
        "{why}"
    );
    for import in ["import '../src/m';", "import '../src/user';"] {
        let d = repo(
            ("jest.config.js", setup),
            FACTORY,
            &[("test/setup.ts", &format!("{import}\n"))],
        );
        assert_eq!(
            selected(d.path(), "jest", "src/deep.ts", &[]),
            [TEST],
            "{import}"
        );
    }
}

#[test]
fn a_helpers_manual_mock_counts_for_tests_that_request_its_module() {
    let files = |helper: &'static str| -> Vec<(&'static str, &'static str)> {
        vec![
            ("src/helper.ts", helper),
            ("src/n.ts", "export const n = 1;\n"),
            ("src/o.ts", "export const o = 1;\n"),
            (
                "src/__mocks__/n.ts",
                "import { md } from '../mockdep';\nexport const n = md;\n",
            ),
            ("src/mockdep.ts", "export const md = 2;\n"),
            (
                "test/b.test.ts",
                "import '../src/helper';\nimport { n } from '../src/n';\ntest('b', () => { n; \
                 });\n",
            ),
            (
                "test/c.test.ts",
                "import { n } from '../src/n';\ntest('c', () => { n; });\n",
            ),
        ]
    };
    const B: &str = "test/b.test.ts";
    const C: &str = "test/c.test.ts";
    let d = repo(
        ("jest.config.js", JEST),
        "import '../src/helper';",
        &files("jest.mock('./n');\nexport const h = 1;\n"),
    );
    let r = d.path();
    for changed in ["src/mockdep.ts", "src/__mocks__/n.ts"] {
        assert_eq!(selected(r, "jest", changed, &[]), [B], "{changed}");
        assert_eq!(
            selected(r, "jest", changed, &[("TURBO_TRACE_DEBUG_MOCKS", "0")]),
            [B, C],
            "{changed}"
        );
    }
    assert_eq!(selected(r, "jest", "src/helper.ts", &[]), [TEST, B]);
    assert_eq!(selected(r, "jest", "src/n.ts", &[]), [B, C]);
    let why = run(
        r,
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            "src/mockdep.ts",
            "--explain",
            C,
        ],
        &[],
    );
    assert!(
        why.contains(
            "not selected through src/__mocks__/n.ts: the mock of src/n.ts for tests that load \
             src/helper.ts, which the test does not"
        ),
        "{why}"
    );
    let json = run(
        r,
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            "src/mockdep.ts",
            "--format",
            "json",
        ],
        &[],
    );
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    let u = &v["pruning"]["mock_unregistered"][0];
    assert_eq!(u["entry"], C, "{json}");
    assert_eq!(u["mock"], "src/__mocks__/n.ts");
    assert_eq!(u["module"], "src/n.ts");
    assert_eq!(u["registered_by"], "src/helper.ts");
    let d = repo(
        ("jest.config.js", JEST),
        "import '../src/helper';",
        &files("jest.mock('./n');\nimport { n } from './n';\nexport const h = n;\n"),
    );
    assert_eq!(selected(d.path(), "jest", "src/mockdep.ts", &[]), [TEST, B]);
    let d = repo(
        ("jest.config.js", JEST),
        "import '../src/helper';",
        &files("jest.mock('./o');\nexport const h = 1;\n"),
    );
    for env in [&[][..], &[("TURBO_TRACE_DEBUG_MOCKS", "0")][..]] {
        assert!(selected(d.path(), "jest", "src/o.ts", env).is_empty());
    }
    let d = repo(
        ("jest.config.js", JEST),
        "import '../src/helper';",
        &files("export const real = () => jest.requireActual('./o');\n"),
    );
    assert_eq!(selected(d.path(), "jest", "src/o.ts", &[]), [TEST, B]);
}

#[test]
fn names_reach_a_helpers_manual_mock_through_its_module() {
    const B: &str = "test/b.test.ts";
    const C: &str = "test/c.test.ts";
    let d = repo(
        ("jest.config.js", JEST),
        "import '../src/helper';",
        &[
            ("src/helper.ts", "jest.mock('./n');\nexport const h = 1;\n"),
            ("src/n.ts", "export const n = () => '';\n"),
            (
                "src/__mocks__/n.ts",
                "import * as fs from 'fs';\nexport const n = (base: string) => \
                 fs.readFileSync(base + '/seeds/' + 'a.json', 'utf8');\n",
            ),
            ("seeds/a.json", "{}\n"),
            (
                B,
                "import '../src/helper';\nimport { n } from '../src/n';\ntest('b', () => { n; \
                 });\n",
            ),
            (
                C,
                "import { n } from '../src/n';\ntest('c', () => { n; });\n",
            ),
        ],
    );
    let r = d.path();
    assert_eq!(selected(r, "jest", "seeds/a.json", &[]), [B, C]);
    assert_eq!(
        selected(
            r,
            "jest",
            "seeds/a.json",
            &[("TURBO_TRACE_DEBUG_NAMES", "0")]
        ),
        [B, C]
    );
    assert_eq!(selected(r, "jest", "src/__mocks__/n.ts", &[]), [B]);
}

#[test]
fn project_conditions() {
    let with = |extra: &str| {
        format!("module.exports = {{ testMatch: ['**/test/**/*.test.ts'], {extra} }};\n")
    };
    for extra in [
        "transform: { '\\\\.tsx?$': '<rootDir>/transform.js' }",
        "transform: { '\\\\.tsx?$': 'esbuild-jest' }",
        "automock: true",
        "automock: process.env.AUTOMOCK === '1'",
        "runner: 'jest-runner-other'",
        "extensionsToTreatAsEsm: ['.ts']",
        "resolver: '<rootDir>/resolver.js'",
    ] {
        let d = repo(
            ("jest.config.js", &with(extra)),
            FACTORY,
            &[
                (
                    "transform.js",
                    "module.exports = { process: (src) => ({ code: src }) };\n",
                ),
                (
                    "resolver.js",
                    "module.exports = (request, options) => options.basedir + '/' + request;\n",
                ),
            ],
        );
        assert_eq!(
            selected(d.path(), "jest", "src/deep.ts", &[]),
            [TEST],
            "{extra}"
        );
    }
    for extra in [
        "transform: { '\\\\.tsx?$': '@swc/jest' }",
        "transform: { '^.+\\\\.(t|j)sx?$': ['babel-jest', { presets: [] }] }",
        "transform: { '\\\\.tsx?$': ['ts-jest', { isolatedModules: true }] }",
        "runner: 'jest-runner'",
    ] {
        let d = repo(("jest.config.js", &with(extra)), FACTORY, &[]);
        assert!(
            selected(d.path(), "jest", "src/deep.ts", &[]).is_empty(),
            "{extra}"
        );
    }
    let d = repo(
        (
            "jest.config.js",
            &with("transform: { '\\\\.tsx?$': 'ts-jest' }"),
        ),
        FACTORY,
        &[],
    );
    assert_eq!(selected(d.path(), "jest", "src/deep.ts", &[]), [TEST]);
}

#[test]
fn vitest() {
    let mock = "import { vi } from 'vitest';\nvi.mock('../src/m', () => ({ v: 2 }));";
    let d = repo(("vitest.config.ts", VITEST), mock, &[]);
    assert!(selected(d.path(), "vitest", "src/deep.ts", &[]).is_empty());
    for partial in [
        "import { vi } from 'vitest';\nvi.mock('../src/m', async (importOriginal) => ({ ...(await \
         importOriginal()) }));",
        "import { vi } from 'vitest';\nvi.mock('../src/m', { spy: true });",
        "import { vi } from 'vitest';\nvi.mock('../src/m', () => ({ v: 2 }));\nconst real = await \
         vi.importActual('../src/m');",
    ] {
        let d = repo(("vitest.config.ts", VITEST), partial, &[]);
        assert_eq!(
            selected(d.path(), "vitest", "src/deep.ts", &[]),
            [TEST],
            "{partial}"
        );
    }
    let shared = "export default { test: { include: ['test/**/*.test.ts'], isolate: false } };\n";
    let d = repo(("vitest.config.ts", shared), mock, &[]);
    assert_eq!(selected(d.path(), "vitest", "src/deep.ts", &[]), [TEST]);
    let d = repo(
        ("vitest.config.ts", VITEST),
        "import { vi } from 'vitest';\nvi.mock('../src/n.cjs', () => ({ v: 2 }));",
        &[
            ("src/n.cjs", "module.exports = { v: 1 };\n"),
            (
                "src/user.ts",
                "import { createRequire } from 'node:module';\nconst require = \
                 createRequire(import.meta.url);\nconst n = require('./n.cjs');\nexport const use \
                 = () => n.v;\n",
            ),
        ],
    );
    assert_eq!(selected(d.path(), "vitest", "src/n.cjs", &[]), [TEST]);
}

#[test]
fn mock_calls_edited_between_queries() {
    let both = |r: &Path, changed: &str| -> Vec<String> {
        let kept = selected(r, "jest", changed, &[]);
        let fresh = tempfile::tempdir().unwrap();
        let scratch = run(
            r,
            &[
                "affected",
                "--tests",
                "jest",
                "--changed",
                changed,
                "--graph",
                fresh.path().to_str().unwrap(),
            ],
            &[],
        );
        let scratch: Vec<String> = scratch.lines().map(str::to_owned).collect();
        assert_eq!(kept, scratch, "{changed}: refreshed against from scratch");
        kept
    };
    let why = |r: &Path, changed: &str, entry: &str| {
        run(
            r,
            &[
                "affected",
                "--tests",
                "jest",
                "--changed",
                changed,
                "--explain",
                entry,
            ],
            &[],
        )
    };
    let test = |mock: &str, tail: &str| {
        format!(
            "import {{ use }} from '../src/user';\n{mock}\ntest('a', () => {{ use(); }});\n{tail}"
        )
    };

    let d = repo(("jest.config.js", JEST), "", &[]);
    let r = d.path();
    assert_eq!(both(r, "src/deep.ts"), [TEST]);
    write(r, TEST, &test(FACTORY, ""));
    assert!(both(r, "src/deep.ts").is_empty());
    assert!(
        why(r, "src/deep.ts", TEST).contains("replaced by the mock at test/a.test.ts:2"),
        "added"
    );
    let moved = format!("// one\n// two\n{FACTORY}");
    write(r, TEST, &test(&moved, ""));
    assert!(both(r, "src/deep.ts").is_empty());
    assert!(
        why(r, "src/deep.ts", TEST).contains("replaced by the mock at test/a.test.ts:4"),
        "moved"
    );
    write(r, TEST, &test(&moved, "test('b', () => {});\n"));
    assert!(both(r, "src/deep.ts").is_empty());
    write(
        r,
        TEST,
        &test(
            &format!("{moved}\nconst real = jest.requireActual('../src/m');"),
            "",
        ),
    );
    assert_eq!(both(r, "src/deep.ts"), [TEST]);
    write(r, TEST, &test("", ""));
    assert_eq!(both(r, "src/deep.ts"), [TEST]);

    const B: &str = "test/b.test.ts";
    const C: &str = "test/c.test.ts";
    const C_TEXT: &str = "import { n } from '../src/n';\ntest('c', () => { n; });\n";
    let d = repo(
        ("jest.config.js", JEST),
        "import '../src/helper';",
        &[
            ("src/helper.ts", "export const h = 1;\n"),
            ("src/n.ts", "export const n = 1;\n"),
            (
                "src/__mocks__/n.ts",
                "import { md } from '../mockdep';\nexport const n = md;\n",
            ),
            ("src/mockdep.ts", "export const md = 2;\n"),
            (
                B,
                "import '../src/helper';\nimport { n } from '../src/n';\ntest('b', () => { n; \
                 });\n",
            ),
            (C, C_TEXT),
        ],
    );
    let r = d.path();
    assert!(both(r, "src/mockdep.ts").is_empty());
    write(
        r,
        "src/helper.ts",
        "jest.mock('./n');\nexport const h = 1;\n",
    );
    assert_eq!(both(r, "src/mockdep.ts"), [B]);
    write(
        r,
        "src/helper.ts",
        "export const h = 1;\n\njest.mock('./n');\n",
    );
    assert_eq!(both(r, "src/mockdep.ts"), [B]);
    assert_eq!(both(r, "src/helper.ts"), [TEST, B]);
    assert!(
        why(r, "src/mockdep.ts", C).contains(
            "not selected through src/__mocks__/n.ts: the mock of src/n.ts for tests that load \
             src/helper.ts, which the test does not"
        ),
        "moved in the helper"
    );
    write(r, C, &format!("jest.mock('../src/n');\n{C_TEXT}"));
    assert_eq!(both(r, "src/mockdep.ts"), [B, C]);
    write(r, "src/helper.ts", "export const h = 1;\n");
    assert_eq!(both(r, "src/mockdep.ts"), [C]);
    write(r, C, C_TEXT);
    assert!(both(r, "src/mockdep.ts").is_empty());
}

#[test]
fn the_module_mapper_of_a_manifest_config_selects() {
    let fake = [("src/fake.ts", "export const d = 2;\n")];
    let file = r#"module.exports = { testMatch: ['**/test/**/*.test.ts'], moduleNameMapper: { '^\\./deep$': '<rootDir>/src/fake.ts' } };"#;
    let d = repo(("jest.config.js", file), "", &fake);
    assert_eq!(
        selected(d.path(), "jest", "src/fake.ts", &[]),
        [TEST],
        "a config file"
    );
    let manifest = r#"{"name":"r","version":"1.0.0","jest":{"testMatch":["**/test/**/*.test.ts"],"moduleNameMapper":{"^\\./deep$":"<rootDir>/src/fake.ts"}}}"#;
    let d = repo(("package.json", manifest), "", &fake);
    assert_eq!(
        selected(d.path(), "jest", "src/user.ts", &[]),
        [TEST],
        "the test is known"
    );
    assert_eq!(
        selected(d.path(), "jest", "src/fake.ts", &[]),
        [TEST],
        "the jest key of the manifest"
    );
}

#[test]
fn a_manifest_config_gives_what_a_config_file_gives() {
    let haste = [
        (
            "src/m.ts",
            "import p from 'pkg';\nimport { d } from './deep';\nexport const v = [p, d];\n",
        ),
        ("__mocks__/pkg.js", "module.exports = 1;\n"),
    ];
    let file = "module.exports = { testMatch: ['**/test/**/*.test.ts'] };";
    let d = repo(("jest.config.js", file), "", &haste);
    assert_eq!(
        selected(d.path(), "jest", "__mocks__/pkg.js", &[]),
        [TEST],
        "a config file's haste mock"
    );
    let manifest =
        r#"{"name":"r","version":"1.0.0","jest":{"testMatch":["**/test/**/*.test.ts"]}}"#;
    let d = repo(("package.json", manifest), "", &haste);
    assert_eq!(
        selected(d.path(), "jest", "__mocks__/pkg.js", &[]),
        [TEST],
        "the haste mock of a manifest's config"
    );
    let below = [
        (
            "src/package.json",
            r#"{"jest":{"moduleNameMapper":{"^\\./deep$":"<rootDir>/fake.ts"}}}"#,
        ),
        ("src/fake.ts", "export const d = 2;\n"),
    ];
    let d = repo(("jest.config.js", file), "", &below);
    assert_eq!(
        selected(d.path(), "jest", "src/fake.ts", &[]),
        [TEST],
        "the mapper of a manifest below the root"
    );
    let plain = [
        ("src/package.json", r#"{"private":true}"#),
        ("src/fake.ts", "export const d = 2;\n"),
    ];
    let d = repo(("jest.config.js", file), "", &plain);
    assert!(
        selected(d.path(), "jest", "src/fake.ts", &[]).is_empty(),
        "no key, no mapper"
    );
}

fn setup_link_configs() -> [(&'static str, (&'static str, &'static str)); 4] {
    [
        (
            "jest",
            (
                "jest.config.js",
                "module.exports = { testMatch: ['**/test/**/*.test.ts'], setupFiles: \
                 ['<rootDir>/setup.js'] };\n",
            ),
        ),
        (
            "jest",
            (
                "jest.config.js",
                "module.exports = { testMatch: ['**/test/**/*.test.ts'], setupFilesAfterEnv: \
                 ['<rootDir>/setup.js'] };\n",
            ),
        ),
        (
            "jest",
            (
                "jest.config.js",
                "module.exports = { testMatch: ['**/test/**/*.test.ts'], testEnvironment: \
                 '<rootDir>/setup.js' };\n",
            ),
        ),
        (
            "vitest",
            (
                "vitest.config.ts",
                "export default { test: { include: ['test/**/*.test.ts'], setupFiles: \
                 ['./setup.js'] } };\n",
            ),
        ),
    ]
}

#[test]
fn a_setup_file_that_links_to_nothing_selects_when_its_target_appears() {
    let git = |r: &Path, args: &[&str]| {
        let o = Command::new("git")
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(r)
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}");
    };
    let mut failures = Vec::new();
    for (runner, config) in setup_link_configs() {
        let d = repo(config, "", &[]);
        let r = d.path();
        std::fs::create_dir_all(r.join("lib")).unwrap();
        turborepo_trace_core::os::symlink("lib/real.js", r.join("setup.js")).unwrap();
        git(r, &["init", "-q"]);
        git(r, &["add", "-A"]);
        git(r, &["commit", "-qm", "base"]);
        write(r, "lib/real.js", "globalThis.s = 1;\n");
        for strict in [false, true] {
            let mut args = vec!["affected", "--tests", runner, "--since", "HEAD"];
            if strict {
                args.push("--strict");
            }
            let out = run(r, &args, &[]);
            if !out.lines().any(|l| l == TEST) {
                failures.push(format!("{runner} {} strict={strict}", config.1.trim()));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn a_setup_file_that_is_a_link_selects_through_what_it_leads_to() {
    let link = |r: &Path, at: &str| {
        let p = r.join(at);
        let _ = std::fs::remove_file(&p);
        turborepo_trace_core::os::symlink("lib/real.js", p).unwrap();
    };
    let real = [("lib/real.js", "globalThis.s = 1;\n")];
    let mut failures = Vec::new();
    for (runner, config) in setup_link_configs() {
        let d = repo(config, "", &real);
        link(d.path(), "setup.js");
        if selected(d.path(), runner, "setup.js", &[]) != [TEST] {
            failures.push(format!("{runner} {}: the link itself", config.1.trim()));
        }
        if selected(d.path(), runner, "lib/real.js", &[]) != [TEST] {
            failures.push(format!("{runner} {}: what it leads to", config.1.trim()));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn a_setup_file_that_links_into_a_package_selects_by_the_link() {
    let package = [
        (
            "node_modules/env/package.json",
            r#"{"name":"env","version":"1.0.0"}"#,
        ),
        ("node_modules/env/index.js", "globalThis.s = 1;\n"),
    ];
    let mut failures = Vec::new();
    for (runner, config) in setup_link_configs() {
        let d = repo(config, "", &package);
        turborepo_trace_core::os::symlink("node_modules/env/index.js", d.path().join("setup.js"))
            .unwrap();
        if selected(d.path(), runner, "setup.js", &[]) != [TEST] {
            failures.push(format!("{runner} {}", config.1.trim()));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
