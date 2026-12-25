import path from "node:path";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect } from "@jest/globals";
import transformEnvLiteralsToWildcards, {
  transformer
} from "../src/transforms/v1/transform-env-literals-to-wildcards";

describe("transform-env-literals-to-wildcards", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "transform-env-literals-to-wildcards"
  });

  it("exports the transform metadata and function", () => {
    expect(transformEnvLiteralsToWildcards.name).toBe(
      "transform-env-literals-to-wildcards"
    );
    expect(transformEnvLiteralsToWildcards.description).toBe(
      "Rewrite env fields to distinguish wildcards from literals"
    );
    expect(transformEnvLiteralsToWildcards.introducedIn).toBe("1.10.0");
    expect(transformEnvLiteralsToWildcards.transformer).toBe(transformer);
  });

  it("leaves a config without a pipeline key unchanged", () => {
    const { root, read, write } = useFixture({
      fixture: "needs-rewriting"
    });
    const before = [
      "{",
      '  "$schema": "https://turborepo.dev/schema.json",',
      '  "globalEnv": ["ROOT_*"],',
      '  "tasks": {',
      '    "build": {',
      '      "env": ["TASK_*"]',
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

  it("migrates wildcards has-empty", () => {
    // load the fixture for the test
    const { root, read } = useFixture({
      fixture: "has-empty"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalEnv: [],
      globalPassThroughEnv: [],
      pipeline: {
        build: {
          env: [],
          passThroughEnv: []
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

  it("migrates env-mode has-nothing", () => {
    // load the fixture for the test
    const { root, read } = useFixture({
      fixture: "has-nothing"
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

  it("migrates env-mode needs-rewriting", () => {
    // load the fixture for the test
    const { root, read } = useFixture({
      fixture: "needs-rewriting"
    });

    // run the transformer
    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      globalEnv: ["NO!", "\\!!!", "\\!!!"],
      globalPassThroughEnv: ["DOES", "\\*\\*BOLD\\*\\*", "WORK"],
      pipeline: {
        build: {
          env: ["PLAIN", "SMALL_PRINT\\*"],
          passThroughEnv: ["PASSWORD", "\\*\\*\\*\\*\\*"]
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
      globalEnv: ["\\!\\*!\\*"],
      globalPassThroughEnv: ["\\!\\*!\\*"],
      pipeline: {
        build: {
          env: ["NO_ROOT_ENV", "\\!\\*!\\*ROOT"],
          passThroughEnv: ["NO_ROOT_PASSTHROUGH_ENV", "\\!\\*!\\*ROOT"]
        }
      }
    });

    expect(JSON.parse(read("apps/docs/turbo.json"))).toStrictEqual({
      extends: ["//"],
      pipeline: {
        build: {
          env: ["NO_DOCS_ENV", "\\!\\*!\\*DOCS"],
          passThroughEnv: ["NO_DOCS_PASSTHROUGH_ENV", "\\!\\*!\\*DOCS"]
        }
      }
    });

    expect(JSON.parse(read("apps/website/turbo.json"))).toStrictEqual({
      extends: ["//"],
      pipeline: {
        build: {
          env: ["NO_WEBSITE_ENV", "\\!\\*!\\*WEBSITE"],
          passThroughEnv: ["NO_WEBSITE_PASSTHROUGH_ENV", "\\!\\*!\\*WEBSITE"]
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

  it("does not re-escape already escaped env literals", () => {
    const { root, read, write } = useFixture({
      fixture: "needs-rewriting"
    });
    write(
      "turbo.json",
      JSON.stringify(
        {
          globalEnv: ["ALREADY_\\*", "RAW_*", "\\!ESCAPED"],
          pipeline: { build: {} }
        },
        null,
        2
      )
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(JSON.parse(read("turbo.json"))).toStrictEqual({
      globalEnv: ["ALREADY_\\*", "RAW_\\*", "\\!ESCAPED"],
      pipeline: { build: {} }
    });
    expect(result.changes["turbo.json"].action).toBe("modified");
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
        '      "env": ["UI_*"],',
        '      "passThroughEnv": ["UI_PASS*"],',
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
      additions: 4,
      deletions: 4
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
        "  // Global env comment",
        '  "globalEnv": [',
        "    // Keep this note",
        '    "ROOT_\\\\*_ENV",',
        '    "\\\\!ROOT_ENV"',
        "  ],",
        '  "globalPassThroughEnv": ["ROOT_PASS\\\\*"],',
        '  "pipeline": {',
        "    // Build task comment",
        '    "build": {',
        '      "env": [',
        "        // Keep build note",
        '        "BUILD_\\\\*",',
        '        "PLAIN"',
        "      ],",
        '      "passThroughEnv": ["BUILD_PASS\\\\*"],',
        "      // Build outputs comment",
        '      "outputs": ["dist/**"]',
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
        '  "pipeline": {',
        "    // Workspace task comment",
        '    "dev": {',
        "      /* Workspace env comment */",
        '      "env": ["WEB_\\\\*"],',
        '      "passThroughEnv": ["\\\\!WEB_PASS\\\\*"]',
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
        '      "env": ["UI_\\\\*"],',
        '      "passThroughEnv": ["UI_PASS\\\\*"],',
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
      result.changes[path.join("packages", "ui", "turbo.json")].action
    ).toBe("skipped");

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
    expect(rootAfterFirst).toContain("// Keep this note");
    expect(rootAfterFirst).toContain("// Build task comment");
    expect(rootAfterFirst).toContain("// Build outputs comment");
    expect(webAfterFirst).toContain("// Workspace web comment");
    expect(webAfterFirst).toContain("/* Workspace env comment */");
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
    const { root, write } = useFixture({ fixture: "needs-rewriting" });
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

  it("aborts without writing any file when an env entry is not a string", () => {
    const { root, read, write } = useFixture({
      fixture: "with-comments"
    });
    const invalid = '{\n  "globalEnv": [42],\n  "pipeline": {}\n}\n';
    write("turbo.jsonc", invalid);
    const webBefore = read("apps/web/turbo.jsonc");

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError?.message).toContain(
      "Failed to edit turbo.jsonc: globalEnv[0] must be a string"
    );
    expect(result.changes).toEqual({});
    expect(read("turbo.jsonc")).toBe(invalid);
    expect(read("apps/web/turbo.jsonc")).toBe(webBefore);
  });
});
