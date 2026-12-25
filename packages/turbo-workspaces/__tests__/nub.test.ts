import os from "node:os";
import path from "node:path";
import fs from "fs-extra";
import { describe, it, expect } from "@jest/globals";
import { Logger } from "../src/logger";
import { getWorkspaceDetails } from "../src/get-workspace-details";
import { MANAGERS } from "../src/managers";

function makeWorkspace(files: Record<string, unknown>): string {
  const workspaceRoot = fs.mkdtempSync(
    path.join(os.tmpdir(), "turbo-workspaces-nub-")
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

describe("nub", () => {
  describe("package manager resolution", () => {
    it("reads nub from packageManager field", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "nub@0.1.0" }
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).resolves.toMatchObject({
        packageManager: "nub"
      });
    });

    it("reads nub from devEngines.packageManager", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          devEngines: {
            packageManager: {
              name: "nub",
              version: "0.1.0"
            }
          }
        }
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).resolves.toMatchObject({
        packageManager: "nub"
      });
    });
  });

  describe("underlying lockfile resolution", () => {
    it("defaults to npm when no lockfile exists", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "nub@0.1.0" }
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });
      expect(project.paths.lockfile).toEqual(
        path.join(workspaceRoot, "package-lock.json")
      );
    });

    it("prefers bun over other lockfiles", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "nub@0.1.0" },
        "bun.lock": "",
        "pnpm-lock.yaml": "lockfileVersion: '9.0'\n",
        "yarn.lock": "# yarn lockfile v1\n",
        "package-lock.json": "{}"
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });
      expect(project.paths.lockfile).toEqual(
        path.join(workspaceRoot, "bun.lock")
      );
    });

    it("detects pnpm when pnpm lockfile is present", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "nub@0.1.0" },
        "pnpm-lock.yaml": "lockfileVersion: '9.0'\n"
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });
      expect(project.paths.lockfile).toEqual(
        path.join(workspaceRoot, "pnpm-lock.yaml")
      );
    });

    it("uses nub.lock as a pnpm-compatible native lockfile", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "nub@0.6.0" },
        "nub.lock": "lockfileVersion: '9.0'\n"
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });
      expect(project.paths.lockfile).toEqual(
        path.join(workspaceRoot, "nub.lock")
      );
    });

    it("continues to support the legacy lock.yaml filename", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "nub@0.1.0" },
        "lock.yaml": "lockfileVersion: '9.0'\n"
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });
      expect(project.paths.lockfile).toEqual(
        path.join(workspaceRoot, "lock.yaml")
      );
    });
  });

  describe("detection", () => {
    it("requires a declaration", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {},
        "package-lock.json": "{}"
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).rejects.toThrow(
        "Missing `devEngines.packageManager` or legacy `packageManager` field in package.json"
      );
    });

    it("resolves nub when packageManager field is set", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "nub@0.1.0" },
        "package-lock.json": "{}"
      });

      await expect(
        getWorkspaceDetails({ root: workspaceRoot })
      ).resolves.toMatchObject({
        packageManager: "nub"
      });
    });
  });

  describe("getWorkspaceDetails", () => {
    it("returns nub.lock for a native nub project", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "nub-project",
          packageManager: "nub@0.6.0",
          workspaces: ["packages/*"]
        },
        "nub.lock": "lockfileVersion: '9.0'\n"
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });

      expect(project.packageManager).toEqual("nub");
      expect(project.paths.lockfile).toEqual(
        path.join(workspaceRoot, "nub.lock")
      );
      expect(project.workspaceData.globs).toEqual(["packages/*"]);
    });

    it("returns nub as the package manager", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "nub-project",
          packageManager: "nub@0.1.0",
          workspaces: ["packages/*"]
        },
        "package-lock.json": "{}"
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });

      expect(project.packageManager).toEqual("nub");
      expect(project.paths.lockfile).toEqual(
        path.join(workspaceRoot, "package-lock.json")
      );
      expect(project.workspaceData.globs).toEqual(["packages/*"]);
    });
  });

  describe("manager operations", () => {
    it("creates nub workspace metadata", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "nub-project",
          packageManager: "npm@10.0.0",
          workspaces: ["packages/*"]
        },
        "package-lock.json": "{}"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });
      const packageJsonPath = path.join(workspaceRoot, "package.json");

      await MANAGERS.nub.create({
        project,
        to: { name: "nub", version: "0.1.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      const packageJson = fs.readJsonSync(packageJsonPath);
      expect(packageJson.devEngines?.packageManager).toEqual({
        name: "nub",
        version: "0.1.0"
      });
      expect(packageJson.packageManager).toBeUndefined();
    });

    it("removes nub workspace metadata", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "nub-project",
          devEngines: {
            packageManager: {
              name: "nub",
              version: "0.1.0"
            }
          },
          workspaces: ["packages/*"]
        }
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.nub.remove({
        project,
        to: { name: "npm", version: "10.0.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      const packageJson = fs.readJsonSync(
        path.join(workspaceRoot, "package.json")
      );
      expect(packageJson.workspaces).toBeUndefined();
      expect(packageJson.devEngines?.packageManager).toBeUndefined();
    });

    it("cleans the underlying lockfile", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "nub-project",
          packageManager: "nub@0.1.0"
        },
        "package-lock.json": "{}"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.nub.clean({
        project,
        logger: new Logger({ dry: false, interactive: false })
      });

      expect(
        fs.existsSync(path.join(workspaceRoot, "package-lock.json"))
      ).toEqual(false);
    });

    it("removes foreign lockfiles when converting to nub", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "pnpm-project",
          packageManager: "pnpm@9.0.0"
        },
        "pnpm-lock.yaml": "lockfileVersion: '9.0'\n"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.nub.convertLock({
        project,
        to: { name: "nub", version: "0.1.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      expect(fs.existsSync(path.join(workspaceRoot, "pnpm-lock.yaml"))).toEqual(
        false
      );
    });

    it("reads workspace data via the underlying lockfile manager", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "nub-project",
          packageManager: "nub@0.1.0"
        },
        "pnpm-lock.yaml": "lockfileVersion: '9.0'\n",
        "pnpm-workspace.yaml": "packages:\n  - packages/*\n"
      });

      const project = await getWorkspaceDetails({ root: workspaceRoot });

      expect(project.packageManager).toEqual("nub");
      expect(project.paths.lockfile).toEqual(
        path.join(workspaceRoot, "pnpm-lock.yaml")
      );
      expect(project.workspaceData.globs).toEqual(["packages/*"]);
    });

    it("creates nub metadata without workspaces", async () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          name: "nub-project",
          packageManager: "npm@10.0.0"
        },
        "package-lock.json": "{}"
      });
      const project = await getWorkspaceDetails({ root: workspaceRoot });

      await MANAGERS.nub.create({
        project: { ...project, workspaceData: { globs: [], workspaces: [] } },
        to: { name: "nub", version: "0.1.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      const packageJson = fs.readJsonSync(
        path.join(workspaceRoot, "package.json")
      );
      expect(packageJson.devEngines?.packageManager).toEqual({
        name: "nub",
        version: "0.1.0"
      });
    });
  });
});
