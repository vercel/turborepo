import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect } from "@jest/globals";
import stabilizeUi, { transformer } from "../src/transforms/stabilize-ui";

describe("stabilize-ui", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "stabilize-ui"
  });

  it("exports the transform metadata and function", () => {
    expect(stabilizeUi.name).toBe("stabilize-ui");
    expect(stabilizeUi.description).toBe(
      'Rename the "experimentalUI" key to "ui" in `turbo.json`'
    );
    expect(stabilizeUi.introducedIn).toBe("2.0.0-canary.0");
    expect(stabilizeUi.transformer).toBe(transformer);
  });

  it("adds no config where there was none", () => {
    // load the fixture for the test
    const { root, read } = useFixture({
      fixture: "no-config"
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

  it("removes config if it was already enabled", () => {
    // load the fixture for the test
    const { root, read } = useFixture({
      fixture: "enabled"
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

  it("renames config if disabled", () => {
    // load the fixture for the test
    const { root, read } = useFixture({
      fixture: "disabled"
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
      },
      ui: "stream"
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

  it("preserves comments, formatting, key order and package.json across root and workspaces", () => {
    const { root, read } = useFixture({
      fixture: "with-comments"
    });
    const rootPackageJson = read("package.json");
    const rootBefore = read("turbo.jsonc");
    const webBefore = read("apps/web/turbo.jsonc");
    const webPackageJson = read("apps/web/package.json");
    const uiBefore = read("packages/ui/turbo.json");
    const uiPackageJson = read("packages/ui/package.json");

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
    expect(Object.keys(result.changes)).toEqual(["turbo.jsonc"]);

    expect(read("turbo.jsonc")).toBe(
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://turborepo.dev/schema.json",',
        '  "tasks": {',
        "    // Build task comment",
        '    "build": {',
        '      "outputs": ["dist/**"] // build output',
        "    }",
        "  },",
        "  // Use the stream UI instead of the experimental one",
        '  "ui": "stream" // keep this note',
        "}",
        ""
      ].join("\n")
    );

    expect(read("apps/web/turbo.jsonc")).toBe(webBefore);
    expect(read("packages/ui/turbo.json")).toBe(uiBefore);
    expect(read("package.json")).toBe(rootPackageJson);
    expect(read("apps/web/package.json")).toBe(webPackageJson);
    expect(read("packages/ui/package.json")).toBe(uiPackageJson);
    expect(read("turbo.jsonc")).not.toBe(rootBefore);
  });

  it("preserves CRLF line endings", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    const rootBefore = [
      "{",
      "  // Root schema comment",
      '  "$schema": "https://turborepo.dev/schema.json",',
      '  "tasks": {',
      "    // Build task comment",
      '    "build": {',
      '      "outputs": ["dist/**"] // build output',
      "    }",
      "  },",
      "  // Use the stream UI instead of the experimental one",
      '  "experimentalUI": false // keep this note',
      "}",
      ""
    ].join("\r\n");
    write("turbo.jsonc", rootBefore);

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(read("turbo.jsonc")).toBe(
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://turborepo.dev/schema.json",',
        '  "tasks": {',
        "    // Build task comment",
        '    "build": {',
        '      "outputs": ["dist/**"] // build output',
        "    }",
        "  },",
        "  // Use the stream UI instead of the experimental one",
        '  "ui": "stream" // keep this note',
        "}",
        ""
      ].join("\r\n")
    );
  });

  it("removes the experimental key and its comment when enabled", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    write(
      "turbo.jsonc",
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://turborepo.dev/schema.json",',
        '  "tasks": {',
        "    // Build task comment",
        '    "build": {',
        '      "outputs": ["dist/**"]',
        "    }",
        "  },",
        "  // Legacy UI flag to remove",
        '  "experimentalUI": true // legacy note',
        "}",
        ""
      ].join("\n")
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(read("turbo.jsonc")).toBe(
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://turborepo.dev/schema.json",',
        '  "tasks": {',
        "    // Build task comment",
        '    "build": {',
        '      "outputs": ["dist/**"]',
        "    }",
        "  }",
        "}",
        ""
      ].join("\n")
    );
  });

  it("preserves a CR-only config when removing experimentalUI", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    write(
      "turbo.jsonc",
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://turborepo.dev/schema.json",',
        '  "experimentalUI": true, // legacy',
        '  "tasks": {',
        '    "build": {}',
        "  }",
        "}",
        ""
      ].join("\r")
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(read("turbo.jsonc")).toBe(
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://turborepo.dev/schema.json",',
        '  "tasks": {',
        '    "build": {}',
        "  }",
        "}",
        ""
      ].join("\r")
    );
  });

  it("overwrites an existing ui value in place when disabled", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    write(
      "turbo.jsonc",
      [
        "{",
        "  // Existing ui comment",
        '  "ui": "tui",',
        "  // Legacy UI comment",
        '  "experimentalUI": false',
        "}",
        ""
      ].join("\n")
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(read("turbo.jsonc")).toBe(
      ["{", "  // Existing ui comment", '  "ui": "stream"', "}", ""].join("\n")
    );
  });

  it("keeps an existing stream ui and removes experimentalUI", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    write(
      "turbo.jsonc",
      [
        "{",
        "  // Existing ui comment",
        '  "ui": "stream",',
        "  // Legacy UI comment",
        '  "experimentalUI": false',
        "}",
        ""
      ].join("\n")
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(read("turbo.jsonc")).toBe(
      ["{", "  // Existing ui comment", '  "ui": "stream"', "}", ""].join("\n")
    );
  });

  it("leaves workspace configs untouched because experimentalUI is a root key", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    const webBefore = [
      "{",
      "  // Workspace web comment",
      '  "extends": ["//"],',
      "  // Workspace legacy UI key",
      '  "experimentalUI": false',
      "}",
      ""
    ].join("\n");
    write("apps/web/turbo.jsonc", webBefore);

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(Object.keys(result.changes)).toEqual(["turbo.jsonc"]);
    expect(result.changes["turbo.jsonc"].action).toBe("modified");
    expect(read("apps/web/turbo.jsonc")).toBe(webBefore);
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
    expect(Object.keys(result.changes)).toEqual(["turbo.jsonc"]);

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
    expect(firstResult.changes["turbo.jsonc"].action).toBe("modified");

    const rootAfterFirst = read("turbo.jsonc");
    const webAfterFirst = read("apps/web/turbo.jsonc");
    const uiAfterFirst = read("packages/ui/turbo.json");

    const secondResult = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(secondResult.fatalError).toBeUndefined();
    expect(secondResult.changes).toEqual({
      "turbo.jsonc": { action: "unchanged", additions: 0, deletions: 0 }
    });
    expect(read("turbo.jsonc")).toBe(rootAfterFirst);
    expect(read("apps/web/turbo.jsonc")).toBe(webAfterFirst);
    expect(read("packages/ui/turbo.json")).toBe(uiAfterFirst);
    expect(rootAfterFirst).toContain("// Root schema comment");
    expect(rootAfterFirst).toContain("// Build task comment");
    expect(rootAfterFirst).toContain("// keep this note");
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

  it("errors if package.json config exists and has not been migrated", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    const rootBefore = read("turbo.jsonc");
    write(
      "package.json",
      JSON.stringify({
        name: "legacy",
        workspaces: ["apps/*", "packages/*"],
        turbo: { pipeline: {} }
      })
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toMatch(
      'turbo" key detected in package.json. Run `npx @turbo/codemod transform create-turbo-config` first'
    );
    expect(result.changes).toEqual({});
    expect(read("turbo.jsonc")).toBe(rootBefore);
  });

  it("errors if both turbo.json and turbo.jsonc exist", () => {
    const { root, write } = useFixture({ fixture: "no-config" });
    write("turbo.json", '{ "tasks": {} }');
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
    const invalid = '{ "tasks": [ }';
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
});
