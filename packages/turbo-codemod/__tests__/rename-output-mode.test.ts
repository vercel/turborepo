import path from "node:path";
import { setupTestFixtures } from "@turbo/test-utils";
import { type Schema } from "@turbo/types";
import { describe, it, expect } from "@jest/globals";
import renameOutputMode, {
  transformer
} from "../src/transforms/rename-output-mode";

describe("rename-output-mode", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "rename-output-mode"
  });

  it("exports the transform metadata and function", () => {
    expect(renameOutputMode.name).toBe("rename-output-mode");
    expect(renameOutputMode.description).toBe(
      'Rename the "outputMode" key to "outputLogs" in `turbo.json`'
    );
    expect(renameOutputMode.introducedIn).toBe("2.0.0-canary.0");
    expect(renameOutputMode.transformer).toBe(transformer);
  });

  it("migrates turbo.json outputs - basic", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "old-output-mode"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      pipeline: {
        "build-one": {
          outputLogs: "hash-only"
        },
        "build-two": {
          outputLogs: "full"
        },
        "build-three": {}
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "modified",
          "additions": 2,
          "deletions": 2,
        },
      }
    `);
  });

  it("migrates turbo.json outputs - workspace configs", () => {
    // load the fixture for the test
    const { root, readJson } = useFixture({
      fixture: "workspace-configs"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(readJson("turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      pipeline: {
        "build-one": {
          outputLogs: "new-only"
        },
        "build-two": {
          outputLogs: "none"
        },
        "build-three": {}
      }
    });

    expect(readJson("apps/docs/turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      extends: ["//"],
      pipeline: {
        build: {}
      }
    });

    expect(readJson("apps/web/turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      extends: ["//"],
      pipeline: {
        build: {
          outputLogs: "none"
        }
      }
    });

    expect(readJson("packages/ui/turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      extends: ["//"],
      pipeline: {
        "build-three": {
          outputLogs: "new-only"
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "apps/docs/turbo.json": {
          "action": "unchanged",
          "additions": 0,
          "deletions": 0,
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
          "additions": 2,
          "deletions": 2,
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
      '    "test": {',
      '      "outputMode": "new-only"',
      "    }",
      "  }",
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
      additions: 2,
      deletions: 2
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
        '  "pipeline": {',
        '    "build": {',
        "      // Task output mode comment",
        '      "outputLogs": "hash-only", // build output mode',
        '      "outputs": ["dist/**"]',
        "    },",
        '    "lint": {',
        '      "outputLogs": "errors-only"',
        "    },",
        '    "dev": {}',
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
        '  "pipeline": {',
        '    "dev": {',
        "      /* Old output mode key */",
        '      "outputLogs": "none"',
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
        '  "pipeline": {',
        '    "test": {',
        '      "outputLogs": "new-only"',
        "    }",
        "  }",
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

  it("leaves a config untouched when a task already has outputLogs", () => {
    const { root, read, write } = useFixture({
      fixture: "old-output-mode"
    });
    const before = [
      "{",
      "  // Keep the conflicting keys untouched",
      '  "$schema": "https://turborepo.dev/schema.json",',
      '  "pipeline": {',
      '    "build": {',
      '      "outputMode": "hash-only",',
      '      "outputLogs": "full"',
      "    },",
      '    "lint": {',
      '      "outputMode": "errors-only"',
      "    }",
      "  }",
      "}",
      ""
    ].join("\n");
    write("turbo.json", before);

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toEqual({
      "turbo.json": {
        action: "unchanged",
        additions: 0,
        deletions: 0
      }
    });
    expect(read("turbo.json")).toBe(before);
  });

  it("migrates turbo.json outputs - dry", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "old-output-mode"
    });

    const turboJson = JSON.parse(read("turbo.json")) as Schema;

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: true, print: false }
    });

    // make sure it didn't change
    expect(JSON.parse(read("turbo.json"))).toEqual(turboJson);

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "skipped",
          "additions": 2,
          "deletions": 2,
        },
      }
    `);
  });

  it("migrates turbo.json outputs - print", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "old-output-mode"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: true }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      pipeline: {
        "build-one": {
          outputLogs: "hash-only"
        },
        "build-three": {},
        "build-two": {
          outputLogs: "full"
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "modified",
          "additions": 2,
          "deletions": 2,
        },
      }
    `);
  });

  it("migrates turbo.json outputs - dry & print", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "old-output-mode"
    });

    const turboJson = JSON.parse(read("turbo.json")) as Schema;

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: true, print: false }
    });

    // make sure it didn't change
    expect(JSON.parse(read("turbo.json"))).toEqual(turboJson);

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "skipped",
          "additions": 2,
          "deletions": 2,
        },
      }
    `);
  });

  it("migrates turbo.json outputs - invalid", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "invalid-output-mode"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      pipeline: {
        "build-one": {
          outputLogs: "errors-only"
        },
        "build-two": {
          outputLogs: []
        },
        "build-three": {},
        "garbage-in-numeric-0": {
          outputLogs: 0
        },
        "garbage-in-numeric": {
          outputLogs: 42
        },
        "garbage-in-string": {
          outputLogs: "string"
        },
        "garbage-in-empty-string": {
          outputLogs: ""
        },
        "garbage-in-null": {
          outputLogs: null
        },
        "garbage-in-false": {
          outputLogs: false
        },
        "garbage-in-true": {
          outputLogs: true
        },
        "garbage-in-object": {
          outputLogs: {}
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "modified",
          "additions": 10,
          "deletions": 10,
        },
      }
    `);
  });

  it("migrates turbo.json outputs - config with no pipeline", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "no-pipeline"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalDependencies: ["$NEXT_PUBLIC_API_KEY", "$STRIPE_API_KEY", ".env"],
      pipeline: {}
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "unchanged",
          "additions": 0,
          "deletions": 0,
        },
      }
    `);
  });

  it("migrates turbo.json outputs - config with no output mode", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "no-output-mode"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      pipeline: {
        "build-one": {
          dependsOn: ["build-two"]
        },
        "build-two": {
          cache: false
        },
        "build-three": {
          persistent: true
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "unchanged",
          "additions": 0,
          "deletions": 0,
        },
      }
    `);
  });

  it("errors if no turbo.json can be found", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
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

  it("errors if package.json config exists and has not been migrated", () => {
    // load the fixture for the test
    const { root } = useFixture({
      fixture: "old-config"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toMatch(
      'turbo" key detected in package.json. Run `npx @turbo/codemod transform create-turbo-config` first'
    );
  });

  it("errors if both turbo.json and turbo.jsonc exist", () => {
    const { root, write } = useFixture({ fixture: "old-output-mode" });
    write("turbo.jsonc", '{ "pipeline": {} }');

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
      "Could not read turbo.jsonc: "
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
