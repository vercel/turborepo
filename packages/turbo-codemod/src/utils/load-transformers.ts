import type { Transformer } from "../types";
import addPackageManager from "../transforms/add-package-manager";
import addPackageNames from "../transforms/add-package-names";
import cleanGlobs from "../transforms/clean-globs";
import createTurboConfig from "../transforms/create-turbo-config";
import migrateDotEnv from "../transforms/migrate-dot-env";
import migrateEnvVarDependencies from "../transforms/migrate-env-var-dependencies";
import renameOutputMode from "../transforms/rename-output-mode";
import renamePipeline from "../transforms/rename-pipeline";
import setDefaultOutputs from "../transforms/set-default-outputs";
import stabilizeEnvMode from "../transforms/stabilize-env-mode";
import stabilizeUi from "../transforms/stabilize-ui";
import transformEnvLiteralsToWildcards from "../transforms/transform-env-literals-to-wildcards";
import updateSchemaJsonUrl from "../transforms/update-schema-json-url";
import updateVersionedSchemaJson from "../transforms/update-versioned-schema-json";

export const TRANSFORMS: Array<Transformer> = [
  addPackageManager,
  addPackageNames,
  cleanGlobs,
  createTurboConfig,
  migrateDotEnv,
  migrateEnvVarDependencies,
  renameOutputMode,
  renamePipeline,
  setDefaultOutputs,
  stabilizeEnvMode,
  stabilizeUi,
  transformEnvLiteralsToWildcards,
  updateSchemaJsonUrl,
  updateVersionedSchemaJson
];
