import picocolors from "picocolors";
import {
  convertFinish,
  convertStart,
  managersConvertLock
} from "@turbo/repository";
import { install } from "./install";
import { applyOperation, toNativeOptions, toNativeProject } from "./native";
import type { Logger } from "./logger";
import type { Project, Options, RequestedPackageManagerDetails } from "./types";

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

  const nativeProject = toNativeProject(project);
  const target = { name: convertTo.name, version: convertTo.version };
  const nativeOptions = toNativeOptions(options);

  await applyOperation(
    convertStart(nativeProject, target, nativeOptions),
    logger,
    project.paths.root
  );

  logger.mainStep("Installing dependencies");
  if (!options?.skipInstall) {
    await applyOperation(
      managersConvertLock(nativeProject, target, nativeOptions),
      logger,
      project.paths.root
    );
    await install({ project, to: convertTo, logger, options });
  } else {
    logger.subStep(picocolors.yellow("Skipping install"));
  }

  await applyOperation(
    convertFinish(nativeProject, target, nativeOptions),
    logger,
    project.paths.root
  );
}
