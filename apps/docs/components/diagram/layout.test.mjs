import assert from "node:assert/strict";
import test from "node:test";

import { calculateDepths } from "./layout.ts";

function depthsFor(nodeIds, edges) {
  const depths = calculateDepths(new Set(nodeIds), edges);
  return Object.fromEntries(nodeIds.map((id) => [id, depths.get(id)]));
}

test("assigns longest-path depths in an acyclic graph", () => {
  const depths = depthsFor(
    ["a", "b", "c", "d"],
    [
      { id: "e0", source: "a", target: "b" },
      { id: "e1", source: "b", target: "c" },
      { id: "e2", source: "a", target: "c" },
      { id: "e3", source: "c", target: "d" }
    ]
  );

  assert.deepEqual(depths, { a: 0, b: 1, c: 2, d: 3 });
});

test("keeps an acyclic entry feeding a two-package cycle bounded", () => {
  const depths = depthsFor(
    ["entry", "pkg-a", "pkg-b", "downstream"],
    [
      { id: "e0", source: "entry", target: "pkg-a" },
      { id: "e1", source: "pkg-a", target: "pkg-b" },
      { id: "e2", source: "pkg-b", target: "pkg-a" },
      { id: "e3", source: "pkg-b", target: "downstream" }
    ]
  );

  assert.deepEqual(depths, {
    entry: 0,
    "pkg-a": 1,
    "pkg-b": 1,
    downstream: 2
  });
});

test("keeps reachable self-loops bounded", () => {
  const depths = depthsFor(
    ["entry", "looping", "downstream"],
    [
      { id: "e0", source: "entry", target: "looping" },
      { id: "e1", source: "looping", target: "looping" },
      { id: "e2", source: "looping", target: "downstream" }
    ]
  );

  assert.deepEqual(depths, { entry: 0, looping: 1, downstream: 2 });
});

test("gives disconnected cycles depth 0", () => {
  const depths = depthsFor(
    ["pkg-a", "pkg-b"],
    [
      { id: "e0", source: "pkg-a", target: "pkg-b" },
      { id: "e1", source: "pkg-b", target: "pkg-a" }
    ]
  );

  assert.deepEqual(depths, { "pkg-a": 0, "pkg-b": 0 });
});

test("ignores edges that reference missing nodes", () => {
  const depths = depthsFor(
    ["known", "also-known"],
    [
      { id: "e0", source: "missing", target: "known" },
      { id: "e1", source: "known", target: "also-known" }
    ]
  );

  assert.deepEqual(depths, { known: 0, "also-known": 1 });
});
