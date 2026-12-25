import type { PackageManager } from "@turbo/utils/types";
import { describe, it, expect, jest, afterEach } from "@jest/globals";
import { getCurrentVersion } from "../src/commands/migrate/steps/get-current-version";
import { shutdownDaemon } from "../src/commands/migrate/steps/shutdown-daemon";
import type { MigrateCommandOptions } from "../src/commands/migrate/types";
import * as utils from "../src/commands/migrate/utils";
import { getWorkspaceDetailsMockReturnValue } from "./test-utils";

const ROOT = "/repo";
const OPTIONS: MigrateCommandOptions = {
  force: false,
  dryRun: false,
  print: false,
  install: true
};

interface TestCase {
  packageManager: PackageManager;
  expected: string;
}

const LOCAL_VERSION_COMMANDS: Array<TestCase> = [
  { packageManager: "yarn", expected: "yarn turbo --version" },
  { packageManager: "pnpm", expected: "pnpm turbo --version" },
  { packageManager: "vlt", expected: "vlt exec-local -- turbo --version" },
  { packageManager: "npm", expected: "npm exec -c 'turbo --version'" },
  { packageManager: "bun", expected: "npm exec -c 'turbo --version'" }
];

const LOCAL_DAEMON_COMMANDS: Array<TestCase> = [
  { packageManager: "yarn", expected: "yarn turbo daemon stop" },
  { packageManager: "pnpm", expected: "pnpm turbo daemon stop" },
  { packageManager: "vlt", expected: "vlt exec-local -- turbo daemon stop" },
  { packageManager: "npm", expected: "npm exec -c 'turbo daemon stop'" }
];

describe("get-current-version", () => {
  afterEach(() => {
    jest.restoreAllMocks();
  });

  it("returns the version passed with --from", () => {
    const mockedExec = jest.spyOn(utils, "exec");
    const project = getWorkspaceDetailsMockReturnValue({
      root: ROOT,
      packageManager: "vlt"
    });

    expect(getCurrentVersion(project, { ...OPTIONS, from: "1.2.3" })).toEqual(
      "1.2.3"
    );
    expect(mockedExec).not.toHaveBeenCalled();
  });

  it("returns the version of a global turbo", () => {
    const mockedExec = jest.spyOn(utils, "exec").mockReturnValue("2.5.0");
    const project = getWorkspaceDetailsMockReturnValue({
      root: ROOT,
      packageManager: "vlt"
    });

    expect(getCurrentVersion(project, OPTIONS)).toEqual("2.5.0");
    expect(mockedExec).toHaveBeenCalledTimes(1);
    expect(mockedExec).toHaveBeenCalledWith("turbo --version", { cwd: ROOT });
  });

  it.each(LOCAL_VERSION_COMMANDS)(
    "returns the version of a local turbo using $packageManager",
    ({ packageManager, expected }) => {
      const mockedExec = jest
        .spyOn(utils, "exec")
        .mockImplementation((command: string) =>
          // fail the check for global turbo
          command === "turbo --version" ? undefined : "2.5.0"
        );
      const project = getWorkspaceDetailsMockReturnValue({
        root: ROOT,
        packageManager
      });

      expect(getCurrentVersion(project, OPTIONS)).toEqual("2.5.0");
      expect(mockedExec).toHaveBeenLastCalledWith(expected, { cwd: ROOT });
    }
  );
});

describe("shutdown-daemon", () => {
  afterEach(() => {
    jest.restoreAllMocks();
  });

  it("stops the daemon of a global turbo", () => {
    const mockedExec = jest
      .spyOn(utils, "exec")
      .mockReturnValue("/global/bin/turbo");
    const project = getWorkspaceDetailsMockReturnValue({
      root: ROOT,
      packageManager: "vlt"
    });

    shutdownDaemon({ project });

    expect(mockedExec).toHaveBeenLastCalledWith("turbo daemon stop", {
      cwd: ROOT,
      stdio: "ignore"
    });
  });

  it.each(LOCAL_DAEMON_COMMANDS)(
    "stops the daemon of a local turbo using $packageManager",
    ({ packageManager, expected }) => {
      const mockedExec = jest.spyOn(utils, "exec").mockReturnValue(undefined);
      const project = getWorkspaceDetailsMockReturnValue({
        root: ROOT,
        packageManager
      });

      shutdownDaemon({ project });

      expect(mockedExec).toHaveBeenLastCalledWith(expected, {
        cwd: ROOT,
        stdio: "ignore"
      });
    }
  );
});
