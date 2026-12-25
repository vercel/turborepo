import path from "node:path";
import { setupTestFixtures } from "@turbo/test-utils";
import { type Schema } from "@turbo/types";
import { describe, it, expect } from "@jest/globals";
import { ensureDirSync, writeJsonSync } from "fs-extra";
import migrateDotEnv, { transformer } from "../src/transforms/migrate-dot-env";

describe("migrate-dot-env", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "migrate-dot-env"
  });

  it("exports the transform metadata and function", () => {
    expect(migrateDotEnv.name).toBe("migrate-dot-env");
    expect(migrateDotEnv.description).toBe(
      'Migrate the "dotEnv" entries to "inputs" in `turbo.json`'
    );
    expect(migrateDotEnv.introducedIn).toBe("2.0.0-canary.0");
    expect(migrateDotEnv.transformer).toBe(transformer);
  });

  it("migrates turbo.json dot-env - basic", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "with-dot-env"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalDependencies: [".env"],
      tasks: {
        "build-one": {
          inputs: ["$TURBO_DEFAULT$", "build-one/.env"]
        },
        "build-two": {
          inputs: ["build-two/main.js", "build-two/.env"]
        },
        "build-three": {}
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

  it("migrates turbo.json dot-env - workspace configs", () => {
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
      tasks: {
        "build-one": {
          inputs: ["$TURBO_DEFAULT$", "build-one/.env"]
        },
        "build-two": {
          inputs: ["build-two/**/*.ts", "build-two/.env"]
        },
        "build-three": {}
      }
    });

    expect(readJson("apps/docs/turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      extends: ["//"],
      tasks: {
        build: {}
      }
    });

    expect(readJson("apps/web/turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      extends: ["//"],
      tasks: {
        build: {
          inputs: ["src/**/*.ts", ".env"]
        }
      }
    });

    expect(readJson("packages/ui/turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      extends: ["//"],
      tasks: {
        "build-three": {
          inputs: ["$TURBO_DEFAULT$", ".env"]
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

  it("does not migrate workspace configs outside the root", () => {
    const { root, readJson, write } = useFixture({
      fixture: "workspace-configs"
    });
    const outsideWorkspace = path.join(root, "..", "outside-workspace");
    const outsideConfig = {
      extends: ["//"],
      tasks: {
        build: {
          dotEnv: [".env"]
        }
      }
    };
    ensureDirSync(outsideWorkspace);
    writeJsonSync(path.join(outsideWorkspace, "turbo.json"), outsideConfig);
    write(
      "package.json",
      JSON.stringify(
        {
          private: true,
          workspaces: ["apps/*", "packages/*", "../outside-workspace"],
          packageManager: "yarn@1.22.19"
        },
        null,
        2
      )
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(readJson(path.join(outsideWorkspace, "turbo.json"))).toStrictEqual(
      outsideConfig
    );
    expect(result.fatalError).toBeUndefined();
    expect(result.changes).not.toHaveProperty(
      "../outside-workspace/turbo.json"
    );
  });

  it("migrates turbo.json dot-env - dry", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "with-dot-env"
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
          "additions": 3,
          "deletions": 4,
        },
      }
    `);
  });

  it("migrates turbo.json dot-env - print", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "with-dot-env"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: true }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalDependencies: [".env"],
      tasks: {
        "build-one": {
          inputs: ["$TURBO_DEFAULT$", "build-one/.env"]
        },
        "build-three": {},
        "build-two": {
          inputs: ["build-two/main.js", "build-two/.env"]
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

  it("migrates turbo.json dot-env - dry & print", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "with-dot-env"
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
          "additions": 3,
          "deletions": 4,
        },
      }
    `);
  });

  it("migrates turbo.json dot-env - config with no pipeline", () => {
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
      tasks: {}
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

  it("migrates turbo.json dot-env - config with no dot env", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "no-dot-env"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      tasks: {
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
        '    "test": {',
        '      "dotEnv": [".env"],',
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
      deletions: 6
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
        "      // Build outputs comment",
        '      "outputs": [',
        '        "dist/**"',
        "      ],",
        '      "inputs": [',
        '        "$TURBO_DEFAULT$",',
        '        "build/.env"',
        "      ]",
        "    },",
        '    "test": {',
        '      "inputs": [',
        "        // keep this note",
        '        "test/**/*.ts",',
        '        "test/.env"',
        "      ]",
        "    },",
        '    "lint": {}',
        "  },",
        '  "ui": "tui",',
        '  "globalDependencies": [',
        '    ".env"',
        "  ]",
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
        '      "inputs": [',
        '        "$TURBO_DEFAULT$",',
        '        ".env"',
        "      ]",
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
        '      "inputs": [',
        '        "$TURBO_DEFAULT$",',
        '        ".env"',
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
    expect(rootAfterFirst).toContain("// Build outputs comment");
    expect(rootAfterFirst).toContain("// keep this note");
    expect(webAfterFirst).toContain("// Workspace web comment");
    expect(uiAfterFirst).toContain("/* Workspace ui comment */");
  });

  it("keeps empty and null dotEnv behavior", () => {
    const { root, read, write } = useFixture({
      fixture: "with-dot-env"
    });
    write(
      "turbo.json",
      [
        "{",
        '  "globalDotEnv": null,',
        '  "tasks": {',
        '    "build": {',
        '      "dotEnv": []',
        "    },",
        '    "test": {',
        '      "dotEnv": null,',
        '      "inputs": ["test/**/*.ts"]',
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
      tasks: {
        build: {
          inputs: ["$TURBO_DEFAULT$"]
        },
        test: {
          inputs: ["test/**/*.ts"]
        }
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

  it("aborts cleanly when a dotEnv value is not an array", () => {
    const { root, read, write } = useFixture({
      fixture: "with-dot-env"
    });
    const before = [
      "{",
      '  "tasks": {',
      '    "build": {',
      '      "dotEnv": ".env"',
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

    expect(result.fatalError?.message).toBe(
      "Failed to edit turbo.json: tasks.build.dotEnv must be an array"
    );
    expect(result.changes).toEqual({});
    expect(read("turbo.json")).toBe(before);
  });

  it("errors if package.json config exists and has not been migrated", () => {
    const { root, read, write } = useFixture({
      fixture: "with-dot-env"
    });
    const turboBefore = read("turbo.json");
    write(
      "package.json",
      JSON.stringify(
        {
          name: "old-config",
          turbo: {
            pipeline: {
              build: {
                dotEnv: [".env"]
              }
            }
          }
        },
        null,
        2
      )
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError?.message).toBe(
      '"turbo" key detected in package.json. Run `npx @turbo/codemod transform create-turbo-config` first'
    );
    expect(result.changes).toEqual({});
    expect(read("turbo.json")).toBe(turboBefore);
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

  it("errors if both turbo.json and turbo.jsonc exist", () => {
    const { root, write } = useFixture({ fixture: "with-dot-env" });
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
});
