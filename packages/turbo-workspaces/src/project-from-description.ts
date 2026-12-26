import { projectFromRepoDescription as nativeProjectFromRepoDescription } from "@turbo/repository";
import type { RepoDescription } from "@turbo/utils/types";
import { projectFromOutcome } from "./native";
import type { Project } from "./types";

export interface ProjectIdentity {
  name: string;
  description?: string;
}

export function projectFromRepoDescription(
  description: RepoDescription,
  identity?: ProjectIdentity
): Project {
  return projectFromOutcome(
    nativeProjectFromRepoDescription(
      description.root,
      description.packageManager.name,
      description.packageManager.lockfile,
      description.globs,
      description.packages,
      identity
    )
  );
}

export function getProjectFromDescription(
  description: RepoDescription
): Project {
  return projectFromRepoDescription(description);
}
