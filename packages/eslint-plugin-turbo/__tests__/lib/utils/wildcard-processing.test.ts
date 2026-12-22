import { describe, expect, it } from "@jest/globals";
import { wildcardTests } from "../../../lib/utils/wildcard-processing";

describe("wildcardTests", () => {
  it("matches literal patterns against the whole key", () => {
    const testables = wildcardTests(["NODE_ENV"]);

    expect(testables.inclusions.test("NODE_ENV")).toBe(true);
    expect(testables.inclusions.test("NODE_ENV_")).toBe(false);
    expect(testables.inclusions.test("MY_NODE_ENV")).toBe(false);
    expect(testables.exclusions.test("NODE_ENV")).toBe(false);
  });

  it("treats `*` as any number of characters", () => {
    const testables = wildcardTests(["NEXT_PUBLIC_*"]);

    expect(testables.inclusions.test("NEXT_PUBLIC_")).toBe(true);
    expect(testables.inclusions.test("NEXT_PUBLIC_KEY")).toBe(true);
    expect(testables.inclusions.test("MY_NEXT_PUBLIC_KEY")).toBe(false);
  });

  it("matches any key with a `*` pattern and excludes with a leading `!`", () => {
    const testables = wildcardTests(["*", "!NEXT_PUBLIC_*"]);

    expect(testables.inclusions.test("SOME_KEY")).toBe(true);
    expect(testables.exclusions.test("NEXT_PUBLIC_KEY")).toBe(true);
    expect(testables.exclusions.test("SOME_KEY")).toBe(false);
  });

  it("collapses adjacent wildcards", () => {
    const testables = wildcardTests(["A**B", "!C***D"]);

    expect(testables.inclusions.test("AB")).toBe(true);
    expect(testables.inclusions.test("AXYZB")).toBe(true);
    expect(testables.exclusions.test("CXYZWD")).toBe(true);
  });

  it("matches an escaped wildcard literally", () => {
    const testables = wildcardTests(["FOO\\*BAR", "!BAZ\\*QUX"]);

    expect(testables.inclusions.test("FOO*BAR")).toBe(true);
    expect(testables.inclusions.test("FOO_BAR")).toBe(false);
    expect(testables.exclusions.test("BAZ*QUX")).toBe(true);
    expect(testables.exclusions.test("BAZ_QUX")).toBe(false);
  });

  it("matches a literal leading exclamation mark", () => {
    const testables = wildcardTests(["\\!FOO"]);

    expect(testables.inclusions.test("!FOO")).toBe(true);
    expect(testables.inclusions.test("FOO")).toBe(false);
  });

  it("matches every other character literally", () => {
    const testables = wildcardTests(["A.B", "A+B", "A[B]", "A|B", "A(B)"]);

    expect(testables.inclusions.test("A.B")).toBe(true);
    expect(testables.inclusions.test("AXB")).toBe(false);
    expect(testables.inclusions.test("A+B")).toBe(true);
    expect(testables.inclusions.test("AAB")).toBe(false);
    expect(testables.inclusions.test("A[B]")).toBe(true);
    expect(testables.inclusions.test("AB")).toBe(false);
    expect(testables.inclusions.test("A|B")).toBe(true);
    expect(testables.inclusions.test("A(B)")).toBe(true);
  });

  it("matches nothing without patterns", () => {
    const testables = wildcardTests([]);

    expect(testables.inclusions.test("FOO")).toBe(false);
    expect(testables.exclusions.test("FOO")).toBe(false);
  });

  it("matches an empty pattern only against an empty key", () => {
    const testables = wildcardTests([""]);

    expect(testables.inclusions.test("")).toBe(true);
    expect(testables.inclusions.test("FOO")).toBe(false);
  });

  it("fails an adversarial pattern without branching", () => {
    const pattern = `${"*A".repeat(10)}B`;
    const testables = wildcardTests([pattern, `!${pattern}`]);
    // A backtracking regex over this pattern and key tries every way to split
    // the key's `A`s across the wildcards, which takes seconds.
    const key = `B${"A".repeat(36)}`;

    const start = performance.now();
    expect(testables.inclusions.test(key)).toBe(false);
    expect(testables.exclusions.test(key)).toBe(false);
    expect(performance.now() - start).toBeLessThan(250);
  });

  it("matches an adversarial pattern that succeeds", () => {
    const pattern = `${"*A".repeat(10)}B`;
    const testables = wildcardTests([pattern]);
    const key = `${"A".repeat(10)}B`;

    const start = performance.now();
    expect(testables.inclusions.test(key)).toBe(true);
    expect(performance.now() - start).toBeLessThan(250);
  });
});
