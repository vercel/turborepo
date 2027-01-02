import childProcess from "node:child_process";
import type { ExecFileSyncOptions } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { PassThrough, Readable } from "node:stream";
import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  jest
} from "@jest/globals";
import { spyConsole } from "@turbo/test-utils";
import * as tar from "tar";
import { createProject, DownloadError } from "../src/create-project";

class ProcessExitError extends Error {
  code: number | undefined;
  constructor(code?: number) {
    super(`process.exit(${code})`);
    this.code = code;
  }
}

function writeTree(root: string, files: Record<string, string>) {
  for (const [relativePath, content] of Object.entries(files)) {
    const fullPath = join(root, relativePath);
    mkdirSync(dirname(fullPath), { recursive: true });
    writeFileSync(fullPath, content, "utf8");
  }
}

function createTarballStream(
  sourceParent: string,
  rootFolder: string,
  files: Record<string, string>
): ReadableStream<Uint8Array> {
  const tarSourceDir = join(sourceParent, rootFolder);
  mkdirSync(tarSourceDir, { recursive: true });
  writeTree(tarSourceDir, files);

  const passThrough = new PassThrough();
  tar.create({ gzip: true, cwd: sourceParent }, [rootFolder]).pipe(passThrough);

  return Readable.toWeb(
    Readable.from(passThrough)
  ) as ReadableStream<Uint8Array>;
}

describe("createProject", () => {
  const mockConsole = spyConsole();
  const originalFetch = global.fetch;
  let originalCwd: string;
  let baseDir: string;
  let exitSpy: jest.SpiedFunction<typeof process.exit>;
  let mockExecFileSync: jest.SpiedFunction<typeof childProcess.execFileSync>;

  beforeEach(() => {
    originalCwd = process.cwd();
    baseDir = realpathSync(mkdtempSync(join(tmpdir(), "create-project-test-")));
    mockExecFileSync = jest
      .spyOn(childProcess, "execFileSync")
      .mockImplementation(() => {
        throw new Error("Unexpected execFileSync call");
      });
    global.fetch = jest.fn(() => {
      throw new Error("Unexpected network fetch");
    }) as typeof fetch;
    exitSpy = jest.spyOn(process, "exit").mockImplementation((code) => {
      throw new ProcessExitError(typeof code === "number" ? code : undefined);
    });
  });

  afterEach(() => {
    process.chdir(originalCwd);
    global.fetch = originalFetch;
    exitSpy.mockRestore();
    mockExecFileSync.mockRestore();
    rmSync(baseDir, { recursive: true, force: true });
  });

  function stubSparseClone(exampleName: string, files: Record<string, string>) {
    let cloneTempDir = "";
    const gitCalls: Array<{
      command: string;
      args: Array<string>;
      cwd?: string;
    }> = [];

    mockExecFileSync.mockImplementation(
      (
        command: string,
        args?: ReadonlyArray<string> | ExecFileSyncOptions,
        options?: ExecFileSyncOptions
      ) => {
        const argList = Array.isArray(args) ? [...args] : [];
        const opts = Array.isArray(args) ? options : args;
        const cwd =
          opts &&
          typeof opts === "object" &&
          "cwd" in opts &&
          opts.cwd !== undefined
            ? String(opts.cwd)
            : undefined;
        gitCalls.push({ command: String(command), args: argList, cwd });

        if (argList[0] === "clone") {
          cloneTempDir = argList.at(-1) ?? "";
          mkdirSync(cloneTempDir, { recursive: true });
        } else if (argList[0] === "checkout") {
          writeTree(join(cloneTempDir, "examples", exampleName), files);
        }
        return Buffer.from("");
      }
    );

    return { gitCalls };
  }

  it("extracts the default example via sparse git checkout without fetching a tarball", async () => {
    process.chdir(baseDir);
    const appPath = join(baseDir, "my-app");
    const { gitCalls } = stubSparseClone("basic", {
      "package.json": `\uFEFF${JSON.stringify({
        name: "basic",
        scripts: {
          build: "turbo run build",
          dev: "turbo run dev",
          lint: "turbo run lint"
        }
      })}`,
      "turbo.json": '{"tasks":{"build":{}}}',
      "apps/web/package.json": '{"name":"web"}'
    });

    const result = await createProject({
      appPath,
      example: "basic",
      isDefaultExample: true
    });

    const expectedTempDir = join(appPath, ".turbo-clone-temp");
    expect(gitCalls).toEqual([
      {
        command: "git",
        args: [
          "clone",
          "--filter=blob:none",
          "--no-checkout",
          "--depth",
          "1",
          "--sparse",
          "https://github.com/vercel/turborepo.git",
          expectedTempDir
        ],
        cwd: undefined
      },
      {
        command: "git",
        args: ["sparse-checkout", "set", "examples/basic"],
        cwd: expectedTempDir
      },
      {
        command: "git",
        args: ["checkout"],
        cwd: expectedTempDir
      }
    ]);
    expect(global.fetch).not.toHaveBeenCalled();

    expect(result).toEqual({
      cdPath: "my-app",
      hasPackageJson: true,
      availableScripts: ["build", "dev", "lint"],
      repoInfo: undefined
    });
    expect(existsSync(expectedTempDir)).toBe(false);
    expect(readFileSync(join(appPath, "turbo.json"), "utf8")).toBe(
      '{"tasks":{"build":{}}}'
    );
    expect(readFileSync(join(appPath, "apps/web/package.json"), "utf8")).toBe(
      '{"name":"web"}'
    );
  });

  it("falls back to tarball extraction for the default example when sparse git fails", async () => {
    const appPath = join(baseDir, "fallback-app");
    const tarSource = join(baseDir, "tar-source");
    mockExecFileSync.mockImplementation(() => {
      throw new Error("git not installed");
    });

    const tarballBody = createTarballStream(tarSource, "turborepo-main", {
      "examples/basic/package.json": JSON.stringify({
        name: "basic",
        scripts: { build: "turbo run build" }
      }),
      "examples/basic/README.md": "# Basic\n",
      "examples/other/ignored.txt": "should not be extracted"
    });

    global.fetch = jest.fn(() =>
      Promise.resolve({ ok: true, body: tarballBody } as Response)
    ) as typeof fetch;

    const result = await createProject({
      appPath,
      example: "basic",
      isDefaultExample: true
    });

    expect(global.fetch).toHaveBeenCalledWith(
      "https://codeload.github.com/vercel/turborepo/tar.gz/main",
      expect.any(Object)
    );
    expect(result).toEqual({
      cdPath: appPath,
      hasPackageJson: true,
      availableScripts: ["build"],
      repoInfo: undefined
    });
    expect(readFileSync(join(appPath, "README.md"), "utf8")).toBe("# Basic\n");
    expect(existsSync(join(appPath, "ignored.txt"))).toBe(false);
    expect(existsSync(join(appPath, ".turbo-clone-temp"))).toBe(false);
  });

  it("extracts a named official example into the target directory", async () => {
    const appPath = join(baseDir, "tailwind-app");
    const tarSource = join(baseDir, "tar-source");
    const tarballBody = createTarballStream(tarSource, "turborepo-main", {
      "examples/with-tailwind/package.json": JSON.stringify({
        name: "with-tailwind",
        scripts: { dev: "turbo run dev", build: "turbo run build" }
      }),
      "examples/with-tailwind/apps/web/index.css": "@import 'tailwindcss';",
      "examples/basic/other.txt": "unrelated"
    });

    global.fetch = jest.fn((input: RequestInfo | URL) => {
      const url = String(input);
      if (
        url ===
        "https://api.github.com/repos/vercel/turborepo/contents/examples/with-tailwind"
      ) {
        return Promise.resolve({ ok: true } as Response);
      }
      if (url === "https://codeload.github.com/vercel/turborepo/tar.gz/main") {
        return Promise.resolve({ ok: true, body: tarballBody } as Response);
      }
      return Promise.reject(new Error(`Unexpected URL: ${url}`));
    }) as typeof fetch;

    const result = await createProject({
      appPath,
      example: "with-tailwind",
      isDefaultExample: false
    });

    expect(mockExecFileSync).not.toHaveBeenCalled();
    expect(result).toEqual({
      cdPath: appPath,
      hasPackageJson: true,
      availableScripts: ["dev", "build"],
      repoInfo: {
        username: "vercel",
        name: "turborepo",
        branch: "main",
        filePath: "examples/with-tailwind"
      }
    });
    expect(readFileSync(join(appPath, "apps/web/index.css"), "utf8")).toBe(
      "@import 'tailwindcss';"
    );
    expect(existsSync(join(appPath, "other.txt"))).toBe(false);
  });

  it("extracts a subdirectory from a custom GitHub repository URL", async () => {
    const appPath = join(baseDir, "custom-repo-app");
    const tarSource = join(baseDir, "tar-source");
    const tarballBody = createTarballStream(tarSource, "starter-release", {
      "templates/monorepo/package.json": JSON.stringify({
        name: "custom-monorepo",
        scripts: { test: "turbo run test" }
      }),
      "templates/monorepo/turbo.json": '{"tasks":{"test":{}}}',
      "README.md": "root readme excluded"
    });

    global.fetch = jest.fn((input: RequestInfo | URL) => {
      const url = String(input);
      if (
        url ===
        "https://api.github.com/repos/acme/starter/contents/templates/monorepo/package.json?ref=release/v1"
      ) {
        return Promise.resolve({ ok: true } as Response);
      }
      if (
        url === "https://codeload.github.com/acme/starter/tar.gz/release/v1"
      ) {
        return Promise.resolve({ ok: true, body: tarballBody } as Response);
      }
      return Promise.reject(new Error(`Unexpected URL: ${url}`));
    }) as typeof fetch;

    const result = await createProject({
      appPath,
      example: "https://github.com/acme/starter/tree/release/v1",
      examplePath: "templates/monorepo",
      isDefaultExample: false
    });

    expect(mockExecFileSync).not.toHaveBeenCalled();
    expect(result).toEqual({
      cdPath: appPath,
      hasPackageJson: true,
      availableScripts: ["test"],
      repoInfo: {
        username: "acme",
        name: "starter",
        branch: "release/v1",
        filePath: "templates/monorepo"
      }
    });
    expect(readFileSync(join(appPath, "turbo.json"), "utf8")).toBe(
      '{"tasks":{"test":{}}}'
    );
    expect(existsSync(join(appPath, "README.md"))).toBe(false);
  });

  it("reports hasPackageJson false when the extracted template omits package.json", async () => {
    const appPath = join(baseDir, "no-pkg-app");
    stubSparseClone("basic", {
      "README.md": "# No package.json\n"
    });

    const result = await createProject({
      appPath,
      example: "basic",
      isDefaultExample: true
    });

    expect(result).toEqual({
      cdPath: appPath,
      hasPackageJson: false,
      availableScripts: [],
      repoInfo: undefined
    });
    expect(readFileSync(join(appPath, "README.md"), "utf8")).toBe(
      "# No package.json\n"
    );
  });

  it("allows extraction into a directory containing only non-conflicting files", async () => {
    const appPath = join(baseDir, "with-license");
    writeTree(appPath, {
      LICENSE: "MIT\n",
      ".git/HEAD": "ref: refs/heads/main\n"
    });
    stubSparseClone("basic", {
      "package.json": JSON.stringify({ name: "basic", scripts: {} })
    });

    const result = await createProject({
      appPath,
      example: "basic",
      isDefaultExample: true
    });

    expect(result.hasPackageJson).toBe(true);
    expect(readFileSync(join(appPath, "LICENSE"), "utf8")).toBe("MIT\n");
    expect(readFileSync(join(appPath, ".git/HEAD"), "utf8")).toBe(
      "ref: refs/heads/main\n"
    );
    expect(existsSync(join(appPath, "package.json"))).toBe(true);
  });

  it("refuses non-GitHub URLs without creating files or making network calls", async () => {
    const appPath = join(baseDir, "gitlab-app");

    await expect(
      createProject({
        appPath,
        example: "https://gitlab.com/acme/starter",
        isDefaultExample: false
      })
    ).rejects.toBeInstanceOf(DownloadError);

    expect(exitSpy).toHaveBeenCalledTimes(1);
    expect(exitSpy).toHaveBeenCalledWith(1);
    expect(mockConsole.error).toHaveBeenCalledWith(
      expect.anything(),
      expect.stringContaining("Only GitHub repositories are supported")
    );
    expect(existsSync(appPath)).toBe(false);
    expect(global.fetch).not.toHaveBeenCalled();
    expect(mockExecFileSync).not.toHaveBeenCalled();
  });

  it("refuses an unknown official example without creating the target directory", async () => {
    const appPath = join(baseDir, "missing-example");
    global.fetch = jest.fn(() =>
      Promise.resolve({ ok: false, status: 404 } as Response)
    ) as typeof fetch;

    await expect(
      createProject({
        appPath,
        example: "does-not-exist",
        isDefaultExample: false
      })
    ).rejects.toBeInstanceOf(DownloadError);

    expect(exitSpy).toHaveBeenCalledTimes(1);
    expect(exitSpy).toHaveBeenCalledWith(1);
    expect(mockConsole.error).toHaveBeenCalledWith(
      expect.anything(),
      expect.stringContaining("Could not locate an example named")
    );
    expect(existsSync(appPath)).toBe(false);
    expect(mockExecFileSync).not.toHaveBeenCalled();
  });

  it("refuses an unreachable custom GitHub repository without creating the target directory", async () => {
    const appPath = join(baseDir, "missing-repo");
    global.fetch = jest.fn((input: RequestInfo | URL) => {
      const url = String(input);
      if (url === "https://api.github.com/repos/acme/missing") {
        return Promise.resolve({
          ok: true,
          json: () => Promise.resolve({ default_branch: "main" })
        } as Response);
      }
      return Promise.resolve({ ok: false, status: 404 } as Response);
    }) as typeof fetch;

    await expect(
      createProject({
        appPath,
        example: "https://github.com/acme/missing",
        isDefaultExample: false
      })
    ).rejects.toBeInstanceOf(DownloadError);

    expect(exitSpy).toHaveBeenCalledTimes(1);
    expect(exitSpy).toHaveBeenCalledWith(1);
    expect(mockConsole.error).toHaveBeenCalledWith(
      expect.anything(),
      expect.stringContaining("Could not locate the repository for")
    );
    expect(existsSync(appPath)).toBe(false);
    expect(mockExecFileSync).not.toHaveBeenCalled();
  });

  it("refuses a directory with conflicting files without modifying or adding files", async () => {
    const appPath = join(baseDir, "non-empty");
    writeTree(appPath, {
      "existing.txt": "keep original content"
    });

    await expect(
      createProject({
        appPath,
        example: "basic",
        isDefaultExample: true
      })
    ).rejects.toBeInstanceOf(DownloadError);

    expect(exitSpy).toHaveBeenCalledTimes(1);
    expect(exitSpy).toHaveBeenCalledWith(1);
    expect(mockConsole.error).toHaveBeenCalledWith(
      expect.anything(),
      expect.stringContaining("has 1 conflicting file")
    );
    expect(readdirSync(appPath)).toEqual(["existing.txt"]);
    expect(readFileSync(join(appPath, "existing.txt"), "utf8")).toBe(
      "keep original content"
    );
    expect(global.fetch).not.toHaveBeenCalled();
    expect(mockExecFileSync).not.toHaveBeenCalled();
  });

  it("refuses a non-writable parent directory without creating directories or downloading", async () => {
    const missingParent = join(baseDir, "nonexistent-parent");
    const appPath = join(missingParent, "my-app");

    await expect(
      createProject({
        appPath,
        example: "basic",
        isDefaultExample: true
      })
    ).rejects.toBeInstanceOf(DownloadError);

    expect(exitSpy).toHaveBeenCalledTimes(1);
    expect(exitSpy).toHaveBeenCalledWith(1);
    expect(mockConsole.error).toHaveBeenCalledWith(
      expect.anything(),
      expect.stringContaining("The application path is not writable")
    );
    expect(existsSync(missingParent)).toBe(false);
    expect(global.fetch).not.toHaveBeenCalled();
    expect(mockExecFileSync).not.toHaveBeenCalled();
  });
});
