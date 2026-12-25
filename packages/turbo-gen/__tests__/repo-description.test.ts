import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, expect, it } from "@jest/globals";
import type { RepoDescription } from "@turbo/utils/types";
import { getProject } from "../src/utils/get-project";
import {
  parseRepoDescription,
  projectFromRepoDescription
} from "../src/utils/repo-description";

const fixturePath = path.join(
  __dirname,
  "../../../crates/turborepo-repository/tests/fixtures/repo-description/example.json"
);

function fixtureDescription(): RepoDescription {
  return parseRepoDescription(
    JSON.parse(fs.readFileSync(fixturePath, "utf8")) as unknown
  );
}

describe("RepoDescription payload", () => {
  it("builds a Project from the shared Rust fixture", () => {
    const description = fixtureDescription();

    expect(projectFromRepoDescription(description, { name: "repo" })).toEqual({
      name: "repo",
      packageManager: "pnpm",
      paths: {
        root: "/repo",
        packageJson: path.join("/repo", "package.json"),
        lockfile: path.join("/repo", "pnpm-lock.yaml"),
        nodeModules: path.join("/repo", "node_modules")
      },
      workspaceData: {
        globs: ["packages/*"],
        workspaces: [
          {
            name: "app",
            paths: {
              root: path.join("/repo", "packages/app"),
              packageJson: path.join("/repo", "packages/app/package.json"),
              nodeModules: path.join("/repo", "packages/app/node_modules")
            }
          },
          {
            name: "ui",
            paths: {
              root: path.join("/repo", "packages/ui"),
              packageJson: path.join("/repo", "packages/ui/package.json"),
              nodeModules: path.join("/repo", "packages/ui/node_modules")
            }
          }
        ]
      }
    });
  });

  it.each([
    {
      label: "missing root",
      payload: { ...fixtureDescription(), root: undefined }
    },
    {
      label: "unknown package manager",
      payload: {
        ...fixtureDescription(),
        packageManager: {
          ...fixtureDescription().packageManager,
          name: "unknown"
        }
      }
    },
    {
      label: "mismatched variant",
      payload: {
        ...fixtureDescription(),
        packageManager: {
          ...fixtureDescription().packageManager,
          variant: "berry"
        }
      }
    },
    {
      label: "non-string registry argument",
      payload: {
        ...fixtureDescription(),
        packageManager: {
          ...fixtureDescription().packageManager,
          registryCommand: { executable: "pnpm", args: [1] }
        }
      }
    },
    {
      label: "package without a path",
      payload: {
        ...fixtureDescription(),
        packages: [{ name: "app" }]
      }
    }
  ])("rejects a payload with $label", ({ payload }) => {
    expect(() => parseRepoDescription(payload)).toThrow(
      "Invalid repository description"
    );
  });

  it("uses the payload instead of resolving the repository again", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-gen-payload-"));
    try {
      fs.writeFileSync(
        path.join(root, "package.json"),
        JSON.stringify({
          name: "actual-root",
          packageManager: "pnpm@9.12.3",
          workspaces: ["actual/*"]
        })
      );
      fs.writeFileSync(path.join(root, "pnpm-lock.yaml"), "");
      fs.writeFileSync(
        path.join(root, "pnpm-workspace.yaml"),
        "packages:\n  - actual/*\n"
      );
      fs.mkdirSync(path.join(root, "actual", "real"), { recursive: true });
      fs.writeFileSync(
        path.join(root, "actual", "real", "package.json"),
        JSON.stringify({ name: "real" })
      );

      const description: RepoDescription = {
        ...fixtureDescription(),
        root,
        packageManager: {
          name: "npm",
          variant: "npm",
          lockfile: "package-lock.json",
          registryCommand: { executable: "npx", args: ["--yes"] }
        },
        packages: [{ name: "from-payload", path: "packages/from-payload" }]
      };

      const project = await getProject({ repoDescription: description });

      expect(project.name).toBe("actual-root");
      expect(project.packageManager).toBe("npm");
      expect(project.workspaceData.globs).toEqual(["packages/*"]);
      expect(project.workspaceData.workspaces).toHaveLength(1);
      expect(project.workspaceData.workspaces[0]?.name).toBe("from-payload");
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  it("keeps an explicit root override over the payload", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-gen-root-"));
    try {
      fs.writeFileSync(
        path.join(root, "package.json"),
        JSON.stringify({
          name: "override-root",
          packageManager: "npm@10.9.0",
          workspaces: ["packages/*"]
        })
      );
      fs.mkdirSync(path.join(root, "packages", "actual"), { recursive: true });
      fs.writeFileSync(
        path.join(root, "packages", "actual", "package.json"),
        JSON.stringify({ name: "actual-package" })
      );

      const project = await getProject({
        root,
        repoDescription: fixtureDescription()
      });

      expect(project.name).toBe("override-root");
      expect(project.packageManager).toBe("npm");
      expect(project.workspaceData.workspaces).toHaveLength(1);
      expect(project.workspaceData.workspaces[0]?.name).toBe("actual-package");
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
});
