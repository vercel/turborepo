import fs from "node:fs";
import path from "node:path";
import { sync } from "fast-glob";
import type {
  BaseSchemaV1,
  PipelineV1,
  SchemaV1,
  BaseSchemaV2,
  PipelineV2
} from "@turbo/types";
import * as logger from "./logger";
import { describeRepo } from "./describe-repo";
import { readTurboJson } from "./turbo-json";
import type { PackageJson } from "./types";

const ROOT_GLOB = "{turbo.json,turbo.jsonc}";
const ROOT_WORKSPACE_GLOB = "package.json";

function isInsideRoot(root: string, filePath: string): boolean {
  const relativePath = path.relative(root, filePath);
  return (
    relativePath === "" ||
    (!relativePath.startsWith("..") && !path.isAbsolute(relativePath))
  );
}

function realpathSync(filePath: string): string | null {
  try {
    return fs.realpathSync(filePath);
  } catch {
    return null;
  }
}

function isSafeWorkspaceGlob(workspaceGlob: string): boolean {
  const glob = workspaceGlob.startsWith("!")
    ? workspaceGlob.slice(1)
    : workspaceGlob;

  return (
    !path.isAbsolute(glob) &&
    !path.posix.isAbsolute(glob) &&
    !path.win32.isAbsolute(glob) &&
    !glob.split(/[\\/]/).includes("..")
  );
}

function filterPathsInsideRoot(
  root: string,
  filePaths: Array<string>
): Array<string> {
  const realRoot = realpathSync(root);
  if (!realRoot) {
    return [];
  }

  return filePaths.filter((filePath) => {
    const realFilePath = realpathSync(filePath);
    return realFilePath ? isInsideRoot(realRoot, realFilePath) : false;
  });
}

export function resolveTurboConfigPath(dirPath: string): {
  configPath: string | null;
  configExists: boolean;
  error?: string;
} {
  const turboJsonPath = path.join(dirPath, "turbo.json");
  const turboJsoncPath = path.join(dirPath, "turbo.jsonc");

  const turboJsonExists = fs.existsSync(turboJsonPath);
  const turboJsoncExists = fs.existsSync(turboJsoncPath);

  if (turboJsonExists && turboJsoncExists) {
    const errorMessage = `Found both turbo.json and turbo.jsonc in the same directory: ${dirPath}\nPlease use either turbo.json or turbo.jsonc, but not both.`;
    return { configPath: null, configExists: false, error: errorMessage };
  }

  if (turboJsonExists) {
    return { configPath: turboJsonPath, configExists: true };
  }

  if (turboJsoncExists) {
    return { configPath: turboJsoncPath, configExists: true };
  }

  return { configPath: null, configExists: false };
}

export interface WorkspaceConfig {
  workspaceName: string;
  workspacePath: string;
  isWorkspaceRoot: boolean;
  turboConfig?: SchemaV1;
}

export interface TurboConfig {
  config: SchemaV1;
  turboConfigPath: string;
  workspacePath: string;
  isRootConfig: boolean;
}

export type TurboConfigs = Array<TurboConfig>;

interface Options {
  cache?: boolean;
}

const turboConfigsCache = new Map<string, TurboConfigs>();
const workspaceConfigCache = new Map<string, Array<WorkspaceConfig>>();

export function getTurboConfigs(cwd?: string, opts?: Options): TurboConfigs {
  const configs: TurboConfigs = [];

  const cacheEnabled = opts?.cache ?? true;
  if (cacheEnabled && cwd) {
    const cached = turboConfigsCache.get(cwd);
    if (cached) {
      return cached;
    }
  }

  let turboRoot: string | undefined;
  let workspaceGlobs: Array<string> = [];
  try {
    const description = describeRepo(cwd ?? process.cwd(), {
      fallback: "detect-or-npm",
      findRoot: true
    });
    turboRoot = description.root;
    workspaceGlobs = description.globs.filter(isSafeWorkspaceGlob);
  } catch {
    turboRoot = undefined;
  }

  if (turboRoot) {
    const workspaceConfigGlobs = workspaceGlobs.map(
      (glob) => `${glob}/${ROOT_GLOB}`
    );

    const configPaths = filterPathsInsideRoot(
      turboRoot,
      sync([ROOT_GLOB, ...workspaceConfigGlobs], {
        cwd: turboRoot,
        onlyFiles: true,
        followSymbolicLinks: false,
        suppressErrors: true
      }).map((configPath) => path.resolve(turboRoot, configPath))
    );

    const configPathsByDir = new Map<string, Array<string>>();

    for (const configPath of configPaths) {
      const dir = path.dirname(configPath);
      const existing = configPathsByDir.get(dir);
      if (existing) {
        existing.push(configPath);
      } else {
        configPathsByDir.set(dir, [configPath]);
      }
    }

    for (const [dir, dirConfigPaths] of configPathsByDir.entries()) {
      if (dirConfigPaths.length > 1) {
        const errorMessage = `Found both turbo.json and turbo.jsonc in the same directory: ${dir}\nPlease use either turbo.json or turbo.jsonc, but not both.`;
        logger.error(errorMessage);
        throw new Error(errorMessage);
      }

      const configPath = dirConfigPaths[0];
      try {
        const turboJsonContent = readTurboJson<SchemaV1>(configPath).value;
        const isRootConfig = path.dirname(configPath) === turboRoot;
        if (isRootConfig) {
          if ("extends" in turboJsonContent) {
            continue;
          }
        } else if (!("extends" in turboJsonContent)) {
          continue;
        }
        configs.push({
          config: turboJsonContent,
          turboConfigPath: configPath,
          workspacePath: path.dirname(configPath),
          isRootConfig
        });
      } catch (e) {
        logger.warn(e);
      }
    }
  }

  if (cacheEnabled && cwd) {
    turboConfigsCache.set(cwd, configs);
  }

  return configs;
}

export function getWorkspaceConfigs(
  cwd?: string,
  opts?: Options
): Array<WorkspaceConfig> {
  const configs: Array<WorkspaceConfig> = [];

  const cacheEnabled = opts?.cache ?? true;
  if (cacheEnabled && cwd) {
    const cached = workspaceConfigCache.get(cwd);
    if (cached) {
      return cached;
    }
  }

  let turboRoot: string | undefined;
  let workspaceGlobs: Array<string> = [];
  try {
    const description = describeRepo(cwd ?? process.cwd(), {
      fallback: "detect-or-npm",
      findRoot: true
    });
    turboRoot = description.root;
    workspaceGlobs = description.globs.filter(isSafeWorkspaceGlob);
  } catch {
    turboRoot = undefined;
  }

  if (turboRoot) {
    const workspaceConfigGlobs = workspaceGlobs.map(
      (glob) => `${glob}/package.json`
    );

    const configPaths = filterPathsInsideRoot(
      turboRoot,
      sync([ROOT_WORKSPACE_GLOB, ...workspaceConfigGlobs], {
        cwd: turboRoot,
        onlyFiles: true,
        followSymbolicLinks: false,
        suppressErrors: true
      }).map((configPath) => path.resolve(turboRoot, configPath))
    );

    for (const configPath of configPaths) {
      try {
        const rawPackageJson = fs.readFileSync(configPath, "utf8");
        const packageJsonContent = JSON.parse(rawPackageJson) as PackageJson;

        const workspaceName = packageJsonContent.name;
        const workspacePath = path.dirname(configPath);
        const isWorkspaceRoot = workspacePath === turboRoot;

        const {
          configPath: turboConfigPath,
          configExists,
          error
        } = resolveTurboConfigPath(workspacePath);

        let turboConfig: SchemaV1 | undefined;

        try {
          if (error) {
            logger.error(error);
            throw new Error(error);
          }

          if (configExists && turboConfigPath) {
            turboConfig = readTurboJson<SchemaV1>(turboConfigPath).value;
          }

          if (turboConfig) {
            if (isWorkspaceRoot) {
              if ("extends" in turboConfig) {
                continue;
              }
            } else if (!("extends" in turboConfig)) {
              continue;
            }
          }
        } catch (e) {
          // It is fine for there to not be a turbo.json or turbo.jsonc.
        }

        configs.push({
          workspaceName,
          workspacePath,
          isWorkspaceRoot,
          turboConfig
        });
      } catch (e) {
        logger.warn(e);
      }
    }
  }

  if (cacheEnabled && cwd) {
    workspaceConfigCache.set(cwd, configs);
  }

  return configs;
}

export function forEachTaskDef(
  config: BaseSchemaV1,
  f: (value: [string, PipelineV1]) => void
): void;
export function forEachTaskDef(
  config: BaseSchemaV2,
  f: (value: [string, PipelineV2]) => void
): void;
export function forEachTaskDef(
  config: BaseSchemaV1 | BaseSchemaV2,
  f: (value: [string, PipelineV1 & PipelineV2]) => void
): void {
  if ("pipeline" in config) {
    if (!config.pipeline) {
      return;
    }
    for (const entry of Object.entries(config.pipeline)) {
      f(entry);
    }
  } else {
    if (!config.tasks) {
      return;
    }
    for (const entry of Object.entries(config.tasks)) {
      f(entry as [string, PipelineV1 & PipelineV2]);
    }
  }
}

export function clearConfigCaches(): void {
  turboConfigsCache.clear();
  workspaceConfigCache.clear();
}
