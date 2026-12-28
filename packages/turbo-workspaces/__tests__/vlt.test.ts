import os from "node:os";
import path from "node:path";
import fs from "fs-extra";
import { describe, it, expect } from "@jest/globals";
import { Logger } from "../src/logger";
import { getWorkspaceDetails } from "../src/get-workspace-details";
import { getPackageManagerMeta } from "../src/install";
import { MANAGERS } from "../src/managers";

function makeWorkspace(files: Record<string, unknown>): string {
  const workspaceRoot = fs.mkdtempSync(
    path.join(os.tmpdir(), "turbo-workspaces-vlt-")
  );

  for (const [filePath, content] of Object.entries(files)) {
    const absolutePath = path.join(workspaceRoot, filePath);
    fs.mkdirSync(path.dirname(absolutePath), { recursive: true });
    if (typeof content === "string") {
      fs.writeFileSync(absolutePath, content);
    } else {
      fs.writeJsonSync(absolutePath, content);
    }
  }

  return workspaceRoot;
}

describe("vlt", () => {
  describe("package manager resolution", () => {
    it("reads vlt from packageManager field", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "vlt@1.9.0" }
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).resolves.toMatchObject({
        packageManager: "vlt"
      });
    });

    it("reads vlt from devEngines.packageManager", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          devEngines: {
            packageManager: {
              name: "vlt",
              version: "1.9.0"
            }
          }
        }
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).resolves.toMatchObject({
        packageManager: "vlt"
      });
    });

    it("lists vlt in the unsupported devEngines.packageManager.name error", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          devEngines: {
            packageManager: {
              name: "pip",
              version: "1.0.0"
            }
          }
        }
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).rejects.toThrow(
        "`devEngines.packageManager.name` must be one of `npm`, `pnpm`, `yarn`, `bun`, `vlt`, `nub`, or `aube`"
      );
    });
  });

  describe("detection", () => {
    it("requires a declaration even when vlt-lock.json is present", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {},
        "vlt-lock.json": "{}"
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).rejects.toThrow(
        "Missing `devEngines.packageManager` or legacy `packageManager` field in package.json"
      );
    });

    it("resolves vlt when packageManager field is set", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "vlt@1.9.0" }
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).resolves.toMatchObject({
        packageManager: "vlt"
      });
    });

    it("keeps a declared package manager over a vlt lockfile", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "pnpm@9.0.0" },
        "vlt-lock.json": "{}"
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).resolves.toMatchObject({
        packageManager: "pnpm"
      });
    });

    it("does not infer vlt from vlt.json", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {},
        "vlt.json": { workspaces: ["packages/*"] }
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).rejects.toThrow(
        "Missing `devEngines.packageManager` or legacy `packageManager` field in package.json"
      );
    });
  });

  describe("getWorkspaceDetails", () => {
    it.each([
      {
        declaration: "packageManager",
        packageJson: { packageManager: "vlt@1.9.0" }
      },
      {
        declaration: "devEngines.packageManager",
        packageJson: {
          devEngines: { packageManager: { name: "vlt", version: "1.9.0" } }
        }
      }
    ])(
      "returns vlt as the package manager when declared with $declaration",
      async ({ packageJson }) => {
        const workspaceRoot = makeWorkspace({
          "package.json": { name: "vlt-project", ...packageJson },
          "vlt.json": { workspaces: ["packages/*"] },
          "vlt-lock.json": "{}",
          "packages/app/package.json": { name: "app" }
        });

        const project = await getWorkspaceDetails({ root: workspaceRoot });

        expect(project.packageManager).toEqual("vlt");
        expect(project.paths.lockfile).toEqual(
          path.join(workspaceRoot, "vlt-lock.json")
        );
        expect(project.paths.workspaceConfig).toEqual(
          path.join(workspaceRoot, "vlt.json")
        );
        expect(project.workspaceData.globs).toEqual(["packages/*"]);
        expect(project.workspaceData.workspaces.map((w) => w.name)).toEqual([
          "app"
        ]);
      }
    );

    it("returns vlt when the workspaces are in pnpm-workspace.yaml", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { name: "vlt-project", packageManager: "vlt@1.9.0" },
        "vlt-lock.json": "{}",
        "pnpm-workspace.yaml": "packages:\n  - packages/*\n"
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });

      expect(project.packageManager).toEqual("vlt");
      expect(project.paths.workspaceConfig).toEqual(
        path.join(workspaceRoot, "pnpm-workspace.yaml")
      );
      expect(project.workspaceData.globs).toEqual(["packages/*"]);
    });

    it("returns the declared package manager when a vlt-lock.json is also present", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { name: "pnpm-project", packageManager: "pnpm@9.0.0" },
        "pnpm-lock.yaml": "lockfileVersion: '9.0'\n",
        "vlt-lock.json": "{}"
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });

      expect(project.packageManager).toEqual("pnpm");
    });
  });

  describe("workspace resolution", () => {
    it.each([
      { format: "a glob", workspaces: "packages/*", globs: ["packages/*"] },
      {
        format: "a list of globs",
        workspaces: ["apps/*", "packages/*"],
        globs: ["apps/*", "packages/*"]
      },
      {
        format: "named groups",
        workspaces: { apps: "apps/*", packages: ["packages/*", "tools/*"] },
        globs: ["apps/*", "packages/*", "tools/*"]
      },
      { format: "an empty list", workspaces: [], globs: [] }
    ])(
      "reads workspaces declared in vlt.json as $format",
      async ({ workspaces, globs }) => {
        const workspaceRoot = makeWorkspace({
          "package.json": {
            packageManager: "vlt@1.9.0",
            workspaces: ["ignored/*"]
          },
          "vlt.json": { workspaces },
          "pnpm-workspace.yaml": "packages:\n  - ignored/*\n"
        });

        const project = await getWorkspaceDetails({ root: workspaceRoot });

        expect(project.workspaceData.globs).toEqual(globs);
        expect(project.paths.workspaceConfig).toEqual(
          path.join(workspaceRoot, "vlt.json")
        );
      }
    );

    it.each([
      { format: "a glob", workspaces: "packages/*", globs: ["packages/*"] },
      {
        format: "a list of globs",
        workspaces: ["apps/*", "packages/*"],
        globs: ["apps/*", "packages/*"]
      },
      {
        format: "a packages list",
        workspaces: { packages: ["packages/*"] },
        globs: ["packages/*"]
      }
    ])(
      "reads workspaces declared in package.json as $format when vlt.json has none",
      async ({ workspaces, globs }) => {
        const workspaceRoot = makeWorkspace({
          "package.json": { packageManager: "vlt@1.9.0", workspaces },
          "vlt.json": { registries: {} },
          "pnpm-workspace.yaml": "packages:\n  - ignored/*\n"
        });

        const project = await getWorkspaceDetails({ root: workspaceRoot });

        expect(project.workspaceData.globs).toEqual(globs);
        expect(project.paths.workspaceConfig).toBeUndefined();
      }
    );

    it("rejects an unsupported vlt.json workspaces value", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "vlt@1.9.0" },
        "vlt.json": { workspaces: null }
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).rejects.toThrow(
        "vlt.json: `workspaces` must be a glob, a list of globs, or named groups of them"
      );
    });

    it("reads workspaces declared in pnpm-workspace.yaml when vlt.json and package.json have none", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "vlt@1.9.0" },
        "pnpm-workspace.yaml": "packages:\n  - packages/*\n"
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });

      expect(project.workspaceData.globs).toEqual(["packages/*"]);
      expect(project.paths.workspaceConfig).toEqual(
        path.join(workspaceRoot, "pnpm-workspace.yaml")
      );
    });

    it("reads no workspaces when none are declared", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "vlt@1.9.0" },
        "vlt.json": {}
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });

      expect(project.workspaceData.globs).toEqual([]);
      expect(project.workspaceData.workspaces).toEqual([]);
      expect(project.paths.workspaceConfig).toBeUndefined();
    });

    it("throws when vlt.json cannot be parsed", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "vlt@1.9.0" },
        "vlt.json": "{ workspaces"
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).rejects.toThrow(/vlt\.json:/);
    });
  });

  describe("manager operations", () => {
    it("creates vlt workspace metadata", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "vlt-project",
          packageManager: "npm@10.0.0",
          workspaces: ["packages/*"],
          devDependencies: { ui: "*" }
        },
        "package-lock.json": "{}",
        "packages/app/package.json": {
          name: "app",
          dependencies: { ui: "*", "is-number": "^7.0.0" }
        },
        "packages/ui/package.json": { name: "ui" }
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.create({
        project,
        to: { name: "vlt", version: "1.9.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      const packageJson = fs.readJsonSync(
        path.join(workspaceRoot, "package.json")
      );
      expect(packageJson.devEngines?.packageManager).toEqual({
        name: "vlt",
        version: "1.9.0"
      });
      expect(packageJson.packageManager).toBeUndefined();
      expect(packageJson.devDependencies).toEqual({ ui: "workspace:*" });
      expect(fs.readJsonSync(path.join(workspaceRoot, "vlt.json"))).toEqual({
        workspaces: ["packages/*"]
      });
      expect(
        fs.readJsonSync(path.join(workspaceRoot, "packages/app/package.json"))
          .dependencies
      ).toEqual({ ui: "workspace:*", "is-number": "^7.0.0" });
    });

    it("keeps other vlt.json fields when creating vlt workspace metadata", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "vlt-project",
          packageManager: "npm@10.0.0",
          workspaces: ["packages/*"]
        },
        "package-lock.json": "{}",
        "vlt.json": {
          registries: { custom: "https://registry.example.com" },
          workspaces: ["stale/*"]
        }
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.create({
        project,
        to: { name: "vlt", version: "1.9.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      expect(fs.readJsonSync(path.join(workspaceRoot, "vlt.json"))).toEqual({
        registries: { custom: "https://registry.example.com" },
        workspaces: ["packages/*"]
      });
    });

    it("keeps named workspace groups when the project already uses vlt", async () => {
      const workspaces = { apps: "apps/*", packages: ["packages/*"] };
      const workspaceRoot = makeWorkspace({
        "package.json": { name: "vlt-project", packageManager: "vlt@1.8.0" },
        "vlt.json": { workspaces },
        "vlt-lock.json": "{}"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.create({
        project,
        to: { name: "vlt", version: "1.9.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      expect(fs.readJsonSync(path.join(workspaceRoot, "vlt.json"))).toEqual({
        workspaces
      });
      expect(
        fs.readJsonSync(path.join(workspaceRoot, "package.json")).devEngines
          ?.packageManager
      ).toEqual({ name: "vlt", version: "1.9.0" });
    });

    it("moves workspaces to vlt.json when the project already uses vlt", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "vlt-project",
          packageManager: "vlt@1.9.0",
          workspaces: ["packages/*"]
        },
        "vlt-lock.json": "{}"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.create({
        project,
        to: { name: "vlt", version: "1.9.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      expect(fs.readJsonSync(path.join(workspaceRoot, "vlt.json"))).toEqual({
        workspaces: ["packages/*"]
      });
    });

    it("creates vlt metadata without workspaces", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "vlt-project",
          packageManager: "npm@10.0.0"
        },
        "package-lock.json": "{}"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.create({
        project,
        to: { name: "vlt", version: "1.9.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      const packageJson = fs.readJsonSync(
        path.join(workspaceRoot, "package.json")
      );
      expect(packageJson.devEngines?.packageManager).toEqual({
        name: "vlt",
        version: "1.9.0"
      });
      expect(fs.existsSync(path.join(workspaceRoot, "vlt.json"))).toEqual(
        false
      );
    });

    it("does not write vlt metadata during dry creation", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "vlt-project",
          packageManager: "npm@10.0.0",
          workspaces: ["packages/*"]
        },
        "package-lock.json": "{}"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.create({
        project,
        to: { name: "vlt", version: "1.9.0" },
        logger: new Logger({ dry: true, interactive: false }),
        options: { dry: true }
      });

      const packageJson = fs.readJsonSync(
        path.join(workspaceRoot, "package.json")
      );
      expect(packageJson.devEngines?.packageManager).toBeUndefined();
      expect(fs.existsSync(path.join(workspaceRoot, "vlt.json"))).toEqual(
        false
      );
    });

    it("removes vlt workspace metadata", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "vlt-project",
          devEngines: {
            packageManager: {
              name: "vlt",
              version: "1.9.0"
            }
          },
          workspaces: ["packages/*"]
        },
        "vlt.json": { workspaces: ["packages/*"] },
        "packages/app/package.json": { name: "app" },
        "packages/app/node_modules/.keep": ""
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.remove({
        project,
        to: { name: "npm", version: "10.0.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      const packageJson = fs.readJsonSync(
        path.join(workspaceRoot, "package.json")
      );
      expect(packageJson.workspaces).toBeUndefined();
      expect(packageJson.devEngines?.packageManager).toBeUndefined();
      expect(fs.existsSync(path.join(workspaceRoot, "vlt.json"))).toEqual(
        false
      );
      expect(
        fs.existsSync(path.join(workspaceRoot, "packages/app/node_modules"))
      ).toEqual(false);
    });

    it("keeps other vlt.json fields when removing vlt workspace metadata", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { name: "vlt-project", packageManager: "vlt@1.9.0" },
        "vlt.json": {
          registries: { custom: "https://registry.example.com" },
          workspaces: ["packages/*"]
        }
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.remove({
        project,
        to: { name: "npm", version: "10.0.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      expect(fs.readJsonSync(path.join(workspaceRoot, "vlt.json"))).toEqual({
        registries: { custom: "https://registry.example.com" }
      });
    });

    it("removes the pnpm-workspace.yaml that vlt read workspaces from", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { name: "vlt-project", packageManager: "vlt@1.9.0" },
        "pnpm-workspace.yaml": "packages:\n  - packages/*\n"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.remove({
        project,
        to: { name: "npm", version: "10.0.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      expect(
        fs.existsSync(path.join(workspaceRoot, "pnpm-workspace.yaml"))
      ).toEqual(false);
    });

    it.each([
      {
        workspaceConfig: "vlt.json",
        content: { workspaces: ["packages/*"] }
      },
      {
        workspaceConfig: "pnpm-workspace.yaml",
        content: "packages:\n  - packages/*\n"
      }
    ])(
      "does not remove vlt metadata in $workspaceConfig during dry removal",
      async ({ workspaceConfig, content }) => {
        const workspaceRoot = makeWorkspace({
          "package.json": {
            name: "vlt-project",
            devEngines: {
              packageManager: {
                name: "vlt",
                version: "1.9.0"
              }
            }
          },
          [workspaceConfig]: content
        });
        const workspaceConfigPath = path.join(workspaceRoot, workspaceConfig);
        const original = fs.readFileSync(workspaceConfigPath, "utf8");
        const project = await getWorkspaceDetails({ root: workspaceRoot });

        await MANAGERS.vlt.remove({
          project,
          to: { name: "npm", version: "10.0.0" },
          logger: new Logger({ dry: true, interactive: false }),
          options: { dry: true }
        });

        const packageJson = fs.readJsonSync(
          path.join(workspaceRoot, "package.json")
        );
        expect(packageJson.devEngines?.packageManager).toEqual({
          name: "vlt",
          version: "1.9.0"
        });
        expect(fs.readFileSync(workspaceConfigPath, "utf8")).toEqual(original);
      }
    );

    it("cleans vlt-lock.json", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "vlt-project",
          packageManager: "vlt@1.9.0"
        },
        "vlt-lock.json": "{}"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.clean({
        project,
        logger: new Logger({ dry: false, interactive: false })
      });

      expect(fs.existsSync(path.join(workspaceRoot, "vlt-lock.json"))).toEqual(
        false
      );
    });

    it("does not clean vlt-lock.json during dry clean", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "vlt-project",
          packageManager: "vlt@1.9.0"
        },
        "vlt-lock.json": "{}"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.clean({
        project,
        logger: new Logger({ dry: true, interactive: false }),
        options: { dry: true }
      });

      expect(fs.existsSync(path.join(workspaceRoot, "vlt-lock.json"))).toEqual(
        true
      );
    });

    it.each([
      {
        manager: "npm" as const,
        version: "10.0.0",
        lockfile: "package-lock.json"
      },
      {
        manager: "pnpm" as const,
        version: "9.0.0",
        lockfile: "pnpm-lock.yaml"
      },
      { manager: "yarn" as const, version: "1.22.19", lockfile: "yarn.lock" },
      { manager: "bun" as const, version: "1.0.1", lockfile: "bun.lockb" },
      { manager: "nub" as const, version: "0.1.0", lockfile: "nub.lock" },
      { manager: "aube" as const, version: "0.1.0", lockfile: "aube-lock.yaml" }
    ])(
      "removes $lockfile when converting from $manager to vlt",
      async ({ manager, version, lockfile }) => {
        const workspaceRoot = makeWorkspace({
          "package.json": {
            name: `${manager}-project`,
            packageManager: `${manager}@${version}`
          },
          [lockfile]: ""
        });
        const project = await getWorkspaceDetails({ root: workspaceRoot });

        await MANAGERS.vlt.convertLock({
          project,
          to: { name: "vlt", version: "1.9.0" },
          logger: new Logger({ dry: false, interactive: false })
        });

        expect(fs.existsSync(path.join(workspaceRoot, lockfile))).toEqual(
          false
        );
      }
    );

    it.each([
      { manager: "nub" as const, version: "0.1.0" },
      { manager: "aube" as const, version: "0.1.0" }
    ])(
      "removes vlt-lock.json when converting from vlt to $manager",
      async ({ manager, version }) => {
        const workspaceRoot = makeWorkspace({
          "package.json": {
            name: "vlt-project",
            packageManager: "vlt@1.9.0"
          },
          "vlt-lock.json": "{}"
        });
        const project = await getWorkspaceDetails({ root: workspaceRoot });

        await MANAGERS[manager].convertLock({
          project,
          to: { name: manager, version },
          logger: new Logger({ dry: false, interactive: false })
        });

        expect(
          fs.existsSync(path.join(workspaceRoot, "vlt-lock.json"))
        ).toEqual(false);
      }
    );

    it("keeps vlt-lock.json when the project already uses vlt", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "vlt-project",
          packageManager: "vlt@1.9.0"
        },
        "vlt-lock.json": "{}"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.vlt.convertLock({
        project,
        to: { name: "vlt", version: "1.9.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      expect(fs.existsSync(path.join(workspaceRoot, "vlt-lock.json"))).toEqual(
        true
      );
    });

    it("converts workspace dependencies when moving from vlt to npm", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { name: "vlt-project", packageManager: "vlt@1.9.0" },
        "vlt.json": { workspaces: ["packages/*"] },
        "packages/app/package.json": {
          name: "app",
          dependencies: { ui: "workspace:*" }
        },
        "packages/ui/package.json": { name: "ui" }
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.npm.create({
        project,
        to: { name: "npm", version: "10.0.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      expect(
        fs.readJsonSync(path.join(workspaceRoot, "packages/app/package.json"))
          .dependencies
      ).toEqual({ ui: "*" });
    });
  });

  describe("getPackageManagerMeta", () => {
    it("returns vlt install details", () => {
      expect(getPackageManagerMeta({ name: "vlt", version: "1.9.0" })).toEqual({
        name: "vlt",
        template: "vlt",
        command: "vlt",
        installArgs: ["install"],
        version: "latest",
        executable: "vlx",
        semver: ">=1.9.0",
        default: true
      });
      expect(getPackageManagerMeta({ name: "vlt" })?.command).toEqual("vlt");
    });

    it("does not support vlt versions older than 1.9.0", () => {
      expect(
        getPackageManagerMeta({ name: "vlt", version: "1.8.0" })
      ).toBeUndefined();
    });
  });

  describe("symlink safety", () => {
    it("refuses to read or overwrite a symlinked vlt.json during conversion", async () => {
      const outsideDir = fs.mkdtempSync(
        path.join(os.tmpdir(), "turbo-vlt-outside-")
      );
      try {
        const externalFile = path.join(outsideDir, "external.json");
        fs.writeJSONSync(externalFile, { untouched: true });

        const workspaceRoot = makeWorkspace({
          "package.json": {
            name: "npm-project",
            workspaces: ["packages/*"],
            packageManager: "npm@10.0.0"
          },
          "packages/ui/package.json": { name: "ui" }
        });
        fs.symlinkSync(externalFile, path.join(workspaceRoot, "vlt.json"));

        const project = await getWorkspaceDetails({ root: workspaceRoot });
        await expect(
          MANAGERS.vlt.create({
            project,
            to: { name: "vlt", version: "1.9.0" },
            logger: new Logger({ dry: false, interactive: false })
          })
        ).rejects.toThrow(/failed to parse|symlink/i);

        expect(fs.readJSONSync(externalFile)).toEqual({ untouched: true });
      } finally {
        fs.rmSync(outsideDir, { recursive: true, force: true });
      }
    });

    it("refuses to overwrite or remove a symlinked vlt.json when removing vlt workspaces", async () => {
      const outsideDir = fs.mkdtempSync(
        path.join(os.tmpdir(), "turbo-vlt-outside-")
      );
      try {
        const externalFile = path.join(outsideDir, "external.json");
        fs.writeJSONSync(externalFile, { untouched: true });

        const workspaceRoot = makeWorkspace({
          "package.json": {
            name: "vlt-project",
            packageManager: "vlt@1.9.0"
          },
          "vlt.json": { workspaces: ["packages/*"] },
          "packages/ui/package.json": { name: "ui" }
        });
        const project = await getWorkspaceDetails({ root: workspaceRoot });

        // Replace vlt.json with a symlink before remove runs
        fs.rmSync(path.join(workspaceRoot, "vlt.json"));
        fs.symlinkSync(externalFile, path.join(workspaceRoot, "vlt.json"));

        await expect(
          MANAGERS.vlt.remove({
            project,
            to: { name: "npm", version: "10.0.0" },
            logger: new Logger({ dry: false, interactive: false })
          })
        ).rejects.toThrow(/failed to parse|symlink/i);

        expect(fs.readJSONSync(externalFile)).toEqual({ untouched: true });
      } finally {
        fs.rmSync(outsideDir, { recursive: true, force: true });
      }
    });

    it("preserves private 0600 permissions on existing vlt.json during create and remove", async () => {
      if (process.platform === "win32") {
        return;
      }

      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "npm-project",
          workspaces: ["packages/*"],
          packageManager: "npm@10.0.0"
        },
        "vlt.json": {
          registries: { private: "https://registry.private.example/" }
        },
        "packages/ui/package.json": { name: "ui" }
      });
      const vltJsonPath = path.join(workspaceRoot, "vlt.json");
      fs.chmodSync(vltJsonPath, 0o600);

      const npmProject = await getWorkspaceDetails({ root: workspaceRoot });
      await MANAGERS.vlt.create({
        project: npmProject,
        to: { name: "vlt", version: "1.9.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      /* eslint-disable no-bitwise -- POSIX mode permission bits */
      expect(fs.lstatSync(vltJsonPath).mode & 0o777).toEqual(0o600);
      /* eslint-enable no-bitwise */

      const vltProject = await getWorkspaceDetails({ root: workspaceRoot });
      await MANAGERS.vlt.remove({
        project: vltProject,
        to: { name: "npm", version: "10.0.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      /* eslint-disable no-bitwise -- POSIX mode permission bits */
      expect(fs.lstatSync(vltJsonPath).mode & 0o777).toEqual(0o600);
      /* eslint-enable no-bitwise */
    });
  });
});
