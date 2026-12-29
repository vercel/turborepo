import { describe, it, expect } from "@jest/globals";
import type { Project } from "../src/types";
import {
  isCompatibleWithBunWorkspaces,
  setPackageManagerDeclaration
} from "../src/utils";

describe("utils", () => {
  describe("setPackageManagerDeclaration", () => {
    it("normalizes a leading v from package manager versions", () => {
      const packageJson: {
        name: string;
        version: string;
        devEngines?: { packageManager?: unknown };
      } = { name: "test", version: "0.0.0" };

      setPackageManagerDeclaration({
        packageJson,
        packageManager: "nub",
        version: "v0.2.10"
      });

      expect(packageJson.devEngines?.packageManager).toEqual({
        name: "nub",
        version: "0.2.10"
      });
    });
  });

  describe("isCompatibleWithBunWorkspace", () => {
    it.each([
      { globs: ["apps/*"], expected: true },
      { globs: ["apps/*", "packages/*"], expected: true },
      { globs: ["*"], expected: true },
      { globs: ["workspaces/**/*"], expected: false },
      { globs: ["apps/*", "packages/**/*"], expected: false },
      { globs: ["apps/*", "packages/*/utils/*"], expected: false },
      { globs: ["internal-*/*"], expected: false }
    ])("should return $result when given %globs", ({ globs, expected }) => {
      const result = isCompatibleWithBunWorkspaces({
        project: {
          workspaceData: { globs }
        } as Project
      });
      expect(result).toEqual(expected);
    });
  });
});
