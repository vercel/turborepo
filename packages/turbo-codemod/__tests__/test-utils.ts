import os from "node:os";
import path from "node:path";
import { afterEach } from "@jest/globals";
import fs from "fs-extra";
import type { PackageManager } from "@turbo/utils/types";
import type { Project } from "@turbo/workspaces";

/**
 * Scratch directories outside the repository, so a test can write through a
 * symbolic link without reaching anything tracked. Each one is removed after
 * the test that asked for it.
 */
export function useScratchRoots() {
  const created: Array<string> = [];

  afterEach(() => {
    for (const dir of created.splice(0)) {
      fs.removeSync(dir);
    }
  });

  return {
    scratchRoot(): string {
      const root = fs.mkdtempSync(
        path.join(os.tmpdir(), "turbo-codemod-test-")
      );
      created.push(root);
      return root;
    }
  };
}

export function getWorkspaceDetailsMockReturnValue({
  root,
  packageManager = "npm",
  singlePackage = false
}: {
  root: string;
  packageManager: PackageManager;
  singlePackage?: boolean;
}): Project {
  return {
    name: "mock-project",
    packageManager,
    paths: {
      root,
      packageJson: path.join(root, "package.json"),
      lockfile: path.join(root, "yarn.lock"),
      nodeModules: path.join(root, "node_modules")
    },
    workspaceData: {
      globs: singlePackage ? [] : ["packages/*"],
      workspaces: singlePackage
        ? []
        : [
            {
              name: "packages/mock-package",
              paths: {
                root: path.join(root, "packages/mock-package"),
                packageJson: path.join(
                  root,
                  "packages/mock-package/package.json"
                ),
                nodeModules: path.join(
                  root,
                  "packages/mock-package/node_modules"
                )
              }
            }
          ]
    }
  };
}
