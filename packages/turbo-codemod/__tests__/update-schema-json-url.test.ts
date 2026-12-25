import path from "node:path";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect } from "@jest/globals";
import updateSchemaJsonUrl, {
  transformer
} from "../src/transforms/update-schema-json-url";

describe("update-schema-url", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "update-schema-url"
  });

  it("exports the transform metadata and function", () => {
    expect(updateSchemaJsonUrl.name).toBe("update-schema-json-url");
    expect(updateSchemaJsonUrl.description).toBe(
      'Update the "$schema" property in turbo.json from "https://turborepo.dev/schema.v1.json" to "https://turborepo.dev/schema.v2.json"'
    );
    expect(updateSchemaJsonUrl.introducedIn).toBe("2.0.0");
    expect(updateSchemaJsonUrl.idempotent).toBe(true);
    expect(updateSchemaJsonUrl.transformer).toBe(transformer);
  });

  it("updates schema URL from v1 to current version", () => {
    // load the fixture for the test
    const { root, read } = useFixture({
      fixture: "v1-schema"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.v2.json",
      tasks: {
        build: {
          outputs: ["dist/**"]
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

  it("does nothing if schema URL is already updated", () => {
    // load the fixture for the test
    const { root, read } = useFixture({
      fixture: "current-schema"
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
          outputs: ["dist/**"]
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

  it("preserves comments and formatting across root and workspace configs", () => {
    const { root, read } = useFixture({ fixture: "with-comments" });
    const rootPackageJson = read("package.json");
    const webPackageJson = read("apps/web/package.json");
    const uiPackageJson = read("packages/ui/package.json");
    const docsPackageJson = read("packages/docs/package.json");
    const uiBefore = read("packages/ui/turbo.json");
    const docsBefore = read("packages/docs/turbo.json");

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toEqual({
      "turbo.jsonc": {
        action: "modified",
        additions: 1,
        deletions: 1
      },
      [path.join("apps", "web", "turbo.jsonc")]: {
        action: "modified",
        additions: 1,
        deletions: 1
      },
      [path.join("packages", "ui", "turbo.json")]: {
        action: "unchanged",
        additions: 0,
        deletions: 0
      },
      [path.join("packages", "docs", "turbo.json")]: {
        action: "unchanged",
        additions: 0,
        deletions: 0
      }
    });

    expect(read("turbo.jsonc")).toBe(
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://turborepo.dev/schema.v2.json",',
        '  "tasks": {',
        "    // Build task comment",
        '    "build": {',
        '      "outputs": ["dist/**"] // keep build output note',
        "    }",
        "  }",
        "}",
        ""
      ].join("\n")
    );

    expect(read("apps/web/turbo.jsonc")).toBe(
      [
        "{",
        "  // Workspace web comment",
        '  "extends": ["//"],',
        '  "$schema": "https://turborepo.dev/schema.v2.json",',
        '  "tasks": {',
        "    // Workspace task comment",
        '    "build": {',
        '      "inputs": ["src/**"]',
        "    }",
        "  }",
        "}",
        ""
      ].join("\n")
    );

    expect(read("packages/ui/turbo.json")).toBe(uiBefore);
    expect(read("packages/docs/turbo.json")).toBe(docsBefore);
    expect(read("package.json")).toBe(rootPackageJson);
    expect(read("apps/web/package.json")).toBe(webPackageJson);
    expect(read("packages/ui/package.json")).toBe(uiPackageJson);
    expect(read("packages/docs/package.json")).toBe(docsPackageJson);
  });

  it("preserves CRLF line endings", () => {
    const { root, read, write } = useFixture({ fixture: "with-comments" });
    write(
      "turbo.jsonc",
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://turborepo.dev/schema.v1.json", // schema note',
        '  "tasks": {',
        '    "build": {}',
        "  }",
        "}",
        ""
      ].join("\r\n")
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.jsonc"].action).toBe("modified");
    expect(read("turbo.jsonc")).toBe(
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://turborepo.dev/schema.v2.json", // schema note',
        '  "tasks": {',
        '    "build": {}',
        "  }",
        "}",
        ""
      ].join("\r\n")
    );
  });

  it("only edits the $schema property, not the URL in comments or other fields", () => {
    const { root, read, write } = useFixture({ fixture: "v1-schema" });
    const before = [
      "{",
      "  // Legacy URL in a comment: https://turborepo.dev/schema.v1.json",
      '  "$schema": "https://turborepo.dev/schema.v1.json",',
      '  "tasks": {',
      '    "build": {',
      '      "env": ["https://turborepo.dev/schema.v1.json"]',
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
    expect(result.changes["turbo.json"].action).toBe("modified");
    expect(read("turbo.json")).toBe(
      [
        "{",
        "  // Legacy URL in a comment: https://turborepo.dev/schema.v1.json",
        '  "$schema": "https://turborepo.dev/schema.v2.json",',
        '  "tasks": {',
        '    "build": {',
        '      "env": ["https://turborepo.dev/schema.v1.json"]',
        "    }",
        "  }",
        "}",
        ""
      ].join("\n")
    );
  });

  it("leaves configs without a string $schema property unchanged", () => {
    const { root, read, write } = useFixture({ fixture: "v1-schema" });
    const before = [
      "{",
      "  // Legacy URL in a comment: https://turborepo.dev/schema.v1.json",
      '  "$schema": { "url": "https://turborepo.dev/schema.v1.json" },',
      '  "tasks": {}',
      "}",
      ""
    ].join("\n");
    write("turbo.json", before);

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
    expect(read("turbo.json")).toBe(before);
  });

  it("supports dry runs without modifying files", () => {
    const { root, read } = useFixture({ fixture: "with-comments" });
    const rootBefore = read("turbo.jsonc");
    const webBefore = read("apps/web/turbo.jsonc");
    const uiBefore = read("packages/ui/turbo.json");
    const docsBefore = read("packages/docs/turbo.json");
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
      result.changes[path.join("packages", "ui", "turbo.json")].action
    ).toBe("unchanged");
    expect(
      result.changes[path.join("packages", "docs", "turbo.json")].action
    ).toBe("unchanged");

    expect(read("turbo.jsonc")).toBe(rootBefore);
    expect(read("apps/web/turbo.jsonc")).toBe(webBefore);
    expect(read("packages/ui/turbo.json")).toBe(uiBefore);
    expect(read("packages/docs/turbo.json")).toBe(docsBefore);
    expect(read("package.json")).toBe(packageJsonBefore);
  });

  it("is idempotent on repeat application and keeps comments", () => {
    const { root, read } = useFixture({ fixture: "with-comments" });

    const firstResult = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });
    expect(firstResult.fatalError).toBeUndefined();
    expect(firstResult.changes["turbo.jsonc"].action).toBe("modified");
    expect(
      firstResult.changes[path.join("apps", "web", "turbo.jsonc")].action
    ).toBe("modified");

    const rootAfterFirst = read("turbo.jsonc");
    const webAfterFirst = read("apps/web/turbo.jsonc");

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
      },
      [path.join("packages", "docs", "turbo.json")]: {
        action: "unchanged",
        additions: 0,
        deletions: 0
      }
    });
    expect(read("turbo.jsonc")).toBe(rootAfterFirst);
    expect(read("apps/web/turbo.jsonc")).toBe(webAfterFirst);
    expect(rootAfterFirst).toContain("// Root schema comment");
    expect(rootAfterFirst).toContain('"https://turborepo.dev/schema.v2.json"');
  });

  it("errors if no turbo config can be found", () => {
    const { root, readOptional } = useFixture({
      fixture: "no-turbo-json"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(readOptional("turbo.json")).toBeUndefined();
    expect(result.fatalError?.message).toMatch(
      /No turbo\.json or turbo\.jsonc found at .*?\. Is the path correct\?/
    );
  });

  it("errors if package.json config exists and has not been migrated", () => {
    const { root, read } = useFixture({ fixture: "old-config" });
    const packageJsonBefore = read("package.json");
    const turboJsonBefore = read("turbo.json");

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError?.message).toMatch(
      'turbo" key detected in package.json. Run `npx @turbo/codemod transform create-turbo-config` first'
    );
    expect(read("package.json")).toBe(packageJsonBefore);
    expect(read("turbo.json")).toBe(turboJsonBefore);
  });

  it("errors if both turbo.json and turbo.jsonc exist", () => {
    const { root, write } = useFixture({ fixture: "v1-schema" });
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

  it("aborts without writing any file when a config cannot be parsed", () => {
    const { root, read, write } = useFixture({ fixture: "with-comments" });
    write("apps/web/turbo.jsonc", '{ "tasks": [ }');
    const rootBefore = read("turbo.jsonc");
    const packageJsonBefore = read("package.json");

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError?.message).toContain(
      `Could not read ${path.join("apps", "web", "turbo.jsonc")}: `
    );
    expect(read("turbo.jsonc")).toBe(rootBefore);
    expect(read("package.json")).toBe(packageJsonBefore);
  });
});
