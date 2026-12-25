import type { TurboJsonEdit } from "@turbo/utils/turbo-json";
import { defineTurboJsonTransform } from "../../runner";

// transformer details
const TRANSFORMER = "set-default-outputs";
const DESCRIPTION =
  'Add the "outputs" key with defaults where it is missing in `turbo.json`';
const INTRODUCED_IN = "1.7.0";
const IDEMPOTENT = false;
const DEFAULT_OUTPUTS = ["dist/**", "build/**"];

interface OutputsTaskConfig {
  cache?: unknown;
  outputs?: unknown;
}

interface OutputsConfig {
  pipeline?: Record<string, OutputsTaskConfig>;
}

const transformerMeta = defineTurboJsonTransform<OutputsConfig>({
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  idempotent: IDEMPOTENT,
  info: "Adding default `outputs` key into tasks if it doesn't exist",
  edits: ({ file }) => {
    const config = file.value;
    if (
      typeof config.pipeline !== "object" ||
      config.pipeline === null ||
      Array.isArray(config.pipeline)
    ) {
      return [];
    }

    const edits: Array<TurboJsonEdit> = [];
    for (const [taskName, taskDef] of Object.entries(config.pipeline)) {
      if (taskDef.cache === false) {
        continue;
      }

      const outputsPath = ["pipeline", taskName, "outputs"];
      if (!taskDef.outputs) {
        edits.push({ kind: "set", path: outputsPath, value: DEFAULT_OUTPUTS });
      } else if (
        Array.isArray(taskDef.outputs) &&
        taskDef.outputs.length === 0
      ) {
        edits.push({ kind: "delete", path: outputsPath });
      }
    }
    return edits;
  }
});

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
