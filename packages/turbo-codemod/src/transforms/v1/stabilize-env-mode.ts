import type { TurboJsonEdit } from "@turbo/utils/turbo-json";
import { defineTurboJsonTransform } from "../../runner";

// transformer details
const TRANSFORMER = "stabilize-env-mode";
const DESCRIPTION =
  "Rewrite experimentalPassThroughEnv and experimentalGlobalPassThroughEnv";
const INTRODUCED_IN = "1.10.0";

interface ExperimentalTaskConfig {
  experimentalPassThroughEnv?: unknown;
  passThroughEnv?: unknown;
}

interface ExperimentalConfig {
  experimentalGlobalPassThroughEnv?: unknown;
  globalPassThroughEnv?: unknown;
  pipeline?: Record<string, ExperimentalTaskConfig>;
}

function mergedEnvValues(
  oldConfig: unknown,
  newConfig: unknown
): Array<unknown> | undefined {
  if (!Array.isArray(oldConfig) && !Array.isArray(newConfig)) {
    return undefined;
  }

  const values: Array<unknown> = [];
  if (Array.isArray(oldConfig)) {
    values.push(...oldConfig);
  }
  if (Array.isArray(newConfig)) {
    values.push(...newConfig);
  }
  return [...new Set(values)].sort();
}

function arraysEqual(
  existing: unknown,
  expected: Array<unknown>
): existing is Array<unknown> {
  return (
    Array.isArray(existing) &&
    existing.length === expected.length &&
    existing.every((value, index) => value === expected[index])
  );
}

function migrateEnvKey(
  edits: Array<TurboJsonEdit>,
  config: Record<string, unknown>,
  basePath: ReadonlyArray<string>,
  legacyKey: string,
  canonicalKey: string
): void {
  const hasLegacy = Object.hasOwn(config, legacyKey);
  const hasCanonical = Object.hasOwn(config, canonicalKey);
  if (!hasLegacy && !hasCanonical) {
    return;
  }

  const output = mergedEnvValues(config[legacyKey], config[canonicalKey]);
  const legacyPath = [...basePath, legacyKey];
  const canonicalPath = [...basePath, canonicalKey];

  if (hasLegacy && !hasCanonical && output !== undefined) {
    edits.push({ kind: "rename", path: legacyPath, to: canonicalKey });
    if (!arraysEqual(config[legacyKey], output)) {
      edits.push({ kind: "set", path: canonicalPath, value: output });
    }
    return;
  }

  if (output !== undefined) {
    if (!arraysEqual(config[canonicalKey], output)) {
      edits.push({ kind: "set", path: canonicalPath, value: output });
    }
  } else if (hasCanonical) {
    edits.push({ kind: "delete", path: canonicalPath });
  }

  if (hasLegacy) {
    edits.push({ kind: "delete", path: legacyPath });
  }
}

const transformerMeta = defineTurboJsonTransform<ExperimentalConfig>({
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  info: "Rewriting `experimentalPassThroughEnv` and `experimentalGlobalPassThroughEnv`",
  edits: ({ file, isRoot }) => {
    const config = file.value;
    if (
      typeof config.pipeline !== "object" ||
      config.pipeline === null ||
      Array.isArray(config.pipeline)
    ) {
      return [];
    }

    const edits: Array<TurboJsonEdit> = [];
    if (isRoot) {
      migrateEnvKey(
        edits,
        config as Record<string, unknown>,
        [],
        "experimentalGlobalPassThroughEnv",
        "globalPassThroughEnv"
      );
    }

    for (const [taskName, taskDef] of Object.entries(config.pipeline)) {
      migrateEnvKey(
        edits,
        taskDef as Record<string, unknown>,
        ["pipeline", taskName],
        "experimentalPassThroughEnv",
        "passThroughEnv"
      );
    }

    return edits;
  }
});

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
