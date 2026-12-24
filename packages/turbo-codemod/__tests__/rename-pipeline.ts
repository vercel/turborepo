import path from "node:path";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect } from "@jest/globals";
import renamePipeline, { transformer } from "../src/transforms/rename-pipeline";

describe("rename-pipeline", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "rename-pipeline"
  });

  it("exports the transform metadata and function", () => {
    expect(renamePipeline.name).toBe("rename-pipeline");
    expect(renamePipeline.description).toBe(
      'Rename the "pipeline" key to "tasks" in `turbo.json`'
    );
    expect(renamePipeline.introducedIn).toBe("2.0.0-canary.0");
    expect(renamePipeline.transformer).toBe(transformer);
  });

  it("migrates turbo.json pipeline - root config only", () => {
    // load the fixture for the test
    const { root, read } = useFixture({
      fixture: "root-only"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalDependencies: ["important.txt"],
      tasks: {
        build: {
          outputs: ["dist"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "modified",
          "additions": 1,
          "deletions": 1,
        },
      }
    `);
  });

  it("migrates turbo.json pipeline - workspace configs", () => {
    // load the fixture for the test
    const { root, read } = useFixture({
      fixture: "workspace-configs"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      tasks: {
        build: {
          dependsOn: ["^build"],
          outputs: [".next/**", "!.next/cache/**"]
        },
        dev: {
          cache: false
        },
        lint: {
          outputs: []
        },
        test: {
          outputs: []
        }
      }
    });

    expect(JSON.parse(read("apps/web/turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      extends: ["//"],
      tasks: {
        build: {
          dependsOn: []
        }
      }
    });

    expect(JSON.parse(read("packages/ui/turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      extends: ["//"],
      tasks: {
        test: {
          dependsOn: ["build"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "apps/docs/turbo.json": {
          "action": "modified",
          "additions": 1,
          "deletions": 1,
        },
        "apps/web/turbo.json": {
          "action": "modified",
          "additions": 1,
          "deletions": 1,
        },
        "packages/ui/turbo.json": {
          "action": "modified",
          "additions": 1,
          "deletions": 1,
        },
        "turbo.json": {
          "action": "modified",
          "additions": 1,
          "deletions": 1,
        },
      }
    `);
  });

  it("preserves comments, formatting, key order and CRLF across root and workspace configs", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    const rootPackageJson = read("package.json");
    const webPackageJson = read("apps/web/package.json");
    const uiPackageJson = read("packages/ui/package.json");
    const uiBefore = [
      "{",
      "  /* Workspace ui comment */",
      '  "extends": ["//"],',
      '  "pipeline": {',
      '    "test": {},',
      "  },",
      "}",
      ""
    ].join("\r\n");
    write("packages/ui/turbo.json", uiBefore);

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.jsonc"]).toEqual({
      action: "modified",
      additions: 1,
      deletions: 1
    });
    expect(result.changes[path.join("apps", "web", "turbo.jsonc")]).toEqual({
      action: "modified",
      additions: 1,
      deletions: 1
    });
    expect(result.changes[path.join("packages", "ui", "turbo.json")]).toEqual({
      action: "modified",
      additions: 1,
      deletions: 1
    });

    expect(read("turbo.jsonc")).toBe(
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://turborepo.dev/schema.json",',
        "  /* Tasks live under the v1 pipeline key */",
        '  "tasks": {',
        '    "build": {',
        '      "outputs": ["dist/**"], // build output',
        '      "dependsOn": ["^build"]',
        "    },",
        '    "lint": {}',
        "  },",
        '  "ui": "tui"',
        "}",
        ""
      ].join("\n")
    );

    expect(read("apps/web/turbo.jsonc")).toBe(
      [
        "{",
        "  // Workspace web comment",
        '  "extends": ["//"],',
        '  "tasks": {',
        '    "dev": {',
        '      "cache": false',
        "    }",
        "  }",
        "}",
        ""
      ].join("\n")
    );

    expect(read("packages/ui/turbo.json")).toBe(
      [
        "{",
        "  /* Workspace ui comment */",
        '  "extends": ["//"],',
        '  "tasks": {',
        '    "test": {},',
        "  },",
        "}",
        ""
      ].join("\r\n")
    );

    expect(read("package.json")).toBe(rootPackageJson);
    expect(read("apps/web/package.json")).toBe(webPackageJson);
    expect(read("packages/ui/package.json")).toBe(uiPackageJson);
  });

  it("supports dry runs without modifying files", () => {
    const { root, read } = useFixture({
      fixture: "with-comments"
    });
    const rootBefore = read("turbo.jsonc");
    const webBefore = read("apps/web/turbo.jsonc");
    const uiBefore = read("packages/ui/turbo.json");
    const packageJsonBefore = read("package.json");

    const result = transformer({
      root,
      options: { force: false, dryRun: true, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.jsonc"].action).toBe("skipped");
    expect(result.changes["turbo.jsonc"].additions).toBeGreaterThan(0);
    expect(result.changes["turbo.jsonc"].deletions).toBeGreaterThan(0);
    expect(result.changes[path.join("apps", "web", "turbo.jsonc")].action).toBe(
      "skipped"
    );
    expect(
      result.changes[path.join("apps", "web", "turbo.jsonc")].additions
    ).toBeGreaterThan(0);
    expect(
      result.changes[path.join("packages", "ui", "turbo.json")].action
    ).toBe("skipped");
    expect(
      result.changes[path.join("packages", "ui", "turbo.json")].additions
    ).toBeGreaterThan(0);

    expect(read("turbo.jsonc")).toBe(rootBefore);
    expect(read("apps/web/turbo.jsonc")).toBe(webBefore);
    expect(read("packages/ui/turbo.json")).toBe(uiBefore);
    expect(read("package.json")).toBe(packageJsonBefore);
  });

  it("is idempotent on repeat application and keeps comments", () => {
    const { root, read } = useFixture({
      fixture: "with-comments"
    });

    const firstResult = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });
    expect(firstResult.fatalError).toBeUndefined();

    const rootAfterFirst = read("turbo.jsonc");
    const webAfterFirst = read("apps/web/turbo.jsonc");
    const uiAfterFirst = read("packages/ui/turbo.json");

    const secondResult = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(secondResult.fatalError).toBeUndefined();
    expect(secondResult.changes).toEqual({
      "turbo.jsonc": { action: "unchanged", additions: 0, deletions: 0 },
      [path.join("apps", "web", "turbo.jsonc")]: {
        action: "unchanged",
        additions: 0,
        deletions: 0
      },
      [path.join("packages", "ui", "turbo.json")]: {
        action: "unchanged",
        additions: 0,
        deletions: 0
      }
    });
    expect(read("turbo.jsonc")).toBe(rootAfterFirst);
    expect(read("apps/web/turbo.jsonc")).toBe(webAfterFirst);
    expect(read("packages/ui/turbo.json")).toBe(uiAfterFirst);
    expect(rootAfterFirst).toContain("// Root schema comment");
    expect(webAfterFirst).toContain("// Workspace web comment");
    expect(uiAfterFirst).toContain("/* Workspace ui comment */");
  });

  it("errors if no turbo.json can be found", () => {
    // load the fixture for the test
    const { root, readOptional } = useFixture({
      fixture: "no-turbo-json"
    });

    expect(readOptional("turbo.json")).toBeUndefined();

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(readOptional("turbo.json")).toBeUndefined();
    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toMatch(
      /No turbo\.json or turbo\.jsonc found at .*?\. Is the path correct\?/
    );
  });

  it("leaves turbo.json untouched when it already has a tasks key", () => {
    // load the fixture for the test
    const { root, read } = useFixture({
      fixture: "with-tasks"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: ["dist"]
        }
      }
    });
    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toStrictEqual({
      "turbo.json": {
        action: "unchanged",
        additions: 0,
        deletions: 0
      }
    });
  });

  it("migrates workspace pipeline configs when the root already has a tasks key", () => {
    const { root, read } = useFixture({
      fixture: "partial-migration"
    });
    const rootBefore = read("turbo.json");
    const uiBefore = read("packages/ui/turbo.json");

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"]).toEqual({
      action: "unchanged",
      additions: 0,
      deletions: 0
    });
    expect(result.changes[path.join("apps", "web", "turbo.json")]).toEqual({
      action: "modified",
      additions: 1,
      deletions: 1
    });
    expect(result.changes[path.join("packages", "ui", "turbo.json")]).toEqual({
      action: "unchanged",
      additions: 0,
      deletions: 0
    });

    expect(read("turbo.json")).toBe(rootBefore);
    expect(read("packages/ui/turbo.json")).toBe(uiBefore);
    expect(read("apps/web/turbo.json")).toBe(
      [
        "{",
        '  "extends": ["//"],',
        "  // Workspace still uses pipeline",
        '  "tasks": {',
        '    "dev": {}',
        "  }",
        "}",
        ""
      ].join("\n")
    );
  });

  it("errors if both turbo.json and turbo.jsonc exist", () => {
    const { root, write } = useFixture({ fixture: "root-only" });
    write("turbo.jsonc", '{ "tasks": {} }');

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toContain(
      "Found both turbo.json and turbo.jsonc"
    );
  });

  it("aborts without writing any file when the root config cannot be parsed", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    const invalid = '{ "pipeline": [ }';
    write("turbo.jsonc", invalid);
    const webBefore = read("apps/web/turbo.jsonc");

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError?.message).toContain(
      `Could not read turbo.jsonc: `
    );
    expect(result.changes).toEqual({});
    expect(read("turbo.jsonc")).toBe(invalid);
    expect(read("apps/web/turbo.jsonc")).toBe(webBefore);
  });

  it("aborts without writing any file when a workspace config cannot be parsed", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    const rootBefore = read("turbo.jsonc");
    const invalid = '{ "extends": ["//"], "pipeline": [ }';
    write("apps/web/turbo.jsonc", invalid);

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError?.message).toContain(
      `Could not read ${path.join("apps", "web", "turbo.jsonc")}: `
    );
    expect(result.changes).toEqual({});
    expect(read("turbo.jsonc")).toBe(rootBefore);
    expect(read("apps/web/turbo.jsonc")).toBe(invalid);
  });
});
