import path from "node:path";
import { setupTestFixtures } from "@turbo/test-utils";
import type { SchemaV2 } from "@turbo/types";
import { describe, it, expect } from "@jest/globals";
import migrateEnvVarDependencies, {
  transformer
} from "../src/transforms/v1/migrate-env-var-dependencies";

describe("migrate-env-var-dependencies", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "migrate-env-var-dependencies"
  });

  it("exports the transform metadata and function", () => {
    expect(migrateEnvVarDependencies.name).toBe("migrate-env-var-dependencies");
    expect(migrateEnvVarDependencies.description).toBe(
      'Migrate environment variable dependencies from "dependsOn" to "env" in `turbo.json`'
    );
    expect(migrateEnvVarDependencies.introducedIn).toBe("1.5.0");
    expect(migrateEnvVarDependencies.idempotent).toBeUndefined();
    expect(migrateEnvVarDependencies.transformer).toBe(transformer);
  });

  it("skips when no pipeline key", () => {
    const { root, read, write } = useFixture({
      fixture: "env-dependencies"
    });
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
    write("turbo.json", JSON.stringify(config, null, 2));

    const result = transformer({
      root,
      options: { force: false, dryRun: false, print: false }
    });

    expect(read("turbo.json")).toBe(JSON.stringify(config, null, 2));
    expect(result.fatalError).toBeUndefined();
    expect(result.changes).toEqual({
      "turbo.json": {
        action: "unchanged",
        additions: 0,
        deletions: 0
      }
    });
  });

  describe("transform", () => {
    it("migrates turbo.json env var dependencies - basic", () => {
      const { root, read } = useFixture({ fixture: "env-dependencies" });

      const result = transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(JSON.parse(read("turbo.json"))).toStrictEqual({
        $schema: "https://turborepo.dev/schema.json",
        globalDependencies: [".env"],
        globalEnv: ["NEXT_PUBLIC_API_KEY", "STRIPE_API_KEY"],
        pipeline: {
          build: {
            dependsOn: ["^build"],
            env: ["PROD_API_KEY"],
            outputs: [".next/**", "!.next/cache/**"]
          },
          dev: {
            cache: false
          },
          lint: {
            dependsOn: [],
            env: ["IS_CI"],
            outputs: []
          },
          test: {
            dependsOn: ["test"],
            env: ["IS_CI"],
            outputs: []
          }
        }
      });

      expect(result.fatalError).toBeUndefined();
      expect(result.changes).toMatchInlineSnapshot(`
        {
          "turbo.json": {
            "action": "modified",
            "additions": 5,
            "deletions": 5,
          },
        }
      `);
    });

    it("migrates turbo.json env var dependencies - workspace configs", () => {
      const { root, readJson } = useFixture({
        fixture: "workspace-configs"
      });

      const result = transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(readJson("turbo.json")).toStrictEqual({
        $schema: "https://turborepo.dev/schema.json",
        globalDependencies: [".env"],
        globalEnv: ["NEXT_PUBLIC_API_KEY", "STRIPE_API_KEY"],
        pipeline: {
          build: {
            dependsOn: ["^build"],
            env: ["PROD_API_KEY"],
            outputs: [".next/**", "!.next/cache/**"]
          },
          dev: {
            cache: false
          },
          lint: {
            dependsOn: [],
            env: ["IS_TEST"],
            outputs: []
          },
          test: {
            dependsOn: ["test"],
            env: ["IS_CI"],
            outputs: []
          }
        }
      });

      expect(readJson("apps/web/turbo.json")).toStrictEqual({
        $schema: "https://turborepo.dev/schema.json",
        extends: ["//"],
        pipeline: {
          build: {
            dependsOn: ["build"],
            env: ["ENV_1", "ENV_2"]
          }
        }
      });

      expect(readJson("packages/ui/turbo.json")).toStrictEqual({
        $schema: "https://turborepo.dev/schema.json",
        extends: ["//"],
        pipeline: {
          build: {
            dependsOn: [],
            env: ["IS_SERVER"]
          }
        }
      });

      expect(readJson("apps/docs/turbo.json")).toStrictEqual({
        $schema: "https://turborepo.dev/schema.json",
        extends: ["//"],
        pipeline: {
          build: {
            env: ["ENV_3"]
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
            "additions": 2,
            "deletions": 2,
          },
          "packages/ui/turbo.json": {
            "action": "modified",
            "additions": 1,
            "deletions": 1,
          },
          "turbo.json": {
            "action": "modified",
            "additions": 5,
            "deletions": 5,
          },
        }
      `);
    });

    it("migrates turbo.json env var dependencies - repeat run", () => {
      const { root, read } = useFixture({ fixture: "env-dependencies" });

      const result = transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(JSON.parse(read("turbo.json"))).toStrictEqual({
        $schema: "https://turborepo.dev/schema.json",
        globalDependencies: [".env"],
        globalEnv: ["NEXT_PUBLIC_API_KEY", "STRIPE_API_KEY"],
        pipeline: {
          build: {
            dependsOn: ["^build"],
            env: ["PROD_API_KEY"],
            outputs: [".next/**", "!.next/cache/**"]
          },
          dev: {
            cache: false
          },
          lint: {
            dependsOn: [],
            env: ["IS_CI"],
            outputs: []
          },
          test: {
            dependsOn: ["test"],
            env: ["IS_CI"],
            outputs: []
          }
        }
      });

      expect(result.fatalError).toBeUndefined();
      expect(result.changes).toMatchInlineSnapshot(`
        {
          "turbo.json": {
            "action": "modified",
            "additions": 5,
            "deletions": 5,
          },
        }
      `);

      const repeatResult = transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(repeatResult.fatalError).toBeUndefined();
      expect(repeatResult.changes).toMatchInlineSnapshot(`
        {
          "turbo.json": {
            "action": "unchanged",
            "additions": 0,
            "deletions": 0,
          },
        }
      `);
    });

    it("migrates turbo.json env var dependencies - dry", () => {
      const { root, read } = useFixture({ fixture: "env-dependencies" });

      const turboJson = JSON.parse(read("turbo.json")) as SchemaV2;

      const result = transformer({
        root,
        options: { force: false, dryRun: true, print: false }
      });

      expect(JSON.parse(read("turbo.json"))).toEqual(turboJson);

      expect(result.fatalError).toBeUndefined();
      expect(result.changes).toMatchInlineSnapshot(`
        {
          "turbo.json": {
            "action": "skipped",
            "additions": 5,
            "deletions": 5,
          },
        }
      `);
    });

    it("migrates turbo.json env var dependencies - print", () => {
      const { root, read } = useFixture({ fixture: "env-dependencies" });

      const result = transformer({
        root,
        options: { force: false, dryRun: false, print: true }
      });

      expect(JSON.parse(read("turbo.json"))).toStrictEqual({
        $schema: "https://turborepo.dev/schema.json",
        globalEnv: ["NEXT_PUBLIC_API_KEY", "STRIPE_API_KEY"],
        globalDependencies: [".env"],
        pipeline: {
          build: {
            dependsOn: ["^build"],
            env: ["PROD_API_KEY"],
            outputs: [".next/**", "!.next/cache/**"]
          },
          dev: {
            cache: false
          },
          lint: {
            dependsOn: [],
            env: ["IS_CI"],
            outputs: []
          },
          test: {
            dependsOn: ["test"],
            env: ["IS_CI"],
            outputs: []
          }
        }
      });

      expect(result.fatalError).toBeUndefined();
      expect(result.changes).toMatchInlineSnapshot(`
        {
          "turbo.json": {
            "action": "modified",
            "additions": 5,
            "deletions": 5,
          },
        }
      `);
    });

    it("migrates turbo.json env var dependencies - dry & print", () => {
      const { root, read } = useFixture({ fixture: "env-dependencies" });

      const turboJson = JSON.parse(read("turbo.json")) as SchemaV2;

      const result = transformer({
        root,
        options: { force: false, dryRun: true, print: true }
      });

      expect(JSON.parse(read("turbo.json"))).toEqual(turboJson);

      expect(result.fatalError).toBeUndefined();
      expect(result.changes).toMatchInlineSnapshot(`
        {
          "turbo.json": {
            "action": "skipped",
            "additions": 5,
            "deletions": 5,
          },
        }
      `);
    });

    it("does not change turbo.json if already migrated", () => {
      const { root, read } = useFixture({
        fixture: "migrated-env-dependencies"
      });

      const turboJson = JSON.parse(read("turbo.json")) as SchemaV2;

      const result = transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(JSON.parse(read("turbo.json"))).toEqual(turboJson);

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
          '      "dependsOn": ["$IS_SERVER"]',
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
      expect(
        result.changes[path.join("apps", "web", "turbo.jsonc")].action
      ).toBe("modified");
      expect(
        result.changes[path.join("packages", "ui", "turbo.json")].action
      ).toBe("modified");
      expect(
        result.changes[path.join("packages", "docs", "turbo.json")]
      ).toEqual({
        action: "unchanged",
        additions: 0,
        deletions: 0
      });

      expect(read("turbo.jsonc")).toBe(
        [
          "{",
          "  // Root schema comment",
          '  "$schema": "https://turborepo.dev/schema.json",',
          "  // Global dependencies comment",
          '  "globalDependencies": [',
          "    // keep global note",
          '    ".env"',
          "  ],",
          "  // Existing global env comment",
          '  "globalEnv": [',
          "    // keep global env note",
          '    "EXISTING_GLOBAL",',
          '    "NEXT_PUBLIC_API_KEY",',
          '    "STRIPE_API_KEY"',
          "  ],",
          '  "pipeline": {',
          "    // Build task comment",
          '    "build": {',
          "      // Build outputs comment",
          '      "outputs": ["dist/**"],',
          "      // Build depends comment",
          '      "dependsOn": [',
          "        // keep build dep note",
          '        "^build",',
          '        "lint"',
          "      ],",
          "      // Build env comment",
          '      "env": [',
          "        // keep build env note",
          '        "EXISTING_BUILD",',
          '        "PROD_API_KEY"',
          "      ]",
          "    },",
          "    // Lint task comment",
          '    "lint": {',
          '      "dependsOn": [],',
          '      "outputs": [],',
          '      "env": [',
          '        "IS_CI"',
          "      ]",
          "    },",
          '    "test": {',
          '      "outputs": [],',
          '      "dependsOn": [',
          '        "test"',
          "      ],",
          '      "env": [',
          '        "IS_CI"',
          "      ]",
          "    },",
          '    "dev": {',
          '      "cache": false',
          "    },",
          "    // Env-only task comment",
          '    "docs": {',
          '      "env": ["EXISTING_DOCS"]',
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
          "      // Old depends comment",
          '      "dependsOn": ["build"],',
          "      // Existing env comment",
          '      "env": [',
          "        // Keep workspace env note",
          '        "ENV_1",',
          '        "ENV_2"',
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
          '      "dependsOn": [],',
          '      "env": [',
          '        "IS_SERVER"',
          "      ]",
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
      expect(
        result.changes[path.join("apps", "web", "turbo.jsonc")].action
      ).toBe("skipped");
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
      expect(rootAfterFirst).toContain("// keep global note");
      expect(rootAfterFirst).toContain("// keep build dep note");
      expect(rootAfterFirst).toContain("// keep build env note");
      expect(webAfterFirst).toContain("// Workspace web comment");
      expect(webAfterFirst).toContain("// Keep workspace env note");
      expect(uiAfterFirst).toContain("/* Workspace ui comment */");
    });

    it("keeps existing env keys and does not add dependsOn to env-only tasks", () => {
      const { root, read, write } = useFixture({
        fixture: "env-dependencies"
      });
      write(
        "turbo.json",
        [
          "{",
          '  "pipeline": {',
          '    "existing-env": {',
          '      "env": ["$MY_ENV"],',
          '      "dependsOn": ["^build"]',
          "    },",
          '    "incomplete": {',
          '      "env": ["$MY_ENV"],',
          '      "dependsOn": ["^build", "$SUPER_COOL"]',
          "    },",
          '    "duplicate": {',
          '      "env": ["$MY_ENV"],',
          '      "dependsOn": ["^build", "$MY_ENV"]',
          "    },",
          '    "env-only": {',
          '      "env": ["EXISTING_ONLY"]',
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
        pipeline: {
          "existing-env": {
            env: ["$MY_ENV"],
            dependsOn: ["^build"]
          },
          incomplete: {
            env: ["$MY_ENV", "SUPER_COOL"],
            dependsOn: ["^build"]
          },
          duplicate: {
            env: ["$MY_ENV", "MY_ENV"],
            dependsOn: ["^build"]
          },
          "env-only": {
            env: ["EXISTING_ONLY"]
          }
        }
      });
    });

    it("removes globalDependencies when every entry is an env dependency and skips globals with extends", () => {
      const { root, read, write } = useFixture({
        fixture: "env-dependencies"
      });
      write(
        "turbo.json",
        [
          "{",
          '  "globalDependencies": ["$GLOBAL_ENV"],',
          '  "pipeline": {',
          '    "build": {',
          '      "dependsOn": ["$TASK_ENV"]',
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
        globalEnv: ["GLOBAL_ENV"],
        pipeline: {
          build: {
            dependsOn: [],
            env: ["TASK_ENV"]
          }
        }
      });

      write(
        "turbo.json",
        [
          "{",
          '  "extends": ["//"],',
          '  "globalDependencies": ["$GLOBAL_ENV"],',
          '  "pipeline": {',
          '    "build": {',
          '      "dependsOn": ["$TASK_ENV"]',
          "    }",
          "  }",
          "}",
          ""
        ].join("\n")
      );

      const extendedResult = transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(extendedResult.fatalError).toBeUndefined();
      expect(JSON.parse(read("turbo.json"))).toStrictEqual({
        extends: ["//"],
        globalDependencies: ["$GLOBAL_ENV"],
        pipeline: {
          build: {
            dependsOn: [],
            env: ["TASK_ENV"]
          }
        }
      });
    });

    it("errors if no turbo.json can be found", () => {
      const { root, readOptional } = useFixture({
        fixture: "no-turbo-json"
      });

      expect(readOptional("turbo.json")).toBeUndefined();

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
      const { root } = useFixture({
        fixture: "old-config"
      });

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
      const { root, write } = useFixture({ fixture: "env-dependencies" });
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

    it("aborts without writing any file when a dependsOn entry is not a string", () => {
      const { root, read, write } = useFixture({ fixture: "with-comments" });
      const invalid =
        '{\n  "extends": ["//"],\n  "pipeline": {\n    "build": {\n      "dependsOn": [42]\n    }\n  }\n}\n';
      write("apps/web/turbo.jsonc", invalid);
      const rootBefore = read("turbo.jsonc");

      const result = transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(result.fatalError?.message).toContain(
        "Failed to edit apps/web/turbo.jsonc: pipeline.build.dependsOn[0] must be a string"
      );
      expect(result.changes).toEqual({});
      expect(read("turbo.jsonc")).toBe(rootBefore);
      expect(read("apps/web/turbo.jsonc")).toBe(invalid);
    });

    it("aborts without writing any file when env is not an array", () => {
      const { root, read, write } = useFixture({ fixture: "with-comments" });
      const invalid =
        '{\n  "pipeline": {\n    "build": {\n      "dependsOn": ["$ENV_A"],\n      "env": "not-an-array"\n    }\n  }\n}\n';
      write("turbo.jsonc", invalid);

      const result = transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(result.fatalError?.message).toContain(
        "Failed to edit turbo.jsonc: pipeline.build.env must be an array"
      );
      expect(result.changes).toEqual({});
      expect(read("turbo.jsonc")).toBe(invalid);
    });
  });
});
