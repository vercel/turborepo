import fs from "node:fs";
import path from "node:path";
import { readVltConfigFile } from "@turbo/utils/vlt";
import type { RepoDescription } from "@turbo/utils/types";
import type { Project, Workspace } from "./types";

export interface ProjectIdentity {
  name: string;
  description?: string;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function readPackageJson(filePath: string): unknown {
  try {
    return JSON.parse(fs.readFileSync(filePath, "utf8")) as unknown;
  } catch {
    return undefined;
  }
}

export function readProjectIdentity(root: string): ProjectIdentity {
  const fallback = { name: path.basename(root) };
  const packageJson = readPackageJson(path.join(root, "package.json"));
  if (!isRecord(packageJson)) {
    return fallback;
  }
  const name =
    typeof packageJson.name === "string" ? packageJson.name : fallback.name;
  if (typeof packageJson.description === "string") {
    return { name, description: packageJson.description };
  }
  return { name };
}

function readWorkspaceDescription(root: string): string | undefined {
  const packageJson = readPackageJson(path.join(root, "package.json"));
  if (!isRecord(packageJson)) {
    return undefined;
  }
  return typeof packageJson.description === "string"
    ? packageJson.description
    : undefined;
}

function resolveLockfilePath(description: RepoDescription): string {
  const { root, packageManager } = description;
  const exists = (relative: string) => fs.existsSync(path.join(root, relative));

  if (packageManager.name === "bun") {
    if (exists("bun.lock")) {
      return path.join(root, "bun.lock");
    }
    if (exists("bun.lockb")) {
      return path.join(root, "bun.lockb");
    }
  }
  if (packageManager.name === "nub") {
    for (const name of ["nub.lock", "lock.yaml"]) {
      if (exists(name)) {
        return path.join(root, name);
      }
    }
  }
  if (packageManager.name === "aube") {
    for (const name of ["aube-lock.yaml", "nub.lock", "lock.yaml"]) {
      if (exists(name)) {
        return path.join(root, name);
      }
    }
  }
  return path.join(root, packageManager.lockfile);
}

function resolveWorkspaceConfig(
  description: RepoDescription
): string | undefined {
  const { root, packageManager } = description;
  const exists = (relative: string) => fs.existsSync(path.join(root, relative));
  const pnpmLockfile = packageManager.lockfile === "pnpm-lock.yaml";

  switch (packageManager.name) {
    case "pnpm": {
      return exists("pnpm-workspace.yaml")
        ? path.join(root, "pnpm-workspace.yaml")
        : undefined;
    }
    case "vlt": {
      const vltJsonPath = path.join(root, "vlt.json");
      try {
        const vltJson = readVltConfigFile(vltJsonPath);
        if (
          isRecord(vltJson) &&
          "workspaces" in vltJson &&
          vltJson.workspaces !== undefined
        ) {
          return vltJsonPath;
        }
      } catch {
        // Invalid vlt configuration is reported by describeRepo.
      }
      const packageJson = readPackageJson(path.join(root, "package.json"));
      if (
        isRecord(packageJson) &&
        "workspaces" in packageJson &&
        packageJson.workspaces !== undefined
      ) {
        return undefined;
      }
      return exists("pnpm-workspace.yaml")
        ? path.join(root, "pnpm-workspace.yaml")
        : undefined;
    }
    case "nub": {
      return pnpmLockfile && exists("pnpm-workspace.yaml")
        ? path.join(root, "pnpm-workspace.yaml")
        : undefined;
    }
    case "aube": {
      if (exists("aube-workspace.yaml")) {
        return path.join(root, "aube-workspace.yaml");
      }
      return pnpmLockfile && exists("pnpm-workspace.yaml")
        ? path.join(root, "pnpm-workspace.yaml")
        : undefined;
    }
    case "npm":
    case "yarn":
    case "bun": {
      return undefined;
    }
  }
}

export function projectFromRepoDescription(
  description: RepoDescription,
  identity: ProjectIdentity = readProjectIdentity(description.root)
): Project {
  const workspaces: Array<Workspace> = description.packages.map((pkg) => {
    const root = path.join(description.root, ...pkg.path.split("/"));
    const workspace: Workspace = {
      name: pkg.name,
      paths: {
        root,
        packageJson: path.join(root, "package.json"),
        nodeModules: path.join(root, "node_modules")
      }
    };
    const workspaceDescription = readWorkspaceDescription(root);
    if (workspaceDescription !== undefined) {
      workspace.description = workspaceDescription;
    }
    return workspace;
  });

  const paths: Project["paths"] = {
    root: description.root,
    packageJson: path.join(description.root, "package.json"),
    lockfile: resolveLockfilePath(description),
    nodeModules: path.join(description.root, "node_modules")
  };
  const workspaceConfig = resolveWorkspaceConfig(description);
  if (workspaceConfig !== undefined) {
    paths.workspaceConfig = workspaceConfig;
  }

  const project: Project = {
    name: identity.name,
    packageManager: description.packageManager.name,
    paths,
    workspaceData: {
      globs: description.globs,
      workspaces
    }
  };
  if (identity.description !== undefined) {
    project.description = identity.description;
  }
  return project;
}

export function getProjectFromDescription(
  description: RepoDescription
): Project {
  return projectFromRepoDescription(description);
}
