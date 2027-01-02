import childProcess from "node:child_process";
import isGitClean from "is-git-clean";
import * as managers from "@turbo/utils/managers";
import type { PackageManager } from "@turbo/utils/types";
import * as turboWorkspaces from "@turbo/workspaces";
import { setupTestFixtures, spyExit } from "@turbo/test-utils";
import { afterEach, describe, expect, it, jest } from "@jest/globals";
import { migrate } from "../src/commands/migrate";
import * as getCurrentVersion from "../src/commands/migrate/steps/get-current-version";
import * as getLatestVersion from "../src/commands/migrate/steps/get-latest-version";
import * as getTurboUpgradeCommand from "../src/commands/migrate/steps/get-turbo-upgrade-command";
import type { MigrateCommandOptions } from "../src/commands/migrate/types";
import { getWorkspaceDetailsMockReturnValue } from "./test-utils";

jest.mock<typeof import("@turbo/workspaces")>("@turbo/workspaces", () => ({
  __esModule: true,
  ...jest.requireActual("@turbo/workspaces")
}));

function expectedPackageJsonWithPackageManager({
  name,
  turboVersion
}: {
  name: string;
  turboVersion: string;
}) {
  return {
    dependencies: {},
    devDependencies: {
      turbo: turboVersion
    },
    devEngines: {
      packageManager: {
        name: "pnpm",
        version: "1.2.3"
      }
    },
    name,
    version: "1.0.0"
  };
}

function availablePackageManagers(
  packageManager: PackageManager,
  version: string
) {
  return {
    pnpm: packageManager === "pnpm" ? version : undefined,
    npm: packageManager === "npm" ? version : undefined,
    yarn: packageManager === "yarn" ? version : undefined,
    bun: packageManager === "bun" ? version : undefined,
    nub: packageManager === "nub" ? version : undefined,
    aube: packageManager === "aube" ? version : undefined,
    vlt: packageManager === "vlt" ? version : undefined
  };
}

interface MigrationBoundaryOptions {
  root?: string;
  packageManager?: PackageManager;
  packageManagerVersion?: string;
  gitClean?: boolean;
  currentVersion?: string | Array<string | undefined> | "real";
  latestVersion?:
    | string
    | null
    | ((options: MigrateCommandOptions) => Promise<string | undefined>);
  upgradeCommand?: string | null;
}

function stubMigrationBoundaries({
  root,
  packageManager = "pnpm",
  packageManagerVersion = "1.2.3",
  gitClean = true,
  currentVersion,
  latestVersion = null,
  upgradeCommand = "pnpm install -g turbo@latest"
}: MigrationBoundaryOptions = {}) {
  jest.spyOn(isGitClean, "sync").mockReturnValue(gitClean);
  const execSync = jest
    .spyOn(childProcess, "execSync")
    .mockReturnValue("installed");

  if (root) {
    jest.spyOn(turboWorkspaces, "getWorkspaceDetails").mockResolvedValue(
      getWorkspaceDetailsMockReturnValue({
        root,
        packageManager
      })
    );
  }

  jest
    .spyOn(managers, "getAvailablePackageManagers")
    .mockResolvedValue(
      availablePackageManagers(packageManager, packageManagerVersion)
    );

  if (currentVersion !== "real") {
    const spy = jest.spyOn(getCurrentVersion, "getCurrentVersion");
    if (Array.isArray(currentVersion)) {
      for (const version of currentVersion) {
        spy.mockReturnValueOnce(version);
      }
    } else if (currentVersion !== undefined) {
      spy.mockReturnValue(currentVersion);
    } else {
      spy.mockReturnValue(undefined);
    }
  }

  if (typeof latestVersion === "function") {
    jest
      .spyOn(getLatestVersion, "getLatestVersion")
      .mockImplementation(latestVersion);
  } else {
    jest
      .spyOn(getLatestVersion, "getLatestVersion")
      .mockResolvedValue(latestVersion ?? undefined);
  }

  jest
    .spyOn(getTurboUpgradeCommand, "getTurboUpgradeCommand")
    .mockResolvedValue(upgradeCommand ?? undefined);

  return { execSync };
}

describe("migrate", () => {
  const mockExit = spyExit();
  const { useFixture } = setupTestFixtures({
    directory: __dirname,
    test: "migrate"
  });

  afterEach(() => {
    jest.restoreAllMocks();
  });

  it("migrates legacy package.json config from 1.0.0 to 1.7.0 with explicit from/to options without installing", async () => {
    const { root, readJson } = useFixture({
      fixture: "old-turbo"
    });

    const { execSync } = stubMigrationBoundaries({
      root,
      currentVersion: "real",
      latestVersion: async ({ to }) => to,
      upgradeCommand: "pnpm install -g turbo@1.7.0"
    });

    await migrate(root, {
      force: false,
      dryRun: false,
      print: false,
      install: false,
      from: "1.0.0",
      to: "1.7.0"
    });

    expect(mockExit.exit).toHaveBeenCalledWith(0);
    expect(readJson("package.json")).toStrictEqual(
      expectedPackageJsonWithPackageManager({
        name: "no-turbo-json",
        turboVersion: "1.0.0"
      })
    );
    expect(readJson("turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      pipeline: {
        build: {
          outputs: [".next/**", "!.next/cache/**"]
        },
        dev: {
          cache: false
        },
        lint: {},
        test: {
          outputs: ["dist/**", "build/**"]
        }
      }
    });
    expect(execSync).not.toHaveBeenCalledWith(
      "pnpm install -g turbo@1.7.0",
      expect.anything()
    );
  });

  it("preserves files and skips git and shell commands on dry run", async () => {
    const { root, read, readJsonOptional } = useFixture({
      fixture: "old-turbo"
    });

    const { execSync } = stubMigrationBoundaries({
      root,
      gitClean: false,
      currentVersion: "1.0.0",
      latestVersion: "1.2.0"
    });

    const packageJsonBefore = read<string>("package.json");

    await migrate(root, {
      force: false,
      dryRun: true,
      print: false,
      install: true
    });

    expect(mockExit.exit).toHaveBeenCalledTimes(1);
    expect(mockExit.exit).toHaveBeenCalledWith(0);
    expect(read<string>("package.json")).toBe(packageJsonBefore);
    expect(readJsonOptional("turbo.json")).toBeUndefined();
    expect(execSync).not.toHaveBeenCalled();
  });

  it("installs the target turbo version before applying codemods", async () => {
    const { root, readJson } = useFixture({
      fixture: "old-turbo"
    });

    const { execSync } = stubMigrationBoundaries({
      root,
      currentVersion: ["1.0.0", "1.7.0"],
      latestVersion: "1.7.0",
      upgradeCommand: "pnpm install -g turbo@1.7.0"
    });

    await migrate(root, {
      force: false,
      dryRun: false,
      print: false,
      install: true
    });

    expect(mockExit.exit).toHaveBeenCalledWith(0);
    expect(readJson("package.json")).toStrictEqual(
      expectedPackageJsonWithPackageManager({
        name: "no-turbo-json",
        turboVersion: "1.0.0"
      })
    );
    expect(readJson("turbo.json")).toStrictEqual({
      $schema: "https://turborepo.dev/schema.json",
      pipeline: {
        build: {
          outputs: [".next/**", "!.next/cache/**"]
        },
        dev: {
          cache: false
        },
        lint: {},
        test: {
          outputs: ["dist/**", "build/**"]
        }
      }
    });
    expect(execSync).toHaveBeenNthCalledWith(1, "turbo bin", {
      cwd: root,
      stdio: "ignore"
    });
    expect(execSync).toHaveBeenNthCalledWith(2, "turbo daemon stop", {
      cwd: root,
      stdio: "ignore"
    });
    expect(execSync).toHaveBeenNthCalledWith(3, "pnpm install -g turbo@1.7.0", {
      cwd: root,
      stdio: "pipe"
    });
  });

  it("continues with install when no codemods are required", async () => {
    const { root, read, readJsonOptional } = useFixture({
      fixture: "old-turbo"
    });

    const packageJsonBefore = read<string>("package.json");
    const { execSync } = stubMigrationBoundaries({
      root,
      packageManager: "npm",
      currentVersion: ["1.3.0", "1.3.1"],
      latestVersion: "1.3.1",
      upgradeCommand: "npm install turbo@1.3.1"
    });

    await migrate(root, {
      force: false,
      dryRun: false,
      print: false,
      install: true
    });

    expect(mockExit.exit).toHaveBeenCalledWith(0);
    expect(read<string>("package.json")).toBe(packageJsonBefore);
    expect(readJsonOptional("turbo.json")).toBeUndefined();
    expect(execSync).toHaveBeenNthCalledWith(1, "turbo bin", {
      cwd: root,
      stdio: "ignore"
    });
    expect(execSync).toHaveBeenNthCalledWith(2, "turbo daemon stop", {
      cwd: root,
      stdio: "ignore"
    });
    expect(execSync).toHaveBeenNthCalledWith(3, "npm install turbo@1.3.1", {
      cwd: root,
      stdio: "pipe"
    });
  });

  it("migrates across majors, preserves JSONC comments, and is a no-op on a second run", async () => {
    const { root, read, readJson } = useFixture({
      fixture: "turbo-1"
    });

    stubMigrationBoundaries({
      root,
      currentVersion: "1.99.99",
      latestVersion: "2.9.3"
    });

    const options: MigrateCommandOptions = {
      force: false,
      dryRun: false,
      print: false,
      install: false
    };

    await migrate(root, options);

    expect(mockExit.exit).toHaveBeenCalledWith(0);
    expect(readJson("package.json")).toStrictEqual(
      expectedPackageJsonWithPackageManager({
        name: "turbo-1",
        turboVersion: "1.7.1"
      })
    );
    expect(readJson("turbo.json")).toStrictEqual({
      $schema: "https://v2-9-3.turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: [".next/**", "!.next/cache/**"]
        },
        dev: {
          cache: false
        },
        lint: {
          inputs: ["$TURBO_DEFAULT$", ".env.local"],
          outputs: []
        },
        test: {
          outputLogs: "errors-only"
        }
      }
    });

    const packageJsonAfterFirst = read<string>("package.json");
    const turboJsonAfterFirst = read<string>("turbo.json");
    expect(turboJsonAfterFirst).toContain("// A comment which we allow");

    mockExit.exit?.mockClear();
    await migrate(root, options);

    expect(mockExit.exit).toHaveBeenCalledWith(0);
    expect(read<string>("package.json")).toBe(packageJsonAfterFirst);
    expect(read<string>("turbo.json")).toBe(turboJsonAfterFirst);
  });

  it("updates $schema URL during same-major migration and is a no-op on a second run", async () => {
    const { root, read, readJson } = useFixture({
      fixture: "turbo-2"
    });

    const packageJsonBefore = read<string>("package.json");
    stubMigrationBoundaries({
      root,
      currentVersion: "2.8.0",
      latestVersion: "2.9.3",
      upgradeCommand: "pnpm install turbo@2.9.3"
    });

    const options: MigrateCommandOptions = {
      force: false,
      dryRun: false,
      print: false,
      install: false
    };

    await migrate(root, options);

    expect(mockExit.exit).toHaveBeenCalledWith(0);
    expect(read<string>("package.json")).toBe(packageJsonBefore);
    expect(readJson("turbo.json")).toStrictEqual({
      $schema: "https://v2-9-3.turborepo.dev/schema.json",
      tasks: {
        build: {
          outputs: ["dist/**"]
        },
        lint: {},
        test: {
          outputs: []
        }
      }
    });

    const turboJsonAfterFirst = read<string>("turbo.json");

    mockExit.exit?.mockClear();
    await migrate(root, options);

    expect(mockExit.exit).toHaveBeenCalledWith(0);
    expect(read<string>("package.json")).toBe(packageJsonBefore);
    expect(read<string>("turbo.json")).toBe(turboJsonAfterFirst);
  });

  it("exits cleanly without changes when current and target versions match", async () => {
    const { root, read, readJsonOptional } = useFixture({
      fixture: "old-turbo"
    });

    const packageJsonBefore = read<string>("package.json");
    const { execSync } = stubMigrationBoundaries({
      root,
      currentVersion: "1.7.0",
      latestVersion: "1.7.0"
    });

    await migrate(root, {
      force: false,
      dryRun: false,
      print: false,
      install: false
    });

    expect(mockExit.exit).toHaveBeenCalledWith(0);
    expect(read<string>("package.json")).toBe(packageJsonBefore);
    expect(readJsonOptional("turbo.json")).toBeUndefined();
    expect(execSync).not.toHaveBeenCalled();
  });

  it("fails without modifying files when the package manager does not install the expected version", async () => {
    const { root, read } = useFixture({
      fixture: "turbo-2"
    });

    const packageJsonBefore = read<string>("package.json");
    const turboJsonBefore = read<string>("turbo.json");

    stubMigrationBoundaries({
      root,
      currentVersion: "2.8.0",
      latestVersion: "2.9.3",
      upgradeCommand: "pnpm add turbo@latest --save-dev -w"
    });

    await migrate(root, {
      force: false,
      dryRun: false,
      print: false,
      install: true
    });

    expect(mockExit.exit).toHaveBeenCalledWith(1);
    expect(read<string>("package.json")).toBe(packageJsonBefore);
    expect(read<string>("turbo.json")).toBe(turboJsonBefore);
  });

  it("fails without modifying files when the upgrade command throws", async () => {
    const { root, read } = useFixture({
      fixture: "turbo-2"
    });

    const packageJsonBefore = read<string>("package.json");
    const turboJsonBefore = read<string>("turbo.json");
    const consoleSpy = jest.spyOn(console, "log").mockReturnValue(undefined);

    const { execSync } = stubMigrationBoundaries({
      root,
      currentVersion: ["2.8.0", "2.9.3"],
      latestVersion: "2.9.3",
      upgradeCommand: "pnpm add turbo@2.9.3 --save-dev -w"
    });
    execSync.mockImplementation((command: string) => {
      if (command === "pnpm add turbo@2.9.3 --save-dev -w") {
        throw new Error("install failed");
      }
      return "ok";
    });

    await migrate(root, {
      force: false,
      dryRun: false,
      print: false,
      install: true
    });

    expect(execSync).toHaveBeenCalledWith(
      "pnpm add turbo@2.9.3 --save-dev -w",
      {
        cwd: root,
        stdio: "pipe"
      }
    );
    expect(mockExit.exit).toHaveBeenCalledWith(1);
    expect(consoleSpy.mock.calls.flat().map(String).join("\n")).toContain(
      "Unable to upgrade turbo: Error: install failed"
    );
    expect(read<string>("package.json")).toBe(packageJsonBefore);
    expect(read<string>("turbo.json")).toBe(turboJsonBefore);
  });

  it("fails without installing or modifying files when the upgrade command cannot be found", async () => {
    const { root, read, readJsonOptional } = useFixture({
      fixture: "old-turbo"
    });

    const packageJsonBefore = read<string>("package.json");
    const { execSync } = stubMigrationBoundaries({
      root,
      currentVersion: "1.0.0",
      latestVersion: "1.7.0",
      upgradeCommand: null
    });

    await migrate(root, {
      force: false,
      dryRun: false,
      print: false,
      install: true
    });

    expect(mockExit.exit).toHaveBeenCalledWith(1);
    expect(read<string>("package.json")).toBe(packageJsonBefore);
    expect(readJsonOptional("turbo.json")).toBeUndefined();
    expect(execSync).toHaveBeenCalledTimes(2);
    expect(execSync).toHaveBeenNthCalledWith(1, "turbo bin", {
      cwd: root,
      stdio: "ignore"
    });
    expect(execSync).toHaveBeenNthCalledWith(2, "turbo daemon stop", {
      cwd: root,
      stdio: "ignore"
    });
  });

  it.each<{
    name: string;
    packageManager: PackageManager;
    currentVersion: string | undefined;
    latestVersion:
      | string
      | null
      | ((options: MigrateCommandOptions) => Promise<string | undefined>);
  }>([
    {
      name: "current version cannot be inferred",
      packageManager: "pnpm",
      currentVersion: undefined,
      latestVersion: "1.7.0"
    },
    {
      name: "latest version cannot be inferred",
      packageManager: "npm",
      currentVersion: "1.5.0",
      latestVersion: null
    },
    {
      name: "latest version lookup throws",
      packageManager: "yarn",
      currentVersion: "1.5.0",
      latestVersion: async () => {
        throw new Error("failed to fetch version");
      }
    }
  ])(
    "fails without modifying files when $name",
    async ({ packageManager, currentVersion, latestVersion }) => {
      const { root, read, readJsonOptional } = useFixture({
        fixture: "old-turbo"
      });

      const packageJsonBefore = read<string>("package.json");
      const { execSync } = stubMigrationBoundaries({
        root,
        packageManager,
        currentVersion,
        latestVersion
      });

      await migrate(root, {
        force: false,
        dryRun: false,
        print: false,
        install: false
      });

      expect(mockExit.exit).toHaveBeenCalledWith(1);
      expect(read<string>("package.json")).toBe(packageJsonBefore);
      expect(readJsonOptional("turbo.json")).toBeUndefined();
      expect(execSync).not.toHaveBeenCalled();
    }
  );

  it("fails without modifying files when any transform encounters an error", async () => {
    const { root, read, readJsonOptional } = useFixture({
      fixture: "old-turbo"
    });

    const packageJsonBefore = read<string>("package.json");
    const { execSync } = stubMigrationBoundaries({
      root,
      currentVersion: "1.0.0",
      latestVersion: "1.7.0",
      upgradeCommand: "pnpm add turbo@latest --save-dev -w"
    });

    await migrate(root, {
      force: false,
      dryRun: true,
      print: false,
      install: true
    });

    expect(mockExit.exit).toHaveBeenCalledWith(1);
    expect(read<string>("package.json")).toBe(packageJsonBefore);
    expect(readJsonOptional("turbo.json")).toBeUndefined();
    expect(execSync).not.toHaveBeenCalled();
  });

  it("fails when given a nonexistent directory", async () => {
    const missingRoot = "~/path/that/does/not/exist";
    const consoleSpy = jest.spyOn(console, "log").mockReturnValue(undefined);
    stubMigrationBoundaries({
      root: missingRoot,
      currentVersion: "1.0.0",
      latestVersion: "1.0.0"
    });

    await migrate(missingRoot, {
      force: false,
      dryRun: false,
      print: false,
      install: false
    });

    expect(mockExit.exit).toHaveBeenCalledWith(1);
    expect(consoleSpy.mock.calls.flat().map(String).join("\n")).toContain(
      "does not exist"
    );
  });

  it("fails when given a directory that is not a repository", async () => {
    const { root, read } = useFixture({
      fixture: "no-repo"
    });

    const readmeBefore = read<string>("README.md");
    const consoleSpy = jest.spyOn(console, "log").mockReturnValue(undefined);
    stubMigrationBoundaries({
      root,
      currentVersion: "1.0.0",
      latestVersion: "1.0.0"
    });

    await migrate(root, {
      force: false,
      dryRun: false,
      print: false,
      install: false
    });

    expect(mockExit.exit).toHaveBeenCalledWith(1);
    expect(consoleSpy.mock.calls.flat().map(String).join("\n")).toContain(
      "does not appear to be a repository"
    );
    expect(read<string>("README.md")).toBe(readmeBefore);
  });
});
