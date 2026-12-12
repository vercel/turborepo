import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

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
    "packages/turbo-repository/rust/",
    "crates/turborepo-paths/",
    "crates/turborepo-lockfiles/",
    "crates/turborepo-repository/",
    "crates/turborepo-scm/",
    "crates/turborepo-turbo-json/",
    "crates/turborepo-errors/",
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
    { runJsTests: false, runJsNative: false }
  );
});

test("runs only js_native_packages when a turborepo-napi crate changes", () => {
  assert.deepEqual(
    classifyPrJobs(["crates/turborepo-scm/src/lib.rs"], NAPI_PREFIXES),
    { runJsTests: false, runJsNative: true }
  );
  assert.deepEqual(
    classifyPrJobs(["packages/turbo-repository/js/index.ts"], NAPI_PREFIXES),
    { runJsTests: false, runJsNative: true }
  );
});

test("runs only js_tests when a non-repository JS package changes", () => {
  assert.deepEqual(
    classifyPrJobs(["packages/turbo-utils/src/index.ts"], NAPI_PREFIXES),
    { runJsTests: true, runJsNative: false }
  );
});

test("runs js_native_packages on Cargo.toml or Cargo.lock changes while skipping js_tests", () => {
  assert.deepEqual(classifyPrJobs(["Cargo.lock"], NAPI_PREFIXES), {
    runJsTests: false,
    runJsNative: true
  });
  assert.deepEqual(classifyPrJobs(["rust-toolchain.toml"], NAPI_PREFIXES), {
    runJsTests: false,
    runJsNative: true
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
      { runJsTests: true, runJsNative: true },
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
    { runJsTests: false, runJsNative: false }
  );
});

test("fails closed when the changed file list is empty", () => {
  assert.deepEqual(classifyPrJobs([], NAPI_PREFIXES), {
    runJsTests: true,
    runJsNative: true
  });
  assert.deepEqual(classifyPrJobs(undefined, NAPI_PREFIXES), {
    runJsTests: true,
    runJsNative: true
  });
});

test("CLI outputs key=value lines and fails closed on invalid REPO_ROOT", () => {
  const ok = spawnSync(
    process.execPath,
    [new URL("classify-pr-jobs.mjs", import.meta.url).pathname],
    {
      env: {
        ...process.env,
        REPO_ROOT,
        CHANGED_FILES: "crates/turborepo-setup/src/lib.rs\n"
      },
      encoding: "utf8"
    }
  );
  assert.equal(ok.status, 0);
  assert.equal(ok.stdout.trim(), "run-js-tests=false\nrun-js-native=false");

  const fallback = spawnSync(
    process.execPath,
    [new URL("classify-pr-jobs.mjs", import.meta.url).pathname],
    {
      env: {
        ...process.env,
        REPO_ROOT: "/nonexistent-path-for-test",
        CHANGED_FILES: "crates/turborepo-setup/src/lib.rs\n"
      },
      encoding: "utf8"
    }
  );
  assert.equal(fallback.status, 0);
  assert.equal(fallback.stdout.trim(), "run-js-tests=true\nrun-js-native=true");
});
