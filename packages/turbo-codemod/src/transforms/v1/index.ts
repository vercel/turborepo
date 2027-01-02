import type { Transformer } from "../../types";
import cleanGlobs from "./clean-globs";
import createTurboConfig from "./create-turbo-config";
import migrateEnvVarDependencies from "./migrate-env-var-dependencies";
import setDefaultOutputs from "./set-default-outputs";
import stabilizeEnvMode from "./stabilize-env-mode";
import transformEnvLiteralsToWildcards from "./transform-env-literals-to-wildcards";

export const V1_TRANSFORMS: Array<Transformer> = [
  cleanGlobs,
  createTurboConfig,
  migrateEnvVarDependencies,
  setDefaultOutputs,
  stabilizeEnvMode,
  transformEnvLiteralsToWildcards
];
