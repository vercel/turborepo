import * as logger from "@turbo/utils/logger";
import type { RepoDescription } from "@turbo/utils/types";
import { getProject } from "../../utils/get-project";
import { custom } from "../../generators";

export interface CustomGeneratorCLIOptions {
  config?: string;
  root?: string;
  args?: Array<string>;
}

/**
 * Runs a custom generator (optionally specified by "generator")
 */
export async function run(
  generator: string | undefined,
  opts: CustomGeneratorCLIOptions,
  repoDescription?: RepoDescription
) {
  const project = await getProject({ root: opts.root, repoDescription });

  logger.log();
  logger.info(`Modify "${project.name}" using custom generators`);
  logger.log();

  await custom({ generator, project, opts });
}
