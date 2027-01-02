import childProcess from "node:child_process";
import type { SpawnSyncReturns } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  writeFileSync
} from "node:fs";
import path from "node:path";
import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  jest
} from "@jest/globals";
import { CreateTurboTelemetry, TelemetryConfig } from "@turbo/telemetry";
import { setupTestFixtures, spyConsole } from "@turbo/test-utils";
import * as logger from "@turbo/utils/logger";
import type { PackageManager } from "@turbo/utils/types";
import picocolors from "picocolors";
import createTurboPkg from "../package.json";
import { create } from "../src/commands/create";
import type { CreateCommandArgument } from "../src/commands/create/types";

const MOCK_PM_VERSIONS: Record<PackageManager, string> = {
  npm: "8.19.2",
  yarn: "1.22.10",
  pnpm: "7.22.2",
  bun: "1.0.1",
  nub: "0.1.0",
  aube: "0.1.0",
  vlt: "1.9.0"
};

jest.mock(
  "execa",
  () =>
    jest.fn(async (cmd: string, args: Array<string> = []) => {
      const manager = cmd === "yarnpkg" ? "yarn" : cmd;
      const version = MOCK_PM_VERSIONS[manager as PackageManager];
      if (!version || args.length !== 1 || args[0] !== "--version") {
        throw new Error(`Unexpected command: ${cmd} ${args.join(" ")}`);
      }
      return { stdout: version };
    }),
  { virtual: true }
);

const mockExeca =
  jest.requireMock<
    jest.Mock<
      (cmd: string, args?: Array<string>) => Promise<{ stdout: string }>
    >
  >("execa");

class ProcessExitError extends Error {
  code: number | undefined;
  constructor(code?: number) {
    super(`process.exit(${code})`);
    this.code = code;
  }
}

function spawnResult(status: number): SpawnSyncReturns<Buffer> {
  return {
    pid: 1,
    output: [],
    stdout: Buffer.from(""),
    stderr: Buffer.from(""),
    status,
    signal: null
  };
}

function writeTree(root: string, files: Record<string, string>) {
  for (const [relativePath, content] of Object.entries(files)) {
    const fullPath = path.join(root, relativePath);
    mkdirSync(path.dirname(fullPath), { recursive: true });
    writeFileSync(fullPath, content, "utf8");
  }
}

function defaultStarterFiles(
  overrides: Record<string, string | null> = {}
): Record<string, string> {
  const base: Record<string, string> = {
    "package.json": JSON.stringify(
      {
        name: "basic",
        private: true,
        scripts: {
          build: "turbo run build",
          dev: "turbo run dev",
          lint: "turbo run lint"
        },
        devDependencies: {
          turbo: "^2.0.0"
        },
        packageManager: "pnpm@9.0.0"
      },
      null,
      2
    ),
    "pnpm-workspace.yaml": 'packages:\n  - "apps/*"\n  - "packages/*"\n',
    "pnpm-lock.yaml": "lockfileVersion: '9.0'\n",
    "meta.json": JSON.stringify({ maintainedByCoreTeam: true }),
    "README.md": "Run `pnpm run build` or `pnpm install` to get started.\n",
    "apps/web/package.json": JSON.stringify(
      {
        name: "web",
        version: "0.0.0",
        dependencies: {
          "@repo/ui": "workspace:*"
        }
      },
      null,
      2
    ),
    "packages/ui/package.json": JSON.stringify(
      {
        name: "@repo/ui",
        version: "0.0.0"
      },
      null,
      2
    )
  };

  const entries = new Map<string, string>(Object.entries(base));
  for (const [filePath, content] of Object.entries(overrides)) {
    if (content === null) {
      entries.delete(filePath);
    } else {
      entries.set(filePath, content);
    }
  }

  return Object.fromEntries(entries);
}

function readJson<T>(filePath: string): T {
  return JSON.parse(readFileSync(filePath, "utf8")) as T;
}

describe("create-turbo", () => {
  const { useFixture } = setupTestFixtures({
    directory: path.join(__dirname, "../"),
    options: { emptyFixture: true }
  });

  const mockConsole = spyConsole();
  const telemetry = new CreateTurboTelemetry({
    api: "https://example.com",
    packageInfo: {
      name: "create-turbo",
      version: "1.0.0"
    },
    config: new TelemetryConfig({
      configPath: "test-config-path",
      config: {
        telemetry_enabled: false,
        telemetry_id: "telemetry-test-id",
        telemetry_salt: "telemetry-salt"
      }
    })
  });

  const originalFetch = global.fetch;
  let originalCwd: string;
  let exitSpy: jest.SpiedFunction<typeof process.exit>;

  beforeEach(() => {
    originalCwd = process.cwd();
    mockExeca.mockClear();
    exitSpy = jest.spyOn(process, "exit").mockImplementation((code) => {
      throw new ProcessExitError(typeof code === "number" ? code : undefined);
    });
  });

  afterEach(() => {
    process.chdir(originalCwd);
    global.fetch = originalFetch;
    exitSpy.mockRestore();
    jest.restoreAllMocks();
  });

  function stubSparseStarter(files: Record<string, string>) {
    let cloneTempDir = "";
    return jest
      .spyOn(childProcess, "execFileSync")
      .mockImplementation((_command, args) => {
        const argList = (args ?? []) as Array<string>;
        if (argList[0] === "clone") {
          cloneTempDir = argList.at(-1) ?? "";
          mkdirSync(cloneTempDir, { recursive: true });
        } else if (argList[0] === "checkout") {
          writeTree(path.join(cloneTempDir, "examples", "basic"), files);
        }
        return Buffer.from("");
      });
  }

  function stubGitInit() {
    return jest
      .spyOn(childProcess, "spawnSync")
      .mockImplementation((command, args) => {
        const cmd = String(command);
        const argList = (args ?? []) as Array<string>;
        if ((cmd === "git" && argList[0] === "rev-parse") || cmd === "hg") {
          return spawnResult(1);
        }
        return spawnResult(0);
      });
  }

  it("includes managed agent guidance in the default starter", () => {
    const agentsPath = path.resolve(
      __dirname,
      "../../../examples/basic/AGENTS.md"
    );
    const agents = readFileSync(agentsPath, "utf8");

    expect(agents).toContain("<!-- BEGIN:turborepo-agent-rules -->");
    expect(agents).toContain("# This is NOT the Turborepo you know");
    expect(agents).toContain("docs/README.md");
    expect(agents).toContain('"agentGuidance": true');
  });

  it.each<{ packageManager: PackageManager }>([
    { packageManager: "pnpm" },
    { packageManager: "npm" },
    { packageManager: "yarn" },
    { packageManager: "bun" },
    { packageManager: "vlt" },
    { packageManager: "nub" },
    { packageManager: "aube" }
  ])(
    "creates a configured workspace and outputs expected messages for $packageManager",
    async ({ packageManager }) => {
      const { root } = useFixture({ fixture: "create-turbo" });
      const relativeRoot = path.relative(originalCwd, root);

      stubSparseStarter(defaultStarterFiles());
      stubGitInit();

      await create(root as CreateCommandArgument, {
        packageManager,
        skipInstall: true,
        example: "default",
        telemetry
      });

      const rootPkg = readJson<{
        name: string;
        devDependencies: { turbo: string };
        packageManager?: string;
        devEngines?: { packageManager?: { name: string; version: string } };
        workspaces?: Array<string>;
      }>(path.join(root, "package.json"));

      expect(rootPkg.name).toBe(path.basename(root));
      expect(rootPkg.devDependencies.turbo).toBe(`^${createTurboPkg.version}`);
      expect(existsSync(path.join(root, "meta.json"))).toBe(false);
      expect(readFileSync(path.join(root, ".gitignore"), "utf8")).toContain(
        ".turbo"
      );
      expect(readFileSync(path.join(root, "README.md"), "utf8")).toBe(
        `Run \`${packageManager} run build\` or \`${packageManager} install\` to get started.\n`
      );

      if (packageManager === "pnpm") {
        expect(rootPkg.packageManager).toBe("pnpm@9.0.0");
        expect(existsSync(path.join(root, "pnpm-workspace.yaml"))).toBe(true);
        expect(existsSync(path.join(root, "pnpm-lock.yaml"))).toBe(true);
      } else {
        expect(rootPkg.packageManager).toBeUndefined();
        expect(rootPkg.devEngines?.packageManager).toEqual({
          name: packageManager,
          version: MOCK_PM_VERSIONS[packageManager]
        });
        expect(existsSync(path.join(root, "pnpm-workspace.yaml"))).toBe(false);
        expect(existsSync(path.join(root, "pnpm-lock.yaml"))).toBe(false);

        if (packageManager === "vlt") {
          const vltJson = readJson<{ workspaces: Array<string> }>(
            path.join(root, "vlt.json")
          );
          expect(vltJson.workspaces).toEqual(["apps/*", "packages/*"]);
          expect(rootPkg.workspaces).toBeUndefined();
        } else {
          expect(rootPkg.workspaces).toEqual(["apps/*", "packages/*"]);
        }
      }

      if (packageManager === "npm") {
        const webPkg = readJson<{ dependencies: Record<string, string> }>(
          path.join(root, "apps/web/package.json")
        );
        expect(webPkg.dependencies["@repo/ui"]).toBe("*");
      }

      const expectedSuccess = `${picocolors.bold(
        logger.turboGradient(">>> Success!")
      )} Created your Turborepo at ${picocolors.green(relativeRoot)}`;
      expect(mockConsole.log).toHaveBeenCalledWith(expectedSuccess);
      expect(mockConsole.log).toHaveBeenCalledWith(
        picocolors.cyan("Application packages")
      );
      expect(mockConsole.log).toHaveBeenCalledWith(
        picocolors.cyan("Library packages")
      );
      expect(mockConsole.log).toHaveBeenCalledWith(
        picocolors.bold("To get started:")
      );
      for (const script of ["build", "dev", "lint"]) {
        expect(mockConsole.log).toHaveBeenCalledWith(
          expect.stringContaining(
            picocolors.cyan(`${packageManager} run ${script}`)
          )
        );
      }
      expect(mockConsole.log).toHaveBeenCalledWith(
        "- Run a command twice to hit cache"
      );
      expect(mockConsole.log).not.toHaveBeenCalledWith(
        expect.stringContaining("community-maintained example")
      );
    }
  );

  it("initializes a git repository in the generated workspace and probes package managers once on startup", async () => {
    const { root } = useFixture({ fixture: "create-turbo-git-default" });

    stubSparseStarter(defaultStarterFiles());
    const mockSpawnSync = stubGitInit();

    await create(root as CreateCommandArgument, {
      packageManager: "pnpm",
      skipInstall: true,
      example: "default",
      telemetry
    });

    const expectedGitOpts = { stdio: "ignore" as const, cwd: root };
    expect(mockSpawnSync).toHaveBeenCalledWith(
      "git",
      ["init"],
      expectedGitOpts
    );
    expect(mockSpawnSync).toHaveBeenCalledWith(
      "git",
      ["commit", "-m", "Initial commit from create-turbo"],
      expectedGitOpts
    );
    expect(mockConsole.log).toHaveBeenCalledWith(
      expect.anything(),
      "Initialized a git repository."
    );

    const probedManagers = mockExeca.mock.calls.map(([cmd, args]) => [
      cmd,
      args
    ]);
    expect(probedManagers).toEqual([
      ["yarnpkg", ["--version"]],
      ["npm", ["--version"]],
      ["pnpm", ["--version"]],
      ["bun", ["--version"]],
      ["nub", ["--version"]],
      ["aube", ["--version"]],
      ["vlt", ["--version"]]
    ]);
  });

  it("applies --turbo-version, preserves an existing .gitignore, and warns for community examples", async () => {
    const { root } = useFixture({ fixture: "create-turbo-options" });

    stubSparseStarter(
      defaultStarterFiles({
        ".gitignore": "custom-ignore\n",
        "meta.json": null
      })
    );
    stubGitInit();

    await create(root as CreateCommandArgument, {
      packageManager: "pnpm",
      skipInstall: true,
      turboVersion: "2.5.0",
      example: "default",
      telemetry
    });

    const rootPkg = readJson<{ devDependencies: { turbo: string } }>(
      path.join(root, "package.json")
    );
    expect(rootPkg.devDependencies.turbo).toBe("2.5.0");
    expect(readFileSync(path.join(root, ".gitignore"), "utf8")).toBe(
      "custom-ignore\n"
    );
    expect(mockConsole.log).toHaveBeenCalledWith(
      expect.stringContaining("community-maintained example")
    );
  });

  it("leaves template files unchanged when --skip-transforms is set", async () => {
    const { root } = useFixture({ fixture: "create-turbo-skip-transforms" });

    stubSparseStarter(defaultStarterFiles());
    stubGitInit();

    await create(root as CreateCommandArgument, {
      packageManager: "npm",
      skipInstall: true,
      skipTransforms: true,
      example: "default",
      telemetry
    });

    const rootPkg = readJson<{
      name: string;
      devDependencies: { turbo: string };
      packageManager?: string;
      workspaces?: Array<string>;
    }>(path.join(root, "package.json"));
    expect(rootPkg.name).toBe("basic");
    expect(rootPkg.devDependencies.turbo).toBe("^2.0.0");
    expect(rootPkg.packageManager).toBe("pnpm@9.0.0");
    expect(rootPkg.workspaces).toBeUndefined();
    expect(existsSync(path.join(root, "pnpm-workspace.yaml"))).toBe(true);
    expect(existsSync(path.join(root, "meta.json"))).toBe(true);
    expect(existsSync(path.join(root, ".gitignore"))).toBe(false);
    expect(readFileSync(path.join(root, "README.md"), "utf8")).toContain(
      "pnpm run build"
    );
    expect(mockConsole.error).toHaveBeenCalledWith(
      expect.anything(),
      expect.stringContaining(
        "--skip-transforms conflicts with <package-manager>"
      )
    );
    expect(mockConsole.log).toHaveBeenCalledWith(
      expect.stringContaining(picocolors.cyan("pnpm run build"))
    );
  });

  it("preserves an existing .git directory and runs no git commands when --no-git is used", async () => {
    const { root } = useFixture({ fixture: "create-turbo-no-git" });
    writeTree(root, {
      ".git/HEAD": "ref: refs/heads/existing\n"
    });

    stubSparseStarter(defaultStarterFiles());
    const mockSpawnSync = stubGitInit();

    await create(root as CreateCommandArgument, {
      packageManager: "npm",
      skipInstall: true,
      example: "default",
      git: false,
      telemetry
    });

    expect(mockSpawnSync).not.toHaveBeenCalled();
    expect(readFileSync(path.join(root, ".git/HEAD"), "utf8")).toBe(
      "ref: refs/heads/existing\n"
    );
    expect(existsSync(path.join(root, "package.json"))).toBe(true);
  });

  it("reports download errors and exits without leaving workspace or temp files", async () => {
    const { root } = useFixture({ fixture: "create-turbo-download-error" });

    const realNow = performance.now.bind(performance);
    jest.useFakeTimers({
      doNotFake: ["nextTick", "setImmediate", "queueMicrotask"]
    });
    try {
      jest
        .spyOn(childProcess, "execFileSync")
        .mockImplementation((_command, args) => {
          const argList = (args ?? []) as Array<string>;
          if (argList[0] === "clone") {
            const cloneTempDir = argList.at(-1) ?? "";
            writeTree(cloneTempDir, { "partial.txt": "incomplete" });
            return Buffer.from("");
          }
          throw new Error("git checkout failed");
        });
      global.fetch = jest.fn(() =>
        Promise.reject(new Error("Could not connect"))
      ) as typeof fetch;
      const mockSpawnSync = stubGitInit();

      const PENDING = Symbol("pending");
      const createPromise = create(root as CreateCommandArgument, {
        packageManager: "pnpm",
        skipInstall: true,
        example: "default",
        telemetry
      }).catch((err: unknown) => err);

      // Real filesystem I/O runs before the first retry timer is scheduled,
      // so keep advancing fake time until `create` settles.
      const deadline = realNow() + 4_000;
      while (realNow() < deadline) {
        // eslint-disable-next-line no-await-in-loop -- advance fake retry timers one turn at a time
        const result = await Promise.race([
          createPromise,
          new Promise<typeof PENDING>((resolve) => {
            setImmediate(() => {
              resolve(PENDING);
            });
          })
        ]);
        if (result !== PENDING) {
          break;
        }
        // eslint-disable-next-line no-await-in-loop -- advance fake retry timers one turn at a time
        await jest.advanceTimersByTimeAsync(5_000);
      }
      const caught = await createPromise;

      expect(caught).toBeInstanceOf(ProcessExitError);
      expect(mockConsole.error).toHaveBeenCalledWith(
        logger.turboRed(picocolors.bold(">>>")),
        picocolors.red("Unable to download template from GitHub")
      );
      expect(mockConsole.error).toHaveBeenCalledWith(
        logger.turboRed(picocolors.bold(">>>")),
        picocolors.red("Could not connect")
      );
      expect(exitSpy).toHaveBeenCalledWith(1);
      expect(readdirSync(root)).toEqual([]);
      expect(mockSpawnSync).not.toHaveBeenCalled();
    } finally {
      jest.useRealTimers();
    }
  });

  it("refuses a directory with conflicting files without modifying existing files or initializing git", async () => {
    const { root } = useFixture({ fixture: "create-turbo-conflict" });
    writeTree(root, {
      "existing.txt": "do not overwrite"
    });

    const mockExecFileSync = stubSparseStarter(defaultStarterFiles());
    const mockSpawnSync = stubGitInit();

    await expect(
      create(root as CreateCommandArgument, {
        packageManager: "npm",
        skipInstall: true,
        example: "default",
        telemetry
      })
    ).rejects.toBeInstanceOf(ProcessExitError);

    expect(exitSpy).toHaveBeenCalledWith(1);
    expect(readdirSync(root)).toEqual(["existing.txt"]);
    expect(readFileSync(path.join(root, "existing.txt"), "utf8")).toBe(
      "do not overwrite"
    );
    expect(mockExecFileSync).not.toHaveBeenCalled();
    expect(mockSpawnSync).not.toHaveBeenCalled();
  });
});
