import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {
  describe,
  test,
  expect,
  beforeEach,
  afterEach,
  jest
} from "@jest/globals";
import execa from "execa";
import {
  getAvailablePackageManagers,
  getPackageManagersBinPaths
} from "../src/managers";

// Mock dependencies
jest.mock("execa");
jest.mock("node:os");

const mockExeca = jest.mocked(execa);
const mockOs = os as jest.Mocked<typeof os>;
const realOs = jest.requireActual<typeof import("node:os")>("node:os");
const MISSING_PROJECT_ROOT = path.join(
  realOs.tmpdir(),
  "turbo-managers-missing"
);

const tempDirs: Array<string> = [];

function createProject(files: Record<string, string>) {
  const projectRoot = fs.mkdtempSync(
    path.join(realOs.tmpdir(), "turbo-managers-")
  );
  tempDirs.push(projectRoot);

  for (const [filePath, content] of Object.entries(files)) {
    const absolutePath = path.join(projectRoot, filePath);
    fs.mkdirSync(path.dirname(absolutePath), { recursive: true });
    fs.writeFileSync(absolutePath, content);
  }

  return projectRoot;
}

describe("managers", () => {
  beforeEach(() => {
    jest.clearAllMocks();
    mockOs.tmpdir.mockReturnValue("/tmp");
  });

  afterEach(() => {
    for (const tempDir of tempDirs.splice(0)) {
      fs.rmSync(tempDir, { recursive: true, force: true });
    }
  });

  describe("getAvailablePackageManagers", () => {
    test("should return all available package managers", async () => {
      mockExeca
        .mockResolvedValueOnce({ stdout: "1.22.19" } as any) // yarn
        .mockResolvedValueOnce({ stdout: "9.5.0" } as any) // npm
        .mockResolvedValueOnce({ stdout: "8.6.7" } as any) // pnpm
        .mockResolvedValueOnce({ stdout: "1.0.0" } as any) // bun
        .mockResolvedValueOnce({ stdout: "0.1.0" } as any) // nub
        .mockResolvedValueOnce({ stdout: "0.1.0" } as any) // aube
        .mockResolvedValueOnce({ stdout: "1.9.0" } as any); // vlt

      const result = await getAvailablePackageManagers({
        projectRoot: MISSING_PROJECT_ROOT
      });

      expect(result).toEqual({
        yarn: "1.22.19",
        npm: "9.5.0",
        pnpm: "8.6.7",
        bun: "1.0.0",
        nub: "0.1.0",
        aube: "0.1.0",
        vlt: "1.9.0"
      });
    });

    test("should parse package manager versions from verbose output", async () => {
      mockExeca
        .mockResolvedValueOnce({ stdout: "1.22.19" } as any) // yarn
        .mockResolvedValueOnce({ stdout: "9.5.0" } as any) // npm
        .mockResolvedValueOnce({ stdout: "8.6.7" } as any) // pnpm
        .mockResolvedValueOnce({ stdout: "1.0.0" } as any) // bun
        .mockResolvedValueOnce({ stdout: "0.1.0" } as any) // nub
        .mockResolvedValueOnce({
          stdout: "1.25.1 macos-arm64 (2026-06-30)"
        } as any) // aube
        .mockResolvedValueOnce({ stdout: "1.9.0" } as any); // vlt

      const result = await getAvailablePackageManagers({
        projectRoot: MISSING_PROJECT_ROOT
      });

      expect(result.aube).toBe("1.25.1");
    });

    test("should return undefined for unavailable package managers", async () => {
      mockExeca
        .mockResolvedValueOnce({ stdout: "1.22.19" } as any) // yarn
        .mockRejectedValueOnce(new Error("npm not found")) // npm
        .mockResolvedValueOnce({ stdout: "8.6.7" } as any) // pnpm
        .mockRejectedValueOnce(new Error("bun not found")) // bun
        .mockRejectedValueOnce(new Error("nub not found")) // nub
        .mockRejectedValueOnce(new Error("aube not found")) // aube
        .mockRejectedValueOnce(new Error("vlt not found")); // vlt

      const result = await getAvailablePackageManagers({
        projectRoot: MISSING_PROJECT_ROOT
      });

      expect(result).toEqual({
        yarn: "1.22.19",
        npm: undefined,
        pnpm: "8.6.7",
        bun: undefined,
        nub: undefined,
        aube: undefined,
        vlt: undefined
      });
    });

    test("should infer project yarn version from packageManager", async () => {
      const projectRoot = createProject({
        "package.json": JSON.stringify({ packageManager: "yarn@4.5.1" })
      });
      mockExeca
        .mockResolvedValueOnce({ stdout: "9.5.0" } as any) // npm
        .mockResolvedValueOnce({ stdout: "8.6.7" } as any) // pnpm
        .mockResolvedValueOnce({ stdout: "1.0.0" } as any) // bun
        .mockResolvedValueOnce({ stdout: "0.1.0" } as any) // nub
        .mockResolvedValueOnce({ stdout: "0.1.0" } as any) // aube
        .mockResolvedValueOnce({ stdout: "1.9.0" } as any); // vlt

      const result = await getAvailablePackageManagers({ projectRoot });

      expect(result).toEqual({
        yarn: "4.5.1",
        npm: "9.5.0",
        pnpm: "8.6.7",
        bun: "1.0.0",
        nub: "0.1.0",
        aube: "0.1.0",
        vlt: "1.9.0"
      });
      expect(mockExeca.mock.calls.map(([command]) => command)).toEqual([
        "npm",
        "pnpm",
        "bun",
        "nub",
        "aube",
        "vlt"
      ]);
    });

    test("should infer project yarn version from conventional yarnPath", async () => {
      const projectRoot = createProject({
        ".yarnrc.yml": "yarnPath: .yarn/releases/yarn-3.2.1.cjs\n"
      });
      mockExeca
        .mockResolvedValueOnce({ stdout: "9.5.0" } as any) // npm
        .mockResolvedValueOnce({ stdout: "8.6.7" } as any) // pnpm
        .mockResolvedValueOnce({ stdout: "1.0.0" } as any) // bun
        .mockResolvedValueOnce({ stdout: "0.1.0" } as any) // nub
        .mockResolvedValueOnce({ stdout: "0.1.0" } as any) // aube
        .mockResolvedValueOnce({ stdout: "1.9.0" } as any); // vlt

      const result = await getAvailablePackageManagers({ projectRoot });

      expect(result.yarn).toBe("3.2.1");
      expect(mockExeca.mock.calls.map(([command]) => command)).toEqual([
        "npm",
        "pnpm",
        "bun",
        "nub",
        "aube",
        "vlt"
      ]);
    });

    test("should not execute or fall back when yarnPath is custom", async () => {
      const projectRoot = createProject({
        ".yarnrc.yml": "yarnPath: ./scripts/yarn.cjs\n"
      });
      mockExeca
        .mockResolvedValueOnce({ stdout: "9.5.0" } as any) // npm
        .mockResolvedValueOnce({ stdout: "8.6.7" } as any) // pnpm
        .mockResolvedValueOnce({ stdout: "1.0.0" } as any) // bun
        .mockResolvedValueOnce({ stdout: "0.1.0" } as any) // nub
        .mockResolvedValueOnce({ stdout: "0.1.0" } as any) // aube
        .mockResolvedValueOnce({ stdout: "1.9.0" } as any); // vlt

      const result = await getAvailablePackageManagers({ projectRoot });

      expect(result.yarn).toBeUndefined();
      expect(mockExeca.mock.calls.map(([command]) => command)).toEqual([
        "npm",
        "pnpm",
        "bun",
        "nub",
        "aube",
        "vlt"
      ]);
    });
  });

  describe("getPackageManagersBinPaths", () => {
    test("should return bin paths for all package managers", async () => {
      mockExeca
        .mockResolvedValueOnce({ stdout: "3.2.1" } as any) // yarn version (berry)
        .mockResolvedValueOnce({ stdout: "/usr/local/bin" } as any) // npm prefix
        .mockResolvedValueOnce({ stdout: "/usr/local/pnpm" } as any) // pnpm bin
        .mockResolvedValueOnce({ stdout: "/usr/local/bun" } as any) // bun bin
        .mockResolvedValueOnce({ stdout: "/usr/local/bin/nub" } as any) // nub bin
        .mockResolvedValueOnce({ stdout: "/usr/local/bin/aube" } as any) // aube bin
        .mockResolvedValueOnce({ stdout: '"/usr/local/vlt/global"' } as any); // vlt global dir

      const result = await getPackageManagersBinPaths({
        projectRoot: MISSING_PROJECT_ROOT
      });

      expect(result).toEqual({
        yarn: ".yarn/releases/yarn-3.2.1.cjs",
        npm: "/usr/local/bin",
        pnpm: "/usr/local/pnpm",
        bun: "/usr/local/bun",
        nub: "/usr/local/bin",
        aube: "/usr/local/bin",
        vlt: "/usr/local/vlt/global"
      });
    });

    test("should handle yarn v1 global bin path", async () => {
      mockExeca.mockImplementation(((
        command: string,
        args?: readonly string[]
      ) => {
        if (command === "yarnpkg") {
          return Promise.resolve({ stdout: "1.22.19" } as any);
        }
        if (command === "yarn" && args?.[0] === "global") {
          return Promise.resolve({ stdout: "/usr/local/yarn" } as any);
        }
        if (command === "npm") {
          return Promise.resolve({ stdout: "/usr/local/bin" } as any);
        }
        if (command === "pnpm") {
          return Promise.resolve({ stdout: "/usr/local/pnpm" } as any);
        }
        if (command === "bun") {
          return Promise.resolve({ stdout: "/usr/local/bun" } as any);
        }
        if (command === "which" && args?.[0] === "nub") {
          return Promise.resolve({ stdout: "/usr/local/bin/nub" } as any);
        }
        if (command === "which" && args?.[0] === "aube") {
          return Promise.resolve({ stdout: "/usr/local/bin/aube" } as any);
        }
        if (command === "vlt") {
          return Promise.resolve({ stdout: '"/usr/local/vlt/global"' } as any);
        }
        return Promise.reject(new Error(`${command} not found`));
      }) as typeof execa);

      const result = await getPackageManagersBinPaths({
        projectRoot: MISSING_PROJECT_ROOT
      });

      expect(result.yarn).toBe("/usr/local/yarn");
      expect(result.npm).toBe("/usr/local/bin");
      expect(result.pnpm).toBe("/usr/local/pnpm");
      expect(result.bun).toBe("/usr/local/bun");
      expect(result.nub).toBe("/usr/local/bin");
      expect(result.aube).toBe("/usr/local/bin");
      expect(result.vlt).toBe("/usr/local/vlt/global");
    });

    test("should return undefined for failed package manager checks", async () => {
      mockExeca
        .mockRejectedValueOnce(new Error("yarn not found")) // yarn
        .mockRejectedValueOnce(new Error("npm not found")) // npm
        .mockResolvedValueOnce({ stdout: "/usr/local/pnpm" } as any) // pnpm
        .mockRejectedValueOnce(new Error("bun not found")) // bun
        .mockRejectedValueOnce(new Error("nub not found")) // nub
        .mockRejectedValueOnce(new Error("aube not found")) // aube
        .mockRejectedValueOnce(new Error("vlt not found")); // vlt

      const result = await getPackageManagersBinPaths({
        projectRoot: MISSING_PROJECT_ROOT
      });

      expect(result).toEqual({
        yarn: undefined,
        npm: undefined,
        pnpm: "/usr/local/pnpm",
        bun: undefined,
        nub: undefined,
        aube: undefined,
        vlt: undefined
      });
    });

    test("should call execa with correct commands for bin paths", async () => {
      mockExeca.mockResolvedValue({ stdout: "1.0.0" } as any);

      await getPackageManagersBinPaths({ projectRoot: MISSING_PROJECT_ROOT });

      expect(mockExeca).toHaveBeenCalledWith("yarnpkg", ["--version"], {
        cwd: "/tmp",
        env: { COREPACK_ENABLE_STRICT: "0" },
        timeout: 5000
      });

      expect(mockExeca).toHaveBeenCalledWith(
        "npm",
        ["config", "get", "prefix"],
        {
          cwd: "/tmp",
          env: { COREPACK_ENABLE_STRICT: "0" },
          timeout: 5000
        }
      );
      expect(mockExeca).toHaveBeenCalledWith("pnpm", ["bin", "--global"], {
        cwd: "/tmp",
        env: { COREPACK_ENABLE_STRICT: "0" },
        timeout: 5000
      });
      expect(mockExeca).toHaveBeenCalledWith("bun", ["pm", "--g", "bin"], {
        cwd: "/tmp",
        env: { COREPACK_ENABLE_STRICT: "0" },
        timeout: 5000
      });
      expect(mockExeca).toHaveBeenCalledWith("which", ["nub"], {
        cwd: "/tmp",
        env: { COREPACK_ENABLE_STRICT: "0" },
        timeout: 5000
      });
      expect(mockExeca).toHaveBeenCalledWith("which", ["aube"], {
        cwd: "/tmp",
        env: { COREPACK_ENABLE_STRICT: "0" },
        timeout: 5000
      });
      expect(mockExeca).toHaveBeenCalledWith(
        "vlt",
        ["config", "get", "global-dir"],
        {
          cwd: "/tmp",
          env: { COREPACK_ENABLE_STRICT: "0" },
          timeout: 5000
        }
      );
    });

    test.each([{ output: "/usr/local/vlt/global" }, { output: "null" }])(
      "should return undefined when vlt prints $output for its global dir",
      async ({ output }) => {
        mockExeca.mockImplementation(((command: string) => {
          if (command === "vlt") {
            return Promise.resolve({ stdout: output } as any);
          }
          return Promise.reject(new Error(`${command} not found`));
        }) as typeof execa);

        const result = await getPackageManagersBinPaths({
          projectRoot: MISSING_PROJECT_ROOT
        });

        expect(result.vlt).toBeUndefined();
      }
    );

    test("should infer yarn berry bin path without executing yarn", async () => {
      const projectRoot = createProject({
        "package.json": JSON.stringify({ packageManager: "yarn@4.5.1" })
      });
      mockExeca
        .mockResolvedValueOnce({ stdout: "/usr/local/bin" } as any) // npm prefix
        .mockResolvedValueOnce({ stdout: "/usr/local/pnpm" } as any) // pnpm bin
        .mockResolvedValueOnce({ stdout: "/usr/local/bun" } as any) // bun bin
        .mockResolvedValueOnce({ stdout: "/usr/local/bin/nub" } as any) // nub bin
        .mockResolvedValueOnce({ stdout: "/usr/local/bin/aube" } as any) // aube bin
        .mockResolvedValueOnce({ stdout: '"/usr/local/vlt/global"' } as any); // vlt global dir

      const result = await getPackageManagersBinPaths({ projectRoot });

      expect(result).toEqual({
        yarn: ".yarn/releases/yarn-4.5.1.cjs",
        npm: "/usr/local/bin",
        pnpm: "/usr/local/pnpm",
        bun: "/usr/local/bun",
        nub: "/usr/local/bin",
        aube: "/usr/local/bin",
        vlt: "/usr/local/vlt/global"
      });
      expect(mockExeca.mock.calls.map(([command]) => command)).toEqual([
        "npm",
        "pnpm",
        "bun",
        "which",
        "which",
        "vlt"
      ]);
    });
  });
});
