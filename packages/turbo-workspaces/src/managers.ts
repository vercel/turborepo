import path from "node:path";
import fs from "fs-extra";
import execa from "execa";
import { ConvertError } from "./errors";
import { updateDependencies } from "./update-dependencies";
import type { Logger } from "./logger";
import type {
  PackageManager,
  CreateArgs,
  RemoveArgs,
  CleanArgs,
  ConvertArgs,
  ManagerHandler,
  Options,
  Project
} from "./types";
import {
  getMainStep,
  getPackageJson,
  setPackageManagerDeclaration,
  removePackageManagerDeclaration,
  getVltJson,
  writeVltJsonSafe,
  removeVltJsonSafe,
  isCompatibleWithBunWorkspaces,
  removeLockFile,
  bunLockToYarnLock
} from "./utils";

type PackageJson = ReturnType<typeof getPackageJson>;

interface WorkspaceOperationContext {
  project: Project;
  packageJson: PackageJson;
  hasWorkspaces: boolean;
  logger: Logger;
  options?: Options;
}

interface WorkspaceConfig {
  configurePackageJson?: (context: WorkspaceOperationContext) => void;
  write?: (context: WorkspaceOperationContext) => void;
  remove?: (context: WorkspaceOperationContext) => void;
}

type ConvertLockAction = (
  spec: ManagerSpec,
  args: ConvertArgs
) => Promise<void>;

interface ConvertLockSpec {
  keepFrom: ReadonlyArray<PackageManager>;
  convertFrom?: Partial<Record<PackageManager, ConvertLockAction>>;
}

export interface ManagerSpec {
  lock: string;
  validateCreate?: (project: Project) => void;
  workspaceConfig: WorkspaceConfig;
  convertLock: ConvertLockSpec;
}

const packageJsonWorkspaces: WorkspaceConfig = {
  configurePackageJson({
    project,
    packageJson,
    hasWorkspaces,
    logger
  }: WorkspaceOperationContext) {
    if (!hasWorkspaces) {
      return;
    }
    logger.rootStep(
      `adding "workspaces" field to ${path.relative(
        project.paths.root,
        project.paths.packageJson
      )}`
    );
    packageJson.workspaces = project.workspaceData.globs;
  },
  remove({
    project,
    packageJson,
    hasWorkspaces,
    logger
  }: WorkspaceOperationContext) {
    if (!hasWorkspaces) {
      return;
    }
    logger.subStep(
      `removing "workspaces" field in ${project.name} root "package.json"`
    );
    delete packageJson.workspaces;
  }
};

const PNPM_WORKSPACE_CONFIG = "pnpm-workspace.yaml";
const pnpmWorkspaceConfig: WorkspaceConfig = {
  write({ project, hasWorkspaces, logger, options }) {
    if (!hasWorkspaces) {
      return;
    }
    logger.rootStep(`adding "${PNPM_WORKSPACE_CONFIG}"`);
    if (!options?.dry) {
      fs.writeFileSync(
        path.join(project.paths.root, PNPM_WORKSPACE_CONFIG),
        `packages:\n${project.workspaceData.globs
          .map((w) => `  - "${w}"`)
          .join("\n")}`
      );
    }
  },
  remove({ project, hasWorkspaces, logger, options }) {
    if (!hasWorkspaces || !project.paths.workspaceConfig) {
      return;
    }
    logger.subStep(`removing "${PNPM_WORKSPACE_CONFIG}"`);
    if (!options?.dry) {
      fs.rmSync(project.paths.workspaceConfig, { force: true });
    }
  }
};

const VLT_WORKSPACE_CONFIG = "vlt.json";
const vltWorkspaceConfig: WorkspaceConfig = {
  write({ project, hasWorkspaces, logger, options }) {
    if (!hasWorkspaces) {
      return;
    }
    const vltWorkspacePath = path.join(
      project.paths.root,
      VLT_WORKSPACE_CONFIG
    );
    if (project.paths.workspaceConfig === vltWorkspacePath) {
      return;
    }
    logger.rootStep(`adding "workspaces" field to "${VLT_WORKSPACE_CONFIG}"`);
    if (!options?.dry) {
      writeVltJsonSafe({
        workspaceRoot: project.paths.root,
        vltJson: {
          ...getVltJson({ workspaceRoot: project.paths.root }),
          workspaces: project.workspaceData.globs
        }
      });
    }
  },
  remove({ project, packageJson, hasWorkspaces, logger, options }) {
    if (!hasWorkspaces) {
      return;
    }
    const vltWorkspacePath = path.join(
      project.paths.root,
      VLT_WORKSPACE_CONFIG
    );
    if (project.paths.workspaceConfig === vltWorkspacePath) {
      logger.subStep(
        `removing "workspaces" field in "${VLT_WORKSPACE_CONFIG}"`
      );
      if (!options?.dry) {
        const vltJson = getVltJson({ workspaceRoot: project.paths.root });
        delete vltJson.workspaces;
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
      logger.subStep(
        `removing "${path.basename(project.paths.workspaceConfig)}"`
      );
      if (!options?.dry) {
        fs.rmSync(project.paths.workspaceConfig, { force: true });
      }
    }

    logger.subStep(
      `removing "workspaces" field in ${project.name} root "package.json"`
    );
    delete packageJson.workspaces;
  }
};

function validateBunWorkspaces(project: Project): void {
  if (!isCompatibleWithBunWorkspaces({ project })) {
    throw new ConvertError(
      "Unable to convert project to bun - workspace globs unsupported",
      {
        type: "bun-workspace_glob_error"
      }
    );
  }
}

function logLockConversion(spec: ManagerSpec, args: ConvertArgs): void {
  const { project, logger } = args;
  logger.subStep(
    `converting ${path.relative(
      project.paths.root,
      project.paths.lockfile
    )} to ${spec.lock}`
  );
}

async function importLockfileWithPnpm(
  args: ConvertArgs,
  lockfile = args.project.paths.lockfile
): Promise<void> {
  const { project, options } = args;

  if (!options?.dry && fs.existsSync(lockfile)) {
    try {
      await execa("pnpm", ["import"], {
        stdio: "ignore",
        cwd: project.paths.root,
        preferLocal: true,
        shell: process.platform === "win32"
      });
    } catch {
      // do nothing
    } finally {
      fs.rmSync(lockfile, { force: true });
    }
  }
}

async function importToPnpm(
  spec: ManagerSpec,
  args: ConvertArgs
): Promise<void> {
  logLockConversion(spec, args);
  await importLockfileWithPnpm(args);
}

async function convertBunToPnpm(
  spec: ManagerSpec,
  args: ConvertArgs
): Promise<void> {
  const { project, options } = args;
  logLockConversion(spec, args);
  const yarnLock = path.join(project.paths.root, "yarn.lock");
  if (!options?.dry) {
    // don't import a stale one if bun can't write the intermediate lockfile
    fs.rmSync(yarnLock, { force: true });
  }
  // This replaces the bun lockfile with an intermediate yarn lockfile, so that
  // is the one to import and remove
  await bunLockToYarnLock({ project, options });
  await importLockfileWithPnpm(args, yarnLock);
}

async function convertBunToYarn(
  spec: ManagerSpec,
  args: ConvertArgs
): Promise<void> {
  const { project, options } = args;
  logLockConversion(spec, args);
  await bunLockToYarnLock({ project, options });
}

export const MANAGER_SPECS = {
  aube: {
    lock: "package-lock.json",
    workspaceConfig: packageJsonWorkspaces,
    convertLock: { keepFrom: ["npm", "nub", "aube"] }
  },
  bun: {
    lock: "bun.lock",
    validateCreate: validateBunWorkspaces,
    workspaceConfig: packageJsonWorkspaces,
    convertLock: { keepFrom: ["bun"] }
  },
  npm: {
    lock: "package-lock.json",
    workspaceConfig: packageJsonWorkspaces,
    convertLock: { keepFrom: ["npm"] }
  },
  nub: {
    lock: "nub.lock",
    workspaceConfig: packageJsonWorkspaces,
    convertLock: { keepFrom: ["npm", "nub", "aube"] }
  },
  pnpm: {
    lock: "pnpm-lock.yaml",
    workspaceConfig: pnpmWorkspaceConfig,
    convertLock: {
      keepFrom: ["pnpm"],
      convertFrom: {
        npm: importToPnpm,
        yarn: importToPnpm,
        bun: convertBunToPnpm
      }
    }
  },
  vlt: {
    lock: "vlt-lock.json",
    workspaceConfig: vltWorkspaceConfig,
    convertLock: { keepFrom: ["vlt"] }
  },
  yarn: {
    lock: "yarn.lock",
    workspaceConfig: packageJsonWorkspaces,
    convertLock: {
      keepFrom: ["yarn"],
      convertFrom: {
        bun: convertBunToYarn
      }
    }
  }
} satisfies Record<PackageManager, ManagerSpec>;

// eslint-disable-next-line @typescript-eslint/require-await -- must match the create type signature
async function create(
  packageManager: PackageManager,
  spec: ManagerSpec,
  args: CreateArgs
): Promise<void> {
  const { project, to, logger, options } = args;
  const hasWorkspaces = project.workspaceData.globs.length > 0;

  spec.validateCreate?.(project);

  logger.mainStep(
    getMainStep({
      packageManager,
      action: "create",
      project
    })
  );
  const packageJson = getPackageJson({ workspaceRoot: project.paths.root });
  logger.rootHeader();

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

  const context: WorkspaceOperationContext = {
    project,
    packageJson,
    hasWorkspaces,
    logger,
    options
  };
  spec.workspaceConfig.configurePackageJson?.(context);

  if (!options?.dry) {
    fs.writeJSONSync(project.paths.packageJson, packageJson, { spaces: 2 });
  }

  if (hasWorkspaces) {
    spec.workspaceConfig.write?.(context);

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

async function remove(
  packageManager: PackageManager,
  spec: ManagerSpec,
  args: RemoveArgs
): Promise<void> {
  const { project, logger, options } = args;
  const hasWorkspaces = project.workspaceData.globs.length > 0;

  logger.mainStep(
    getMainStep({
      packageManager,
      action: "remove",
      project
    })
  );
  const packageJson = getPackageJson({ workspaceRoot: project.paths.root });

  spec.workspaceConfig.remove?.({
    project,
    packageJson,
    hasWorkspaces,
    logger,
    options
  });

  logger.subStep(
    `removing ${packageManager} package manager declarations in ${project.name} root "package.json"`
  );
  removePackageManagerDeclaration({
    packageJson,
    packageManager
  });

  if (!options?.dry) {
    fs.writeJSONSync(project.paths.packageJson, packageJson, { spaces: 2 });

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
    } catch {
      throw new ConvertError("Failed to remove node_modules", {
        type: "error_removing_node_modules"
      });
    }
  }
}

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

async function convertLock(
  spec: ManagerSpec,
  args: ConvertArgs
): Promise<void> {
  const { project } = args;
  const policy = spec.convertLock;

  if (policy.keepFrom.includes(project.packageManager)) {
    return;
  }

  const convert = policy.convertFrom?.[project.packageManager];
  if (convert) {
    await convert(spec, args);
    return;
  }

  removeLockFile({ project, options: args.options });
}

function createHandler(
  packageManager: PackageManager,
  spec: ManagerSpec
): ManagerHandler {
  return {
    create: (args) => create(packageManager, spec, args),
    remove: (args) => remove(packageManager, spec, args),
    clean,
    convertLock: (args) => convertLock(spec, args)
  };
}

export const MANAGERS: Record<PackageManager, ManagerHandler> = {
  aube: createHandler("aube", MANAGER_SPECS.aube),
  nub: createHandler("nub", MANAGER_SPECS.nub),
  vlt: createHandler("vlt", MANAGER_SPECS.vlt),
  pnpm: createHandler("pnpm", MANAGER_SPECS.pnpm),
  yarn: createHandler("yarn", MANAGER_SPECS.yarn),
  npm: createHandler("npm", MANAGER_SPECS.npm),
  bun: createHandler("bun", MANAGER_SPECS.bun)
};
