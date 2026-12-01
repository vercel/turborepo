import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

import {
  SKIP,
  cargoTestArgs,
  selectedCrates,
  taskExcludes
} from "./select-rust-tests.mjs";

const CRATES = new Set([
  "turbo",
  "turbopath",
  "turborepo-lsp",
  "turborepo-trace",
  "turborepo-trace-core",
  "wax"
]);
const EXCLUDED = new Set(["turborepo-lsp"]);

function selection(items, uncovered = []) {
  return {
    affectedTests: {
      items: items.map(([path, pkg, reason = "FileChanged"]) => ({
        path,
        package: pkg,
        framework: "cargo-test",
        reason: { __typename: reason }
      }))
    },
    uncoveredTasks: { items: uncovered }
  };
}

const args = (options) =>
  cargoTestArgs({ crates: CRATES, excluded: EXCLUDED, ...options });

test("selects the crates of the selected tests", () => {
  const selected = selectedCrates(
    selection([
      ["crates/turborepo-wax/src/lib.rs", "wax"],
      ["crates/turborepo/tests/query.rs", "turbo"],
      ["crates/turborepo/tests/run.rs", "turbo"]
    ]),
    CRATES
  );
  assert.deepEqual([...selected].sort(), ["turbo", "wax"]);
});

test("selects a crate whose task must run whole", () => {
  const selected = selectedCrates(
    selection(
      [],
      [
        { task: "wax#test", package: "wax" },
        { task: "web#test", package: "web" }
      ]
    ),
    CRATES
  );
  assert.deepEqual([...selected], ["wax"]);
});

test("ignores the tests of other frameworks", () => {
  const mixed = selection([["crates/turborepo-wax/src/lib.rs", "wax"]]);
  mixed.affectedTests.items.push({
    path: "packages/web/a.test.ts",
    package: "web",
    framework: "jest",
    reason: { __typename: "FileChanged" }
  });
  assert.deepEqual([...selectedCrates(mixed, CRATES)], ["wax"]);
});

test("does not narrow a selection it cannot place", () => {
  assert.equal(
    selectedCrates(
      selection([["crates/turborepo-wax/src/lib.rs", "wax", "AllTestsChanged"]]),
      CRATES
    ),
    undefined
  );
  assert.equal(
    selectedCrates(selection([["elsewhere/src/lib.rs", "elsewhere"]]), CRATES),
    undefined
  );
});

test("excludes the crates without a selected test", () => {
  assert.equal(
    args({ selected: new Set(["wax", "turbopath"]) }),
    "--exclude turbo --exclude turborepo-trace --exclude turborepo-trace-core"
  );
});

test("excludes nothing when every crate runs", () => {
  assert.equal(args({ selected: undefined }), "");
});

test("skips when no crate is selected", () => {
  assert.equal(args({ selected: new Set() }), SKIP);
  // The task's command excludes this one itself.
  assert.equal(args({ selected: new Set(["turborepo-lsp"]) }), SKIP);
});

test("gives turbo a shard of its own", () => {
  const selected = new Set(["turbo", "wax"]);
  assert.equal(
    args({ selected, shard: 1 }),
    "--exclude turbopath --exclude turborepo-trace --exclude \
turborepo-trace-core --exclude wax"
  );
  assert.equal(
    args({ selected, shard: 2 }),
    "--exclude turbo --exclude turbopath --exclude turborepo-trace --exclude \
turborepo-trace-core"
  );
  assert.equal(args({ selected: new Set(["wax"]), shard: 1 }), SKIP);
  assert.equal(args({ selected: new Set(["turbo"]), shard: 2 }), SKIP);
});

test("runs every crate but those of turbo trace on Windows", () => {
  assert.equal(
    args({ selected: undefined, windows: true }),
    "--exclude turborepo-trace --exclude turborepo-trace-core"
  );
  assert.equal(
    args({ selected: undefined, windows: true, shard: 2 }),
    "--exclude turbo --exclude turborepo-trace --exclude turborepo-trace-core"
  );
});

test("reads the crates that the task's command excludes", () => {
  const turboJson = readFileSync(
    new URL("../turbo.json", import.meta.url),
    "utf8"
  );
  assert.deepEqual(
    [...taskExcludes(turboJson)].sort(),
    ["turborepo-lsp", "turborepo-napi", "turborepo-schema-gen"]
  );
  assert.throws(() => taskExcludes("{}"));
});
