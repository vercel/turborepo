import { resolveTurboConfigPath } from "@turbo/utils/get-turbo-configs";
import type { RootSchema } from "@turbo/types";
import type { Transformer, TransformerArgs } from "../types";
import { getTransformerHelpers } from "../utils/get-transformer-helpers";
import type { TransformerResults } from "../runner";
import { loadTurboJson } from "../utils/load-turbo-json";

// transformer details
const TRANSFORMER = "stabilize-ui";
const DESCRIPTION = 'Rename the "experimentalUI" key to "ui" in `turbo.json`';
const INTRODUCED_IN = "2.0.0-canary.0";

interface ExperimentalSchema extends RootSchema {
  experimentalUI?: boolean;
}

function migrateConfig(config: ExperimentalSchema): RootSchema {
  const ui = config.experimentalUI;
  delete config.experimentalUI;
  // If UI is enabled we can just remove the config now that it's enabled by default
  if (ui !== undefined && !ui) {
    config.ui = "stream";
  }
  return config;
}

export function transformer({
  root,
  options
}: TransformerArgs): TransformerResults {
  const { log, runner } = getTransformerHelpers({
    transformer: TRANSFORMER,
    rootPath: root,
    options
  });

  log.info(`Renaming \`experimentalUI\` key in turbo.json to \`ui\``);
  const { configPath: turboConfigPath, error: resolveError } =
    resolveTurboConfigPath(root);
  if (resolveError) {
    return runner.abortTransform({ reason: resolveError });
  }
  if (!turboConfigPath) {
    return runner.abortTransform({
      reason: `No turbo.json or turbo.jsonc found at ${root}. Is the path correct?`
    });
  }

  const turboJson: RootSchema = loadTurboJson(turboConfigPath);
  runner.modifyFile({
    filePath: turboConfigPath,
    after: migrateConfig(turboJson)
  });

  return runner.finish();
}

const transformerMeta: Transformer = {
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  transformer
};

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
