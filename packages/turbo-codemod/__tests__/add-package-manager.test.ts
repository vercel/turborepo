import fs from "fs-extra";
import * as turboWorkspaces from "@turbo/workspaces";
import * as managers from "@turbo/utils/managers";
import type { PackageManager } from "@turbo/utils/types";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect, jest } from "@jest/globals";
import { transformer } from "../src/transforms/add-package-manager";
import type { TransformerOptions } from "../src/types";
import { getWorkspaceDetailsMockReturnValue } from "./test-utils";

jest.mock<typeof import("@turbo/workspaces")>("@turbo/workspaces", () => ({
  __esModule: true,
  ...jest.requireActual("@turbo/workspaces")
}));

interface TestCase {
  name: string;
  fixture: string;
  existingPackageManagerString: string | undefined;
  existingDevEnginesPackageManager:
    | { name: string; version: string }
    | undefined;
  packageManager: PackageManager;
  packageManagerVersion: string;
  options: TransformerOptions;
  result: {
    changes: Record<
      string,
      {
        action: "modified" | "skipped" | "unchanged" | "error";
      }
    >;
  };
}

const TEST_CASES: Array<TestCase> = [
  {
    name: "basic",
    fixture: "no-package-manager",
    existingPackageManagerString: undefined,
    existingDevEnginesPackageManager: undefined,
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    options: { force: false, dryRun: false, print: false },
    result: {
      changes: {
        "package.json": {
          action: "modified"
        }
      }
    }
  },
  {
    name: "dry",
    fixture: "no-package-manager",
    existingPackageManagerString: undefined,
    existingDevEnginesPackageManager: undefined,
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    options: { force: false, dryRun: true, print: false },
    result: {
      changes: {
        "package.json": {
          action: "skipped"
        }
      }
    }
  },
  {
    name: "print",
    fixture: "no-package-manager",
    existingPackageManagerString: undefined,
    existingDevEnginesPackageManager: undefined,
    packageManager: "yarn",
    packageManagerVersion: "1.2.3",
    options: { force: false, dryRun: false, print: true },
    result: {
      changes: {
        "package.json": {
          action: "modified"
        }
      }
    }
  },
  {
    name: "print & dry",
    fixture: "no-package-manager",
    existingPackageManagerString: undefined,
    existingDevEnginesPackageManager: undefined,
    packageManager: "pnpm",
    packageManagerVersion: "1.2.3",
    options: { force: false, dryRun: true, print: true },
    result: {
      changes: {
        "package.json": {
          action: "skipped"
        }
      }
    }
  },
  {
    name: "basic",
    fixture: "has-package-manager",
    existingPackageManagerString: "npm@1.2.3",
    existingDevEnginesPackageManager: undefined,
    packageManager: "npm",
    packageManagerVersion: "1.2.3",
    options: { force: false, dryRun: false, print: false },
    result: {
      changes: {}
    }
  },
  {
    name: "basic",
    fixture: "wrong-package-manager",
    existingPackageManagerString: "turbo@1.7.0",
    existingDevEnginesPackageManager: undefined,
    packageManager: "pnpm",
    packageManagerVersion: "1.2.3",
    options: { force: false, dryRun: false, print: false },
    result: {
      changes: {}
    }
  },
  {
    name: "basic",
    fixture: "has-dev-engines-package-manager",
    existingPackageManagerString: undefined,
    existingDevEnginesPackageManager: { name: "npm", version: "1.2.3" },
    packageManager: "npm",
    packageManagerVersion: "1.2.3",
    options: { force: false, dryRun: false, print: false },
    result: {
      changes: {}
    }
  },
  {
    name: "merge devEngines",
    fixture: "has-dev-engines",
    existingPackageManagerString: undefined,
    existingDevEnginesPackageManager: undefined,
    packageManager: "pnpm",
    packageManagerVersion: "9.12.3",
    options: { force: false, dryRun: false, print: false },
    result: {
      changes: {
        "package.json": {
          action: "modified"
        }
      }
    }
  }
];

describe("add-package-manager-2", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "add-package-manager"
  });

  it.each(TEST_CASES)(
    "$fixture - $name with $packageManager@$packageManagerVersion using $options",
    async ({
      fixture,
      existingPackageManagerString,
      existingDevEnginesPackageManager,
      packageManager,
      packageManagerVersion,
      options,
      result
    }) => {
      const { root, read } = useFixture({ fixture });

      const mockGetAvailablePackageManagers = jest
        .spyOn(managers, "getAvailablePackageManagers")
        .mockResolvedValue({
          pnpm: packageManager === "pnpm" ? packageManagerVersion : undefined,
          npm: packageManager === "npm" ? packageManagerVersion : undefined,
          yarn: packageManager === "yarn" ? packageManagerVersion : undefined,
          bun: packageManager === "bun" ? packageManagerVersion : undefined,
          nub: packageManager === "nub" ? packageManagerVersion : undefined,
          aube: packageManager === "aube" ? packageManagerVersion : undefined,
          vlt: packageManager === "vlt" ? packageManagerVersion : undefined
        });

      const mockGetWorkspaceDetails = jest
        .spyOn(turboWorkspaces, "getWorkspaceDetails")
        .mockResolvedValue(
          getWorkspaceDetailsMockReturnValue({
            root,
            packageManager
          })
        );

      const beforePackageJson = JSON.parse(read("package.json"));
      expect(beforePackageJson.packageManager).toEqual(
        existingPackageManagerString
      );
      expect(beforePackageJson.devEngines?.packageManager).toEqual(
        existingDevEnginesPackageManager
      );

      const transformerResult = await transformer({
        root,
        options
      });

      if (
        existingPackageManagerString === undefined &&
        existingDevEnginesPackageManager === undefined
      ) {
        expect(mockGetAvailablePackageManagers).toHaveBeenCalled();
        expect(mockGetWorkspaceDetails).toHaveBeenCalled();
      }

      const afterPackageJson = JSON.parse(read("package.json"));
      expect(afterPackageJson.packageManager).toEqual(
        existingPackageManagerString
      );
      expect(afterPackageJson.devEngines?.packageManager).toEqual(
        options.dryRun || existingPackageManagerString
          ? existingDevEnginesPackageManager
          : existingDevEnginesPackageManager || {
              name: packageManager,
              version: packageManagerVersion
            }
      );
      if (fixture === "has-dev-engines" && !options.dryRun) {
        expect(afterPackageJson.devEngines.runtime).toEqual({
          name: "node",
          version: "22.0.0"
        });
      }

      expect(transformerResult.changes).toMatchObject(result.changes);

      const repeatResult = await transformer({
        root,
        options
      });
      expect(repeatResult.fatalError).toBeUndefined();
      expect(repeatResult.changes).toMatchObject({});

      mockGetAvailablePackageManagers.mockRestore();
      mockGetWorkspaceDetails.mockRestore();
    }
  );

  describe("errors", () => {
    it("unable to determine workspace manager", async () => {
      const { root, read } = useFixture({ fixture: "no-package-manager" });

      const mockGetWorkspaceDetails = jest
        .spyOn(turboWorkspaces, "getWorkspaceDetails")
        .mockRejectedValue(undefined);

      expect(JSON.parse(read("package.json")).packageManager).toBeUndefined();
      const result = await transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(mockGetWorkspaceDetails).toHaveBeenCalledTimes(1);

      expect(result.fatalError?.message).toMatch(
        /Unable to determine package manager for .*?/
      );

      mockGetWorkspaceDetails.mockRestore();
    });

    it("unable to determine package manager version", async () => {
      const { root, read } = useFixture({ fixture: "no-package-manager" });

      const mockGetAvailablePackageManagers = jest
        .spyOn(managers, "getAvailablePackageManagers")
        .mockResolvedValue({
          pnpm: undefined,
          npm: undefined,
          yarn: undefined,
          bun: undefined,
          nub: undefined,
          aube: undefined,
          vlt: undefined
        });

      const mockGetWorkspaceDetails = jest
        .spyOn(turboWorkspaces, "getWorkspaceDetails")
        .mockResolvedValue(
          getWorkspaceDetailsMockReturnValue({
            root,
            packageManager: "npm"
          })
        );

      expect(JSON.parse(read("package.json")).packageManager).toBeUndefined();
      const result = await transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(mockGetAvailablePackageManagers).toHaveBeenCalledTimes(1);
      expect(mockGetWorkspaceDetails).toHaveBeenCalledTimes(1);

      expect(result.fatalError?.message).toMatch(
        /Unable to determine package manager version for .*?/
      );

      mockGetAvailablePackageManagers.mockRestore();
      mockGetWorkspaceDetails.mockRestore();
    });

    it("unable to write json", async () => {
      const { root, read } = useFixture({ fixture: "no-package-manager" });

      const packageManager = "pnpm";
      const packageManagerVersion = "1.2.3";

      const mockGetAvailablePackageManagers = jest
        .spyOn(managers, "getAvailablePackageManagers")
        .mockResolvedValue({
          pnpm: packageManagerVersion,
          npm: undefined,
          yarn: undefined,
          bun: undefined,
          nub: undefined,
          aube: undefined,
          vlt: undefined
        });

      const mockGetWorkspaceDetails = jest
        .spyOn(turboWorkspaces, "getWorkspaceDetails")
        .mockResolvedValue(
          getWorkspaceDetailsMockReturnValue({
            root,
            packageManager
          })
        );

      const mockWriteFileSync = jest
        .spyOn(fs, "writeFileSync")
        .mockImplementation(() => {
          throw new Error("could not write file");
        });

      expect(JSON.parse(read("package.json")).packageManager).toBeUndefined();
      const result = await transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(JSON.parse(read("package.json")).packageManager).toBeUndefined();

      expect(result.fatalError?.message).toMatch(
        "Encountered an error while transforming files"
      );
      expect(result.changes).toMatchInlineSnapshot(`
        {
          "package.json": {
            "action": "error",
            "additions": 1,
            "deletions": 1,
            "error": [Error: could not write file],
          },
        }
      `);

      mockWriteFileSync.mockRestore();
      mockGetAvailablePackageManagers.mockRestore();
      mockGetWorkspaceDetails.mockRestore();
    });
  });
});
