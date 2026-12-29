import picocolors from "picocolors";
import { MANAGERS } from "./managers";
import type {
  Project,
  Options,
  RequestedPackageManagerDetails,
  AvailablePackageManagerDetails
} from "./types";
import { install } from "./install";
import type { Logger } from "./logger";
import { ConvertError } from "./errors";

export async function convertProject({
  project,
  convertTo,
  logger,
  options
}: {
  project: Project;
  convertTo: RequestedPackageManagerDetails;
  logger: Logger;
  options?: Options;
}) {
  logger.header(
    `Converting project from ${project.packageManager} to ${convertTo.name}.`
  );

  if (!options?.ignoreUnchangedPackageManager) {
    if (project.packageManager === convertTo.name) {
      throw new ConvertError("You are already using this package manager", {
        type: "package_manager-already_in_use"
      });
    }

    if (!convertTo.version) {
      throw new ConvertError(
        `${convertTo.name} is not installed, or could not be located`,
        {
          type: "package_manager-could_not_be_found"
        }
      );
    }
  }

  const to = convertTo as AvailablePackageManagerDetails;

  if (!options?.ignoreUnchangedPackageManager) {
    await MANAGERS[project.packageManager].remove({
      project,
      to,
      logger,
      options
    });
  }

  await MANAGERS[to.name].create({ project, to, logger, options });
  logger.mainStep("Installing dependencies");
  if (!options?.skipInstall) {
    await MANAGERS[to.name].convertLock({ project, to, logger, options });
    await install({ project, to, logger, options });
  } else {
    logger.subStep(picocolors.yellow("Skipping install"));
  }

  logger.mainStep(`Cleaning up ${project.packageManager} workspaces`);
  if (project.packageManager !== convertTo.name) {
    await MANAGERS[project.packageManager].clean({ project, logger, options });
  }
}
