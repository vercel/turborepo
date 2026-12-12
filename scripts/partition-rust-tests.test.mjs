import assert from "node:assert/strict";
import test from "node:test";

import {
  SKIP,
  cargoShardArgs,
  cratesFromDryRun,
  parseShard,
  partitionCrates
} from "./partition-rust-tests.mjs";

const CRATES = [
  "turbo",
  "turbopath",
  "turborepo-cache",
  "turborepo-trace",
  "turborepo-trace-lang-js",
  "turborepo-trace-store",
  "wax"
];

test("reads excluded crates from the inferred test task dry run", () => {
  const dryRun = {
    tasks: [
      {
        taskId: "turborepo-crates#test",
        command:
          "cargo test --workspace --locked --exclude turbopath --exclude wax"
      }
    ]
  };
  assert.deepEqual(cratesFromDryRun(dryRun, CRATES), [
    "turbo",
    "turborepo-cache",
    "turborepo-trace",
    "turborepo-trace-lang-js",
    "turborepo-trace-store"
  ]);
});

test("runs all crates when the dry run adds no excludes", () => {
  const dryRun = {
    tasks: [
      {
        taskId: "turborepo-crates#test",
        command: "cargo test --workspace --locked"
      }
    ]
  };
  assert.deepEqual(cratesFromDryRun(dryRun, CRATES), CRATES);
});

test("returns no crates when turbo skipped the inferred test task", () => {
  assert.deepEqual(
    cratesFromDryRun(
      { tasks: [{ taskId: "turborepo-crates#test", command: "<NONEXISTENT>" }] },
      CRATES
    ),
    []
  );
  assert.deepEqual(cratesFromDryRun({ tasks: [] }, CRATES), []);
});

for (const total of [2, 3]) {
  test(`partitions every crate exactly once across ${total} shards`, () => {
    const shards = Array.from({ length: total }, (_, i) =>
      partitionCrates(CRATES, i + 1, total)
    );
    assert.deepEqual(shards.flat().sort(), [...CRATES].sort());
    assert.ok(shards[0].includes("turbo"));
    assert.ok(!shards[0].includes("turborepo-trace-lang-js"));
    assert.ok(!shards[0].includes("turborepo-trace"));
  });
}

test("skips empty shards and drops trace crates on Windows", () => {
  assert.equal(
    cargoShardArgs({ crates: ["wax"], shard: 2, total: 3, windows: false }),
    SKIP
  );
  assert.equal(
    cargoShardArgs({ crates: ["wax"], shard: 1, total: 3, windows: false }),
    "-p wax"
  );
  assert.equal(
    cargoShardArgs({
      crates: ["turbo", "turborepo-trace", "turborepo-trace-store", "wax"],
      shard: undefined,
      total: 1,
      windows: true
    }),
    "-p turbo -p wax"
  );
});

test("parses and validates --shard", () => {
  assert.deepEqual(parseShard([]), { shard: undefined, total: 1 });
  assert.deepEqual(parseShard(["--shard", "2/3"]), { shard: 2, total: 3 });
  assert.throws(() => parseShard(["--shard", "4/3"]));
  assert.throws(() => parseShard(["--shard", "0/3"]));
  assert.throws(() => parseShard(["--shard", "bad"]));
});
