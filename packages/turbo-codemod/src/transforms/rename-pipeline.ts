import type { Schema, SchemaV1 } from "@turbo/types";
import { defineTurboJsonTransform } from "../runner";

// transformer details
const TRANSFORMER = "rename-pipeline";
const DESCRIPTION = 'Rename the "pipeline" key to "tasks" in `turbo.json`';
const INTRODUCED_IN = "2.0.0-canary.0";

type LegacyPipelineConfig = SchemaV1 | Schema;

const transformerMeta = defineTurboJsonTransform<LegacyPipelineConfig>({
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  info: "Renaming `pipeline` key in turbo.json to `tasks`",
  edits: ({ file }) => {
    if ("tasks" in file.value || !("pipeline" in file.value)) {
      return [];
    }

    return [{ kind: "rename", path: ["pipeline"], to: "tasks" }];
  }
});

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
