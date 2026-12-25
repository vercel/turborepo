import fs from "node:fs";
import path from "node:path";
import { sync as globSync } from "fast-glob";
import yaml from "js-yaml";
import semver from "semver";
import { readTurboJson } from "./turbo-json";
import { readVltConfigFile } from "./vlt";
import type {
  PackageManagerFamily,
  PackageManagerVariant,
  RepoDescription,
  RepoPackage,
  RepoPackageManager,
  RegistryCommand
} from "./types";

export type PackageManagerFallback =
  | "declaration-only"
  | "invalid-declaration"
  | "detect"
  | "detect-keeping-declaration"
  | "detect-or-npm";

export interface DescribeRepoOptions {
  fallback?: PackageManagerFallback;
  findRoot?: boolean;
}

type LockfileFormat =
  | "npm"
  | "pnpm6"
  | "pnpm7and8"
  | "pnpm9"
  | "yarn"
  | "berry"
  | "bun"
  | "vlt";

interface ResolvedManager {
  family: PackageManagerFamily;
  variant: PackageManagerVariant;
  format: LockfileFormat;
  declaredVersion?: string;
}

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

const VLT_WORKSPACE_MESSAGE =
  "vlt.json: `workspaces` must be a glob, a list of globs, or named groups of them";
const PACKAGE_JSON_VLT_WORKSPACE_MESSAGE =
  'package.json: `workspaces` must be a glob, a list of globs, or `{ "packages": [...] }`. Named workspace groups belong in vlt.json';

class DeclarationError extends Error {
  constructor(
    message: string,
    readonly narrow: boolean,
    readonly missing: boolean = false
  ) {
    super(message);
    this.name = "DeclarationError";
  }
}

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

function lockfileName(format: LockfileFormat): string {
  switch (format) {
    case "npm": {
      return "package-lock.json";
    }
    case "pnpm6":
    case "pnpm7and8":
    case "pnpm9": {
      return "pnpm-lock.yaml";
    }
    case "yarn":
    case "berry": {
      return "yarn.lock";
    }
    case "bun": {
      return "bun.lock";
    }
    case "vlt": {
      return "vlt-lock.json";
    }
  }
}

function registryCommand(
  family: PackageManagerFamily,
  format: LockfileFormat
): RegistryCommand {
  switch (family) {
    case "npm": {
      return { executable: "npx", args: ["--yes"] };
    }
    case "pnpm": {
      return { executable: "pnpm", args: ["dlx"] };
    }
    case "yarn": {
      return format === "berry"
        ? { executable: "yarn", args: ["dlx"] }
        : { executable: "npx", args: ["--yes"] };
    }
    case "bun": {
      return { executable: "bun", args: ["x"] };
    }
    case "vlt": {
      return { executable: "vlx", args: ["--yes", "--"] };
    }
    case "nub": {
      return { executable: "nubx", args: [] };
    }
    case "aube": {
      return { executable: "aubx", args: [] };
    }
  }
}

function isPnpmFormat(format: LockfileFormat): boolean {
  return format === "pnpm6" || format === "pnpm7and8" || format === "pnpm9";
}

function pnpmFormatFromLockfileContents(contents: string): LockfileFormat {
  try {
    const parsed = yaml.load(contents);
    if (isRecord(parsed) && typeof parsed.lockfileVersion === "string") {
      const version = parsed.lockfileVersion;
      const major = version
        .replaceAll("'", "")
        .replaceAll('"', "")
        .split(".")[0];
      if (major === "9") {
        return "pnpm9";
      }
      if (major === "6") {
        return "pnpm6";
      }
    }
  } catch {
    // An unreadable header falls through to the default format.
  }
  return "pnpm7and8";
}

function readPnpmFormatFromFile(filePath: string): LockfileFormat {
  try {
    return pnpmFormatFromLockfileContents(fs.readFileSync(filePath, "utf8"));
  } catch {
    return "pnpm7and8";
  }
}

function isBerryMetadataLine(line: string): boolean {
  const withoutBom = line.startsWith("\uFEFF") ? line.slice(1) : line;
  const trimmedCr = withoutBom.endsWith("\r")
    ? withoutBom.slice(0, -1)
    : withoutBom;
  if (!trimmedCr.startsWith("__metadata:")) {
    return false;
  }
  const after = trimmedCr.slice("__metadata:".length);
  if (after.length === 0) {
    return true;
  }
  const next = after[0] ?? "";
  return next === "{" || /\s/.test(next);
}

function isYarn1HeaderLine(line: string): boolean {
  const withoutBom = line.startsWith("\uFEFF") ? line.slice(1) : line;
  const trimmed = withoutBom.trim();
  if (!trimmed.startsWith("#")) {
    return false;
  }
  return trimmed.slice(1).trim().toLowerCase() === "yarn lockfile v1";
}

function detectYarnFormat(root: string): LockfileFormat {
  const lockfile = path.join(root, "yarn.lock");
  const contents = fs.readFileSync(lockfile, "utf8");
  const lines = contents.split(/\r?\n/);
  if (lines.some(isBerryMetadataLine)) {
    return "berry";
  }
  if (lines.some(isYarn1HeaderLine)) {
    return "yarn";
  }
  throw new Error(
    `Could not determine Yarn lockfile format from ${lockfile}. Expected a Yarn v1 header or Berry __metadata block.`
  );
}

function underlyingFormat(
  family: "nub" | "aube",
  root: string
): LockfileFormat {
  if (family === "nub") {
    if (fs.existsSync(path.join(root, "bun.lock"))) {
      return "bun";
    }
    for (const native of ["nub.lock", "lock.yaml"]) {
      const filePath = path.join(root, native);
      if (fs.existsSync(filePath)) {
        return readPnpmFormatFromFile(filePath);
      }
    }
    if (fs.existsSync(path.join(root, "pnpm-lock.yaml"))) {
      return readPnpmFormatFromFile(path.join(root, "pnpm-lock.yaml"));
    }
    if (fs.existsSync(path.join(root, "yarn.lock"))) {
      try {
        return detectYarnFormat(root);
      } catch {
        return "yarn";
      }
    }
    return "npm";
  }

  if (fs.existsSync(path.join(root, "aube-lock.yaml"))) {
    return readPnpmFormatFromFile(path.join(root, "aube-lock.yaml"));
  }
  if (fs.existsSync(path.join(root, "pnpm-lock.yaml"))) {
    return readPnpmFormatFromFile(path.join(root, "pnpm-lock.yaml"));
  }
  if (fs.existsSync(path.join(root, "bun.lock"))) {
    return "bun";
  }
  if (fs.existsSync(path.join(root, "yarn.lock"))) {
    try {
      return detectYarnFormat(root);
    } catch {
      return "yarn";
    }
  }
  return "npm";
}

function managerForDeclaration(
  root: string,
  family: PackageManagerFamily,
  version: semver.SemVer,
  declaredVersion?: string
): ResolvedManager {
  let format: LockfileFormat;
  let variant: PackageManagerVariant;
  switch (family) {
    case "npm": {
      format = "npm";
      variant = "npm";
      break;
    }
    case "pnpm": {
      if (version.major < 7) {
        format = "pnpm6";
        variant = "pnpm6";
      } else if (version.major >= 9) {
        format = "pnpm9";
        variant = "pnpm9";
      } else {
        format = "pnpm7and8";
        variant = "pnpm";
      }
      break;
    }
    case "yarn": {
      if (version.major >= 2) {
        format = "berry";
        variant = "berry";
      } else {
        format = "yarn";
        variant = "yarn";
      }
      break;
    }
    case "bun": {
      format = "bun";
      variant = "bun";
      break;
    }
    case "vlt": {
      format = "vlt";
      variant = "vlt";
      break;
    }
    case "nub": {
      format = underlyingFormat("nub", root);
      variant = "nub";
      break;
    }
    case "aube": {
      format = underlyingFormat("aube", root);
      variant = "aube";
      break;
    }
  }
  const manager: ResolvedManager = { family, variant, format };
  if (declaredVersion !== undefined) {
    manager.declaredVersion = declaredVersion;
  }
  return manager;
}

function managerForDetected(
  family: PackageManagerFamily,
  format: LockfileFormat
): ResolvedManager {
  const variant: PackageManagerVariant =
    family === "yarn"
      ? format === "berry"
        ? "berry"
        : "yarn"
      : family === "pnpm"
        ? "pnpm"
        : family;
  return { family, variant, format };
}

function sameLockfileFamily(
  left: LockfileFormat,
  right: LockfileFormat
): boolean {
  return (isPnpmFormat(left) && isPnpmFormat(right)) || left === right;
}

function detectManager(root: string): ResolvedManager {
  const found: Array<ResolvedManager> = [];

  const aubeLock = path.join(root, "aube-lock.yaml");
  if (fs.existsSync(aubeLock)) {
    found.push(managerForDetected("aube", readPnpmFormatFromFile(aubeLock)));
  }
  if (fs.existsSync(path.join(root, "pnpm-lock.yaml"))) {
    found.push(managerForDetected("pnpm", "pnpm7and8"));
  }
  if (fs.existsSync(path.join(root, "package-lock.json"))) {
    found.push(managerForDetected("npm", "npm"));
  }
  if (fs.existsSync(path.join(root, "yarn.lock"))) {
    found.push(managerForDetected("yarn", detectYarnFormat(root)));
  }
  if (fs.existsSync(path.join(root, "bun.lock"))) {
    found.push(managerForDetected("bun", "bun"));
  } else if (fs.existsSync(path.join(root, "bun.lockb"))) {
    throw new DeclarationError(
      "Only found bun.lockb, please run `bun install --save-text-lockfile`",
      true
    );
  }
  if (fs.existsSync(path.join(root, "vlt-lock.json"))) {
    found.push(managerForDetected("vlt", "vlt"));
  }

  if (found.length === 0) {
    throw new DeclarationError(
      "Missing `devEngines.packageManager` or legacy `packageManager` field in package.json",
      false,
      true
    );
  }
  if (found.length > 1) {
    const managers = found.map((manager) => manager.family).join(", ");
    throw new DeclarationError(
      `Multiple package managers in your repository: ${managers}. Please use one package manager.`,
      false
    );
  }
  return found[0];
}

function parseLegacyDeclaration(
  root: string,
  declaration: string
): ResolvedManager {
  if (/[\r\n]/.test(declaration)) {
    throw new DeclarationError(
      "Could not parse the `packageManager` field in package.json",
      true
    );
  }
  const match = /^(?!_)([^@]+)@(.+)$/.exec(declaration);
  if (!match) {
    throw new DeclarationError(
      "Could not parse the `packageManager` field in package.json",
      true
    );
  }
  const name = match[1] ?? "";
  const version = match[2] ?? "";
  if (!isPackageManagerFamily(name)) {
    throw new DeclarationError(
      "Could not parse the `packageManager` field in package.json",
      true
    );
  }
  if (version.startsWith("http")) {
    if (name === "yarn") {
      try {
        return managerForDetected("yarn", detectYarnFormat(root));
      } catch {
        throw new DeclarationError(
          "Missing `devEngines.packageManager` or legacy `packageManager` field in package.json",
          false,
          true
        );
      }
    }
    if (name === "pnpm") {
      const lockfile = path.join(root, "pnpm-lock.yaml");
      if (!fs.existsSync(lockfile)) {
        throw new DeclarationError(
          "Missing `devEngines.packageManager` or legacy `packageManager` field in package.json",
          false,
          true
        );
      }
      return managerForDetected("pnpm", "pnpm7and8");
    }
    if (name === "npm") {
      return managerForDeclaration(root, name, new semver.SemVer("0.0.0"));
    }
    if (name === "bun") {
      return managerForDeclaration(root, name, new semver.SemVer("0.0.0"));
    }
    if (name === "vlt") {
      return managerForDeclaration(root, name, new semver.SemVer("0.0.0"));
    }
    return managerForDeclaration(root, name, new semver.SemVer("0.0.0"));
  }
  const parsedVersion = semver.parse(version);
  if (!parsedVersion) {
    throw new DeclarationError(`Invalid semantic version: ${version}`, true);
  }
  return managerForDeclaration(root, name, parsedVersion, version);
}

function invalidDevEngines(message: string): DeclarationError {
  return new DeclarationError(
    `Invalid \`devEngines.packageManager\` field in package.json: ${message}`,
    false
  );
}

function parseDevEnginesDeclaration(
  root: string,
  packageJson: unknown
): ResolvedManager {
  if (!isRecord(packageJson)) {
    throw new DeclarationError(
      "Missing `devEngines.packageManager` or legacy `packageManager` field in package.json",
      false,
      true
    );
  }
  const hasDevEngines = Object.hasOwn(packageJson, "devEngines");
  const devEngines = packageJson.devEngines;
  if (hasDevEngines && !isRecord(devEngines)) {
    throw invalidDevEngines(
      "`devEngines` must be an object containing `packageManager`"
    );
  }
  if (!isRecord(devEngines) || !("packageManager" in devEngines)) {
    throw new DeclarationError(
      "Missing `devEngines.packageManager` or legacy `packageManager` field in package.json",
      false,
      true
    );
  }
  const entry = devEngines.packageManager;
  if (!isRecord(entry)) {
    throw invalidDevEngines("`devEngines.packageManager` must be an object");
  }
  if (Object.keys(entry).length === 0) {
    throw invalidDevEngines(
      'expected `{ "name": "pnpm", "version": "9.12.3" }`'
    );
  }
  if (!("name" in entry)) {
    throw invalidDevEngines("`devEngines.packageManager.name` is required");
  }
  const name = entry.name;
  if (typeof name !== "string") {
    throw invalidDevEngines(
      "`devEngines.packageManager.name` must be a string"
    );
  }
  if (name.length === 0) {
    throw invalidDevEngines(
      "`devEngines.packageManager.name` must not be empty"
    );
  }
  if (name.trim() !== name) {
    throw invalidDevEngines(
      "`devEngines.packageManager.name` must not contain leading or trailing whitespace"
    );
  }
  if (!isPackageManagerFamily(name)) {
    throw invalidDevEngines(
      "`devEngines.packageManager.name` must be one of `npm`, `pnpm`, `yarn`, `bun`, `vlt`, `nub`, or `aube`"
    );
  }
  if (!("version" in entry)) {
    throw invalidDevEngines("`devEngines.packageManager.version` is required");
  }
  const version = entry.version;
  if (typeof version !== "string") {
    throw invalidDevEngines(
      "`devEngines.packageManager.version` must be a string"
    );
  }
  if (version.length === 0) {
    throw invalidDevEngines(
      "`devEngines.packageManager.version` must not be empty"
    );
  }
  if (version.trim() !== version) {
    throw invalidDevEngines(
      "`devEngines.packageManager.version` must not contain leading or trailing whitespace"
    );
  }
  if (semver.validRange(version) === null) {
    throw invalidDevEngines(
      "`devEngines.packageManager.version` must be a valid semantic version range"
    );
  }
  const minVersion = semver.minVersion(version);
  if (minVersion === null) {
    throw invalidDevEngines(
      "`devEngines.packageManager.version` must admit at least one version"
    );
  }
  for (const disjunct of version.split("||")) {
    const disjunctVersion = semver.minVersion(disjunct.trim());
    if (disjunctVersion === null) {
      throw invalidDevEngines(
        "`devEngines.packageManager.version` must admit at least one version"
      );
    }
    if (
      disjunctVersion.major !== minVersion.major ||
      semver.satisfies(`${disjunctVersion.major + 1}.0.0`, disjunct.trim())
    ) {
      throw invalidDevEngines(
        "`devEngines.packageManager.version` must only allow versions within one major version"
      );
    }
  }

  const manager = managerForDeclaration(root, name, minVersion, version);
  let detected: ResolvedManager | undefined;
  try {
    detected = detectManager(root);
  } catch (error) {
    if (
      error instanceof DeclarationError &&
      error.message.startsWith("Missing `devEngines.packageManager`")
    ) {
      detected = undefined;
    } else {
      throw error;
    }
  }
  if (detected && !sameLockfileFamily(manager.format, detected.format)) {
    throw new DeclarationError(
      `Package manager mismatch: \`devEngines.packageManager\` declares \`${manager.family}\`, but the lockfile indicates \`${detected.family}\`.`,
      false
    );
  }
  return manager;
}

function readManagerDeclaration(root: string): ResolvedManager {
  const packageJsonPath = path.join(root, "package.json");
  if (!fs.existsSync(packageJsonPath)) {
    throw new Error(`no "package.json" found at ${root}`);
  }
  let packageJson: unknown;
  try {
    packageJson = JSON.parse(
      fs.readFileSync(packageJsonPath, "utf8")
    ) as unknown;
  } catch {
    throw new Error(`failed to parse "package.json" at ${root}`);
  }
  if (!isRecord(packageJson)) {
    throw new Error(`failed to parse "package.json" at ${root}`);
  }
  if (typeof packageJson.packageManager === "string") {
    return parseLegacyDeclaration(root, packageJson.packageManager);
  }
  return parseDevEnginesDeclaration(root, packageJson);
}

function resolveManager(
  root: string,
  fallback: PackageManagerFallback
): ResolvedManager {
  let declarationError: unknown;
  try {
    return readManagerDeclaration(root);
  } catch (error) {
    declarationError = error;
  }

  const declarationFailure = declarationError;
  const narrow =
    declarationFailure instanceof DeclarationError
      ? declarationFailure.narrow
      : false;

  const shouldDetect =
    fallback === "declaration-only"
      ? false
      : fallback === "invalid-declaration"
        ? narrow
        : true;
  if (!shouldDetect) {
    throw declarationFailure;
  }

  try {
    return detectManager(root);
  } catch (detectError) {
    switch (fallback) {
      case "declaration-only": {
        throw declarationFailure;
      }
      case "detect":
      case "invalid-declaration": {
        throw detectError;
      }
      case "detect-or-npm": {
        return managerForDeclaration(root, "npm", new semver.SemVer("0.0.0"));
      }
      case "detect-keeping-declaration": {
        throw narrow ? detectError : declarationFailure;
      }
    }
  }
}

function readPackageJsonObject(filePath: string): unknown {
  return JSON.parse(fs.readFileSync(filePath, "utf8")) as unknown;
}

function parseRootTurboConfig(dir: string): boolean {
  for (const filename of ["turbo.json", "turbo.jsonc"]) {
    try {
      const config = readTurboJson(path.join(dir, filename));
      if (!isRecord(config.value) || !("extends" in config.value)) {
        return true;
      }
    } catch {
      // keep looking at the next candidate
    }
  }
  return false;
}

function findRepositoryRoot(start: string): string {
  const resolved = path.resolve(start);
  if (!fs.existsSync(resolved) || !fs.statSync(resolved).isDirectory()) {
    throw new Error(
      `Could not find directory at ${resolved}. Ensure the directory exists.`
    );
  }
  const rootFs = path.parse(resolved).root;
  let current = resolved;
  let nearestPackageJson: string | undefined;
  while (true) {
    if (parseRootTurboConfig(current)) {
      return current;
    }
    if (
      !nearestPackageJson &&
      fs.existsSync(path.join(current, "package.json"))
    ) {
      nearestPackageJson = current;
    }
    if (current === rootFs) {
      break;
    }
    current = path.dirname(current);
  }
  if (nearestPackageJson) {
    return nearestPackageJson;
  }
  throw new Error(`Failed to find repository root containing ${resolved}.`);
}

function readPackageJsonWorkspaces(root: string): Array<string> | undefined {
  const packageJsonPath = path.join(root, "package.json");
  let packageJson: unknown;
  try {
    packageJson = readPackageJsonObject(packageJsonPath);
  } catch {
    return undefined;
  }
  if (!isRecord(packageJson)) {
    return undefined;
  }
  const workspaces = packageJson.workspaces;
  if (
    Array.isArray(workspaces) &&
    workspaces.every((item) => typeof item === "string")
  ) {
    return workspaces.length > 0 ? workspaces : undefined;
  }
  if (
    isRecord(workspaces) &&
    Array.isArray(workspaces.packages) &&
    workspaces.packages.every((item) => typeof item === "string")
  ) {
    return workspaces.packages.length > 0 ? workspaces.packages : undefined;
  }
  return undefined;
}

function readYamlWorkspaces(
  root: string,
  filename: string
): Array<string> | undefined {
  const filePath = path.join(root, filename);
  if (!fs.existsSync(filePath)) {
    return undefined;
  }
  try {
    const parsed = yaml.load(fs.readFileSync(filePath, "utf8"));
    if (isRecord(parsed) && Array.isArray(parsed.packages)) {
      const packages = parsed.packages;
      if (packages.every((item) => typeof item === "string")) {
        return packages.length > 0 ? packages : undefined;
      }
    }
  } catch {
    return undefined;
  }
  return undefined;
}

function parseVltGlobs(value: unknown, message: string): Array<string> {
  if (typeof value === "string") {
    return [value];
  }
  if (Array.isArray(value) && value.every((item) => typeof item === "string")) {
    return value;
  }
  if (isRecord(value)) {
    const globs: Array<string> = [];
    for (const group of Object.values(value)) {
      if (typeof group === "string") {
        globs.push(group);
      } else if (
        Array.isArray(group) &&
        group.every((item) => typeof item === "string")
      ) {
        globs.push(...group);
      } else {
        throw new Error(message);
      }
    }
    return globs;
  }
  throw new Error(message);
}

function readVltJsonWorkspaces(
  filePath: string,
  raw: unknown
): { globs: Array<string>; source: string } | undefined {
  if (!isRecord(raw)) {
    throw new Error(`${path.basename(filePath)}: must be a JSON object`);
  }
  if (!("workspaces" in raw) || raw.workspaces === undefined) {
    return undefined;
  }
  return {
    globs: parseVltGlobs(raw.workspaces, VLT_WORKSPACE_MESSAGE),
    source: "vlt.json"
  };
}

function readVltPackageJsonWorkspaces(
  root: string
): { globs: Array<string>; source: string } | undefined {
  let raw: unknown;
  try {
    raw = readPackageJsonObject(path.join(root, "package.json"));
  } catch {
    return undefined;
  }
  if (
    !isRecord(raw) ||
    !("workspaces" in raw) ||
    raw.workspaces === undefined
  ) {
    return undefined;
  }
  const workspaces = raw.workspaces;
  if (typeof workspaces === "string") {
    return { globs: [workspaces], source: "package.json" };
  }
  if (Array.isArray(workspaces)) {
    if (!workspaces.every((item) => typeof item === "string")) {
      throw new Error(PACKAGE_JSON_VLT_WORKSPACE_MESSAGE);
    }
    return { globs: workspaces, source: "package.json" };
  }
  if (isRecord(workspaces)) {
    for (const key of Object.keys(workspaces)) {
      if (key !== "packages" && key !== "nohoist") {
        throw new Error(PACKAGE_JSON_VLT_WORKSPACE_MESSAGE);
      }
    }
    if (!("packages" in workspaces) || workspaces.packages === undefined) {
      return { globs: [], source: "package.json" };
    }
    const packages = workspaces.packages;
    if (typeof packages === "string") {
      return { globs: [packages], source: "package.json" };
    }
    if (
      Array.isArray(packages) &&
      packages.every((item) => typeof item === "string")
    ) {
      return { globs: packages, source: "package.json" };
    }
    throw new Error(PACKAGE_JSON_VLT_WORKSPACE_MESSAGE);
  }
  throw new Error(PACKAGE_JSON_VLT_WORKSPACE_MESSAGE);
}

function readVltWorkspaces(
  root: string
): { globs: Array<string>; source: string } | undefined {
  const vltJsonPath = path.join(root, "vlt.json");
  let raw: unknown;
  try {
    raw = readVltConfigFile(vltJsonPath);
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    throw new Error(`vlt.json: ${message}`);
  }
  if (raw !== undefined) {
    let parsedJson: unknown;
    try {
      parsedJson = typeof raw === "string" ? (JSON.parse(raw) as unknown) : raw;
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      throw new Error(`vlt.json: ${message}`);
    }
    const fromVlt = readVltJsonWorkspaces(vltJsonPath, parsedJson);
    if (fromVlt) {
      return fromVlt;
    }
  }
  const fromPackageJson = readVltPackageJsonWorkspaces(root);
  if (fromPackageJson) {
    return fromPackageJson;
  }
  const pnpmGlobs = readYamlWorkspaces(root, "pnpm-workspace.yaml");
  if (pnpmGlobs && pnpmGlobs.length > 0) {
    return { globs: pnpmGlobs, source: "pnpm-workspace.yaml" };
  }
  return undefined;
}

function readConfiguredWorkspaces(
  root: string,
  manager: ResolvedManager
): { globs: Array<string>; source: string } | undefined {
  switch (manager.family) {
    case "npm":
    case "yarn":
    case "bun": {
      const globs = readPackageJsonWorkspaces(root);
      return globs ? { globs, source: "package.json" } : undefined;
    }
    case "pnpm": {
      const globs = readYamlWorkspaces(root, "pnpm-workspace.yaml");
      return globs ? { globs, source: "pnpm-workspace.yaml" } : undefined;
    }
    case "vlt": {
      return readVltWorkspaces(root);
    }
    case "nub": {
      if (isPnpmFormat(manager.format)) {
        const pnpmGlobs = readYamlWorkspaces(root, "pnpm-workspace.yaml");
        if (pnpmGlobs) {
          return { globs: pnpmGlobs, source: "pnpm-workspace.yaml" };
        }
      }
      const globs = readPackageJsonWorkspaces(root);
      return globs ? { globs, source: "package.json" } : undefined;
    }
    case "aube": {
      const aubeGlobs = readYamlWorkspaces(root, "aube-workspace.yaml");
      if (aubeGlobs) {
        return { globs: aubeGlobs, source: "aube-workspace.yaml" };
      }
      if (isPnpmFormat(manager.format)) {
        const pnpmGlobs = readYamlWorkspaces(root, "pnpm-workspace.yaml");
        if (pnpmGlobs) {
          return { globs: pnpmGlobs, source: "pnpm-workspace.yaml" };
        }
      }
      const globs = readPackageJsonWorkspaces(root);
      return globs ? { globs, source: "package.json" } : undefined;
    }
  }
}

function defaultExclusions(manager: ResolvedManager): Array<string> {
  switch (manager.family) {
    case "pnpm": {
      return ["**/node_modules/**", "**/bower_components/**"];
    }
    case "bun": {
      return ["**/node_modules", "**/.git"];
    }
    case "yarn": {
      return manager.format === "berry"
        ? ["**/node_modules", "**/.git", "**/.yarn"]
        : [];
    }
    case "npm":
    case "vlt":
    case "nub":
    case "aube": {
      return ["**/node_modules/**"];
    }
  }
}

function expandPackages(
  root: string,
  manager: ResolvedManager,
  configuredGlobs: Array<string>
): Array<RepoPackage> {
  if (configuredGlobs.length === 0) {
    return [];
  }
  const stripPrefix = (glob: string) =>
    glob.startsWith("./") ? glob.slice(2) : glob;
  const inclusions: Array<string> = [];
  const exclusions: Array<string> = [];
  for (const glob of configuredGlobs) {
    if (glob.startsWith("!")) {
      exclusions.push(stripPrefix(glob.slice(1)));
    } else {
      inclusions.push(stripPrefix(glob));
    }
  }
  exclusions.push(...defaultExclusions(manager));
  if (manager.family === "yarn" && manager.format === "yarn") {
    for (const inclusion of inclusions) {
      exclusions.push(`${inclusion}/node_modules/**`);
    }
  }
  if (inclusions.length === 0) {
    return [];
  }

  const manifestPaths = globSync(
    inclusions.map((glob) => `${glob}/package.json`),
    {
      cwd: root,
      onlyFiles: true,
      absolute: true,
      ignore: exclusions,
      followSymbolicLinks: true,
      suppressErrors: true
    }
  );

  const packages = manifestPaths.map((manifestPath) => {
    const directory = path.dirname(manifestPath);
    let name: string | undefined;
    try {
      const manifest = readPackageJsonObject(manifestPath);
      if (isRecord(manifest) && typeof manifest.name === "string") {
        name = manifest.name;
      }
    } catch {
      throw new Error(`failed to parse "package.json" at ${directory}`);
    }
    const relative = path.relative(root, directory).split(path.sep).join("/");
    return {
      name: name ?? path.basename(directory),
      path: relative
    };
  });
  packages.sort((left, right) => left.path.localeCompare(right.path));
  return packages;
}

function repoPackageManager(manager: ResolvedManager): RepoPackageManager {
  const result: RepoPackageManager = {
    name: manager.family,
    variant: manager.variant,
    lockfile: lockfileName(manager.format),
    registryCommand: registryCommand(manager.family, manager.format)
  };
  if (manager.declaredVersion !== undefined) {
    result.declaredVersion = manager.declaredVersion;
  }
  return result;
}

export function describeRepo(
  root: string,
  options: DescribeRepoOptions = {}
): RepoDescription {
  const fallback = options.fallback ?? "invalid-declaration";
  const repoRoot =
    options.findRoot === true ? findRepositoryRoot(root) : path.resolve(root);
  if (!fs.existsSync(repoRoot) || !fs.statSync(repoRoot).isDirectory()) {
    throw new Error(
      `Could not find directory at ${repoRoot}. Ensure the directory exists.`
    );
  }
  const packageJsonPath = path.join(repoRoot, "package.json");
  if (!fs.existsSync(packageJsonPath)) {
    throw new Error(`no "package.json" found at ${repoRoot}`);
  }
  try {
    readPackageJsonObject(packageJsonPath);
  } catch {
    throw new Error(`failed to parse "package.json" at ${repoRoot}`);
  }

  const manager = resolveManager(repoRoot, fallback);
  const configured = readConfiguredWorkspaces(repoRoot, manager);
  const globs = configured?.globs ?? [];
  const packages = expandPackages(repoRoot, manager, globs);
  return {
    root: repoRoot,
    packageManager: repoPackageManager(manager),
    globs,
    packages
  };
}
