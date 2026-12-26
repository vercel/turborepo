import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it, expect } from "@jest/globals";
import { getWorkspaceDetails } from "../src/get-workspace-details";
import { MANAGERS } from "../src/managers";
import { Logger } from "../src/logger";

function makeWorkspace(files: Record<string, unknown>): string {
  const root = fs.mkdtempSync(
    path.join(os.tmpdir(), "turbo-workspaces-utils-")
  );
  for (const [relativePath, content] of Object.entries(files)) {
    const filePath = path.join(root, relativePath);
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
    if (typeof content === "string") {
      fs.writeFileSync(filePath, content);
    } else {
      fs.writeFileSync(filePath, JSON.stringify(content));
    }
  }
  return root;
}

describe("workspace operations", () => {
  it("normalizes a leading v from the target package manager version", async () => {
    const root = makeWorkspace({
      "package.json": {
        name: "test",
        packageManager: "npm@10.0.0",
        workspaces: ["packages/*"]
      },
      "package-lock.json": "{}"
    });
    const project = await getWorkspaceDetails({ root });

    await MANAGERS.nub.create({
      project,
      to: { name: "nub", version: "v0.2.10" },
      logger: new Logger({ dry: false, interactive: false })
    });

    expect(
      JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8"))
        .devEngines?.packageManager
    ).toEqual({ name: "nub", version: "0.2.10" });
  });

  it.each([
    { globs: ["apps/*"], accepted: true },
    { globs: ["apps/*", "packages/*"], accepted: true },
    { globs: ["*"], accepted: true },
    { globs: ["workspaces/**/*"], accepted: false },
    { globs: ["apps/*", "packages/**/*"], accepted: false },
    { globs: ["apps/*", "packages/*/utils/*"], accepted: false },
    { globs: ["internal-*/*"], accepted: false }
  ])(
    "handles bun workspace globs $globs (accepted=$accepted)",
    async ({ globs, accepted }) => {
      const root = makeWorkspace({
        "package.json": {
          name: "test",
          packageManager: "npm@10.0.0",
          workspaces: globs
        },
        "package-lock.json": "{}"
      });
      const project = await getWorkspaceDetails({ root });

      const create = MANAGERS.bun.create({
        project,
        to: { name: "bun", version: "1.2.0" },
        logger: new Logger({ dry: false, interactive: false })
      });

      if (accepted) {
        await expect(create).resolves.toBeUndefined();
      } else {
        await expect(create).rejects.toMatchObject({
          name: "ConvertError",
          type: "bun-workspace_glob_error"
        });
      }
    }
  );
});
