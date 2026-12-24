import path from "node:path";
import fs from "fs-extra";
import picocolors from "picocolors";
import * as logger from "@turbo/utils/logger";
import type { PackageJson, DependencyGroups } from "@turbo/utils/types";
import { gatherAddRequirements } from "../utils/gather-add-requirements";
import type { TurboGeneratorArguments } from "./types";

export async function generate({ project, opts }: TurboGeneratorArguments) {
  const { name, location, dependencies } = await gatherAddRequirements({
    project,
    opts
  });

  const packageJson: PackageJson = {
    name,
    version: "0.0.0",
    private: true,
    scripts: {
      dev: "echo 'Add dev script here'",
      build: "echo 'Add build script here'",
      test: "echo 'Add test script here'",
      lint: "echo 'Add lint script here'"
    }
  };

  // update dependencies
  for (const group of Object.keys(dependencies)) {
    const deps = dependencies[group as keyof DependencyGroups];
    if (deps && Object.keys(deps).length > 0) {
      packageJson[group as keyof DependencyGroups] = {
        ...packageJson[group as keyof DependencyGroups],
        ...deps
      };
    }
  }

  // write the directory
  fs.mkdirSync(location.absolute, { recursive: true });

  // create package.json
  fs.writeFileSync(
    path.join(location.absolute, "package.json"),
    JSON.stringify(packageJson, null, 2)
  );

  // create README
  fs.writeFileSync(path.join(location.absolute, "README.md"), `# \`${name}\``);

  logger.log();
  logger.log(
    `${picocolors.bold(
      logger.turboGradient(">>> Success!")
    )} Created ${name} at "${location.relative}"`
  );
}
