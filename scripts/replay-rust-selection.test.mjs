import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import {
  applyTipCaseWeights,
  classifyCliTaskCommand,
  compareCompilationGraphs,
  expandExcludedPackages,
  extractCommandTargets,
  extractUnitGraphInventory,
  formatCsv,
  formatMarkdownReport,
  loadTipInventory,
  parseArgs,
  parseCargoTestCommand,
  parseRustToolchainChannel,
  parseWorkspaceTestConfig,
  summarizeReplay,
  validateToolchain
} from "./replay-rust-selection.mjs";

test("parseArgs validates required flags and rejects invalid values", () => {
  const parsed = parseArgs([
    "--checkout",
    "/tmp/repo",
    "--rev",
    "abc123",
    "--count",
    "5",
    "--out",
    "/tmp/out",
    "--no-additional-readers"
  ]);
  assert.equal(parsed.checkout, "/tmp/repo");
  assert.equal(parsed.rev, "abc123");
  assert.equal(parsed.count, 5);
  assert.equal(parsed.out, "/tmp/out");
  assert.equal(parsed.additionalReaders, false);
  assert.equal(parsed.checkCompilation, true);

  assert.throws(() => parseArgs(["--checkout", "/tmp/repo"]), /--count/);
  assert.throws(
    () =>
      parseArgs([
        "--checkout",
        "/tmp/repo",
        "--count",
        "0",
        "--out",
        "/tmp/out"
      ]),
    /positive integer/
  );
  assert.throws(() => parseArgs(["--bogus"]), /Unknown argument/);
});

test("parseRustToolchainChannel and validateToolchain fail visibly on mismatch", () => {
  assert.equal(
    parseRustToolchainChannel('[toolchain]\nchannel = "nightly-2026-07-03"\n'),
    "nightly-2026-07-03"
  );
  assert.equal(parseRustToolchainChannel("nightly-2026-07-03\n"), "nightly-2026-07-03");

  const ok = validateToolchain({
    requiredChannel: "nightly-2026-07-03",
    rustcVersion: "rustc 1.98.0-nightly (012345678 2026-07-02)",
    rustcVerbose: "rustc 1.98.0-nightly\nhost: x86_64-unknown-linux-gnu\n",
    cargoVersion: "cargo 1.98.0-nightly (012345678 2026-07-02)",
    unitGraphError: null
  });
  assert.equal(ok.rustc_host, "x86_64-unknown-linux-gnu");
  assert.equal(ok.required_toolchain, "nightly-2026-07-03");

  assert.throws(
    () =>
      validateToolchain({
        requiredChannel: "nightly-2026-07-03",
        rustcVersion: "rustc 1.88.0 (abcdef 2025-06-01)",
        rustcVerbose: "host: x86_64-unknown-linux-gnu",
        cargoVersion: "cargo 1.88.0",
        unitGraphError: null
      }),
    /Toolchain mismatch/
  );

  assert.throws(
    () =>
      validateToolchain({
        requiredChannel: "nightly-2026-07-03",
        rustcVersion: "rustc 1.98.0-nightly (012345678 2026-07-02)",
        rustcVerbose: "host: x86_64-unknown-linux-gnu",
        cargoVersion: "cargo 1.98.0-nightly",
        unitGraphError: "unknown flag --unit-graph"
      }),
    /--unit-graph/
  );
});

test("parseWorkspaceTestConfig and expandExcludedPackages read metadata and globs", () => {
  const config = parseWorkspaceTestConfig(`
[workspace]
members = ["crates/*"]

[workspace.metadata]
name = "demo-crates"

[workspace.metadata.turborepo.test]
exclude = ["trace", "trace-*"]
skip = ["slow_test::"]
`);
  assert.equal(config.workspaceName, "demo-crates");
  assert.deepEqual(config.excludePatterns, ["trace", "trace-*"]);
  assert.deepEqual(config.skipSubstrings, ["slow_test::"]);
  assert.deepEqual(
    expandExcludedPackages(
      ["app", "lib-a", "trace", "trace-core", "trace-store"],
      config.excludePatterns
    ),
    ["trace", "trace-core", "trace-store"]
  );
});

test("parseCargoTestCommand parses exclusions, features, target filters, and exact skips", () => {
  const parsed = parseCargoTestCommand(
    "cargo test --workspace --locked --exclude lib-b --features=app/extra,lib-a/fast --test integration -- --exact --skip=case_a --skip case_b"
  );
  assert.deepEqual(parsed.excluded, ["lib-b"]);
  assert.deepEqual(parsed.features, ["app/extra", "lib-a/fast"]);
  assert.deepEqual(parsed.tests, ["integration"]);
  assert.equal(parsed.exact, true);
  assert.deepEqual(parsed.skips, ["case_a", "case_b"]);
});

test("classifyCliTaskCommand distinguishes <AGGREGATE> full suite from skipped and narrowed commands", () => {
  const agg = classifyCliTaskCommand(
    "<AGGREGATE>",
    [],
    ["trace-a"],
    ["app", "lib-a"]
  );
  assert.equal(agg.mode, "full_aggregate");
  assert.deepEqual(agg.parsedCommand.excluded, ["trace-a"]);

  const skipped = classifyCliTaskCommand(
    "<NONEXISTENT>",
    ["affected tests: no test of demo#test is selected; it does not run"],
    ["trace-a"],
    ["app", "lib-a"]
  );
  assert.equal(skipped.mode, "skipped");
  assert.deepEqual(skipped.parsedCommand.excluded, ["app", "lib-a", "trace-a"]);

  const narrowed = classifyCliTaskCommand(
    "cargo test --workspace --locked --exclude trace-a --exclude lib-a",
    ["affected tests: demo#test runs the tests of 1 of 2 crates"],
    ["trace-a"],
    ["app", "lib-a"]
  );
  assert.equal(narrowed.mode, "cargo");
  assert.deepEqual(narrowed.parsedCommand.excluded, ["lib-a", "trace-a"]);

  assert.throws(
    () => classifyCliTaskCommand("unexpected-cmd", [], [], ["app"]),
    /Unexpected Cargo task command/
  );
});

test("compareCompilationGraphs detects transitive feature drift on retained roots", () => {
  const repoRoot = "/tmp/fake-repo";
  const fullGraph = {
    version: 1,
    roots: [0, 1],
    units: [
      {
        pkg_id: "path+file:///tmp/fake-repo/crates/app#app@0.1.0",
        target: {
          kind: ["lib"],
          name: "app",
          src_path: "/tmp/fake-repo/crates/app/src/lib.rs"
        },
        mode: "test",
        features: ["default"],
        dependencies: [{ index: 2 }]
      },
      {
        pkg_id: "path+file:///tmp/fake-repo/crates/other#other@0.1.0",
        target: {
          kind: ["lib"],
          name: "other",
          src_path: "/tmp/fake-repo/crates/other/src/lib.rs"
        },
        mode: "test",
        features: ["default"],
        dependencies: [{ index: 2 }]
      },
      {
        pkg_id: "registry+https://github.com/rust-lang/crates.io-index#reqwest@0.12.0",
        target: {
          kind: ["lib"],
          name: "reqwest",
          src_path: "/cargo/reqwest/src/lib.rs"
        },
        mode: "build",
        features: ["default", "gzip"],
        dependencies: []
      }
    ]
  };
  const narrowedGraph = {
    version: 1,
    roots: [0],
    units: [
      {
        pkg_id: "path+file:///tmp/fake-repo/crates/app#app@0.1.0",
        target: {
          kind: ["lib"],
          name: "app",
          src_path: "/tmp/fake-repo/crates/app/src/lib.rs"
        },
        mode: "test",
        features: ["default"],
        dependencies: [{ index: 1 }]
      },
      {
        pkg_id: "registry+https://github.com/rust-lang/crates.io-index#reqwest@0.12.0",
        target: {
          kind: ["lib"],
          name: "reqwest",
          src_path: "/cargo/reqwest/src/lib.rs"
        },
        mode: "build",
        features: ["default"],
        dependencies: []
      }
    ]
  };

  const diff = compareCompilationGraphs(fullGraph, narrowedGraph, repoRoot);
  assert.equal(diff.full_compile_units, 3);
  assert.equal(diff.narrowed_compile_units, 2);
  assert.equal(diff.retained_root_feature_drift, 0);
  assert.equal(diff.transitive_feature_lost_roots, 1);
  assert.equal(diff.feature_changed, true);
  assert.deepEqual(diff.sample_lost_features, ["reqwest/gzip"]);
});

test("extractCommandTargets and applyTipCaseWeights keep exact inventories separate from estimates", () => {
  const repoRoot = "/tmp/fake-repo";
  const graph = {
    version: 1,
    roots: [0, 1, 2],
    units: [
      {
        pkg_id: "path+file:///tmp/fake-repo/crates/app#app@0.1.0",
        target: {
          kind: ["lib"],
          name: "app",
          src_path: "/tmp/fake-repo/crates/app/src/lib.rs"
        },
        mode: "test",
        features: [],
        dependencies: []
      },
      {
        pkg_id: "path+file:///tmp/fake-repo/crates/app#app@0.1.0",
        target: {
          kind: ["test"],
          name: "smoke",
          src_path: "/tmp/fake-repo/crates/app/tests/smoke.rs"
        },
        mode: "test",
        features: [],
        dependencies: []
      },
      {
        pkg_id: "path+file:///tmp/fake-repo/crates/lib-b#lib-b@0.1.0",
        target: {
          kind: ["lib"],
          name: "lib_b",
          src_path: "/tmp/fake-repo/crates/lib-b/src/lib.rs"
        },
        mode: "test",
        features: [],
        dependencies: []
      }
    ]
  };
  const inv = extractUnitGraphInventory(graph, repoRoot);
  const parsed = parseCargoTestCommand(
    "cargo test --workspace --locked --exclude lib-b"
  );
  const report = {
    outcome: "selected",
    selected_roots: [{ path: "crates/app/src/lib.rs" }],
    unmapped_packages: []
  };
  const { commandTargets, binaryOnlyTargets } = extractCommandTargets(
    inv.targets,
    parsed,
    report
  );
  assert.equal(commandTargets.length, 2);
  assert.equal(binaryOnlyTargets.length, 1);

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "replay-inv-"));
  try {
    const invPath = path.join(tmpDir, "tip.json");
    fs.writeFileSync(
      invPath,
      JSON.stringify([
        {
          package: "app",
          kind: "lib",
          target: "app",
          ignored: 1,
          filtered: 0,
          tests: ["t1", "t2", "t3"]
        }
      ])
    );
    const weights = loadTipInventory(invPath);
    const est = applyTipCaseWeights(commandTargets, weights);
    assert.equal(est.accounting, "tip_weighted_estimate");
    assert.equal(est.runnable_cases, 3);
    assert.equal(est.ignored_cases, 1);
    assert.deepEqual(est.missing_targets, ["app|test|smoke"]);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("summarizeReplay fails visibly on missing rows and separates Rust vs non-Rust slices", () => {
  const meta = {
    checkout: "/tmp/repo",
    rev: "HEAD",
    tip_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    oldest_parent_sha: "cccccccccccccccccccccccccccccccccccccccc",
    count: 2,
    package_name: "demo-crates",
    toolchain: {
      os: "linux",
      arch: "x64",
      rustc_host: "x86_64-unknown-linux-gnu",
      rustc_version: "rustc 1.98.0-nightly",
      cargo_version: "cargo 1.98.0-nightly",
      required_toolchain: "nightly-2026-07-03"
    },
    inventory_path: null,
    check_compilation: true,
    additional_readers: true
  };

  const makeRow = (sha, parent, touchesRust, featureChanged) => ({
    index: 1,
    sha,
    parent,
    subject: touchesRust ? "fix: rust edit" : "docs: readme",
    changed_files_count: 1,
    touches_rust: touchesRust,
    touches_cargo_lock: false,
    touches_cargo_toml: false,
    command: "cargo test --workspace --locked --exclude lib-b",
    cli_notes: [],
    exact: {
      eligible_packages_count: 2,
      selected_packages_count: 1,
      selected_packages: ["app"],
      configured_exclusions: [],
      configured_skip_substrings: [],
      narrowed_exclusions: ["lib-b"],
      exact_skip_count: 0,
      exact_skips: [],
      full_targets_count: 3,
      command_targets_count: 2,
      binary_only_targets_count: 1,
      full_harnesses_count: 2,
      command_harnesses_count: 1,
      binary_only_harnesses_count: 1,
      full_doctests_count: 1,
      command_doctests_count: 1,
      selected_target_ids: ["app|lib|app"],
      binary_only_target_ids: ["app|lib|app"]
    },
    tip_weighted_estimate: null,
    direct_reasons: {
      by_target: { FileChanged: 1 },
      by_tip_cases: null,
      selected_roots: []
    },
    additional_readers: {
      construct_count: 1,
      selected_tests: 1,
      no_change_tests: 0,
      top_constructs: [
        {
          class: "read",
          reason: "NameReferenced",
          link: "workspace",
          construct: "workspace_root()",
          tests: 1,
          alsoSelected: 1,
          noChange: 0
        }
      ]
    },
    fallback: null,
    graph_freshness: {
      mode: "refreshed",
      shards_traced: 2,
      shards_reused: 10,
      total_ms: 42
    },
    compilation: {
      full_compile_units: 10,
      narrowed_compile_units: 8,
      retained_root_count: 2,
      retained_root_feature_drift: 0,
      transitive_feature_lost_roots: featureChanged ? 1 : 0,
      transitive_feature_gained_roots: 0,
      missing_dep_roots: 0,
      extra_dep_roots: 0,
      feature_changed: featureChanged,
      sample_lost_features: featureChanged ? ["reqwest/gzip"] : [],
      sample_gained_features: []
    },
    safety: {
      direct_edited_roots: [],
      missed_edited_roots: [],
      missed_owner_crates: []
    }
  });

  assert.throws(
    () =>
      summarizeReplay({
        meta,
        rows: [
          makeRow(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            true,
            true
          )
        ],
        splitTasksAtTip: null
      }),
    /Missing replay rows/
  );

  const rows = [
    makeRow(
      "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      true,
      true
    ),
    makeRow(
      "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      "cccccccccccccccccccccccccccccccccccccccc",
      false,
      false
    )
  ];

  const summary = summarizeReplay({ meta, rows, splitTasksAtTip: null });
  assert.equal(summary.slices.all.commits, 2);
  assert.equal(summary.slices.rust_edits.commits, 1);
  assert.equal(summary.slices.non_rust_edits.commits, 1);
  assert.equal(summary.slices.all.compilation.feature_changed_commits, 1);
  assert.equal(summary.slices.all.tip_weighted_case_estimates, null);
  assert.equal(summary.external_corpora.optional, true);
  assert.equal(summary.external_corpora.status, "not_run");

  const csv = formatCsv(rows);
  assert.match(csv, /^sha,parent,subject,touches_rust,/);
  assert.equal(csv.trim().split("\n").length, 3);

  const md = formatMarkdownReport(summary);
  assert.match(md, /Exact inventories/);
  assert.match(md, /Compilation vs\. execution/);
  assert.match(md, /External corpora:\*\* Optional \(`not_run`/);

  // Empty non-Rust slice with tip-weighted estimates must format cleanly.
  const allRustMeta = { ...meta, count: 1 };
  const rustWithWeights = {
    ...rows[0],
    tip_weighted_estimate: {
      full: { accounting: "tip_weighted_estimate", runnable_cases: 10 },
      command: { accounting: "tip_weighted_estimate", runnable_cases: 6 },
      binary_only: { accounting: "tip_weighted_estimate", runnable_cases: 4 }
    }
  };
  const allRustSummary = summarizeReplay({
    meta: allRustMeta,
    rows: [rustWithWeights],
    splitTasksAtTip: null
  });
  assert.equal(allRustSummary.slices.non_rust_edits.tip_weighted_case_estimates.full_cases, 0);
  assert.match(formatMarkdownReport(allRustSummary), /Tip-weighted case estimates/);
});
