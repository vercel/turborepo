import type { ExecSyncOptions } from "node:child_process";
import type { Project } from "@turbo/workspaces";
import { exec } from "../utils";

export function shutdownDaemon({ project }: { project: Project }) {
  try {
    const execOpts: ExecSyncOptions = {
      cwd: project.paths.root,
      stdio: "ignore"
    };
    const turboBinaryPathFromGlobal = exec(`turbo bin`, execOpts);
    if (turboBinaryPathFromGlobal) {
      exec(`turbo daemon stop`, execOpts);
    } else {
      let command = `${project.packageManager} turbo daemon stop`;
      if (project.packageManager === "npm") {
        command = `npm exec -c 'turbo daemon stop'`;
      }
      if (project.packageManager === "vlt") {
        command = `vlt exec-local -- turbo daemon stop`;
      }

      exec(command, execOpts);
    }
  } catch (e) {
    // skip
  }
}
