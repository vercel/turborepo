import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect } from "@jest/globals";
import { ensureDirSync, writeJsonSync } from "fs-extra";
import JSON5 from "json5";
import type { TurboConfigs } from "../src/get-turbo-configs";
import { getTurboConfigs } from "../src/get-turbo-configs";
import { readVltConfigFile } from "../src/vlt";

describe("getTurboConfigs", () => {
  const { useFixture } = setupTestFixtures({
    directory: path.join(__dirname, "../"),
    test: "common"
  });

  it("supports single-package repos", () => {
    const { root } = useFixture({ fixture: `single-package` });
    // eslint-disable-next-line @typescript-eslint/no-non-null-assertion -- We know it's in the fixture.
    const configs = getTurboConfigs(root)!;
    expect(configs).toHaveLength(1);
    expect(configs[0].isRootConfig).toBe(true);
    expect(configs[0].config).toMatchInlineSnapshot(`
      {
        "$schema": "https://turborepo.dev/schema.json",
        "globalEnv": [
          "UNORDERED",
          "CI",
        ],
        "tasks": {
          "build": {
            "dependsOn": [
              "^build",
            ],
          },
          "deploy": {
            "dependsOn": [
              "build",
              "test",
              "lint",
            ],
            "outputs": [],
          },
          "lint": {
            "outputs": [],
          },
          "test": {
            "dependsOn": [
              "build",
            ],
            "inputs": [
              "src/**/*.tsx",
              "src/**/*.ts",
              "test/**/*.ts",
              "test/**/*.tsx",
            ],
            "outputs": [],
          },
        },
      }
    `);
  });

  it("supports repos using workspace configs", () => {
    const { root } = useFixture({ fixture: `workspace-configs` });
    // eslint-disable-next-line @typescript-eslint/no-non-null-assertion -- We know it's in the fixture.
    const configs = getTurboConfigs(root)!;

    expect(configs).toHaveLength(3);
    expect(configs[0].isRootConfig).toBe(true);
    expect(configs[0].config).toMatchInlineSnapshot(`
      {
        "$schema": "https://turborepo.dev/schema.json",
        "globalEnv": [
          "CI",
        ],
        "tasks": {
          "build": {
            "env": [
              "ENV_1",
            ],
          },
        },
      }
    `);
    expect(configs[1].isRootConfig).toBe(false);
    expect(configs[1].config).toMatchInlineSnapshot(`
      {
        "$schema": "https://turborepo.dev/schema.json",
        "extends": [
          "//",
        ],
        "tasks": {
          "build": {
            "env": [
              "ENV_2",
            ],
          },
        },
      }
    `);

    expect(configs[2].isRootConfig).toBe(false);
    expect(configs[2].config).toMatchInlineSnapshot(`
      {
        "$schema": "https://turborepo.dev/schema.json",
        "extends": [
          "//",
        ],
        "tasks": {
          "build": {
            "env": [
              "IS_SERVER",
            ],
          },
        },
      }
    `);
  });

  it("supports repos with old workspace configuration format", () => {
    const { root } = useFixture({ fixture: `old-workspace-config` });
    // eslint-disable-next-line @typescript-eslint/no-non-null-assertion -- We know it's in the fixture.
    const configs = getTurboConfigs(root)!;

    expect(configs).toHaveLength(1);
    expect(configs[0].isRootConfig).toBe(true);
    expect(configs[0].config).toMatchInlineSnapshot(`
      {
        "$schema": "https://turborepo.dev/schema.json",
        "globalDependencies": [
          "**/.env.*local",
        ],
        "tasks": {
          "build": {
            "outputs": [
              ".next/**",
              "!.next/cache/**",
            ],
          },
          "dev": {
            "cache": false,
            "persistent": true,
          },
          "lint": {},
        },
      }
    `);
  });

  it("ignores workspace config globs that leave the root", () => {
    const { root, write } = useFixture({ fixture: "workspace-configs" });
    const outsideWorkspace = path.join(root, "..", "outside-workspace");
    ensureDirSync(outsideWorkspace);
    writeJsonSync(path.join(outsideWorkspace, "turbo.json"), {
      extends: ["//"],
      tasks: {
        build: {
          env: ["OUTSIDE"]
        }
      }
    });
    write(
      "package.json",
      JSON.stringify(
        {
          private: true,
          workspaces: ["apps/*", "../outside-workspace"],
          packageManager: "yarn@1.22.19"
        },
        null,
        2
      )
    );

    const configs = getTurboConfigs(root, { cache: false });
    const configPaths = configs.map(({ turboConfigPath }) =>
      path.relative(root, turboConfigPath)
    );

    expect(configPaths).not.toContain("../outside-workspace/turbo.json");
    expect(
      configPaths.every((configPath) => !configPath.startsWith(".."))
    ).toBe(true);
  });

  it("ignores absolute workspace config globs", () => {
    const { root, write } = useFixture({ fixture: "workspace-configs" });
    const outsideWorkspace = path.join(
      root,
      "..",
      "outside-absolute-workspace"
    );
    ensureDirSync(outsideWorkspace);
    writeJsonSync(path.join(outsideWorkspace, "turbo.json"), {
      extends: ["//"],
      tasks: {
        build: {
          env: ["OUTSIDE"]
        }
      }
    });
    write(
      "package.json",
      JSON.stringify(
        {
          private: true,
          workspaces: [outsideWorkspace],
          packageManager: "yarn@1.22.19"
        },
        null,
        2
      )
    );

    const configs = getTurboConfigs(root, { cache: false });
    const configPaths = configs.map(({ turboConfigPath }) =>
      path.relative(root, turboConfigPath)
    );

    expect(configPaths).not.toContain(
      "../outside-absolute-workspace/turbo.json"
    );
    expect(
      configPaths.every((configPath) => !configPath.startsWith(".."))
    ).toBe(true);
  });

  it.each([
    { format: "a glob", workspaces: "{apps,packages}/*" },
    { format: "a list of globs", workspaces: ["apps/*", "packages/*"] },
    {
      format: "named groups",
      workspaces: { apps: "apps/*", packages: ["packages/*"] }
    }
  ])(
    "supports vlt repos with workspaces declared in vlt.json as $format",
    ({ workspaces }) => {
      const { root, write } = useFixture({ fixture: "workspace-configs" });
      write(
        "package.json",
        JSON.stringify({ private: true, packageManager: "vlt@1.9.0" }, null, 2)
      );
      write("vlt.json", JSON.stringify({ workspaces }, null, 2));

      const configs = getTurboConfigs(root, { cache: false });
      const configPaths = configs.map(({ turboConfigPath }) =>
        path.relative(root, turboConfigPath)
      );

      expect(configPaths.sort()).toEqual([
        "apps/web/turbo.json",
        "packages/ui/turbo.json",
        "turbo.json"
      ]);
    }
  );

  it("falls back to package.json workspaces when vlt.json does not declare any", () => {
    const { root, write } = useFixture({ fixture: "workspace-configs" });
    write("vlt.json", JSON.stringify({ registries: {} }, null, 2));

    const configs = getTurboConfigs(root, { cache: false });

    expect(configs).toHaveLength(3);
  });

  it("supports vlt repos with package.json workspaces declared as a single glob", () => {
    const { root, write } = useFixture({ fixture: "workspace-configs" });
    write(
      "package.json",
      JSON.stringify(
        {
          private: true,
          packageManager: "vlt@1.9.0",
          workspaces: "{apps,packages}/*"
        },
        null,
        2
      )
    );

    const configs = getTurboConfigs(root, { cache: false });
    const configPaths = configs.map(({ turboConfigPath }) =>
      path.relative(root, turboConfigPath)
    );

    expect(configPaths.sort()).toEqual([
      "apps/web/turbo.json",
      "packages/ui/turbo.json",
      "turbo.json"
    ]);
  });

  it("throws when both turbo.json and turbo.jsonc exist", () => {
    const { root } = useFixture({ fixture: "both-configs" });
    expect(() => getTurboConfigs(root)).toThrow(
      /Found both turbo\.json and turbo\.jsonc in the same directory/
    );
  });

  it("rejects symlinked and oversized vlt.json files", () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-vlt-cfg-"));
    const outsideDir = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-vlt-out-"));
    try {
      const target = path.join(outsideDir, "external.json");
      fs.writeFileSync(target, JSON.stringify({ workspaces: ["apps/*"] }));

      const symlinkPath = path.join(tmpDir, "vlt.json");
      fs.symlinkSync(target, symlinkPath);
      expect(() => readVltConfigFile(symlinkPath)).toThrow(/symlink/i);

      const largePath = path.join(tmpDir, "large.json");
      fs.writeFileSync(largePath, JSON.stringify({ workspaces: ["apps/*"] }));
      expect(() => readVltConfigFile(largePath, { maxBytes: 8 })).toThrow(
        /exceeds maximum size/i
      );
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true });
      fs.rmSync(outsideDir, { recursive: true, force: true });
    }
  });
});

// Test JSON5 parsing functionality directly
describe("JSON5 parsing for turbo.jsonc", () => {
  it("correctly parses turbo.jsonc with comments", () => {
    const turboJsoncContent = `{
      // This is a comment in turbo.jsonc
      "$schema": "https://turborepo.dev/schema.json",
      "globalEnv": ["UNORDERED", "CI"], // Another comment
      "tasks": {
        "build": {
          // A workspace's build task depends on dependencies
          "dependsOn": ["^build"]
        },
        "test": {
          "dependsOn": ["build"],
          "outputs": [],
          "inputs": ["src/**/*.tsx", "src/**/*.ts", "test/**/*.ts", "test/**/*.tsx"]
        },
        "lint": {
          "outputs": []
        },
        "deploy": {
          "dependsOn": ["build", "test", "lint"],
          "outputs": []
        }
      }
    }`;

    const parsed: TurboConfigs = JSON5.parse(turboJsoncContent);

    expect(parsed).toMatchObject({
      $schema: "https://turborepo.dev/schema.json",
      globalEnv: ["UNORDERED", "CI"],
      tasks: {
        build: {
          dependsOn: ["^build"]
        },
        test: {
          dependsOn: ["build"],
          outputs: [],
          inputs: [
            "src/**/*.tsx",
            "src/**/*.ts",
            "test/**/*.ts",
            "test/**/*.tsx"
          ]
        },
        lint: {
          outputs: []
        },
        deploy: {
          dependsOn: ["build", "test", "lint"],
          outputs: []
        }
      }
    });
  });
});
