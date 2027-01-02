import fs from "fs-extra";
import * as turboWorkspaces from "@turbo/workspaces";
import * as managers from "@turbo/utils/managers";
import type { PackageManager } from "@turbo/utils/types";
import { setupTestFixtures } from "@turbo/test-utils";
import { afterEach, describe, expect, it, jest } from "@jest/globals";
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
  expectedAction: "modified" | "skipped" | "none";
}

function stubPackageManagerDetection({
  root,
  packageManager,
  packageManagerVersion
}: {
  root: string;
  packageManager: PackageManager;
  packageManagerVersion?: string;
}) {
  jest.spyOn(managers, "getAvailablePackageManagers").mockResolvedValue({
    pnpm: packageManager === "pnpm" ? packageManagerVersion : undefined,
    npm: packageManager === "npm" ? packageManagerVersion : undefined,
    yarn: packageManager === "yarn" ? packageManagerVersion : undefined,
    bun: packageManager === "bun" ? packageManagerVersion : undefined,
    nub: packageManager === "nub" ? packageManagerVersion : undefined,
    aube: packageManager === "aube" ? packageManagerVersion : undefined,
    vlt: packageManager === "vlt" ? packageManagerVersion : undefined
  });

  jest.spyOn(turboWorkspaces, "getWorkspaceDetails").mockResolvedValue(
    getWorkspaceDetailsMockReturnValue({
      root,
      packageManager
    })
  );
}

const TEST_CASES: Array<TestCase> = [
  {
    name: "writes devEngines.packageManager",
    fixture: "no-package-manager",
    existingPackageManagerString: undefined,
    existingDevEnginesPackageManager: undefined,
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    options: { force: false, dryRun: false, print: false },
    expectedAction: "modified"
  },
  {
    name: "preserves package.json on dry run",
    fixture: "no-package-manager",
    existingPackageManagerString: undefined,
    existingDevEnginesPackageManager: undefined,
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    options: { force: false, dryRun: true, print: false },
    expectedAction: "skipped"
  },
  {
    name: "prints diff and preserves package.json on dry run with print",
    fixture: "no-package-manager",
    existingPackageManagerString: undefined,
    existingDevEnginesPackageManager: undefined,
    packageManager: "pnpm",
    packageManagerVersion: "1.2.3",
    options: { force: false, dryRun: true, print: true },
    expectedAction: "skipped"
  },
  {
    name: "preserves existing packageManager field",
    fixture: "has-package-manager",
    existingPackageManagerString: "npm@1.2.3",
    existingDevEnginesPackageManager: undefined,
    packageManager: "npm",
    packageManagerVersion: "1.2.3",
    options: { force: false, dryRun: false, print: false },
    expectedAction: "none"
  },
  {
    name: "preserves unexpected legacy packageManager value",
    fixture: "wrong-package-manager",
    existingPackageManagerString: "turbo@1.7.0",
    existingDevEnginesPackageManager: undefined,
    packageManager: "pnpm",
    packageManagerVersion: "1.2.3",
    options: { force: false, dryRun: false, print: false },
    expectedAction: "none"
  },
  {
    name: "preserves existing devEngines.packageManager",
    fixture: "has-dev-engines-package-manager",
    existingPackageManagerString: undefined,
    existingDevEnginesPackageManager: { name: "npm", version: "1.2.3" },
    packageManager: "npm",
    packageManagerVersion: "1.2.3",
    options: { force: false, dryRun: false, print: false },
    expectedAction: "none"
  },
  {
    name: "merges into existing devEngines without dropping sibling keys",
    fixture: "has-dev-engines",
    existingPackageManagerString: undefined,
    existingDevEnginesPackageManager: undefined,
    packageManager: "pnpm",
    packageManagerVersion: "9.12.3",
    options: { force: false, dryRun: false, print: false },
    expectedAction: "modified"
  }
];

describe("add-package-manager", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "add-package-manager"
  });

  afterEach(() => {
    jest.restoreAllMocks();
  });

  it.each(TEST_CASES)(
    "$fixture - $name ($packageManager@$packageManagerVersion)",
    async ({
      fixture,
      existingPackageManagerString,
      existingDevEnginesPackageManager,
      packageManager,
      packageManagerVersion,
      options,
      expectedAction
    }) => {
      const { root, read } = useFixture({ fixture });

      stubPackageManagerDetection({
        root,
        packageManager,
        packageManagerVersion
      });

      const beforeRaw = read<string>("package.json");
      const beforePackageJson = JSON.parse(beforeRaw);
      expect(beforePackageJson.packageManager).toEqual(
        existingPackageManagerString
      );
      expect(beforePackageJson.devEngines?.packageManager).toEqual(
        existingDevEnginesPackageManager
      );

      const stdoutSpy = jest
        .spyOn(process.stdout, "write")
        .mockReturnValue(true);

      const firstResult = await transformer({ root, options });
      expect(firstResult.fatalError).toBeUndefined();

      if (options.print) {
        const printed = stdoutSpy.mock.calls
          .map(([chunk]) => String(chunk))
          .join("");
        expect(printed).toContain('"devEngines"');
        expect(printed).toContain(`"name": "${packageManager}"`);
        expect(printed).toContain(`"version": "${packageManagerVersion}"`);
      } else {
        expect(stdoutSpy).not.toHaveBeenCalled();
      }

      const afterRaw = read<string>("package.json");
      const afterPackageJson = JSON.parse(afterRaw);

      if (expectedAction === "modified") {
        expect(firstResult.changes).toMatchObject({
          "package.json": { action: "modified" }
        });
        expect(afterPackageJson.packageManager).toEqual(
          existingPackageManagerString
        );
        expect(afterPackageJson.devEngines?.packageManager).toEqual({
          name: packageManager,
          version: packageManagerVersion
        });
        if (fixture === "has-dev-engines") {
          expect(afterPackageJson.devEngines.runtime).toEqual({
            name: "node",
            version: "22.0.0"
          });
        }
      } else if (expectedAction === "skipped") {
        expect(firstResult.changes).toMatchObject({
          "package.json": { action: "skipped" }
        });
        expect(afterRaw).toBe(beforeRaw);
      } else {
        expect(firstResult.changes).toEqual({});
        expect(afterRaw).toBe(beforeRaw);
      }

      const repeatResult = await transformer({ root, options });
      expect(repeatResult.fatalError).toBeUndefined();
      expect(read<string>("package.json")).toBe(afterRaw);
      if (options.dryRun) {
        expect(repeatResult.changes).toMatchObject({
          "package.json": { action: "skipped" }
        });
      } else {
        expect(repeatResult.changes).toEqual({});
      }
    }
  );

  describe("errors", () => {
    it("aborts without modifying package.json when workspace manager cannot be determined", async () => {
      const { root, read } = useFixture({ fixture: "no-package-manager" });

      jest
        .spyOn(turboWorkspaces, "getWorkspaceDetails")
        .mockRejectedValue(new Error("workspace detection failed"));

      const beforeRaw = read<string>("package.json");
      const result = await transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(result.fatalError?.message).toMatch(
        /Unable to determine package manager for .*?/
      );
      expect(result.changes).toEqual({});
      expect(read<string>("package.json")).toBe(beforeRaw);
    });

    it("aborts without modifying package.json when package manager version cannot be determined", async () => {
      const { root, read } = useFixture({ fixture: "no-package-manager" });

      stubPackageManagerDetection({
        root,
        packageManager: "npm",
        packageManagerVersion: undefined
      });

      const beforeRaw = read<string>("package.json");
      const result = await transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(result.fatalError?.message).toMatch(
        /Unable to determine package manager version for .*?/
      );
      expect(result.changes).toEqual({});
      expect(read<string>("package.json")).toBe(beforeRaw);
    });

    it("reports file error without modifying package.json when writing fails", async () => {
      const { root, read } = useFixture({ fixture: "no-package-manager" });

      stubPackageManagerDetection({
        root,
        packageManager: "pnpm",
        packageManagerVersion: "1.2.3"
      });

      const writeError = new Error("could not write file");
      jest.spyOn(fs, "writeFileSync").mockImplementation(() => {
        throw writeError;
      });

      const beforeRaw = read<string>("package.json");
      const result = await transformer({
        root,
        options: { force: false, dryRun: false, print: false }
      });

      expect(read<string>("package.json")).toBe(beforeRaw);
      expect(result.fatalError?.message).toMatch(
        "Encountered an error while transforming files"
      );
      expect(result.changes).toEqual({
        "package.json": {
          action: "error",
          additions: 1,
          deletions: 1,
          error: writeError
        }
      });
    });
  });
});
