import { describe, it, expect, beforeAll, afterAll } from "@jest/globals";
import { execFile, execFileSync, spawn } from "node:child_process";
import { promisify } from "node:util";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";

const CLI = path.resolve(__dirname, "..", "dist", "cli.js");
const cliExists = fs.existsSync(CLI);
const execFileAsync = promisify(execFile);

function runSync(
  args: string[],
  options?: { cwd?: string; input?: string }
): string {
  return execFileSync(process.execPath, [CLI, ...args], {
    cwd: options?.cwd ?? os.tmpdir(),
    input: options?.input,
    timeout: 30000,
    encoding: "utf-8",
    stdio: ["pipe", "pipe", "pipe"]
  });
}

async function runAsync(
  args: string[],
  options?: { cwd?: string; env?: NodeJS.ProcessEnv }
): Promise<string> {
  const { stdout } = await execFileAsync(process.execPath, [CLI, ...args], {
    cwd: options?.cwd ?? os.tmpdir(),
    env: options?.env,
    timeout: 30000,
    encoding: "utf-8"
  });
  return stdout;
}

function createProject(
  root: string,
  opts: {
    type?: "commonjs" | "module";
    configFile: string;
    configContent: string;
    generatorPkgType?: string;
    workspaces?: string[];
  }
) {
  const genDir = path.join(root, "turbo", "generators");
  fs.mkdirSync(genDir, { recursive: true });

  const pkg: Record<string, unknown> = {
    name: "test",
    version: "1.0.0",
    packageManager: "npm@10.9.0"
  };
  if (opts.type) pkg.type = opts.type;
  if (opts.workspaces) pkg.workspaces = opts.workspaces;
  fs.writeFileSync(path.join(root, "package.json"), JSON.stringify(pkg));
  fs.writeFileSync(path.join(root, "turbo.json"), "{}");
  fs.writeFileSync(
    path.join(root, "package-lock.json"),
    '{"lockfileVersion":3}'
  );

  fs.writeFileSync(path.join(genDir, opts.configFile), opts.configContent);

  if (opts.generatorPkgType) {
    fs.writeFileSync(
      path.join(genDir, "package.json"),
      JSON.stringify({ type: opts.generatorPkgType })
    );
  }
}

const TS_CONFIG = (name: string) => `
export default function generator(plop: any): void {
  plop.setGenerator("${name}", {
    description: "${name}",
    prompts: [],
    actions: [{ type: "add", path: "out/${name}.md", template: "# ${name}" }]
  });
}
`;

const TS_CONFIG_RECORDING_FILENAME = `
import fs from "node:fs";

export default function generator(plop: any): void {
  plop.setGenerator("race", {
    prompts: [],
    actions: [() => {
      fs.writeFileSync(process.env.TURBO_GEN_OUTPUT!, __filename);
      return "recorded bundle path";
    }]
  });
}
`;

const TS_CONFIG_WITH_NO_OP_APPEND = `
export default function generator(plop: any): void {
  plop.setGenerator("no-op-append", {
    prompts: [],
    actions: [{
      type: "append",
      path: "target.txt",
      pattern: /missing anchor/,
      template: "appended content"
    }]
  });
}
`;

const TS_CONFIG_WITH_NO_ACTIONS = `
export default function generator(plop: any): void {
  plop.setGenerator("no-actions", {
    prompts: [],
    actions: []
  });
}
`;

const JS_CJS_CONFIG = (name: string) => `
module.exports = function generator(plop) {
  plop.setGenerator("${name}", {
    description: "${name}",
    prompts: [],
    actions: [{ type: "add", path: "out/${name}.md", template: "# ${name}" }]
  });
};
`;

const JS_ESM_CONFIG = (name: string) => `
export default function generator(plop) {
  plop.setGenerator("${name}", {
    description: "${name}",
    prompts: [],
    actions: [{ type: "add", path: "out/${name}.md", template: "# ${name}" }]
  });
}
`;

// Config that imports @inquirer/prompts, which is a dependency of @turbo/gen
// but NOT installed in the user's node_modules.
// Regression test for https://github.com/vercel/turborepo/issues/11855
const TS_CONFIG_WITH_CLI_MODULE_IMPORT = (name: string) => `
import { Separator } from "@inquirer/prompts";

const sep = new Separator("cli-sep");

export default function generator(plop: any): void {
  plop.setGenerator("${name}", {
    description: sep.separator,
    prompts: [],
    actions: [{ type: "add", path: "out/${name}.md", template: "# ${name} " + sep.separator }]
  });
}
`;

const TS_CONFIG_WITH_EXTERNAL_AND_CLI_MODULE = (name: string) => `
import { helper } from "test-external-pkg";
import { Separator } from "@inquirer/prompts";

const sep = new Separator("cli-sep");

export default function generator(plop: any): void {
  plop.setGenerator("${name}", {
    description: helper("${name}"),
    prompts: [],
    actions: [{ type: "add", path: "out/${name}.md", template: "# " + helper("${name}") + " " + sep.separator }]
  });
}
`;

// Config that delegates to a sub-generator file which imports an external
// npm package installed at the project root's node_modules/.
// Regression test for https://github.com/vercel/turborepo/issues/11882
const TS_CONFIG_WITH_SUB_GENERATOR = (name: string) => `
import { subGenerator } from "./sub-gen/generator";

export default function generator(plop: any): void {
  plop.setGenerator("${name}", subGenerator);
}
`;

const TS_SUB_GENERATOR = (name: string) => `
import { helper } from "test-external-pkg";

export const subGenerator = {
  description: helper("${name}"),
  prompts: [],
  actions: [{ type: "add", path: "out/${name}.md", template: "# " + helper("${name}") }]
};
`;

const TS_WORKSPACE_GENERATOR = `
export default function generator(plop: any): void {
  plop.setGenerator("component", {
    description: "Create a workspace component",
    prompts: [
      { type: "input", name: "name", message: "Component name" },
      { type: "input", name: "dir", message: "Subdirectory" }
    ],
    actions: [{
      type: "add",
      path: "src/{{dir}}/{{name}}.txt",
      template: "cwd={{turbo.paths.cwd}}\\nroot={{turbo.paths.root}}\\nworkspace={{turbo.paths.workspace}}\\nname={{name}}"
    }]
  });
}
`;

function createFakePackage(
  projectRoot: string,
  packageName: string,
  code: string
) {
  const pkgDir = path.join(projectRoot, "node_modules", packageName);
  fs.mkdirSync(pkgDir, { recursive: true });
  fs.writeFileSync(
    path.join(pkgDir, "package.json"),
    JSON.stringify({ name: packageName, version: "1.0.0", main: "index.js" })
  );
  fs.writeFileSync(path.join(pkgDir, "index.js"), code);
}

const describeIfBuilt = cliExists ? describe : describe.skip;

describeIfBuilt("@turbo/gen CLI", () => {
  let tmpDir: string;

  beforeAll(() => {
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-gen-test-"));
  });

  afterAll(() => {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  });

  describe("cli basics", () => {
    it.concurrent("--version returns the package version", async () => {
      const out = await runAsync(["--version"]);
      expect(out.trim()).toMatch(/^\d+\.\d+\.\d+/);
    });

    it.concurrent("--help lists commands", async () => {
      const out = await runAsync(["--help"]);
      expect(out).toContain("Extend your Turborepo");
      expect(out).toContain("run");
      expect(out).toContain("workspace");
    });
  });

  describe("action reporting and bundle isolation", () => {
    it.concurrent("reports when no actions were taken", async () => {
      const projectDir = path.join(tmpDir, "no-actions");
      createProject(projectDir, {
        configFile: "config.ts",
        configContent: TS_CONFIG_WITH_NO_ACTIONS
      });

      const output = await runAsync(
        [
          "raw",
          "run",
          "--json",
          JSON.stringify({
            root: projectDir,
            generator_name: "no-actions"
          })
        ],
        { cwd: projectDir }
      );

      expect(output).toContain("No actions were taken.");
      expect(output).not.toContain("Actions completed:");
    });

    // Regression test for https://github.com/vercel/turborepo/issues/13909
    it.concurrent("does not report a no-op append as a change", async () => {
      const projectDir = path.join(tmpDir, "no-op-append");
      createProject(projectDir, {
        configFile: "config.ts",
        configContent: TS_CONFIG_WITH_NO_OP_APPEND
      });
      fs.writeFileSync(path.join(projectDir, "target.txt"), "unchanged\n");

      const output = await runAsync(
        [
          "raw",
          "run",
          "--json",
          JSON.stringify({
            root: projectDir,
            generator_name: "no-op-append"
          })
        ],
        { cwd: projectDir }
      );

      expect(output).toContain("Actions completed:");
      expect(output).not.toContain("Changes made:");
      expect(fs.readFileSync(path.join(projectDir, "target.txt"), "utf8")).toBe(
        "unchanged\n"
      );
    });

    // Regression test for https://github.com/vercel/turborepo/issues/13735
    it.concurrent("uses independent bundles for concurrent invocations", async () => {
      const projectDir = path.join(tmpDir, "concurrent-invocations");
      createProject(projectDir, {
        configFile: "config.ts",
        configContent: TS_CONFIG_RECORDING_FILENAME
      });

      const outputs = ["first.txt", "second.txt"].map((file) =>
        path.join(projectDir, file)
      );
      const args = [
        "raw",
        "run",
        "--json",
        JSON.stringify({ root: projectDir, generator_name: "race" })
      ];

      await Promise.all(
        outputs.map((output) =>
          runAsync(args, {
            cwd: projectDir,
            env: { ...process.env, TURBO_GEN_OUTPUT: output }
          })
        )
      );

      const bundlePaths = outputs.map((output) =>
        fs.readFileSync(output, "utf8")
      );
      expect(bundlePaths[0]).not.toBe(bundlePaths[1]);
      expect(
        bundlePaths.every((bundlePath) => !fs.existsSync(bundlePath))
      ).toBe(true);
    });
  });

  describe("config module formats", () => {
    it.concurrent.each([
      {
        label: 'CJS project + .ts config ("type":"commonjs")',
        type: "commonjs" as const,
        configFile: "config.ts",
        configContent: TS_CONFIG,
        generatorPkgType: "commonjs"
      },
      {
        label: 'ESM project + .ts config ("type":"module", gen has "commonjs")',
        type: "module" as const,
        configFile: "config.ts",
        configContent: TS_CONFIG,
        generatorPkgType: "commonjs"
      },
      {
        label: "ESM project + .ts config (no generator package.json)",
        type: "module" as const,
        configFile: "config.ts",
        configContent: TS_CONFIG,
        generatorPkgType: undefined
      },
      {
        label: "No type field + .js CJS config",
        type: undefined,
        configFile: "config.js",
        configContent: JS_CJS_CONFIG,
        generatorPkgType: undefined
      },
      {
        label: "CJS project + .cjs config",
        type: "commonjs" as const,
        configFile: "config.cjs",
        configContent: JS_CJS_CONFIG,
        generatorPkgType: undefined
      },
      {
        label: 'ESM project + .js CJS config (gen dir "commonjs")',
        type: "module" as const,
        configFile: "config.js",
        configContent: JS_CJS_CONFIG,
        generatorPkgType: "commonjs"
      },
      {
        label: "ESM project + .cjs config",
        type: "module" as const,
        configFile: "config.cjs",
        configContent: JS_CJS_CONFIG,
        generatorPkgType: undefined
      },
      {
        label: 'ESM project + .mjs config ("type":"module")',
        type: "module" as const,
        configFile: "config.mjs",
        configContent: JS_ESM_CONFIG,
        generatorPkgType: undefined
      },
      {
        label: "No type field + .mjs config",
        type: undefined,
        configFile: "config.mjs",
        configContent: JS_ESM_CONFIG,
        generatorPkgType: undefined
      },
      {
        label: 'CJS project + .mts config ("type":"commonjs")',
        type: "commonjs" as const,
        configFile: "config.mts",
        configContent: TS_CONFIG,
        generatorPkgType: undefined
      },
      {
        label: 'ESM project + .mts config ("type":"module")',
        type: "module" as const,
        configFile: "config.mts",
        configContent: TS_CONFIG,
        generatorPkgType: undefined
      },
      {
        label:
          'ESM project + .js ESM config ("type":"module", no gen dir override)',
        type: "module" as const,
        configFile: "config.js",
        configContent: JS_ESM_CONFIG,
        generatorPkgType: undefined
      }
    ])(
      "loads $label and writes generated output",
      async ({ label, type, configFile, configContent, generatorPkgType }) => {
        const genName = label
          .replace(/[^a-zA-Z0-9]+/g, "-")
          .toLowerCase()
          .substring(0, 40);
        const projectDir = path.join(tmpDir, genName);

        createProject(projectDir, {
          type,
          configFile,
          configContent: configContent(genName),
          generatorPkgType
        });

        await runAsync(
          [
            "raw",
            "run",
            "--json",
            JSON.stringify({ root: projectDir, generator_name: genName })
          ],
          { cwd: projectDir }
        );

        const outFile = path.join(projectDir, "out", `${genName}.md`);
        expect(fs.existsSync(outFile)).toBe(true);
        expect(fs.readFileSync(outFile, "utf-8")).toContain(`# ${genName}`);
      }
    );
  });

  describe("config module resolution", () => {
    // Regression test for https://github.com/vercel/turborepo/issues/11855
    it.concurrent("resolves @inquirer/prompts from @turbo/gen when project has no node_modules", async () => {
      const genName = "cli-module-test";
      const projectDir = path.join(tmpDir, "cli-module-import");
      createProject(projectDir, {
        type: "commonjs",
        configFile: "config.ts",
        configContent: TS_CONFIG_WITH_CLI_MODULE_IMPORT(genName),
        generatorPkgType: "commonjs"
      });

      await runAsync(
        [
          "raw",
          "run",
          "--json",
          JSON.stringify({ root: projectDir, generator_name: genName })
        ],
        { cwd: projectDir }
      );

      const outFile = path.join(projectDir, "out", `${genName}.md`);
      expect(fs.readFileSync(outFile, "utf-8")).toBe(`# ${genName} cli-sep`);
    });

    // Regression test for https://github.com/vercel/turborepo/issues/11855
    it.concurrent("resolves both project npm packages and @inquirer/prompts together", async () => {
      const genName = "combined-import-test";
      const projectDir = path.join(tmpDir, "combined-import");
      createProject(projectDir, {
        type: "commonjs",
        configFile: "config.ts",
        configContent: TS_CONFIG_WITH_EXTERNAL_AND_CLI_MODULE(genName),
        generatorPkgType: "commonjs"
      });
      createFakePackage(
        projectDir,
        "test-external-pkg",
        'module.exports.helper = function(name) { return name + " via external"; };'
      );

      await runAsync(
        [
          "raw",
          "run",
          "--json",
          JSON.stringify({ root: projectDir, generator_name: genName })
        ],
        { cwd: projectDir }
      );

      const outFile = path.join(projectDir, "out", `${genName}.md`);
      expect(fs.readFileSync(outFile, "utf-8")).toBe(
        `# ${genName} via external cli-sep`
      );
    });

    // Regression test for https://github.com/vercel/turborepo/issues/11882
    it.concurrent("resolves packages from ancestor node_modules for nested sub-generators", async () => {
      const genName = "sub-gen-import-test";
      const projectDir = path.join(tmpDir, "sub-gen-import");
      createProject(projectDir, {
        type: "commonjs",
        configFile: "config.ts",
        configContent: TS_CONFIG_WITH_SUB_GENERATOR(genName),
        generatorPkgType: "commonjs"
      });
      const subGenDir = path.join(projectDir, "turbo", "generators", "sub-gen");
      fs.mkdirSync(subGenDir, { recursive: true });
      fs.writeFileSync(
        path.join(subGenDir, "generator.ts"),
        TS_SUB_GENERATOR(genName)
      );
      createFakePackage(
        projectDir,
        "test-external-pkg",
        'module.exports.helper = function(name) { return name + " via external"; };'
      );

      await runAsync(
        [
          "raw",
          "run",
          "--json",
          JSON.stringify({ root: projectDir, generator_name: genName })
        ],
        { cwd: projectDir }
      );

      const outFile = path.join(projectDir, "out", `${genName}.md`);
      expect(fs.readFileSync(outFile, "utf-8")).toBe(
        `# ${genName} via external`
      );
    });
  });

  describe("workspace-relative cwd and argv invocation", () => {
    it.concurrent("runs a workspace generator from a nested workspace cwd and forwards --args", async () => {
      const projectDir = path.join(tmpDir, "nested-workspace-run");
      const appDir = path.join(projectDir, "packages", "app");
      fs.mkdirSync(path.join(appDir, "turbo", "generators"), {
        recursive: true
      });
      fs.writeFileSync(
        path.join(projectDir, "package.json"),
        JSON.stringify({
          name: "nested-run-repo",
          private: true,
          packageManager: "npm@10.9.0",
          workspaces: ["packages/*"]
        })
      );
      fs.writeFileSync(path.join(projectDir, "turbo.json"), "{}");
      fs.writeFileSync(
        path.join(projectDir, "package-lock.json"),
        '{"lockfileVersion":3}'
      );
      fs.writeFileSync(
        path.join(appDir, "package.json"),
        JSON.stringify({ name: "app", version: "1.0.0" })
      );
      fs.writeFileSync(
        path.join(appDir, "turbo", "generators", "config.ts"),
        TS_WORKSPACE_GENERATOR
      );

      await runAsync(["run", "app/component", "--args", "Button", "ui"], {
        cwd: appDir
      });

      const generated = fs.readFileSync(
        path.join(appDir, "src", "ui", "Button.txt"),
        "utf-8"
      );
      const realProjectDir = fs.realpathSync(projectDir);
      const realAppDir = fs.realpathSync(appDir);
      expect(generated).toBe(
        [
          `cwd=${realAppDir}`,
          `root=${realProjectDir}`,
          `workspace=${realAppDir}`,
          "name=Button"
        ].join("\n")
      );
    });
  });

  describe("SIGINT handling", () => {
    it("exits cleanly on SIGINT without ExitPromptError stack trace", (done) => {
      const projectDir = path.join(tmpDir, "sigint-test");
      createProject(projectDir, {
        type: "commonjs",
        configFile: "config.ts",
        configContent: TS_CONFIG("sigint-gen"),
        generatorPkgType: "commonjs"
      });

      const child = spawn(process.execPath, [CLI, "run"], {
        cwd: projectDir,
        stdio: ["pipe", "pipe", "pipe"],
        env: { ...process.env }
      });

      let stdout = "";
      let stderr = "";
      let killed = false;
      const sendSigint = () => {
        if (!killed) {
          killed = true;
          child.kill("SIGINT");
        }
      };

      const fallbackTimer = setTimeout(sendSigint, 2000);

      child.stdout.on("data", (data: Buffer) => {
        stdout += data.toString();
        if (stdout.includes("Select generator to run")) {
          clearTimeout(fallbackTimer);
          sendSigint();
        }
      });

      child.stderr.on("data", (data: Buffer) => {
        stderr += data.toString();
      });

      child.on("close", () => {
        clearTimeout(fallbackTimer);
        expect(stderr).not.toContain("ExitPromptError");
        expect(stderr).not.toContain("Unexpected error");
        done();
      });
    });
  });

  describe("raw command (Rust CLI handoff)", () => {
    it("raw workspace creates files at a workspace-relative destination", () => {
      const projectDir = path.join(tmpDir, "raw-workspace-handoff");
      const packagesDir = path.join(projectDir, "packages");
      const existingDir = path.join(packagesDir, "existing");
      fs.mkdirSync(existingDir, { recursive: true });
      fs.writeFileSync(
        path.join(projectDir, "package.json"),
        JSON.stringify({
          name: "raw-workspace-repo",
          private: true,
          packageManager: "npm@10.9.0",
          workspaces: ["packages/*"]
        })
      );
      fs.writeFileSync(path.join(projectDir, "turbo.json"), "{}");
      fs.writeFileSync(
        path.join(projectDir, "package-lock.json"),
        '{"lockfileVersion":3}'
      );
      fs.writeFileSync(
        path.join(existingDir, "package.json"),
        JSON.stringify({ name: "existing", version: "1.0.0" })
      );

      runSync(
        [
          "raw",
          "workspace",
          "--json",
          JSON.stringify({
            root: projectDir,
            type: "package",
            name: "created-pkg",
            destination: "created-pkg",
            empty: true
          })
        ],
        { cwd: packagesDir, input: "n\n" }
      );

      const destDir = path.join(packagesDir, "created-pkg");
      const pkgJson = JSON.parse(
        fs.readFileSync(path.join(destDir, "package.json"), "utf-8")
      ) as { name: string; private: boolean };
      expect(pkgJson.name).toBe("created-pkg");
      expect(pkgJson.private).toBe(true);
      expect(fs.readFileSync(path.join(destDir, "README.md"), "utf-8")).toBe(
        "# `created-pkg`"
      );
    });

    it.concurrent("raw run uses the repo description instead of resolving the repository", async () => {
      const payloadDir = path.join(tmpDir, "raw-payload");
      const genDir = path.join(payloadDir, "turbo", "generators");
      fs.mkdirSync(genDir, { recursive: true });
      fs.writeFileSync(path.join(payloadDir, "turbo.json"), "{}");
      fs.writeFileSync(
        path.join(genDir, "config.js"),
        JS_CJS_CONFIG("payload-generator")
      );

      await runAsync(
        [
          "raw",
          "run",
          "--json",
          JSON.stringify({
            root: payloadDir,
            generator_name: "payload-generator",
            repo_description: {
              root: payloadDir,
              packageManager: {
                name: "npm",
                variant: "npm",
                lockfile: "package-lock.json",
                registryCommand: { executable: "npx", args: ["--yes"] }
              },
              globs: ["packages/*"],
              packages: []
            }
          })
        ],
        { cwd: payloadDir }
      );

      const outFile = path.join(payloadDir, "out", "payload-generator.md");
      expect(fs.existsSync(outFile)).toBe(true);
      expect(fs.readFileSync(outFile, "utf-8")).toContain(
        "# payload-generator"
      );
    });
  });
});
