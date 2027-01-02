import { describe, it } from "node:test";
import { strict as assert } from "node:assert";
import * as path from "node:path";
import { Workspace, Package } from "../js/dist/index.js";

type PackageReduced = Pick<Package, "name" | "relativePath">;

interface AffectedPackagesTestParams {
  description: string;
  files: string[];
  expected: PackageReduced[];
}

function summarize(packages: Package[]): PackageReduced[] {
  return packages.map(({ name, relativePath }) => ({ name, relativePath }));
}

describe("affectedPackages", () => {
  const workspaces = new Map<string, Promise<Workspace>>();
  const getWorkspace = (fixture: string): Promise<Workspace> => {
    let pending = workspaces.get(fixture);
    if (!pending) {
      pending = Workspace.find(
        path.resolve(__dirname, `./fixtures/${fixture}`)
      );
      workspaces.set(fixture, pending);
    }
    return pending;
  };

  const tests: AffectedPackagesTestParams[] = [
    {
      description: "app change",
      files: [path.join("apps", "app", "file.txt")],
      expected: [{ name: "app-a", relativePath: path.join("apps", "app") }]
    },
    {
      description: "lib change",
      files: [path.join("packages", "ui", "a.txt")],
      expected: [{ name: "ui", relativePath: path.join("packages", "ui") }]
    },
    {
      description: "global change",
      files: ["package.json"],
      expected: [
        { name: "app-a", relativePath: path.join("apps", "app") },
        { name: "ui", relativePath: path.join("packages", "ui") }
      ]
    },
    {
      description: "a lockfile change will affect all packages",
      files: ["pnpm-lock.yaml"],
      expected: [
        { name: "app-a", relativePath: path.join("apps", "app") },
        { name: "ui", relativePath: path.join("packages", "ui") }
      ]
    }
  ];

  for (const { description, files, expected } of tests) {
    it(description, async () => {
      const workspace = await getWorkspace("monorepo");
      const reduced = summarize(await workspace.affectedPackages(files));
      assert.deepEqual(reduced, expected);
    });
  }

  it("supports devEngines.packageManager for npm", async () => {
    const workspace = await getWorkspace("npm-monorepo");

    const reduced = summarize(
      await workspace.affectedPackages([path.join("apps", "app", "file.txt")])
    );

    assert.deepEqual(reduced, [
      { name: "app-a", relativePath: path.join("apps", "app") }
    ]);
  });

  it("maps changed files to active toolchain packages", async () => {
    const workspace = await getWorkspace("polyglot-monorepo");
    const reduced = summarize(
      await workspace.affectedPackages([
        path.join("python", "shared", "py_shared.py")
      ])
    );

    assert.deepEqual(reduced, [
      { name: "py-shared", relativePath: path.join("python", "shared") }
    ]);
  });

  it("treats active toolchain lockfiles as global changes", async () => {
    const workspace = await getWorkspace("polyglot-monorepo");
    const reduced = summarize(await workspace.affectedPackages(["uv.lock"]));

    assert.deepEqual(reduced, [
      { name: "web", relativePath: path.join("apps", "web") },
      { name: "core", relativePath: path.join("crates", "core") },
      { name: "py-api", relativePath: path.join("python", "api") },
      { name: "py-shared", relativePath: path.join("python", "shared") }
    ]);
  });

  describe("optimizedLockfileUpdates", () => {
    it("errors if not provided comparison ref", async () => {
      const workspace = await getWorkspace("monorepo");
      await assert.rejects(
        () => workspace.affectedPackages(["pnpm-lock.yaml"], null, true),
        /no base commit given/
      );
    });

    it("still considers root file changes as global", async () => {
      const workspace = await getWorkspace("monorepo");
      const reduced = summarize(
        await workspace.affectedPackages(
          ["file-we-do-not-understand.txt"],
          "HEAD",
          true
        )
      );

      assert.deepEqual(reduced, [
        { name: "app-a", relativePath: path.join("apps", "app") },
        { name: "ui", relativePath: path.join("packages", "ui") }
      ]);
    });
  });
});
