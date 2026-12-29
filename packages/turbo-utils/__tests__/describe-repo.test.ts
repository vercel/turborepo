import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it, expect } from "@jest/globals";
import { describeRepo, parseRepoDescription } from "../src/describe-repo";

function makeWorkspace(files: Record<string, unknown>): string {
  const workspaceRoot = fs.mkdtempSync(
    path.join(os.tmpdir(), "turbo-describe-repo-")
  );
  for (const [relativePath, content] of Object.entries(files)) {
    const absolutePath = path.join(workspaceRoot, relativePath);
    fs.mkdirSync(path.dirname(absolutePath), { recursive: true });
    if (typeof content === "string") {
      fs.writeFileSync(absolutePath, content);
    } else {
      fs.writeFileSync(absolutePath, JSON.stringify(content));
    }
  }
  return workspaceRoot;
}

describe("describeRepo", () => {
  describe("package manager resolution", () => {
    it.each([
      ["npm", "10.5.0"],
      ["pnpm", "9.12.3"],
      ["yarn", "4.5.0+sha224.abc"],
      ["bun", "1.1.0"],
      ["vlt", "1.9.0"],
      ["nub", "0.1.0"],
      ["pnpm", "^9.0.0"],
      ["pnpm", "9"],
      ["pnpm", ">=9.0.0 <10.0.0"],
      ["pnpm", ">=9.0.0 <10.0.0 || >=9.5.0 <10.0.0"],
      ["pnpm", "^6.35.1"],
      ["yarn", "^4.0.0"],
      ["yarn", "^1.22.0"]
    ] as const)("reads %s from devEngines.packageManager", (name, version) => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          devEngines: {
            packageManager: {
              name,
              version,
              onFail: "warn",
              ignored: true
            }
          }
        }
      });

      expect(describeRepo(workspaceRoot).packageManager.name).toEqual(name);
    });

    it("prefers top-level packageManager over devEngines.packageManager", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          packageManager: "pnpm@9.12.3",
          devEngines: {
            packageManager: {
              name: "npm",
              version: "10.5.0"
            }
          }
        }
      });

      expect(describeRepo(workspaceRoot).packageManager).toMatchObject({
        name: "pnpm",
        variant: "pnpm9",
        declaredVersion: "9.12.3"
      });
    });

    it("ignores malformed devEngines.packageManager when top-level packageManager is present", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          packageManager: "npm@10.5.0",
          devEngines: {
            packageManager: []
          }
        }
      });

      expect(describeRepo(workspaceRoot).packageManager.name).toEqual("npm");
    });

    it("requires a declaration even when a lockfile is present", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {},
        "package-lock.json": "{}\n"
      });

      expect(() => describeRepo(workspaceRoot)).toThrow(
        "Missing `devEngines.packageManager` or legacy `packageManager` field in package.json"
      );
    });

    it("falls back to a lockfile for a malformed legacy declaration", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "nonsense" },
        "package-lock.json": "{}\n"
      });

      expect(describeRepo(workspaceRoot).packageManager.name).toEqual("npm");
    });

    it("rejects a legacy declaration with a trailing newline before falling back", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "pnpm@9.12.3\n" },
        "package-lock.json": "{}\n"
      });

      expect(describeRepo(workspaceRoot).packageManager.name).toEqual("npm");
    });

    it("rejects an invalid devEngines declaration instead of using a lockfile", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          devEngines: {
            packageManager: { name: "pnpm", version: ">=9.0.0" }
          }
        },
        "package-lock.json": "{}\n"
      });

      expect(() => describeRepo(workspaceRoot)).toThrow(
        "must only allow versions within one major version"
      );
    });

    it("rejects ambiguous lockfiles", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "nonsense" },
        "yarn.lock": "# yarn lockfile v1\n",
        "package-lock.json": "{}\n"
      });

      expect(() => describeRepo(workspaceRoot)).toThrow(
        "Multiple package managers in your repository"
      );
    });

    it("rejects a binary bun lockfile", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "nonsense" },
        "bun.lockb": ""
      });

      expect(() => describeRepo(workspaceRoot)).toThrow(
        "Only found bun.lockb, please run `bun install --save-text-lockfile`"
      );
    });

    it("reads the yarn lockfile format", () => {
      const berryRoot = makeWorkspace({
        "package.json": { packageManager: "nonsense" },
        "yarn.lock": "__metadata:\n  version: 6\n"
      });
      expect(describeRepo(berryRoot).packageManager.variant).toEqual("berry");

      const unrecognizedRoot = makeWorkspace({
        "package.json": { packageManager: "nonsense" },
        "yarn.lock": "not a yarn lockfile\n"
      });
      expect(() => describeRepo(unrecognizedRoot)).toThrow(
        "Could not determine Yarn lockfile format"
      );
    });

    it("uses aube's lockfile precedence when resolving its borrowed lockfile", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "aube@0.1.0" },
        "bun.lock": "",
        "pnpm-lock.yaml": "lockfileVersion: '9.0'\n"
      });

      expect(describeRepo(workspaceRoot).packageManager).toMatchObject({
        name: "aube",
        lockfile: "pnpm-lock.yaml"
      });
    });

    it.each([
      [{ devEngines: [] }, "`devEngines` must be an object"],
      [{ devEngines: null }, "`devEngines` must be an object"],
      [
        { devEngines: { packageManager: [] } },
        "`devEngines.packageManager` must be an object"
      ],
      [
        { devEngines: { packageManager: null } },
        "`devEngines.packageManager` must be an object"
      ],
      [{ devEngines: { packageManager: {} } }, "expected"],
      [
        { devEngines: { packageManager: { version: "9.12.3" } } },
        "name` is required"
      ],
      [
        { devEngines: { packageManager: { name: 1, version: "9.12.3" } } },
        "name` must be a string"
      ],
      [
        { devEngines: { packageManager: { name: "", version: "9.12.3" } } },
        "name` must not be empty"
      ],
      [
        {
          devEngines: { packageManager: { name: " pnpm", version: "9.12.3" } }
        },
        "name` must not contain"
      ],
      [
        { devEngines: { packageManager: { name: "pip", version: 1 } } },
        "name` must be one of"
      ],
      [
        { devEngines: { packageManager: { name: "pnpm" } } },
        "version` is required"
      ],
      [
        { devEngines: { packageManager: { name: "pnpm", version: 1 } } },
        "version` must be a string"
      ],
      [
        { devEngines: { packageManager: { name: "pnpm", version: "" } } },
        "version` must not be empty"
      ],
      [
        {
          devEngines: { packageManager: { name: "pnpm", version: " 9.12.3" } }
        },
        "version` must not contain"
      ],
      [
        {
          devEngines: {
            packageManager: {
              name: "pnpm",
              version: "https://registry.npmjs.org/pnpm/-/pnpm-9.12.3.tgz"
            }
          }
        },
        "valid semantic version range"
      ],
      [
        {
          devEngines: {
            packageManager: {
              name: "pnpm",
              version: "9.12.3+sha512.Purxi/Zex=="
            }
          }
        },
        "valid semantic version range"
      ],
      [
        {
          devEngines: {
            packageManager: { name: "pnpm", version: ">=1.0.0 <1.0.0" }
          }
        },
        "at least one version"
      ],
      [
        {
          devEngines: {
            packageManager: {
              name: "pnpm",
              version: "9 || >=1.0.0 <1.0.0"
            }
          }
        },
        "at least one version"
      ],
      [
        { devEngines: { packageManager: { name: "pnpm", version: "*" } } },
        "one major version"
      ],
      [
        {
          devEngines: { packageManager: { name: "pnpm", version: ">=9.0.0" } }
        },
        "one major version"
      ],
      [
        {
          devEngines: {
            packageManager: { name: "pnpm", version: ">=6.0.0 <10.0.0" }
          }
        },
        "one major version"
      ],
      [
        {
          devEngines: { packageManager: { name: "pnpm", version: "9 || 10" } }
        },
        "one major version"
      ]
    ])(
      "rejects invalid devEngines.packageManager %#",
      (packageJson, message) => {
        const workspaceRoot = makeWorkspace({
          "package.json": packageJson
        });

        expect(() => describeRepo(workspaceRoot)).toThrow(message);
      }
    );
  });

  describe("workspaces", () => {
    it("reads configured globs and sorted packages on unix paths", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": {
          packageManager: "pnpm@9.12.3",
          workspaces: ["ignored/*"]
        },
        "pnpm-workspace.yaml":
          "packages:\n  - packages/*\n  - '!packages/excluded'\n",
        "packages/ui/package.json": { name: "ui" },
        "packages/app/package.json": { name: "app" },
        "packages/unnamed/package.json": {},
        "packages/excluded/package.json": { name: "excluded" }
      });

      const description = describeRepo(workspaceRoot);

      expect(description.globs).toEqual(["packages/*", "!packages/excluded"]);
      expect(description.packages).toEqual([
        { name: "app", path: "packages/app" },
        { name: "ui", path: "packages/ui" },
        { name: "unnamed", path: "packages/unnamed" }
      ]);
    });

    it("treats a repository without workspaces as empty", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "npm@10.9.0" }
      });

      const description = describeRepo(workspaceRoot);

      expect(description.globs).toEqual([]);
      expect(description.packages).toEqual([]);
    });

    it("finds an ancestor repository when findRoot is set", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": { packageManager: "pnpm@9.12.3" },
        "turbo.json": {},
        "turbo.jsonc": "{}",
        "packages/app/package.json": { name: "app" }
      });
      const nested = path.join(workspaceRoot, "packages", "app");

      expect(describeRepo(nested, { findRoot: true }).root).toEqual(
        workspaceRoot
      );
    });
  });

  describe("errors", () => {
    it("reports a missing package.json", () => {
      const emptyRoot = makeWorkspace({});

      expect(() => describeRepo(emptyRoot)).toThrow(
        `no "package.json" found at ${emptyRoot}`
      );
    });

    it("reports an unparseable package.json", () => {
      const workspaceRoot = makeWorkspace({
        "package.json": "{"
      });

      expect(() => describeRepo(workspaceRoot)).toThrow(
        `failed to parse "package.json" at ${workspaceRoot}`
      );
    });

    it("rejects a malformed repository description payload", () => {
      expect(() =>
        parseRepoDescription({
          root: "/repo",
          packageManager: {
            name: "pnpm",
            variant: "berry",
            lockfile: "pnpm-lock.yaml",
            registryCommand: { executable: "pnpm", args: ["dlx"] }
          },
          globs: [],
          packages: []
        })
      ).toThrow("Invalid repository description");
    });
  });
});
