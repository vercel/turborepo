import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import {
  applyTipCaseWeights,
  buildSnapshotCliEnv,
  classifyCliTaskCommand,
  compareCompilationGraphs,
  csvEscape,
  expandExcludedPackages,
  extractCommandTargets,
  extractUnitGraphInventory,
  findMissedOwnerCrates,
  formatCsv,
  formatMarkdownReport,
  loadTipInventory,
  parseArgs,
  parseCargoTestCommand,
  parseRustToolchainChannel,
  parseWorkspaceTestConfig,
  prepareOutputDir,
  selectWorkspaceSelectionReport,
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

test("prepareOutputDir creates a fresh private directory and rejects existing paths and symlinks", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "replay-outdir-"));
  try {
    const checkoutDir = path.join(root, "checkout");
    const outsideDir = path.join(root, "outside");
    const outsideTarget = path.join(outsideDir, "host-file.txt");
    fs.mkdirSync(checkoutDir, { recursive: true });
    fs.mkdirSync(outsideDir, { recursive: true });
    fs.writeFileSync(outsideTarget, "original-content");

    const freshOut = path.join(root, "nested", "new-out");
    const created = prepareOutputDir(freshOut, checkoutDir);
    assert.equal(created.outDir, path.resolve(freshOut));
    assert.equal(created.reportsDir, path.join(path.resolve(freshOut), "reports"));
    assert.equal(fs.lstatSync(created.outDir).isDirectory(), true);
    assert.equal(fs.lstatSync(created.reportsDir).isDirectory(), true);
    if (process.platform !== "win32") {
      assert.equal(fs.lstatSync(created.outDir).mode & 0o777, 0o700);
      assert.equal(fs.lstatSync(created.reportsDir).mode & 0o777, 0o700);
    }

    const existingOut = path.join(checkoutDir, "planted-out");
    fs.mkdirSync(existingOut, { recursive: true });
    fs.symlinkSync(outsideTarget, path.join(existingOut, "summary.json"));
    assert.throws(
      () => prepareOutputDir(existingOut, checkoutDir),
      /Output directory already exists/
    );
    assert.equal(fs.readFileSync(outsideTarget, "utf8"), "original-content");

    const existingFile = path.join(root, "existing-file");
    fs.writeFileSync(existingFile, "x");
    assert.throws(
      () => prepareOutputDir(existingFile, checkoutDir),
      /Output directory already exists/
    );

    const liveSymlink = path.join(root, "live-link");
    fs.symlinkSync(outsideDir, liveSymlink);
    assert.throws(
      () => prepareOutputDir(liveSymlink, checkoutDir),
      /Output directory already exists \(symbolic link\)/
    );

    const danglingSymlink = path.join(root, "dangling-link");
    fs.symlinkSync(path.join(outsideDir, "does-not-exist"), danglingSymlink);
    assert.throws(
      () => prepareOutputDir(danglingSymlink, checkoutDir),
      /Output directory already exists \(symbolic link\)/
    );

    const checkoutSymlinkParent = path.join(checkoutDir, "linked-parent");
    fs.symlinkSync(outsideDir, checkoutSymlinkParent);
    assert.throws(
      () =>
        prepareOutputDir(
          path.join(checkoutSymlinkParent, "fresh-child"),
          checkoutDir
        ),
      /symbolic link inside the checkout/
    );
    assert.equal(fs.existsSync(path.join(outsideDir, "fresh-child")), false);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("csvEscape and formatCsv neutralize spreadsheet formulas while preserving JSON subjects", () => {
  assert.equal(csvEscape("fix: normal subject"), "fix: normal subject");
  assert.equal(csvEscape("fix: subject, with comma"), '"fix: subject, with comma"');
  assert.equal(csvEscape(42), "42");
  assert.equal(csvEscape(-5), "-5");
  assert.equal(csvEscape(null), "");
  assert.equal(csvEscape("=1+1"), "'=1+1");
  assert.equal(csvEscape("+SUM(A1:A2)"), "'+SUM(A1:A2)");
  assert.equal(csvEscape("-2+3"), "'-2+3");
  assert.equal(csvEscape("@SUM(1+1)"), "'@SUM(1+1)");
  assert.equal(csvEscape("  =1+1"), "'  =1+1");
  assert.equal(csvEscape("\u00a0+1+1"), "'\u00a0+1+1");
  assert.equal(csvEscape("\x00=1+1"), "'\x00=1+1");
  assert.equal(csvEscape("\t=1+1"), "'\t=1+1");
  assert.equal(csvEscape("\tplain"), "'\tplain");
  assert.equal(csvEscape("\r=1+1"), "\"'\r=1+1\"");
  assert.equal(csvEscape("\n@SUM(1,2)"), "\"'\n@SUM(1,2)\"");
  assert.equal(
    csvEscape('=HYPERLINK("https://evil.example", "click")'),
    '"\'=HYPERLINK(""https://evil.example"", ""click"")"'
  );

  const rawSubject = '=HYPERLINK("https://evil.example", "click")';
  const row = {
    sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    parent: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    subject: rawSubject,
    touches_rust: false,
    touches_cargo_lock: false,
    touches_cargo_toml: false,
    exact: {
      eligible_packages_count: 1,
      selected_packages_count: 0,
      configured_exclusions: [],
      narrowed_exclusions: [],
      full_targets_count: 1,
      command_targets_count: 0,
      binary_only_targets_count: 0,
      full_harnesses_count: 1,
      command_harnesses_count: 0,
      binary_only_harnesses_count: 0,
      full_doctests_count: 0,
      command_doctests_count: 0,
      exact_skip_count: 0
    },
    tip_weighted_estimate: null,
    compilation: null,
    fallback: null,
    graph_freshness: { mode: "reused", shards_traced: 0, shards_reused: 1 },
    additional_readers: null,
    safety: { missed_edited_roots: [], missed_owner_crates: [] }
  };

  const csv = formatCsv([row]);
  const dataLine = csv.trim().split("\n")[1];
  assert.match(
    dataLine,
    /^aaaaaaaaaa,bbbbbbbbbb,"'=HYPERLINK\(""https:\/\/evil\.example"", ""click""\)",false,/
  );
  assert.equal(row.subject, rawSubject);
});

test("compareCompilationGraphs keeps multiple versions of the same dependency distinct", () => {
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
        dependencies: [{ index: 2 }, { index: 3 }]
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
        pkg_id: "registry+https://github.com/rust-lang/crates.io-index#dep@1.0.0",
        target: {
          kind: ["lib"],
          name: "dep",
          src_path: "/cargo/dep-1.0.0/src/lib.rs"
        },
        mode: "build",
        features: ["default", "extra"],
        dependencies: []
      },
      {
        pkg_id: "registry+https://github.com/rust-lang/crates.io-index#dep@2.0.0",
        target: {
          kind: ["lib"],
          name: "dep",
          src_path: "/cargo/dep-2.0.0/src/lib.rs"
        },
        mode: "build",
        features: ["default", "extra"],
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
        dependencies: [{ index: 1 }, { index: 2 }]
      },
      {
        pkg_id: "registry+https://github.com/rust-lang/crates.io-index#dep@1.0.0",
        target: {
          kind: ["lib"],
          name: "dep",
          src_path: "/cargo/dep-1.0.0/src/lib.rs"
        },
        mode: "build",
        features: ["default"],
        dependencies: []
      },
      {
        pkg_id: "registry+https://github.com/rust-lang/crates.io-index#dep@2.0.0",
        target: {
          kind: ["lib"],
          name: "dep",
          src_path: "/cargo/dep-2.0.0/src/lib.rs"
        },
        mode: "build",
        features: ["default", "extra"],
        dependencies: []
      }
    ]
  };

  const diff = compareCompilationGraphs(fullGraph, narrowedGraph, repoRoot);
  assert.equal(diff.transitive_feature_lost_roots, 1);
  assert.equal(diff.feature_changed, true);
  assert.deepEqual(diff.sample_lost_features, ["dep/extra"]);
});

test("classifyCliTaskCommand scopes skip notes to the requested taskId", () => {
  const otherSkippedNotes = [
    "affected tests: no test of other#test is selected; it does not run",
    "affected tests: demo#test runs the tests of 1 of 2 crates"
  ];

  const running = classifyCliTaskCommand(
    "cargo test --workspace --locked --exclude lib-a",
    otherSkippedNotes,
    [],
    ["app", "lib-a"],
    "demo#test"
  );
  assert.equal(running.mode, "cargo");
  assert.deepEqual(running.parsedCommand.excluded, ["lib-a"]);

  const runningNoTaskId = classifyCliTaskCommand(
    "cargo test --workspace --locked --exclude lib-a",
    otherSkippedNotes,
    [],
    ["app", "lib-a"]
  );
  assert.equal(runningNoTaskId.mode, "cargo");

  const aggregateWithOtherSkipped = classifyCliTaskCommand(
    "<AGGREGATE>",
    ["affected tests: no test of other#test is selected; it does not run"],
    ["trace-a"],
    ["app", "lib-a"],
    "demo#test"
  );
  assert.equal(aggregateWithOtherSkipped.mode, "full_aggregate");
  assert.deepEqual(aggregateWithOtherSkipped.parsedCommand.excluded, ["trace-a"]);

  const selfSkipped = classifyCliTaskCommand(
    "<NONEXISTENT>",
    ["affected tests: no test of demo#test is selected; it does not run"],
    ["trace-a"],
    ["app", "lib-a"],
    "demo#test"
  );
  assert.equal(selfSkipped.mode, "skipped");
});

test("extractCommandTargets preserves selected_roots for <AGGREGATE> binary-only estimates", () => {
  const fullTargets = new Map([
    [
      "app|lib|app",
      {
        key: "app|lib|app",
        package: "app",
        kind: "lib",
        target: "app",
        src_path: "crates/app/src/lib.rs"
      }
    ],
    [
      "app|test|smoke",
      {
        key: "app|test|smoke",
        package: "app",
        kind: "test",
        target: "smoke",
        src_path: "crates/app/tests/smoke.rs"
      }
    ]
  ]);
  const { parsedCommand } = classifyCliTaskCommand(
    "<AGGREGATE>",
    [],
    [],
    ["app"],
    "demo#test"
  );
  const { commandTargets, binaryOnlyTargets } = extractCommandTargets(
    fullTargets,
    parsedCommand,
    {
      outcome: "selected",
      selected_roots: [{ path: "crates/app/src/lib.rs" }],
      unmapped_packages: []
    }
  );
  assert.deepEqual(
    commandTargets.map((t) => t.key),
    ["app|lib|app", "app|test|smoke"]
  );
  assert.deepEqual(
    binaryOnlyTargets.map((t) => t.key),
    ["app|lib|app"]
  );
});

test("summarizeReplay counts target-only narrowing in narrowed_commits", () => {
  const summary = summarizeReplay({
    meta: {
      checkout: "/tmp/repo",
      rev: "HEAD",
      tip_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      oldest_parent_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      count: 1,
      package_name: "demo",
      toolchain: { rustc_version: "rustc 1.98.0-nightly", cargo_version: "cargo 1.98.0-nightly" },
      inventory_path: null,
      check_compilation: true,
      additional_readers: false
    },
    rows: [
      {
        sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        parent: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        subject: "lib-only narrowing",
        touches_rust: true,
        touches_cargo_lock: false,
        touches_cargo_toml: false,
        command: "cargo test --workspace --locked --lib",
        exact: {
          eligible_packages_count: 1,
          selected_packages_count: 1,
          selected_packages: ["app"],
          configured_exclusions: [],
          narrowed_exclusions: [],
          exact_skip_count: 0,
          full_targets_count: 2,
          command_targets_count: 1,
          binary_only_targets_count: 1,
          full_harnesses_count: 2,
          command_harnesses_count: 1,
          binary_only_harnesses_count: 1,
          full_doctests_count: 0,
          command_doctests_count: 0
        },
        tip_weighted_estimate: null,
        direct_reasons: { by_target: {}, by_tip_cases: null, selected_roots: [] },
        additional_readers: null,
        fallback: null,
        graph_freshness: { mode: "reused", shards_traced: 0, shards_reused: 1 },
        compilation: {
          full_compile_units: 10,
          narrowed_compile_units: 6,
          feature_changed: false
        },
        safety: {
          direct_edited_roots: [],
          missed_edited_roots: [],
          missed_owner_crates: []
        }
      }
    ],
    splitTasksAtTip: null
  });
  assert.equal(summary.slices.all.compilation.narrowed_commits, 1);
  assert.equal(summary.slices.rust_edits.compilation.narrowed_commits, 1);
});

test("findMissedOwnerCrates includes workspace-root packages and uses longest-prefix ownership", () => {
  const missedRoot = findMissedOwnerCrates({
    eligiblePackages: ["root-pkg", "sub-pkg"],
    memberDirByName: new Map([
      ["root-pkg", ""],
      ["sub-pkg", "crates/sub"]
    ]),
    changedFiles: ["src/helper.rs"],
    targets: [
      { package: "root-pkg", src_path: "src/lib.rs" },
      { package: "sub-pkg", src_path: "crates/sub/src/lib.rs" }
    ],
    selectedPackages: []
  });
  assert.deepEqual(missedRoot, ["root-pkg"]);

  const editedNestedOnly = findMissedOwnerCrates({
    eligiblePackages: ["root-pkg", "sub-pkg"],
    memberDirByName: new Map([
      ["root-pkg", "."],
      ["sub-pkg", "crates/sub"]
    ]),
    changedFiles: ["crates/sub/src/lib.rs"],
    targets: [
      { package: "root-pkg", src_path: "src/lib.rs" },
      { package: "sub-pkg", src_path: "crates/sub/src/lib.rs" }
    ],
    selectedPackages: ["sub-pkg"]
  });
  assert.deepEqual(editedNestedOnly, []);
});

test("buildSnapshotCliEnv pins TURBO_SCM_HEAD and overrides inherited CI values", () => {
  const env = buildSnapshotCliEnv(
    {
      PATH: "/usr/bin",
      TURBO_SCM_BASE: "origin/main",
      TURBO_SCM_HEAD: "ffffffffffffffffffffffffffffffffffffffff"
    },
    {
      parentSha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      reportFile: "/tmp/reports/aaa.report.jsonl"
    }
  );
  assert.equal(env.TURBO_SCM_BASE, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
  assert.equal(env.TURBO_SCM_HEAD, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
  assert.equal(
    env.TURBO_TRACE_CARGO_SELECTION_REPORT,
    "/tmp/reports/aaa.report.jsonl"
  );
  assert.equal(env.TURBO_TELEMETRY_DISABLED, "1");
});

test("selectWorkspaceSelectionReport matches the target workspace in multi-workspace JSONL files", () => {
  const reportA = {
    schema: "turbotrace-cargo-selection-report",
    outcome: "selected",
    workspace_members: ["app", "lib-a"],
    workspace_member_ids: ["path+file:///repo/app#0.1.0", "path+file:///repo/lib-a#0.1.0"],
    selected_roots: [{ path: "crates/app/src/lib.rs" }]
  };
  const reportB = {
    schema: "turbotrace-cargo-selection-report",
    outcome: "fallback",
    workspace_members: ["other-ws"],
    workspace_member_ids: ["path+file:///repo/other#0.1.0"],
    fallback: { kind: "no_changes" }
  };
  const jsonl = `${JSON.stringify(reportA)}\n${JSON.stringify(reportB)}\n`;

  const matched = selectWorkspaceSelectionReport(jsonl, {
    memberIds: ["path+file:///repo/app#0.1.0", "path+file:///repo/lib-a#0.1.0"],
    memberNames: ["app", "lib-a"],
    reportPath: "test.report.jsonl"
  });
  assert.equal(matched.outcome, "selected");
  assert.deepEqual(matched.workspace_members, ["app", "lib-a"]);

  assert.throws(
    () =>
      selectWorkspaceSelectionReport(JSON.stringify(reportB), {
        memberIds: ["path+file:///repo/app#0.1.0"],
        memberNames: ["app"],
        reportPath: "wrong.report.jsonl"
      }),
    /No Cargo selection report matched workspace members/
  );
});
