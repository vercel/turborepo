import type { Transformer } from "../types";
import addPackageManager from "../transforms/add-package-manager";
import addPackageNames from "../transforms/add-package-names";
import migrateDotEnv from "../transforms/migrate-dot-env";
import renameOutputMode from "../transforms/rename-output-mode";
import renamePipeline from "../transforms/rename-pipeline";
import stabilizeEnvMode from "../transforms/stabilize-env-mode";
import stabilizeUi from "../transforms/stabilize-ui";
import updateSchemaJsonUrl from "../transforms/update-schema-json-url";
import updateVersionedSchemaJson from "../transforms/update-versioned-schema-json";

export const TRANSFORMS: Array<Transformer> = [
  addPackageManager,
  addPackageNames,
  migrateDotEnv,
  renameOutputMode,
  renamePipeline,
  stabilizeEnvMode,
  stabilizeUi,
  updateSchemaJsonUrl,
  updateVersionedSchemaJson
];

export function loadV1Transforms(): Array<Transformer> {
  // eslint-disable-next-line @typescript-eslint/no-var-requires -- 1.x transforms load only for starting versions below 2.0.0
  const { V1_TRANSFORMS } = require("../transforms/v1") as {
    V1_TRANSFORMS: Array<Transformer>;
  };
  return V1_TRANSFORMS;
}

export function loadAllTransforms(): Array<Transformer> {
  const transforms = [...TRANSFORMS, ...loadV1Transforms()];
  return transforms.sort((a, b) => a.name.localeCompare(b.name));
}

export function findTransform(name: string): Transformer | undefined {
  const current = TRANSFORMS.find((transformer) => transformer.name === name);
  if (current) {
    return current;
  }
  return loadV1Transforms().find((transformer) => transformer.name === name);
}
