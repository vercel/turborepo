import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import test from "node:test";

import {
  JOBS,
  NON_GATING_JOBS,
  validateSummary
} from "./validate-ci-summary.mjs";

function results({
  release = false,
  eventName = "pull_request",
  runRust = !release,
  runJsTests = eventName === "pull_request" && !release,
  runJsNative = !release
} = {}) {
  const needs = Object.fromEntries(
    JOBS.map((job) => [job, { result: "success" }])
  );
  needs["release-pr"].outputs = {
    "is-release-pr": String(release),
    "run-rust": String(runRust),
    "run-js-tests": String(runJsTests),
    "run-js-native": String(runJsNative)
  };
  if (release) {
    for (const job of [
      "js_tests",
      "rust_test",
      "ignored_rust_test",
      "js_native_packages"
    ]) {
      needs[job].result = "skipped";
    }
  }
  if (eventName === "push") {
    needs.js_tests.result = "skipped";
  } else {
    if (!runRust) {
      needs.rust_test.result = "skipped";
      needs.ignored_rust_test.result = "skipped";
    }
    if (!runJsTests) {
      needs.js_tests.result = "skipped";
    }
    if (!runJsNative) {
      needs.js_native_packages.result = "skipped";
    }
  }
  return needs;
}

for (const eventName of ["pull_request", "push"]) {
  test(`accepts successful CI on ${eventName}`, () => {
    validateSummary(results({ eventName }), eventName);
  });
  for (const job of JOBS.filter((job) => !NON_GATING_JOBS.has(job))) {
    test(`rejects failed, cancelled, or missing ${job} on ${eventName}`, () => {
      for (const result of ["failure", "cancelled", undefined]) {
        const needs = results({ eventName });
        needs[job].result = result;
        assert.throws(() => validateSummary(needs, eventName), new RegExp(job));
      }
    });
  }
  test(`ignores non-gating job results on ${eventName}`, () => {
    for (const job of NON_GATING_JOBS) {
      for (const result of ["failure", "cancelled", undefined]) {
        const needs = results({ eventName });
        needs[job].result = result;
        validateSummary(needs, eventName);
      }
    }
  });
}

test("accepts validated release and unaffected JS skips on pull_request", () => {
  validateSummary(results({ release: true }), "pull_request");
  validateSummary(
    results({ runJsTests: false, runJsNative: false }),
    "pull_request"
  );
  validateSummary(
    results({ runJsTests: false, runJsNative: true }),
    "pull_request"
  );
  validateSummary(
    results({ runJsTests: true, runJsNative: false }),
    "pull_request"
  );
});

test("only accepts explicit Rust skips on PRs, never failures or push skips", () => {
  const needs = results({ runRust: false });
  validateSummary(needs, "pull_request");
  needs.rust_test.result = "failure";
  assert.throws(() => validateSummary(needs, "pull_request"), /rust_test/);
  delete needs["release-pr"].outputs["run-rust"];
  assert.throws(
    () => validateSummary(needs, "pull_request"),
    /validation output/
  );
  assert.throws(
    () =>
      validateSummary(results({ eventName: "push", runRust: false }), "push"),
    /validation output/
  );
});

test("rejects unexpected skips on pull_request", () => {
  for (const job of JOBS.filter((job) => !NON_GATING_JOBS.has(job))) {
    const needs = results();
    needs[job].result = "skipped";
    assert.throws(
      () => validateSummary(needs, "pull_request"),
      new RegExp(job)
    );
  }
  const rustSkipped = results({ runJsTests: false, runJsNative: false });
  rustSkipped.rust_test.result = "skipped";
  assert.throws(
    () => validateSummary(rustSkipped, "pull_request"),
    /rust_test/
  );
});

test("main pushes cannot skip tests", () => {
  for (const job of ["release-pr", "rust_test", "js_native_packages"]) {
    const needs = results({ eventName: "push" });
    needs[job].result = "skipped";
    assert.throws(() => validateSummary(needs, "push"), new RegExp(job));
  }
});

test("rejects invalid release outputs and unexpected events or dependencies", () => {
  for (const release of [undefined, "", "maybe", true]) {
    const needs = results();
    needs["release-pr"].outputs["is-release-pr"] = release;
    assert.throws(
      () => validateSummary(needs, "pull_request"),
      /validation output/
    );
  }
  const pushRelease = results({ eventName: "push" });
  pushRelease["release-pr"].outputs["is-release-pr"] = "true";
  assert.throws(
    () => validateSummary(pushRelease, "push"),
    /validation output/
  );

  const pushSkipNative = results({ eventName: "push" });
  pushSkipNative["release-pr"].outputs["run-js-native"] = "false";
  assert.throws(
    () => validateSummary(pushSkipNative, "push"),
    /validation output/
  );

  for (const eventName of [
    "pull_request_review",
    "workflow_dispatch",
    undefined
  ]) {
    assert.throws(
      () => validateSummary(results(), eventName),
      /Unexpected CI event/
    );
  }
  assert.throws(
    () =>
      validateSummary(
        { ...results(), extra: { result: "skipped" } },
        "pull_request"
      ),
    /Unexpected CI dependency/
  );
  for (const needs of [null, undefined, []]) {
    assert.throws(
      () => validateSummary(needs, "pull_request"),
      /Missing CI dependency results/
    );
  }
});

const workflow = readFileSync(
  new URL("../.github/workflows/turborepo-test.yml", import.meta.url),
  "utf8"
);
const workflowJobs = Object.fromEntries(
  [
    ...workflow
      .split("jobs:\n")[1]
      .matchAll(/^ {2}([\w-]+):\n([\s\S]*?)(?=^ {2}[\w-]+:|$(?![\s\S]))/gm)
  ].map((match) => [match[1], match[2]])
);

test("summary job validates every code job and does not run on review events", () => {
  assert.doesNotMatch(workflow, /pull_request_review/);
  const block = workflowJobs.summary.match(
    / {4}needs:\n([\s\S]*?) {4}steps:/
  )?.[1];
  assert.ok(block, "Missing summary dependencies");
  const jobs = [...block.matchAll(/ {6}- (.+)\n/g)].map((match) => match[1]);
  assert.deepEqual(jobs, JOBS);
  const graphJobs = Object.keys(workflowJobs).filter(
    (job) => !["summary", "cleanup"].includes(job)
  );
  assert.deepEqual(graphJobs.toSorted(), JOBS.toSorted());
  assert.match(workflowJobs.summary, /^ {4}name: CI Summary$/m);
  assert.match(workflowJobs.summary, /^ {4}if: always\(\)$/m);
  assert.match(
    workflowJobs.summary,
    /node --test scripts\/validate-ci-summary\.test\.mjs scripts\/classify-pr-jobs\.test\.mjs\n {10}node scripts\/validate-ci-summary\.mjs/
  );
});

test("CLI exits zero for green CI and nonzero for failures or malformed JSON", () => {
  const pass = spawnSync(
    process.execPath,
    [new URL("validate-ci-summary.mjs", import.meta.url).pathname],
    {
      env: {
        ...process.env,
        CI_NEEDS: JSON.stringify(results()),
        CI_EVENT_NAME: "pull_request"
      },
      encoding: "utf8"
    }
  );
  assert.equal(pass.status, 0);
  assert.match(pass.stdout, /All required CI jobs passed/);

  const failNeeds = results();
  failNeeds.rust_test.result = "failure";
  const fail = spawnSync(
    process.execPath,
    [new URL("validate-ci-summary.mjs", import.meta.url).pathname],
    {
      env: {
        ...process.env,
        CI_NEEDS: JSON.stringify(failNeeds),
        CI_EVENT_NAME: "pull_request"
      },
      encoding: "utf8"
    }
  );
  assert.equal(fail.status, 1);
  assert.match(fail.stderr, /rust_test: failure/);

  const malformed = spawnSync(
    process.execPath,
    [new URL("validate-ci-summary.mjs", import.meta.url).pathname],
    {
      env: {
        ...process.env,
        CI_NEEDS: "{",
        CI_EVENT_NAME: "pull_request"
      },
      encoding: "utf8"
    }
  );
  assert.equal(malformed.status, 1);
  assert.match(malformed.stderr, /::error::/);
});
