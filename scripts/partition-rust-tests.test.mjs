import assert from "node:assert/strict";
import test from "node:test";

import {
  SKIP,
  workspaceFeatures,
  selectionFromDryRun,
  cargoShardArgs,
  cratesFromDryRun,
  parseShard,
  partitionCrates
} from "./partition-rust-tests.mjs";

const CLI_FILTER =
  "-- --skip experimental_trace_test:: --skip trace_task_definitions_test::";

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

test("skips every shard when no Cargo tests are affected", () => {
  const crates = cratesFromDryRun(
    { tasks: [{ taskId: "turborepo-crates#test", command: "<OPT OUT>" }] },
    CRATES
  );
  for (const shard of [1, 2, 3]) {
    assert.equal(cargoShardArgs({ crates, shard, total: 3 }), SKIP);
  }
});

test("returns no crates when turbo skipped the inferred test task", () => {
  assert.deepEqual(
    cratesFromDryRun(
      {
        tasks: [{ taskId: "turborepo-crates#test", command: "<NONEXISTENT>" }]
      },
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

test("CI pauses experimental trace suites before partitioning, not query or boundaries", () => {
  const crates = [...CRATES, "turbo-trace"];
  const all = cargoShardArgs({ crates });
  assert.equal(
    all,
    `-p turbo -p turbo-trace -p turbopath -p turborepo-cache -p wax ${CLI_FILTER}`
  );
  const shards = [1, 2, 3].map((shard) =>
    cargoShardArgs({ crates, shard, total: 3 })
  );
  assert.equal(shards[0], `-p turbo ${CLI_FILTER}`);
  assert.deepEqual(
    shards
      .slice(1)
      .flatMap((line) =>
        line
          .split("-p ")
          .slice(1)
          .map((name) => name.trim())
      )
      .sort(),
    ["turbo-trace", "turbopath", "turborepo-cache", "wax"]
  );
  assert.equal(
    cargoShardArgs({ crates: ["turborepo-trace", "turborepo-trace-lang-js"] }),
    SKIP
  );
  assert.equal(cargoShardArgs({ crates: ["wax"], shard: 2, total: 3 }), SKIP);
});

test("Windows splits only the CLI suite, keeping other tests and features", () => {
  const shards = (options = {}) =>
    [1, 2, 3].map((shard) =>
      cargoShardArgs({
        platform: "win32",
        shard,
        total: 3,
        crates: ["turbo", "other"],
        features: new Map([["turbo", ["--features=turbo/rustls-tls"]]]),
        ...options
      })
    );
  const [first, second, third] = shards();
  const pkg = "-p turbo --features=turbo/rustls-tls";
  assert.ok(first.startsWith(`${pkg} -- `));
  assert.ok(second.startsWith(`-p other\n${pkg} --test cli -- `));
  assert.ok(third.startsWith(`${pkg} --test cli -- `));
  for (const args of [first, second, third]) {
    assert.ok(args.includes("--skip experimental_trace_test::"));
  }
  assert.ok(first.includes("--skip cargo_workspace_test::"));
  assert.ok(first.includes("--skip go_workspace_test::"));
  assert.ok(second.includes(" -- cargo_workspace_test::"));
  assert.ok(third.includes(" -- go_workspace_test::"));
  assert.ok(third.includes("--skip cargo_workspace_test::"));
  const selected = shards({ binaries: { turbo: ["cli", "other"] } });
  assert.ok(selected[0].includes("--test cli --test other"));
  assert.ok(selected.slice(1).every((args) => !args.includes("--test other")));
  assert.deepEqual(shards({ binaries: { turbo: ["other"] } }), [
    `${pkg} --test other`,
    "-p other",
    SKIP
  ]);
  assert.deepEqual(shards({ crates: ["other"] }), ["-p other", SKIP, SKIP]);
});

test("only passes the integration targets owned by this shard", () => {
  const task = {
    taskId: "turborepo-crates#test",
    command: "cargo test --workspace --locked --exclude wax",
    resolvedTaskDefinition: {
      cargoTestBinaries: { turbo: ["watch", "affected"], wax: ["excluded"] }
    }
  };
  const dry = { tasks: [task] };
  const crates = ["turbo", "turborepo-cache", "wax"];
  const shard = (index, total) =>
    cargoShardArgs({
      ...selectionFromDryRun(dry, crates),
      shard: index,
      total
    });
  assert.equal(shard(1, 2), "-p turbo --test affected --test watch");
  assert.equal(shard(2, 2), "-p turborepo-cache");
  // --test would silently suppress the other crate's unit tests and doctests.
  assert.equal(
    shard(1, 1),
    "-p turborepo-cache\n-p turbo --test affected --test watch"
  );
  task.resolvedTaskDefinition.cargoTestBinaries["turborepo-cache"] = [
    "watch",
    "roundtrip"
  ];
  assert.equal(
    shard(1, 1),
    "-p turbo --test affected --test watch\n-p turborepo-cache --test roundtrip --test watch"
  );
  delete task.resolvedTaskDefinition;
  assert.equal(shard(1, 2), `-p turbo ${CLI_FILTER}`);
});

test("library-only packages keep doctests and features without filtering other packages", () => {
  const task = {
    taskId: "turborepo-crates#test",
    command: "cargo test --workspace --locked",
    resolvedTaskDefinition: {
      cargoTestLibraries: { a: { doctests: true }, b: { doctests: false } },
      cargoTestBinaries: { c: ["smoke"] }
    }
  };
  const selected = selectionFromDryRun({ tasks: [task] }, ["a", "b", "c", "d"]);
  const features = new Map([["a", ["--features=a/extra"]]]);
  assert.equal(
    cargoShardArgs({ ...selected, features }),
    [
      "-p d",
      "-p c --test smoke",
      "-p a --features=a/extra -p b --lib",
      "-p a --features=a/extra --doc"
    ].join("\n")
  );
});

test("conflicting or incomplete library filters run the full package", () => {
  const crates = ["a"];
  assert.equal(cargoShardArgs({ crates, libraries: { a: {} } }), "-p a");
  assert.equal(
    cargoShardArgs({
      crates,
      libraries: { a: { doctests: false } },
      binaries: { a: ["smoke"] }
    }),
    "-p a"
  );
});

test("each Cargo invocation keeps the workspace features of its test roots", () => {
  const packages = [
    { id: "a", name: "server" },
    { id: "b", name: "http" }
  ];
  const graph = {
    version: 1,
    roots: [0, 1, 2],
    units: [
      { pkg_id: "a", features: ["default", "logging"] },
      { pkg_id: "b", features: ["tls"] },
      { pkg_id: "b", features: ["tls"] },
      { pkg_id: "b", features: ["build-only"] }
    ]
  };
  const features = workspaceFeatures(packages, graph);
  assert.equal(
    cargoShardArgs({
      crates: ["server", "http"],
      binaries: { http: ["client"] },
      features
    }),
    "-p server --features=server/logging\n-p http --features=http/tls --test client"
  );
  assert.equal(
    cargoShardArgs({ crates: ["http"], features }),
    "-p http --features=http/tls"
  );
});

test("unsafe or incomplete target lists keep the whole crate", () => {
  for (const names of [
    [],
    [""],
    ["bad name"],
    ["--flag"],
    ["*"],
    ["a\nb"],
    "name"
  ]) {
    assert.equal(
      cargoShardArgs({ crates: ["turbo"], binaries: { turbo: names } }),
      `-p turbo ${CLI_FILTER}`
    );
  }
});

test("parses and validates --shard", () => {
  assert.deepEqual(parseShard([]), { shard: undefined, total: 1 });
  assert.deepEqual(parseShard(["--shard", "2/3"]), { shard: 2, total: 3 });
  assert.throws(() => parseShard(["--shard", "4/3"]));
  assert.throws(() => parseShard(["--shard", "0/3"]));
  assert.throws(() => parseShard(["--shard", "bad"]));
});
