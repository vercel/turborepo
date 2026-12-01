#!/usr/bin/env node

// Prints the `cargo test` arguments that run the Rust tests of a change, for
// the `turborepo-crates#test` task:
//
//   turbo run test --filter=turborepo-crates -- $(node scripts/select-rust-tests.mjs)
//
// `turbo trace affected` selects test crate roots (`crates/a/src/lib.rs`,
// `crates/a/tests/b.rs`). The task runs `cargo test --workspace`, so the
// selection becomes `--exclude <package>` for every crate without a selected
// test. A crate with one selected test runs all of its tests.
//
// With `--shard 1/2` or `--shard 2/2` the selected crates are split in two:
// the first shard is `turbo`, whose integration tests take the longest, and
// the second is every other crate.
//
// Prints `skip` when the shard has no selected crate. `turbo trace` does not
// support Windows yet, so every crate is selected there.

import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

export const SKIP = "skip";

// The crate that gets a shard of its own.
const LONGEST = "turbo";

// `turbo trace` is Unix-only, and the tests of its crates assume Unix
// (symbolic links, file modes, `/` paths).
const UNIX_ONLY = /^turborepo-trace/;

// The crates the selection names. `undefined`: it cannot be narrowed, and
// every crate runs.
export function selectedCrates(selection, crates) {
  const selected = new Set();
  // A task whose tests the selection does not list has to run whole.
  for (const task of selection.uncoveredTasks?.items ?? []) {
    if (crates.has(task.package)) {
      selected.add(task.package);
    }
  }
  for (const item of selection.affectedTests.items) {
    if (item.framework !== "cargo-test") {
      continue;
    }
    if (
      item.reason?.__typename === "AllTestsChanged" ||
      !crates.has(item.package)
    ) {
      return undefined;
    }
    selected.add(item.package);
  }
  return selected;
}

// The arguments for one shard. `crates`: every crate of the workspace.
// `excluded`: the crates the task's own command excludes. `selected`: the
// crates to run, or `undefined` for all. `shard`: 1 or 2, or `undefined` for
// no split.
export function cargoTestArgs({ crates, excluded, selected, shard, windows }) {
  const run = [...crates].filter(
    (name) =>
      !excluded.has(name) &&
      (selected === undefined || selected.has(name)) &&
      !(windows && UNIX_ONLY.test(name)) &&
      (shard === undefined || (shard === 1) === (name === LONGEST))
  );
  if (run.length === 0) {
    return SKIP;
  }
  const keep = new Set(run);
  return [...crates]
    .filter((name) => !keep.has(name) && !excluded.has(name))
    .sort()
    .flatMap((name) => ["--exclude", name])
    .join(" ");
}

// The crates that the command of `turborepo-crates#test` excludes itself.
export function taskExcludes(turboJson) {
  const task = turboJson.indexOf('"turborepo-crates#test"');
  const start = task < 0 ? -1 : turboJson.indexOf('"command"', task);
  if (start < 0) {
    throw new Error("turbo.json has no command for turborepo-crates#test");
  }
  const command = turboJson.slice(start, turboJson.indexOf("]", start));
  return new Set(
    [...command.matchAll(/"--exclude",\s*"([^"]+)"/g)].map((match) => match[1])
  );
}

function parseShard(argv) {
  const at = argv.indexOf("--shard");
  if (at < 0) {
    return undefined;
  }
  const match = /^([12])\/2$/.exec(argv[at + 1] ?? "");
  if (!match) {
    throw new Error("--shard takes 1/2 or 2/2");
  }
  return Number(match[1]);
}

function main() {
  const root = process.cwd();
  const turbo = (args, env = {}) =>
    JSON.parse(
      execFileSync("turbo", args, {
        encoding: "utf8",
        env: { ...process.env, ...env },
        maxBuffer: 1 << 28,
        stdio: ["ignore", "pipe", "inherit"]
      })
    );
  const shard = parseShard(process.argv.slice(2));
  const windows = process.platform === "win32";

  // A crate is a package with a manifest. The root holds the workspace's.
  const crates = new Set(
    turbo(["ls", "--output", "json"])
      .packages.items.filter(
        (pkg) => pkg.path !== "" && existsSync(join(root, pkg.path, "Cargo.toml"))
      )
      .map((pkg) => pkg.name)
  );
  const excluded = taskExcludes(readFileSync(join(root, "turbo.json"), "utf8"));

  let selected;
  if (!windows) {
    try {
      selected = selectedCrates(
        turbo(["trace", "affected", "--tests", "cargo-test", "--json"], {
          TURBO_EXPERIMENTAL_TRACE: "1"
        }),
        crates
      );
    } catch (error) {
      // Without a selection every test runs.
      console.error(`::warning::No Rust test selection: ${error.message}`);
    }
  }
  const count = selected === undefined ? "all" : selected.size;
  console.error(`Selected ${count} of ${crates.size} crates.`);
  console.log(cargoTestArgs({ crates, excluded, selected, shard, windows }));
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  main();
}
