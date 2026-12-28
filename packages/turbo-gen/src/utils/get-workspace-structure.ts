import path from "node:path";
import type { Project, Workspace } from "@turbo/workspaces";
import { getWorkspaceRoots } from "./workspace-roots";

interface WorkspaceStructure {
  hasRootApps: boolean;
  hasRootPackages: boolean;
  workspacesByGroup: Record<string, Array<Workspace>>;
  nonAppWorkspaces: Array<Workspace>;
}

export function getGroupFromWorkspace({
  project,
  workspace
}: {
  project: Project;
  workspace: Workspace;
}) {
  return path
    .relative(project.paths.root, workspace.paths.root)
    .split(path.sep)[0];
}

export function getWorkspaceStructure({
  project
}: {
  project: Project;
}): WorkspaceStructure {
  const roots = getWorkspaceRoots({ project });
  const hasRootApps = roots.includes("apps");
  const hasRootPackages = roots.includes("packages");

  const workspacesByGroup: WorkspaceStructure["workspacesByGroup"] = {};
  const nonAppWorkspaces: WorkspaceStructure["nonAppWorkspaces"] = [];
  for (const w of project.workspaceData.workspaces) {
    const group = getGroupFromWorkspace({ project, workspace: w });
    if (group !== "apps") {
      nonAppWorkspaces.push(w);
    }

    if (!(group in workspacesByGroup)) {
      workspacesByGroup[group] = [];
    }
    workspacesByGroup[group].push(w);
  }

  return {
    hasRootApps,
    hasRootPackages,
    workspacesByGroup,
    nonAppWorkspaces
  };
}
