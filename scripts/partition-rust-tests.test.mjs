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

const CLI_FILTER = "-- --skip experimental_trace_test::";

const WINDOWS_CLI_FILTERS = [
  "cargo_workspace_test::",
  "affected_test::",
  "query_test::",
  "go_workspace_test::",
  "watch_test::",
  "uv_workspace_test::",
  "prune_test::"
];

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

test("CI pauses experimental trace suites before partitioning", () => {
  const crates = [...CRATES, "turborepo-boundaries", "turborepo-query"];
  const all = cargoShardArgs({ crates });
  assert.equal(cargoShardArgs({ crates, skipExact: ["case"] }), all);
  assert.equal(
    all,
    `-p turbo -p turbopath -p turborepo-boundaries -p turborepo-cache -p turborepo-query -p wax ${CLI_FILTER}`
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
    [
      "turbopath",
      "turborepo-boundaries",
      "turborepo-cache",
      "turborepo-query",
      "wax"
    ]
  );
  const traceOnly = [
    "turborepo-trace",
    "turborepo-trace-lang-js",
    "turborepo-trace-tasks"
  ];
  assert.equal(cargoShardArgs({ crates: traceOnly }), SKIP);
  assert.equal(
    cargoShardArgs({ crates: traceOnly, shard: 1, total: 3 }),
    SKIP
  );
  assert.equal(
    cargoShardArgs({ crates: traceOnly, shard: 1, total: 4, platform: "win32" }),
    SKIP
  );
  assert.equal(cargoShardArgs({ crates: ["wax"], shard: 2, total: 3 }), SKIP);
});

test("Windows splits only the CLI suite, keeping other tests and features", () => {
  const shards = (options = {}) =>
    [1, 2, 3, 4].map((shard) =>
      cargoShardArgs({
        platform: "win32",
        shard,
        total: 4,
        crates: ["turbo", "a", "b", "turborepo-trace-tasks"],
        features: new Map([["turbo", ["--features=turbo/rustls-tls"]]]),
        ...options
      })
    );
  const [first, second, third, fourth] = shards();
  const pkg = "-p turbo --features=turbo/rustls-tls";
  const skipped = WINDOWS_CLI_FILTERS.map((filter) => `--skip ${filter}`);
  assert.equal(
    second,
    `${pkg} --test cli ${CLI_FILTER} ${WINDOWS_CLI_FILTERS.join(" ")}`
  );
  assert.equal(first, `${pkg} ${CLI_FILTER} ${skipped.join(" ")}`);
  assert.deepEqual([third, fourth], ["-p a", "-p b"]);
  assert.deepEqual(shards({ skipExact: ["tests::case"] }), [
    first,
    second,
    "-p a -- --exact --skip=tests::case",
    "-p b -- --exact --skip=tests::case"
  ]);
  const selected = shards({ binaries: { turbo: ["cli", "other"] } });
  assert.equal(
    selected[0],
    `${pkg} --test cli --test other ${CLI_FILTER} ${skipped.join(" ")}`
  );
  assert.equal(selected[1], second);
  assert.deepEqual(shards({ binaries: { turbo: ["other"] } }), [
    `${pkg} --test other`,
    "-p a",
    "-p b",
    SKIP
  ]);
  assert.deepEqual(shards({ crates: ["a"] }), ["-p a", SKIP, SKIP, SKIP]);
  assert.deepEqual(
    shards({ crates: ["turborepo-trace", "turborepo-trace-tasks"] }),
    [SKIP, SKIP, SKIP, SKIP]
  );
});

test("Windows keeps the two longest crate suites apart without dropping packages", () => {
  const crates = [
    "turborepo-cli",
    "turborepo-repository",
    "turborepo-shim",
    "turborepo-process",
    "turborepo-setup-catalog",
    "turborepo-scm",
    "turborepo-run",
    "turborepo-go"
  ];
  const shards = [3, 4].map((shard) =>
    cargoShardArgs({
      platform: "win32",
      shard,
      total: 4,
      crates: ["turbo", ...crates]
    })
      .split("-p ")
      .slice(1)
      .map((name) => name.trim())
  );
  assert.deepEqual(shards.flat().sort(), [...crates].sort());
  const cli = shards.find((names) => names.includes("turborepo-cli"));
  assert.ok(!cli.includes("turborepo-repository"));
  assert.ok(!cli.includes("turborepo-shim"));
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

test("exact skips reach full, integration and library invocations but not doctests", () => {
  const task = {
    taskId: "turborepo-crates#test",
    command: "cargo test --workspace --locked",
    resolvedTaskDefinition: {
      cargoTestLibraries: { a: { doctests: true } },
      cargoTestBinaries: { b: ["smoke"] },
      cargoTestSkipExact: ["root_test", "tests::nested::case_2"]
    }
  };
  const selected = selectionFromDryRun({ tasks: [task] }, ["a", "b", "c"]);
  const suffix = "-- --exact --skip=root_test --skip=tests::nested::case_2";
  assert.equal(
    cargoShardArgs(selected),
    [
      `-p c ${suffix}`,
      `-p b --test smoke ${suffix}`,
      `-p a --lib ${suffix}`,
      "-p a --doc"
    ].join("\n")
  );
});

test("malformed exact skips preserve target selection without partial skips", () => {
  const args = (skipExact) =>
    cargoShardArgs({ crates: ["a"], binaries: { a: ["smoke"] }, skipExact });
  for (const names of [
    null,
    "test",
    [],
    ["a", 1],
    ["a", "a"],
    ["b", "a"],
    [""],
    ["a", "bad name"],
    ["--flag"],
    ["bad-name"],
    ["a::"],
    ["a:b"],
    ["a::2bad"],
    ["a\nb"],
    ["café"]
  ]) {
    assert.equal(args(names), "-p a --test smoke");
  }
  const prefix = " -- --exact --skip=a --skip=";
  const limit = "b".repeat(8 * 1024 - prefix.length);
  assert.equal(args(["a", limit]), `-p a --test smoke${prefix}${limit}`);
  assert.equal(args(["a", `${limit}b`]), "-p a --test smoke");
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
