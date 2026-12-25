import path from "node:path";
import execa from "execa";
import fs from "fs-extra";
import * as managers from "@turbo/utils/managers";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect, jest, beforeEach } from "@jest/globals";
import { getWorkspaceDetails, convert, install } from "../src";
import { generateConvertMatrix } from "./test-utils";

jest.mock("execa", () => jest.fn());

describe("Node entrypoint", () => {
  const { useFixture } = setupTestFixtures({
    directory: path.join(__dirname, "../")
  });

  beforeEach(() => {
    jest.clearAllMocks();
    jest.mocked(execa).mockResolvedValue({
      stdout: "# yarn lockfile v1\n",
      stderr: "",
      exitCode: 0,
      command: "",
      failed: false,
      timedOut: false,
      isCanceled: false,
      killed: false
    } as any);
  });

  describe("install", () => {
    it("should use shell option on Windows for all package managers", async () => {
      const originalPlatform = process.platform;
      Object.defineProperty(process, "platform", {
        value: "win32"
      });

      const { root } = useFixture({
        fixture: `./bun/monorepo`
      });

      const mockProject = {
        name: "test-project",
        description: undefined,
        packageManager: "bun" as const,
        paths: {
          root,
          packageJson: path.join(root, "package.json"),
          lockfile: path.join(root, "bun.lockb"),
          nodeModules: path.join(root, "node_modules")
        },
        workspaceData: {
          globs: ["apps/*", "packages/*"],
          workspaces: []
        }
      };

      await install({
        project: mockProject,
        to: { name: "bun", version: "1.0.1" },
        options: { dry: false }
      });

      expect(execa).toHaveBeenCalledWith("bun", ["install"], {
        cwd: root,
        preferLocal: true,
        shell: true,
        stdin: "ignore"
      });

      Object.defineProperty(process, "platform", {
        value: originalPlatform
      });
    });

    it("should not use shell option on non-Windows platforms", async () => {
      const originalPlatform = process.platform;
      Object.defineProperty(process, "platform", {
        value: "darwin"
      });

      const { root } = useFixture({
        fixture: `./bun/monorepo`
      });

      const mockProject = {
        name: "test-project",
        description: undefined,
        packageManager: "bun" as const,
        paths: {
          root,
          packageJson: path.join(root, "package.json"),
          lockfile: path.join(root, "bun.lockb"),
          nodeModules: path.join(root, "node_modules")
        },
        workspaceData: {
          globs: ["apps/*", "packages/*"],
          workspaces: []
        }
      };

      await install({
        project: mockProject,
        to: { name: "bun", version: "1.0.1" },
        options: { dry: false }
      });

      expect(execa).toHaveBeenCalledWith("bun", ["install"], {
        cwd: root,
        preferLocal: true,
        shell: false,
        stdin: "ignore"
      });

      Object.defineProperty(process, "platform", {
        value: originalPlatform
      });
    });

    it.each([
      {
        manager: "npm" as const,
        version: "8.19.2",
        lockfile: "package-lock.json",
        installArgs: ["install"]
      },
      {
        manager: "pnpm" as const,
        version: "7.29.1",
        lockfile: "pnpm-lock.yaml",
        installArgs: ["install", "--fix-lockfile"]
      },
      {
        manager: "yarn" as const,
        version: "1.22.19",
        lockfile: "yarn.lock",
        installArgs: ["install"]
      },
      {
        manager: "bun" as const,
        version: "1.0.1",
        lockfile: "bun.lockb",
        installArgs: ["install"]
      },
      {
        manager: "vlt" as const,
        version: "1.9.0",
        lockfile: "vlt-lock.json",
        installArgs: ["install"]
      }
    ])(
      "should use stdin: ignore for $manager to prevent hanging in non-interactive environments",
      async ({ manager, version, lockfile, installArgs }) => {
        const { root } = useFixture({
          fixture: `./${manager}/monorepo`
        });

        const mockProject = {
          name: "test-project",
          description: undefined,
          packageManager: manager,
          paths: {
            root,
            packageJson: path.join(root, "package.json"),
            lockfile: path.join(root, lockfile),
            nodeModules: path.join(root, "node_modules")
          },
          workspaceData: {
            globs: ["apps/*", "packages/*"],
            workspaces: []
          }
        };

        await install({
          project: mockProject,
          to: { name: manager, version },
          options: { dry: false }
        });

        expect(execa).toHaveBeenCalledWith(
          manager,
          installArgs,
          expect.objectContaining({
            stdin: "ignore"
          })
        );
      }
    );
  });

  describe("convert", () => {
    it.each([
      {
        fixtureManager: "npm" as const,
        toManager: "yarn" as const,
        lockfile: "package-lock.json"
      },
      {
        fixtureManager: "pnpm" as const,
        toManager: "npm" as const,
        lockfile: "pnpm-lock.yaml"
      },
      {
        fixtureManager: "yarn" as const,
        toManager: "npm" as const,
        lockfile: "yarn.lock"
      },
      {
        fixtureManager: "vlt" as const,
        toManager: "npm" as const,
        lockfile: "vlt-lock.json"
      }
    ])(
      "preserves $lockfile during dry-run conversion from $fixtureManager to $toManager",
      async ({ fixtureManager, toManager, lockfile }) => {
        const mockedGetAvailablePackageManagers = jest
          .spyOn(managers, "getAvailablePackageManagers")
          .mockResolvedValue({
            npm: "8.19.2",
            yarn: "1.22.19",
            pnpm: "7.29.1",
            bun: "1.0.1",
            nub: "0.1.0",
            aube: "0.1.0",
            vlt: "1.9.0"
          });

        const { root } = useFixture({
          fixture: `./${fixtureManager}/monorepo`
        });
        const lockfilePath = path.join(root, lockfile);

        try {
          expect(fs.existsSync(lockfilePath)).toBe(true);

          await expect(
            convert({
              root,
              to: toManager,
              options: { interactive: false, dry: true }
            })
          ).resolves.toBeUndefined();

          expect(fs.existsSync(lockfilePath)).toBe(true);
        } finally {
          mockedGetAvailablePackageManagers.mockRestore();
        }
      }
    );

    it.each(generateConvertMatrix())(
      "detects $fixtureType project using $fixtureManager and converts to $toManager (interactive=$interactive dry=$dry install=$install)",
      async ({
        fixtureManager,
        fixtureType,
        toManager,
        interactive,
        dry,
        install
      }) => {
        const mockedGetAvailablePackageManagers = jest
          .spyOn(managers, "getAvailablePackageManagers")
          .mockResolvedValue({
            npm: "8.19.2",
            yarn: "1.22.19",
            pnpm: "7.29.1",
            bun: "1.0.1",
            nub: "0.1.0",
            aube: "0.1.0",
            vlt: "1.9.0"
          });

        const { root } = useFixture({
          fixture: `./${fixtureManager}/${fixtureType}`
        });

        // read
        const details = await getWorkspaceDetails({ root });
        expect(details.packageManager).toBe(fixtureManager);

        // convert
        const convertWrapper = () =>
          convert({
            root,
            to: toManager,
            options: { interactive, dry, skipInstall: !install }
          });

        if (fixtureManager === toManager) {
          await expect(convertWrapper()).rejects.toThrow(
            "You are already using this package manager"
          );
        } else {
          await expect(convertWrapper()).resolves.toBeUndefined();
          // read again
          const convertedDetails = await getWorkspaceDetails({
            root
          });
          expect(mockedGetAvailablePackageManagers).toHaveBeenCalled();

          if (dry) {
            expect(convertedDetails.packageManager).toBe(fixtureManager);
          } else {
            if (install) {
              expect(execa).toHaveBeenCalled();
            }
            expect(convertedDetails.packageManager).toBe(toManager);
          }
        }

        mockedGetAvailablePackageManagers.mockRestore();
      }
    );
  });
});
