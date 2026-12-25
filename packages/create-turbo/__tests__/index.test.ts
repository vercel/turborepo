import path from "node:path";
import { readFileSync } from "node:fs";
import childProcess from "node:child_process";
import picocolors from "picocolors";
import { setupTestFixtures, spyConsole, spyExit } from "@turbo/test-utils";
import * as logger from "@turbo/utils/logger";
import type { PackageManager } from "@turbo/utils/types";
// imports for mocks
import * as turboWorkspaces from "@turbo/workspaces";
import { CreateTurboTelemetry, TelemetryConfig } from "@turbo/telemetry";
import * as managers from "@turbo/utils/managers";
import * as createProjectUtils from "@turbo/utils/create-project";
import { describe, it, expect, jest } from "@jest/globals";
import type { CreateCommandArgument } from "../src/commands/create/types";
import * as gitUtils from "../src/utils/git";
import { create } from "../src/commands/create";
import { getWorkspaceDetailsMockReturnValue } from "./test-utils";

jest.mock<typeof import("@turbo/workspaces")>("@turbo/workspaces", () => ({
  __esModule: true,
  ...jest.requireActual("@turbo/workspaces")
}));

describe("create-turbo", () => {
  const { useFixture } = setupTestFixtures({
    directory: path.join(__dirname, "../"),
    options: { emptyFixture: true }
  });

  const mockConsole = spyConsole();
  const mockExit = spyExit();
  const telemetry = new CreateTurboTelemetry({
    api: "https://example.com",
    packageInfo: {
      name: "create-turbo",
      version: "1.0.0"
    },
    config: new TelemetryConfig({
      configPath: "test-config-path",
      config: {
        telemetry_enabled: false,
        telemetry_id: "telemetry-test-id",
        telemetry_salt: "telemetry-salt"
      }
    })
  });

  it("includes managed agent guidance in the default starter", () => {
    const agentsPath = path.resolve(
      __dirname,
      "../../../examples/basic/AGENTS.md"
    );
    const agents = readFileSync(agentsPath, "utf8");

    expect(agents).toContain("<!-- BEGIN:turborepo-agent-rules -->");
    expect(agents).toContain("# This is NOT the Turborepo you know");
    expect(agents).toContain("docs/README.md");
    expect(agents).toContain('"agentGuidance": true');
  });

  it.each<{ packageManager: PackageManager }>([
    { packageManager: "yarn" },
    { packageManager: "npm" },
    { packageManager: "pnpm" },
    { packageManager: "bun" },
    { packageManager: "vlt" },
    { packageManager: "nub" }
  ])(
    "outputs expected console messages when using $packageManager (option)",
    async ({ packageManager }) => {
      const { root } = useFixture({ fixture: "create-turbo" });

      const availableScripts = ["build", "test", "dev"];

      const mockAvailablePackageManagers = jest
        .spyOn(managers, "getAvailablePackageManagers")
        .mockResolvedValue({
          npm: "8.19.2",
          yarn: "1.22.10",
          pnpm: "7.22.2",
          bun: "1.0.1",
          nub: "0.1.0",
          aube: "0.1.0",
          vlt: "1.9.0"
        });

      const mockCreateProject = jest
        .spyOn(createProjectUtils, "createProject")
        .mockResolvedValue({
          cdPath: "",
          hasPackageJson: true,
          availableScripts
        });

      const mockGetWorkspaceDetails = jest
        .spyOn(turboWorkspaces, "getWorkspaceDetails")
        .mockResolvedValue(
          getWorkspaceDetailsMockReturnValue({
            root,
            packageManager
          })
        );

      const mockSpawnSync = jest
        .spyOn(childProcess, "spawnSync")
        .mockReturnValue({
          pid: 1,
          output: [],
          stdout: Buffer.from(""),
          stderr: Buffer.from(""),
          status: 0,
          signal: null
        });

      await create(root as CreateCommandArgument, {
        packageManager,
        skipInstall: true,
        example: "default",
        telemetry
      });

      const expected = `${picocolors.bold(
        logger.turboGradient(">>> Success!")
      )} Created your Turborepo at ${picocolors.green(
        path.relative(process.cwd(), root)
      )}`;
      expect(mockConsole.log).toHaveBeenCalledWith(expected);
      expect(mockConsole.log).toHaveBeenCalledWith();
      expect(mockConsole.log).toHaveBeenCalledWith(
        picocolors.bold("To get started:")
      );

      expect(mockConsole.log).toHaveBeenCalledWith(
        picocolors.cyan("Library packages")
      );

      expect(mockConsole.log).toHaveBeenCalledWith(
        "- Run commands with Turborepo:"
      );

      for (const script of availableScripts) {
        expect(mockConsole.log).toHaveBeenCalledWith(
          expect.stringContaining(
            picocolors.cyan(`${packageManager} run ${script}`)
          )
        );
      }

      expect(mockConsole.log).toHaveBeenCalledWith(
        "- Run a command twice to hit cache"
      );

      // Package-manager detection is shared between the create flow and the
      // package-manager prompt, so the version checks run exactly once.
      expect(mockAvailablePackageManagers).toHaveBeenCalledTimes(1);
      mockAvailablePackageManagers.mockRestore();
      mockCreateProject.mockRestore();
      mockGetWorkspaceDetails.mockRestore();
      mockSpawnSync.mockRestore();
    }
  );

  it.each<{ packageManager: PackageManager }>([
    { packageManager: "yarn" },
    { packageManager: "npm" },
    { packageManager: "pnpm" },
    { packageManager: "bun" },
    { packageManager: "vlt" },
    { packageManager: "nub" },
    { packageManager: "aube" }
  ])(
    "outputs expected console messages when using $packageManager (arg)",
    async ({ packageManager }) => {
      const { root } = useFixture({ fixture: "create-turbo" });

      const availableScripts = ["build", "test", "dev"];

      const mockAvailablePackageManagers = jest
        .spyOn(managers, "getAvailablePackageManagers")
        .mockResolvedValue({
          npm: "8.19.2",
          yarn: "1.22.10",
          pnpm: "7.22.2",
          bun: "1.0.1",
          nub: "0.1.0",
          aube: "0.1.0",
          vlt: "1.9.0"
        });

      const mockCreateProject = jest
        .spyOn(createProjectUtils, "createProject")
        .mockResolvedValue({
          cdPath: "",
          hasPackageJson: true,
          availableScripts
        });

      const mockGetWorkspaceDetails = jest
        .spyOn(turboWorkspaces, "getWorkspaceDetails")
        .mockResolvedValue(
          getWorkspaceDetailsMockReturnValue({
            root,
            packageManager
          })
        );

      const mockSpawnSync = jest
        .spyOn(childProcess, "spawnSync")
        .mockReturnValue({
          pid: 1,
          output: [],
          stdout: Buffer.from(""),
          stderr: Buffer.from(""),
          status: 0,
          signal: null
        });

      await create(root as CreateCommandArgument, {
        packageManager,
        skipInstall: true,
        example: "default",
        telemetry
      });

      const expected = `${picocolors.bold(
        logger.turboGradient(">>> Success!")
      )} Created your Turborepo at ${picocolors.green(
        path.relative(process.cwd(), root)
      )}`;
      expect(mockConsole.log).toHaveBeenCalledWith(expected);
      expect(mockConsole.log).toHaveBeenCalledWith();
      expect(mockConsole.log).toHaveBeenCalledWith(
        picocolors.bold("To get started:")
      );

      expect(mockConsole.log).toHaveBeenCalledWith(
        picocolors.cyan("Library packages")
      );

      expect(mockConsole.log).toHaveBeenCalledWith(
        "- Run commands with Turborepo:"
      );

      for (const script of availableScripts) {
        expect(mockConsole.log).toHaveBeenCalledWith(
          expect.stringContaining(
            picocolors.cyan(`${packageManager} run ${script}`)
          )
        );
      }

      expect(mockConsole.log).toHaveBeenCalledWith(
        "- Run a command twice to hit cache"
      );
      // Package-manager detection is shared between the create flow and the
      // package-manager prompt, so the version checks run exactly once.
      expect(mockAvailablePackageManagers).toHaveBeenCalledTimes(1);
      mockAvailablePackageManagers.mockRestore();
      mockCreateProject.mockRestore();
      mockGetWorkspaceDetails.mockRestore();
      mockSpawnSync.mockRestore();
    }
  );

  it("throws correct error message when a download error is encountered", async () => {
    const { root } = useFixture({ fixture: "create-turbo" });
    const packageManager = "pnpm";
    const mockAvailablePackageManagers = jest
      .spyOn(managers, "getAvailablePackageManagers")
      .mockResolvedValue({
        npm: "8.19.2",
        yarn: "1.22.10",
        pnpm: "7.22.2",
        bun: "1.0.1",
        nub: "0.1.0",
        aube: "0.1.0",
        vlt: "1.9.0"
      });

    const mockCreateProject = jest
      .spyOn(createProjectUtils, "createProject")
      .mockRejectedValue(
        new createProjectUtils.DownloadError("Could not connect")
      );

    const mockGetWorkspaceDetails = jest
      .spyOn(turboWorkspaces, "getWorkspaceDetails")
      .mockResolvedValue(
        getWorkspaceDetailsMockReturnValue({
          root,
          packageManager
        })
      );

    const mockSpawnSync = jest
      .spyOn(childProcess, "spawnSync")
      .mockReturnValue({
        pid: 1,
        output: [],
        stdout: Buffer.from(""),
        stderr: Buffer.from(""),
        status: 0,
        signal: null
      });

    await create(root as CreateCommandArgument, {
      packageManager,
      skipInstall: true,
      example: "default",
      telemetry
    });

    expect(mockConsole.error).toHaveBeenCalledTimes(2);
    expect(mockConsole.error).toHaveBeenNthCalledWith(
      1,
      logger.turboRed(picocolors.bold(">>>")),
      picocolors.red("Unable to download template from GitHub")
    );
    expect(mockConsole.error).toHaveBeenNthCalledWith(
      2,
      logger.turboRed(picocolors.bold(">>>")),
      picocolors.red("Could not connect")
    );
    expect(mockExit.exit).toHaveBeenCalledWith(1);

    mockAvailablePackageManagers.mockRestore();
    mockCreateProject.mockRestore();
    mockGetWorkspaceDetails.mockRestore();
    mockSpawnSync.mockRestore();
  });

  it("does not initialize git or remove .git directory when --no-git flag is used", async () => {
    const { root } = useFixture({ fixture: "create-turbo-no-git" });
    const packageManager = "npm";

    const mockAvailablePackageManagers = jest
      .spyOn(managers, "getAvailablePackageManagers")
      .mockResolvedValue({
        npm: "8.19.2",
        yarn: "1.22.10",
        pnpm: "7.22.2",
        bun: "1.0.1",
        nub: "0.1.0",
        aube: "0.1.0",
        vlt: "1.9.0"
      });

    const mockCreateProject = jest
      .spyOn(createProjectUtils, "createProject")
      .mockResolvedValue({
        cdPath: "",
        hasPackageJson: true,
        availableScripts: ["build", "test", "dev"]
      });

    const mockGetWorkspaceDetails = jest
      .spyOn(turboWorkspaces, "getWorkspaceDetails")
      .mockResolvedValue(
        getWorkspaceDetailsMockReturnValue({
          root,
          packageManager
        })
      );

    const mockSpawnSync = jest
      .spyOn(childProcess, "spawnSync")
      .mockReturnValue({
        pid: 1,
        output: [],
        stdout: Buffer.from(""),
        stderr: Buffer.from(""),
        status: 0,
        signal: null
      });

    const mockTryGitInit = jest.spyOn(gitUtils, "tryGitInit");

    await create(root as CreateCommandArgument, {
      packageManager,
      skipInstall: true,
      example: "default",
      git: false,
      telemetry
    });

    expect(mockTryGitInit).not.toHaveBeenCalled();
    expect(mockSpawnSync).not.toHaveBeenCalled();

    mockAvailablePackageManagers.mockRestore();
    mockCreateProject.mockRestore();
    mockGetWorkspaceDetails.mockRestore();
    mockSpawnSync.mockRestore();
    mockTryGitInit.mockRestore();
  });

  it("initializes git when --no-git flag is not used", async () => {
    const { root } = useFixture({ fixture: "create-turbo-with-git" });
    const packageManager = "npm";

    const mockAvailablePackageManagers = jest
      .spyOn(managers, "getAvailablePackageManagers")
      .mockResolvedValue({
        npm: "8.19.2",
        yarn: "1.22.10",
        pnpm: "7.22.2",
        bun: "1.0.1",
        nub: "0.1.0",
        aube: "0.1.0",
        vlt: "1.9.0"
      });

    const mockCreateProject = jest
      .spyOn(createProjectUtils, "createProject")
      .mockResolvedValue({
        cdPath: "",
        hasPackageJson: true,
        availableScripts: ["build", "test", "dev"]
      });

    const mockGetWorkspaceDetails = jest
      .spyOn(turboWorkspaces, "getWorkspaceDetails")
      .mockResolvedValue(
        getWorkspaceDetailsMockReturnValue({
          root,
          packageManager
        })
      );

    const mockSpawnSync = jest
      .spyOn(childProcess, "spawnSync")
      .mockReturnValue({
        pid: 1,
        output: [],
        stdout: Buffer.from(""),
        stderr: Buffer.from(""),
        status: 0,
        signal: null
      });

    const mockTryGitInit = jest
      .spyOn(gitUtils, "tryGitInit")
      .mockReturnValue(true);

    await create(root as CreateCommandArgument, {
      packageManager,
      skipInstall: true,
      example: "default",
      git: true,
      telemetry
    });

    expect(mockTryGitInit).toHaveBeenCalledWith(root);

    mockAvailablePackageManagers.mockRestore();
    mockCreateProject.mockRestore();
    mockGetWorkspaceDetails.mockRestore();
    mockSpawnSync.mockRestore();
    mockTryGitInit.mockRestore();
  });
});
