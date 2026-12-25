import { ConvertError } from "./errors";
import { MANAGERS } from "./managers";
import { directoryInfo, getWorkspacePackageManager } from "./utils";
import type { Project } from "./types";

export async function getWorkspaceDetails({
  root
}: {
  root: string;
}): Promise<Project> {
  const { exists, absolute: workspaceRoot } = directoryInfo({
    directory: root
  });
  if (!exists) {
    throw new ConvertError(
      `Could not find directory at ${workspaceRoot}. Ensure the directory exists.`,
      {
        type: "invalid_directory"
      }
    );
  }

  // A declaration in package.json settles the manager on its own. Without
  // this, a lockfile left behind by another package manager would win simply
  // because its handler runs first.
  const declared = getWorkspacePackageManager({ workspaceRoot });
  if (declared) {
    return MANAGERS[declared].read({ workspaceRoot });
  }

  for (const { detect, read } of Object.values(MANAGERS)) {
    // eslint-disable-next-line no-await-in-loop -- we want to run serially and bail on the first success
    if (await detect({ workspaceRoot })) {
      return read({ workspaceRoot });
    }
  }

  throw new ConvertError(
    "Could not determine package manager. Add `devEngines.packageManager` or legacy `packageManager` to `package.json`, or ensure a lockfile is present.",
    {
      type: "package_manager-unable_to_detect"
    }
  );
}
