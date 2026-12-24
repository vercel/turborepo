import path from "node:path";
import execa from "execa";
import fs from "fs-extra";
import { setupTestFixtures } from "@turbo/test-utils";
import { describe, it, expect, jest, beforeEach } from "@jest/globals";
import { getWorkspaceDetails } from "../src";
import { Logger } from "../src/logger";
import { MANAGERS } from "../src/managers";

jest.mock("execa", () => jest.fn());

describe("bun lockfiles", () => {
  const { useFixture } = setupTestFixtures({
    directory: path.join(__dirname, "../")
  });

  // the fixture without `packageManager`, so only the lockfile identifies bun
  function useBunProject(lockfiles: Array<string>) {
    const { root } = useFixture({ fixture: "./bun/monorepo" });
    const packageJsonPath = path.join(root, "package.json");
    const { packageManager: _, ...packageJson } = fs.readJsonSync(
      packageJsonPath
    ) as Record<string, unknown>;
    fs.writeJsonSync(packageJsonPath, packageJson);
    fs.rmSync(path.join(root, "bun.lockb"));
    for (const lockfile of lockfiles) {
      fs.writeFileSync(path.join(root, lockfile), "");
    }
    return root;
  }

  beforeEach(() => {
    jest.clearAllMocks();
    // `bun bun.lock` exits successfully without printing a yarn lockfile
    jest.mocked(execa).mockResolvedValue({ stdout: "" } as any);
  });

  it.each([
    { lockfiles: ["bun.lock"], expected: "bun.lock" },
    { lockfiles: ["bun.lockb"], expected: "bun.lockb" },
    { lockfiles: ["bun.lock", "bun.lockb"], expected: "bun.lock" }
  ])(
    "detects a project with $lockfiles and reads $expected",
    async ({ lockfiles, expected }) => {
      const root = useBunProject(lockfiles);

      const project = await getWorkspaceDetails({ root });

      expect(project.packageManager).toEqual("bun");
      expect(path.basename(project.paths.lockfile)).toEqual(expected);
    }
  );

  it("does not detect bun without a lockfile or package manager declaration", async () => {
    const root = useBunProject([]);

    await expect(MANAGERS.bun.detect({ workspaceRoot: root })).resolves.toEqual(
      false
    );
  });

  it.each(["npm", "yarn", "pnpm"] as const)(
    "removes bun.lock without converting it when moving to %s",
    async (toManager) => {
      const root = useBunProject(["bun.lock"]);
      const project = await getWorkspaceDetails({ root });

      await MANAGERS[toManager].convertLock({
        project,
        to: { name: toManager, version: "1.2.3" },
        logger: new Logger({ interactive: false }),
        options: { interactive: false }
      });

      expect(execa).not.toHaveBeenCalled();
      expect(fs.existsSync(path.join(root, "bun.lock"))).toEqual(false);
      expect(fs.existsSync(path.join(root, "yarn.lock"))).toEqual(false);
    }
  );
});
