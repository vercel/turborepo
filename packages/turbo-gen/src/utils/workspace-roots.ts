import path from "node:path";
import type { Project } from "@turbo/workspaces";

export function getWorkspaceRoots({
  project
}: {
  project: Project;
}): Array<string> {
  const allWorkspaces = project.workspaceData.workspaces;
  const allWorkspacePaths = allWorkspaces.map((workspace) =>
    path.relative(project.paths.root, workspace.paths.root)
  );

  const workspaceRoots = new Set<string>();
  for (const glob of project.workspaceData.globs) {
    if (allWorkspacePaths.includes(glob)) {
      // do nothing
    } else if (glob.startsWith("!")) {
      // do nothing
    } else {
      const globParts = glob.split("/");
      const globRoot = globParts[0];
      workspaceRoots.add(globRoot);
    }
  }

  return Array.from(workspaceRoots);
}
