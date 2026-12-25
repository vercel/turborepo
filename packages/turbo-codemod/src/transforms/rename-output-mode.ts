import type { Schema, SchemaV1 } from "@turbo/types";
import type { TurboJsonEdit } from "@turbo/utils/turbo-json";
import { defineTurboJsonTransform } from "../runner";

// transformer details
const TRANSFORMER = "rename-output-mode";
const DESCRIPTION =
  'Rename the "outputMode" key to "outputLogs" in `turbo.json`';
const INTRODUCED_IN = "2.0.0-canary.0";

type LegacyOutputModeConfig = SchemaV1 | Schema;

const transformerMeta = defineTurboJsonTransform<LegacyOutputModeConfig>({
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  info: "Renaming `outputMode` key in task config to `outputLogs`",
  edits: ({ file }) => {
    if (!("pipeline" in file.value)) {
      return [];
    }

    const tasks = Object.entries(file.value.pipeline);
    if (
      tasks.some(
        ([, taskDef]) =>
          Object.hasOwn(taskDef, "outputMode") &&
          Object.hasOwn(taskDef, "outputLogs")
      )
    ) {
      return [];
    }

    const edits: Array<TurboJsonEdit> = [];
    for (const [taskName, taskDef] of tasks) {
      if (Object.hasOwn(taskDef, "outputMode")) {
        edits.push({
          kind: "rename",
          path: ["pipeline", taskName, "outputMode"],
          to: "outputLogs"
        });
      }
    }
    return edits;
  }
});

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
