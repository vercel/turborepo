#!/usr/bin/env node

import picocolors from "picocolors";
import { Command } from "commander";
import * as logger from "@turbo/utils/logger";
import { createNotifyUpdate } from "@turbo/utils/notify-update";
import cliPkg from "../package.json";
import { summary, convert } from "./commands";
import { ConvertError } from "./errors";

const notifyUpdate = createNotifyUpdate({ packageInfo: cliPkg });

const workspacesCli = new Command();

workspacesCli
  .name("@turbo/workspaces")
  .description("Tools for working with package manager workspaces")
  .version(cliPkg.version, "-v, --version", "output the current version");

// convert
workspacesCli
  .command("convert")
  .description("Convert project between workspace managers")
  .argument("[path]", "Project root")
  .argument("[package-manager]", "Package manager to convert to")
  .option(
    "--skip-install",
    "Do not run a package manager install after conversion",
    false
  )
  .option(
    "--ignore-unchanged-package-manager",
    "Prevent script failure if the package manager is unchanged",
    false
  )
  .option("--dry", "Dry run (no changes are made to files)", false)
  .option(
    "--force",
    "Bypass Git safety checks and forcibly run conversion",
    false
  )
  .action(convert);

// summary
workspacesCli
  .command("summary")
  .description("Display a summary of the specified project")
  .argument("[path]", "Project root")
  .action(summary);

workspacesCli
  .parseAsync()
  .then(() => notifyUpdate())
  .catch(async (error) => {
    logger.log();
    if (error instanceof ConvertError) {
      logger.log(picocolors.red(error.message));
    } else {
      logger.log(
        picocolors.red("Unexpected error. Please report it as a bug:")
      );
      logger.log(error);
    }
    logger.log();
    await notifyUpdate(1);
  });
