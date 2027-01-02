import path from "node:path";
import fs from "node:fs";
import { randomUUID } from "node:crypto";
import { execFile, execSync } from "node:child_process";
import { promisify } from "node:util";
import { type Schema } from "@turbo/types";
import { parse } from "json5";
import {
  afterAll,
  afterEach,
  beforeAll,
  describe,
  expect,
  it
} from "@jest/globals";

const execFileAsync = promisify(execFile);

interface LoaderMode {
  readonly name: string;
  readonly flatConfig: "true" | "false";
  readonly configFile?: string;
}

const LOADER_MODES: ReadonlyArray<LoaderMode> = [
  { name: "legacy CJS (.eslintrc.js)", flatConfig: "false" },
  { name: "flat CJS (eslint.config.js)", flatConfig: "true" },
  {
    name: "flat ESM (eslint.config.mjs)",
    flatConfig: "true",
    configFile: "eslint.config.mjs"
  }
];

const EXPECTED_SETTINGS = {
  turbo: {
    cacheKey: {
      global: {
        legacyConfig: [],
        env: ["CI", "UNORDERED"],
        passThroughEnv: null,
        dotEnv: {
          filePaths: [".env", "missing.env"],
          hashes: {
            ".env": "9ad6c5fd4d5bbe7c00e1f2b358ac7ef2aa3521d0"
          }
        }
      },
      globalTasks: {
        build: {
          legacyConfig: [],
          env: [],
          passThroughEnv: null,
          dotEnv: null
        },
        test: {
          legacyConfig: [],
          env: [],
          passThroughEnv: null,
          dotEnv: null
        },
        lint: {
          legacyConfig: [],
          env: [],
          passThroughEnv: null,
          dotEnv: null
        },
        deploy: {
          legacyConfig: [],
          env: [],
          passThroughEnv: null,
          dotEnv: null
        }
      },
      workspaceTasks: {}
    }
  }
};

interface EslintJsonResult {
  filePath: string;
  errorCount: number;
  messages: Array<{ message: string }>;
}

describe("eslint plugin loader and cache invalidation", () => {
  const packageRoot = path.join(__dirname, "..");
  // Two directory levels match __fixtures__/workspace so "eslint-plugin-turbo": "../../" resolves to packageRoot.
  const parentDir = path.join(packageRoot, randomUUID());
  const workspaceRoot = path.join(parentDir, randomUUID());
  const turboJsonPath = path.join(workspaceRoot, "turbo.json");
  const cacheFile = path.join(workspaceRoot, ".eslintcache");
  let eslintBin: string;
  let originalTurboJson: string;

  const runEslint = async (
    mode: LoaderMode,
    cwd: string,
    args: Array<string>
  ): Promise<{ ok: boolean; stdout: string }> => {
    const configArgs = mode.configFile
      ? ["--config", path.join(workspaceRoot, mode.configFile)]
      : [];
    const env: NodeJS.ProcessEnv = {
      ...process.env,
      ESLINT_USE_FLAT_CONFIG: mode.flatConfig
    };

    try {
      const { stdout } = await execFileAsync(
        process.execPath,
        [eslintBin, ...configArgs, ...args],
        { cwd, encoding: "utf8", env }
      );
      return { ok: true, stdout };
    } catch (error: unknown) {
      if (
        typeof error === "object" &&
        error !== null &&
        "stdout" in error &&
        typeof error.stdout === "string"
      ) {
        return { ok: false, stdout: error.stdout };
      }
      throw error;
    }
  };

  beforeAll(() => {
    fs.mkdirSync(workspaceRoot, { recursive: true });
    fs.cpSync(path.join(packageRoot, "__fixtures__/workspace"), workspaceRoot, {
      recursive: true
    });
    fs.writeFileSync(
      path.join(workspaceRoot, "eslint.config.mjs"),
      'import turbo from "eslint-plugin-turbo";\nexport default [turbo.configs["flat/recommended"]];\n'
    );
    execSync("npm install --prefer-offline --no-audit --no-fund", {
      cwd: workspaceRoot,
      stdio: "pipe"
    });
    eslintBin = path.join(workspaceRoot, "node_modules/eslint/bin/eslint.js");
    originalTurboJson = fs.readFileSync(turboJsonPath, "utf8");
  }, 60_000);

  afterEach(() => {
    fs.writeFileSync(turboJsonPath, originalTurboJson);
    fs.rmSync(cacheFile, { force: true });
  });

  afterAll(() => {
    fs.rmSync(parentDir, { recursive: true, force: true });
  });

  describe.each(LOADER_MODES)("$name", (mode) => {
    it("resolves turbo settings for peer and child directories", async () => {
      const [peerResult, childResult] = await Promise.all([
        runEslint(mode, workspaceRoot, ["--print-config", "peer.js"]),
        runEslint(mode, path.join(workspaceRoot, "child"), [
          "--print-config",
          "child.js"
        ])
      ]);

      expect(peerResult.ok).toBe(true);
      expect(childResult.ok).toBe(true);

      const peerConfig = parse(peerResult.stdout) as Record<string, unknown>;
      const childConfig = parse(childResult.stdout) as Record<string, unknown>;
      expect(peerConfig.settings).toEqual(EXPECTED_SETTINGS);
      expect(childConfig.settings).toEqual(EXPECTED_SETTINGS);
    });

    it("reflects turbo.json edits and busts eslint --cache", async () => {
      const lintArgs = [
        "--cache",
        "--cache-location",
        cacheFile,
        "--format=json",
        "peer.js",
        "child/child.js"
      ];
      const byRelativePath = (stdout: string) =>
        Object.fromEntries(
          (parse(stdout) as Array<EslintJsonResult>).map((entry) => [
            path.relative(workspaceRoot, entry.filePath),
            {
              errorCount: entry.errorCount,
              messages: entry.messages.map((m) => m.message)
            }
          ])
        );

      const initial = await runEslint(mode, workspaceRoot, lintArgs);
      expect(initial.ok).toBe(false);
      expect(fs.existsSync(cacheFile)).toBe(true);
      expect(byRelativePath(initial.stdout)).toEqual({
        "peer.js": { errorCount: 0, messages: [] },
        [path.join("child", "child.js")]: {
          errorCount: 1,
          messages: ["NONEXISTENT is not listed as a dependency in turbo.json"]
        }
      });

      const updatedTurboJson = parse(originalTurboJson) as Schema;
      if ("globalEnv" in updatedTurboJson) {
        updatedTurboJson.globalEnv = ["UNORDERED", "NONEXISTENT"];
        fs.writeFileSync(
          turboJsonPath,
          JSON.stringify(updatedTurboJson, null, 2)
        );
      }

      const afterEdit = await runEslint(mode, workspaceRoot, lintArgs);
      expect(afterEdit.ok).toBe(false);
      expect(byRelativePath(afterEdit.stdout)).toEqual({
        "peer.js": {
          errorCount: 1,
          messages: ["CI is not listed as a dependency in turbo.json"]
        },
        [path.join("child", "child.js")]: {
          errorCount: 1,
          messages: ["CI is not listed as a dependency in turbo.json"]
        }
      });
    });
  });
});
