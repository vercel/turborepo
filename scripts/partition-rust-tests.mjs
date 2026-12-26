#!/usr/bin/env node

// Partitions the crates selected by the inferred `turborepo-crates#test` task
// across CI shards without `cargo-nextest`:
//
//   node scripts/partition-rust-tests.mjs --shard 1/3
//
// Ask the inferred Cargo workspace test task which crates the change can
// affect. GitHub Actions prints shard arguments; Vercel CI uses --run.
//
// Prints one argument list per Cargo invocation for `turborepo-crates#test:shard`,
// or `skip` when the shard has no selected crate.

import { execFileSync, spawnSync } from "node:child_process";
import { pathToFileURL } from "node:url";

export const SKIP = "skip";

// Temporarily pause experimental `turbo trace` tests in CI, not the separate
// `turbo-trace` crate used by `turbo query` and `turbo boundaries`.
const TRACE_CRATE = /^turborepo-trace(?:-|$)/;

// Relative test-execution weights (seconds measured on macOS CI) so shards
// balance heavy crates instead of putting all slow crates on one runner.
// When selected, `turbo` has the highest weight, so shard 1 seeds the
// Cargo library cache with the CLI dependency graph.
const CRATE_WEIGHTS = new Map([
  ["turbo", 190],
  ["turborepo-trace-lang-js", 150],
  ["turborepo-trace", 130],
  ["turborepo-trace-store", 100],
  ["turborepo-trace-lang-go", 40],
  ["turborepo-trace-lang-rust", 40],
  ["turborepo-trace-testkit", 35],
  ["turborepo-process", 30],
  ["turborepo-trace-tasks", 16],
  ["turborepo-trace-core", 15],
  ["turborepo-setup-catalog", 14],
  ["turborepo-cli", 13],
  ["turborepo-cache", 8],
  ["turborepo-scm", 7],
  ["turborepo-api-client", 6],
  ["turborepo-lsp", 5]
]);

const DEFAULT_WEIGHT = 2;

// Extracts the crates that `turborepo-crates#test` will run from
// `turbo run test --filter=turborepo-crates --dry=json`.
function workspaceTask(dryRun) {
  return (dryRun.tasks ?? []).find(
    (item) => item.taskId === "turborepo-crates#test"
  );
}

export function cratesFromDryRun(dryRun, allCrates) {
  const task = workspaceTask(dryRun);
  if (
    !task?.command ||
    task.command === "<NONEXISTENT>" ||
    task.command === "<OPT OUT>"
  ) {
    return [];
  }
  const tokens = task.command.split(/\s+/);
  const excluded = new Set();
  for (let i = 0; i < tokens.length; i += 1) {
    if (tokens[i] === "--exclude" && i + 1 < tokens.length) {
      excluded.add(tokens[i + 1]);
      i += 1;
    } else if (tokens[i].startsWith("--exclude=")) {
      excluded.add(tokens[i].slice("--exclude=".length));
    }
  }
  return [...allCrates].filter((name) => !excluded.has(name)).sort();
}

// Greedy longest-processing-time-first partitioning across `total` shards.
// Returns the sorted crate list assigned to 1-based `shard`.
export function partitionCrates(crates, shard, total) {
  const weights = new Array(total).fill(0);
  const buckets = Array.from({ length: total }, () => []);
  const sorted = [...crates].sort((a, b) => {
    const diff =
      (CRATE_WEIGHTS.get(b) ?? DEFAULT_WEIGHT) -
      (CRATE_WEIGHTS.get(a) ?? DEFAULT_WEIGHT);
    return diff !== 0 ? diff : a.localeCompare(b);
  });
  for (const name of sorted) {
    let best = 0;
    for (let i = 1; i < total; i += 1) {
      if (weights[i] < weights[best]) {
        best = i;
      }
    }
    buckets[best].push(name);
    weights[best] += CRATE_WEIGHTS.get(name) ?? DEFAULT_WEIGHT;
  }
  return buckets[shard - 1].sort();
}

// Cargo unifies features across the workspace. Selecting a package with -p
// can otherwise compile out tests enabled by a member on another shard.
export function workspaceFeatures(packages, graph) {
  if (graph.version !== 1 || !graph.roots.length) {
    throw new Error("Expected a Cargo unit graph with workspace roots");
  }
  const names = new Map(packages.map(({ id, name }) => [id, name]));
  const features = new Map();
  for (const index of graph.roots) {
    const unit = graph.units[index];
    const name = names.get(unit.pkg_id);
    if (!name) throw new Error(`Unknown workspace package: ${unit.pkg_id}`);
    const flags = unit.features
      .filter((f) => f !== "default")
      .sort()
      .map((feature) => {
        if (!/^[a-zA-Z0-9_+.-]+$/.test(feature)) {
          throw new Error(`Unsupported Cargo feature: ${feature}`);
        }
        return `--features=${name}/${feature}`;
      });
    if (
      features.has(name) &&
      features.get(name).join(" ") !== flags.join(" ")
    ) {
      throw new Error(`Cargo roots of ${name} have different feature sets`);
    }
    features.set(name, flags);
  }
  return features;
}

// On Windows the CLI alone took 255s versus ~30s of tests on each other
// runner. Move expensive suites to those runners. Libtest matches substrings;
// shard 1 keeps the complement, including newly added suites.
const WINDOWS_CLI_GROUPS = [
  [], // Shard 1 runs everything not explicitly assigned below.
  ["cargo_workspace_test::", "affected_test::", "query_test::"],
  ["go_workspace_test::", "watch_test::", "uv_workspace_test::", "prune_test::"]
];

function targetNames(names) {
  return Array.isArray(names) && names.length && names.every(isTargetName)
    ? [...new Set(names)].sort()
    : undefined;
}

function cargoInvocations({
  crates,
  shard,
  total,
  binaries,
  libraries,
  features,
  platform
}) {
  const runnable = crates.filter((name) => !TRACE_CRATE.test(name));
  const assigned =
    shard === undefined
      ? [...runnable].sort()
      : partitionCrates(runnable, shard, total);
  // Cargo applies --test to every package in an invocation. Keep full crates
  // separate so they still run unit tests, examples, and doctests.
  const full = [];
  const filtered = [];
  const lib = [];
  const doc = [];
  const splitCli =
    platform === "win32" &&
    total === WINDOWS_CLI_GROUPS.length &&
    shard !== undefined &&
    runnable.includes("turbo") &&
    libraries?.turbo === undefined &&
    (targetNames(binaries?.turbo)?.includes("cli") ?? true);
  if (splitCli && !assigned.includes("turbo")) assigned.push("turbo");
  for (const crate of assigned) {
    const args = ["-p", crate, ...(features?.get(crate) ?? [])];
    const names = binaries?.[crate];
    if (splitCli && crate === "turbo") {
      // Only the original owner runs unit tests and other integration targets.
      const targets = shard === 1 ? targetNames(names) : ["cli"];
      for (const target of targets ?? []) args.push("--test", target);
      const group = shard - 1;
      args.push("--", ...WINDOWS_CLI_GROUPS[group]);
      // If filters overlap, the first matching group owns the test.
      const exclude =
        shard === 1 ? WINDOWS_CLI_GROUPS : WINDOWS_CLI_GROUPS.slice(0, group);
      for (const pattern of exclude.flat()) args.push("--skip", pattern);
      filtered.push(args);
      continue;
    }
    const library = libraries?.[crate];
    if (library !== undefined) {
      if (names !== undefined || typeof library?.doctests !== "boolean") {
        full.push(...args);
      } else {
        lib.push(...args);
        if (library.doctests) doc.push(...args);
      }
      continue;
    }
    const targets = targetNames(names);
    if (!targets) {
      full.push(...args);
      continue;
    }
    // A target name in one package may also exist in another. Do not
    // select the other package's binary by combining their filters.
    for (const name of targets) args.push("--test", name);
    filtered.push(args);
  }
  // Cargo forbids combining --doc with --lib. Batch each kind separately.
  if (lib.length) filtered.push([...lib, "--lib"]);
  if (doc.length) filtered.push([...doc, "--doc"]);
  const invocations = [full, ...filtered].filter((args) => args.length);
  // The CLI suite also contains non-trace tests. Keep those running.
  for (const args of invocations) {
    if (
      args.some((arg, i) => arg === "-p" && args[i + 1] === "turbo") &&
      (!args.includes("--test") || args.includes("cli"))
    ) {
      if (!args.includes("--")) args.push("--");
      args.push(
        "--skip",
        "experimental_trace_test::",
        "--skip",
        "trace_task_definitions_test::"
      );
    }
  }
  return invocations;
}

export function cargoShardArgs(selection) {
  return formatArgs(cargoInvocations(selection));
}

function formatArgs(invocations) {
  return invocations.map((args) => args.join(" ")).join("\n") || SKIP;
}

// The workflow passes space-separated arguments. Keep unfamiliar names at
// package granularity rather than splitting them or treating them as globs.
function isTargetName(name) {
  return typeof name === "string" && /^[a-zA-Z0-9_][a-zA-Z0-9_-]*$/.test(name);
}

export function parseShard(argv) {
  const at = argv.indexOf("--shard");
  if (at < 0) {
    return { shard: undefined, total: 1 };
  }
  const match = /^([1-9]\d*)\/([1-9]\d*)$/.exec(argv[at + 1] ?? "");
  if (!match) {
    throw new Error("--shard takes K/N (for example 1/3)");
  }
  const shard = Number(match[1]);
  const total = Number(match[2]);
  if (shard > total) {
    throw new Error(`--shard index ${shard} exceeds total ${total}`);
  }
  return { shard, total };
}

export function selectionFromDryRun(dryRun, allCrates) {
  const definition = workspaceTask(dryRun)?.resolvedTaskDefinition;
  return {
    crates: cratesFromDryRun(dryRun, allCrates),
    binaries: definition?.cargoTestBinaries,
    libraries: definition?.cargoTestLibraries
  };
}

function main() {
  const turbo = (args) =>
    JSON.parse(
      execFileSync("turbo", args, {
        encoding: "utf8",
        maxBuffer: 1 << 28,
        stdio: ["ignore", "pipe", "inherit"]
      })
    );
  const { shard, total } = parseShard(process.argv.slice(2));

  const cargo = (...args) => turbo(["exec", "--", "cargo", ...args]);
  const { packages } = cargo(
    "metadata",
    "--locked",
    "--format-version=1",
    "--no-deps"
  );
  const allCrates = packages.map((pkg) => pkg.name).sort();
  const features = workspaceFeatures(
    packages,
    cargo(
      "test",
      "--workspace",
      "--locked",
      "-Zunstable-options",
      "--unit-graph"
    )
  );

  let selected = { crates: allCrates };
  try {
    const dryRun = turbo([
      "run",
      "test",
      "--filter=turborepo-crates",
      "--dry=json"
    ]);
    selected = selectionFromDryRun(dryRun, allCrates);
  } catch (error) {
    console.error(`::warning::Falling back to all crates (${error.message})`);
  }

  const invocations = cargoInvocations({
    ...selected,
    shard,
    total,
    features,
    platform: process.platform
  });
  const flags = invocations.flat();
  const count = new Set(flags.filter((_, i) => flags[i - 1] === "-p")).size;
  const tests = flags.filter((arg) => arg === "--test").length;
  console.error(
    `Selected ${selected.crates.length} of ${allCrates.length} crates; shard ${shard ?? 1}/${total} runs ${count}.` +
      (tests ? ` Filtered by ${tests} integration target names.` : "")
  );
  if (!process.argv.includes("--run")) {
    console.log(formatArgs(invocations));
    return;
  }
  for (const args of invocations) {
    const result = spawnSync(
      "turbo",
      ["run", "turborepo-crates#test:shard", "--", ...args],
      { stdio: "inherit" }
    );
    if (result.error) throw result.error;
    if (result.status !== 0) process.exitCode = result.status ?? 1;
  }
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  main();
}
