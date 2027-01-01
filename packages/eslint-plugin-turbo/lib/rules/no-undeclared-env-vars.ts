import path from "node:path";
import fs from "node:fs";
import type { Rule } from "eslint";
import type { AssignmentProperty, Node, MemberExpression } from "estree";
import type { PackageJson } from "@turbo/utils/types";
import * as logger from "@turbo/utils/logger";
import { searchUp } from "@turbo/utils/search-up";
import { clearConfigCaches } from "@turbo/utils/get-turbo-configs";
import { frameworks } from "@turbo/types";
import { RULES } from "../constants";
import { Project, getWorkspaceFromFilePath } from "../utils/calculate-inputs";
import { wildcardMatcher, type Testable } from "../utils/wildcard-processing";

const debug = process.env.RUNNER_DEBUG
  ? logger.info
  : (_: string) => {
      /* noop */
    };

interface TurboConfigStat {
  mtimeMs: number;
  size: number;
}

interface CachedProject {
  project: Project;
  turboConfigStats: Map<string, TurboConfigStat>;
  lastValidatedAt: number;
}

const projectCache = new Map<string, CachedProject>();
const frameworkEnvCache = new Map<string, Set<Testable>>();
const packageJsonDepCache = new Map<string, Set<string>>();

const CONFIG_VALIDATION_INTERVAL_MS = 1_000;

export interface RuleContextWithOptions extends Rule.RuleContext {
  options: Array<{
    cwd?: string;
    allowList?: Array<string>;
  }>;
}

const meta: Rule.RuleMetaData = {
  type: "problem",
  docs: {
    description:
      "Do not allow the use of `process.env` without including the env key in any turbo.json",
    recommended: true,
    url: `https://github.com/vercel/turborepo/tree/main/packages/eslint-plugin-turbo/docs/rules/${RULES.noUndeclaredEnvVars}.md`
  },
  schema: [
    {
      type: "object",
      default: {},
      additionalProperties: false,
      properties: {
        cwd: {
          require: false,
          type: "string"
        },
        allowList: {
          default: [],
          type: "array",
          items: {
            type: "string"
          }
        }
      }
    }
  ]
};

/**
 * Normalize the value of the cwd
 * Extracted from eslint
 * SPDX-License-Identifier: MIT
 */
function normalizeCwd(
  cwd: string | undefined,
  options: RuleContextWithOptions["options"]
): string | undefined {
  if (options[0]?.cwd) {
    return options[0].cwd;
  }

  if (cwd) {
    return cwd;
  }
  if (typeof process === "object") {
    return process.cwd();
  }

  return undefined;
}

const packageJsonDependencies = (filePath: string): Set<string> => {
  const cached = packageJsonDepCache.get(filePath);
  if (cached) {
    return cached;
  }

  let packageJsonString;

  try {
    packageJsonString = fs.readFileSync(filePath, "utf-8");
  } catch (e) {
    logger.error(`Could not read package.json at ${filePath}`);
    const emptySet = new Set<string>();
    packageJsonDepCache.set(filePath, emptySet);
    return emptySet;
  }

  let packageJson: PackageJson;
  try {
    packageJson = JSON.parse(packageJsonString) as PackageJson;
  } catch (e) {
    logger.error(`Could not parse package.json at ${filePath}`);
    const emptySet = new Set<string>();
    packageJsonDepCache.set(filePath, emptySet);
    return emptySet;
  }

  const dependencies = (
    ["dependencies", "devDependencies", "peerDependencies"] as const
  )
    .flatMap((key) => Object.keys(packageJson[key] ?? {}))
    .reduce((acc, dependency) => acc.add(dependency), new Set<string>());

  packageJsonDepCache.set(filePath, dependencies);
  return dependencies;
};

function findTurboConfigInDir(dirPath: string): string | null {
  const turboJsonPath = path.join(dirPath, "turbo.json");
  const turboJsoncPath = path.join(dirPath, "turbo.jsonc");

  if (fs.existsSync(turboJsonPath)) {
    return turboJsonPath;
  }
  if (fs.existsSync(turboJsoncPath)) {
    return turboJsoncPath;
  }
  return null;
}

function scanForTurboConfigs(project: Project): Array<string> {
  const paths: Array<string> = [];

  if (project.projectRoot) {
    const configPath = findTurboConfigInDir(project.projectRoot.workspacePath);
    if (configPath) {
      paths.push(configPath);
    }
  }

  for (const workspace of project.projectWorkspaces) {
    const configPath = findTurboConfigInDir(workspace.workspacePath);
    if (configPath) {
      paths.push(configPath);
    }
  }

  return paths;
}

function getTurboConfigStat(filePath: string): TurboConfigStat | null {
  try {
    const stats = fs.statSync(filePath);
    return { mtimeMs: stats.mtimeMs, size: stats.size };
  } catch {
    return null;
  }
}

function computeTurboConfigStats(
  configPaths: Array<string>
): Map<string, TurboConfigStat> {
  const stats = new Map<string, TurboConfigStat>();

  for (const configPath of configPaths) {
    const stat = getTurboConfigStat(configPath);
    if (stat) {
      stats.set(configPath, stat);
    }
  }

  return stats;
}

function reloadCachedProject(cachedProject: CachedProject): void {
  cachedProject.project.reload();
  cachedProject.turboConfigStats = computeTurboConfigStats(
    scanForTurboConfigs(cachedProject.project)
  );
}

function validateCachedProject(cachedProject: CachedProject): void {
  const currentStats = computeTurboConfigStats(
    scanForTurboConfigs(cachedProject.project)
  );
  const previousStats = cachedProject.turboConfigStats;

  const statsUnchanged =
    currentStats.size === previousStats.size &&
    [...currentStats].every(([configPath, stat]) => {
      const previousStat = previousStats.get(configPath);
      return (
        previousStat !== undefined &&
        previousStat.mtimeMs === stat.mtimeMs &&
        previousStat.size === stat.size
      );
    });

  if (!statsUnchanged) {
    reloadCachedProject(cachedProject);
  }
}

const frameworkEnvMatches = (filePath: string): Set<Testable> => {
  const directory = path.dirname(filePath);
  const packageJsonDir = searchUp({ cwd: directory, target: "package.json" });
  if (!packageJsonDir) {
    logger.error(`Could not determine package for ${filePath}`);
    return new Set<Testable>();
  }

  const cacheKey = `${packageJsonDir}/package.json`;
  const cached = frameworkEnvCache.get(cacheKey);
  if (cached) {
    return cached;
  }

  debug(`found package.json in: ${packageJsonDir}`);

  const dependencies = packageJsonDependencies(cacheKey);
  const hasDependency = (dep: string) => dependencies.has(dep);
  debug(`dependencies for ${filePath}: ${Array.from(dependencies).join(",")}`);

  const result = frameworks.reduce(
    (
      acc,
      {
        dependencyMatch: { dependencies: searchDependencies, strategy },
        envWildcards
      }
    ) => {
      const hasMatch =
        strategy === "all"
          ? searchDependencies.every(hasDependency)
          : searchDependencies.some(hasDependency);

      if (hasMatch) {
        return new Set([
          ...acc,
          ...envWildcards.map((envWildcard) => wildcardMatcher(envWildcard))
        ]);
      }
      return acc;
    },
    new Set<Testable>()
  );

  frameworkEnvCache.set(cacheKey, result);
  return result;
};

function create(context: RuleContextWithOptions): Rule.RuleListener {
  const { options } = context;

  const allowList: Array<string> = options[0]?.allowList || [];
  const allowListMatchers: Array<Testable> = [];
  for (const allowed of allowList) {
    try {
      allowListMatchers.push(new RegExp(allowed));
    } catch (err) {
      logger.error(`Unable to convert "${allowed}" to regex`);
    }
  }

  const filename = context.filename;
  debug(`Checking file: ${filename}`);

  const matches = frameworkEnvMatches(filename);
  const envMatchers = [...allowListMatchers, ...matches];
  debug(
    `Allow list: ${envMatchers.map((matcher) => matcher.source).join(",")}, ${
      envMatchers.length
    }`
  );

  const cwd = normalizeCwd(context.cwd ? context.cwd : undefined, options);

  const projectKey = cwd ?? process.cwd();
  const cachedProject = projectCache.get(projectKey);
  let project: Project;

  if (!cachedProject) {
    project = new Project(cwd);
    if (project.valid()) {
      projectCache.set(projectKey, {
        project,
        turboConfigStats: computeTurboConfigStats(scanForTurboConfigs(project)),
        lastValidatedAt: Date.now()
      });
      debug(`Cached new project for ${projectKey}`);
    }
  } else {
    project = cachedProject.project;

    const now = Date.now();
    if (now - cachedProject.lastValidatedAt >= CONFIG_VALIDATION_INTERVAL_MS) {
      cachedProject.lastValidatedAt = now;
      try {
        validateCachedProject(cachedProject);
      } catch (error) {
        debug(`Error validating configs for ${projectKey}, reloading...`);
        reloadCachedProject(cachedProject);
      }
    }
  }

  if (!project.valid()) {
    return {};
  }

  const filePath = context.physicalFilename;
  const hasWorkspaceConfigs = project.projectWorkspaces.some(
    (workspaceConfig) => Boolean(workspaceConfig.turboConfig)
  );
  const workspaceConfig = getWorkspaceFromFilePath(
    project.projectWorkspaces,
    filePath
  );

  const checkKey = (node: Node, envKey?: string) => {
    if (!envKey) {
      return {};
    }

    if (envMatchers.some((matcher) => matcher.test(envKey))) {
      return {};
    }

    const configured = project.test(workspaceConfig?.workspaceName, envKey);

    if (configured) {
      return {};
    }
    let message = `{{ envKey }} is not listed as a dependency in ${
      hasWorkspaceConfigs ? "root turbo.json" : "turbo.json"
    }`;
    if (workspaceConfig?.turboConfig) {
      if (cwd) {
        message = `{{ envKey }} is not listed as a dependency in the root turbo.json or workspace (${path.relative(
          cwd,
          workspaceConfig.workspacePath
        )}) turbo.json`;
      } else {
        message = `{{ envKey }} is not listed as a dependency in the root turbo.json or workspace turbo.json`;
      }
    }

    context.report({
      node,
      message,
      data: { envKey }
    });
  };

  const isComputed = (
    node: MemberExpression & Rule.NodeParentExtension
  ): boolean => {
    if ("computed" in node.parent) {
      return node.parent.computed;
    }

    return false;
  };

  const isProcessEnv = (node: MemberExpression): boolean => {
    return (
      "name" in node.object &&
      "name" in node.property &&
      node.object.name === "process" &&
      node.property.name === "env"
    );
  };

  const isImportMetaEnv = (node: MemberExpression): boolean => {
    return (
      node.object.type === "MetaProperty" &&
      node.object.meta.name === "import" &&
      node.object.property.name === "meta" &&
      node.property.type === "Identifier" &&
      node.property.name === "env"
    );
  };

  // The value of a string that is known without running the code: "KEY", `KEY`,
  // and in TypeScript also "KEY" as const
  const staticString = (node: Node): string | undefined => {
    let current: { type: string; expression?: unknown } = node;
    while (
      current.type === "TSAsExpression" ||
      current.type === "TSSatisfiesExpression"
    ) {
      current = current.expression as typeof current;
    }

    const value = current as Node;
    if (value.type === "Literal" && typeof value.value === "string") {
      return value.value;
    }
    if (value.type === "TemplateLiteral" && value.expressions.length === 0) {
      return value.quasis[0].value.cooked ?? undefined;
    }
    return undefined;
  };

  // The key that a destructured property reads, or undefined for a key that is
  // only known at runtime. In `{ [name]: value }`, `name` is a variable and not
  // the key itself
  const staticKeyName = ({
    computed,
    key
  }: AssignmentProperty): string | undefined => {
    return !computed && key.type === "Identifier"
      ? key.name
      : staticString(key);
  };

  const isWrite = (node: Rule.Node): boolean => {
    const { parent } = node;
    return (
      (parent?.type === "AssignmentExpression" &&
        parent.operator === "=" &&
        parent.left === node) ||
      (parent?.type === "UnaryExpression" && parent.operator === "delete")
    );
  };

  return {
    MemberExpression(node) {
      if (
        (isProcessEnv(node) || isImportMetaEnv(node)) &&
        !isWrite(node.parent)
      ) {
        if (!isComputed(node)) {
          if ("id" in node.parent && node.parent.id?.type === "ObjectPattern") {
            const values = node.parent.id.properties.values();
            for (const item of Array.from(values)) {
              if (item.type === "Property") {
                checkKey(node.parent, staticKeyName(item));
              }
            }
          } else if (
            "property" in node.parent &&
            "name" in node.parent.property
          ) {
            checkKey(node.parent, node.parent.property.name);
          }
        } else if ("property" in node.parent) {
          checkKey(node.parent, staticString(node.parent.property));
        }
      }
    }
  };
}

export function clearCache(): void {
  projectCache.clear();
  frameworkEnvCache.clear();
  packageJsonDepCache.clear();
  clearConfigCaches();
}

const rule = { create, meta };
export default rule;
