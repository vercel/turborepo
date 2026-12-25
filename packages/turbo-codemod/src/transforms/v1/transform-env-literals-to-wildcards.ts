import type { EnvWildcard } from "@turbo/types";
import type { TurboJsonEdit } from "@turbo/utils/turbo-json";
import { defineTurboJsonTransform } from "../../runner";

// transformer details
const TRANSFORMER = "transform-env-literals-to-wildcards";
const DESCRIPTION = "Rewrite env fields to distinguish wildcards from literals";
const INTRODUCED_IN = "1.10.0";

interface EnvTaskConfig {
  env?: unknown;
  passThroughEnv?: unknown;
}

interface EnvConfig {
  globalEnv?: unknown;
  globalPassThroughEnv?: unknown;
  pipeline?: Record<string, EnvTaskConfig>;
}

/**
 * Whether a value already uses the escapes this codemod writes. Re-running the
 * codemod must not turn `\*` into an escaped backslash followed by a wildcard.
 */
function isEncodedEnvVarName(value: string): boolean {
  let index = value.startsWith("\\!") ? 2 : 0;
  while (index < value.length) {
    const char = value[index];
    if (char === "*") {
      return false;
    }
    if (char === "!") {
      if (index === 0) {
        return false;
      }
      index += 1;
      continue;
    }
    if (char === "\\") {
      const next = value[index + 1];
      if (next !== "\\" && next !== "*") {
        return false;
      }
      index += 2;
      continue;
    }
    index += 1;
  }
  return true;
}

// Rewriting of environment variable names.
function transformEnvVarName(envVarName: string): EnvWildcard {
  if (isEncodedEnvVarName(envVarName)) {
    return envVarName;
  }

  let output = envVarName;

  // Escape existing backslashes
  output = output.replace(/\\/g, "\\\\");

  // Transform leading !
  if (envVarName.startsWith("!")) {
    output = `\\${output}`;
  }

  // Transform literal asterisks
  output = output.replace(/\*/g, "\\*");

  return output;
}

function migrateEnvArray(
  edits: Array<TurboJsonEdit>,
  path: ReadonlyArray<string>,
  value: unknown
): void {
  if (!Array.isArray(value)) {
    return;
  }

  for (const [index, envVarName] of value.entries()) {
    if (typeof envVarName !== "string") {
      throw new TypeError(`${path.join(".")}[${index}] must be a string`);
    }

    const transformed = transformEnvVarName(envVarName);
    if (transformed !== envVarName) {
      edits.push({
        kind: "set",
        path: [...path, index],
        value: transformed
      });
    }
  }
}

const transformerMeta = defineTurboJsonTransform<EnvConfig>({
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  info: "Rewriting env vars to support wildcards",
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
      migrateEnvArray(edits, ["globalEnv"], config.globalEnv);
      migrateEnvArray(
        edits,
        ["globalPassThroughEnv"],
        config.globalPassThroughEnv
      );
    }

    for (const [taskName, taskDef] of Object.entries(config.pipeline)) {
      migrateEnvArray(edits, ["pipeline", taskName, "env"], taskDef.env);
      migrateEnvArray(
        edits,
        ["pipeline", taskName, "passThroughEnv"],
        taskDef.passThroughEnv
      );
    }

    return edits;
  }
});

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
