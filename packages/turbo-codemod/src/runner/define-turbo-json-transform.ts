import path from "node:path";
import type { Schema } from "@turbo/types";
import {
  readTurboJson,
  type TurboJson,
  type TurboJsonEdit
} from "@turbo/utils/turbo-json";
import { editTurboJson } from "@turbo/utils/turbo-json-edit";
import {
  getTurboConfigs,
  getWorkspaceConfigs,
  resolveTurboConfigPath
} from "@turbo/utils/get-turbo-configs";
import { readRegularFile } from "@turbo/utils/regular-file";
import type {
  Transformer,
  TransformerArgs,
  TransformerOptions
} from "../types";
import { getTransformerHelpers } from "../utils/get-transformer-helpers";
import type { TransformerResults } from "./types";

const LEGACY_PACKAGE_JSON_TURBO_KEY_REASON =
  '"turbo" key detected in package.json. Run `npx @turbo/codemod transform create-turbo-config` first';

export type TurboJsonTransformScope = "all" | "root-only";

export interface TurboJsonTransformTarget<T = Schema> {
  readonly file: TurboJson<T>;
  readonly filePath: string;
  readonly isRoot: boolean;
  readonly options: TransformerOptions;
}

export interface TurboJsonTransformDefinition<T = Schema> {
  readonly name: string;
  readonly description: string;
  readonly introducedIn: string;
  readonly idempotent?: boolean;
  readonly info?: string;
  readonly scope?: TurboJsonTransformScope;
  readonly skip?: (args: TransformerArgs) => string | undefined;
  readonly edits: (
    target: TurboJsonTransformTarget<T>
  ) => ReadonlyArray<TurboJsonEdit>;
}

export interface TurboJsonTransform extends Transformer {
  readonly transformer: (args: TransformerArgs) => TransformerResults;
}

function formatError(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function hasLegacyTurboPackageJsonKey(root: string): boolean {
  try {
    const raw = readRegularFile(path.join(root, "package.json")).toString(
      "utf8"
    );
    const parsed: unknown = JSON.parse(raw);
    return (
      typeof parsed === "object" &&
      parsed !== null &&
      !Array.isArray(parsed) &&
      Object.hasOwn(parsed, "turbo")
    );
  } catch {
    return false;
  }
}

function hasExtendsKey(value: unknown): boolean {
  return (
    typeof value === "object" &&
    value !== null &&
    !Array.isArray(value) &&
    Object.hasOwn(value, "extends")
  );
}

function isInsideRoot(resolvedRoot: string, filePath: string): boolean {
  const relativePath = path.relative(resolvedRoot, path.resolve(filePath));
  return (
    relativePath !== "" &&
    relativePath !== ".." &&
    !relativePath.startsWith(`..${path.sep}`) &&
    !path.isAbsolute(relativePath)
  );
}

function compareRelativePaths(
  resolvedRoot: string,
  a: string,
  b: string
): number {
  const relA = path.relative(resolvedRoot, a).split(path.sep).join("/");
  const relB = path.relative(resolvedRoot, b).split(path.sep).join("/");
  return relA < relB ? -1 : relA > relB ? 1 : 0;
}

export function defineTurboJsonTransform<T = Schema>(
  definition: TurboJsonTransformDefinition<T>
): TurboJsonTransform {
  function transformer({ root, options }: TransformerArgs): TransformerResults {
    const { log, runner } = getTransformerHelpers({
      transformer: definition.name,
      rootPath: root,
      options
    });

    if (definition.skip) {
      const skipReason = definition.skip({ root, options });
      if (skipReason !== undefined) {
        if (skipReason.length > 0) {
          log.info(skipReason);
        }
        return runner.finish();
      }
    }

    if (hasLegacyTurboPackageJsonKey(root)) {
      return runner.abortTransform({
        reason: LEGACY_PACKAGE_JSON_TURBO_KEY_REASON
      });
    }

    if (definition.info !== undefined) {
      log.info(definition.info);
    }

    const { configPath: rootConfigPath, error: resolveError } =
      resolveTurboConfigPath(root);
    if (resolveError) {
      return runner.abortTransform({ reason: resolveError });
    }
    if (!rootConfigPath) {
      return runner.abortTransform({
        reason: `No turbo.json or turbo.jsonc found at ${root}. Is the path correct?`
      });
    }

    let rootFile: TurboJson<T>;
    try {
      rootFile = readTurboJson<T>(rootConfigPath);
    } catch (err) {
      return runner.abortTransform({
        reason: `Could not read ${path.relative(root, rootConfigPath)}: ${formatError(err)}`
      });
    }

    const targets: Array<TurboJsonTransformTarget<T>> = [
      {
        file: rootFile,
        filePath: rootConfigPath,
        isRoot: true,
        options
      }
    ];

    if (
      (definition.scope ?? "all") === "all" &&
      !hasExtendsKey(rootFile.value)
    ) {
      const resolvedRoot = path.resolve(root);
      let workspaceConfigs: ReturnType<typeof getTurboConfigs>;
      try {
        workspaceConfigs = getTurboConfigs(resolvedRoot, { cache: false });
      } catch (err) {
        return runner.abortTransform({ reason: formatError(err) });
      }

      const resolvedRootConfigPath = path.resolve(rootConfigPath);
      // `getTurboConfigs` skips workspace configs it cannot parse with only a
      // warning. Walk the workspace manifests too so a malformed workspace
      // config aborts the transform before the root is written.
      let workspaceEntries: ReturnType<typeof getWorkspaceConfigs>;
      try {
        workspaceEntries = getWorkspaceConfigs(resolvedRoot, { cache: false });
      } catch (err) {
        return runner.abortTransform({ reason: formatError(err) });
      }
      for (const workspaceEntry of workspaceEntries) {
        if (workspaceEntry.isWorkspaceRoot) {
          continue;
        }
        const { configPath, error } = resolveTurboConfigPath(
          workspaceEntry.workspacePath
        );
        if (error) {
          return runner.abortTransform({ reason: error });
        }
        if (configPath && workspaceEntry.turboConfig === undefined) {
          try {
            readTurboJson<T>(configPath);
          } catch (err) {
            return runner.abortTransform({
              reason: `Could not read ${path.relative(root, configPath)}: ${formatError(err)}`
            });
          }
        }
      }

      const seenPaths = new Set<string>();
      const workspaceConfigPaths: Array<string> = [];

      for (const workspaceConfig of workspaceConfigs) {
        if (workspaceConfig.isRootConfig) {
          continue;
        }
        const resolvedConfigPath = path.resolve(
          workspaceConfig.turboConfigPath
        );
        if (
          resolvedConfigPath === resolvedRootConfigPath ||
          seenPaths.has(resolvedConfigPath) ||
          !isInsideRoot(resolvedRoot, resolvedConfigPath)
        ) {
          continue;
        }
        seenPaths.add(resolvedConfigPath);
        workspaceConfigPaths.push(workspaceConfig.turboConfigPath);
      }

      workspaceConfigPaths.sort((a, b) =>
        compareRelativePaths(resolvedRoot, a, b)
      );

      for (const filePath of workspaceConfigPaths) {
        try {
          const file = readTurboJson<T>(filePath);
          targets.push({
            file,
            filePath,
            isRoot: false,
            options
          });
        } catch (err) {
          return runner.abortTransform({
            reason: `Could not read ${path.relative(root, filePath)}: ${formatError(err)}`
          });
        }
      }
    }

    for (const target of targets) {
      let nextText: string;
      try {
        const edits = definition.edits(target);
        nextText =
          edits.length === 0
            ? target.file.text
            : editTurboJson(target.file, edits);
      } catch (err) {
        return runner.abortTransform({
          reason: `Failed to edit ${path.relative(root, target.filePath)}: ${formatError(err)}`
        });
      }

      runner.modifyFile({
        filePath: target.filePath,
        before: target.file.text,
        after: nextText
      });
    }

    return runner.finish();
  }

  return {
    name: definition.name,
    description: definition.description,
    introducedIn: definition.introducedIn,
    ...(definition.idempotent !== undefined
      ? { idempotent: definition.idempotent }
      : {}),
    transformer
  };
}
