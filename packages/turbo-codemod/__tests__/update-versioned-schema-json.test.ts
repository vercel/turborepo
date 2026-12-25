import path from "node:path";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect } from "@jest/globals";
import updateVersionedSchemaJson, {
  transformer,
  getVersionedSchemaUrl
} from "../src/transforms/update-versioned-schema-json";

describe("update-versioned-schema-json", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "update-versioned-schema-json"
  });

  it("exports the transform metadata and function", () => {
    expect(updateVersionedSchemaJson.name).toBe("update-versioned-schema-json");
    expect(updateVersionedSchemaJson.description).toBe(
      'Update the "$schema" property in turbo.json to use the versioned subdomain format (e.g., https://v2-7-5.turborepo.dev/schema.json)'
    );
    expect(updateVersionedSchemaJson.introducedIn).toBe("2.7.5");
    expect(updateVersionedSchemaJson.idempotent).toBe(true);
    expect(updateVersionedSchemaJson.transformer).toBe(transformer);
  });

  it("updates schema URL to versioned subdomain format when toVersion >= 2.7.5", () => {
    const { root, read } = useFixture({
      fixture: "old-schema"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://v2-7-5.turborepo.dev/schema.json",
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

  it("handles higher versions correctly", () => {
    const { root, read } = useFixture({
      fixture: "old-schema"
    });

    const result = transformer({
      root,
      options: {
        force: false,
        dryRun: false,
        print: false,
        toVersion: "2.10.3"
      }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://v2-10-3.turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: ["dist/**"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"].action).toBe("modified");
  });

  it("preserves prerelease in schema URL", () => {
    const { root, read } = useFixture({
      fixture: "old-schema"
    });

    const result = transformer({
      root,
      options: {
        force: false,
        dryRun: false,
        print: false,
        toVersion: "2.7.5-canary.13"
      }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://v2-7-5-canary-13.turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: ["dist/**"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"].action).toBe("modified");
  });

  it("preserves prerelease but strips build metadata", () => {
    const { root, read } = useFixture({
      fixture: "old-schema"
    });

    const result = transformer({
      root,
      options: {
        force: false,
        dryRun: false,
        print: false,
        toVersion: "2.8.0-beta.1+build.123"
      }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://v2-8-0-beta-1.turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: ["dist/**"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"].action).toBe("modified");
  });

  it("does nothing when toVersion is not specified", () => {
    const { root, read } = useFixture({
      fixture: "old-schema"
    });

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
    expect(result.changes).toStrictEqual({});
  });

  it("does nothing when toVersion is below 2.7.5", () => {
    const { root, read } = useFixture({
      fixture: "old-schema"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.4" }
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
    expect(result.changes).toStrictEqual({});
  });

  it("does nothing if schema URL is already the target version", () => {
    const { root, read } = useFixture({
      fixture: "already-versioned"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://v2-7-5.turborepo.dev/schema.json",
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

  it("upgrades outdated versioned schema URL to target version", () => {
    const { root, read } = useFixture({
      fixture: "outdated-versioned"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.8.0" }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://v2-8-0.turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: ["dist/**"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"].action).toBe("modified");
  });

  it("upgrades outdated versioned canary schema URL to target version", () => {
    const { root, read } = useFixture({
      fixture: "outdated-versioned-canary"
    });

    const result = transformer({
      root,
      options: {
        force: false,
        dryRun: false,
        print: false,
        toVersion: "2.9.4-canary.5"
      }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://v2-9-4-canary-5.turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: ["dist/**"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"].action).toBe("modified");
  });

  it("does not modify v1 schema URLs", () => {
    const { root, read } = useFixture({
      fixture: "v1-schema"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.v1.json",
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

  it("migrates v2 schema URL to versioned format", () => {
    const { root, read } = useFixture({
      fixture: "v2-schema"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://v2-7-5.turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: ["dist/**"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"].action).toBe("modified");
  });

  it("migrates turborepo.com schema URL to versioned format", () => {
    const { root, read } = useFixture({
      fixture: "dotcom-schema"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://v2-7-5.turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: ["dist/**"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"].action).toBe("modified");
  });

  it("migrates turbo.build schema URL to versioned format", () => {
    const { root, read } = useFixture({
      fixture: "turbo-build-schema"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://v2-7-5.turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: ["dist/**"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"].action).toBe("modified");
  });

  it("does nothing if no schema is present", () => {
    const { root, read } = useFixture({
      fixture: "no-schema"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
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

  it("updates schema URL in workspace turbo.json files", () => {
    const { root, read } = useFixture({
      fixture: "workspace-configs"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    // Root turbo.json should be updated
    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://v2-7-5.turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: ["dist/**"]
        }
      }
    });

    // Workspace turbo.json files should also be updated
    expect(JSON.parse(read("apps/web/turbo.json"))).toStrictEqual({
      $schema: "https://v2-7-5.turborepo.dev/schema.json",
      extends: ["//"],
      tasks: {
        build: {
          outputs: [".next/**"]
        }
      }
    });

    expect(JSON.parse(read("apps/docs/turbo.json"))).toStrictEqual({
      $schema: "https://v2-7-5.turborepo.dev/schema.json",
      extends: ["//"],
      tasks: {
        dev: {
          persistent: true
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    // Should have 3 modified files
    expect(Object.keys(result.changes)).toHaveLength(3);
    expect(result.changes["turbo.json"].action).toBe("modified");
  });

  it("reports changes but does not modify files in dryRun mode", () => {
    const { root, read } = useFixture({
      fixture: "old-schema"
    });

    const originalContent = read("turbo.json");

    const result = transformer({
      root,
      options: { force: false, dryRun: true, print: false, toVersion: "2.7.5" }
    });

    // File should be unchanged
    expect(read("turbo.json")).toBe(originalContent);
    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"].action).toBe("skipped");
  });

  it("only edits the $schema property, not the URL in comments or other fields", () => {
    const { root, read, write } = useFixture({
      fixture: "multiple-schema-urls"
    });
    const before = [
      "{",
      "  // Legacy URL in a comment: https://turborepo.dev/schema.json",
      '  "$schema": "https://turborepo.dev/schema.json",',
      '  "// NOTE": "Schema docs at https://turborepo.dev/schema.json for reference",',
      '  "tasks": {',
      '    "build": {',
      '      "env": ["https://turborepo.dev/schema.json"]',
      "    }",
      "  }",
      "}",
      ""
    ].join("\n");
    write("turbo.json", before);

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"].action).toBe("modified");
    expect(read("turbo.json")).toBe(
      [
        "{",
        "  // Legacy URL in a comment: https://turborepo.dev/schema.json",
        '  "$schema": "https://v2-7-5.turborepo.dev/schema.json",',
        '  "// NOTE": "Schema docs at https://turborepo.dev/schema.json for reference",',
        '  "tasks": {',
        '    "build": {',
        '      "env": ["https://turborepo.dev/schema.json"]',
        "    }",
        "  }",
        "}",
        ""
      ].join("\n")
    );
  });

  it("updates schema URL in turbo.jsonc files", () => {
    const { root, read } = useFixture({
      fixture: "jsonc-config"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    const content = read("turbo.jsonc") as string;

    // Schema URL should be updated
    expect(content).toContain("https://v2-7-5.turborepo.dev/schema.json");
    expect(content).not.toContain("https://turborepo.dev/schema.json");
    // Comments should be preserved
    expect(content).toContain("// Schema for IDE support");

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.jsonc"].action).toBe("modified");
  });

  it("aborts with error when getTurboConfigs throws (e.g., both turbo.json and turbo.jsonc exist)", () => {
    const { root } = useFixture({
      fixture: "conflicting-configs"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toContain(
      "Found both turbo.json and turbo.jsonc"
    );
  });

  it("aborts when no turbo config exists at root", () => {
    const { root } = useFixture({
      fixture: "no-turbo-config"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toContain(
      "No turbo.json or turbo.jsonc found"
    );
  });

  it("aborts with error when a workspace has conflicting turbo configs", () => {
    const { root } = useFixture({
      fixture: "workspace-conflicting-configs"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toContain(
      "Found both turbo.json and turbo.jsonc"
    );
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
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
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
        '  "$schema": "https://v2-7-5.turborepo.dev/schema.json",',
        "  // Legacy docs: https://turborepo.dev/schema.json",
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
        '  "$schema": "https://v2-7-5.turborepo.dev/schema.json",',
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
        '  "$schema": "https://turborepo.dev/schema.json", // schema note',
        '  "tasks": {',
        '    "build": {}',
        "  }",
        "}",
        ""
      ].join("\r\n")
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.jsonc"].action).toBe("modified");
    expect(read("turbo.jsonc")).toBe(
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://v2-7-5.turborepo.dev/schema.json", // schema note',
        '  "tasks": {',
        '    "build": {}',
        "  }",
        "}",
        ""
      ].join("\r\n")
    );
  });

  it("leaves configs without a string $schema property unchanged", () => {
    const { root, read, write } = useFixture({ fixture: "old-schema" });
    const before = [
      "{",
      "  // Legacy URL in a comment: https://turborepo.dev/schema.json",
      '  "$schema": { "url": "https://turborepo.dev/schema.json" },',
      '  "tasks": {}',
      "}",
      ""
    ].join("\n");
    write("turbo.json", before);

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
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
      options: { force: false, dryRun: true, print: false, toVersion: "2.7.5" }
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
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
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
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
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
    expect(rootAfterFirst).toContain(
      '"https://v2-7-5.turborepo.dev/schema.json"'
    );
  });

  it("aborts when root package.json contains a legacy turbo key", () => {
    const { root, read, write } = useFixture({ fixture: "old-schema" });
    write(
      "package.json",
      JSON.stringify({
        name: "legacy",
        turbo: { tasks: { build: {} } }
      })
    );
    const turboJsonBefore = read("turbo.json");

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false, toVersion: "2.7.5" }
    });

    expect(result.fatalError?.message).toBe(
      '"turbo" key detected in package.json. Run `npx @turbo/codemod transform create-turbo-config` first'
    );
    expect(result.changes).toEqual({});
    expect(read("turbo.json")).toBe(turboJsonBefore);
  });
});

describe("getVersionedSchemaUrl", () => {
  it("throws for an unparseable version string", () => {
    expect(() => getVersionedSchemaUrl("not-a-version")).toThrow(
      "Invalid version: not-a-version"
    );
  });
});
