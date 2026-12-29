import path from "node:path";
import fs from "fs-extra";
import { gte } from "semver";
import {
  getAvailablePackageManagers,
  getPackageManagersBinPaths
} from "@turbo/utils/managers";
import * as logger from "@turbo/utils/logger";
import type { PackageManager, PackageJson } from "@turbo/utils/types";
import type { Project } from "@turbo/workspaces";
import { exec } from "../utils";
import type { CatalogInfo } from "./update-catalog";

type InstallType = "dependencies" | "devDependencies";

function getGlobalUpgradeCommand({
  packageManager,
  packageManagerVersion,
  to = "latest"
}: {
  packageManager: PackageManager;
  packageManagerVersion?: string;
  to?: string;
}): string | undefined {
  switch (packageManager) {
    case "yarn": {
      // Yarn 2+ (Berry) removed `yarn global`. There is no global install
      // equivalent, so return undefined to fall through to local install.
      if (packageManagerVersion && gte(packageManagerVersion, "2.0.0")) {
        return undefined;
      }
      return `yarn global add turbo@${to}`;
    }
    case "npm": {
      return `npm install turbo@${to} --global`;
    }
    case "pnpm": {
      return `pnpm add turbo@${to} --global`;
    }
    case "bun": {
      return `bun add turbo@${to} --global`;
    }
    case "vlt": {
      return `vlt install turbo@${to} --global`;
    }
    case "nub": {
      return `nub add turbo@${to} --global`;
    }
    case "aube": {
      return `aube add turbo@${to} --global`;
    }
  }
}

function getLocalUpgradeCommand({
  packageManager,
  packageManagerVersion,
  installType,
  isUsingWorkspaces,
  to = "latest"
}: {
  packageManager: PackageManager;
  packageManagerVersion: string;
  installType: InstallType;
  isUsingWorkspaces?: boolean;
  to?: string;
}) {
  const renderCommand = (
    command: Array<string | boolean | undefined>
  ): string => command.filter(Boolean).join(" ");
  switch (packageManager) {
    case "yarn": {
      if (gte(packageManagerVersion, "2.0.0")) {
        return renderCommand([
          "yarn",
          "add",
          `turbo@${to}`,
          installType === "devDependencies" && "--dev"
        ]);
      }
      return renderCommand([
        "yarn",
        "add",
        `turbo@${to}`,
        installType === "devDependencies" && "--dev",
        isUsingWorkspaces && "-W"
      ]);
    }

    case "npm": {
      return renderCommand([
        "npm",
        "install",
        `turbo@${to}`,
        installType === "devDependencies" && "--save-dev"
      ]);
    }
    case "pnpm": {
      return renderCommand([
        "pnpm",
        "add",
        `turbo@${to}`,
        installType === "devDependencies" && "--save-dev",
        isUsingWorkspaces && "-w"
      ]);
    }
    case "bun": {
      return renderCommand([
        "bun",
        "add",
        `turbo@${to}`,
        installType === "devDependencies" && "--dev"
      ]);
    }
    // vlt installs to the directory it is run from, so the workspace root needs no flag
    case "vlt": {
      return renderCommand([
        "vlt",
        "install",
        `turbo@${to}`,
        installType === "devDependencies" && "--save-dev"
      ]);
    }
    case "nub": {
      return renderCommand([
        "nub",
        "add",
        `turbo@${to}`,
        installType === "devDependencies" && "--save-dev",
        isUsingWorkspaces && "-w"
      ]);
    }
    case "aube": {
      return renderCommand([
        "aube",
        "add",
        `turbo@${to}`,
        installType === "devDependencies" && "--save-dev",
        isUsingWorkspaces && "-w"
      ]);
    }
  }
}

function getInstallCommand({
  packageManager
}: {
  packageManager: PackageManager;
}): string {
  switch (packageManager) {
    case "yarn": {
      return "yarn install";
    }
    case "npm": {
      return "npm install";
    }
    case "pnpm": {
      return "pnpm install";
    }
    case "bun": {
      return "bun install";
    }
    case "vlt": {
      return "vlt install";
    }
    case "nub": {
      return "nub install";
    }
    case "aube": {
      return "aube install";
    }
  }
}

function getInstallType({ root }: { root: string }): InstallType | undefined {
  const packageJsonPath = path.join(root, "package.json");
  if (!fs.existsSync(packageJsonPath)) {
    logger.error(`Unable to find package.json at ${packageJsonPath}`);
    return undefined;
  }

  const packageJson = fs.readJsonSync(packageJsonPath) as PackageJson;
  const isDevDependency =
    packageJson.devDependencies && "turbo" in packageJson.devDependencies;
  const isDependency =
    packageJson.dependencies && "turbo" in packageJson.dependencies;

  if (isDependency || isDevDependency) {
    return isDependency ? "dependencies" : "devDependencies";
  }

  return undefined;
}

export async function getTurboUpgradeCommand({
  project,
  to,
  catalogInfo
}: {
  project: Project;
  to?: string;
  catalogInfo?: CatalogInfo;
}) {
  if (catalogInfo) {
    return getInstallCommand({
      packageManager: project.packageManager
    });
  }

  const availablePackageManagers = await getAvailablePackageManagers({
    projectRoot: project.paths.root
  });

  const turboBinaryPathFromGlobal = exec("turbo bin", {
    cwd: project.paths.root,
    stdio: "pipe"
  });
  const packageManagerGlobalBinaryPaths = await getPackageManagersBinPaths({
    projectRoot: project.paths.root
  });
  const globalPackageManager = Object.keys(
    packageManagerGlobalBinaryPaths
  ).find((packageManager) => {
    const packageManagerBinPath =
      packageManagerGlobalBinaryPaths[packageManager as PackageManager];
    if (packageManagerBinPath && turboBinaryPathFromGlobal) {
      return turboBinaryPathFromGlobal.includes(packageManagerBinPath);
    }

    return false;
  }) as PackageManager | undefined;

  if (turboBinaryPathFromGlobal && globalPackageManager) {
    const globalCommand = getGlobalUpgradeCommand({
      packageManager: globalPackageManager,
      packageManagerVersion: availablePackageManagers[globalPackageManager],
      to
    });
    if (globalCommand) {
      return globalCommand;
    }
    // Package manager doesn't support global installs (e.g. Yarn 2+).
    // Fall through to local install.
  }

  const { packageManager } = project;
  const isUsingWorkspaces = project.workspaceData.globs.length > 0;
  const installType = getInstallType({ root: project.paths.root });
  const version = availablePackageManagers[packageManager];

  if (version && installType) {
    return getLocalUpgradeCommand({
      packageManager,
      packageManagerVersion: version,
      installType,
      isUsingWorkspaces,
      to
    });
  }

  return undefined;
}
