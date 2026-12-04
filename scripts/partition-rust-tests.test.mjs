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

test("partitions every crate across shards exactly once and puts turbo on shard 1", () => {
  const s1 = partitionCrates(CRATES, 1, 3);
  const s2 = partitionCrates(CRATES, 2, 3);
  const s3 = partitionCrates(CRATES, 3, 3);

  assert.ok(s1.includes("turbo"));
  assert.deepEqual([...s1, ...s2, ...s3].sort(), [...CRATES].sort());
  // Heavy crates should not all land on one shard.
  assert.ok(!s1.includes("turborepo-trace-lang-js"));
  assert.ok(!s1.includes("turborepo-trace"));
});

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
