import fs from "node:fs";
import path from "node:path";
import { describe, it, expect } from "@jest/globals";
import { parseRepoDescription } from "@turbo/utils/describe-repo";
import { projectFromRepoDescription } from "../src/project-from-description";

const fixturePath = path.join(
  __dirname,
  "../../../crates/turborepo-repository/tests/fixtures/repo-description/example.json"
);

describe("projectFromRepoDescription", () => {
  it("builds a Project from the shared Rust fixture", () => {
    const description = parseRepoDescription(
      JSON.parse(fs.readFileSync(fixturePath, "utf8")) as unknown
    );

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
});
