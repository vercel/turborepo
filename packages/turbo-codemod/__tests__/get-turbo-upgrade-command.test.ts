import path from "node:path";
import * as turboWorkspaces from "@turbo/workspaces";
import * as managers from "@turbo/utils/managers";
import type { PackageManager } from "@turbo/utils/types";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect, jest, afterEach } from "@jest/globals";
import { getTurboUpgradeCommand } from "../src/commands/migrate/steps/get-turbo-upgrade-command";
import type { CatalogInfo } from "../src/commands/migrate/steps/update-catalog";
import * as utils from "../src/commands/migrate/utils";
import { getWorkspaceDetailsMockReturnValue } from "./test-utils";

jest.mock<typeof import("@turbo/workspaces")>("@turbo/workspaces", () => ({
  __esModule: true,
  ...jest.requireActual("@turbo/workspaces")
}));

interface TestCase {
  version: string;
  packageManager: PackageManager;
  packageManagerVersion: string;
  fixture: string;
  expected: string;
}

const LOCAL_INSTALL_COMMANDS: Array<TestCase> = [
  // npm - workspaces
  {
    version: "latest",
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    fixture: "normal-workspaces-dev-install",
    expected: "npm install turbo@latest --save-dev"
  },
  {
    version: "1.6.3",
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    fixture: "normal-workspaces-dev-install",
    expected: "npm install turbo@1.6.3 --save-dev"
  },
  {
    version: "canary",
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    fixture: "normal-workspaces-dev-install",
    expected: "npm install turbo@canary --save-dev"
  },
  {
    version: "latest",
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    fixture: "normal-workspaces",
    expected: "npm install turbo@latest"
  },
  // npm - single package
  {
    version: "latest",
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    fixture: "single-package-dev-install",
    expected: "npm install turbo@latest --save-dev"
  },
  {
    version: "latest",
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    fixture: "single-package",
    expected: "npm install turbo@latest"
  },
  // pnpm - workspaces
  {
    version: "latest",
    packageManager: "pnpm",
    packageManagerVersion: "7.0.0",
    fixture: "pnpm-workspaces-dev-install",
    expected: "pnpm add turbo@latest --save-dev -w"
  },
  {
    version: "1.6.3",
    packageManager: "pnpm",
    packageManagerVersion: "7.0.0",
    fixture: "pnpm-workspaces-dev-install",
    expected: "pnpm add turbo@1.6.3 --save-dev -w"
  },
  {
    version: "canary",
    packageManager: "pnpm",
    packageManagerVersion: "7.0.0",
    fixture: "pnpm-workspaces-dev-install",
    expected: "pnpm add turbo@canary --save-dev -w"
  },
  {
    version: "latest",
    packageManager: "pnpm",
    packageManagerVersion: "7.0.0",
    fixture: "pnpm-workspaces",
    expected: "pnpm add turbo@latest -w"
  },
  // pnpm - single package
  {
    version: "latest",
    packageManager: "pnpm",
    packageManagerVersion: "7.0.0",
    fixture: "single-package-dev-install",
    expected: "pnpm add turbo@latest --save-dev"
  },
  {
    version: "latest",
    packageManager: "pnpm",
    packageManagerVersion: "7.0.0",
    fixture: "single-package",
    expected: "pnpm add turbo@latest"
  },
  // yarn 1.x - workspaces
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "1.22.19",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@latest --dev -W"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "1.22.19",
    fixture: "normal-workspaces",
    expected: "yarn add turbo@latest -W"
  },
  {
    version: "1.6.3",
    packageManager: "yarn",
    packageManagerVersion: "1.22.19",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@1.6.3 --dev -W"
  },
  {
    version: "canary",
    packageManager: "yarn",
    packageManagerVersion: "1.22.19",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@canary --dev -W"
  },
  // yarn 1.x - single package
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "1.22.19",
    fixture: "single-package-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "1.22.19",
    fixture: "single-package",
    expected: "yarn add turbo@latest"
  },
  // yarn 2.x - workspaces
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "2.3.4",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "2.3.4",
    fixture: "normal-workspaces",
    expected: "yarn add turbo@latest"
  },
  {
    version: "1.6.3",
    packageManager: "yarn",
    packageManagerVersion: "2.3.4",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@1.6.3 --dev"
  },
  {
    version: "canary",
    packageManager: "yarn",
    packageManagerVersion: "2.3.4",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@canary --dev"
  },
  // yarn 2.x - single package
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "2.3.4",
    fixture: "single-package-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "2.3.4",
    fixture: "single-package",
    expected: "yarn add turbo@latest"
  },
  // yarn 3.x - workspaces
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "3.3.4",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "3.3.4",
    fixture: "normal-workspaces",
    expected: "yarn add turbo@latest"
  },
  {
    version: "1.6.3",
    packageManager: "yarn",
    packageManagerVersion: "3.3.4",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@1.6.3 --dev"
  },
  {
    version: "canary",
    packageManager: "yarn",
    packageManagerVersion: "3.3.4",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@canary --dev"
  },
  // yarn 3.x - single package
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "3.3.4",
    fixture: "single-package-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "3.3.4",
    fixture: "single-package",
    expected: "yarn add turbo@latest"
  },
  // yarn 4.x - workspaces
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "4.1.0",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "4.1.0",
    fixture: "normal-workspaces",
    expected: "yarn add turbo@latest"
  },
  // yarn 4.x - single package
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "4.1.0",
    fixture: "single-package-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "4.1.0",
    fixture: "single-package",
    expected: "yarn add turbo@latest"
  },
  // vlt - workspaces
  {
    version: "latest",
    packageManager: "vlt",
    packageManagerVersion: "1.9.0",
    fixture: "normal-workspaces-dev-install",
    expected: "vlt install turbo@latest --save-dev"
  },
  {
    version: "1.6.3",
    packageManager: "vlt",
    packageManagerVersion: "1.9.0",
    fixture: "normal-workspaces-dev-install",
    expected: "vlt install turbo@1.6.3 --save-dev"
  },
  {
    version: "latest",
    packageManager: "vlt",
    packageManagerVersion: "1.9.0",
    fixture: "normal-workspaces",
    expected: "vlt install turbo@latest"
  },
  // vlt - single package
  {
    version: "latest",
    packageManager: "vlt",
    packageManagerVersion: "1.9.0",
    fixture: "single-package-dev-install",
    expected: "vlt install turbo@latest --save-dev"
  },
  {
    version: "latest",
    packageManager: "vlt",
    packageManagerVersion: "1.9.0",
    fixture: "single-package",
    expected: "vlt install turbo@latest"
  },
  // nub - workspaces
  {
    version: "latest",
    packageManager: "nub",
    packageManagerVersion: "0.1.0",
    fixture: "pnpm-workspaces-dev-install",
    expected: "nub add turbo@latest --save-dev -w"
  },
  {
    version: "latest",
    packageManager: "nub",
    packageManagerVersion: "0.1.0",
    fixture: "pnpm-workspaces",
    expected: "nub add turbo@latest -w"
  },
  // nub - single package
  {
    version: "latest",
    packageManager: "nub",
    packageManagerVersion: "0.1.0",
    fixture: "single-package-dev-install",
    expected: "nub add turbo@latest --save-dev"
  },
  {
    version: "latest",
    packageManager: "nub",
    packageManagerVersion: "0.1.0",
    fixture: "single-package",
    expected: "nub add turbo@latest"
  }
];

const GLOBAL_INSTALL_COMMANDS: Array<TestCase> = [
  // npm
  {
    version: "latest",
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    fixture: "normal-workspaces-dev-install",
    expected: "npm install turbo@latest --global"
  },
  {
    version: "1.6.3",
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    fixture: "normal-workspaces-dev-install",
    expected: "npm install turbo@1.6.3 --global"
  },
  {
    version: "latest",
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    fixture: "normal-workspaces",
    expected: "npm install turbo@latest --global"
  },
  {
    version: "latest",
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    fixture: "single-package",
    expected: "npm install turbo@latest --global"
  },
  {
    version: "latest",
    packageManager: "npm",
    packageManagerVersion: "7.0.0",
    fixture: "single-package-dev-install",
    expected: "npm install turbo@latest --global"
  },
  // pnpm
  {
    version: "latest",
    packageManager: "pnpm",
    packageManagerVersion: "7.0.0",
    fixture: "pnpm-workspaces-dev-install",
    expected: "pnpm add turbo@latest --global"
  },
  {
    version: "1.6.3",
    packageManager: "pnpm",
    packageManagerVersion: "7.0.0",
    fixture: "pnpm-workspaces-dev-install",
    expected: "pnpm add turbo@1.6.3 --global"
  },
  {
    version: "latest",
    packageManager: "pnpm",
    packageManagerVersion: "7.0.0",
    fixture: "pnpm-workspaces",
    expected: "pnpm add turbo@latest --global"
  },
  {
    version: "latest",
    packageManager: "pnpm",
    packageManagerVersion: "7.0.0",
    fixture: "single-package",
    expected: "pnpm add turbo@latest --global"
  },
  {
    version: "latest",
    packageManager: "pnpm",
    packageManagerVersion: "7.0.0",
    fixture: "single-package-dev-install",
    expected: "pnpm add turbo@latest --global"
  },
  // yarn 1.x
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "1.22.19",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn global add turbo@latest"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "1.22.19",
    fixture: "normal-workspaces",
    expected: "yarn global add turbo@latest"
  },
  {
    version: "1.6.3",
    packageManager: "yarn",
    packageManagerVersion: "1.22.19",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn global add turbo@1.6.3"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "1.22.19",
    fixture: "single-package",
    expected: "yarn global add turbo@latest"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "1.22.19",
    fixture: "single-package-dev-install",
    expected: "yarn global add turbo@latest"
  },
  // yarn 2.x - falls through to local install (yarn 2+ has no `yarn global`)
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "2.3.4",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "2.3.4",
    fixture: "normal-workspaces",
    expected: "yarn add turbo@latest"
  },
  {
    version: "1.6.3",
    packageManager: "yarn",
    packageManagerVersion: "2.3.4",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@1.6.3 --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "2.3.4",
    fixture: "single-package",
    expected: "yarn add turbo@latest"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "2.3.4",
    fixture: "single-package-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  // yarn 3.x - falls through to local install (yarn 3+ has no `yarn global`)
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "3.3.3",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "3.3.3",
    fixture: "normal-workspaces",
    expected: "yarn add turbo@latest"
  },
  {
    version: "1.6.3",
    packageManager: "yarn",
    packageManagerVersion: "3.3.3",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@1.6.3 --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "3.3.4",
    fixture: "single-package",
    expected: "yarn add turbo@latest"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "3.3.4",
    fixture: "single-package-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  // yarn 4.x - falls through to local install (yarn 4+ has no `yarn global`)
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "4.1.0",
    fixture: "normal-workspaces-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "4.1.0",
    fixture: "normal-workspaces",
    expected: "yarn add turbo@latest"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "4.1.0",
    fixture: "single-package",
    expected: "yarn add turbo@latest"
  },
  {
    version: "latest",
    packageManager: "yarn",
    packageManagerVersion: "4.1.0",
    fixture: "single-package-dev-install",
    expected: "yarn add turbo@latest --dev"
  },
  // vlt
  {
    version: "latest",
    packageManager: "vlt",
    packageManagerVersion: "1.9.0",
    fixture: "normal-workspaces-dev-install",
    expected: "vlt install turbo@latest --global"
  },
  {
    version: "1.6.3",
    packageManager: "vlt",
    packageManagerVersion: "1.9.0",
    fixture: "single-package",
    expected: "vlt install turbo@1.6.3 --global"
  },
  // nub
  {
    version: "latest",
    packageManager: "nub",
    packageManagerVersion: "0.1.0",
    fixture: "pnpm-workspaces-dev-install",
    expected: "nub add turbo@latest --global"
  },
  {
    version: "latest",
    packageManager: "nub",
    packageManagerVersion: "0.1.0",
    fixture: "single-package",
    expected: "nub add turbo@latest --global"
  }
];

describe("get-turbo-upgrade-command", () => {
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "get-turbo-upgrade-command"
  });

  afterEach(() => {
    jest.restoreAllMocks();
  });

  it.each(LOCAL_INSTALL_COMMANDS)(
    "returns correct upgrade command for local install of turbo@$version using $packageManager@$packageManagerVersion (fixture: $fixture)",
    async ({
      version,
      packageManager,
      packageManagerVersion,
      fixture,
      expected
    }) => {
      const { root } = useFixture({
        fixture
      });

      const mockedExec = jest
        .spyOn(utils, "exec")
        .mockImplementation((command: string) => {
          // fail the check for global turbo
          if (command.includes("bin")) {
            return undefined;
          }
        });
      const mockGetPackageManagersBinPaths = jest
        .spyOn(managers, "getPackageManagersBinPaths")
        .mockResolvedValue({
          pnpm: undefined,
          npm: undefined,
          yarn: undefined,
          bun: undefined,
          nub: undefined,
          aube: undefined,
          vlt: undefined
        });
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

      const project = getWorkspaceDetailsMockReturnValue({
        root,
        packageManager,
        singlePackage: fixture.includes("single-package")
      });
      const mockGetWorkspaceDetails = jest
        .spyOn(turboWorkspaces, "getWorkspaceDetails")
        .mockResolvedValue(project);

      // get the command
      const upgradeCommand = await getTurboUpgradeCommand({
        project,
        to: version === "latest" ? undefined : version
      });

      expect(upgradeCommand).toEqual(expected);

      mockedExec.mockRestore();
      mockGetPackageManagersBinPaths.mockRestore();
      mockGetAvailablePackageManagers.mockRestore();
      mockGetWorkspaceDetails.mockRestore();
    }
  );

  it.each(GLOBAL_INSTALL_COMMANDS)(
    "returns correct upgrade command for global install of turbo@$version using $packageManager@$packageManagerVersion (fixture: $fixture)",
    async ({
      version,
      packageManager,
      packageManagerVersion,
      fixture,
      expected
    }) => {
      const { root } = useFixture({
        fixture
      });

      const mockedExec = jest
        .spyOn(utils, "exec")
        .mockImplementation((command: string) => {
          if (command === "turbo bin") {
            return `/global/${packageManager}/bin/turbo`;
          }
          return undefined;
        });
      const mockGetPackageManagersBinPaths = jest
        .spyOn(managers, "getPackageManagersBinPaths")
        .mockResolvedValue({
          pnpm: `/global/pnpm/bin`,
          npm: `/global/npm/bin`,
          yarn: `/global/yarn/bin`,
          bun: `/global/bun/bin`,
          nub: `/global/nub/bin`,
          aube: `/global/aube/bin`,
          vlt: `/global/vlt/bin`
        });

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

      const project = getWorkspaceDetailsMockReturnValue({
        root,
        packageManager
      });
      const mockGetWorkspaceDetails = jest
        .spyOn(turboWorkspaces, "getWorkspaceDetails")
        .mockResolvedValue(project);

      // get the command
      const upgradeCommand = await getTurboUpgradeCommand({
        project,
        to: version === "latest" ? undefined : version
      });

      expect(upgradeCommand).toEqual(expected);

      mockedExec.mockRestore();
      mockGetPackageManagersBinPaths.mockRestore();
      mockGetAvailablePackageManagers.mockRestore();
      mockGetWorkspaceDetails.mockRestore();
    }
  );

  describe("catalog installs", () => {
    it("returns pnpm install when catalog is used with pnpm workspaces", async () => {
      const { root } = useFixture({ fixture: "pnpm-catalog-default" });

      const project = getWorkspaceDetailsMockReturnValue({
        root,
        packageManager: "pnpm"
      });

      const catalogInfo: CatalogInfo = {
        catalogName: null,
        catalogFile: path.join(root, "pnpm-workspace.yaml"),
        installType: "devDependencies"
      };

      const upgradeCommand = await getTurboUpgradeCommand({
        project,
        catalogInfo
      });

      expect(upgradeCommand).toEqual("pnpm install");
    });

    it("returns yarn install when catalog is used with yarn", async () => {
      const { root } = useFixture({ fixture: "yarn-catalog-default" });

      const project = getWorkspaceDetailsMockReturnValue({
        root,
        packageManager: "yarn"
      });

      const catalogInfo: CatalogInfo = {
        catalogName: null,
        catalogFile: path.join(root, ".yarnrc.yml"),
        installType: "devDependencies"
      };

      const upgradeCommand = await getTurboUpgradeCommand({
        project,
        catalogInfo
      });

      expect(upgradeCommand).toEqual("yarn install");
    });

    it("returns npm install when catalog is used with npm", async () => {
      const { root } = useFixture({ fixture: "pnpm-catalog-default" });

      const project = getWorkspaceDetailsMockReturnValue({
        root,
        packageManager: "npm"
      });

      const catalogInfo: CatalogInfo = {
        catalogName: null,
        catalogFile: path.join(root, "pnpm-workspace.yaml"),
        installType: "devDependencies"
      };

      const upgradeCommand = await getTurboUpgradeCommand({
        project,
        catalogInfo
      });

      expect(upgradeCommand).toEqual("npm install");
    });

    it("returns vlt install when catalog is used with vlt", async () => {
      const { root } = useFixture({ fixture: "pnpm-catalog-default" });

      const project = getWorkspaceDetailsMockReturnValue({
        root,
        packageManager: "vlt"
      });

      const catalogInfo: CatalogInfo = {
        catalogName: null,
        catalogFile: path.join(root, "pnpm-workspace.yaml"),
        installType: "devDependencies"
      };

      const upgradeCommand = await getTurboUpgradeCommand({
        project,
        catalogInfo
      });

      expect(upgradeCommand).toEqual("vlt install");
    });

    it("returns nub install when catalog is used with nub", async () => {
      const { root } = useFixture({ fixture: "pnpm-catalog-default" });

      const project = getWorkspaceDetailsMockReturnValue({
        root,
        packageManager: "nub"
      });

      const catalogInfo: CatalogInfo = {
        catalogName: null,
        catalogFile: path.join(root, "pnpm-workspace.yaml"),
        installType: "devDependencies"
      };

      const upgradeCommand = await getTurboUpgradeCommand({
        project,
        catalogInfo
      });

      expect(upgradeCommand).toEqual("nub install");
    });
  });

  describe("errors", () => {
    it("fails gracefully if no package.json exists", async () => {
      const { root } = useFixture({
        fixture: "no-package"
      });

      const mockedExec = jest
        .spyOn(utils, "exec")
        .mockImplementation((command: string) => {
          // fail the check for the turbo to force local
          if (command.includes("bin")) {
            return undefined;
          }
        });

      const mockGetAvailablePackageManagers = jest
        .spyOn(managers, "getAvailablePackageManagers")
        .mockResolvedValue({
          pnpm: "8.0.0",
          npm: undefined,
          yarn: undefined,
          bun: undefined,
          nub: undefined,
          aube: undefined,
          vlt: undefined
        });

      const project = getWorkspaceDetailsMockReturnValue({
        root,
        packageManager: "pnpm"
      });
      const mockGetWorkspaceDetails = jest
        .spyOn(turboWorkspaces, "getWorkspaceDetails")
        .mockResolvedValue(project);

      // get the command
      const upgradeCommand = await getTurboUpgradeCommand({
        project
      });

      expect(upgradeCommand).toEqual(undefined);

      mockedExec.mockRestore();
      mockGetAvailablePackageManagers.mockRestore();
      mockGetWorkspaceDetails.mockRestore();
    }, 10000);

    it.each([
      {
        fixture: "no-package",
        name: "fails gracefully if no package.json exists"
      },
      {
        fixture: "no-turbo",
        name: "fails gracefully if turbo cannot be found in package.json"
      },
      {
        fixture: "no-deps",
        name: "fails gracefully if package.json has no deps or devDeps"
      }
    ])(
      "$name",
      async ({ fixture }) => {
        const { root } = useFixture({
          fixture
        });

        const mockedExec = jest
          .spyOn(utils, "exec")
          .mockImplementation((command: string) => {
            // fail the check for the turbo to force local
            if (command.includes("bin")) {
              return undefined;
            }
          });

        const mockGetAvailablePackageManagers = jest
          .spyOn(managers, "getAvailablePackageManagers")
          .mockResolvedValue({
            pnpm: "8.0.0",
            npm: undefined,
            yarn: undefined,
            bun: undefined,
            nub: undefined,
            aube: undefined,
            vlt: undefined
          });

        const project = getWorkspaceDetailsMockReturnValue({
          root,
          packageManager: "pnpm"
        });
        const mockGetWorkspaceDetails = jest
          .spyOn(turboWorkspaces, "getWorkspaceDetails")
          .mockResolvedValue(project);

        // get the command
        const upgradeCommand = await getTurboUpgradeCommand({
          project
        });

        expect(upgradeCommand).toEqual(undefined);

        mockedExec.mockRestore();
        mockGetAvailablePackageManagers.mockRestore();
        mockGetWorkspaceDetails.mockRestore();
      },
      10000
    );
  });
});
