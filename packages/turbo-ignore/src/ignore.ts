import { execFile } from "node:child_process";
import path from "node:path";
import { existsSync } from "node:fs";
import { describeRepo } from "@turbo/utils/describe-repo";
import type { DryRun } from "@turbo/types";
import { getComparison } from "./get-comparison";
import { getTask } from "./get-task";
import { getWorkspace } from "./get-workspace";
import { getTurboVersion } from "./get-turbo-version";
import { log, info, warn, error } from "./logger";
import { shouldWarn } from "./errors";
import type { TurboIgnoreArg, TurboIgnoreOptions } from "./types";
import { checkCommit } from "./check-commit";

function trackOptions(opts: TurboIgnoreOptions) {
  opts.telemetry?.trackOptionTask(opts.task);
  opts.telemetry?.trackOptionFallback(opts.fallback);
  opts.telemetry?.trackOptionDirectory(opts.directory);
  opts.telemetry?.trackOptionMaxBuffer(opts.maxBuffer);
}

function ignoreBuild() {
  log("⏭ Ignoring the change");
  return process.exit(0);
}

function continueBuild() {
  log("✓ Proceeding with deployment");
  return process.exit(1);
}

export function turboIgnore(
  workspaceArg: TurboIgnoreArg,
  opts: TurboIgnoreOptions
) {
  opts.telemetry?.trackCommandStatus({ command: "ignore", status: "start" });
  opts.telemetry?.trackArgumentWorkspace(workspaceArg !== undefined);
  trackOptions(opts);

  const inputs = {
    workspace: workspaceArg,
    ...opts
  };

  if (process.env.VERCEL === "1") {
    warn(
      `\u001B[33m"turbo-ignore" is deprecated. Use Vercel's built-in project skipping instead.\u001B[39m`
    );
    warn(
      `\u001B[33mLearn more: https://vercel.com/docs/monorepos#skipping-unaffected-projects\u001B[39m\n`
    );
  } else {
    warn(
      `\u001B[33m"turbo-ignore" is deprecated. Use "turbo query affected" instead.\u001B[39m`
    );
    warn(
      `\u001B[33mLearn more: https://turborepo.dev/docs/reference/query#migrating-from-turbo-ignore\u001B[39m\n`
    );
  }

  info(
    `Using Turborepo to determine if this project is affected by the commit...\n`
  );

  // set default directory
  if (opts.directory) {
    const directory = path.resolve(opts.directory);
    if (existsSync(directory)) {
      inputs.directory = directory;
    } else {
      warn(
        `Directory "${opts.directory}" does not exist, using current directory`
      );
      inputs.directory = process.cwd();
    }
  } else {
    inputs.directory = process.cwd();
  }

  // check for TURBO_FORCE and bail early if it's set
  if (process.env.TURBO_FORCE === "true") {
    info("`TURBO_FORCE` detected");
    return continueBuild();
  }

  // find the monorepo root
  let root: string | undefined;
  try {
    root = describeRepo(inputs.directory, {
      fallback: "detect-or-npm",
      findRoot: true
    }).root;
  } catch {
    root = undefined;
  }
  if (!root) {
    error("Monorepo root not found. turbo-ignore inferencing failed");
    return continueBuild();
  }

  // Find the workspace from the command-line args, or the package.json at the current directory
  const workspace = getWorkspace(inputs);
  if (!workspace) {
    return continueBuild();
  }

  // Find the version of turbo this project uses
  const turboVersion = getTurboVersion(inputs, root);

  // Identify which task to execute from the command-line args
  const task = getTask(inputs);

  // check the commit message
  const parsedCommit = checkCommit({ workspace });
  if (parsedCommit.result === "skip") {
    info(parsedCommit.reason);
    return ignoreBuild();
  }
  if (parsedCommit.result === "deploy") {
    info(parsedCommit.reason);
    return continueBuild();
  }
  if (parsedCommit.result === "conflict") {
    info(parsedCommit.reason);
  }

  // Get the start of the comparison (previous deployment when available, or previous commit by default)
  const comparison = getComparison({ workspace, fallback: inputs.fallback });
  if (!comparison) {
    // This is either the first deploy of the project, or the first deploy for the branch, either way - build it.
    return continueBuild();
  }

  // If we can't find a turbo version in package.json, don't specify a version
  const turbo = turboVersion ? `turbo@${turboVersion}` : "turbo";
  // Build and execute the command
  const filterArg = `${workspace}...[${comparison.ref}]`;
  const args = [
    "-y",
    turbo,
    "run",
    task,
    `--filter=${filterArg}`,
    "--dry=json"
  ];
  // For logging, format task with quotes if it contains special characters (like #)
  const displayTask = task.includes("#") ? `"${task}"` : task;
  const command = `npx -y ${turbo} run ${displayTask} --filter="${filterArg}" --dry=json`;
  info(`Analyzing results of \`${command}\``);

  const execOptions: { cwd: string; maxBuffer?: number } = {
    cwd: root
  };

  if (opts.maxBuffer) {
    execOptions.maxBuffer = opts.maxBuffer;
  }

  execFile("npx", args, execOptions, (err, stdout) => {
    if (err) {
      const { level, code, message } = shouldWarn({ err: err.message });
      if (level === "warn") {
        opts.telemetry?.trackCommandWarning(message);
        warn(message);
      } else {
        error(`${code}: ${err.message}`);
      }
      return continueBuild();
    }

    try {
      const parsed = JSON.parse(stdout) as DryRun | null;
      if (parsed === null) {
        error(`Failed to parse JSON output from \`${command}\`.`);
        return continueBuild();
      }
      const { packages } = parsed;
      if (!packages) {
        info(`Detected single package repo`);
        return continueBuild();
      }

      if (packages.length > 0) {
        if (packages.length === 1) {
          info(`This commit affects "${workspace}"`);
        } else {
          // subtract 1 because the first package is the workspace itself
          info(
            `This commit affects "${workspace}" and ${packages.length - 1} ${
              packages.length - 1 === 1 ? "dependency" : "dependencies"
            } (${packages.slice(1).join(", ")})`
          );
        }

        return continueBuild();
      }
      info(`This project and its dependencies are not affected`);
      return ignoreBuild();
    } catch (e) {
      error(`Failed to parse JSON output from \`${command}\`.`);
      error(e);
      return continueBuild();
    } finally {
      opts.telemetry?.trackCommandStatus({ command: "ignore", status: "end" });
    }
  });
}
