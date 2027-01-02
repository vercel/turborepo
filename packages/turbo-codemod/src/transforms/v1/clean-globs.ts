import type { TurboJsonEdit } from "@turbo/utils/turbo-json";
import { defineTurboJsonTransform } from "../../runner";

const TRANSFORMER = "clean-globs";
const DESCRIPTION =
  "Automatically clean up invalid globs from your 'turbo.json' file";
const INTRODUCED_IN = "1.11.0";

interface GlobTaskConfig {
  inputs?: unknown;
  outputs?: unknown;
}

interface GlobConfig {
  globalDependencies?: unknown;
  pipeline?: Record<string, GlobTaskConfig>;
}

function cleanGlobArray(
  edits: Array<TurboJsonEdit>,
  path: ReadonlyArray<string>,
  value: unknown
): void {
  if (!Array.isArray(value)) {
    return;
  }

  for (const [index, pattern] of value.entries()) {
    if (typeof pattern !== "string") {
      throw new TypeError(`${path.join(".")}[${index}] must be a string`);
    }

    const cleaned = fixGlobPattern(pattern);
    if (cleaned !== pattern) {
      edits.push({ kind: "set", path: [...path, index], value: cleaned });
    }
  }
}

const transformerMeta = defineTurboJsonTransform<GlobConfig>({
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  edits: ({ file }) => {
    const config = file.value;
    const edits: Array<TurboJsonEdit> = [];
    cleanGlobArray(edits, ["globalDependencies"], config.globalDependencies);

    if (
      typeof config.pipeline !== "object" ||
      config.pipeline === null ||
      Array.isArray(config.pipeline)
    ) {
      return edits;
    }

    for (const [taskName, taskDef] of Object.entries(config.pipeline)) {
      cleanGlobArray(edits, ["pipeline", taskName, "inputs"], taskDef.inputs);
      cleanGlobArray(edits, ["pipeline", taskName, "outputs"], taskDef.outputs);
    }
    return edits;
  }
});

export function fixGlobPattern(pattern: string): string {
  if (pattern.startsWith("!")) {
    return `!${fixGlobPattern(pattern.slice(1))}`;
  }

  let oldPattern = pattern;
  let newPattern = oldPattern.replace(/\*\*\/\*\*/g, "**");
  while (newPattern !== oldPattern) {
    oldPattern = newPattern;
    newPattern = oldPattern.replace(/\*\*\/\*\*/g, "**");
  }

  newPattern = oldPattern.replace(/(\*\*)([^*/]+)/g, "$1/*$2");
  if (newPattern !== oldPattern) {
    oldPattern = newPattern;
  }

  newPattern = oldPattern.replace(/([^*/]+)(\*\*)/g, "$1*/$2");
  if (newPattern !== oldPattern) {
    oldPattern = newPattern;
  }

  return oldPattern;
}

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
