import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {
  describe,
  it,
  expect,
  jest,
  beforeAll,
  afterAll,
  beforeEach,
  afterEach
} from "@jest/globals";
import type { PackageJson } from "@turbo/utils/types";
import * as logger from "@turbo/utils/logger";
import { createProject } from "@turbo/utils/create-project";
import { confirm, checkbox } from "@inquirer/prompts";
import { workspace } from "../src/commands/workspace";

jest.mock("@inquirer/prompts", () => {
  class Separator {
    separator: string;
    constructor(separator = "---") {
      this.separator = separator;
    }
  }
  return {
    confirm: jest.fn(),
    checkbox: jest.fn(),
    input: jest.fn(),
    select: jest.fn(),
    Separator
  };
});

jest.mock("@turbo/utils/create-project", () => ({
  createProject: jest.fn()
}));

jest.mock("@turbo/utils/logger", () => ({
  log: jest.fn(),
  info: jest.fn(),
  warn: jest.fn(),
  dimmed: jest.fn(),
  error: jest.fn(),
  turboLoader: jest.fn(() => ({ start: jest.fn(), stop: jest.fn() })),
  turboGradient: jest.fn((s: string) => s)
}));

const mockedConfirm = jest.mocked(confirm);
const mockedCheckbox = jest.mocked(checkbox);
const mockedCreateProject = jest.mocked(createProject);

function writeJson(filePath: string, data: unknown) {
  fs.mkdirSync(path.dirname(filePath), { recursive: true });
  fs.writeFileSync(filePath, JSON.stringify(data, null, 2));
}

function createMonorepo(
  root: string,
  workspaces: Record<
    string,
    { packageJson: PackageJson; files?: Record<string, string> }
  >
) {
  fs.mkdirSync(root, { recursive: true });
  writeJson(path.join(root, "package.json"), {
    name: "test-monorepo",
    private: true,
    packageManager: "pnpm@9.12.3"
  });
  fs.writeFileSync(
    path.join(root, "pnpm-lock.yaml"),
    "lockfileVersion: '9.0'\n"
  );
  fs.writeFileSync(
    path.join(root, "pnpm-workspace.yaml"),
    "packages:\n  - packages/*\n"
  );
  writeJson(path.join(root, "turbo.json"), {});

  for (const [relPath, spec] of Object.entries(workspaces)) {
    const wsDir = path.join(root, relPath);
    writeJson(path.join(wsDir, "package.json"), spec.packageJson);
    for (const [fileRel, content] of Object.entries(spec.files ?? {})) {
      const target = path.join(wsDir, fileRel);
      fs.mkdirSync(path.dirname(target), { recursive: true });
      fs.writeFileSync(target, content);
    }
  }
}

function selectWorkspaceDependencies(
  selections: Partial<
    Record<
      | "dependencies"
      | "devDependencies"
      | "peerDependencies"
      | "optionalDependencies",
      Array<string>
    >
  >
) {
  const groups = Object.keys(selections);
  if (groups.length === 0) {
    mockedConfirm.mockResolvedValueOnce(false);
    return;
  }

  mockedConfirm.mockResolvedValueOnce(true);
  mockedCheckbox.mockResolvedValueOnce(groups);
  for (const group of groups) {
    mockedCheckbox.mockResolvedValueOnce(
      selections[group as keyof typeof selections] ?? []
    );
  }
}

describe("workspace generators", () => {
  let tmpRoot: string;
  let originalCwd: string;

  beforeAll(() => {
    tmpRoot = fs.realpathSync(
      fs.mkdtempSync(path.join(os.tmpdir(), "turbo-gen-generators-"))
    );
  });

  beforeEach(() => {
    originalCwd = process.cwd();
    jest.clearAllMocks();
  });

  afterEach(() => {
    process.chdir(originalCwd);
  });

  afterAll(() => {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  });

  describe("empty generator", () => {
    it("scaffolds package.json and README.md at a workspace-relative destination from a nested cwd", async () => {
      const repoRoot = path.join(tmpRoot, "empty-relative-cwd");
      createMonorepo(repoRoot, {
        "packages/utils": {
          packageJson: { name: "@repo/utils", version: "1.0.0" }
        },
        "packages/tsconfig": {
          packageJson: { name: "@repo/tsconfig", version: "1.0.0" }
        }
      });

      selectWorkspaceDependencies({
        dependencies: ["@repo/utils"],
        devDependencies: ["@repo/tsconfig"]
      });

      process.chdir(path.join(repoRoot, "packages"));

      await workspace({
        empty: true,
        copy: false,
        type: "package",
        name: "new-pkg",
        destination: "new-pkg",
        showAllDependencies: false
      });

      const destDir = path.join(repoRoot, "packages", "new-pkg");
      const written = JSON.parse(
        fs.readFileSync(path.join(destDir, "package.json"), "utf8")
      ) as PackageJson;

      expect(written).toEqual({
        name: "new-pkg",
        version: "0.0.0",
        private: true,
        scripts: {
          dev: "echo 'Add dev script here'",
          build: "echo 'Add build script here'",
          test: "echo 'Add test script here'",
          lint: "echo 'Add lint script here'"
        },
        dependencies: {
          "@repo/utils": "workspace:*"
        },
        devDependencies: {
          "@repo/tsconfig": "workspace:*"
        }
      });
      expect(fs.readFileSync(path.join(destDir, "README.md"), "utf8")).toBe(
        "# `new-pkg`"
      );
    });
  });

  describe("copy generator (internal workspace)", () => {
    it("copies workspace files excluding node_modules and merges selected deps with source deps", async () => {
      const repoRoot = path.join(tmpRoot, "copy-internal-merge");
      const sourcePkg: PackageJson = {
        name: "source-pkg",
        version: "1.0.0",
        dependencies: {
          react: "^18.0.0",
          "shared-lib": "^1.0.0"
        },
        devDependencies: {
          typescript: "^5.0.0"
        }
      };

      createMonorepo(repoRoot, {
        "packages/source-pkg": {
          packageJson: sourcePkg,
          files: {
            "src/index.ts": "export const value = 1;\n",
            "node_modules/ignored-dep/index.js": "module.exports = {};\n"
          }
        },
        "packages/utils": {
          packageJson: { name: "@repo/utils", version: "1.0.0" }
        }
      });

      selectWorkspaceDependencies({
        dependencies: ["@repo/utils"]
      });

      process.chdir(repoRoot);

      await workspace({
        empty: false,
        copy: "source-pkg",
        type: "package",
        name: "new-pkg",
        destination: "packages/new-pkg",
        showAllDependencies: false
      });

      const destDir = path.join(repoRoot, "packages", "new-pkg");
      expect(
        fs.readFileSync(path.join(destDir, "src", "index.ts"), "utf8")
      ).toBe("export const value = 1;\n");
      expect(fs.existsSync(path.join(destDir, "node_modules"))).toBe(false);

      const written = JSON.parse(
        fs.readFileSync(path.join(destDir, "package.json"), "utf8")
      ) as PackageJson;
      expect(written).toEqual({
        name: "new-pkg",
        version: "1.0.0",
        dependencies: {
          react: "^18.0.0",
          "shared-lib": "^1.0.0",
          "@repo/utils": "workspace:*"
        },
        devDependencies: {
          typescript: "^5.0.0"
        }
      });

      const sourceAfter = JSON.parse(
        fs.readFileSync(
          path.join(repoRoot, "packages", "source-pkg", "package.json"),
          "utf8"
        )
      ) as PackageJson;
      expect(sourceAfter).toEqual(sourcePkg);
    });

    it("adds selected deps when the source workspace has no pre-existing dependency group", async () => {
      const repoRoot = path.join(tmpRoot, "copy-internal-no-deps");
      createMonorepo(repoRoot, {
        "packages/source-pkg": {
          packageJson: {
            name: "source-pkg",
            version: "1.0.0"
          }
        },
        "packages/ui": {
          packageJson: { name: "@repo/ui", version: "1.0.0" }
        }
      });

      selectWorkspaceDependencies({
        dependencies: ["@repo/ui"]
      });

      process.chdir(repoRoot);

      await workspace({
        empty: false,
        copy: "source-pkg",
        type: "package",
        name: "new-pkg",
        destination: "packages/new-pkg",
        showAllDependencies: false
      });

      const written = JSON.parse(
        fs.readFileSync(
          path.join(repoRoot, "packages", "new-pkg", "package.json"),
          "utf8"
        )
      ) as PackageJson;
      expect(written.name).toBe("new-pkg");
      expect(written.dependencies).toEqual({ "@repo/ui": "workspace:*" });
    });
  });

  describe("copy generator (external example)", () => {
    const exampleUrl =
      "https://github.com/vercel/turborepo/tree/main/examples/basic";

    function stubDownloadedFiles(files: Record<string, string | undefined>) {
      mockedCreateProject.mockImplementation(async ({ appPath }) => {
        fs.mkdirSync(appPath, { recursive: true });
        for (const [relPath, content] of Object.entries(files)) {
          if (content === undefined) {
            continue;
          }
          const target = path.join(appPath, relPath);
          fs.mkdirSync(path.dirname(target), { recursive: true });
          fs.writeFileSync(target, content);
        }
        return {
          cdPath: appPath,
          hasPackageJson: files["package.json"] !== undefined,
          availableScripts: []
        };
      });
    }

    it("overrides downloaded template deps with user-selected workspace deps at the same key", async () => {
      const repoRoot = path.join(tmpRoot, "copy-external-override");
      createMonorepo(repoRoot, {
        "packages/shared-lib": {
          packageJson: { name: "shared-lib", version: "1.0.0" }
        }
      });

      selectWorkspaceDependencies({
        dependencies: ["shared-lib"]
      });

      stubDownloadedFiles({
        "package.json": JSON.stringify({
          name: "example",
          version: "1.0.0",
          dependencies: {
            "shared-lib": "^1.0.0",
            lodash: "^4.0.0"
          }
        })
      });

      process.chdir(repoRoot);

      await workspace({
        empty: false,
        copy: exampleUrl,
        examplePath: "packages/example-pkg",
        type: "package",
        name: "new-pkg",
        destination: "packages/new-pkg",
        showAllDependencies: false
      });

      const destDir = path.join(repoRoot, "packages", "new-pkg");
      expect(mockedCreateProject).toHaveBeenCalledWith({
        appPath: destDir,
        example: exampleUrl,
        examplePath: "packages/example-pkg"
      });

      const written = JSON.parse(
        fs.readFileSync(path.join(destDir, "package.json"), "utf8")
      ) as PackageJson;
      expect(written.name).toBe("new-pkg");
      expect(written.dependencies).toEqual({
        "shared-lib": "workspace:*",
        lodash: "^4.0.0"
      });
    });

    it.each([
      {
        label: "vlt.json declares workspaces as a glob",
        files: {
          "package.json": JSON.stringify({ name: "example", version: "1.0.0" }),
          "vlt.json": JSON.stringify({ workspaces: "packages/*" })
        },
        expectedError:
          "New workspace root detected - unexpected 'workspaces' field in vlt.json"
      },
      {
        label: "vlt.json declares workspaces as a list of globs",
        files: {
          "package.json": JSON.stringify({ name: "example", version: "1.0.0" }),
          "vlt.json": JSON.stringify({ workspaces: ["apps/*", "packages/*"] })
        },
        expectedError:
          "New workspace root detected - unexpected 'workspaces' field in vlt.json"
      },
      {
        label: "vlt.json declares workspaces as named groups",
        files: {
          "package.json": JSON.stringify({ name: "example", version: "1.0.0" }),
          "vlt.json": JSON.stringify({ workspaces: { apps: "apps/*" } })
        },
        expectedError:
          "New workspace root detected - unexpected 'workspaces' field in vlt.json"
      },
      {
        label: "package.json declares workspaces",
        files: {
          "package.json": JSON.stringify({
            name: "example",
            version: "1.0.0",
            workspaces: ["packages/*"]
          })
        },
        expectedError:
          "New workspace root detected - unexpected 'workspaces' field in package.json"
      },
      {
        label: "pnpm-workspace.yaml is present",
        files: {
          "package.json": JSON.stringify({ name: "example", version: "1.0.0" }),
          "pnpm-workspace.yaml": "packages:\n  - packages/*\n"
        },
        expectedError:
          "New workspace root detected - unexpected pnpm-workspace.yaml"
      },
      {
        label: "package.json is missing",
        files: {
          "README.md": "# missing manifest\n"
        },
        expectedError: "New workspace is missing a package.json file"
      }
    ])(
      "rolls back the destination directory when $label",
      async ({ label, files, expectedError }) => {
        const slug = label.replace(/[^a-z0-9]+/gi, "-").toLowerCase();
        const repoRoot = path.join(tmpRoot, `rollback-${slug}`);
        createMonorepo(repoRoot, {
          "packages/existing": {
            packageJson: { name: "existing", version: "1.0.0" }
          }
        });

        selectWorkspaceDependencies({});
        stubDownloadedFiles(files);
        process.chdir(repoRoot);

        await workspace({
          empty: false,
          copy: exampleUrl,
          type: "package",
          name: "new-pkg",
          destination: "packages/new-pkg",
          showAllDependencies: false
        });

        const destDir = path.join(repoRoot, "packages", "new-pkg");
        expect(logger.error).toHaveBeenCalledWith(expectedError);
        expect(fs.existsSync(destDir)).toBe(false);
      }
    );

    it("keeps a downloaded workspace whose vlt.json has no workspaces field", async () => {
      const repoRoot = path.join(tmpRoot, "keep-non-root-vlt");
      createMonorepo(repoRoot, {
        "packages/existing": {
          packageJson: { name: "existing", version: "1.0.0" }
        }
      });

      selectWorkspaceDependencies({});
      stubDownloadedFiles({
        "package.json": JSON.stringify({ name: "example", version: "1.0.0" }),
        "vlt.json": JSON.stringify({
          registries: { custom: "https://registry.example.com" }
        })
      });
      process.chdir(repoRoot);

      await workspace({
        empty: false,
        copy: exampleUrl,
        type: "package",
        name: "new-pkg",
        destination: "packages/new-pkg",
        showAllDependencies: false
      });

      const destDir = path.join(repoRoot, "packages", "new-pkg");
      expect(logger.error).not.toHaveBeenCalled();
      expect(fs.existsSync(path.join(destDir, "vlt.json"))).toBe(true);
      const written = JSON.parse(
        fs.readFileSync(path.join(destDir, "package.json"), "utf8")
      ) as PackageJson;
      expect(written.name).toBe("new-pkg");
    });
  });
});
