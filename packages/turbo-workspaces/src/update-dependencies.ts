import path from "node:path";
import fs from "fs-extra";
import picocolors from "picocolors";
import semver from "semver";
import type {
  PackageManager,
  Project,
  Workspace,
  AvailablePackageManagerDetails,
  Options
} from "./types";
import type { Logger } from "./logger";
import { getPackageJson } from "./utils";

type DependencyList = Record<string, string>;

interface DependencyGroups {
  dependencies?: DependencyList;
  devDependencies?: DependencyList;
  peerDependencies?: DependencyList;
  optionalDependencies?: DependencyList;
}

const WORKSPACE_PROTOCOL = "workspace:";

// package managers that need no changes to each other's workspace dependencies,
// other than removing `workspace:` for the ones that can't read it
const INTERCHANGEABLE_MANAGERS: Array<PackageManager> = ["yarn", "npm", "bun"];

/**
 * bun and yarn 2+ read `workspace:`, unlike npm and yarn 1, so it stays in place
 * for them. Removing it would let them look in the registry when the local
 * workspace doesn't match the range, e.g. `^1.0.0` and a local 2.0.0, or in yarn
 * `*` and a local prerelease.
 */
function readsWorkspaceProtocol(to: AvailablePackageManagerDetails): boolean {
  if (to.name === "yarn") {
    const version = semver.coerce(to.version);
    return version !== null && version.major >= 2;
  }
  return to.name === "bun";
}

/**
 * Convert a `workspace:` range to one that every package manager can read.
 *
 * `workspace:^` and `workspace:~` take their version from the workspace they
 * point at, so removing the protocol alone would leave a bare `^` or `~`, which
 * is not a valid range.
 */
function removeWorkspaceProtocol({
  range,
  workspace
}: {
  range: string;
  workspace: Workspace;
}): string {
  if (!range.startsWith(WORKSPACE_PROTOCOL)) {
    return range;
  }

  const version = range.slice(WORKSPACE_PROTOCOL.length);
  if (version !== "^" && version !== "~") {
    return version;
  }

  const workspaceVersion = semver.valid(
    getPackageJson({ workspaceRoot: workspace.paths.root }).version
  );
  return workspaceVersion ? `${version}${workspaceVersion}` : "*";
}

function updateDependencyList({
  dependencyList,
  project,
  to
}: {
  dependencyList: DependencyList;
  project: Project;
  to: AvailablePackageManagerDetails;
}): { dependencyList: DependencyList; updated: Array<string> } {
  const updated: Array<string> = [];
  for (const workspace of project.workspaceData.workspaces) {
    const { name } = workspace;
    const range = dependencyList[name];
    if (range) {
      let updatedRange: string;
      if (to.name === "pnpm" || to.name === "vlt") {
        updatedRange = range.startsWith(WORKSPACE_PROTOCOL)
          ? range
          : `${WORKSPACE_PROTOCOL}${range}`;
      } else if (readsWorkspaceProtocol(to)) {
        updatedRange = range;
      } else {
        updatedRange = removeWorkspaceProtocol({ range, workspace });
      }

      if (updatedRange !== range) {
        dependencyList[name] = updatedRange;
        updated.push(name);
      }
    }
  }

  return { dependencyList, updated };
}

/**
 * Convert workspace dependencies to the format that `to` requires.
 * pnpm requires `workspace:*`, vlt rewrites `*` to `workspace:*` on install, and all the rest support `*`.
 * npm and yarn 1 can't read `workspace:`, so it is removed for them and kept for bun and yarn 2+.
 */
export function updateDependencies({
  project,
  workspace,
  to,
  logger,
  options
}: {
  workspace: Workspace;
  project: Project;
  to: AvailablePackageManagerDetails;
  logger: Logger;
  options?: Options;
}): void {
  // moving between yarn / npm / bun only requires removing `workspace:` for the
  // ones that can't read it
  if (
    INTERCHANGEABLE_MANAGERS.includes(to.name) &&
    INTERCHANGEABLE_MANAGERS.includes(project.packageManager) &&
    (readsWorkspaceProtocol(to) || to.name === project.packageManager)
  ) {
    return;
  }

  // update all dependencies
  const workspacePackageJson = getPackageJson({
    workspaceRoot: workspace.paths.root
  });

  // collect stats as we go for consolidated output at the end
  const stats: Record<keyof DependencyGroups, Array<string>> = {
    dependencies: [],
    devDependencies: [],
    peerDependencies: [],
    optionalDependencies: []
  };

  const allDependencyKeys: Array<keyof DependencyGroups> = [
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies"
  ];

  for (const depKey of allDependencyKeys) {
    const depList = workspacePackageJson[depKey];
    if (depList) {
      const { updated, dependencyList } = updateDependencyList({
        dependencyList: depList,
        project,
        to
      });

      workspacePackageJson[depKey] = dependencyList;
      stats[depKey] = updated;
    }
  }

  const toLog = (key: keyof DependencyGroups) => {
    const total = stats[key].length;
    if (total > 0) {
      return `${picocolors.green(total.toString())} ${key}`;
    }
    return undefined;
  };

  const allChanges = allDependencyKeys
    .map(toLog)
    .filter(Boolean) as Array<string>;
  const workspaceLocation = `./${path.relative(
    project.paths.root,
    workspace.paths.packageJson
  )}`;
  if (allChanges.length >= 1) {
    let logLine = "updating";
    for (const [idx, stat] of allChanges.entries()) {
      if (allChanges.length === 1) {
        logLine += ` ${stat} in ${workspaceLocation}`;
      } else if (idx === allChanges.length - 1) {
        logLine += `and ${stat} in ${workspaceLocation}`;
      } else {
        logLine += ` ${stat}, `;
      }
    }

    logger.workspaceStep(logLine);
  } else {
    logger.workspaceStep(
      `no workspace dependencies to update in ${workspaceLocation}`
    );
  }

  if (!options?.dry && allChanges.length > 0) {
    fs.writeJSONSync(workspace.paths.packageJson, workspacePackageJson, {
      spaces: 2
    });
  }
}
