import type { TurboJsonEdit } from "@turbo/utils/turbo-json";
import { defineTurboJsonTransform } from "../runner";

// transformer details
const TRANSFORMER = "migrate-dot-env";
const DESCRIPTION = 'Migrate the "dotEnv" entries to "inputs" in `turbo.json`';
const INTRODUCED_IN = "2.0.0-canary.0";

interface LegacyTaskConfig {
  dotEnv?: unknown;
  inputs?: unknown;
}

interface LegacyDotEnvConfig {
  globalDependencies?: unknown;
  globalDotEnv?: unknown;
  pipeline?: Record<string, LegacyTaskConfig>;
  tasks?: Record<string, LegacyTaskConfig>;
}

function dotEnvValues(
  value: unknown,
  path: string
): Array<unknown> | undefined {
  if (!value) {
    return undefined;
  }
  if (!Array.isArray(value)) {
    throw new TypeError(`${path} must be an array`);
  }
  return value;
}

function appendValues(
  edits: Array<TurboJsonEdit>,
  path: Array<string>,
  existing: unknown,
  values: Array<unknown>,
  seed: Array<unknown>
): void {
  if (existing === undefined || existing === null) {
    edits.push({ kind: "set", path, value: [...seed, ...values] });
    return;
  }
  if (!Array.isArray(existing)) {
    throw new TypeError(`${path.join(".")} must be an array`);
  }
  for (const [index, value] of values.entries()) {
    edits.push({
      kind: "set",
      path: [...path, existing.length + index],
      value
    });
  }
}

const transformerMeta = defineTurboJsonTransform<LegacyDotEnvConfig>({
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  info: "Moving entries in `dotEnv` key in task config to `inputs`",
  edits: ({ file }) => {
    const config = file.value;
    const edits: Array<TurboJsonEdit> = [];

    if (Object.hasOwn(config, "globalDotEnv")) {
      const globalDotEnv = dotEnvValues(config.globalDotEnv, "globalDotEnv");
      if (globalDotEnv) {
        appendValues(
          edits,
          ["globalDependencies"],
          config.globalDependencies,
          globalDotEnv,
          []
        );
      }
      edits.push({ kind: "delete", path: ["globalDotEnv"] });
    }

    const tasksKey = "pipeline" in config ? "pipeline" : "tasks";
    const tasks = config[tasksKey];
    if (tasks) {
      for (const [taskName, taskDef] of Object.entries(tasks)) {
        if (!Object.hasOwn(taskDef, "dotEnv")) {
          continue;
        }
        const dotEnv = dotEnvValues(
          taskDef.dotEnv,
          `${tasksKey}.${taskName}.dotEnv`
        );
        if (dotEnv) {
          appendValues(
            edits,
            [tasksKey, taskName, "inputs"],
            taskDef.inputs,
            dotEnv,
            ["$TURBO_DEFAULT$"]
          );
        }
        edits.push({
          kind: "delete",
          path: [tasksKey, taskName, "dotEnv"]
        });
      }
    }

    return edits;
  }
});

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
