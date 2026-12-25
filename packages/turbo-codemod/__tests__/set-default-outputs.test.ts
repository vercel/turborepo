import path from "node:path";
import { setupTestFixtures } from "@turbo/test-utils";
import { readTurboJson } from "@turbo/utils/turbo-json";
import { SchemaV2, type Schema } from "@turbo/types";
import { describe, it, expect } from "@jest/globals";
import setDefaultOutputs, {
  transformer
} from "../src/transforms/v1/set-default-outputs";

describe("set-default-outputs", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "set-default-outputs"
  });

  it("exports the transform metadata and function", () => {
    expect(setDefaultOutputs.name).toBe("set-default-outputs");
    expect(setDefaultOutputs.description).toBe(
      'Add the "outputs" key with defaults where it is missing in `turbo.json`'
    );
    expect(setDefaultOutputs.introducedIn).toBe("1.7.0");
    expect(setDefaultOutputs.idempotent).toBe(false);
    expect(setDefaultOutputs.transformer).toBe(transformer);
  });

  it("skips when no pipeline key", () => {
    const { root, read, write } = useFixture({ fixture: "no-pipeline" });
    const config: SchemaV2 = {
      $schema: "./docs/public/schema.json",
      globalDependencies: ["$GLOBAL_ENV_KEY"],
      tasks: {
        test: {
          outputs: ["coverage/**/*"],
          dependsOn: ["^build"]
        },
        lint: {
          outputs: []
        },
        dev: {
          cache: false
        },
        build: {
          outputs: ["dist/**/*", ".next/**/*", "!.next/cache/**"],
          dependsOn: ["^build", "$TASK_ENV_KEY", "$ANOTHER_ENV_KEY"]
        }
      }
    };
    const before = JSON.stringify(config, null, 2);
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

  it("migrates turbo.json outputs - basic", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "old-outputs"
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
          outputs: ["foo"]
        },
        "build-two": {},
        "build-three": {
          outputs: ["dist/**", "build/**"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "modified",
          "additions": 1,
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
          outputs: ["foo"]
        },
        "build-two": {},
        "build-three": {
          outputs: ["dist/**", "build/**"]
        }
      }
    });

    expect(readJson("apps/docs/turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      extends: ["//"],
      pipeline: {
        build: {
          outputs: ["dist/**", "build/**"]
        }
      }
    });

    expect(readJson("apps/web/turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      extends: ["//"],
      pipeline: {
        build: {}
      }
    });

    expect(readJson("packages/ui/turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      extends: ["//"],
      pipeline: {
        "build-three": {
          outputs: ["dist/**", "build/**"]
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
          "additions": 0,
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
          "deletions": 2,
        },
      }
    `);
  });

  it("migrates turbo.json outputs - dry", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "old-outputs"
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
          "additions": 1,
          "deletions": 2,
        },
      }
    `);
  });

  it("migrates turbo.json outputs - print", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "old-outputs"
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
          outputs: ["foo"]
        },
        "build-two": {},
        "build-three": {
          outputs: ["dist/**", "build/**"]
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "modified",
          "additions": 1,
          "deletions": 2,
        },
      }
    `);
  });

  it("migrates turbo.json outputs - dry & print", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "old-outputs"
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
          "additions": 1,
          "deletions": 2,
        },
      }
    `);
  });

  it("migrates turbo.json outputs - invalid", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "invalid-outputs"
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
          outputs: ["foo"]
        },
        "build-two": {},
        "build-three": {
          outputs: ["dist/**", "build/**"]
        },
        "garbage-in-numeric-0": {
          outputs: ["dist/**", "build/**"]
        },
        "garbage-in-numeric": {
          outputs: 42
        },
        "garbage-in-string": {
          outputs: "string"
        },
        "garbage-in-empty-string": {
          outputs: ["dist/**", "build/**"]
        },
        "garbage-in-null": {
          outputs: ["dist/**", "build/**"]
        },
        "garbage-in-false": {
          outputs: ["dist/**", "build/**"]
        },
        "garbage-in-true": {
          outputs: true
        },
        "garbage-in-object": {
          outputs: {}
        }
      }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "modified",
          "additions": 5,
          "deletions": 6,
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

  it("migrates turbo.json outputs - config with no outputs", () => {
    // load the fixture for the test
    const { root, read, readOptional } = useFixture({
      fixture: "no-outputs"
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
          dependsOn: ["build-two"],
          outputs: ["dist/**", "build/**"]
        },
        "build-two": {
          cache: false
        },
        "build-three": {
          persistent: true,
          outputs: ["dist/**", "build/**"]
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
    const { root, write } = useFixture({ fixture: "no-outputs" });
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

  it("preserves comments and formatting across root and workspace configs", () => {
    const { root, read, write } = useFixture({ fixture: "with-comments" });
    const rootPackageJson = read("package.json");
    const webPackageJson = read("apps/web/package.json");
    const uiPackageJson = read("packages/ui/package.json");
    const docsPackageJson = read("packages/docs/package.json");
    const docsBefore = read("packages/docs/turbo.json");
    write(
      "packages/ui/turbo.json",
      [
        "{",
        "  /* Workspace ui comment */",
        '  "extends": ["//"],',
        '  "pipeline": {',
        "    // Task test comment",
        '    "test": {',
        '      "inputs": ["src/**"],',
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
    expect(result.changes).toEqual({
      "turbo.jsonc": {
        action: "modified",
        additions: 3,
        deletions: 3
      },
      [path.join("apps", "web", "turbo.jsonc")]: {
        action: "modified",
        additions: 1,
        deletions: 1
      },
      [path.join("packages", "ui", "turbo.json")]: {
        action: "modified",
        additions: 1,
        deletions: 1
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
        '  "$schema": "https://turborepo.dev/schema.json",',
        '  "pipeline": {',
        "    // Build task comment",
        '    "build": {',
        "      // Keep build depends note",
        '      "dependsOn": ["^build"],',
        '      "outputs": ["dist/**"] // keep build output note',
        "    },",
        "    // Lint task comment",
        '    "lint": {',
        "      // Keep lint cache note",
        '      "cache": true',
        "    },",
        "    // Missing outputs task comment",
        '    "test": {',
        "      // Keep test inputs note",
        '      "inputs": [',
        '        "src/**"',
        "      ],",
        '      "outputs": [',
        '        "dist/**",',
        '        "build/**"',
        "      ]",
        "    },",
        "    // Cached false task comment",
        '    "dev": {',
        '      "cache": false',
        "    },",
        '    "docs": {',
        "      // Keep docs schema note",
        '      "schema": "docs.json",',
        "      // Docs outputs note",
        '      "outputs": [',
        '        "dist/**",',
        '        "build/**"',
        "      ] // keep docs inline note",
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
        '  "pipeline": {',
        "    // Workspace task comment",
        '    "build": {',
        "      // Keep workspace depends note",
        '      "dependsOn": ["^build"]',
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
        '      "inputs": [',
        '        "src/**"',
        "      ],",
        '      "outputs": [',
        '        "dist/**",',
        '        "build/**"',
        "      ],",
        "    },",
        "  },",
        "}",
        ""
      ].join("\r\n")
    );

    expect(read("packages/docs/turbo.json")).toBe(docsBefore);
    expect(read("package.json")).toBe(rootPackageJson);
    expect(read("apps/web/package.json")).toBe(webPackageJson);
    expect(read("packages/ui/package.json")).toBe(uiPackageJson);
    expect(read("packages/docs/package.json")).toBe(docsPackageJson);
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
    ).toBe("skipped");
    expect(result.changes[path.join("packages", "docs", "turbo.json")]).toEqual(
      {
        action: "unchanged",
        additions: 0,
        deletions: 0
      }
    );

    expect(read("turbo.jsonc")).toBe(rootBefore);
    expect(read("apps/web/turbo.jsonc")).toBe(webBefore);
    expect(read("packages/ui/turbo.json")).toBe(uiBefore);
    expect(read("packages/docs/turbo.json")).toBe(docsBefore);
    expect(read("package.json")).toBe(packageJsonBefore);
  });

  it("keeps the non-idempotent empty-outputs behavior across repeat applications", () => {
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
    expect(
      firstResult.changes[path.join("packages", "ui", "turbo.json")].action
    ).toBe("modified");

    const secondResult = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });
    expect(secondResult.fatalError).toBeUndefined();
    expect(secondResult.changes["turbo.jsonc"]).toEqual({
      action: "modified",
      additions: 1,
      deletions: 1
    });
    expect(
      secondResult.changes[path.join("apps", "web", "turbo.jsonc")]
    ).toEqual({
      action: "modified",
      additions: 1,
      deletions: 1
    });
    expect(
      secondResult.changes[path.join("packages", "ui", "turbo.json")]
    ).toEqual({
      action: "unchanged",
      additions: 0,
      deletions: 0
    });
    expect(
      secondResult.changes[path.join("packages", "docs", "turbo.json")]
    ).toEqual({
      action: "unchanged",
      additions: 0,
      deletions: 0
    });

    const rootAfterSecond = read("turbo.jsonc");
    const webAfterSecond = read("apps/web/turbo.jsonc");
    const uiAfterSecond = read("packages/ui/turbo.json");

    const thirdResult = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });
    expect(thirdResult.fatalError).toBeUndefined();
    for (const [fileName, change] of Object.entries(thirdResult.changes)) {
      expect({ fileName, change }).toEqual({
        fileName,
        change: { action: "unchanged", additions: 0, deletions: 0 }
      });
    }

    expect(read("turbo.jsonc")).toBe(rootAfterSecond);
    expect(read("apps/web/turbo.jsonc")).toBe(webAfterSecond);
    expect(read("packages/ui/turbo.json")).toBe(uiAfterSecond);
    expect(readTurboJson(path.join(root, "turbo.jsonc")).value).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      pipeline: {
        build: {
          dependsOn: ["^build"],
          outputs: ["dist/**"]
        },
        lint: {
          cache: true,
          outputs: ["dist/**", "build/**"]
        },
        test: {
          inputs: ["src/**"],
          outputs: ["dist/**", "build/**"]
        },
        dev: {
          cache: false
        },
        docs: {
          schema: "docs.json",
          outputs: ["dist/**", "build/**"]
        }
      }
    });
    expect(rootAfterSecond).toContain("// Root schema comment");
    expect(rootAfterSecond).toContain("// Build task comment");
    expect(rootAfterSecond).toContain("// Keep build depends note");
    expect(rootAfterSecond).toContain("// keep build output note");
    expect(rootAfterSecond).toContain("// Keep lint cache note");
    expect(rootAfterSecond).toContain("// Keep test inputs note");
    expect(rootAfterSecond).toContain("// Docs outputs note");
    expect(rootAfterSecond).toContain("// keep docs inline note");
    expect(webAfterSecond).toContain("// Workspace web comment");
    expect(webAfterSecond).toContain("// Keep workspace depends note");
    expect(uiAfterSecond).toContain("/* Workspace ui comment */");
  });

  it("leaves a non-object pipeline key unchanged", () => {
    const { root, read, write } = useFixture({ fixture: "no-pipeline" });
    const before = '{ "pipeline": [] }\n';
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

  it("aborts without writing any file when the root config cannot be parsed", () => {
    const { root, read, write } = useFixture({ fixture: "with-comments" });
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
    const { root, read, write } = useFixture({ fixture: "with-comments" });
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
