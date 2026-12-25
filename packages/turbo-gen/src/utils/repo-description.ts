import { parseRepoDescription } from "@turbo/utils/describe-repo";
import type { RepoDescription } from "@turbo/utils/types";
import {
  projectFromRepoDescription as buildProjectFromRepoDescription,
  type Project
} from "@turbo/workspaces";

export { parseRepoDescription };

export interface ProjectIdentity {
  name: string;
  description?: string;
}

export function projectFromRepoDescription(
  description: RepoDescription,
  identity: ProjectIdentity
): Project {
  return buildProjectFromRepoDescription(description, identity);
}

export function getProjectFromDescription(
  description: RepoDescription
): Project {
  return buildProjectFromRepoDescription(description);
}
