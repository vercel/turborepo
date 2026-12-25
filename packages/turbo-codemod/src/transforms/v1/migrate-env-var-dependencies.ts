import type { TurboJsonEdit } from "@turbo/utils/turbo-json";
import { defineTurboJsonTransform } from "../../runner";

// transformer details
const TRANSFORMER = "migrate-env-var-dependencies";
const DESCRIPTION =
  'Migrate environment variable dependencies from "dependsOn" to "env" in `turbo.json`';
const INTRODUCED_IN = "1.5.0";

interface LegacyConfig {
  extends?: unknown;
  globalDependencies?: unknown;
  globalEnv?: unknown;
  pipeline?: unknown;
}

interface DependencyFieldNames {
  readonly envKey: "env" | "globalEnv";
  readonly depsKey: "dependsOn" | "globalDependencies";
  readonly basePath: ReadonlyArray<string>;
  readonly removeEmptyDepsKey: boolean;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function readEnvValues(
  value: unknown,
  path: string
): Array<unknown> | undefined {
  if (value === undefined || value === null) {
    return undefined;
  }
  if (!Array.isArray(value)) {
    throw new TypeError(`${path} must be an array`);
  }
  return value;
}

function readDependencyValues(
  value: unknown,
  path: string
): Array<string> | undefined {
  if (value === undefined || value === null) {
    return undefined;
  }
  if (!Array.isArray(value)) {
    throw new TypeError(`${path} must be an array`);
  }
  return value.map((dep, index) => {
    if (typeof dep !== "string") {
      throw new TypeError(`${path}[${index}] must be a string`);
    }
    return dep;
  });
}

function migrateDependencyFields(
  edits: Array<TurboJsonEdit>,
  target: Record<string, unknown>,
  { envKey, depsKey, basePath, removeEmptyDepsKey }: DependencyFieldNames
): void {
  const depsPath = [...basePath, depsKey];
  const envPath = [...basePath, envKey];
  const deps = readDependencyValues(target[depsKey], depsPath.join("."));
  if (deps === undefined) {
    return;
  }

  const remainingDeps: Array<string> = [];
  const envDepIndices: Array<number> = [];
  const envDepNames: Array<string> = [];
  for (const [index, dep] of deps.entries()) {
    if (dep.startsWith("$")) {
      envDepIndices.push(index);
      envDepNames.push(dep.slice(1));
    } else {
      remainingDeps.push(dep);
    }
  }

  if (envDepIndices.length === 0) {
    return;
  }

  const existingEnv = readEnvValues(target[envKey], envPath.join("."));
  const knownEnv = new Set<unknown>(existingEnv);
  const envToAppend: Array<string> = [];
  for (const name of envDepNames) {
    if (!knownEnv.has(name)) {
      knownEnv.add(name);
      envToAppend.push(name);
    }
  }

  if (removeEmptyDepsKey && remainingDeps.length === 0) {
    edits.push({ kind: "delete", path: depsPath });
  } else {
    for (let i = envDepIndices.length - 1; i >= 0; i -= 1) {
      edits.push({ kind: "delete", path: [...depsPath, envDepIndices[i]] });
    }
  }

  if (envToAppend.length > 0) {
    if (existingEnv === undefined) {
      edits.push({ kind: "set", path: envPath, value: envToAppend });
    } else {
      for (const [offset, name] of envToAppend.entries()) {
        edits.push({
          kind: "set",
          path: [...envPath, existingEnv.length + offset],
          value: name
        });
      }
    }
  }
}

const transformerMeta = defineTurboJsonTransform<LegacyConfig>({
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  info: 'Migrating environment variable dependencies from "globalDependencies" and "dependsOn" to "env" in "turbo.json"...',
  edits: ({ file }) => {
    const config = file.value;
    if (!isRecord(config.pipeline)) {
      return [];
    }

    const edits: Array<TurboJsonEdit> = [];
    if (!("extends" in config)) {
      migrateDependencyFields(
        edits,
        config as unknown as Record<string, unknown>,
        {
          envKey: "globalEnv",
          depsKey: "globalDependencies",
          basePath: [],
          removeEmptyDepsKey: true
        }
      );
    }

    for (const [taskName, taskDef] of Object.entries(config.pipeline)) {
      if (!isRecord(taskDef)) {
        continue;
      }
      migrateDependencyFields(edits, taskDef, {
        envKey: "env",
        depsKey: "dependsOn",
        basePath: ["pipeline", taskName],
        removeEmptyDepsKey: false
      });
    }

    return edits;
  }
});

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
