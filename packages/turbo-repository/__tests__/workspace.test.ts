import { describe, it } from "node:test";
import { strict as assert } from "node:assert";
import * as path from "node:path";
import { Workspace, PackageManager } from "../js/dist/index.js";

describe("Workspace", () => {
  it("finds the enclosing workspace root and package manager from cwd", async () => {
    const workspace = await Workspace.find(undefined, {
      skipPackageGraph: true
    });
    const expectedRoot = path.resolve(__dirname, "../../..");
    const packageManager: PackageManager = workspace.packageManager;

    assert.equal(workspace.absolutePath, expectedRoot);
    assert.equal(packageManager.name, "pnpm9");
  });

  it("detects the package manager from the lockfile when undeclared", async () => {
    const dir = path.resolve(__dirname, "./fixtures/npm-monorepo-no-pm");
    const workspace = await Workspace.find(dir);

    assert.equal(workspace.packageManager.name, "npm");
    assert.equal(workspace.isMultiPackage, true);

    const packages = await workspace.findPackages();
    assert.deepEqual(
      packages.map(({ name, relativePath }) => ({ name, relativePath })),
      [
        { name: "app-a", relativePath: path.join("apps", "app") },
        { name: "ui", relativePath: path.join("packages", "ui") }
      ]
    );
  });
});
