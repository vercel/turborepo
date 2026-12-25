import path from "node:path";
import fs from "fs-extra";
import type {
  PackageManagerFamily,
  PackageManagerVariant,
  RegistryCommand,
  RepoDescription,
  RepoPackage,
  RepoPackageManager
} from "@turbo/utils/types";
import type { Project, Workspace } from "@turbo/workspaces";

const PACKAGE_MANAGER_FAMILIES: Record<PackageManagerFamily, true> = {
  aube: true,
  bun: true,
  npm: true,
  nub: true,
  pnpm: true,
  vlt: true,
  yarn: true
};

const PACKAGE_MANAGER_VARIANTS: Record<PackageManagerVariant, true> = {
  npm: true,
  pnpm: true,
  pnpm6: true,
  pnpm9: true,
  yarn: true,
  berry: true,
  bun: true,
  vlt: true,
  nub: true,
  aube: true
};

const VARIANT_FAMILIES: Record<PackageManagerVariant, PackageManagerFamily> = {
  npm: "npm",
  pnpm: "pnpm",
  pnpm6: "pnpm",
  pnpm9: "pnpm",
  yarn: "yarn",
  berry: "yarn",
  bun: "bun",
  vlt: "vlt",
  nub: "nub",
  aube: "aube"
};

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isPackageManagerFamily(value: unknown): value is PackageManagerFamily {
  return (
    typeof value === "string" && Object.hasOwn(PACKAGE_MANAGER_FAMILIES, value)
  );
}

function isPackageManagerVariant(
  value: unknown
): value is PackageManagerVariant {
  return (
    typeof value === "string" && Object.hasOwn(PACKAGE_MANAGER_VARIANTS, value)
  );
}

function expectString(value: unknown, field: string): string {
  if (typeof value !== "string") {
    throw new TypeError(
      `Invalid repository description: "${field}" must be a string`
    );
  }
  return value;
}

function expectNonEmptyString(value: unknown, field: string): string {
  if (typeof value !== "string" || value.length === 0) {
    throw new TypeError(
      `Invalid repository description: "${field}" must be a non-empty string`
    );
  }
  return value;
}

function expectStringArray(value: unknown, field: string): Array<string> {
  if (!Array.isArray(value)) {
    throw new TypeError(
      `Invalid repository description: "${field}" must be an array of strings`
    );
  }
  return value.map((item) => {
    if (typeof item !== "string") {
      throw new TypeError(
        `Invalid repository description: "${field}" must be an array of strings`
      );
    }
    return item;
  });
}

function parseRegistryCommand(value: unknown): RegistryCommand {
  if (!isRecord(value)) {
    throw new TypeError(
      'Invalid repository description: "packageManager.registryCommand" must be an object'
    );
  }
  return {
    executable: expectNonEmptyString(
      value.executable,
      "packageManager.registryCommand.executable"
    ),
    args: expectStringArray(value.args, "packageManager.registryCommand.args")
  };
}

function parsePackageManager(value: unknown): RepoPackageManager {
  if (!isRecord(value)) {
    throw new TypeError(
      'Invalid repository description: "packageManager" must be an object'
    );
  }
  const name = value.name;
  if (!isPackageManagerFamily(name)) {
    throw new TypeError(
      'Invalid repository description: "packageManager.name" is not a package manager'
    );
  }
  const variant = value.variant;
  if (!isPackageManagerVariant(variant)) {
    throw new TypeError(
      'Invalid repository description: "packageManager.variant" is not a package manager variant'
    );
  }
  if (VARIANT_FAMILIES[variant] !== name) {
    throw new TypeError(
      `Invalid repository description: package manager "${name}" cannot have variant "${variant}"`
    );
  }

  const packageManager: RepoPackageManager = {
    name,
    variant,
    lockfile: expectNonEmptyString(value.lockfile, "packageManager.lockfile"),
    registryCommand: parseRegistryCommand(value.registryCommand)
  };
  if (value.declaredVersion !== undefined) {
    packageManager.declaredVersion = expectString(
      value.declaredVersion,
      "packageManager.declaredVersion"
    );
  }
  return packageManager;
}

function parsePackages(value: unknown): Array<RepoPackage> {
  if (!Array.isArray(value)) {
    throw new TypeError(
      'Invalid repository description: "packages" must be an array'
    );
  }
  return value.map((pkg, index) => {
    if (!isRecord(pkg)) {
      throw new TypeError(
        `Invalid repository description: "packages[${index}]" must be an object`
      );
    }
    return {
      name: expectNonEmptyString(pkg.name, `packages[${index}].name`),
      path: expectNonEmptyString(pkg.path, `packages[${index}].path`)
    };
  });
}

export function parseRepoDescription(value: unknown): RepoDescription {
  if (!isRecord(value)) {
    throw new TypeError(
      "Invalid repository description: payload must be an object"
    );
  }
  return {
    root: expectNonEmptyString(value.root, "root"),
    packageManager: parsePackageManager(value.packageManager),
    globs: expectStringArray(value.globs, "globs"),
    packages: parsePackages(value.packages)
  };
}

export interface ProjectIdentity {
  name: string;
  description?: string;
}

function readProjectIdentity(root: string): ProjectIdentity {
  const fallback = { name: path.basename(root) };
  try {
    const packageJson: unknown = fs.readJsonSync(
      path.join(root, "package.json")
    );
    if (!isRecord(packageJson)) {
      return fallback;
    }
    const name =
      typeof packageJson.name === "string" ? packageJson.name : fallback.name;
    if (typeof packageJson.description === "string") {
      return { name, description: packageJson.description };
    }
    return { name };
  } catch {
    return fallback;
  }
}

export function projectFromRepoDescription(
  description: RepoDescription,
  identity: ProjectIdentity
): Project {
  const workspaces: Array<Workspace> = description.packages.map((pkg) => {
    const root = path.join(description.root, ...pkg.path.split("/"));
    return {
      name: pkg.name,
      paths: {
        root,
        packageJson: path.join(root, "package.json"),
        nodeModules: path.join(root, "node_modules")
      }
    };
  });

  const project: Project = {
    name: identity.name,
    packageManager: description.packageManager.name,
    paths: {
      root: description.root,
      packageJson: path.join(description.root, "package.json"),
      lockfile: path.join(
        description.root,
        description.packageManager.lockfile
      ),
      nodeModules: path.join(description.root, "node_modules")
    },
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
  return projectFromRepoDescription(
    description,
    readProjectIdentity(description.root)
  );
}
