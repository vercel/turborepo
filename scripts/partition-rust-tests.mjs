#!/usr/bin/env node

// Partitions the crates selected by the inferred `turborepo-crates#test` task
// across CI shards without `cargo-nextest`:
//
//   node scripts/partition-rust-tests.mjs --shard 1/3
//
// On macOS and Linux, asks `turbo run test --filter=turborepo-crates --dry=json`
// which crates the change can affect (using Turborepo's built-in `turbo trace`
// narrowing on the inferred Cargo workspace test task). On Windows, where
// `turbo trace` is not supported yet, runs every workspace crate except the
// Unix-only `turborepo-trace*` crates.
//
// Prints `-p <crate> ...` for `turborepo-crates#test:shard`, or `skip` when
// the shard has no selected crate.

import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

export const SKIP = "skip";

// `turbo trace` is not supported on Windows yet, and its crates' tests assume
// Unix (symbolic links, file modes, `/` paths).
const UNIX_ONLY = /^turborepo-trace/;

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
export function cratesFromDryRun(dryRun, allCrates) {
  const task = (dryRun.tasks ?? []).find(
    (item) => item.taskId === "turborepo-crates#test"
  );
  if (!task || !task.command || task.command === "<NONEXISTENT>") {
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

export function cargoShardArgs({ crates, shard, total, windows }) {
  const runnable = windows
    ? crates.filter((name) => !UNIX_ONLY.test(name))
    : crates;
  const assigned =
    shard === undefined ? [...runnable].sort() : partitionCrates(runnable, shard, total);
  if (assigned.length === 0) {
    return SKIP;
  }
  return assigned.flatMap((name) => ["-p", name]).join(" ");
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

function main() {
  const root = process.cwd();
  const turbo = (args) =>
    JSON.parse(
      execFileSync("turbo", args, {
        encoding: "utf8",
        maxBuffer: 1 << 28,
        stdio: ["ignore", "pipe", "inherit"]
      })
    );
  const { shard, total } = parseShard(process.argv.slice(2));
  const windows = process.platform === "win32";

  const allCrates = turbo(["ls", "--output", "json"])
    .packages.items.filter(
      (pkg) => pkg.path !== "" && existsSync(join(root, pkg.path, "Cargo.toml"))
    )
    .map((pkg) => pkg.name)
    .sort();

  let selected = allCrates;
  if (!windows) {
    try {
      const dryRun = turbo([
        "run",
        "test",
        "--filter=turborepo-crates",
        "--dry=json"
      ]);
      selected = cratesFromDryRun(dryRun, allCrates);
    } catch (error) {
      console.error(
        `::warning::Falling back to all crates (${error.message})`
      );
    }
  }

  const args = cargoShardArgs({ crates: selected, shard, total, windows });
  const count = args === SKIP ? 0 : args.split(" ").length / 2;
  console.error(
    `Selected ${selected.length} of ${allCrates.length} crates; shard ${shard ?? 1}/${total} runs ${count}.`
  );
  console.log(args);
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  main();
}
