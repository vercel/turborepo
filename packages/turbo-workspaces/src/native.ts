import fs from "node:fs";
import execa from "execa";
import type {
  NativeConversionError,
  NativeConversionEvent,
  NativeInstallMeta,
  NativeLockfileStep,
  NativeOperationOutcome,
  NativeProjectOutcome,
  NativeWorkspaceProject
} from "@turbo/repository";
import { ConvertError, type ConvertErrorType } from "./errors";
import type { Logger } from "./logger";
import type {
  Options,
  PackageManager,
  PackageManagerInstallDetails,
  Project,
  Workspace
} from "./types";

const CONVERT_ERROR_TYPES: ReadonlyArray<ConvertErrorType> = [
  "package_manager-unexpected",
  "package_manager-already_in_use",
  "package_manager-unable_to_detect",
  "package_manager-unsupported_version",
  "package_manager-could_not_be_found",
  "pnpm-workspace_parse_error",
  "bun-workspace_glob_error",
  "vlt-workspace_parse_error",
  "package_json-parse_error",
  "package_json-missing",
  "invalid_directory",
  "error_removing_node_modules",
  "unknown"
];

function toPackageManager(value: string): PackageManager {
  switch (value) {
    case "npm": {
      return "npm";
    }
    case "pnpm": {
      return "pnpm";
    }
    case "yarn": {
      return "yarn";
    }
    case "bun": {
      return "bun";
    }
    case "vlt": {
      return "vlt";
    }
    case "nub": {
      return "nub";
    }
    case "aube": {
      return "aube";
    }
    default: {
      throw new ConvertError(`Unknown package manager: ${value}`, {
        type: "package_manager-unable_to_detect"
      });
    }
  }
}

function toConvertErrorType(value: string): ConvertErrorType {
  const match = CONVERT_ERROR_TYPES.find((type) => type === value);
  return match ?? "unknown";
}

export function throwIfError(
  outcome:
    | { error?: NativeConversionError }
    | NativeOperationOutcome
    | NativeProjectOutcome
): void {
  if (!outcome.error) {
    return;
  }
  throw new ConvertError(outcome.error.message, {
    type: toConvertErrorType(outcome.error.kind)
  });
}

export function toNativeOptions(options?: Options) {
  return {
    dry: options?.dry,
    skipInstall: options?.skipInstall,
    ignoreUnchangedPackageManager: options?.ignoreUnchangedPackageManager
  };
}

function fromNativeWorkspace(workspace: {
  name: string;
  description?: string;
  paths: {
    root: string;
    packageJson: string;
    nodeModules: string;
  };
}): Workspace {
  const result: Workspace = {
    name: workspace.name,
    paths: {
      root: workspace.paths.root,
      packageJson: workspace.paths.packageJson,
      nodeModules: workspace.paths.nodeModules
    }
  };
  if (workspace.description !== undefined) {
    result.description = workspace.description;
  }
  return result;
}

export function fromNativeProject(project: NativeWorkspaceProject): Project {
  const result: Project = {
    name: project.name,
    packageManager: toPackageManager(project.packageManager),
    paths: {
      root: project.paths.root,
      packageJson: project.paths.packageJson,
      lockfile: project.paths.lockfile,
      nodeModules: project.paths.nodeModules
    },
    workspaceData: {
      globs: project.workspaceData.globs,
      workspaces: project.workspaceData.workspaces.map(fromNativeWorkspace)
    }
  };
  if (project.description !== undefined) {
    result.description = project.description;
  }
  if (project.paths.workspaceConfig !== undefined) {
    result.paths.workspaceConfig = project.paths.workspaceConfig;
  }
  return result;
}

export function toNativeProject(project: Project): NativeWorkspaceProject {
  const paths: NativeWorkspaceProject["paths"] = {
    root: project.paths.root,
    packageJson: project.paths.packageJson,
    lockfile: project.paths.lockfile,
    nodeModules: project.paths.nodeModules
  };
  if (project.paths.workspaceConfig !== undefined) {
    paths.workspaceConfig = project.paths.workspaceConfig;
  }
  const result: NativeWorkspaceProject = {
    name: project.name,
    packageManager: project.packageManager,
    paths,
    workspaceData: {
      globs: project.workspaceData.globs,
      workspaces: project.workspaceData.workspaces.map((workspace) => {
        const nativeWorkspace: NativeWorkspaceProject["workspaceData"]["workspaces"][number] =
          {
            name: workspace.name,
            paths: {
              root: workspace.paths.root,
              packageJson: workspace.paths.packageJson,
              nodeModules: workspace.paths.nodeModules
            }
          };
        if (workspace.description !== undefined) {
          nativeWorkspace.description = workspace.description;
        }
        return nativeWorkspace;
      })
    }
  };
  if (project.description !== undefined) {
    result.description = project.description;
  }
  return result;
}

export function projectFromOutcome(outcome: NativeProjectOutcome): Project {
  throwIfError(outcome);
  if (!outcome.project) {
    throw new ConvertError("Unable to determine workspace details", {
      type: "unknown"
    });
  }
  return fromNativeProject(outcome.project);
}

export function logEvents(
  events: Array<NativeConversionEvent>,
  logger: Logger
): void {
  for (const event of events) {
    switch (String(event.kind)) {
      case "Header": {
        logger.header(event.message);
        break;
      }
      case "MainStep": {
        logger.mainStep(event.message);
        break;
      }
      case "RootHeader": {
        logger.rootHeader();
        break;
      }
      case "RootStep": {
        logger.rootStep(event.message);
        break;
      }
      case "WorkspaceHeader": {
        logger.workspaceHeader();
        break;
      }
      case "WorkspaceStep": {
        logger.workspaceStep(event.message);
        break;
      }
      case "SubStep": {
        logger.subStep(event.message);
        break;
      }
      case "SubStepFailure": {
        logger.subStepFailure(event.message);
        break;
      }
      case "BlankLine": {
        logger.blankLine();
        break;
      }
    }
  }
}

export async function applyLockfileSteps(
  steps: Array<NativeLockfileStep>,
  root: string
): Promise<void> {
  for (const step of steps) {
    switch (String(step.kind)) {
      case "RemoveFile": {
        if (step.path !== undefined) {
          fs.rmSync(step.path, { force: true });
        }
        break;
      }
      case "RunCommand": {
        if (step.program !== undefined) {
          try {
            await execa(step.program, step.args, {
              stdio: "ignore",
              cwd: root,
              preferLocal: true,
              shell: process.platform === "win32"
            });
          } catch {
            // Lockfile conversion is best effort, matching the package
            // manager's own import behavior.
          }
        }
        break;
      }
      case "RunCommandToFile": {
        if (step.program !== undefined && step.outputPath !== undefined) {
          try {
            const { stdout } = await execa(step.program, step.args, {
              stdin: "ignore",
              cwd: root,
              preferLocal: true,
              shell: process.platform === "win32"
            });
            fs.writeFileSync(step.outputPath, stdout);
          } catch {
            // The old lockfile is removed below even when conversion fails.
          }
        }
        break;
      }
    }
  }
}

export async function applyOperation(
  outcome: NativeOperationOutcome,
  logger: Logger,
  root: string
): Promise<void> {
  throwIfError(outcome);
  logEvents(outcome.events, logger);
  if (outcome.steps.length > 0) {
    await applyLockfileSteps(outcome.steps, root);
  }
}

export function toNativeInstallMeta(
  meta: NativeInstallMeta
): PackageManagerInstallDetails {
  const result: PackageManagerInstallDetails = {
    name: meta.name,
    template: meta.template,
    command: toPackageManager(meta.command),
    installArgs: meta.installArgs,
    version: meta.version,
    executable: meta.executable,
    semver: meta.semver
  };
  if (meta.isDefault === true) {
    result.default = true;
  }
  return result;
}
