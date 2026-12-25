import type { TurboJsonEdit } from "@turbo/utils/turbo-json";
import { defineTurboJsonTransform } from "../runner";

// transformer details
const TRANSFORMER = "stabilize-ui";
const DESCRIPTION = 'Rename the "experimentalUI" key to "ui" in `turbo.json`';
const INTRODUCED_IN = "2.0.0-canary.0";

interface ExperimentalSchema {
  experimentalUI?: unknown;
  ui?: unknown;
}

const transformerMeta = defineTurboJsonTransform<ExperimentalSchema>({
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  scope: "root-only",
  info: "Renaming `experimentalUI` key in turbo.json to `ui`",
  edits: ({ file }) => {
    const config = file.value;
    if (!Object.hasOwn(config, "experimentalUI")) {
      return [];
    }

    const edits: Array<TurboJsonEdit> = [];

    if (config.experimentalUI) {
      edits.push({ kind: "delete", path: ["experimentalUI"] });
      return edits;
    }

    if (Object.hasOwn(config, "ui")) {
      if (config.ui !== "stream") {
        edits.push({ kind: "set", path: ["ui"], value: "stream" });
      }
      edits.push({ kind: "delete", path: ["experimentalUI"] });
      return edits;
    }

    edits.push({ kind: "rename", path: ["experimentalUI"], to: "ui" });
    edits.push({ kind: "set", path: ["ui"], value: "stream" });
    return edits;
  }
});

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
