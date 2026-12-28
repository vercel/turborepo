import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  renameSync,
  rmSync,
  writeFileSync
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

import {
  classifyPrJobs,
  computeNapiCratePrefixes
} from "./classify-pr-jobs.mjs";

const REPO_ROOT = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  ".."
);
const NAPI_PREFIXES = computeNapiCratePrefixes(REPO_ROOT);

test("computeNapiCratePrefixes includes direct and transitive turborepo-napi workspace crates", () => {
  for (const expected of [
    "crates/turborepo-napi/",
    "crates/turbopath/",
    "crates/turborepo-lockfiles/",
    "crates/turborepo-repository/",
    "crates/turborepo-scm/",
    "crates/turborepo-turbo-json/",
    "crates/turborepo-spanned/",
    "crates/turborepo-types/"
  ]) {
    assert.ok(
      NAPI_PREFIXES.has(expected),
      `expected ${expected} in turborepo-napi closure`
    );
  }
  for (const unrelated of [
    "crates/turborepo-cli/",
    "crates/turborepo-setup/",
    "crates/turborepo-process/",
    "crates/turborepo-download/",
    "crates/turborepo-trace-tasks/"
  ]) {
    assert.ok(
      !NAPI_PREFIXES.has(unrelated),
      `did not expect ${unrelated} in turborepo-napi closure`
    );
  }
});

test("skips both JS jobs for Rust-only changes outside turborepo-napi", () => {
  assert.deepEqual(
    classifyPrJobs(
      [
        "crates/turborepo-cli/src/lib.rs",
        "crates/turborepo-setup/src/uv_sync.rs",
        "crates/turborepo-download/src/lib.rs"
      ],
      NAPI_PREFIXES
    ),
    { runJsTests: false, runJsNative: false, runRust: true }
  );
});

test("runs native and Rust tests for turborepo-napi changes", () => {
  assert.deepEqual(
    classifyPrJobs(["crates/turborepo-scm/src/lib.rs"], NAPI_PREFIXES),
    { runJsTests: false, runJsNative: true, runRust: true }
  );
  assert.deepEqual(
    classifyPrJobs(["packages/turbo-repository/js/index.ts"], NAPI_PREFIXES),
    { runJsTests: false, runJsNative: true, runRust: true }
  );
});

test("runs only js_tests when a non-repository JS package changes", () => {
  assert.deepEqual(
    classifyPrJobs(["packages/turbo-utils/src/index.ts"], NAPI_PREFIXES),
    { runJsTests: true, runJsNative: false, runRust: false }
  );
});

test("runs js_native_packages on Cargo.toml or Cargo.lock changes while skipping js_tests", () => {
  assert.deepEqual(classifyPrJobs(["Cargo.lock"], NAPI_PREFIXES), {
    runJsTests: false,
    runJsNative: true,
    runRust: true
  });
  assert.deepEqual(classifyPrJobs(["rust-toolchain.toml"], NAPI_PREFIXES), {
    runJsTests: false,
    runJsNative: true,
    runRust: true
  });
});

test("runs both JS jobs on shared workspace, workflow, or unknown root changes", () => {
  for (const file of [
    "package.json",
    "pnpm-lock.yaml",
    "turbo.json",
    "turbo.lock",
    ".github/workflows/turborepo-test.yml",
    "some-new-top-level-file"
  ]) {
    assert.deepEqual(
      classifyPrJobs([file], NAPI_PREFIXES),
      { runJsTests: true, runJsNative: true, runRust: true },
      `expected both jobs for ${file}`
    );
  }
});

test("skips both JS jobs for docs, scripts, and integration test changes", () => {
  assert.deepEqual(
    classifyPrJobs(
      [
        "docs/site/content/index.mdx",
        "scripts/validate-review-ci.mjs",
        "turborepo-tests/integration/tests/run.t"
      ],
      NAPI_PREFIXES
    ),
    { runJsTests: false, runJsNative: false, runRust: true }
  );
});

test("fails closed when the changed file list is empty", () => {
  assert.deepEqual(classifyPrJobs([], NAPI_PREFIXES), {
    runJsTests: true,
    runJsNative: true,
    runRust: true
  });
  assert.deepEqual(classifyPrJobs(undefined, NAPI_PREFIXES), {
    runJsTests: true,
    runJsNative: true,
    runRust: true
  });
});

test("skips the test matrices only for known documentation paths", () => {
  const docs = ["apps/docs/content/docs/index.mdx", "README.md"];
  assert.deepEqual(classifyPrJobs(docs, NAPI_PREFIXES), {
    runJsTests: false,
    runJsNative: false,
    runRust: false
  });
  for (const file of [
    "crates/turbo/README.md",
    "turborepo-tests/integration/fixtures/test.json",
    "packages/turbo-types/src/json/frameworks.json",
    "crates/turborepo-napi/src/lib.rs",
    "scripts/partition-rust-tests.mjs",
    "apps/docs/package.json",
    "unknown"
  ]) {
    assert.equal(
      classifyPrJobs([...docs, file], NAPI_PREFIXES).runRust,
      true,
      file
    );
  }
});

test("docs site sources do not trigger package or Rust tests", () => {
  const docs = [
    "apps/docs/app/page.tsx",
    "apps/docs/components/diagram/layout.test.mjs",
    "apps/docs/lib/sitemap/pages.ts",
    "apps/docs/app/globals.css"
  ];
  assert.deepEqual(classifyPrJobs(docs, NAPI_PREFIXES), {
    runJsTests: false,
    runJsNative: false,
    runRust: false
  });
  for (const file of [
    "apps/docs/public/install",
    "apps/docs/turbo.json",
    "apps/docs/package.json",
    "apps/docs/lib/remote-cache-openapi.json",
    "apps/docs/components/package.json",
    "pnpm-lock.yaml",
    "packages/turbo-utils/src/index.ts",
    "crates/turborepo-scm/src/lib.rs"
  ]) {
    assert.deepEqual(
      classifyPrJobs([...docs, file], NAPI_PREFIXES),
      classifyPrJobs([file], NAPI_PREFIXES),
      file
    );
  }
});

function setupPr(t) {
  const cwd = mkdtempSync(path.join(tmpdir(), "classify-pr-"));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const git = (...args) =>
    execFileSync("git", args, { cwd, encoding: "utf8" }).trim();
  const commit = () => {
    git("add", ".");
    git(
      "-c",
      "user.name=Test",
      "-c",
      "user.email=test@example.com",
      "commit",
      "-qm",
      "fixture"
    );
    return git("rev-parse", "HEAD");
  };
  const classify = (base) => {
    const result = spawnSync(
      process.execPath,
      [path.join(REPO_ROOT, "scripts/classify-pr-jobs.mjs")],
      {
        cwd,
        env: { ...process.env, PR_BASE_SHA: base },
        encoding: "utf8"
      }
    );
    assert.equal(result.status, 0, result.stderr);
    return result.stdout.trim();
  };
  git("init", "-q");
  const napi = path.join(cwd, "crates/turborepo-napi");
  mkdirSync(napi, { recursive: true });
  writeFileSync(
    path.join(napi, "Cargo.toml"),
    '[package]\nname = "turborepo-napi"\n'
  );
  return { cwd, napi, commit, classify };
}

test("CLI classifies both sides of renames and runs everything without a base", (t) => {
  const { cwd, napi, commit, classify } = setupPr(t);
  writeFileSync(path.join(napi, "lib.rs"), "rust");
  const base = commit();
  renameSync(path.join(napi, "lib.rs"), path.join(cwd, "README.md"));
  const renamed = commit();
  assert.equal(
    classify(base),
    `scm-base=${base}\nrun-js-tests=false\nrun-js-native=true\nrun-rust=true`
  );
  writeFileSync(path.join(cwd, "README.md"), "docs");
  commit();
  assert.equal(
    classify(renamed),
    `scm-base=${renamed}\nrun-js-tests=false\nrun-js-native=false\nrun-rust=false`
  );
  assert.equal(
    classify(""),
    "run-docs-tests=true\nrun-js-tests=true\nrun-js-native=true\nrun-rust=true"
  );
});

test("CLI runs docs tests instead of the matrices for a docs test script change", (t) => {
  const { cwd, commit, classify } = setupPr(t);
  const docs = path.join(cwd, "apps/docs");
  mkdirSync(docs, { recursive: true });
  const manifest = path.join(docs, "package.json");
  writeFileSync(manifest, JSON.stringify({ scripts: { build: "next build" } }));
  const beforeTest = commit();
  const scripts = { build: "next build", test: "node --test" };
  writeFileSync(manifest, JSON.stringify({ scripts }));
  const withTest = commit();
  assert.equal(
    classify(beforeTest),
    `scm-base=${beforeTest}\nrun-docs-tests=true\nrun-js-tests=false\nrun-js-native=false\nrun-rust=false`
  );
  const changed = { ...scripts, test: "node --test tests.mjs" };
  for (const contents of [
    JSON.stringify({ scripts: { ...changed, postinstall: "generate" } }),
    JSON.stringify({ scripts: changed, dependencies: { lib: "1" } }),
    "invalid JSON"
  ]) {
    writeFileSync(manifest, contents);
    commit();
    assert.match(
      classify(withTest),
      /run-js-tests=true\nrun-js-native=true\nrun-rust=true$/
    );
  }
});

test("a shallow PR merge uses its first parent even when the event base is missing", (t) => {
  const dir = mkdtempSync(path.join(tmpdir(), "shallow-pr-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const source = path.join(dir, "source");
  const checkout = path.join(dir, "checkout");
  mkdirSync(source);
  const git = (...args) =>
    execFileSync("git", args, { cwd: source, encoding: "utf8" }).trim();
  git("init", "-q", "-b", "main");
  git("config", "user.name", "Test");
  git("config", "user.email", "test@example.com");
  const napi = path.join(source, "crates/turborepo-napi");
  mkdirSync(napi, { recursive: true });
  writeFileSync(
    path.join(napi, "Cargo.toml"),
    '[package]\nname = "turborepo-napi"\n'
  );
  git("add", ".");
  git("commit", "-qm", "event base");
  const stale = git("rev-parse", "HEAD");
  git("switch", "-qc", "topic");
  const components = path.join(source, "apps/docs/components");
  mkdirSync(components, { recursive: true });
  writeFileSync(path.join(components, "diagram.tsx"), "docs only");
  git("add", ".");
  git("commit", "-qm", "PR");
  git("switch", "-q", "main");
  writeFileSync(path.join(napi, "lib.rs"), "rust on main");
  git("add", ".");
  git("commit", "-qm", "main advanced");
  const parent = git("rev-parse", "HEAD");
  git("merge", "-q", "--no-ff", "-m", "PR merge", "topic");
  git("clone", "-q", "--depth=2", pathToFileURL(source).href, checkout);
  assert.equal(
    git("-C", checkout, "rev-parse", "--is-shallow-repository"),
    "true"
  );
  assert.equal(
    git("-C", checkout, "rev-list", "HEAD").split("\n").includes(stale),
    false
  );
  const result = execFileSync(
    process.execPath,
    [path.join(REPO_ROOT, "scripts/classify-pr-jobs.mjs")],
    {
      cwd: checkout,
      env: { ...process.env, PR_BASE_SHA: stale },
      encoding: "utf8"
    }
  );
  assert.equal(
    result.trim(),
    `scm-base=${parent}\nrun-docs-tests=true\nrun-js-tests=false\nrun-js-native=false\nrun-rust=false`
  );
});
