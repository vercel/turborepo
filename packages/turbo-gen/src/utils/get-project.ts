import path from "node:path";
import { getTurboRoot } from "@turbo/utils/get-turbo-root";
import * as logger from "@turbo/utils/logger";
import type { RepoDescription } from "@turbo/utils/types";
import { type Project, getWorkspaceDetails } from "@turbo/workspaces";
import { getProjectFromDescription } from "./repo-description";

interface GetProjectArguments {
  root?: string;
  repoDescription?: RepoDescription;
}

function rootMatchesDescription(
  root: string | undefined,
  describedRoot: string
): boolean {
  return !root || path.resolve(root) === path.resolve(describedRoot);
}

export async function getProject({
  root,
  repoDescription
}: GetProjectArguments): Promise<Project> {
  if (repoDescription && rootMatchesDescription(root, repoDescription.root)) {
    return getProjectFromDescription(repoDescription);
  }

  const directory = root || process.cwd();
  const repoRoot = getTurboRoot(directory);

  if (!repoRoot) {
    logger.error("Unable to infer repository root - override with --root");
  } else {
    try {
      return getWorkspaceDetails({ root: repoRoot });
    } catch (err) {
      logger.error(
        `Unable to determine workspace details. Make sure "${directory}" is the root, or add "packageManager" to "package.json" or ensure a lockfile is present.`
      );
    }
  }

  process.exit(1);
}
