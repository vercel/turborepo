#!/usr/bin/env node

export const JOBS = [
  "release-pr",
  "js_tests",
  "rust_test",
  "ignored_rust_test",
  "js_native_packages"
];

const RELEASE_TEST_JOBS = new Set([
  "js_tests",
  "rust_test",
  "ignored_rust_test",
  "js_native_packages"
]);

export const NON_GATING_JOBS = new Set(["ignored_rust_test"]);
const PR_ONLY_JOBS = new Set(["js_tests"]);

export function validateSummary(needs, eventName) {
  if (!["pull_request", "push"].includes(eventName)) {
    throw new Error(`Unexpected CI event: ${eventName}`);
  }
  if (!needs || typeof needs !== "object" || Array.isArray(needs)) {
    throw new Error("Missing CI dependency results");
  }
  for (const job of Object.keys(needs)) {
    if (!JOBS.includes(job)) {
      throw new Error(`Unexpected CI dependency: ${job}`);
    }
  }

  const release = needs["release-pr"]?.outputs?.["is-release-pr"];
  const runRust = needs["release-pr"]?.outputs?.["run-rust"];
  const runJsTests = needs["release-pr"]?.outputs?.["run-js-tests"];
  const runJsNative = needs["release-pr"]?.outputs?.["run-js-native"];
  if (
    !["true", "false"].includes(release) ||
    !["true", "false"].includes(runRust) ||
    !["true", "false"].includes(runJsTests) ||
    !["true", "false"].includes(runJsNative) ||
    (eventName === "push" &&
      (release !== "false" || runJsNative !== "true" || runRust !== "true"))
  ) {
    throw new Error("Missing or invalid release PR validation output");
  }

  const failures = [];
  for (const job of JOBS) {
    if (NON_GATING_JOBS.has(job)) continue;
    const result = needs[job]?.result;
    const allowedSkip =
      (release === "true" && RELEASE_TEST_JOBS.has(job)) ||
      (eventName === "push" && PR_ONLY_JOBS.has(job)) ||
      (eventName === "pull_request" &&
        (job === "rust_test" || job === "ignored_rust_test") &&
        runRust === "false") ||
      (eventName === "pull_request" &&
        job === "js_tests" &&
        runJsTests === "false") ||
      (eventName === "pull_request" &&
        job === "js_native_packages" &&
        runJsNative === "false");
    if (result !== "success" && !(result === "skipped" && allowedSkip)) {
      failures.push(`${job}: ${result ?? "missing"}`);
    }
  }
  if (failures.length > 0) {
    throw new Error(`CI did not pass:\n${failures.join("\n")}`);
  }
}

if (import.meta.url === `file://${process.argv[1]}`) {
  try {
    const needs = JSON.parse(process.env.CI_NEEDS ?? "null");
    validateSummary(needs, process.env.CI_EVENT_NAME);
    console.log("All required CI jobs passed or were intentionally skipped.");
  } catch (error) {
    console.error(`::error::${error.message}`);
    process.exitCode = 1;
  }
}
