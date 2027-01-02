#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, process::Command};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn package(root: &Path, name: &str, files: &[(&str, &str)]) {
    write(
        root,
        &format!("node_modules/{name}/package.json"),
        &format!(r#"{{"name":"{name}","version":"1.0.0","main":"index.js"}}"#),
    );
    write(
        root,
        &format!("node_modules/{name}/index.js"),
        "module.exports = {};\n",
    );
    for (rel, content) in files {
        write(root, &format!("node_modules/{name}/{rel}"), content);
    }
}

fn affected(root: &Path, framework: &str, changed: &[&str]) -> Vec<String> {
    let mut args = vec!["affected", "--tests", framework];
    for c in changed {
        args.push("--changed");
        args.push(c);
    }
    let o = Command::new(support::harness())
        .args(&args)
        .env("TURBO_TRACE_DEBUG_NAMES", "0")
        .current_dir(root)
        .output()
        .expect("run the harness");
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

#[test]
fn vitest_alias_built_with_new_regexp() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"docs","version":"1.0.0"}"#);
    package(r, "vitest", &[("config.js", "module.exports = {};\n")]);
    write(
        r,
        "vitest.config.ts",
        r#"import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vitest/config';

const projectRoot = fileURLToPath(new URL('.', import.meta.url));

const GENERATED = ['app/routes.mjs', 'lib/valid-paths.mjs'];

const generatedPattern = GENERATED.map((path) =>
  path.replace(/\./g, '\\.'),
).join('|');

const alias = [
  {
    find: new RegExp(`^#/(?!(?:${generatedPattern})$)(.*)$`),
    replacement: `${projectRoot}$1`,
  },
  {
    find: 'server-only',
    replacement: fileURLToPath(
      new URL('./test/stubs/server-only.ts', import.meta.url),
    ),
  },
  {
    find: /^next\/font\/(?:local|google)$/,
    replacement: fileURLToPath(new URL('./test/font-stub.ts', import.meta.url)),
  },
];

export default defineConfig({
  resolve: { alias },
  test: { setupFiles: ['./vitest-setup.ts'] },
});
"#,
    );
    write(r, "vitest-setup.ts", "export {};\n");
    write(r, "test/stubs/server-only.ts", "export {};\n");
    write(r, "test/font-stub.ts", "export default () => ({});\n");
    write(r, "lib/util.ts", "export const util = 1;\n");
    write(r, "lib/other.ts", "export const other = 1;\n");
    write(
        r,
        "lib/fonts.ts",
        "import local from 'next/font/local';\nexport const f = local();\n",
    );
    write(
        r,
        "lib/util.test.ts",
        "import 'server-only';\nimport { util } from '#/lib/util';\ntest('util', () => \
         expect(util).toBe(1));\n",
    );
    write(
        r,
        "lib/fonts.test.ts",
        "import { f } from '#/lib/fonts';\ntest('fonts', () => expect(f).toBeDefined());\n",
    );
    write(
        r,
        "lib/routes.test.ts",
        "import { vi } from 'vitest';\nvi.mock('#/app/routes.mjs', () => ({ routes: [] \
         }));\nimport { routes } from '#/app/routes.mjs';\ntest('routes', () => \
         expect(routes).toEqual([]));\n",
    );
    let all = [
        "lib/fonts.test.ts",
        "lib/routes.test.ts",
        "lib/util.test.ts",
    ];
    assert_eq!(affected(r, "vitest", &["vitest.config.ts"]), all);
    assert_eq!(affected(r, "vitest", &["vitest-setup.ts"]), all);
    assert_eq!(
        affected(r, "vitest", &["lib/util.ts"]),
        ["lib/util.test.ts"]
    );
    assert_eq!(
        affected(r, "vitest", &["lib/fonts.ts"]),
        ["lib/fonts.test.ts"]
    );
    assert_eq!(
        affected(r, "vitest", &["test/stubs/server-only.ts"]),
        ["lib/util.test.ts"]
    );
    assert_eq!(
        affected(r, "vitest", &["test/font-stub.ts"]),
        ["lib/fonts.test.ts"]
    );
    assert!(affected(r, "vitest", &["lib/other.ts"]).is_empty());
    assert!(affected(r, "vitest", &["README.md"]).is_empty());
}

const A_TEST: &str = "import { a } from './a';\ntest('a', () => expect(a).toBe(1));\n";
const B_TEST: &str = "test('b', () => expect(1).toBe(1));\n";

#[test]
fn vitest_alias_target_directory_is_not_a_dependency_of_every_test() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"app","version":"1.0.0"}"#);
    package(r, "vitest", &[("config.js", "module.exports = {};\n")]);
    write(
        r,
        "vitest.config.ts",
        "import path from 'node:path';\nimport { defineConfig } from 'vitest/config';\n\nexport \
         default defineConfig({\n  resolve: { alias: { '@': path.resolve(__dirname, 'src') } \
         },\n});\n",
    );
    write(r, "src/a.ts", "export const a = 1;\n");
    write(r, "src/c.ts", "export const c = 1;\n");
    write(r, "src/a.test.ts", A_TEST);
    write(r, "src/b.test.ts", B_TEST);
    write(
        r,
        "src/c.test.ts",
        "import { c } from '@/c';\ntest('c', () => expect(c).toBe(1));\n",
    );
    assert_eq!(affected(r, "vitest", &["src/a.ts"]), ["src/a.test.ts"]);
    assert_eq!(affected(r, "vitest", &["src/c.ts"]), ["src/c.test.ts"]);
    assert_eq!(affected(r, "vitest", &["src/b.test.ts"]), ["src/b.test.ts"]);
    assert!(affected(r, "vitest", &["README.md"]).is_empty());
    assert_eq!(
        affected(r, "vitest", &["vitest.config.ts"]),
        ["src/a.test.ts", "src/b.test.ts", "src/c.test.ts"]
    );
}

#[test]
fn vitest_config_path_values_of_an_app() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"app","version":"1.0.0"}"#);
    package(r, "vitest", &[("config.js", "module.exports = {};\n")]);
    write(
        r,
        "vitest.config.ts",
        r#"import path from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vitest/config';

const require = createRequire(import.meta.url);

export default defineConfig({
  resolve: {
    alias: {
      '@lib': fileURLToPath(new URL('./lib', import.meta.url)),
    },
  },
  test: {
    setupFiles: ['./test/setup.ts'],
    alias: [
      {
        find: '@acme/client',
        replacement: require.resolve('@acme/client', {
          paths: [path.resolve(__dirname, './packages/content')],
        }),
      },
      {
        find: /^@acme\/content\/(.+)$/,
        replacement: '@acme/content/$1',
        customResolver: (id: string): string => require.resolve(id),
      },
      { find: '@', replacement: path.resolve(__dirname, './src') },
      {
        find: 'next/font/google',
        replacement: path.resolve(__dirname, './test/mocks/font.ts'),
      },
    ],
  },
});
"#,
    );
    write(r, "test/setup.ts", "export {};\n");
    write(
        r,
        "test/mocks/font.ts",
        "export const Inter = () => ({});\n",
    );
    write(
        r,
        "packages/content/package.json",
        r#"{"name":"@acme/content","version":"1.0.0"}"#,
    );
    write(r, "packages/content/posts.ts", "export const posts = [];\n");
    write(r, "lib/util.ts", "export const util = 1;\n");
    write(r, "src/a.ts", "export const a = 1;\n");
    write(
        r,
        "src/fonts.ts",
        "import { Inter } from 'next/font/google';\nexport const inter = Inter();\n",
    );
    write(
        r,
        "src/report.ts",
        "import { readFileSync } from 'node:fs';\nexport const read = (name: string) => \
         readFileSync(name, 'utf8');\n",
    );
    write(r, "src/a.test.ts", A_TEST);
    write(r, "src/b.test.ts", B_TEST);
    write(
        r,
        "src/fonts.test.ts",
        "import { inter } from '@/fonts';\nimport { util } from '@lib/util';\ntest('f', () => \
         expect(inter && util).toBeTruthy());\n",
    );
    write(
        r,
        "src/report.test.ts",
        "import { read } from './report';\ntest('r', () => expect(read).toBeDefined());\n",
    );
    assert_eq!(
        affected(r, "vitest", &["README.md"]),
        ["src/report.test.ts"]
    );
    assert_eq!(
        affected(r, "vitest", &["src/a.ts"]),
        ["src/a.test.ts", "src/report.test.ts"]
    );
    assert_eq!(
        affected(r, "vitest", &["test/mocks/font.ts"]),
        ["src/fonts.test.ts", "src/report.test.ts"]
    );
    assert_eq!(
        affected(r, "vitest", &["lib/util.ts"]),
        ["src/fonts.test.ts", "src/report.test.ts"]
    );
    assert_eq!(
        affected(r, "vitest", &["packages/content/posts.ts"]),
        ["src/report.test.ts"]
    );
    assert_eq!(
        affected(r, "vitest", &["test/setup.ts"]),
        [
            "src/a.test.ts",
            "src/b.test.ts",
            "src/fonts.test.ts",
            "src/report.test.ts"
        ]
    );
}

#[test]
fn vitest_config_paths_with_other_uses_stay_dependencies() {
    for (name, config) in [
        (
            "helper",
            "const SRC = path.resolve(__dirname, 'src');\nconst extra = collect(SRC);\nexport \
             default defineConfig({ resolve: { alias: { '@': SRC } }, define: { extra } });\n",
        ),
        (
            "plugin",
            "export default defineConfig({\n  plugins: [copy({ from: path.resolve(__dirname, \
             'src') })],\n  resolve: { alias: { '@': path.resolve(__dirname, 'src') } },\n});\n",
        ),
        (
            "other field",
            "const SRC = path.resolve(__dirname, 'src');\nexport default defineConfig({ \
             publicDir: SRC, resolve: { alias: { '@': SRC } } });\n",
        ),
        (
            "read",
            "import fs from 'node:fs';\nconst SRC = path.resolve(__dirname, 'src');\nconst names \
             = fs.readdirSync(SRC);\nexport default defineConfig({ resolve: { alias: { '@': SRC } \
             }, define: { names } });\n",
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "package.json", r#"{"name":"app","version":"1.0.0"}"#);
        package(r, "vitest", &[("config.js", "module.exports = {};\n")]);
        package(r, "helpers", &[]);
        write(
            r,
            "vitest.config.ts",
            &format!(
                "import path from 'node:path';\nimport {{ defineConfig }} from \
                 'vitest/config';\nimport {{ collect, copy }} from 'helpers';\n{config}"
            ),
        );
        write(r, "src/a.ts", "export const a = 1;\n");
        write(r, "src/a.test.ts", A_TEST);
        write(r, "src/b.test.ts", B_TEST);
        assert_eq!(
            affected(r, "vitest", &["src/a.ts"]),
            ["src/a.test.ts", "src/b.test.ts"],
            "{name}"
        );
    }
}

#[test]
fn jest_config_path_values_are_not_dependencies_of_every_test() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"svc","version":"1.0.0"}"#);
    write(
        r,
        "jest.config.js",
        "const path = require('path');\n\nmodule.exports = {\n  rootDir: \
         path.resolve(__dirname),\n  roots: [path.join(__dirname, 'src')],\n  modulePaths: \
         [path.resolve(__dirname, 'shared')],\n  moduleNameMapper: {\n    '^@/(.*)$': \
         path.resolve(__dirname, 'src') + '/$1',\n    '^lib/(.*)$': `${path.resolve(__dirname, \
         'lib')}/$1`,\n    '^config$': path.resolve(__dirname, 'mocks/config.js'),\n  },\n};\n",
    );
    write(r, "lib/x.js", "module.exports = 1;\n");
    write(r, "lib/y.js", "module.exports = 2;\n");
    write(r, "mocks/config.js", "module.exports = {};\n");
    write(r, "shared/helper.js", "module.exports = 1;\n");
    write(r, "src/a.js", "module.exports = 1;\n");
    write(r, "src/c.js", "module.exports = require('config');\n");
    write(
        r,
        "src/a.test.js",
        "require('./a');\ntest('a', () => {});\n",
    );
    write(r, "src/b.test.js", "test('b', () => {});\n");
    write(
        r,
        "src/c.test.js",
        "require('@/c');\nrequire('helper');\nrequire('lib/x');\ntest('c', () => {});\n",
    );
    assert_eq!(affected(r, "jest", &["src/a.js"]), ["src/a.test.js"]);
    assert_eq!(affected(r, "jest", &["src/c.js"]), ["src/c.test.js"]);
    assert_eq!(affected(r, "jest", &["mocks/config.js"]), ["src/c.test.js"]);
    assert_eq!(affected(r, "jest", &["lib/x.js"]), ["src/c.test.js"]);
    assert!(affected(r, "jest", &["lib/y.js"]).is_empty());
    let all = ["src/a.test.js", "src/b.test.js", "src/c.test.js"];
    assert_eq!(affected(r, "jest", &["shared/helper.js"]), all);
    assert_eq!(affected(r, "jest", &["jest.config.js"]), all);
}

#[test]
fn vitest_plugins_known_loader_and_unknown() {
    let repo = |plugins: &str, shader: &str| {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "package.json", r#"{"name":"app","version":"1.0.0"}"#);
        package(r, "vitest", &[("config.js", "module.exports = {};\n")]);
        write(
            r,
            "vitest.config.ts",
            &format!(
                "import {{ defineConfig }} from 'vitest/config';\nimport react from \
                 '@vitejs/plugin-react';\nimport wgsl from '@vgpu/wgsl/loader-vite';\nimport \
                 custom from 'vite-plugin-custom';\n\nexport default defineConfig({{\n  plugins: \
                 [{plugins}],\n  test: {{ environment: 'jsdom' }},\n}});\n"
            ),
        );
        write(r, "src/a.ts", "export const a = 1;\n");
        write(r, "src/a.test.ts", A_TEST);
        write(r, "src/b.test.ts", B_TEST);
        write(r, "src/main.wgsl", shader);
        write(r, "src/common.wgsl", "const PI = 3.14;\n");
        write(
            r,
            "src/render.ts",
            "import shader from './main.wgsl';\nexport const source: string = shader;\n",
        );
        write(
            r,
            "src/render.test.ts",
            "import { source } from './render';\ntest('r', () => expect(source).toBeDefined());\n",
        );
        d
    };
    const PLAIN: &str = "struct U { t: f32 }\n";
    const INCLUDES: &str = "#import \"./common.wgsl\"\nstruct U { t: f32 }\n";
    let d = repo("react()", PLAIN);
    let r = d.path();
    assert!(affected(r, "vitest", &["README.md"]).is_empty());
    assert_eq!(affected(r, "vitest", &["src/a.ts"]), ["src/a.test.ts"]);
    let d = repo("react(), wgsl()", PLAIN);
    let r = d.path();
    assert!(affected(r, "vitest", &["README.md"]).is_empty());
    assert_eq!(
        affected(r, "vitest", &["src/main.wgsl"]),
        ["src/render.test.ts"]
    );
    let d = repo("react(), wgsl()", INCLUDES);
    let r = d.path();
    assert_eq!(
        affected(r, "vitest", &["README.md"]),
        ["src/render.test.ts"]
    );
    assert_eq!(
        affected(r, "vitest", &["src/a.ts"]),
        ["src/a.test.ts", "src/render.test.ts"]
    );
    assert_eq!(
        affected(r, "vitest", &["src/common.wgsl"]),
        ["src/render.test.ts"]
    );
    let d = repo("react()", INCLUDES);
    let r = d.path();
    assert_eq!(
        affected(r, "vitest", &["README.md"]),
        ["src/render.test.ts"]
    );
    let d = repo("react(), custom()", PLAIN);
    let r = d.path();
    assert_eq!(
        affected(r, "vitest", &["README.md"]),
        ["src/a.test.ts", "src/b.test.ts", "src/render.test.ts"]
    );
}

#[cfg(unix)]
#[test]
fn jest_mapper_target_through_realpath() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write(
        r,
        "packages/chat/package.json",
        r#"{"name":"chat","version":"1.0.0"}"#,
    );
    write(
        r,
        "packages/chat/jest.config.js",
        r#"const path = require('path');

module.exports = {
  moduleNameMapper: {
    '^@scope/shared$': path.resolve(
      require('fs').realpathSync(
        path.resolve(__dirname, 'node_modules/@scope/x'),
      ),
      '../shared/dist/index.js',
    ),
  },
};
"#,
    );
    let store = "node_modules/.pnpm/@scope+x@1.0.0/node_modules/@scope";
    for (pkg, file) in [("x", "index.js"), ("shared", "dist/index.js")] {
        write(
            r,
            &format!("{store}/{pkg}/package.json"),
            &format!(r#"{{"name":"@scope/{pkg}","version":"1.0.0"}}"#),
        );
        write(r, &format!("{store}/{pkg}/{file}"), "exports.chat = 1;\n");
    }
    std::fs::create_dir_all(r.join("packages/chat/node_modules/@scope")).unwrap();
    turborepo_trace_core::os::symlink(
        r.join(store).join("x"),
        r.join("packages/chat/node_modules/@scope/x"),
    )
    .unwrap();
    write(r, "packages/chat/src/a.js", "module.exports = 1;\n");
    write(
        r,
        "packages/chat/src/a.test.js",
        "require('./a');\ntest('a', () => {});\n",
    );
    write(
        r,
        "packages/chat/src/chat.test.js",
        "require('@scope/shared');\ntest('chat', () => {});\n",
    );
    assert!(affected(r, "jest", &["README.md"]).is_empty());
    assert_eq!(
        affected(r, "jest", &["packages/chat/src/a.js"]),
        ["packages/chat/src/a.test.js"]
    );
    assert_eq!(
        affected(r, "jest", &["packages/chat/jest.config.js"]),
        [
            "packages/chat/src/a.test.js",
            "packages/chat/src/chat.test.js"
        ]
    );
}

#[test]
fn reporter_uncertainty_does_not_make_tests_uncertain() {
    let repo = |config: &str| {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "package.json", r#"{"name":"app","version":"1.0.0"}"#);
        package(r, "vitest", &[("config.js", "module.exports = {};\n")]);
        write(
            r,
            "vitest.config.ts",
            &format!("import {{ defineConfig }} from 'vitest/config';\n{config}"),
        );
        write(
            r,
            "tools/metrics-reporter.ts",
            "import { load } from './store';\nexport default class MetricsReporter {\n  \
             onFinished() {\n    load('out', 'metrics.json');\n  }\n}\n",
        );
        write(
            r,
            "tools/settings.ts",
            "import { load } from './store';\nexport const timeout = Number(load('.', \
             'timeout'));\n",
        );
        write(
            r,
            "tools/store.ts",
            "import { readFileSync } from 'node:fs';\nimport { join } from 'node:path';\nexport \
             const load = (dir: string, name: string) => readFileSync(join(dir, name), 'utf8');\n",
        );
        write(r, "src/a.ts", "export const a = 1;\n");
        write(r, "src/a.test.ts", A_TEST);
        d
    };
    let test = ["src/a.test.ts"];
    for (name, config) in [
        (
            "imported reporter class",
            "import MetricsReporter from './tools/metrics-reporter';\n\nexport default \
             defineConfig({\n  test: { reporters: ['default', new MetricsReporter()] },\n});\n",
        ),
        (
            "reporter path",
            "export default defineConfig({\n  test: { reporters: ['default', \
             './tools/metrics-reporter.ts'] },\n});\n",
        ),
    ] {
        let d = repo(config);
        let r = d.path();
        assert!(affected(r, "vitest", &["README.md"]).is_empty(), "{name}");
        assert_eq!(affected(r, "vitest", &["src/a.ts"]), test, "{name}");
        assert_eq!(
            affected(r, "vitest", &["tools/metrics-reporter.ts"]),
            test,
            "{name}"
        );
        assert_eq!(affected(r, "vitest", &["tools/store.ts"]), test, "{name}");
    }
    let d = repo(
        "import { timeout } from './tools/settings';\n\nexport default defineConfig({ test: { \
         testTimeout: timeout } });\n",
    );
    assert_eq!(affected(d.path(), "vitest", &["README.md"]), test);
    let d = repo(
        "import MetricsReporter from './tools/metrics-reporter';\n\nexport default \
         defineConfig({\n  test: { reporters: [new MetricsReporter()], sequence: { sequencer: \
         MetricsReporter } },\n});\n",
    );
    assert_eq!(affected(d.path(), "vitest", &["README.md"]), test);
}

#[test]
fn jest_exact_test_match_that_finds_nothing() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"site","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    write(r, "src/a.ts", "export const a = 1;\n");
    write(r, "src/a.test.ts", A_TEST);
    write(
        r,
        "playwright/jest.config.ts",
        "import type { Config } from 'jest';\n\nconst unit: Config = {\n  transform: { \
         '^.+\\\\.ts$': '@swc/jest' },\n  testMatch: ['<rootDir>/**/*.test.ts'],\n};\n\nexport \
         default unit;\n",
    );
    write(
        r,
        "playwright/support/locators.ts",
        "export const selectors = { login: '#login' };\n",
    );
    write(
        r,
        "playwright/e2e/login.spec.ts",
        "import { selectors } from '../support/locators';\ntest('login', () => \
         expect(selectors).toBeDefined());\n",
    );
    assert_eq!(affected(r, "jest", &["src/a.ts"]), ["src/a.test.ts"]);
    assert!(affected(r, "jest", &["README.md"]).is_empty());
    assert!(affected(r, "jest", &["playwright/support/locators.ts"]).is_empty());
    assert!(affected(r, "jest", &["playwright/e2e/login.spec.ts"]).is_empty());
    write(
        r,
        "playwright/support/locators.test.ts",
        "import { selectors } from './locators';\ntest('s', () => \
         expect(selectors).toBeDefined());\n",
    );
    assert_eq!(
        affected(r, "jest", &["playwright/support/locators.ts"]),
        ["playwright/support/locators.test.ts"]
    );
}

#[test]
fn jest_test_match_with_plain_groups() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"storage","version":"1.0.0"}"#);
    write(
        r,
        "jest.config.js",
        "module.exports = {\n  testMatch: [\n    '**/__tests__/**/*.(test|spec).[jt]s?(x)',\n    \
         '**/*.(test|spec).[jt]s?(x)',\n    '!**/__tests__/integration/**',\n  ],\n};\n",
    );
    write(r, "src/a.ts", "export const a = 1;\n");
    write(r, "src/a.test.ts", A_TEST);
    write(r, "src/b.spec.ts", B_TEST);
    write(r, "src/__tests__/integration/c.test.ts", A_TEST);
    assert_eq!(affected(r, "jest", &["src/a.ts"]), ["src/a.test.ts"]);
    assert!(affected(r, "jest", &["README.md"]).is_empty());
    assert_eq!(
        affected(r, "jest", &["jest.config.js"]),
        ["src/a.test.ts", "src/b.spec.ts"]
    );
}

#[test]
fn jest_resolver_that_only_changes_conditions() {
    let repo = |resolver: &str| {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "package.json", r#"{"name":"site","version":"1.0.0"}"#);
        write(
            r,
            "jest.config.js",
            "module.exports = { resolver: '<rootDir>/jest.resolver.cjs' };\n",
        );
        write(r, "jest.resolver.cjs", resolver);
        package(r, "esm-only-pkg", &[]);
        write(
            r,
            "packages/shared/package.json",
            r#"{"name":"@site/shared","version":"1.0.0","main":"index.js"}"#,
        );
        write(r, "packages/shared/index.js", "module.exports = 1;\n");
        std::fs::create_dir_all(r.join("node_modules/@site")).unwrap();
        #[cfg(unix)]
        turborepo_trace_core::os::symlink(
            r.join("packages/shared"),
            r.join("node_modules/@site/shared"),
        )
        .unwrap();
        write(r, "src/a.js", "module.exports = require('esm-only-pkg');\n");
        write(
            r,
            "src/a.test.js",
            "require('./a');\ntest('a', () => {});\n",
        );
        write(r, "src/b.test.js", "test('b', () => {});\n");
        write(
            r,
            "src/c.test.js",
            "require('@site/shared');\ntest('c', () => {});\n",
        );
        d
    };
    let conditions = |requests: &str| {
        format!(
            "module.exports = (id, ctx) =>\n  ctx.defaultResolver(id, {{\n    ...ctx,\n    \
             conditions: {requests} ? [...(ctx.conditions ?? []), 'import'] : ctx.conditions,\n  \
             }});\n"
        )
    };
    let all = ["src/a.test.js", "src/b.test.js", "src/c.test.js"];
    let d = repo(&conditions("id === 'esm-only-pkg'"));
    let r = d.path();
    assert!(affected(r, "jest", &["README.md"]).is_empty());
    assert_eq!(affected(r, "jest", &["src/a.js"]), ["src/a.test.js"]);
    assert_eq!(affected(r, "jest", &["jest.resolver.cjs"]), all);
    #[cfg(unix)]
    {
        let d = repo(&conditions(
            "id === 'esm-only-pkg' || id === '@site/shared'",
        ));
        assert_eq!(
            affected(d.path(), "jest", &["README.md"]),
            ["src/c.test.js"]
        );
    }
    let d = repo("module.exports = (request, options) => require('./lookup')(request, options);\n");
    assert_eq!(affected(d.path(), "jest", &["README.md"]), all);
}

#[test]
fn jest_unknown_test_and_explain_agree_without_a_config() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
    );
    write(
        r,
        "packages/math/package.json",
        r#"{"name":"math","version":"1.0.0","scripts":{"test":"jest"},"devDependencies":{"jest":"29.7.0"}}"#,
    );
    write(
        r,
        "packages/math/src/add.js",
        "function add(a, b) {\n  return a + b;\n}\nmodule.exports = { add };\n",
    );
    write(
        r,
        "packages/math/test/add.test.js",
        "const { add } = require('../src/add');\ntest('adds', () => { expect(add(1, 2)).toBe(3); \
         });\n",
    );
    let git = |args: &[&str]| {
        let o = Command::new("git")
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .current_dir(r)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "jest defaults"]);

    let test = "packages/math/test/add.test.js";
    write(
        r,
        "packages/math/src/add.js",
        "function add(a, b) {\n  return b + a;\n}\nmodule.exports = { add };\n",
    );
    let o = Command::new(support::harness())
        .args([
            "affected",
            "--tests",
            "all",
            "--format",
            "selection",
            "--since",
            "HEAD",
        ])
        .current_dir(r)
        .output()
        .expect("run the harness");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let doc: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let math = doc["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "math")
        .unwrap();
    assert!(
        math["unknown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str() == Some(test)),
        "{math}"
    );

    let o = Command::new(support::harness())
        .args([
            "affected",
            "--tests",
            "all",
            "--since",
            "HEAD",
            "--explain",
            test,
        ])
        .current_dir(r)
        .output()
        .expect("run the harness");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(
        text.contains(&format!("affected {test}: an unknown test")),
        "`affected` lists {test}, --explain says:\n{text}"
    );

    git(&["checkout", "--quiet", "--", "."]);
    write(
        r,
        test,
        "const { add } = require('../src/add');\ntest('adds', () => { expect(add(2, 2)).toBe(4); \
         });\n",
    );
    let o = Command::new(support::harness())
        .args([
            "affected",
            "--tests",
            "all",
            "--format",
            "selection",
            "--since",
            "HEAD",
        ])
        .current_dir(r)
        .output()
        .expect("run the harness");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let doc: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let math = doc["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "math")
        .unwrap();
    assert!(
        math["unknown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str() == Some(test)),
        "a changed test file is not selected:\n{math}"
    );
}

#[test]
fn jest_default_test_files_without_a_config_are_listed() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
    );
    write(
        r,
        "packages/math/package.json",
        r#"{"name":"math","version":"1.0.0","scripts":{"test":"jest"},"devDependencies":{"jest":"29.7.0"}}"#,
    );
    write(
        r,
        "packages/math/src/add.js",
        "function add(a, b) {\n  return a + b;\n}\nmodule.exports = { add };\n",
    );
    let shapes = [
        "packages/math/__tests__/sum.js",
        "packages/math/test.js",
        "packages/math/spec.js",
    ];
    for shape in shapes {
        write(
            r,
            shape,
            "const { add } = require('./src/add');\ntest('adds', () => { expect(add(1, \
             2)).toBe(3); });\n",
        );
    }
    let o = Command::new(support::harness())
        .args([
            "affected",
            "--tests",
            "all",
            "--format",
            "selection",
            "--changed",
            "README.md",
        ])
        .current_dir(r)
        .output()
        .expect("run the harness");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let doc: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let math = doc["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "math")
        .unwrap();
    let unknown: Vec<&str> = math["unknown"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for shape in shapes {
        assert!(unknown.contains(&shape), "{shape} not in {unknown:?}");
    }
}

#[test]
fn a_test_file_outside_the_configured_pattern_is_listed() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
    );
    write(
        r,
        "packages/math/package.json",
        r#"{"name":"math","version":"1.0.0","scripts":{"test":"jest"},"devDependencies":{"jest":"29.7.0"}}"#,
    );
    write(
        r,
        "packages/math/jest.config.js",
        "module.exports = { testMatch: ['<rootDir>/test/add.test.js'] };\n",
    );
    write(r, "packages/math/test/add.test.js", A_TEST);
    write(r, "packages/math/test/mul.test.js", B_TEST);
    let mul = "packages/math/test/mul.test.js";
    let o = Command::new(support::harness())
        .args([
            "affected",
            "--tests",
            "all",
            "--format",
            "selection",
            "--changed",
            mul,
        ])
        .current_dir(r)
        .output()
        .expect("run the harness");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let doc: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let math = doc["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "math")
        .unwrap();
    assert!(
        math["unknown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str() == Some(mul)),
        "{math}"
    );
}

#[test]
fn a_runner_started_as_a_node_script_is_no_node_test_run() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
    );
    write(
        r,
        "packages/math/package.json",
        r#"{"name":"math","version":"1.0.0","scripts":{"test":"node ./node_modules/.bin/jest"},"devDependencies":{"jest":"29.7.0"}}"#,
    );
    write(
        r,
        "packages/math/jest.config.js",
        "module.exports = { testMatch: ['<rootDir>/test/**/*.test.js'] };\n",
    );
    let mul = "packages/math/test/mul.test.js";
    write(r, mul, B_TEST);
    let o = Command::new(support::harness())
        .args([
            "affected",
            "--tests",
            "all",
            "--format",
            "selection",
            "--changed",
            mul,
        ])
        .current_dir(r)
        .output()
        .expect("run the harness");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let doc: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let math = doc["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "math")
        .unwrap();
    let selected = math["selected"].as_array().unwrap();
    assert_eq!(selected.len(), 1, "{math}");
    assert_eq!(selected[0]["path"], mul);
    assert_eq!(selected[0]["frameworks"], serde_json::json!(["jest"]));
    assert!(math["tasks"][0]["unmapped"].is_null(), "{math}");
}

#[test]
fn a_file_name_that_starts_outside_ascii_does_not_crash() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    write(r, "src/é.js", "module.exports = { v: 1 };\n");
    write(
        r,
        "test/e.test.js",
        "const p = require('../src/é');\ntest('p', () => { expect(p.v).toBe(1); });\n",
    );
    assert_eq!(affected(r, "jest", &["src/é.js"]), ["test/e.test.js"]);
}

/// `require("../src/q?")` loads `q?.js` in Node's CommonJS loader.
#[cfg(unix)]
#[test]
#[ignore = "known gap: a `?` in a CommonJS specifier is read as a query, so an edit of `q?.js` \
            does not select the test that requires it"]
fn a_file_name_with_a_question_mark_is_followed() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    write(r, "src/q?.js", "module.exports = { v: 1 };\n");
    write(
        r,
        "test/q.test.js",
        "const p = require('../src/q?');\ntest('p', () => { expect(p.v).toBe(1); });\n",
    );
    assert_eq!(affected(r, "jest", &["src/q?.js"]), ["test/q.test.js"]);
}
