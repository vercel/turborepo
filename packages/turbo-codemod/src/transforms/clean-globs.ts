import type { SchemaV1 } from "@turbo/types";
import {
  getTurboConfigs,
  resolveTurboConfigPath
} from "@turbo/utils/get-turbo-configs";
import type { TransformerArgs, Transformer } from "../types";
import type { TransformerResults } from "../runner";
import { getTransformerHelpers } from "../utils/get-transformer-helpers";
import { loadTurboJson } from "../utils/load-turbo-json";
import { isPipelineKeyMissing } from "../utils/is-pipeline-key-missing";

// transformer details
const TRANSFORMER = "clean-globs";
const DESCRIPTION =
  "Automatically clean up invalid globs from your 'turbo.json' file";
const INTRODUCED_IN = "1.11.0";

export function transformer({
  root,
  options
}: TransformerArgs): TransformerResults {
  const { runner } = getTransformerHelpers({
    transformer: TRANSFORMER,
    rootPath: root,
    options
  });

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

  const turboJson: SchemaV1 = loadTurboJson(turboConfigPath);
  runner.modifyFile({
    filePath: turboConfigPath,
    after: migrateConfig(turboJson)
  });

  // find and migrate any workspace configs
  const workspaceConfigs = getTurboConfigs(root);
  for (const workspaceConfig of workspaceConfigs) {
    const { config, turboConfigPath: filePath } = workspaceConfig;
    if ("pipeline" in config) {
      runner.modifyFile({
        filePath,
        after: migrateConfig(config)
      });
    }
  }

  return runner.finish();
}

function migrateConfig(config: SchemaV1) {
  if (isPipelineKeyMissing(config)) {
    return config;
  }

  const mapGlob = (glob: string) => fixGlobPattern(glob);
  for (const [_, taskDef] of Object.entries(config.pipeline)) {
    taskDef.inputs = taskDef.inputs?.map(mapGlob);
    taskDef.outputs = taskDef.outputs?.map(mapGlob);
  }

  // globalDependencies is a glob list too, so the same invalid patterns can
  // appear at the root of the config.
  if (config.globalDependencies) {
    config.globalDependencies = config.globalDependencies.map(mapGlob);
  }

  return config;
}

export function fixGlobPattern(pattern: string): string {
  // A leading '!' negates the glob, it doesn't name a folder, so clean the
  // rest of the pattern and leave the negation where it is
  if (pattern.startsWith("!")) {
    return `!${fixGlobPattern(pattern.slice(1))}`;
  }

  let oldPattern = pattern;
  // For '../../app-store/**/**' and '**/**/result.json'
  // Collapse back-to-back doublestars '**/**' to a single doublestar '**'
  let newPattern = oldPattern.replace(/\*\*\/\*\*/g, "**");
  while (newPattern !== oldPattern) {
    oldPattern = newPattern;
    newPattern = oldPattern.replace(/\*\*\/\*\*/g, "**");
  }

  // For '**.ext' change to '**/*.ext'
  // 'ext' is a filename or extension and can contain almost any character except '*' and '/'
  // eslint-disable-next-line prefer-named-capture-group -- using positional replace
  newPattern = oldPattern.replace(/(\*\*)([^*/]+)/g, "$1/*$2");
  if (newPattern !== oldPattern) {
    oldPattern = newPattern;
  }

  // For 'prefix**' change to 'prefix*/**'
  // 'prefix' is a folder name and can contain almost any character except '*' and '/'
  // eslint-disable-next-line prefer-named-capture-group -- using positional replace
  newPattern = oldPattern.replace(/([^*/]+)(\*\*)/g, "$1*/$2");
  if (newPattern !== oldPattern) {
    oldPattern = newPattern;
  }

  return oldPattern;
}

const transformerMeta: Transformer = {
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  transformer
};

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
