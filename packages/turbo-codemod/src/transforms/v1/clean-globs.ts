import type { TurboJsonEdit } from "@turbo/utils/turbo-json";
import { defineTurboJsonTransform } from "../../runner";

// transformer details
const TRANSFORMER = "clean-globs";
const DESCRIPTION =
  "Automatically clean up invalid globs from your 'turbo.json' file";
const INTRODUCED_IN = "1.11.0";

interface GlobTaskConfig {
  inputs?: unknown;
  outputs?: unknown;
}

interface GlobConfig {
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
    if (
      typeof config.pipeline !== "object" ||
      config.pipeline === null ||
      Array.isArray(config.pipeline)
    ) {
      return [];
    }

    const edits: Array<TurboJsonEdit> = [];
    for (const [taskName, taskDef] of Object.entries(config.pipeline)) {
      cleanGlobArray(edits, ["pipeline", taskName, "inputs"], taskDef.inputs);
      cleanGlobArray(edits, ["pipeline", taskName, "outputs"], taskDef.outputs);
    }
    return edits;
  }
});

export function fixGlobPattern(pattern: string): string {
  // A leading '!' negates the glob, it doesn't name a folder, so clean the
  // rest of the pattern and leave the negation where it is
  if (pattern.startsWith("!")) {
    return `!${fixGlobPattern(pattern.slice(1))}`;
  }

  let oldPattern = pattern;
  // For '../../app-store/**/**' and '**/**/result.json'
  // Collapse back-to-back doublestars '**/**' to a single doublestar '**'
  let newPattern = oldPattern.replace(/\*\*\/\*\*/g, "**");
  while (newPattern !== oldPattern) {
    oldPattern = newPattern;
    newPattern = oldPattern.replace(/\*\*\/\*\*/g, "**");
  }

  // For '**.ext' change to '**/*.ext'
  // 'ext' is a filename or extension and can contain almost any character except '*' and '/'
  // eslint-disable-next-line prefer-named-capture-group -- using positional replace
  newPattern = oldPattern.replace(/(\*\*)([^*/]+)/g, "$1/*$2");
  if (newPattern !== oldPattern) {
    oldPattern = newPattern;
  }

  // For 'prefix**' change to 'prefix*/**'
  // 'prefix' is a folder name and can contain almost any character except '*' and '/'
  // eslint-disable-next-line prefer-named-capture-group -- using positional replace
  newPattern = oldPattern.replace(/([^*/]+)(\*\*)/g, "$1*/$2");
  if (newPattern !== oldPattern) {
    oldPattern = newPattern;
  }

  return oldPattern;
}

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
