import path from "node:path";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect } from "@jest/globals";
import stabilizeEnvMode, {
  transformer
} from "../src/transforms/v1/stabilize-env-mode";

describe("stabilize-env-mode", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "stabilize-env-mode"
  });

  it("exports the transform metadata and function", () => {
    expect(stabilizeEnvMode.name).toBe("stabilize-env-mode");
    expect(stabilizeEnvMode.description).toBe(
      "Rewrite experimentalPassThroughEnv and experimentalGlobalPassThroughEnv"
    );
    expect(stabilizeEnvMode.introducedIn).toBe("1.10.0");
    expect(stabilizeEnvMode.transformer).toBe(transformer);
  });

  it("leaves a config without a pipeline key unchanged", () => {
    const { root, read, write } = useFixture({
      fixture: "has-old"
    });
    const before = [
      "{",
      '  "$schema": "https://turborepo.dev/schema.json",',
      '  "experimentalGlobalPassThroughEnv": ["GLOBAL_PASSTHROUGH"],',
      '  "tasks": {',
      '    "build": {',
      '      "experimentalPassThroughEnv": ["TASK_PASSTHROUGH"]',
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

  it("migrates env-mode has-both", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "has-both"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalPassThroughEnv: [
        "EXPERIMENTAL_GLOBAL_PASSTHROUGH",
        "GLOBAL_PASSTHROUGH"
      ],
      pipeline: {
        build: {
          passThroughEnv: ["EXPERIMENTAL_TASK_PASSTHROUGH", "TASK_PASSTHROUGH"]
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

  it("migrates env-mode has-duplicates", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "has-duplicates"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalPassThroughEnv: [
        "DUPLICATE_GLOBAL",
        "EXPERIMENTAL_GLOBAL_PASSTHROUGH",
        "GLOBAL_PASSTHROUGH"
      ],
      pipeline: {
        build: {
          passThroughEnv: [
            "DUPLICATE_TASK",
            "EXPERIMENTAL_TASK_PASSTHROUGH",
            "TASK_PASSTHROUGH"
          ]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "modified",
          "additions": 3,
          "deletions": 4,
        },
      }
    `);
  });

  it("migrates env-mode has-empty", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "has-empty"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalPassThroughEnv: [],
      pipeline: {
        build: {
          passThroughEnv: []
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

  it("migrates env-mode has-neither", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "has-neither"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      pipeline: {
        build: {}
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

  it("migrates env-mode has-new", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "has-new"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalPassThroughEnv: ["GLOBAL_PASSTHROUGH"],
      pipeline: {
        build: {
          passThroughEnv: ["TASK_PASSTHROUGH"]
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

  it("migrates env-mode has-old", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "has-old"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalPassThroughEnv: ["GLOBAL_PASSTHROUGH"],
      pipeline: {
        build: {
          passThroughEnv: ["TASK_PASSTHROUGH"]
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

  it("migrates env-mode workspace-configs", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "workspace-configs"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalPassThroughEnv: [
        "EXPERIMENTAL_GLOBAL_PASSTHROUGH",
        "GLOBAL_PASSTHROUGH"
      ],
      pipeline: {
        build: {
          passThroughEnv: ["EXPERIMENTAL_TASK_PASSTHROUGH", "TASK_PASSTHROUGH"]
        }
      }
    });

    expect(JSON.parse(read("apps/docs/turbo.json"))).toStrictEqual({
      extends: ["//"],
      pipeline: {
        build: {
          passThroughEnv: [
            "DOCS_TASK_PASSTHROUGH",
            "EXPERIMENTAL_DOCS_TASK_PASSTHROUGH"
          ]
        }
      }
    });

    expect(JSON.parse(read("apps/website/turbo.json"))).toStrictEqual({
      extends: ["//"],
      pipeline: {
        build: {
          passThroughEnv: [
            "EXPERIMENTAL_WEBSITE_TASK_PASSTHROUGH",
            "WEBSITE_TASK_PASSTHROUGH"
          ]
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
        "apps/website/turbo.json": {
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
    const { root, write } = useFixture({ fixture: "has-old" });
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

  it("preserves comments, formatting, key order and CRLF across root and workspace configs", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    const rootPackageJson = read("package.json");
    const webPackageJson = read("apps/web/package.json");
    const uiPackageJson = read("packages/ui/package.json");
    write(
      "packages/ui/turbo.json",
      [
        "{",
        "  /* Workspace ui comment */",
        '  "extends": ["//"],',
        '  "pipeline": {',
        "    // Task test comment",
        '    "test": {',
        '      "experimentalPassThroughEnv": ["UI_LEGACY", "UI_DUPLICATE"],',
        '      "passThroughEnv": ["UI_EXISTING", "UI_DUPLICATE"],',
        "    },",
        "  },",
        "}",
        ""
      ].join("\r\n")
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.jsonc"]).toEqual({
      action: "modified",
      additions: 3,
      deletions: 3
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
        '  "globalPassThroughEnv": [',
        '    "EXISTING_GLOBAL",',
        '    "LEGACY_GLOBAL"',
        "  ],",
        '  "pipeline": {',
        "    // Build task comment",
        '    "build": {',
        '      "passThroughEnv": [',
        '        "EXISTING_BUILD",',
        '        "LEGACY_BUILD"',
        "      ],",
        "      // Build outputs comment",
        '      "outputs": ["dist/**"]',
        "    },",
        '    "lint": {},',
        '    "dev": {',
        "      // Dev passthrough comment",
        '      "passThroughEnv": [',
        '        "LEGACY_DEV_A",',
        '        "LEGACY_DEV_B"',
        "      ]",
        "    }",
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
        "      /* Old task passthrough comment */",
        '      "passThroughEnv": ["LEGACY_WEB"]',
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
        "    // Task test comment",
        '    "test": {',
        '      "passThroughEnv": [',
        '        "UI_DUPLICATE",',
        '        "UI_EXISTING",',
        '        "UI_LEGACY"',
        "      ],",
        "    },",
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
    expect(rootAfterFirst).toContain("// Build task comment");
    expect(rootAfterFirst).toContain("// Build outputs comment");
    expect(rootAfterFirst).toContain("// Dev passthrough comment");
    expect(webAfterFirst).toContain("// Workspace web comment");
    expect(webAfterFirst).toContain("/* Old task passthrough comment */");
    expect(uiAfterFirst).toContain("/* Workspace ui comment */");
    expect(uiAfterFirst).toContain("// Task test comment");
  });

  it("deduplicates and sorts existing canonical arrays", () => {
    const { root, read, write } = useFixture({
      fixture: "has-old"
    });
    write(
      "turbo.json",
      [
        "{",
        '  "globalPassThroughEnv": ["B", "A", "A"],',
        '  "pipeline": {',
        '    "build": {',
        '      "passThroughEnv": ["D", "C", "C"]',
        "    }",
        "  }",
        "}",
        ""
      ].join("\n")
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      globalPassThroughEnv: ["A", "B"],
      pipeline: {
        build: {
          passThroughEnv: ["C", "D"]
        }
      }
    });
  });

  it("keeps empty and null passthrough env behavior", () => {
    const { root, read, write } = useFixture({
      fixture: "has-old"
    });
    write(
      "turbo.json",
      [
        "{",
        '  "experimentalGlobalPassThroughEnv": null,',
        '  "globalPassThroughEnv": [],',
        '  "pipeline": {',
        '    "build": {',
        '      "experimentalPassThroughEnv": null,',
        '      "passThroughEnv": []',
        "    },",
        '    "test": {',
        '      "experimentalPassThroughEnv": "not-an-array",',
        '      "passThroughEnv": null',
        "    }",
        "  }",
        "}",
        ""
      ].join("\n")
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      globalPassThroughEnv: [],
      pipeline: {
        build: {
          passThroughEnv: []
        },
        test: {}
      }
    });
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
