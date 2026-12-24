import type { WorkspaceConfig } from "@turbo/utils";
import { getWorkspaceConfigs } from "@turbo/utils";
import type { PipelineV1, RootSchemaV1, RootSchemaV2 } from "@turbo/types";
import { forEachTaskDef } from "@turbo/utils/src/get-turbo-configs";
import { wildcardTests } from "./wildcard-processing";

interface EnvironmentConfig {
  env: Array<string>;
  passThroughEnv: Array<string> | null;
}

type EnvVar = string;
type EnvTest = (variable: EnvVar) => boolean;
interface EnvironmentTest {
  env: EnvTest;
  passThroughEnv: EnvTest;
}

export interface ProjectKey {
  global: EnvironmentConfig;
  globalTasks: Record<string, EnvironmentConfig>;
  workspaceTasks: Record<string, Record<string, EnvironmentConfig>>;
}

interface ProjectTests {
  global: EnvironmentTest;
  globalTasks: Record<string, EnvironmentTest>;
  workspaceTasks: Record<string, Record<string, EnvironmentTest>>;
}

// Process inputs for `EnvironmentConfig`s

function processEnv(env: Array<string> | undefined): Array<string> {
  if (!env) {
    return [];
  }

  switch (env.length) {
    case 0: {
      return [];
    }
    case 1: {
      return [env[0]];
    }
    default: {
      return [...new Set(env)].sort();
    }
  }
}

function processPassThroughEnv(
  passThroughEnv: Array<string> | null | undefined
): Array<string> | null {
  if (!passThroughEnv) {
    return null;
  }

  switch (passThroughEnv.length) {
    case 0: {
      return [];
    }
    case 1: {
      return [passThroughEnv[0]];
    }
    default: {
      return [...new Set(passThroughEnv)].sort();
    }
  }
}

// Generate `EnvironmentConfig`s

function processGlobal(schema: RootSchemaV1 | RootSchemaV2): EnvironmentConfig {
  // With `futureFlags.globalConfiguration`, `global.env` and
  // `global.passThroughEnv` replace `globalEnv` and `globalPassThroughEnv`.
  const usesGlobalConfiguration =
    "futureFlags" in schema && schema.futureFlags?.globalConfiguration === true;
  const globalConfig = "global" in schema ? schema.global : undefined;

  return {
    env: processEnv(
      usesGlobalConfiguration ? globalConfig?.env : schema.globalEnv
    ),
    passThroughEnv: processPassThroughEnv(
      usesGlobalConfiguration
        ? globalConfig?.passThroughEnv
        : schema.globalPassThroughEnv
    )
  };
}

function processTask(task: PipelineV1): EnvironmentConfig {
  return {
    env: processEnv(task.env),
    passThroughEnv: processPassThroughEnv(task.passThroughEnv)
  };
}

const TEST_FALSE = (_: string): boolean => false;
function generateEnvironmentTest(config: EnvironmentConfig): EnvironmentTest {
  const output: EnvironmentTest = {
    env: TEST_FALSE,
    passThroughEnv: TEST_FALSE
  };

  if (config.env.length > 0) {
    const testables = wildcardTests(config.env);
    output.env = (variable: EnvVar) => {
      return (
        testables.inclusions.test(variable) &&
        !testables.exclusions.test(variable)
      );
    };
  }

  // Check the passThroughEnv configuration.
  if (config.passThroughEnv && config.passThroughEnv.length > 0) {
    const testables = wildcardTests(config.passThroughEnv);
    output.passThroughEnv = (variable: EnvVar) => {
      return (
        testables.inclusions.test(variable) &&
        !testables.exclusions.test(variable)
      );
    };
  }

  return output;
}

function environmentTestArray(envContext: EnvironmentTest) {
  return [envContext.env, envContext.passThroughEnv];
}

// Identify where to store `EnvironmentConfig`s

function getTaskAddress(taskName: string): {
  workspaceName: string | null;
  scriptName: string;
} {
  // Somehow empty. Error.
  if (taskName.length === 0) {
    throw new Error("Invalid task name found in turbo.json.");
  }

  const firstIndexOf = taskName.indexOf("#");

  // Something like "build"
  if (firstIndexOf === -1) {
    return {
      workspaceName: null,
      scriptName: taskName
    };
  }

  // Something like "what#are#you#doing"
  if (firstIndexOf !== taskName.lastIndexOf("#")) {
    throw new Error("Invalid task name found in turbo.json.");
  }

  const [workspaceName, scriptName] = taskName.split("#");

  return {
    workspaceName,
    scriptName
  };
}

export function getWorkspaceFromFilePath(
  projectWorkspaces: Array<WorkspaceConfig>,
  filePath: string
): WorkspaceConfig | null {
  const possibleWorkspaces = projectWorkspaces
    .filter((projectWorkspace) =>
      filePath.startsWith(projectWorkspace.workspacePath)
    )
    .sort((a, b) => {
      if (a.workspacePath > b.workspacePath) {
        return -1;
      } else if (a === b) {
        return 0;
      }
      return 1;
    });

  if (possibleWorkspaces.length > 0) {
    return possibleWorkspaces[0];
  }

  return null;
}

// Driver

export class Project {
  _key: ProjectKey;
  _test: ProjectTests;

  cwd: string | undefined;
  allConfigs: Array<WorkspaceConfig>;
  projectRoot: WorkspaceConfig | undefined;
  projectWorkspaces: Array<WorkspaceConfig>;

  constructor(cwd: string | undefined) {
    this.cwd = cwd;
    this.allConfigs = getWorkspaceConfigs(cwd);
    this.projectRoot = this.allConfigs.find((config) => config.isWorkspaceRoot);
    this.projectWorkspaces = this.allConfigs.filter(
      (config) => !config.isWorkspaceRoot
    );
    this._key = this.generateKey();
    this._test = this.generateTestConfig();
  }

  valid(): boolean {
    return this.allConfigs.length > 0;
  }

  generateKey(): ProjectKey {
    let global: EnvironmentConfig = {
      env: [],
      passThroughEnv: null
    };
    const globalTasks: Record<string, EnvironmentConfig> = {};
    const workspaceTasks: Record<
      string,
      Record<string, EnvironmentConfig>
    > = {};

    if (this.projectRoot?.turboConfig && !("extends" in this.projectRoot)) {
      global = processGlobal(this.projectRoot.turboConfig);

      forEachTaskDef(
        this.projectRoot.turboConfig,
        ([taskName, taskDefinition]) => {
          const { workspaceName, scriptName } = getTaskAddress(taskName);
          if (workspaceName) {
            workspaceTasks[workspaceName] =
              workspaceName in workspaceTasks
                ? workspaceTasks[workspaceName]
                : {};
            workspaceTasks[workspaceName][scriptName] =
              processTask(taskDefinition);
          } else {
            globalTasks[scriptName] = processTask(taskDefinition);
          }
        }
      );
    }

    for (const projectWorkspace of this.projectWorkspaces) {
      if (!projectWorkspace.turboConfig) {
        continue;
      }

      forEachTaskDef(
        projectWorkspace.turboConfig,
        ([taskName, taskDefinition]) => {
          const { workspaceName: erroneousWorkspaceName, scriptName } =
            getTaskAddress(taskName);
          if (erroneousWorkspaceName) {
            throw new Error(
              "May not specify workspace name in non-root turbo.json"
            );
          }

          const workspaceName = projectWorkspace.workspaceName;
          workspaceTasks[workspaceName] =
            workspaceName in workspaceTasks
              ? workspaceTasks[workspaceName]
              : {};
          workspaceTasks[workspaceName][scriptName] =
            processTask(taskDefinition);
        }
      );
    }

    return {
      global,
      globalTasks,
      workspaceTasks
    };
  }

  generateTestConfig(): ProjectTests {
    return {
      global: generateEnvironmentTest(this._key.global),
      globalTasks: Object.fromEntries(
        Object.entries(this._key.globalTasks).map(([script, config]) => {
          return [script, generateEnvironmentTest(config)];
        })
      ),
      workspaceTasks: Object.fromEntries(
        Object.entries(this._key.workspaceTasks).map(
          ([workspace, taskConfigs]) => {
            return [
              workspace,
              Object.fromEntries(
                Object.entries(taskConfigs).map(([script, config]) => {
                  return [script, generateEnvironmentTest(config)];
                })
              )
            ];
          }
        )
      )
    };
  }

  key() {
    return this._key;
  }

  test(workspaceName: string | undefined, envVar: string) {
    const tests = [
      environmentTestArray(this._test.global),
      ...Object.values(this._test.globalTasks).map((context) =>
        environmentTestArray(context)
      )
    ];

    if (workspaceName && workspaceName in this._test.workspaceTasks) {
      tests.push(
        ...Object.values(this._test.workspaceTasks[workspaceName]).map(
          (context) => environmentTestArray(context)
        )
      );
    }

    return tests.flat().some((test) => test(envVar));
  }

  reload() {
    // Reload workspace configurations with caching disabled
    this.allConfigs = getWorkspaceConfigs(this.cwd, { cache: false });
    this.projectRoot = this.allConfigs.find((config) => config.isWorkspaceRoot);
    this.projectWorkspaces = this.allConfigs.filter(
      (config) => !config.isWorkspaceRoot
    );

    // Regenerate key and test configurations
    this._key = this.generateKey();
    this._test = this.generateTestConfig();
  }
}
