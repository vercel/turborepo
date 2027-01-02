import { describe, it, expect, jest, afterEach } from "@jest/globals";
import * as logger from "@turbo/utils/logger";
import type { RepoDescription } from "@turbo/utils/types";
import { raw } from "../src/commands/raw";
import * as run from "../src/commands/run";
import * as workspace from "../src/commands/workspace";

describe("raw", () => {
  afterEach(() => {
    jest.restoreAllMocks();
  });

  const testMatrix = [
    {
      command: "run",
      options: { config: "../config.ts", root: "../" },
      target: "run",
      calledWith: { config: "../config.ts", root: "../" }
    },
    {
      command: "run",
      options: {
        generator_name: "thisOne",
        config: "../config.ts",
        root: "../"
      },
      target: "run",
      calledWith: { config: "../config.ts", root: "../" }
    },
    {
      command: "run",
      options: {
        generator_name: "thisOne",
        config: "../config.ts",
        root: "../",
        args: ["cool name", "packages/cool-name"]
      },
      target: "run",
      calledWith: {
        config: "../config.ts",
        root: "../",
        args: ["cool name", "packages/cool-name"]
      }
    },
    {
      command: "workspace",
      options: {},
      target: "workspace",
      calledWith: {
        empty: true,
        copy: false,
        showAllDependencies: false
      }
    },
    {
      command: "workspace",
      options: {
        copy: ""
      },
      target: "workspace",
      calledWith: {
        empty: false,
        copy: true,
        showAllDependencies: false
      }
    },
    {
      command: "workspace",
      options: {
        copy: "some-workspace",
        show_all_dependencies: false
      },
      target: "workspace",
      calledWith: {
        copy: "some-workspace",
        empty: false,
        showAllDependencies: false
      }
    },
    {
      command: "workspace",
      options: {
        type: "package",
        name: "cool-name",
        copy: true,
        show_all_dependencies: true
      },
      target: "workspace",
      calledWith: {
        type: "package",
        name: "cool-name",
        copy: true,
        empty: false,
        showAllDependencies: true
      }
    },
    {
      command: "workspace",
      options: {
        type: "package",
        name: "cool-name",
        empty: true,
        copy: "tailwind-css",
        destination: "../../",
        show_all_dependencies: true,
        example_path: "packages/cool-name"
      },
      target: "workspace",
      calledWith: {
        type: "package",
        name: "cool-name",
        empty: false,
        copy: "tailwind-css",
        destination: "../../",
        showAllDependencies: true,
        examplePath: "packages/cool-name"
      }
    },
    {
      command: "workspace",
      options: {
        type: "package",
        name: "cool-name",
        empty: true,
        copy: "tailwind-css",
        destination: "../../",
        "show-all-dependencies": true,
        "example-path": "packages/cool-name"
      },
      target: "workspace",
      calledWith: {
        type: "package",
        name: "cool-name",
        empty: false,
        copy: "tailwind-css",
        destination: "../../",
        showAllDependencies: true,
        examplePath: "packages/cool-name"
      }
    }
  ];

  it.each(testMatrix)(
    "$command and $options calls $target with $calledWith",
    async ({
      command,
      options,
      target,
      calledWith
    }: (typeof testMatrix)[number]) => {
      const mockWorkspace = jest
        .spyOn(workspace, "workspace")
        .mockResolvedValue(undefined);
      const mockRun = jest.spyOn(run, "run").mockResolvedValue(undefined);

      await raw(command, { json: JSON.stringify(options) });

      if (target === "run") {
        expect(mockRun).toHaveBeenCalledWith(
          options.generator_name,
          calledWith
        );
        expect(mockWorkspace).not.toHaveBeenCalled();
      } else {
        expect(mockWorkspace).toHaveBeenCalledWith(
          calledWith as Parameters<typeof workspace.workspace>[0]
        );
        expect(mockRun).not.toHaveBeenCalled();
      }
    }
  );

  it("passes a validated repoDescription separately from command options", async () => {
    const description: RepoDescription = {
      root: "/repo",
      packageManager: {
        name: "pnpm",
        variant: "pnpm9",
        declaredVersion: "9.12.3",
        lockfile: "pnpm-lock.yaml",
        registryCommand: { executable: "pnpm", args: ["dlx"] }
      },
      globs: ["packages/*"],
      packages: [{ name: "app", path: "packages/app" }]
    };
    const mockWorkspace = jest
      .spyOn(workspace, "workspace")
      .mockResolvedValue(undefined);
    const mockRun = jest.spyOn(run, "run").mockResolvedValue(undefined);

    await raw("workspace", {
      json: JSON.stringify({
        name: "cool-name",
        repo_description: description
      })
    });
    expect(mockWorkspace).toHaveBeenCalledWith(
      {
        name: "cool-name",
        empty: true,
        copy: false,
        showAllDependencies: false
      },
      description
    );
    expect(mockWorkspace.mock.calls[0]?.[0]).not.toHaveProperty(
      "repoDescription"
    );

    await raw("run", {
      json: JSON.stringify({
        generator_name: "custom",
        root: "/repo",
        repo_description: description
      })
    });
    expect(mockRun).toHaveBeenCalledWith(
      "custom",
      { root: "/repo" },
      description
    );
  });

  it.each([
    {
      label: "malformed repoDescription",
      command: "workspace",
      json: JSON.stringify({ repo_description: { root: "/repo" } })
    },
    {
      label: "non-object JSON array",
      command: "run",
      json: JSON.stringify(["not-an-object"])
    },
    {
      label: "invalid JSON syntax",
      command: "run",
      json: "{invalid"
    },
    {
      label: "unknown command",
      command: "unknown",
      json: "{}"
    }
  ])("exits with code 1 on $label", async ({ command, json }) => {
    const mockError = jest.spyOn(logger, "error").mockImplementation(() => {});
    const mockExit = jest.spyOn(process, "exit").mockImplementation(((
      code?: number
    ) => {
      throw new Error(`process.exit(${code})`);
    }) as never);

    await expect(raw(command, { json })).rejects.toThrow("process.exit(1)");
    expect(mockError).toHaveBeenCalled();
    expect(mockExit).toHaveBeenCalledWith(1);
  });
});
