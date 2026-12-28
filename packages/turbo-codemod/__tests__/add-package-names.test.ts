import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect } from "@jest/globals";
import { transformer } from "../src/transforms/add-package-names";

describe("add-package-names", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "add-package-names"
  });

  it("missing names", async () => {
    const { root, readJson } = useFixture({
      fixture: "missing-names"
    });

    const result = await transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "packages/ui/package.json": {
          "action": "modified",
          "additions": 1,
          "deletions": 1,
        },
        "packages/utils/package.json": {
          "action": "modified",
          "additions": 1,
          "deletions": 1,
        },
      }
    `);

    const names = new Set();

    for (const pkg of ["ui", "utils"]) {
      const pkgJson = readJson<{ name: string }>(
        `packages/${pkg}/package.json`
      );
      expect(pkgJson?.name).toBeDefined();
      expect(names.has(pkgJson?.name)).toBe(false);
      names.add(pkgJson?.name);
    }
  });

  it("duplicate names - aborts with error", async () => {
    const { root, readJson } = useFixture({
      fixture: "duplicate-names"
    });

    const result = await transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toContain("some-pkg");
    expect(result.changes).toMatchInlineSnapshot(`{}`);

    for (const pkg of ["ui", "utils"]) {
      const pkgJson = readJson<{ name: string }>(
        `packages/${pkg}/package.json`
      );
      expect(pkgJson?.name).toBe("some-pkg");
    }
  });

  it("generated name collides with an existing name - aborts with error", async () => {
    const { root, readJson } = useFixture({
      fixture: "generated-name-collision"
    });

    const result = await transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toContain('"ui"');
    expect(result.changes).toMatchInlineSnapshot(`{}`);

    expect(
      readJson<{ name?: string }>("packages/ui/package.json")?.name
    ).toBeUndefined();
    expect(
      readJson<{ name: string }>("packages/utils/package.json")?.name
    ).toBe("ui");
  });

  it("correct names", async () => {
    const { root, readJson } = useFixture({
      fixture: "correct-names"
    });

    const result = await transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`{}`);

    const names = new Set();

    for (const pkg of ["ui", "utils"]) {
      const pkgJson = readJson<{ name: string }>(
        `packages/${pkg}/package.json`
      );
      expect(pkgJson?.name).toBeDefined();
      expect(names.has(pkgJson?.name)).toBe(false);
      names.add(pkgJson?.name);
    }
  });

  it("aborts when workspace package shares name with root (#8312)", async () => {
    const { root, readJson } = useFixture({
      fixture: "root-shares-name-with-workspace"
    });

    const result = await transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toContain("my-lib");
    expect(result.changes).toMatchInlineSnapshot(`{}`);

    const libPkg = readJson<{ name: string }>("packages/lib/package.json");
    expect(libPkg?.name).toBe("my-lib");
  });

  it("ignored packages", async () => {
    const { root, readJson } = useFixture({
      fixture: "ignored-packages"
    });

    const result = await transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`{}`);

    const names = new Set();

    const pkg = "utils";
    const pkgJson = readJson<{ name: string }>(`packages/${pkg}/package.json`);
    expect(pkgJson?.name).toBeDefined();
    expect(names.has(pkgJson?.name)).toBe(false);
    names.add(pkgJson?.name);

    const unchangedPkg = "ui";
    const unchangedPkgJson = readJson<{ name: string }>(
      `packages/${unchangedPkg}/package.json`
    );
    expect(unchangedPkgJson?.name).toBeUndefined();
  });
});
