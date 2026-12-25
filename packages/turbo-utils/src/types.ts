import type { Schema } from "@turbo/types";

export type PackageManager =
  | "npm"
  | "yarn"
  | "pnpm"
  | "bun"
  | "vlt"
  | "nub"
  | "aube";

export type ExitCode = 0 | 1;

export type DependencyList = Record<string, string>;

export interface DependencyGroups {
  dependencies?: DependencyList;
  devDependencies?: DependencyList;
  peerDependencies?: DependencyList;
  optionalDependencies?: DependencyList;
}

export interface PackageJson extends DependencyGroups {
  name: string;
  version: string;
  description?: string;
  private?: boolean;
  packageManager?: string;
  // there can be more in here, but we only care about packages
  // (a single glob is something only vlt reads)
  workspaces?: string | Array<string> | { packages?: Array<string> };
  main?: string;
  module?: string;
  exports?: object;
  scripts?: Record<string, string>;
  turbo?: Schema;
}

export interface PNPMWorkspaceConfig {
  packages?: Array<string>;
}

export interface VltConfig {
  // a glob, a list of globs, or named groups of globs
  workspaces?: string | Array<string> | Record<string, string | Array<string>>;
}

export type {
  PackageManagerFamily,
  PackageManagerVariant,
  RegistryCommand,
  RepoDescription,
  RepoPackage,
  RepoPackageManager
} from "./generated/repo-description";
