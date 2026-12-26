import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import * as managers from "@turbo/utils/managers";
import { describe, it, expect, jest } from "@jest/globals";
import { ConvertError } from "../src/errors";
import { getWorkspaceDetails } from "../src/get-workspace-details";
import { convert } from "../src";

const TABLE = path.join(
  __dirname,
  "../../../crates/turborepo-repository/tests/fixtures/workspace-conversion/cases.json"
);

interface Target {
  name: string;
  version: string;
}

interface Options {
  dry: boolean;
  skipInstall: boolean;
}

interface RawTable {
  discovery: Array<{
    name: string;
    files: Record<string, unknown>;
    expected: {
      packageManager: string;
      lockfile: string;
      workspaceConfig: string | null;
      globs: Array<string>;
      workspaces: Array<string>;
    };
  }>;
  conversions: Array<{
    name: string;
    files: Record<string, unknown>;
    to: Target;
    options: Options;
    expectedPackageManager: string;
    expectedFiles: Record<string, unknown>;
  }>;
  errors: Array<{
    name: string;
    operation: "discover" | "convert";
    files: Record<string, unknown>;
    to?: Target;
    options?: Options;
    expectedError: { type: string; messageContains: string };
  }>;
}

const AVAILABLE_VERSIONS = {
  npm: "10.0.0",
  pnpm: "9.0.0",
  yarn: "1.22.19",
  bun: "1.2.0",
  vlt: "1.9.0",
  nub: "0.1.0",
  aube: "0.1.0"
};

function materialize(files: Record<string, unknown>): string {
  const root = fs.mkdtempSync(
    path.join(os.tmpdir(), "workspace-conversion-conformance-")
  );
  for (const [relative, contents] of Object.entries(files)) {
    const filePath = path.join(root, relative);
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
    const text =
      typeof contents === "string"
        ? contents
        : JSON.stringify(contents, null, 2);
    fs.writeFileSync(filePath, text);
  }
  return root;
}

function relative(root: string, absolute: string): string {
  return path.relative(root, absolute).split(path.sep).join("/");
}

function expectError(
  error: unknown,
  expected: { type: string; messageContains: string }
) {
  expect(error).toBeInstanceOf(ConvertError);
  const convertError = error as ConvertError;
  expect(convertError.type).toEqual(expected.type);
  expect(convertError.message).toContain(expected.messageContains);
}

describe("workspace conversion conformance", () => {
  const table = JSON.parse(fs.readFileSync(TABLE, "utf8")) as RawTable;

  it.each(table.discovery)("$name", async ({ files, expected }) => {
    const root = materialize(files);
    try {
      const project = await getWorkspaceDetails({ root });
      expect(project.packageManager).toEqual(expected.packageManager);
      expect(relative(root, project.paths.lockfile)).toEqual(expected.lockfile);
      expect(
        project.paths.workspaceConfig === undefined
          ? null
          : relative(root, project.paths.workspaceConfig)
      ).toEqual(expected.workspaceConfig);
      expect(project.workspaceData.globs).toEqual(expected.globs);
      expect(
        project.workspaceData.workspaces.map((workspace) => workspace.name)
      ).toEqual(expected.workspaces);
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  it.each(table.conversions)(
    "$name",
    async ({ files, to, options, expectedPackageManager, expectedFiles }) => {
      const root = materialize(files);
      const available = jest
        .spyOn(managers, "getAvailablePackageManagers")
        .mockResolvedValue(AVAILABLE_VERSIONS);
      try {
        await convert({
          root,
          to: to.name as keyof typeof AVAILABLE_VERSIONS,
          options
        });
        const project = await getWorkspaceDetails({ root });
        expect(project.packageManager).toEqual(expectedPackageManager);
        for (const [relativePath, expected] of Object.entries(expectedFiles)) {
          const filePath = path.join(root, relativePath);
          if (expected === null) {
            expect(fs.existsSync(filePath)).toBe(false);
            continue;
          }
          if (typeof expected === "string") {
            expect(fs.readFileSync(filePath, "utf8")).toEqual(expected);
            continue;
          }
          expect(JSON.parse(fs.readFileSync(filePath, "utf8"))).toEqual(
            expected
          );
        }
      } finally {
        available.mockRestore();
        fs.rmSync(root, { recursive: true, force: true });
      }
    }
  );

  it.each(table.errors)(
    "$name",
    async ({ operation, files, to, options, expectedError }) => {
      const root = materialize(files);
      const available = jest
        .spyOn(managers, "getAvailablePackageManagers")
        .mockResolvedValue(AVAILABLE_VERSIONS);
      try {
        let caught: unknown;
        try {
          if (operation === "discover") {
            await getWorkspaceDetails({ root });
          } else {
            if (!to) {
              throw new Error("convert error row names a target");
            }
            await convert({
              root,
              to: to.name as keyof typeof AVAILABLE_VERSIONS,
              options: options ?? { dry: false, skipInstall: true }
            });
          }
        } catch (error) {
          caught = error;
        }
        expectError(caught, expectedError);
      } finally {
        available.mockRestore();
        fs.rmSync(root, { recursive: true, force: true });
      }
    }
  );
});
