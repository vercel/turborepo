import path from "node:path";
import fs from "fs-extra";
import type { PackageJson } from "@turbo/utils/types";
import { resolveTurboConfigPath } from "@turbo/utils/get-turbo-configs";
import type { Schema } from "@turbo/types";
import type { TransformerResults } from "../../runner";
import { getTransformerHelpers } from "../../utils/get-transformer-helpers";
import { loadTurboJson } from "../../utils/load-turbo-json";
import { assertWritablePath } from "../../utils/assert-writable-path";
import type { Transformer, TransformerArgs } from "../../types";

// transformer details
const TRANSFORMER = "create-turbo-config";
const DESCRIPTION =
  'Create the `turbo.json` file from an existing "turbo" key in `package.json`';
const INTRODUCED_IN = "1.1.0";

export function transformer({
  root,
  options
}: TransformerArgs): TransformerResults {
  const { log, runner } = getTransformerHelpers({
    transformer: TRANSFORMER,
    rootPath: root,
    options
  });

  log.info(`Migrating "package.json" "turbo" key to "turbo.json" file...`);
  const { configPath: existingConfigPath, error: resolveError } =
    resolveTurboConfigPath(root);
  if (resolveError) {
    return runner.abortTransform({ reason: resolveError });
  }
  // If no config exists yet, default to creating turbo.json
  const turboConfigPath = existingConfigPath ?? path.join(root, "turbo.json");
  const rootPackageJsonPath = path.join(root, "package.json");
  if (!fs.existsSync(rootPackageJsonPath)) {
    return runner.abortTransform({
      reason: `No package.json found at ${root}. Is the path correct?`
    });
  }

  // read files
  const rootPackageJson = fs.readJsonSync(rootPackageJsonPath) as PackageJson;
  let rootTurboJson: Schema | null = null;
  if (existingConfigPath) {
    try {
      rootTurboJson = loadTurboJson<Schema>(turboConfigPath);
    } catch (err) {
      // an existing config that cannot be read is not a missing config, and
      // replacing it would discard whatever it holds
      const message = err instanceof Error ? err.message : String(err);
      return runner.abortTransform({
        reason: `Could not read the config at ${turboConfigPath}: ${message}`
      });
    }
  }

  // modify files
  let transformedPackageJson = rootPackageJson;
  let transformedTurboConfig = rootTurboJson;
  if (!rootTurboJson && rootPackageJson.turbo) {
    if (!isTurboConfig(rootPackageJson.turbo)) {
      return runner.abortTransform({
        reason: `The "turbo" key in ${rootPackageJsonPath} is not a configuration object. Fix or remove it, then run this transform again.`
      });
    }
    if (!options.dryRun) {
      try {
        assertWritablePath(root, turboConfigPath);
        assertWritablePath(root, rootPackageJsonPath);
      } catch (err) {
        return runner.abortTransform({
          reason: err instanceof Error ? err.message : String(err)
        });
      }
    }
    const { turbo: turboConfig, ...remainingPkgJson } = rootPackageJson;
    transformedTurboConfig = turboConfig;
    transformedPackageJson = remainingPkgJson;
  }

  runner.modifyFile({
    filePath: turboConfigPath,
    after: transformedTurboConfig
  });
  runner.modifyFile({
    filePath: rootPackageJsonPath,
    after: transformedPackageJson
  });

  return runner.finish();
}

function isTurboConfig(value: unknown): value is Schema {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const transformerMeta: Transformer = {
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  transformer
};

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
