import path from "node:path";
import { describeRepo } from "@turbo/utils/describe-repo";
import * as logger from "@turbo/utils/logger";
import type { RepoDescription } from "@turbo/utils/types";
import { type Project, projectFromRepoDescription } from "@turbo/workspaces";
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
  try {
    const description = describeRepo(directory, {
      fallback: "invalid-declaration",
      findRoot: true
    });
    return projectFromRepoDescription(description);
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    if (message.startsWith("Failed to find repository root")) {
      logger.error("Unable to infer repository root - override with --root");
    } else {
      logger.error(
        `Unable to determine workspace details. Make sure "${directory}" is the root, or add "packageManager" to "package.json" or ensure a lockfile is present.`
      );
    }
  }

  process.exit(1);
}
