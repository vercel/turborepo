import { describeWorkspaceProject } from "@turbo/repository";
import { projectFromOutcome } from "./native";
import type { Project } from "./types";

export async function getWorkspaceDetails({
  root
}: {
  root: string;
}): Promise<Project> {
  return projectFromOutcome(describeWorkspaceProject(root));
}
