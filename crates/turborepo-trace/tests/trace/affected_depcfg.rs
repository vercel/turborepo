#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::Path,
    process::{Command, Output},
};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn run_env(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut c = Command::new(support::harness());
    c.args(args).current_dir(root);
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().expect("run the harness")
}

fn git(root: &Path, args: &[&str]) {
    let o = Command::new("git")
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

const SITE: &str = "apps/site";
const JESTAPP: &str = "apps/jestapp";
const VITEAPP: &str = "apps/viteapp";

const SITE_DEPS: &[&str] = &[
    "@acme/other",
    "@acme/shared-ui",
    "date-lib",
    "icons-lib",
    "loader-pkg",
    "lodash-lib",
    "native-lib",
    "next",
    "plugin-pkg",
    "prod-lib",
    "swc-plugin-x",
    "unimported-lib",
];
const JESTAPP_DEPS: &[&str] = &["custom-env", "esm-lib", "mapped-lib"];
const VITEAPP_DEPS: &[&str] = &["deduped-lib", "inlined-lib", "vitest-env-pkg"];

fn manifest(name: &str, deps: &[(&str, String)]) -> String {
    let list: Vec<String> = deps
        .iter()
        .map(|(n, v)| format!("\"{n}\": \"{v}\""))
        .collect();
    format!(
        "{{\n  \"name\": \"{name}\",\n  \"version\": \"1.0.0\",\n  \"dependencies\": {{ {} \
         }}\n}}\n",
        list.join(", ")
    )
}

fn lock(importers: &[(&str, Vec<(&str, String)>)]) -> String {
    let key = |n: &str, v: &str| {
        if n.starts_with('@') {
            format!("'{n}@{v}'")
        } else {
            format!("{n}@{v}")
        }
    };
    let mut s = String::from(
        "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: false\n  \
         excludeLinksFromLockfile: false\n\nimporters:\n\n  .: {}\n",
    );
    for (dir, deps) in importers {
        s.push_str(&format!("\n  {dir}:\n    dependencies:\n"));
        for (n, v) in deps {
            let k = if n.starts_with('@') {
                format!("'{n}'")
            } else {
                (*n).to_owned()
            };
            s.push_str(&format!(
                "      {k}:\n        specifier: {v}\n        version: {v}\n"
            ));
        }
    }
    s.push_str("\npackages:\n");
    for (_, deps) in importers {
        for (n, v) in deps {
            s.push_str(&format!(
                "\n  {}:\n    resolution: {{integrity: sha512-{}-{v}==}}\n",
                key(n, v),
                n.replace(['@', '/'], "")
            ));
        }
    }
    s.push_str("\nsnapshots:\n");
    for (_, deps) in importers {
        for (n, v) in deps {
            s.push_str(&format!("\n  {}: {{}}\n", key(n, v)));
        }
    }
    s
}

fn set(r: &Path, bumped: &str) {
    let deps = |names: &[&'static str]| -> Vec<(&'static str, String)> {
        names
            .iter()
            .map(|n| {
                let v = if *n == bumped { "1.1.0" } else { "1.0.0" };
                (*n, v.to_owned())
            })
            .collect()
    };
    let (site, jestapp, viteapp) = (deps(SITE_DEPS), deps(JESTAPP_DEPS), deps(VITEAPP_DEPS));
    write(r, "apps/site/package.json", &manifest("site", &site));
    write(
        r,
        "apps/jestapp/package.json",
        &manifest("jestapp", &jestapp),
    );
    write(
        r,
        "apps/viteapp/package.json",
        &manifest("viteapp", &viteapp),
    );
    write(
        r,
        "pnpm-lock.yaml",
        &lock(&[(SITE, site), (JESTAPP, jestapp), (VITEAPP, viteapp)]),
    );
}

const NEXT_JEST_CONFIG: &str =
    "import type { Config } from 'jest';\nimport nextJest from 'next/jest';\n\nconst own: Config \
     = {\n  testMatch: ['**/*.test.{ts,tsx}'],\n  testEnvironment: 'node',\n};\n\nexport default \
     async (): Promise<Config> => {\n  const wrapped = (await nextJest({ dir: __dirname \
     })(own)()) as Config;\n  return wrapped;\n};\n";

const NEXT_CONFIG: &str = r#"import path from 'node:path';
import { withPlugin } from 'plugin-pkg/next';
import { withOther } from '@acme/other';

const isLocal = process.env.NODE_ENV !== 'production';

const nextConfig = {
  reactStrictMode: true,
  transpilePackages:
    // compiled from source
    [
      '@acme/ui',
      '@acme/shared-ui',
      'unimported-lib',
    ]
      .concat(
        isLocal
          ? []
          : // release builds only
            ['prod-lib'],
      ),
  serverExternalPackages: ['native-lib'],
  experimental: {
    optimizePackageImports: ['icons-lib'],
    swcPlugins: [['swc-plugin-x', { mode: 'a' }]],
  },
  modularizeImports: {
    'lodash-lib': { transform: 'lodash-lib/{{member}}' },
  },
  images: { loaderFile: 'loader-pkg/next' },
  async rewrites() {
    return [{ source: '/a', destination: '/b' }];
  },
};
Object.assign(nextConfig.experimental, { optimizePackageImports: ['date-lib'] });

let config = withOther(withPlugin(nextConfig));

export default config;
"#;

const FLOW: &str = "apps/site/src/flow.test.ts";
const ICONS: &str = "apps/site/src/icons.test.ts";
const NATIVE: &str = "apps/site/src/native.test.ts";
const LODASH: &str = "apps/site/src/lodash.test.ts";
const DATE: &str = "apps/site/src/date.test.ts";
const PLAIN: &str = "apps/site/src/plain.test.ts";
const PROD: &str = "apps/site/src/prod.test.ts";
const SITE_TESTS: [&str; 7] = [DATE, FLOW, ICONS, LODASH, NATIVE, PLAIN, PROD];

const J_ESM: &str = "apps/jestapp/src/esm.test.js";
const J_PLAIN: &str = "apps/jestapp/src/plain.test.js";
const V_INLINED: &str = "apps/viteapp/src/inlined.test.ts";
const V_PLAIN: &str = "apps/viteapp/src/plain.test.ts";

fn importer(r: &Path, dir: &str, stem: &str, ext: &str, package: Option<&str>) {
    let (module, test) = match (package, ext) {
        (Some(p), "js") => (
            format!("module.exports = require('{p}');\n"),
            format!(
                "const v = require('./{stem}');\n\ntest('{stem}', () => {{\n  \
                 expect(v).toBeDefined();\n}});\n"
            ),
        ),
        (None, "js") => (
            "module.exports = 1;\n".to_owned(),
            format!(
                "const v = require('./{stem}');\n\ntest('{stem}', () => {{\n  \
                 expect(v).toBe(1);\n}});\n"
            ),
        ),
        (Some(p), _) => (
            format!("import {{ thing }} from '{p}';\n\nexport const v = thing;\n"),
            format!(
                "import {{ v }} from './{stem}';\n\ntest('{stem}', () => {{\n  \
                 expect(v).toBeDefined();\n}});\n"
            ),
        ),
        (None, _) => (
            "export const v = 1;\n".to_owned(),
            format!(
                "import {{ v }} from './{stem}';\n\ntest('{stem}', () => {{\n  \
                 expect(v).toBe(1);\n}});\n"
            ),
        ),
    };
    write(r, &format!("{dir}/src/{stem}.{ext}"), &module);
    write(r, &format!("{dir}/src/{stem}.test.{ext}"), &test);
}

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"root","private":true}"#);
    write(r, "pnpm-workspace.yaml", "packages:\n  - 'apps/*'\n");
    write(r, ".gitignore", ".turbo/trace/\n");
    set(r, "");
    write(r, "apps/site/jest.config.ts", NEXT_JEST_CONFIG);
    write(r, "apps/site/next.config.mjs", NEXT_CONFIG);
    importer(r, SITE, "flow", "ts", Some("@acme/shared-ui"));
    importer(r, SITE, "icons", "ts", Some("icons-lib"));
    importer(r, SITE, "native", "ts", Some("native-lib"));
    importer(r, SITE, "lodash", "ts", Some("lodash-lib"));
    importer(r, SITE, "date", "ts", Some("date-lib"));
    importer(r, SITE, "plain", "ts", None);
    importer(r, SITE, "prod", "ts", Some("prod-lib"));
    write(
        r,
        "apps/jestapp/jest.config.js",
        "module.exports = {\n  testEnvironment: 'custom-env',\n  transformIgnorePatterns: \
         ['/node_modules/(?!(esm-lib|other-esm)/)'],\n  moduleNameMapper: { '^mapped$': \
         'mapped-lib/compat' },\n};\n",
    );
    importer(r, JESTAPP, "esm", "js", Some("esm-lib"));
    importer(r, JESTAPP, "plain", "js", None);
    write(
        r,
        "apps/viteapp/vitest.config.ts",
        "import { defineConfig } from 'vitest/config';\n\nexport default defineConfig({\n  \
         resolve: { dedupe: ['deduped-lib'] },\n  test: {\n    environment: 'vitest-env-pkg',\n    \
         server: { deps: { inline: ['inlined-lib'] } },\n  },\n});\n",
    );
    importer(r, VITEAPP, "inlined", "ts", Some("inlined-lib"));
    importer(r, VITEAPP, "plain", "ts", None);
    git(r, &["init", "-q"]);
    git(r, &["add", "-A"]);
    git(r, &["commit", "-q", "-m", "base"]);
    d
}

const ARGS: [&str; 9] = [
    "affected",
    "--since",
    "HEAD",
    "--on-uncertain",
    "ignore",
    "--tests",
    "jest",
    "--tests",
    "vitest",
];

fn since_with(r: &Path, extra: &[&str], env: &[(&str, &str)]) -> Vec<String> {
    let mut args = ARGS.to_vec();
    args.extend(extra);
    let o = run_env(r, &args, env);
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

fn bump(r: &Path, package: &str) -> Vec<String> {
    set(r, package);
    since_with(r, &[], &[])
}

fn stats(r: &Path) -> String {
    let mut args = ARGS.to_vec();
    args.push("--stats");
    String::from_utf8_lossy(&run_env(r, &args, &[]).stderr).into_owned()
}

const OFF: [(&str, &str); 1] = [("TURBO_TRACE_DEBUG_CONFIG_NAMES", "0")];

#[test]
fn a_package_next_transpiles_is_consumed_by_its_importers() {
    let d = repo();
    let r = d.path();
    assert_eq!(bump(r, "@acme/shared-ui"), [FLOW]);
    let err = stats(r);
    assert!(
        err.contains(
            "apps/site/next.config.mjs names @acme/shared-ui in transpilePackages[]: counted for \
             the files that load it"
        ),
        "{err}"
    );
    assert!(
        err.contains("every changed dependency has known consumers in the package"),
        "{err}"
    );
    assert_eq!(since_with(r, &[], &OFF), SITE_TESTS);
    let o = run_env(r, &[&ARGS[..], &["--stats"]].concat(), &OFF);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains(
            "whole-file change: changed dependenc(ies) whose consumers are not known: \
             @acme/shared-ui"
        ),
        "{err}"
    );
    assert_eq!(bump(r, "prod-lib"), [PROD]);
    assert!(stats(r).contains("names prod-lib in transpilePackages[]"));
    assert!(bump(r, "unimported-lib").is_empty());
    assert_eq!(since_with(r, &[], &OFF), SITE_TESTS);
}

#[test]
fn the_other_next_fields_that_only_importers_consume() {
    let d = repo();
    let r = d.path();
    assert_eq!(bump(r, "native-lib"), [NATIVE]);
    assert!(stats(r).contains("in serverExternalPackages[]"));
    assert_eq!(bump(r, "icons-lib"), [ICONS]);
    assert!(stats(r).contains("in experimental.optimizePackageImports[]"));
    assert_eq!(bump(r, "lodash-lib"), [LODASH]);
    assert!(
        stats(r).contains("in modularizeImports.<package>, modularizeImports.lodash-lib.transform")
    );
}

#[test]
fn a_package_the_tool_loads_is_consumed_by_the_readers_of_the_config() {
    let d = repo();
    let r = d.path();
    assert_eq!(bump(r, "swc-plugin-x"), SITE_TESTS);
    let err = stats(r);
    assert!(
        err.contains(
            "apps/site/next.config.mjs names swc-plugin-x (experimental.swcPlugins[][]): counted \
             for everything that reads the config"
        ),
        "{err}"
    );
    assert_eq!(bump(r, "loader-pkg"), SITE_TESTS);
    assert_eq!(bump(r, "date-lib"), SITE_TESTS);
    assert!(stats(r).contains("names date-lib (optimizePackageImports[])"));
}

#[test]
fn a_package_the_config_imports() {
    let d = repo();
    let r = d.path();
    assert_eq!(bump(r, "plugin-pkg"), SITE_TESTS);
    let err = stats(r);
    assert!(
        err.contains(
            "apps/site/next.config.mjs imports plugin-pkg, which runs when the config loads: \
             counted for the 7 node(s) that read the config's values without loading it"
        ),
        "{err}"
    );
    let args = [&ARGS[..], &["--explain", PLAIN]].concat();
    let explained = String::from_utf8(run_env(r, &args, &[]).stdout).unwrap();
    assert!(
        explained.contains(
            "apps/site/next.config.mjs imports plugin-pkg, which runs when the config loads"
        ),
        "{explained}"
    );
    let assume = [("TURBO_TRACE_DEBUG_CONFIG_IMPORTS", "0")];
    assert!(since_with(r, &[], &assume).is_empty());
    let o = run_env(r, &[&ARGS[..], &["--stats"]].concat(), &assume);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains(
            "assumed: plugin-pkg, which apps/site/next.config.mjs imports, changes what loads the \
             config, not the values that 7 node(s) read from it"
        ),
        "{err}"
    );
    assert_eq!(since_with(r, &["--strict"], &assume), SITE_TESTS);
    assert_eq!(bump(r, "next"), SITE_TESTS);
    assert_eq!(since_with(r, &[], &assume), SITE_TESTS);
}

#[test]
fn jest_and_vitest_fields() {
    let d = repo();
    let r = d.path();
    assert_eq!(bump(r, "esm-lib"), [J_ESM]);
    assert!(
        stats(r).contains("apps/jestapp/jest.config.js names esm-lib in transformIgnorePatterns[]")
    );
    assert_eq!(since_with(r, &[], &OFF), [J_ESM, J_PLAIN]);
    assert_eq!(bump(r, "custom-env"), [J_ESM, J_PLAIN]);
    assert_eq!(bump(r, "mapped-lib"), [J_ESM, J_PLAIN]);
    assert_eq!(bump(r, "inlined-lib"), [V_INLINED]);
    assert!(
        stats(r).contains(
            "apps/viteapp/vitest.config.ts names inlined-lib in test.server.deps.inline[]"
        )
    );
    assert_eq!(since_with(r, &[], &OFF), [V_INLINED, V_PLAIN]);
    assert_eq!(bump(r, "vitest-env-pkg"), [V_INLINED, V_PLAIN]);
    assert_eq!(bump(r, "deduped-lib"), [V_INLINED, V_PLAIN]);
}
