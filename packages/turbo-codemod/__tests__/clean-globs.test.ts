import path from "node:path";
import fs from "fs-extra";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect } from "@jest/globals";
import cleanGlobs, {
  transformer,
  fixGlobPattern
} from "../src/transforms/v1/clean-globs";

describe("clean-globs", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "clean-globs"
  });

  it("exports the transform metadata and function", () => {
    expect(cleanGlobs.name).toBe("clean-globs");
    expect(cleanGlobs.description).toBe(
      "Automatically clean up invalid globs from your 'turbo.json' file"
    );
    expect(cleanGlobs.introducedIn).toBe("1.11.0");
    expect(cleanGlobs.idempotent).toBeUndefined();
    expect(cleanGlobs.transformer).toBe(transformer);
    expect(fixGlobPattern("**md")).toBe("**/*md");
  });

  it("basic", () => {
    const { root } = useFixture({
      fixture: "clean-globs"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toMatchInlineSnapshot(`
      {
        "turbo.json": {
          "action": "modified",
          "additions": 3,
          "deletions": 3,
        },
      }
    `);
  });

  it("handles missing pipeline key without crashing", () => {
    const { root } = useFixture({
      fixture: "no-pipeline"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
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

  it("cleans globalDependencies globs", () => {
    const { root, read } = useFixture({
      fixture: "global-dependencies"
    });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(result.changes["turbo.json"].action).toBe("modified");
    expect(JSON.parse(read("turbo.json"))).toMatchObject({
      globalDependencies: ["../../app-store/**", "**/result.json"],
      pipeline: { build: { outputs: ["../../app-store/**"] } }
    });
  });

  it("cleans globalDependencies globs without a pipeline key", () => {
    const { root, read, write } = useFixture({
      fixture: "global-dependencies"
    });
    write("turbo.json", '{ "globalDependencies": ["**/**/result.json"] }\n');

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    expect(read("turbo.json")).toBe(
      '{ "globalDependencies": ["**/result.json"] }\n'
    );
  });

  it("collapses back-to-back doublestars", () => {
    const badGlobPatterns = [
      ["../../app-store/**/**", "../../app-store/**"],
      ["**/**/result.json", "**/result.json"],
      ["**/**/**/**", "**"],
      ["**/foo/**/**/bar/**", "**/foo/**/bar/**"],
      ["**/foo/**/**/**/bar/**/**", "**/foo/**/bar/**"],
      ["**/foo/**/**/**/**/bar/**/**/**", "**/foo/**/bar/**"]
    ];

    for (const [input, output] of badGlobPatterns) {
      expect(fixGlobPattern(input)).toBe(output);
    }
  });

  it("doesn't update valid globs and prints a message", () => {
    expect(fixGlobPattern("a/b/c/*")).toBe("a/b/c/*");
  });

  it("transforms '**ext' to '**/*ext'", () => {
    const badGlobPatterns = [
      ["cypress/integration/**.test.ts", "cypress/integration/**/*.test.ts"],
      ["scripts/**.mjs", "scripts/**/*.mjs"],
      ["scripts/**.js", "scripts/**/*.js"],
      ["src/types/generated/**.ts", "src/types/generated/**/*.ts"],
      ["**md", "**/*md"],
      ["**txt", "**/*txt"],
      ["**html", "**/*html"]
    ];

    for (const [input, output] of badGlobPatterns) {
      expect(fixGlobPattern(input)).toBe(output);
    }
  });

  it("transforms 'pre**' to pre*/**", () => {
    const badGlobPatterns = [
      ["pre**", "pre*/**"],
      ["pre**/foo", "pre*/**/foo"],
      ["pre**/foo/bar", "pre*/**/foo/bar"],
      ["pre**/foo/bar/baz", "pre*/**/foo/bar/baz"],
      ["pre**/foo/bar/baz/qux", "pre*/**/foo/bar/baz/qux"]
    ];

    for (const [input, output] of badGlobPatterns) {
      expect(fixGlobPattern(input)).toBe(output);
    }
  });

  it("should collapse back-to-back doublestars to a single doublestar", () => {
    expect(fixGlobPattern("../../app-store/**/**")).toBe("../../app-store/**");
    expect(fixGlobPattern("**/**/result.json")).toBe("**/result.json");
  });

  it("should change **.ext to **/*.ext", () => {
    expect(fixGlobPattern("**.js")).toBe("**/*.js");
    expect(fixGlobPattern("**.json")).toBe("**/*.json");
    expect(fixGlobPattern("**.ext")).toBe("**/*.ext");
  });

  it("should change prefix** to prefix*/**", () => {
    expect(fixGlobPattern("app**")).toBe("app*/**");
    expect(fixGlobPattern("src**")).toBe("src*/**");
    expect(fixGlobPattern("prefix**")).toBe("prefix*/**");
  });

  it("should collapse back-to-back doublestars and change **.ext to **/*.ext", () => {
    expect(fixGlobPattern("../../app-store/**/**/*.js")).toBe(
      "../../app-store/**/*.js"
    );
    expect(fixGlobPattern("**/**/result.json")).toBe("**/result.json");
  });

  it("should collapse back-to-back doublestars and change prefix** to prefix*/**", () => {
    expect(fixGlobPattern("../../app-store/**/**prefix**")).toBe(
      "../../app-store/**/*prefix*/**"
    );
    expect(fixGlobPattern("**/**/prefix**")).toBe("**/prefix*/**");
  });

  it("should not treat the negation of a glob as a folder name prefix", () => {
    expect(fixGlobPattern("!**/dist")).toBe("!**/dist");
    expect(fixGlobPattern("!**/node_modules")).toBe("!**/node_modules");
    expect(fixGlobPattern("!**/generated")).toBe("!**/generated");
  });

  it("should clean the body of a negated glob and keep the negation", () => {
    expect(fixGlobPattern("!pre**")).toBe("!pre*/**");
    expect(fixGlobPattern("!**md")).toBe("!**/*md");
    expect(fixGlobPattern("!**/**/result.json")).toBe("!**/result.json");
  });

  it("keeps negated root-matching inputs and outputs unchanged", () => {
    const { root } = useFixture({ fixture: "clean-globs" });

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeUndefined();
    const { pipeline } = fs.readJsonSync(path.join(root, "turbo.json"));
    expect(pipeline.case_2.inputs).toEqual(["!**/dist", "!**/node_modules"]);
    expect(pipeline.case_2.outputs).toEqual(["!**/dist", "!**/node_modules"]);
  });

  it("should not modify valid glob patterns", () => {
    expect(fixGlobPattern("src/**/*.js")).toBe("src/**/*.js");
    expect(fixGlobPattern("src/**/test/*.js")).toBe("src/**/test/*.js");
    expect(fixGlobPattern("src/**/test/**/*.js")).toBe("src/**/test/**/*.js");
    expect(fixGlobPattern("src/**/test/**/result.json")).toBe(
      "src/**/test/**/result.json"
    );
  });

  it("should handle glob patterns with non-ASCII characters", () => {
    expect(fixGlobPattern("src/日本語/**/*.js")).toBe("src/日本語/**/*.js");
    expect(fixGlobPattern("src/中文/**/*.json")).toBe("src/中文/**/*.json");
    expect(fixGlobPattern("src/русский/**/*.ts")).toBe("src/русский/**/*.ts");
  });

  it("should handle glob patterns with emojis", () => {
    expect(fixGlobPattern("src/👋**/*.js")).toBe("src/👋*/**/*.js");
    expect(fixGlobPattern("src/🌎**/*.json")).toBe("src/🌎*/**/*.json");
    expect(fixGlobPattern("src/🚀**/*.ts")).toBe("src/🚀*/**/*.ts");
  });

  it("errors if both turbo.json and turbo.jsonc exist", () => {
    const { root, write } = useFixture({ fixture: "clean-globs" });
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

  it("preserves comments, formatting, key order, trailing commas and CRLF across root and workspace configs", () => {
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
        '      "inputs": ["scripts/**.js"],',
        '      "outputs": ["scripts/**.mjs"],',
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
    expect(result.changes["turbo.jsonc"].action).toBe("modified");
    expect(result.changes["turbo.jsonc"].additions).toBeGreaterThan(0);
    expect(result.changes[path.join("apps", "web", "turbo.jsonc")]).toEqual({
      action: "modified",
      additions: 2,
      deletions: 2
    });
    expect(result.changes[path.join("packages", "ui", "turbo.json")]).toEqual({
      action: "modified",
      additions: 1,
      deletions: 1
    });
    expect(result.changes[path.join("packages", "docs", "turbo.json")]).toEqual(
      {
        action: "unchanged",
        additions: 0,
        deletions: 0
      }
    );

    expect(read("turbo.jsonc")).toBe(
      [
        "{",
        "  // Root schema comment",
        '  "$schema": "https://turborepo.dev/schema.json",',
        '  "pipeline": {',
        "    // Build task comment",
        '    "build": {',
        '      "inputs": [',
        "        // Keep build note",
        '        "../../app-store/**",',
        '        "**/result.json"',
        "      ],",
        '      "outputs": [',
        '        "cypress/integration/**/*.test.ts", // keep inline note',
        '        "!**/dist"',
        "      ]",
        "    },",
        "    // Lint task comment",
        '    "lint": {',
        '      "inputs": ["src/**/*.ts"],',
        '      "outputs": []',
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
        '    "dev": {',
        "      /* Workspace input comment */",
        '      "inputs": ["**/*md", "src/**/*.js"],',
        '      "outputs": [',
        "        // Keep output note",
        '        "!pre*/**",',
        '        "dist/**"',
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
        "    // Task test comment",
        '    "test": {',
        '      "inputs": ["scripts/**/*.js"],',
        '      "outputs": ["scripts/**/*.mjs"],',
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

    const rootAfterFirst = read("turbo.jsonc");
    const webAfterFirst = read("apps/web/turbo.jsonc");
    const uiAfterFirst = read("packages/ui/turbo.json");
    const docsAfterFirst = read("packages/docs/turbo.json");

    const secondResult = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(secondResult.fatalError).toBeUndefined();
    for (const [fileName, change] of Object.entries(secondResult.changes)) {
      expect({ fileName, change }).toEqual({
        fileName,
        change: { action: "unchanged", additions: 0, deletions: 0 }
      });
    }

    expect(read("turbo.jsonc")).toBe(rootAfterFirst);
    expect(read("apps/web/turbo.jsonc")).toBe(webAfterFirst);
    expect(read("packages/ui/turbo.json")).toBe(uiAfterFirst);
    expect(read("packages/docs/turbo.json")).toBe(docsAfterFirst);
    expect(rootAfterFirst).toContain("// Root schema comment");
    expect(rootAfterFirst).toContain("// Keep build note");
    expect(rootAfterFirst).toContain("// keep inline note");
    expect(webAfterFirst).toContain("/* Workspace input comment */");
    expect(webAfterFirst).toContain("// Keep output note");
    expect(uiAfterFirst).toContain("/* Workspace ui comment */");
  });

  it("errors if no turbo.json can be found", () => {
    const { root, readOptional } = useFixture({ fixture: "no-turbo-json" });

    expect(readOptional("turbo.json")).toBeUndefined();

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toMatch(
      /No turbo\.json or turbo\.jsonc found at .*?\. Is the path correct\?/
    );
  });

  it("errors if package.json config exists and has not been migrated", () => {
    const { root, write } = useFixture({ fixture: "no-pipeline" });
    write(
      "package.json",
      JSON.stringify({ name: "old-config", turbo: {} }, null, 2)
    );

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError).toBeDefined();
    expect(result.fatalError?.message).toMatch(
      'turbo" key detected in package.json. Run `npx @turbo/codemod transform create-turbo-config` first'
    );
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

  it("aborts without writing any file when a glob entry is not a string", () => {
    const { root, read, write } = useFixture({ fixture: "with-comments" });
    const invalid =
      '{\n  "pipeline": {\n    "build": {\n      "inputs": [42]\n    }\n  }\n}\n';
    write("turbo.jsonc", invalid);
    const webBefore = read("apps/web/turbo.jsonc");

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(result.fatalError?.message).toContain(
      "Failed to edit turbo.jsonc: pipeline.build.inputs[0] must be a string"
    );
    expect(result.changes).toEqual({});
    expect(read("turbo.jsonc")).toBe(invalid);
    expect(read("apps/web/turbo.jsonc")).toBe(webBefore);
  });
});
