import crypto from "node:crypto";
import nodeFs from "node:fs";
import path from "node:path";
import execa from "execa";
import { readJsonSync, existsSync, rmSync, writeFile } from "fs-extra";
import { readRegularFile, readVltConfigFile } from "@turbo/utils";
import { sync as globSync } from "fast-glob";
import yaml from "js-yaml";
import semver from "semver";
import type {
  PackageManager,
  Project,
  Workspace,
  WorkspaceInfo,
  Options
} from "./types";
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

function getWorkspacePackageManager({
  workspaceRoot
}: {
  workspaceRoot: string;
}): PackageManager | undefined {
  const packageJson = getPackageJson({ workspaceRoot });
  const { packageManager, devEngines } = packageJson;
  if (packageManager) {
    try {
      const match = PACKAGE_MANAGER_REGEX.exec(packageManager);
      if (match) {
        const manager = match.groups?.manager;
        return isPackageManager(manager) ? manager : undefined;
      }
    } catch (err) {
      // this won't always exist.
    }
    return undefined;
  }

  const hasDevEngines = Object.hasOwn(packageJson, "devEngines");
  if (
    hasDevEngines &&
    (!devEngines || typeof devEngines !== "object" || Array.isArray(devEngines))
  ) {
    throw invalidDevEnginesPackageManager(
      "`devEngines` must be an object containing `packageManager`"
    );
  }

  if (!devEngines || !("packageManager" in devEngines)) {
    return undefined;
  }

  const devEnginesPackageManager = devEngines.packageManager;
  if (
    !devEnginesPackageManager ||
    typeof devEnginesPackageManager !== "object" ||
    Array.isArray(devEnginesPackageManager)
  ) {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager` must be an object"
    );
  }

  if (Object.keys(devEnginesPackageManager).length === 0) {
    throw invalidDevEnginesPackageManager(
      'expected `{ "name": "pnpm", "version": "9.12.3" }`'
    );
  }

  if (!("name" in devEnginesPackageManager)) {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager.name` is required"
    );
  }

  const { name } = devEnginesPackageManager;
  if (typeof name !== "string") {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager.name` must be a string"
    );
  }

  if (name.length === 0) {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager.name` must not be empty"
    );
  }

  if (name.trim() !== name) {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager.name` must not contain leading or trailing whitespace"
    );
  }

  if (!isPackageManager(name)) {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager.name` must be one of `npm`, `pnpm`, `yarn`, `bun`, `vlt`, `nub`, or `aube`"
    );
  }

  if (!("version" in devEnginesPackageManager)) {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager.version` is required"
    );
  }

  const { version } = devEnginesPackageManager;
  if (typeof version !== "string") {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager.version` must be a string"
    );
  }

  if (version.length === 0) {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager.version` must not be empty"
    );
  }

  if (version.trim() !== version) {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager.version` must not contain leading or trailing whitespace"
    );
  }

  if (semver.validRange(version) === null) {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager.version` must be a valid semantic version range"
    );
  }

  const minVersion = semver.minVersion(version);
  if (minVersion === null) {
    throw invalidDevEnginesPackageManager(
      "`devEngines.packageManager.version` must admit at least one version"
    );
  }

  for (const disjunct of version.split("||")) {
    const disjunctMinVersion = semver.minVersion(disjunct.trim());
    if (disjunctMinVersion === null) {
      throw invalidDevEnginesPackageManager(
        "`devEngines.packageManager.version` must admit at least one version"
      );
    }

    if (
      disjunctMinVersion.major !== minVersion.major ||
      semver.satisfies(`${disjunctMinVersion.major + 1}.0.0`, disjunct.trim())
    ) {
      throw invalidDevEnginesPackageManager(
        "`devEngines.packageManager.version` must only allow versions within one major version"
      );
    }
  }

  return name;
}

function isPackageManager(value: unknown): value is PackageManager {
  return (
    typeof value === "string" &&
    SUPPORTED_PACKAGE_MANAGERS.has(value as PackageManager)
  );
}

function invalidDevEnginesPackageManager(message: string): ConvertError {
  return new ConvertError(
    `Invalid \`devEngines.packageManager\` field in package.json: ${message}`,
    {
      type: "package_manager-unable_to_detect"
    }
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

function getWorkspaceInfo({
  workspaceRoot
}: {
  workspaceRoot: string;
}): WorkspaceInfo {
  const packageJson = getPackageJson({ workspaceRoot });
  const workspaceDirectory = path.basename(workspaceRoot);

  const { name = workspaceDirectory, description } = packageJson;

  return {
    name,
    description
  };
}

function getPnpmWorkspaces({
  workspaceRoot
}: {
  workspaceRoot: string;
}): Array<string> {
  return getYamlWorkspaces({
    workspaceRoot,
    workspaceFileName: "pnpm-workspace.yaml"
  });
}

function getAubeWorkspaces({
  workspaceRoot
}: {
  workspaceRoot: string;
}): Array<string> {
  return getYamlWorkspaces({
    workspaceRoot,
    workspaceFileName: "aube-workspace.yaml"
  });
}

function getYamlWorkspaces({
  workspaceRoot,
  workspaceFileName
}: {
  workspaceRoot: string;
  workspaceFileName: string;
}): Array<string> {
  const workspaceFile = path.join(workspaceRoot, workspaceFileName);
  if (existsSync(workspaceFile)) {
    try {
      const workspaceConfig = yaml.load(
        readRegularFile(workspaceFile).toString("utf8")
      );
      // validate it's the type we expect
      if (
        workspaceConfig instanceof Object &&
        "packages" in workspaceConfig &&
        Array.isArray(workspaceConfig.packages)
      ) {
        return workspaceConfig.packages as Array<string>;
      }
    } catch (err) {
      throw new ConvertError(`failed to parse ${workspaceFile}`, {
        type: "pnpm-workspace_parse_error"
      });
    }
  }

  return [];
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

/**
 * vlt reads workspaces from the first of these that defines them:
 *  1. The workspaces field in vlt.json (a glob, a list of globs, or named groups of globs)
 *  2. The workspaces field in package.json
 *  3. The packages field in pnpm-workspace.yaml
 *
 * This function matches the behavior of vlt's workspace resolution: https://github.com/vltpkg/vltpkg/blob/4bb406ee9a5c8279072e556824c6c147334506e3/src/workspaces/src/index.ts#L233
 */
function getVltWorkspaces({ workspaceRoot }: { workspaceRoot: string }): {
  globs: Array<string>;
  workspaceConfig?: string;
} {
  const { workspaces: vltWorkspaces } = getVltJson({ workspaceRoot });
  if (vltWorkspaces !== undefined) {
    let globs: Array<string> = [];
    if (typeof vltWorkspaces === "string") {
      globs = [vltWorkspaces];
    } else if (Array.isArray(vltWorkspaces)) {
      globs = vltWorkspaces;
    } else if (vltWorkspaces instanceof Object) {
      // named groups
      globs = Object.values(vltWorkspaces).flat();
    }
    return { globs, workspaceConfig: "vlt.json" };
  }

  // vlt also accepts a single glob here, which the other package managers do not
  const { workspaces }: { workspaces?: unknown } = getPackageJson({
    workspaceRoot
  });
  if (workspaces !== undefined) {
    return {
      globs:
        typeof workspaces === "string"
          ? [workspaces]
          : parseWorkspacePackages({
              workspaces: workspaces as PackageJson["workspaces"]
            })
    };
  }

  const pnpmWorkspaces = getPnpmWorkspaces({ workspaceRoot });
  if (pnpmWorkspaces.length > 0) {
    return { globs: pnpmWorkspaces, workspaceConfig: "pnpm-workspace.yaml" };
  }

  return { globs: [] };
}

function expandPaths({
  root,
  lockFile,
  workspaceConfig
}: {
  root: string;
  lockFile: string;
  workspaceConfig?: string;
}) {
  const fromRoot = (p: string) => path.join(root, p);
  const paths: Project["paths"] = {
    root,
    lockfile: fromRoot(lockFile),
    packageJson: fromRoot("package.json"),
    nodeModules: fromRoot("node_modules")
  };

  if (workspaceConfig) {
    paths.workspaceConfig = fromRoot(workspaceConfig);
  }

  return paths;
}

function parseWorkspacePackages({
  workspaces
}: {
  workspaces: PackageJson["workspaces"];
}): Array<string> {
  if (!workspaces) {
    return [];
  }

  if (Array.isArray(workspaces)) {
    return workspaces;
  }

  if ("packages" in workspaces) {
    return workspaces.packages ?? [];
  }

  return [];
}

function expandWorkspaces({
  workspaceRoot,
  workspaceGlobs
}: {
  workspaceRoot: string;
  workspaceGlobs?: Array<string>;
}): Array<Workspace> {
  if (!workspaceGlobs) {
    return [];
  }
  const ignoredGlobs = workspaceGlobs
    .filter((glob) => glob.startsWith("!"))
    .map((glob) => glob.slice(1));

  return workspaceGlobs
    .filter((glob) => !glob.startsWith("!"))
    .flatMap((workspaceGlob) => {
      const workspacePackageJsonGlob = [`${workspaceGlob}/package.json`];
      return globSync(workspacePackageJsonGlob, {
        onlyFiles: true,
        absolute: true,
        cwd: workspaceRoot,
        ignore: ["**/node_modules/**", ...ignoredGlobs]
      });
    })
    .map((workspacePackageJson) => {
      const root = path.dirname(workspacePackageJson);
      const { name, description } = getWorkspaceInfo({ workspaceRoot: root });
      return {
        name,
        description,
        paths: {
          root,
          packageJson: workspacePackageJson,
          nodeModules: path.join(root, "node_modules")
        }
      };
    });
}

type LockfilePackageManager = Exclude<PackageManager, "vlt" | "nub" | "aube">;

const FOREIGN_LOCKFILE_PROBE_ORDER: Array<{
  manager: LockfilePackageManager;
  lockfiles: Array<string>;
}> = [
  { manager: "bun", lockfiles: ["bun.lock", "bun.lockb"] },
  { manager: "yarn", lockfiles: ["yarn.lock"] },
  { manager: "npm", lockfiles: ["package-lock.json"] }
];

function getPnpmLockfileNames({
  workspaceRoot
}: {
  workspaceRoot: string;
}): Array<string> {
  const packageManager = getWorkspacePackageManager({ workspaceRoot });

  if (packageManager === "nub") {
    return ["nub.lock", "lock.yaml", "aube-lock.yaml", "pnpm-lock.yaml"];
  }
  if (packageManager === "aube") {
    return ["aube-lock.yaml", "nub.lock", "lock.yaml", "pnpm-lock.yaml"];
  }
  return ["aube-lock.yaml", "nub.lock", "lock.yaml", "pnpm-lock.yaml"];
}

function getUnderlyingLockfileManager({
  workspaceRoot
}: {
  workspaceRoot: string;
}): LockfilePackageManager {
  const [bun, ...remainingManagers] = FOREIGN_LOCKFILE_PROBE_ORDER;
  if (
    bun.lockfiles.some((lockfile) =>
      existsSync(path.join(workspaceRoot, lockfile))
    )
  ) {
    return bun.manager;
  }

  if (
    getPnpmLockfileNames({ workspaceRoot }).some((lockfile) =>
      existsSync(path.join(workspaceRoot, lockfile))
    )
  ) {
    return "pnpm";
  }

  for (const { manager, lockfiles } of remainingManagers) {
    if (
      lockfiles.some((lockfile) =>
        existsSync(path.join(workspaceRoot, lockfile))
      )
    ) {
      return manager;
    }
  }

  return "npm";
}

/**
 * bun 1.2 replaced the binary bun.lockb with the text-based bun.lock as the
 * default lockfile, and reads bun.lock when both exist
 */
function getBunLockfileName({
  workspaceRoot
}: {
  workspaceRoot: string;
}): string {
  return existsSync(path.join(workspaceRoot, "bun.lock"))
    ? "bun.lock"
    : "bun.lockb";
}

function getUnderlyingLockfileName({
  workspaceRoot
}: {
  workspaceRoot: string;
}): string {
  const manager = getUnderlyingLockfileManager({ workspaceRoot });

  switch (manager) {
    case "bun": {
      return getBunLockfileName({ workspaceRoot });
    }
    case "pnpm": {
      return (
        getPnpmLockfileNames({ workspaceRoot }).find((lockfile) =>
          existsSync(path.join(workspaceRoot, lockfile))
        ) ?? "pnpm-lock.yaml"
      );
    }
    case "yarn": {
      return "yarn.lock";
    }
    case "npm": {
      return "package-lock.json";
    }
  }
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
  // bun can only print bun.lockb as a yarn lockfile. `bun bun.lock` succeeds
  // without printing anything, so there is nothing to convert
  if (path.basename(project.paths.lockfile) !== "bun.lockb") {
    removeLockFile({ project, options });
    return;
  }

  if (!options?.dry && existsSync(project.paths.lockfile)) {
    try {
      const { stdout } = await execa("bun", ["bun.lockb"], {
        stdin: "ignore",
        cwd: project.paths.root,
        preferLocal: true,
        shell: process.platform === "win32"
      });
      // write the yarn lockfile
      await writeFile(path.join(project.paths.root, "yarn.lock"), stdout);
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
  getWorkspacePackageManager,
  setPackageManagerDeclaration,
  removePackageManagerDeclaration,
  getWorkspaceInfo,
  expandPaths,
  expandWorkspaces,
  parseWorkspacePackages,
  getAubeWorkspaces,
  getPnpmWorkspaces,
  getVltJson,
  writeVltJsonSafe,
  removeVltJsonSafe,
  getVltWorkspaces,
  getBunLockfileName,
  getUnderlyingLockfileManager,
  getUnderlyingLockfileName,
  directoryInfo,
  getMainStep,
  isCompatibleWithBunWorkspaces,
  removeLockFile,
  bunLockToYarnLock
};
