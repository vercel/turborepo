import path from "node:path";
import fs from "fs-extra";
import { ConvertError } from "../errors";
import { updateDependencies } from "../update-dependencies";
import type {
  DetectArgs,
  ReadArgs,
  CreateArgs,
  RemoveArgs,
  ConvertArgs,
  CleanArgs,
  Project,
  ManagerHandler,
  Manager
} from "../types";
import {
  getMainStep,
  getWorkspaceInfo,
  getPackageJson,
  expandPaths,
  expandWorkspaces,
  getWorkspacePackageManager,
  setPackageManagerDeclaration,
  removePackageManagerDeclaration,
  getVltJson,
  writeVltJsonSafe,
  removeVltJsonSafe,
  getVltWorkspaces,
  removeLockFile
} from "../utils";

const PACKAGE_MANAGER_DETAILS: Manager = {
  name: "vlt",
  lock: "vlt-lock.json"
};

const WORKSPACE_CONFIG = "vlt.json";

/**
 * Check if a given project is using vlt workspaces
 * Verify by checking for the existence of:
 *  1. Package manager declaration in package.json
 *  2. vlt-lock.json, when package.json does not declare a package manager
 */
// eslint-disable-next-line @typescript-eslint/require-await -- must match the detect type signature
async function detect(args: DetectArgs): Promise<boolean> {
  const lockFile = path.join(args.workspaceRoot, PACKAGE_MANAGER_DETAILS.lock);
  const packageManager = getWorkspacePackageManager({
    workspaceRoot: args.workspaceRoot
  });
  return (
    packageManager === PACKAGE_MANAGER_DETAILS.name ||
    (packageManager === undefined && fs.existsSync(lockFile))
  );
}

/**
  Read workspace data from vlt workspaces into generic format
*/
async function read(args: ReadArgs): Promise<Project> {
  const isVlt = await detect(args);
  if (!isVlt) {
    throw new ConvertError("Not a vlt project", {
      type: "package_manager-unexpected"
    });
  }

  const { name, description } = getWorkspaceInfo(args);
  const { globs: workspaceGlobs, workspaceConfig } = getVltWorkspaces(args);
  return {
    name,
    description,
    packageManager: PACKAGE_MANAGER_DETAILS.name,
    paths: expandPaths({
      root: args.workspaceRoot,
      lockFile: PACKAGE_MANAGER_DETAILS.lock,
      workspaceConfig
    }),
    workspaceData: {
      globs: workspaceGlobs,
      workspaces: expandWorkspaces({
        workspaceGlobs,
        ...args
      })
    }
  };
}

/**
 * Create vlt workspaces from generic format
 *
 * Creating vlt workspaces involves:
 *  1. Adding the workspaces field in vlt.json
 *  2. Setting the devEngines.packageManager field in package.json
 *  3. Updating all workspace package.json dependencies to ensure correct format
 */
// eslint-disable-next-line @typescript-eslint/require-await -- must match the create type signature
async function create(args: CreateArgs): Promise<void> {
  const { project, to, logger, options } = args;
  const hasWorkspaces = project.workspaceData.globs.length > 0;

  logger.mainStep(
    getMainStep({
      packageManager: PACKAGE_MANAGER_DETAILS.name,
      action: "create",
      project
    })
  );
  const packageJson = getPackageJson({ workspaceRoot: project.paths.root });
  logger.rootHeader();

  // package manager
  logger.rootStep(
    `adding "devEngines.packageManager" field to ${path.relative(
      project.paths.root,
      project.paths.packageJson
    )}`
  );
  setPackageManagerDeclaration({
    packageJson,
    packageManager: to.name,
    version: to.version
  });

  if (!options?.dry) {
    fs.writeJSONSync(project.paths.packageJson, packageJson, { spaces: 2 });
  }

  // workspaces already in vlt.json may be in named groups, so leave them as they are
  const workspaceConfig = path.join(project.paths.root, WORKSPACE_CONFIG);
  if (hasWorkspaces && project.paths.workspaceConfig !== workspaceConfig) {
    // workspaces field
    logger.rootStep(`adding "workspaces" field to "${WORKSPACE_CONFIG}"`);
    if (!options?.dry) {
      writeVltJsonSafe({
        workspaceRoot: project.paths.root,
        vltJson: {
          ...getVltJson({ workspaceRoot: project.paths.root }),
          workspaces: project.workspaceData.globs
        }
      });
    }
  }

  if (hasWorkspaces) {
    // root dependencies
    updateDependencies({
      workspace: { name: "root", paths: project.paths },
      project,
      to,
      logger,
      options
    });

    // workspace dependencies
    logger.workspaceHeader();
    for (const workspace of project.workspaceData.workspaces) {
      updateDependencies({ workspace, project, to, logger, options });
    }
  }
}

/**
 * Remove vlt workspace data
 *
 * Removing vlt workspaces involves:
 *  1. Removing the workspaces field from vlt.json, or the pnpm-workspace.yaml file vlt read them from
 *  2. Removing the workspaces field from package.json
 *  3. Removing the node_modules directory
 */
async function remove(args: RemoveArgs): Promise<void> {
  const { project, logger, options } = args;
  const hasWorkspaces = project.workspaceData.globs.length > 0;

  logger.mainStep(
    getMainStep({
      packageManager: PACKAGE_MANAGER_DETAILS.name,
      action: "remove",
      project
    })
  );
  const packageJson = getPackageJson({ workspaceRoot: project.paths.root });

  if (hasWorkspaces) {
    const workspaceConfig = path.join(project.paths.root, WORKSPACE_CONFIG);
    if (project.paths.workspaceConfig === workspaceConfig) {
      logger.subStep(`removing "workspaces" field in "${WORKSPACE_CONFIG}"`);
      if (!options?.dry) {
        const vltJson = getVltJson({ workspaceRoot: project.paths.root });
        delete vltJson.workspaces;
        // keep vlt.json when it holds more than the workspaces
        if (Object.keys(vltJson).length > 0) {
          writeVltJsonSafe({
            workspaceRoot: project.paths.root,
            vltJson
          });
        } else {
          removeVltJsonSafe({ workspaceRoot: project.paths.root });
        }
      }
    } else if (project.paths.workspaceConfig) {
      // vlt read the workspaces from pnpm-workspace.yaml
      logger.subStep(`removing "pnpm-workspace.yaml"`);
      if (!options?.dry) {
        fs.rmSync(project.paths.workspaceConfig, { force: true });
      }
    }

    logger.subStep(
      `removing "workspaces" field in ${project.name} root "package.json"`
    );
    delete packageJson.workspaces;
  }

  logger.subStep(
    `removing ${PACKAGE_MANAGER_DETAILS.name} package manager declarations in ${project.name} root "package.json"`
  );
  removePackageManagerDeclaration({
    packageJson,
    packageManager: PACKAGE_MANAGER_DETAILS.name
  });

  if (!options?.dry) {
    fs.writeJSONSync(project.paths.packageJson, packageJson, { spaces: 2 });

    // collect all workspace node_modules directories
    const allModulesDirs = [
      project.paths.nodeModules,
      ...project.workspaceData.workspaces.map((w) => w.paths.nodeModules)
    ];
    try {
      logger.subStep(`removing "node_modules"`);
      await Promise.all(
        allModulesDirs.map((dir) =>
          fs.rm(dir, { recursive: true, force: true })
        )
      );
    } catch (err) {
      throw new ConvertError("Failed to remove node_modules", {
        type: "error_removing_node_modules"
      });
    }
  }
}

/**
 * Clean is called post install, and is used to clean up any files
 * from this package manager that were needed for install,
 * but not required after migration
 */
// eslint-disable-next-line @typescript-eslint/require-await -- must match the clean type signature
async function clean(args: CleanArgs): Promise<void> {
  const { project, logger, options } = args;

  logger.subStep(
    `removing ${path.relative(project.paths.root, project.paths.lockfile)}`
  );
  if (!options?.dry) {
    fs.rmSync(project.paths.lockfile, { force: true });
  }
}

/**
 * Attempts to convert an existing, non vlt lockfile to a vlt lockfile
 *
 * If this is not possible, the non vlt lockfile is removed
 */
// eslint-disable-next-line @typescript-eslint/require-await -- must match the convertLock type signature
async function convertLock(args: ConvertArgs): Promise<void> {
  const { project, options } = args;

  // handle moving lockfile from `packageManager` to vlt
  switch (project.packageManager) {
    case "vlt": {
      // we're already using vlt, so we don't need to convert
      break;
    }
    case "pnpm": {
      // can't convert from pnpm to vlt - just remove the lock
      removeLockFile({ project, options });
      break;
    }
    case "npm": {
      // can't convert from npm to vlt - just remove the lock
      removeLockFile({ project, options });
      break;
    }
    case "yarn": {
      // can't convert from yarn to vlt - just remove the lock
      removeLockFile({ project, options });
      break;
    }
    case "bun": {
      // can't convert from bun to vlt - just remove the lock
      removeLockFile({ project, options });
      break;
    }
    case "nub": {
      removeLockFile({ project, options });
      break;
    }
    case "aube": {
      removeLockFile({ project, options });
      break;
    }
  }
}

export const vlt: ManagerHandler = {
  detect,
  read,
  create,
  remove,
  clean,
  convertLock
};
