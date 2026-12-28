import crypto from "node:crypto";
import nodeFs from "node:fs";
import path from "node:path";
import execa from "execa";
import { readJsonSync, existsSync, rmSync, writeFile } from "fs-extra";
import { readVltConfigFile } from "@turbo/utils/vlt";
import semver from "semver";
import type { PackageManager, Project, Options } from "./types";
import { ConvertError } from "./errors";

interface PackageJson {
  name: string;
  version: string;
  description?: string;
  packageManager?: string;
  devEngines?: {
    packageManager?: unknown;
  };
  workspaces?: Array<string> | { packages?: Array<string> };
  dependencies?: Record<string, string>;
  devDependencies?: Record<string, string>;
  peerDependencies?: Record<string, string>;
  optionalDependencies?: Record<string, string>;
}

interface VltJson {
  // a glob, a list of globs, or named groups of globs
  workspaces?: string | Array<string> | Record<string, string | Array<string>>;
  [key: string]: unknown;
}

interface DevEnginesPackageManagerDeclaration {
  name: PackageManager;
  version: string;
}

// adapted from https://github.com/nodejs/corepack/blob/cae770694e62f15fed33dd8023649d77d96023c1/sources/specUtils.ts#L14
const PACKAGE_MANAGER_REGEX = /^(?!_)(?<manager>.+)@(?<version>.+)$/;
const SUPPORTED_PACKAGE_MANAGERS = new Set<PackageManager>([
  "npm",
  "pnpm",
  "yarn",
  "bun",
  "vlt",
  "nub",
  "aube"
]);

function getPackageJson({
  workspaceRoot
}: {
  workspaceRoot: string;
}): PackageJson {
  const packageJsonPath = path.join(workspaceRoot, "package.json");
  try {
    return readJsonSync(packageJsonPath, "utf8") as PackageJson;
  } catch (err) {
    if (err && typeof err === "object" && "code" in err) {
      if (err.code === "ENOENT") {
        throw new ConvertError(`no "package.json" found at ${workspaceRoot}`, {
          type: "package_json-missing"
        });
      }
      if (err.code === "EJSONPARSE") {
        throw new ConvertError(
          `failed to parse "package.json" at ${workspaceRoot}`,
          {
            type: "package_json-parse_error"
          }
        );
      }
    }
    throw new Error(
      `unexpected error reading "package.json" at ${workspaceRoot}`
    );
  }
}

function isPackageManager(value: unknown): value is PackageManager {
  return (
    typeof value === "string" &&
    SUPPORTED_PACKAGE_MANAGERS.has(value as PackageManager)
  );
}

function getPackageManagerFromPackageManagerField(
  packageManager: string | undefined
): PackageManager | undefined {
  if (!packageManager) {
    return undefined;
  }

  const match = PACKAGE_MANAGER_REGEX.exec(packageManager);
  const manager = match?.groups?.manager;
  return isPackageManager(manager) ? manager : undefined;
}

function setPackageManagerDeclaration({
  packageJson,
  packageManager,
  version
}: {
  packageJson: PackageJson;
  packageManager: PackageManager;
  version: string;
}): void {
  const normalizedVersion = semver.valid(version) ?? version;
  delete packageJson.packageManager;
  const devEngines =
    packageJson.devEngines &&
    typeof packageJson.devEngines === "object" &&
    !Array.isArray(packageJson.devEngines)
      ? packageJson.devEngines
      : {};
  packageJson.devEngines = {
    ...devEngines,
    packageManager: {
      name: packageManager,
      version: normalizedVersion
    }
  };
}

function removePackageManagerDeclaration({
  packageJson,
  packageManager
}: {
  packageJson: PackageJson;
  packageManager: PackageManager;
}): void {
  if (
    getPackageManagerFromPackageManagerField(packageJson.packageManager) ===
    packageManager
  ) {
    delete packageJson.packageManager;
  }

  const devEnginesPackageManager = packageJson.devEngines?.packageManager;
  if (
    isDevEnginesPackageManagerDeclaration(devEnginesPackageManager) &&
    devEnginesPackageManager.name === packageManager
  ) {
    delete packageJson.devEngines?.packageManager;
  }
}

function isDevEnginesPackageManagerDeclaration(
  value: unknown
): value is DevEnginesPackageManagerDeclaration {
  return (
    value !== null &&
    typeof value === "object" &&
    !Array.isArray(value) &&
    "name" in value &&
    isPackageManager(value.name) &&
    "version" in value &&
    typeof value.version === "string"
  );
}

function getVltJson({ workspaceRoot }: { workspaceRoot: string }): VltJson {
  const vltJsonPath = path.join(workspaceRoot, "vlt.json");
  try {
    const vltJson = readVltConfigFile(vltJsonPath);
    if (vltJson === undefined) {
      return {};
    }
    // validate it's the type we expect
    if (vltJson instanceof Object && !Array.isArray(vltJson)) {
      return vltJson as VltJson;
    }
  } catch (err) {
    throw new ConvertError(`failed to parse ${vltJsonPath}`, {
      type: "vlt-workspace_parse_error"
    });
  }

  return {};
}

function assertSafeVltConfigPath({
  workspaceRoot,
  targetPath
}: {
  workspaceRoot: string;
  targetPath: string;
}): void {
  const resolvedRoot = path.resolve(workspaceRoot);
  const resolvedTarget = path.resolve(targetPath);
  const relative = path.relative(resolvedRoot, resolvedTarget);
  if (
    relative === "" ||
    relative.startsWith("..") ||
    path.isAbsolute(relative)
  ) {
    throw new ConvertError(
      `Refusing to modify vlt.json outside workspace root: ${targetPath}`,
      { type: "vlt-workspace_parse_error" }
    );
  }

  const rootStat = nodeFs.lstatSync(resolvedRoot);
  if (rootStat.isSymbolicLink() || !rootStat.isDirectory()) {
    throw new ConvertError(
      `Refusing to modify vlt.json under non-directory or symlinked root: ${workspaceRoot}`,
      { type: "vlt-workspace_parse_error" }
    );
  }

  let cursor = resolvedRoot;
  for (const segment of relative.split(path.sep)) {
    cursor = path.join(cursor, segment);
    try {
      if (nodeFs.lstatSync(cursor).isSymbolicLink()) {
        throw new ConvertError(`Refusing to follow symlink at ${cursor}`, {
          type: "vlt-workspace_parse_error"
        });
      }
    } catch (err) {
      if (
        err &&
        typeof err === "object" &&
        "code" in err &&
        (err as { code?: unknown }).code === "ENOENT"
      ) {
        break;
      }
      throw err;
    }
  }
}

function readExistingFileMode(filePath: string): number | undefined {
  try {
    const stat = nodeFs.lstatSync(filePath);
    if (stat.isFile()) {
      /* eslint-disable no-bitwise -- POSIX mode permission bits */
      return stat.mode & 0o777;
      /* eslint-enable no-bitwise */
    }
  } catch {
    // file does not exist or cannot be stat'd
  }
  return undefined;
}

function writeVltJsonSafe({
  workspaceRoot,
  vltJson
}: {
  workspaceRoot: string;
  vltJson: VltJson;
}): void {
  const vltJsonPath = path.join(workspaceRoot, "vlt.json");
  assertSafeVltConfigPath({ workspaceRoot, targetPath: vltJsonPath });

  const existingMode = readExistingFileMode(vltJsonPath);
  const fallbackMode = readExistingFileMode(
    path.join(workspaceRoot, "package.json")
  );
  /* eslint-disable no-bitwise -- strip execute bits for newly created JSON */
  const targetMode =
    existingMode ?? (fallbackMode !== undefined ? fallbackMode & 0o666 : 0o600);
  /* eslint-enable no-bitwise */

  const noFollow = nodeFs.constants.O_NOFOLLOW ?? 0;
  const tmpName = `.vlt.json.turbo-tmp-${process.pid}-${crypto.randomBytes(6).toString("hex")}`;
  const tmpPath = path.join(workspaceRoot, tmpName);
  const serialized = `${JSON.stringify(vltJson, null, 2)}\n`;

  let fd: number | undefined;
  try {
    /* eslint-disable no-bitwise -- POSIX open(2) flags bitmask */
    const openFlags =
      nodeFs.constants.O_WRONLY |
      nodeFs.constants.O_CREAT |
      nodeFs.constants.O_EXCL |
      noFollow;
    /* eslint-enable no-bitwise */
    // Always stage with owner-only permissions before writing any bytes.
    fd = nodeFs.openSync(tmpPath, openFlags, 0o600);
    nodeFs.writeFileSync(fd, serialized, "utf8");
    if (process.platform !== "win32") {
      nodeFs.fchmodSync(fd, targetMode);
    }
    nodeFs.closeSync(fd);
    fd = undefined;
    assertSafeVltConfigPath({ workspaceRoot, targetPath: vltJsonPath });
    nodeFs.renameSync(tmpPath, vltJsonPath);
  } catch (err) {
    if (fd !== undefined) {
      try {
        nodeFs.closeSync(fd);
      } catch {
        // ignore close failure on error path
      }
    }
    try {
      nodeFs.rmSync(tmpPath, { force: true });
    } catch {
      // ignore cleanup failure
    }
    throw err;
  }
}

function removeVltJsonSafe({ workspaceRoot }: { workspaceRoot: string }): void {
  const vltJsonPath = path.join(workspaceRoot, "vlt.json");
  assertSafeVltConfigPath({ workspaceRoot, targetPath: vltJsonPath });
  rmSync(vltJsonPath, { force: true });
}

function directoryInfo({ directory }: { directory: string }) {
  const dir = path.resolve(process.cwd(), directory);
  return { exists: existsSync(dir), absolute: dir };
}

function getMainStep({
  packageManager,
  action,
  project
}: {
  packageManager: PackageManager;
  action: "create" | "remove";
  project: Project;
}) {
  const hasWorkspaces = project.workspaceData.globs.length > 0;
  return `${action === "remove" ? "Removing" : "Adding"} ${packageManager} ${
    hasWorkspaces ? "workspaces" : ""
  } ${action === "remove" ? "from" : "to"} ${project.name}`;
}

/**
 * At the time of writing, bun only support simple globs (can only end in /*) for workspaces. This means we can't convert all projects
 * from other package manager workspaces to bun workspaces, we first have to validate that the globs are compatible.
 *
 * NOTE: It's possible a project could work with bun workspaces, but just not in the way its globs are currently defined. We will
 * not change existing globs to make a project work with bun, we will only convert projects that are already compatible.
 *
 * This function matches the behavior of bun's glob validation: https://github.com/oven-sh/bun/blob/92e95c86dd100f167fb4cf8da1db202b5211d2c1/src/install/lockfile.zig#L2889
 */
function isCompatibleWithBunWorkspaces({
  project
}: {
  project: Project;
}): boolean {
  const validator = (glob: string) => {
    if (glob.includes("*")) {
      // no multi level globs
      if (glob.includes("**")) {
        return false;
      }

      // no * in the middle of a path
      const withoutLastPathSegment = glob.split("/").slice(0, -1).join("/");
      if (withoutLastPathSegment.includes("*")) {
        return false;
      }
    }
    // no fancy glob patterns
    if (["!", "[", "]", "{", "}"].some((char) => glob.includes(char))) {
      return false;
    }

    return true;
  };

  return project.workspaceData.globs.every(validator);
}

function removeLockFile({
  project,
  options
}: {
  project: Project;
  options?: Options;
}) {
  if (!options?.dry) {
    // remove the lockfile
    rmSync(project.paths.lockfile, { force: true });
  }
}

async function bunLockToYarnLock({
  project,
  options
}: {
  project: Project;
  options?: Options;
}) {
  if (!options?.dry && existsSync(project.paths.lockfile)) {
    try {
      // `bun bun.lockb` reads the binary lockfile and prints a yarn.lock. It has
      // nothing to read in a repository that only has the text `bun.lock`, so
      // that lockfile is dropped below without a conversion, as it is when
      // converting from npm or pnpm.
      if (path.basename(project.paths.lockfile) === "bun.lockb") {
        const { stdout } = await execa("bun", ["bun.lockb"], {
          stdin: "ignore",
          cwd: project.paths.root,
          preferLocal: true,
          shell: process.platform === "win32"
        });
        // write the yarn lockfile
        await writeFile(path.join(project.paths.root, "yarn.lock"), stdout);
      }
    } catch (err) {
      // do nothing
    } finally {
      // remove the old lockfile
      rmSync(project.paths.lockfile, { force: true });
    }
  }
}

export {
  getPackageJson,
  setPackageManagerDeclaration,
  removePackageManagerDeclaration,
  getVltJson,
  writeVltJsonSafe,
  removeVltJsonSafe,
  directoryInfo,
  getMainStep,
  isCompatibleWithBunWorkspaces,
  removeLockFile,
  bunLockToYarnLock
};
