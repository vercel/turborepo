import os from "node:os";
import path from "node:path";
import execa from "execa";
import fs from "fs-extra";
import { setupTestFixtures } from "@turbo/test-utils";
import type { PackageJson } from "@turbo/utils/types";
import { beforeEach, describe, it, expect, jest } from "@jest/globals";
import { Logger } from "../src/logger";
import { MANAGERS } from "../src/managers";
import {
  generateDetectMatrix,
  generateCreateMatrix,
  generateRemoveMatrix,
  generateReadMatrix,
  generateCleanMatrix,
  generateConvertLockMatrix
} from "./test-utils";

jest.mock("execa", () => jest.fn());

type PackageJsonWithDevEngines = PackageJson & {
  devEngines?: {
    packageManager?: {
      name: string;
      version: string;
    };
    [key: string]: unknown;
  };
};

function makeWorkspace(files: Record<string, unknown>): string {
  const workspaceRoot = fs.mkdtempSync(
    path.join(os.tmpdir(), "turbo-workspaces-managers-")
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

describe("managers", () => {
  const { useFixture } = setupTestFixtures({
    directory: path.join(__dirname, "../")
  });

  describe("detect", () => {
    it.each(generateDetectMatrix())(
      "$project $type project detected by $manager manager - (expect: $result)",
      async ({ project, manager, type, result }) => {
        const { root } = useFixture({ fixture: `./${project}/${type}` });

        const detectResult = await MANAGERS[manager].detect({
          workspaceRoot: root
        });

        expect(detectResult).toEqual(result);
      }
    );
  });

  describe("create", () => {
    it.each(generateCreateMatrix())(
      "creates $manager project from $project $type project (interactive=$interactive, dry=$dry)",
      async ({ project, manager, type, interactive, dry }) => {
        const { root, readJson } = useFixture({
          fixture: `./${project}/${type}`
        });
        const testProject = await MANAGERS[project].read({
          workspaceRoot: root
        });

        expect(testProject.packageManager).toEqual(project);

        await MANAGERS[manager].create({
          project: testProject,
          to: { name: manager, version: "1.2.3" },
          logger: new Logger({ interactive, dry }),
          options: {
            interactive,
            dry
          }
        });

        if (dry) {
          await expect(
            MANAGERS[project].detect({ workspaceRoot: root })
          ).resolves.toEqual(true);
        } else {
          await expect(
            MANAGERS[manager].detect({ workspaceRoot: root })
          ).resolves.toEqual(true);
          const packageJson = readJson<PackageJsonWithDevEngines>(
            path.join(root, "package.json")
          );
          expect(packageJson?.packageManager).toBeUndefined();
          expect(packageJson?.devEngines?.packageManager).toEqual({
            name: manager,
            version: "1.2.3"
          });
        }
      }
    );
  });

  describe("remove", () => {
    it.each(generateRemoveMatrix())(
      "removes $fixtureManager from $fixtureManager $fixtureType project when moving to $toManager (withNodeModules=$withNodeModules, interactive=$interactive, dry=$dry)",
      async ({
        fixtureManager,
        fixtureType,
        toManager,
        withNodeModules,
        interactive,
        dry
      }) => {
        const { root, readJson, readJsonOptional, readYaml, readYamlOptional } =
          useFixture({
            fixture: `./${fixtureManager}/${fixtureType}`
          });
        const project = await MANAGERS[fixtureManager].read({
          workspaceRoot: root
        });
        expect(project.packageManager).toEqual(fixtureManager);

        if (withNodeModules) {
          fs.ensureDirSync(project.paths.nodeModules);
        }

        await MANAGERS[fixtureManager].remove({
          project,
          to: { name: toManager, version: "1.2.3" },
          logger: new Logger({ interactive, dry }),
          options: {
            interactive,
            dry
          }
        });

        if (withNodeModules) {
          expect(fs.existsSync(project.paths.nodeModules)).toEqual(dry);
        }

        const packageJson = readJson<PackageJsonWithDevEngines>(
          project.paths.packageJson
        );
        if (dry) {
          expect(packageJson?.packageManager).toBeDefined();
          expect(packageJson?.packageManager?.split("@")[0]).toEqual(
            fixtureManager
          );
          if (fixtureType === "monorepo") {
            if (fixtureManager === "pnpm") {
              expect(project.paths.workspaceConfig).toBeDefined();
              if (project.paths.workspaceConfig) {
                const workspaceConfig = readYaml<{ packages: Array<string> }>(
                  project.paths.workspaceConfig
                );
                expect(workspaceConfig?.packages).toBeDefined();
                expect(workspaceConfig?.packages).toEqual(
                  project.workspaceData.globs
                );
              }
            } else if (fixtureManager === "vlt") {
              expect(project.paths.workspaceConfig).toBeDefined();
              if (project.paths.workspaceConfig) {
                const workspaceConfig = readJson<{
                  workspaces: Array<string>;
                }>(project.paths.workspaceConfig);
                expect(workspaceConfig?.workspaces).toBeDefined();
                expect(workspaceConfig?.workspaces).toEqual(
                  project.workspaceData.globs
                );
              }
            } else {
              expect(packageJson?.workspaces).toBeDefined();
              expect(packageJson?.workspaces).toEqual(
                project.workspaceData.globs
              );
            }
          }
        } else {
          expect(packageJson?.packageManager).toBeUndefined();
          expect(packageJson?.devEngines?.packageManager).toBeUndefined();
          if (fixtureType === "monorepo") {
            expect(packageJson?.workspaces).toBeUndefined();

            if (fixtureManager === "pnpm") {
              expect(project.paths.workspaceConfig).toBeDefined();
              if (project.paths.workspaceConfig) {
                const workspaceConfig = readYamlOptional<{
                  packages: Array<string>;
                }>(project.paths.workspaceConfig);
                expect(workspaceConfig).toBeUndefined();
              }
            }

            if (fixtureManager === "vlt") {
              expect(project.paths.workspaceConfig).toBeDefined();
              if (project.paths.workspaceConfig) {
                const workspaceConfig = readJsonOptional<{
                  workspaces: Array<string>;
                }>(project.paths.workspaceConfig);
                expect(workspaceConfig).toBeUndefined();
              }
            }
          }
        }
      }
    );

    it("removes matching declarations and preserves declarations for other managers", async () => {
      const { root, readJson, write } = useFixture({
        fixture: "./npm/monorepo"
      });
      const packageJsonPath = path.join(root, "package.json");
      const packageJson = readJson<PackageJsonWithDevEngines>(packageJsonPath);
      if (!packageJson) {
        throw new Error("expected package.json fixture");
      }
      packageJson.packageManager = "pnpm@9.12.3";
      packageJson.devEngines = {
        ...packageJson.devEngines,
        packageManager: {
          name: "bun",
          version: "1.1.0"
        }
      };
      write(packageJsonPath, JSON.stringify(packageJson, null, 2));

      const project = await MANAGERS.npm.read({ workspaceRoot: root });
      await MANAGERS.npm.remove({
        project,
        to: { name: "pnpm", version: "9.12.3" },
        logger: new Logger({ interactive: false, dry: false }),
        options: { interactive: false, dry: false }
      });

      const updatedPackageJson =
        readJson<PackageJsonWithDevEngines>(packageJsonPath);
      expect(updatedPackageJson?.packageManager).toEqual("pnpm@9.12.3");
      expect(updatedPackageJson?.devEngines?.packageManager).toEqual({
        name: "bun",
        version: "1.1.0"
      });
    });

    it("removes both matching declaration fields", async () => {
      const { root, readJson, write } = useFixture({
        fixture: "./npm/monorepo"
      });
      const packageJsonPath = path.join(root, "package.json");
      const packageJson = readJson<PackageJsonWithDevEngines>(packageJsonPath);
      if (!packageJson) {
        throw new Error("expected package.json fixture");
      }
      packageJson.devEngines = {
        ...packageJson.devEngines,
        packageManager: {
          name: "npm",
          version: "10.5.0"
        }
      };
      write(packageJsonPath, JSON.stringify(packageJson, null, 2));

      const project = await MANAGERS.npm.read({ workspaceRoot: root });
      await MANAGERS.npm.remove({
        project,
        to: { name: "pnpm", version: "9.12.3" },
        logger: new Logger({ interactive: false, dry: false }),
        options: { interactive: false, dry: false }
      });

      const updatedPackageJson =
        readJson<PackageJsonWithDevEngines>(packageJsonPath);
      expect(updatedPackageJson?.packageManager).toBeUndefined();
      expect(updatedPackageJson?.devEngines?.packageManager).toBeUndefined();
    });
  });

  describe("read", () => {
    it.each(generateReadMatrix())(
      "reads $toManager workspaces from $fixtureManager $fixtureType project - (shouldThrow: $shouldThrow)",
      async ({ fixtureManager, fixtureType, toManager, shouldThrow }) => {
        const { root, directoryName } = useFixture({
          fixture: `./${fixtureManager}/${fixtureType}`
        });

        const read = async () =>
          MANAGERS[toManager].read({ workspaceRoot: path.join(root) });
        if (shouldThrow) {
          if (toManager === "pnpm") {
            await expect(read).rejects.toThrow("Not a pnpm project");
          } else if (toManager === "yarn") {
            await expect(read).rejects.toThrow("Not a yarn project");
          } else if (toManager === "bun") {
            await expect(read).rejects.toThrow("Not a bun project");
          } else if (toManager === "vlt") {
            await expect(read).rejects.toThrow("Not a vlt project");
          } else {
            await expect(read).rejects.toThrow("Not an npm project");
          }
          return;
        }
        const project = await MANAGERS[toManager].read({
          workspaceRoot: path.join(root)
        });

        expect(project.name).toEqual(
          fixtureType === "monorepo" ? `${toManager}-workspaces` : toManager
        );
        expect(project.packageManager).toEqual(toManager);

        // paths
        expect(project.paths.root).toMatch(new RegExp(`^.*/${directoryName}$`));
        expect(project.paths.packageJson).toMatch(
          new RegExp(`^.*/${directoryName}/package.json$`)
        );

        if (fixtureManager === "pnpm") {
          new RegExp(`^.*/${directoryName}/pnpm-lock.yaml$`);
        } else if (fixtureManager === "yarn") {
          new RegExp(`^.*/${directoryName}/yarn.lock$`);
        } else if (fixtureManager === "npm") {
          new RegExp(`^.*/${directoryName}/package-lock.json$`);
        } else if (fixtureManager === "bun") {
          new RegExp(`^.*/${directoryName}/bun.lockb$`);
        } else if (fixtureManager === "vlt") {
          new RegExp(`^.*/${directoryName}/vlt-lock.json$`);
        } else {
          throw new Error("Invalid fixtureManager");
        }

        if (fixtureType === "non-monorepo") {
          expect(project.workspaceData.workspaces).toEqual([]);
          expect(project.workspaceData.globs).toEqual([]);
        } else {
          expect(project.workspaceData.globs).toEqual(["apps/*", "packages/*"]);
          for (const workspace of project.workspaceData.workspaces) {
            const type = ["web", "docs"].includes(workspace.name)
              ? "apps"
              : "packages";
            expect(workspace.paths.packageJson).toMatch(
              new RegExp(
                `^.*${directoryName}/${type}/${workspace.name}/package.json$`
              )
            );
            expect(workspace.paths.root).toMatch(
              new RegExp(`^.*${directoryName}/${type}/${workspace.name}$`)
            );
          }
        }
      }
    );
  });

  describe("read - alternate workspace format", () => {
    it.each(generateReadMatrix())(
      "reads $toManager workspaces using alternate format from $fixtureManager $fixtureType project - (shouldThrow: $shouldThrow)",
      async ({ fixtureManager, fixtureType, toManager, shouldThrow }) => {
        const { root, directoryName, readJson, write } = useFixture({
          fixture: `./${fixtureManager}/${fixtureType}`
        });

        // alter the fixtures package.json to use the alternate workspace format
        const packageJsonPath = path.join(root, "package.json");
        const packageJson = readJson<PackageJson>(packageJsonPath);
        if (packageJson?.workspaces) {
          packageJson.workspaces = {
            packages: packageJson.workspaces as Array<string>
          };
          write(packageJsonPath, JSON.stringify(packageJson, null, 2));
        }

        const read = async () =>
          MANAGERS[toManager].read({ workspaceRoot: root });
        if (shouldThrow) {
          if (toManager === "pnpm") {
            await expect(read).rejects.toThrow("Not a pnpm project");
          } else if (toManager === "yarn") {
            await expect(read).rejects.toThrow("Not a yarn project");
          } else if (toManager === "bun") {
            await expect(read).rejects.toThrow("Not a bun project");
          } else if (toManager === "vlt") {
            await expect(read).rejects.toThrow("Not a vlt project");
          } else {
            await expect(read).rejects.toThrow("Not an npm project");
          }
          return;
        }
        const project = await MANAGERS[toManager].read({
          workspaceRoot: root
        });

        expect(project.name).toEqual(
          fixtureType === "monorepo" ? `${toManager}-workspaces` : toManager
        );
        expect(project.packageManager).toEqual(toManager);

        // paths
        expect(project.paths.root).toMatch(new RegExp(`^.*/${directoryName}$`));
        expect(project.paths.packageJson).toMatch(
          new RegExp(`^.*/${directoryName}/package.json$`)
        );

        if (fixtureManager === "pnpm") {
          new RegExp(`^.*/${directoryName}/pnpm-lock.yaml$`);
        } else if (fixtureManager === "yarn") {
          new RegExp(`^.*/${directoryName}/yarn.lock$`);
        } else if (fixtureManager === "npm") {
          new RegExp(`^.*/${directoryName}/package-lock.json$`);
        } else if (fixtureManager === "bun") {
          new RegExp(`^.*/${directoryName}/bun.lockb$`);
        } else if (fixtureManager === "vlt") {
          new RegExp(`^.*/${directoryName}/vlt-lock.json$`);
        } else {
          throw new Error("Invalid fixtureManager");
        }

        if (fixtureType === "non-monorepo") {
          expect(project.workspaceData.workspaces).toEqual([]);
          expect(project.workspaceData.globs).toEqual([]);
        } else {
          expect(project.workspaceData.globs).toEqual(["apps/*", "packages/*"]);
          for (const workspace of project.workspaceData.workspaces) {
            const type = ["web", "docs"].includes(workspace.name)
              ? "apps"
              : "packages";
            expect(workspace.paths.packageJson).toMatch(
              new RegExp(
                `^.*${directoryName}/${type}/${workspace.name}/package.json$`
              )
            );
            expect(workspace.paths.root).toMatch(
              new RegExp(`^.*${directoryName}/${type}/${workspace.name}$`)
            );
          }
        }
      }
    );
  });

  describe("clean", () => {
    it.each(generateCleanMatrix())(
      "cleans $fixtureManager $fixtureType project (interactive=$interactive, dry=$dry)",
      async ({ fixtureManager, fixtureType, interactive, dry }) => {
        const { root } = useFixture({
          fixture: `./${fixtureManager}/${fixtureType}`
        });

        const project = await MANAGERS[fixtureManager].read({
          workspaceRoot: root
        });

        expect(project.packageManager).toEqual(fixtureManager);

        await MANAGERS[fixtureManager].clean({
          project,
          logger: new Logger({ interactive, dry }),
          options: {
            interactive,
            dry
          }
        });

        expect(fs.existsSync(project.paths.lockfile)).toEqual(dry);
      }
    );
  });

  describe("convertLock", () => {
    it.each(generateConvertLockMatrix())(
      "converts lockfile for $fixtureManager $fixtureType project to $toManager format (interactive=$interactive, dry=$dry)",
      async ({ fixtureManager, fixtureType, toManager, interactive, dry }) => {
        const { root, exists } = useFixture({
          fixture: `./${fixtureManager}/${fixtureType}`
        });

        const project = await MANAGERS[fixtureManager].read({
          workspaceRoot: root
        });

        expect(project.packageManager).toEqual(fixtureManager);

        await MANAGERS[toManager].convertLock({
          project,
          to: { name: toManager, version: "1.2.3" },
          logger: new Logger(),
          options: {
            interactive,
            dry
          }
        });

        if (fixtureManager !== toManager) {
          expect(exists(project.paths.lockfile)).toEqual(dry);
        } else {
          expect(exists(project.paths.lockfile)).toEqual(true);
        }
      }
    );
  });

  describe("convertLock from bun to yarn", () => {
    beforeEach(() => {
      jest.clearAllMocks();
    });

    const bunWorkspace = (lockfile: "bun.lock" | "bun.lockb") =>
      makeWorkspace({
        "package.json": {
          name: "bun-project",
          packageManager: "bun@1.2.0",
          workspaces: ["packages/*"]
        },
        [lockfile]: ""
      });

    const convertLock = async (root: string) => {
      const project = await MANAGERS.bun.read({ workspaceRoot: root });
      await MANAGERS.yarn.convertLock({
        project,
        to: { name: "yarn", version: "1.22.19" },
        logger: new Logger({ interactive: false }),
        options: { interactive: false }
      });
    };

    it("drops a text bun.lock without running the binary converter", async () => {
      jest.mocked(execa).mockResolvedValue({ stdout: "" } as never);
      const root = bunWorkspace("bun.lock");

      await convertLock(root);

      expect(execa).not.toHaveBeenCalled();
      expect(fs.existsSync(path.join(root, "bun.lock"))).toEqual(false);
      expect(fs.existsSync(path.join(root, "yarn.lock"))).toEqual(false);
    });

    it("keeps everything on a dry run", async () => {
      const root = bunWorkspace("bun.lock");
      const project = await MANAGERS.bun.read({ workspaceRoot: root });

      await MANAGERS.yarn.convertLock({
        project,
        to: { name: "yarn", version: "1.22.19" },
        logger: new Logger({ interactive: false }),
        options: { interactive: false, dry: true }
      });

      expect(execa).not.toHaveBeenCalled();
      expect(fs.existsSync(path.join(root, "bun.lock"))).toEqual(true);
    });

    it("converts a binary bun.lockb into yarn.lock", async () => {
      jest
        .mocked(execa)
        .mockResolvedValue({ stdout: "# yarn lockfile v1\n" } as never);
      const root = bunWorkspace("bun.lockb");

      await convertLock(root);

      expect(execa).toHaveBeenCalledWith(
        "bun",
        ["bun.lockb"],
        expect.objectContaining({ cwd: root })
      );
      expect(fs.readFileSync(path.join(root, "yarn.lock"), "utf8")).toEqual(
        "# yarn lockfile v1\n"
      );
      expect(fs.existsSync(path.join(root, "bun.lockb"))).toEqual(false);
    });
  });
});
