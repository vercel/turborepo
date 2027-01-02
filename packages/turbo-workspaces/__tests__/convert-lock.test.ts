import path from "node:path";
import execa from "execa";
import fs from "fs-extra";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect, jest, beforeEach } from "@jest/globals";
import { getWorkspaceDetails } from "../src/get-workspace-details";
import { Logger } from "../src/logger";
import { MANAGERS } from "../src/managers";

jest.mock("execa", () => jest.fn());

const YARN_LOCK = "# yarn lockfile v1\n";

describe("convertLock from bun to pnpm", () => {
  const { useFixture } = setupTestFixtures({
    directory: path.join(__dirname, "../")
  });

  // the content of yarn.lock when `pnpm import` runs, if it runs at all
  let importedYarnLock: string | undefined;

  function mockExeca({ bunFails = false, pnpmFails = false } = {}) {
    jest.mocked(execa).mockImplementation(((
      command: string,
      _args: Array<string>,
      options: { cwd: string }
    ) => {
      if (command === "bun") {
        return bunFails
          ? Promise.reject(new Error("bun failed"))
          : Promise.resolve({ stdout: YARN_LOCK });
      }
      const yarnLock = path.join(options.cwd, "yarn.lock");
      importedYarnLock = fs.existsSync(yarnLock)
        ? fs.readFileSync(yarnLock, "utf8")
        : undefined;
      return pnpmFails
        ? Promise.reject(new Error("pnpm failed"))
        : Promise.resolve({ stdout: "" });
    }) as any);
  }

  async function convertLock({
    dry,
    staleYarnLock = false
  }: {
    dry: boolean;
    staleYarnLock?: boolean;
  }) {
    const { root } = useFixture({ fixture: "./bun/monorepo" });
    if (staleYarnLock) {
      fs.writeFileSync(path.join(root, "yarn.lock"), "stale");
    }
    const project = await getWorkspaceDetails({ root });
    await MANAGERS.pnpm.convertLock({
      project,
      to: { name: "pnpm", version: "9.12.3" },
      logger: new Logger({ interactive: false, dry }),
      options: { interactive: false, dry }
    });
    return {
      bunLock: path.join(root, "bun.lockb"),
      yarnLock: path.join(root, "yarn.lock")
    };
  }

  beforeEach(() => {
    jest.clearAllMocks();
    importedYarnLock = undefined;
  });

  it("imports the intermediate yarn lockfile and removes both lockfiles", async () => {
    mockExeca();

    const { bunLock, yarnLock } = await convertLock({ dry: false });

    expect(execa).toHaveBeenCalledWith("pnpm", ["import"], expect.anything());
    expect(importedYarnLock).toEqual(YARN_LOCK);
    expect(fs.existsSync(bunLock)).toEqual(false);
    expect(fs.existsSync(yarnLock)).toEqual(false);
  });

  it("removes both lockfiles when the import fails", async () => {
    mockExeca({ pnpmFails: true });

    const { bunLock, yarnLock } = await convertLock({ dry: false });

    expect(importedYarnLock).toEqual(YARN_LOCK);
    expect(fs.existsSync(bunLock)).toEqual(false);
    expect(fs.existsSync(yarnLock)).toEqual(false);
  });

  it("skips the import when bun can't produce a yarn lockfile", async () => {
    mockExeca({ bunFails: true });

    const { bunLock } = await convertLock({ dry: false });

    expect(execa).toHaveBeenCalledTimes(1);
    expect(fs.existsSync(bunLock)).toEqual(false);
  });

  it("does not import a stale yarn lockfile", async () => {
    mockExeca({ bunFails: true });

    const { yarnLock } = await convertLock({ dry: false, staleYarnLock: true });

    expect(execa).toHaveBeenCalledTimes(1);
    expect(fs.existsSync(yarnLock)).toEqual(false);
  });

  it("runs nothing and keeps the lockfile on a dry run", async () => {
    mockExeca();

    const { bunLock } = await convertLock({ dry: true });

    expect(execa).not.toHaveBeenCalled();
    expect(fs.existsSync(bunLock)).toEqual(true);
  });
});
