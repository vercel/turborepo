import path from "node:path";
import { afterEach, describe, expect, it, jest } from "@jest/globals";
import fs from "fs-extra";
import type { TurboJsonEdit } from "@turbo/utils/turbo-json";
import {
  defineTurboJsonTransform,
  type TurboJsonTransform,
  type TurboJsonTransformDefinition,
  type TurboJsonTransformScope,
  type TurboJsonTransformTarget
} from "../src/runner";
import type { TransformerOptions } from "../src/types";
import { useScratchRoots } from "./test-utils";

const DEFAULT_OPTIONS: TransformerOptions = {
  force: false,
  dryRun: false,
  print: false
};

function writeFiles(root: string, files: Record<string, string>): void {
  for (const [relativePath, content] of Object.entries(files)) {
    const filePath = path.join(root, relativePath);
    fs.mkdirpSync(path.dirname(filePath));
    fs.writeFileSync(filePath, content, "utf8");
  }
}

interface LegacyPipelineConfig {
  $schema?: string;
  extends?: Array<string>;
  globalPassThroughEnv?: Array<string>;
  legacyFlag?: boolean;
  pipeline?: Record<
    string,
    { outputs?: Array<string>; dotEnv?: Array<string> }
  >;
  tasks?: Record<string, { outputs?: Array<string>; inputs?: Array<string> }>;
}

describe("defineTurboJsonTransform", () => {
  const { scratchRoot } = useScratchRoots();

  afterEach(() => {
    jest.restoreAllMocks();
  });

  describe("public exports and metadata", () => {
    it("exposes metadata, optional idempotent flag, and a synchronous transformer", () => {
      const scope: TurboJsonTransformScope = "all";
      const baseDefinition: TurboJsonTransformDefinition = {
        name: "example-transform",
        description: "Example turbo.json transform",
        introducedIn: "2.0.0",
        scope,
        edits: (_target: TurboJsonTransformTarget) => []
      };

      const omittedIdempotent: TurboJsonTransform =
        defineTurboJsonTransform(baseDefinition);
      const idempotentTrue = defineTurboJsonTransform({
        ...baseDefinition,
        idempotent: true
      });
      const idempotentFalse = defineTurboJsonTransform({
        ...baseDefinition,
        idempotent: false
      });

      expect(omittedIdempotent.name).toBe("example-transform");
      expect(omittedIdempotent.description).toBe(
        "Example turbo.json transform"
      );
      expect(omittedIdempotent.introducedIn).toBe("2.0.0");
      expect("idempotent" in omittedIdempotent).toBe(false);
      expect(omittedIdempotent.idempotent).toBeUndefined();
      expect(idempotentTrue.idempotent).toBe(true);
      expect(idempotentFalse.idempotent).toBe(false);

      const root = scratchRoot();
      writeFiles(root, {
        "package.json": JSON.stringify({ name: "root" }),
        "turbo.json": '{\n  "tasks": {}\n}\n'
      });

      const result = omittedIdempotent.transformer({
        root,
        options: DEFAULT_OPTIONS
      });
      expect(result).not.toBeInstanceOf(Promise);
      expect(result.fatalError).toBeUndefined();
      expect(result.changes["turbo.json"]).toEqual({
        action: "unchanged",
        additions: 0,
        deletions: 0
      });
    });
  });

  describe("consumer fixture", () => {
    function createConsumerTransform() {
      return defineTurboJsonTransform<LegacyPipelineConfig>({
        name: "migrate-legacy-pipeline",
        description:
          "Rename pipeline to tasks, set schema, and drop legacyFlag",
        introducedIn: "2.0.0",
        idempotent: true,
        info: "Migrating turbo config files",
        edits: ({ file, isRoot }) => {
          const edits: Array<TurboJsonEdit> = [];
          if (
            isRoot &&
            file.value.$schema !== "https://turborepo.dev/schema.json"
          ) {
            edits.push({
              kind: "set",
              path: ["$schema"],
              value: "https://turborepo.dev/schema.json"
            });
          }
          if ("legacyFlag" in file.value) {
            edits.push({
              kind: "delete",
              path: ["legacyFlag"]
            });
          }
          if ("pipeline" in file.value) {
            edits.push({
              kind: "rename",
              path: ["pipeline"],
              to: "tasks"
            });
          }
          return edits;
        }
      });
    }

    it("preserves comments, indentation, key order, trailing commas, and CRLF across root and workspaces", () => {
      const root = scratchRoot();

      const rootBefore = [
        "{",
        "  // Keep schema comment",
        '  "$schema": "https://turbo.build/schema.json",',
        "  /* Remove this legacy option */",
        '  "legacyFlag": true,',
        "  // Keep pipeline comment",
        '  "pipeline": {',
        '    "build": {',
        '      "outputs": ["dist/**"],',
        "    },",
        "  },",
        "  /* Keep trailing note */",
        '  "globalPassThroughEnv": ["CI"],',
        "}",
        ""
      ].join("\n");

      const webBefore = [
        "{",
        "    // 4-space workspace config",
        '    "extends": ["//"],',
        "    /* Build task comment */",
        '    "pipeline": {',
        '        "build": {',
        '            "outputs": [".next/**"],',
        "        },",
        "    },",
        "}",
        ""
      ].join("\n");

      const uiBefore = [
        "{",
        "  // CRLF workspace config",
        '  "extends": ["//"],',
        '  "pipeline": {',
        '    "lint": {}',
        "  }",
        "}",
        ""
      ].join("\r\n");

      writeFiles(root, {
        "package.json": JSON.stringify({
          name: "monorepo",
          workspaces: ["apps/*", "packages/*"]
        }),
        "turbo.json": rootBefore,
        "apps/web/package.json": JSON.stringify({ name: "web" }),
        "apps/web/turbo.jsonc": webBefore,
        "packages/ui/package.json": JSON.stringify({ name: "ui" }),
        "packages/ui/turbo.json": uiBefore
      });

      const transform = createConsumerTransform();
      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError).toBeUndefined();
      expect(Object.keys(result.changes)).toEqual([
        "turbo.json",
        path.join("apps", "web", "turbo.jsonc"),
        path.join("packages", "ui", "turbo.json")
      ]);
      expect(result.changes["turbo.json"].action).toBe("modified");
      expect(
        result.changes[path.join("apps", "web", "turbo.jsonc")].action
      ).toBe("modified");
      expect(
        result.changes[path.join("packages", "ui", "turbo.json")].action
      ).toBe("modified");

      const rootAfter = fs.readFileSync(path.join(root, "turbo.json"), "utf8");
      expect(rootAfter).toBe(
        [
          "{",
          "  // Keep schema comment",
          '  "$schema": "https://turborepo.dev/schema.json",',
          "  // Keep pipeline comment",
          '  "tasks": {',
          '    "build": {',
          '      "outputs": ["dist/**"],',
          "    },",
          "  },",
          "  /* Keep trailing note */",
          '  "globalPassThroughEnv": ["CI"],',
          "}",
          ""
        ].join("\n")
      );

      const webAfter = fs.readFileSync(
        path.join(root, "apps", "web", "turbo.jsonc"),
        "utf8"
      );
      expect(webAfter).toBe(
        [
          "{",
          "    // 4-space workspace config",
          '    "extends": ["//"],',
          "    /* Build task comment */",
          '    "tasks": {',
          '        "build": {',
          '            "outputs": [".next/**"],',
          "        },",
          "    },",
          "}",
          ""
        ].join("\n")
      );

      const uiAfter = fs.readFileSync(
        path.join(root, "packages", "ui", "turbo.json"),
        "utf8"
      );
      expect(uiAfter).toBe(
        [
          "{",
          "  // CRLF workspace config",
          '  "extends": ["//"],',
          '  "tasks": {',
          '    "lint": {}',
          "  }",
          "}",
          ""
        ].join("\r\n")
      );
    });

    it("supports a root turbo.jsonc config", () => {
      const root = scratchRoot();
      const rootJsonc = [
        "{",
        "  // Root jsonc comment",
        '  "pipeline": {',
        '    "build": {},',
        "  },",
        "}",
        ""
      ].join("\n");

      writeFiles(root, {
        "package.json": JSON.stringify({ name: "jsonc-root" }),
        "turbo.jsonc": rootJsonc
      });

      const transform = defineTurboJsonTransform<LegacyPipelineConfig>({
        name: "rename-root-jsonc",
        description: "Rename pipeline in root turbo.jsonc",
        introducedIn: "2.0.0",
        edits: ({ file }) =>
          "pipeline" in file.value
            ? [{ kind: "rename", path: ["pipeline"], to: "tasks" }]
            : []
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError).toBeUndefined();
      expect(result.changes["turbo.jsonc"].action).toBe("modified");
      expect(fs.readFileSync(path.join(root, "turbo.jsonc"), "utf8")).toBe(
        [
          "{",
          "  // Root jsonc comment",
          '  "tasks": {',
          '    "build": {},',
          "  },",
          "}",
          ""
        ].join("\n")
      );
    });
  });

  describe("dry-run and print options", () => {
    function setupMonorepo() {
      const root = scratchRoot();
      const rootText = '{\n  "pipeline": {\n    "build": {}\n  }\n}\n';
      const webText =
        '{\n  "extends": ["//"],\n  "pipeline": {\n    "dev": {}\n  }\n}\n';
      const uiText =
        '{\n  "extends": ["//"],\n  "tasks": {\n    "lint": {}\n  }\n}\n';

      writeFiles(root, {
        "package.json": JSON.stringify({
          name: "monorepo",
          workspaces: ["apps/*", "packages/*"]
        }),
        "turbo.json": rootText,
        "apps/web/package.json": JSON.stringify({ name: "web" }),
        "apps/web/turbo.jsonc": webText,
        "packages/ui/package.json": JSON.stringify({ name: "ui" }),
        "packages/ui/turbo.json": uiText
      });

      return { root, rootText, webText, uiText };
    }

    const renamePipeline = defineTurboJsonTransform<LegacyPipelineConfig>({
      name: "rename-pipeline-test",
      description: "Rename pipeline to tasks",
      introducedIn: "2.0.0",
      edits: ({ file }) =>
        "pipeline" in file.value
          ? [{ kind: "rename", path: ["pipeline"], to: "tasks" }]
          : []
    });

    it("reports skipped/unchanged on dryRun without modifying files on disk", () => {
      const { root, rootText, webText, uiText } = setupMonorepo();

      const result = renamePipeline.transformer({
        root,
        options: { ...DEFAULT_OPTIONS, dryRun: true }
      });

      expect(result.fatalError).toBeUndefined();
      expect(result.changes["turbo.json"].action).toBe("skipped");
      expect(result.changes["turbo.json"].additions).toBeGreaterThan(0);
      expect(result.changes["turbo.json"].deletions).toBeGreaterThan(0);

      const webKey = path.join("apps", "web", "turbo.jsonc");
      expect(result.changes[webKey].action).toBe("skipped");
      expect(result.changes[webKey].additions).toBeGreaterThan(0);
      expect(result.changes[webKey].deletions).toBeGreaterThan(0);

      const uiKey = path.join("packages", "ui", "turbo.json");
      expect(result.changes[uiKey]).toEqual({
        action: "unchanged",
        additions: 0,
        deletions: 0
      });

      expect(fs.readFileSync(path.join(root, "turbo.json"), "utf8")).toBe(
        rootText
      );
      expect(
        fs.readFileSync(path.join(root, "apps", "web", "turbo.jsonc"), "utf8")
      ).toBe(webText);
      expect(
        fs.readFileSync(path.join(root, "packages", "ui", "turbo.json"), "utf8")
      ).toBe(uiText);
    });

    it("supports print: true in both dry-run and write modes", () => {
      const stdoutSpy = jest
        .spyOn(process.stdout, "write")
        .mockReturnValue(true);

      const { root, rootText } = setupMonorepo();

      const dryResult = renamePipeline.transformer({
        root,
        options: { ...DEFAULT_OPTIONS, dryRun: true, print: true }
      });
      expect(dryResult.fatalError).toBeUndefined();
      expect(dryResult.changes["turbo.json"].action).toBe("skipped");
      expect(fs.readFileSync(path.join(root, "turbo.json"), "utf8")).toBe(
        rootText
      );
      expect(stdoutSpy).toHaveBeenCalled();

      stdoutSpy.mockClear();

      const writeResult = renamePipeline.transformer({
        root,
        options: { ...DEFAULT_OPTIONS, dryRun: false, print: true }
      });
      expect(writeResult.fatalError).toBeUndefined();
      expect(writeResult.changes["turbo.json"].action).toBe("modified");
      expect(fs.readFileSync(path.join(root, "turbo.json"), "utf8")).toContain(
        '"tasks"'
      );
      expect(stdoutSpy).toHaveBeenCalled();
    });
  });

  describe("repeat application and cache busting", () => {
    it("is idempotent on repeat runs and preserves comments byte-for-byte", () => {
      const root = scratchRoot();
      writeFiles(root, {
        "package.json": JSON.stringify({
          name: "monorepo",
          workspaces: ["packages/*"]
        }),
        "turbo.json": [
          "{",
          "  // Root comment",
          '  "pipeline": {',
          '    "build": {}',
          "  }",
          "}",
          ""
        ].join("\n"),
        "packages/app/package.json": JSON.stringify({ name: "app" }),
        "packages/app/turbo.json": [
          "{",
          "  /* Workspace comment */",
          '  "extends": ["//"],',
          '  "pipeline": {',
          '    "test": {}',
          "  }",
          "}",
          ""
        ].join("\n")
      });

      const transform = defineTurboJsonTransform<LegacyPipelineConfig>({
        name: "idempotent-rename",
        description: "Rename pipeline to tasks",
        introducedIn: "2.0.0",
        idempotent: true,
        edits: ({ file }) =>
          "pipeline" in file.value
            ? [{ kind: "rename", path: ["pipeline"], to: "tasks" }]
            : []
      });

      const firstRun = transform.transformer({
        root,
        options: DEFAULT_OPTIONS
      });
      expect(firstRun.fatalError).toBeUndefined();
      expect(firstRun.changes["turbo.json"].action).toBe("modified");
      expect(
        firstRun.changes[path.join("packages", "app", "turbo.json")].action
      ).toBe("modified");

      const rootAfterFirst = fs.readFileSync(
        path.join(root, "turbo.json"),
        "utf8"
      );
      const appAfterFirst = fs.readFileSync(
        path.join(root, "packages", "app", "turbo.json"),
        "utf8"
      );

      const secondRun = transform.transformer({
        root,
        options: DEFAULT_OPTIONS
      });
      expect(secondRun.fatalError).toBeUndefined();
      expect(secondRun.changes["turbo.json"]).toEqual({
        action: "unchanged",
        additions: 0,
        deletions: 0
      });
      expect(
        secondRun.changes[path.join("packages", "app", "turbo.json")]
      ).toEqual({
        action: "unchanged",
        additions: 0,
        deletions: 0
      });
      expect(fs.readFileSync(path.join(root, "turbo.json"), "utf8")).toBe(
        rootAfterFirst
      );
      expect(
        fs.readFileSync(
          path.join(root, "packages", "app", "turbo.json"),
          "utf8"
        )
      ).toBe(appAfterFirst);
      expect(rootAfterFirst).toContain("// Root comment");
      expect(appAfterFirst).toContain("/* Workspace comment */");
    });

    it("reads fresh workspace configs across sequential transforms on the same root", () => {
      const root = scratchRoot();
      writeFiles(root, {
        "package.json": JSON.stringify({
          name: "monorepo",
          workspaces: ["packages/*"]
        }),
        "turbo.json": '{\n  "pipeline": {\n    "build": {}\n  }\n}\n',
        "packages/lib/package.json": JSON.stringify({ name: "lib" }),
        "packages/lib/turbo.json":
          '{\n  "extends": ["//"],\n  "pipeline": {\n    "build": {}\n  }\n}\n'
      });

      const firstTransform = defineTurboJsonTransform<LegacyPipelineConfig>({
        name: "step-one-rename-pipeline",
        description: "Rename pipeline to tasks",
        introducedIn: "2.0.0",
        edits: ({ file }) =>
          "pipeline" in file.value
            ? [{ kind: "rename", path: ["pipeline"], to: "tasks" }]
            : []
      });

      const secondTransform = defineTurboJsonTransform<LegacyPipelineConfig>({
        name: "step-two-update-tasks",
        description: "Add default outputs to tasks.build",
        introducedIn: "2.0.0",
        edits: ({ file }) =>
          file.value.tasks?.build
            ? [
                {
                  kind: "set",
                  path: ["tasks", "build", "outputs"],
                  value: ["dist/**"]
                }
              ]
            : []
      });

      const firstResult = firstTransform.transformer({
        root,
        options: DEFAULT_OPTIONS
      });
      expect(firstResult.fatalError).toBeUndefined();

      const secondResult = secondTransform.transformer({
        root,
        options: DEFAULT_OPTIONS
      });
      expect(secondResult.fatalError).toBeUndefined();

      const libKey = path.join("packages", "lib", "turbo.json");
      expect(secondResult.changes[libKey].action).toBe("modified");

      const libAfter = JSON.parse(
        fs.readFileSync(
          path.join(root, "packages", "lib", "turbo.json"),
          "utf8"
        )
      ) as LegacyPipelineConfig;
      expect(libAfter.tasks?.build?.outputs).toEqual(["dist/**"]);
    });
  });

  describe("scope, isRoot, and skip options", () => {
    it("respects scope: 'root-only' and leaves workspace configs untouched", () => {
      const root = scratchRoot();
      const workspaceBefore =
        '{\n  "extends": ["//"],\n  "pipeline": {\n    "build": {}\n  }\n}\n';

      writeFiles(root, {
        "package.json": JSON.stringify({
          name: "monorepo",
          workspaces: ["packages/*"]
        }),
        "turbo.json": '{\n  "pipeline": {\n    "build": {}\n  }\n}\n',
        "packages/a/package.json": JSON.stringify({ name: "a" }),
        "packages/a/turbo.json": workspaceBefore
      });

      const transform = defineTurboJsonTransform<LegacyPipelineConfig>({
        name: "root-only-transform",
        description: "Only rename root pipeline",
        introducedIn: "2.0.0",
        scope: "root-only",
        edits: ({ file }) =>
          "pipeline" in file.value
            ? [{ kind: "rename", path: ["pipeline"], to: "tasks" }]
            : []
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError).toBeUndefined();
      expect(Object.keys(result.changes)).toEqual(["turbo.json"]);
      expect(result.changes["turbo.json"].action).toBe("modified");
      expect(
        fs.readFileSync(path.join(root, "packages", "a", "turbo.json"), "utf8")
      ).toBe(workspaceBefore);
    });

    it("distinguishes root and workspace targets via isRoot and forwards options", () => {
      const root = scratchRoot();
      writeFiles(root, {
        "package.json": JSON.stringify({
          name: "monorepo",
          workspaces: ["packages/*"]
        }),
        "turbo.json": '{\n  "tasks": {\n    "build": {}\n  }\n}\n',
        "packages/a/package.json": JSON.stringify({ name: "a" }),
        "packages/a/turbo.json":
          '{\n  "extends": ["//"],\n  "tasks": {\n    "build": {}\n  }\n}\n'
      });

      const seenToVersions: Array<string | undefined> = [];
      const transform = defineTurboJsonTransform<LegacyPipelineConfig>({
        name: "root-and-shared-edits",
        description:
          "Set root-only globalPassThroughEnv and shared task outputs",
        introducedIn: "2.0.0",
        edits: ({ isRoot, options }) => {
          seenToVersions.push(options.toVersion);
          const edits: Array<TurboJsonEdit> = [
            {
              kind: "set",
              path: ["tasks", "build", "outputs"],
              value: ["dist/**"]
            }
          ];
          if (isRoot) {
            edits.unshift({
              kind: "set",
              path: ["globalPassThroughEnv"],
              value: ["CI"]
            });
          }
          return edits;
        }
      });

      const result = transform.transformer({
        root,
        options: { ...DEFAULT_OPTIONS, toVersion: "2.5.0" }
      });

      expect(result.fatalError).toBeUndefined();
      expect(seenToVersions).toEqual(["2.5.0", "2.5.0"]);

      const rootAfter = JSON.parse(
        fs.readFileSync(path.join(root, "turbo.json"), "utf8")
      ) as LegacyPipelineConfig;
      const pkgAfter = JSON.parse(
        fs.readFileSync(path.join(root, "packages", "a", "turbo.json"), "utf8")
      ) as LegacyPipelineConfig;

      expect(rootAfter.globalPassThroughEnv).toEqual(["CI"]);
      expect(rootAfter.tasks?.build?.outputs).toEqual(["dist/**"]);
      expect(pkgAfter.globalPassThroughEnv).toBeUndefined();
      expect(pkgAfter.tasks?.build?.outputs).toEqual(["dist/**"]);
    });

    it("runs skip before config lookup and returns empty changes without error", () => {
      const root = scratchRoot();
      const consoleSpy = jest.spyOn(console, "log").mockReturnValue(undefined);

      const skipWithMessage = defineTurboJsonTransform({
        name: "skippable",
        description: "Skips when not applicable",
        introducedIn: "2.0.0",
        skip: ({ options }) =>
          options.toVersion === "1.0.0" ? "Not needed for v1" : undefined,
        edits: () => []
      });

      const skippedResult = skipWithMessage.transformer({
        root,
        options: { ...DEFAULT_OPTIONS, toVersion: "1.0.0" }
      });
      expect(skippedResult).toEqual({ changes: {} });
      expect(skippedResult.fatalError).toBeUndefined();
      expect(consoleSpy).toHaveBeenCalledWith(
        expect.anything(),
        "Not needed for v1",
        ""
      );

      consoleSpy.mockClear();

      const skipSilently = defineTurboJsonTransform({
        name: "silent-skip",
        description: "Skips silently with empty reason",
        introducedIn: "2.0.0",
        skip: () => "",
        edits: () => []
      });

      const silentResult = skipSilently.transformer({
        root,
        options: DEFAULT_OPTIONS
      });
      expect(silentResult).toEqual({ changes: {} });
      expect(silentResult.fatalError).toBeUndefined();
      expect(consoleSpy).not.toHaveBeenCalled();

      const proceedResult = skipWithMessage.transformer({
        root,
        options: { ...DEFAULT_OPTIONS, toVersion: "2.0.0" }
      });
      expect(proceedResult.fatalError?.message).toBe(
        `No turbo.json or turbo.jsonc found at ${root}. Is the path correct?`
      );
    });
  });

  describe("regressions and error handling", () => {
    it("visits root once and each workspace config once in deterministic sorted order", () => {
      const root = scratchRoot();
      writeFiles(root, {
        "package.json": JSON.stringify({
          name: "monorepo",
          workspaces: ["apps/*", "packages/*", "packages/..pkg"]
        }),
        "turbo.json": '{\n  "tasks": {}\n}\n',
        "packages/zeta/package.json": JSON.stringify({ name: "zeta" }),
        "packages/zeta/turbo.json":
          '{\n  "extends": ["//"],\n  "tasks": {}\n}\n',
        "packages/alpha/package.json": JSON.stringify({ name: "alpha" }),
        "packages/alpha/turbo.json":
          '{\n  "extends": ["//"],\n  "tasks": {}\n}\n',
        "packages/..pkg/package.json": JSON.stringify({ name: "dotdot" }),
        "packages/..pkg/turbo.json":
          '{\n  "extends": ["//"],\n  "tasks": {}\n}\n',
        "apps/web/package.json": JSON.stringify({ name: "web" }),
        "apps/web/turbo.jsonc": '{\n  "extends": ["//"],\n  "tasks": {}\n}\n'
      });

      const visits: Array<{ rel: string; isRoot: boolean }> = [];
      const transform = defineTurboJsonTransform({
        name: "visit-tracker",
        description: "Track visited targets",
        introducedIn: "2.0.0",
        edits: ({ filePath, isRoot }) => {
          visits.push({
            rel: path.relative(root, filePath).split(path.sep).join("/"),
            isRoot
          });
          return [];
        }
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError).toBeUndefined();
      expect(visits).toEqual([
        { rel: "turbo.json", isRoot: true },
        { rel: "apps/web/turbo.jsonc", isRoot: false },
        { rel: "packages/..pkg/turbo.json", isRoot: false },
        { rel: "packages/alpha/turbo.json", isRoot: false },
        { rel: "packages/zeta/turbo.json", isRoot: false }
      ]);
    });

    it("aborts when root package.json contains a legacy turbo key even if turbo.json exists", () => {
      const root = scratchRoot();
      const rootBefore = '{\n  "pipeline": {}\n}\n';
      writeFiles(root, {
        "package.json": JSON.stringify({
          name: "legacy",
          turbo: { pipeline: {} }
        }),
        "turbo.json": rootBefore
      });

      const editsSpy = jest.fn(() => []);
      const transform = defineTurboJsonTransform({
        name: "legacy-check",
        description: "Checks legacy package.json key",
        introducedIn: "2.0.0",
        edits: editsSpy
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError?.message).toBe(
        '"turbo" key detected in package.json. Run `npx @turbo/codemod transform create-turbo-config` first'
      );
      expect(result.changes).toEqual({});
      expect(editsSpy).not.toHaveBeenCalled();
      expect(fs.readFileSync(path.join(root, "turbo.json"), "utf8")).toBe(
        rootBefore
      );
    });

    it("ignores missing or malformed package.json when checking for legacy turbo key", () => {
      const root = scratchRoot();
      writeFiles(root, {
        "package.json": "not valid json",
        "turbo.json": '{\n  "pipeline": {}\n}\n'
      });

      const transform = defineTurboJsonTransform<LegacyPipelineConfig>({
        name: "malformed-pkg-json",
        description: "Ignores unreadable package.json",
        introducedIn: "2.0.0",
        edits: ({ file }) =>
          "pipeline" in file.value
            ? [{ kind: "rename", path: ["pipeline"], to: "tasks" }]
            : []
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });
      expect(result.fatalError).toBeUndefined();
      expect(result.changes["turbo.json"].action).toBe("modified");
    });

    it("aborts when no root turbo.json or turbo.jsonc exists", () => {
      const root = scratchRoot();
      writeFiles(root, {
        "package.json": JSON.stringify({ name: "empty" })
      });

      const transform = defineTurboJsonTransform({
        name: "missing-root",
        description: "Missing root config",
        introducedIn: "2.0.0",
        edits: () => []
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError?.message).toBe(
        `No turbo.json or turbo.jsonc found at ${root}. Is the path correct?`
      );
      expect(result.changes).toEqual({});
    });

    it("aborts cleanly when both turbo.json and turbo.jsonc exist at root", () => {
      const root = scratchRoot();
      writeFiles(root, {
        "package.json": JSON.stringify({ name: "both-root" }),
        "turbo.json": '{"tasks": {}}',
        "turbo.jsonc": '{"tasks": {}}'
      });

      const transform = defineTurboJsonTransform({
        name: "both-root",
        description: "Both root configs exist",
        introducedIn: "2.0.0",
        edits: () => []
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError?.message).toContain(
        "Found both turbo.json and turbo.jsonc"
      );
      expect(result.changes).toEqual({});
    });

    it("aborts cleanly without modifying root when a workspace has both turbo.json and turbo.jsonc", () => {
      const root = scratchRoot();
      const rootBefore = '{\n  "pipeline": {}\n}\n';
      writeFiles(root, {
        "package.json": JSON.stringify({
          name: "monorepo",
          workspaces: ["packages/*"]
        }),
        "turbo.json": rootBefore,
        "packages/dup/package.json": JSON.stringify({ name: "dup" }),
        "packages/dup/turbo.json": '{"extends": ["//"], "pipeline": {}}',
        "packages/dup/turbo.jsonc": '{"extends": ["//"], "pipeline": {}}'
      });

      const transform = defineTurboJsonTransform<LegacyPipelineConfig>({
        name: "dup-workspace-config",
        description: "Rename pipeline",
        introducedIn: "2.0.0",
        edits: ({ file }) =>
          "pipeline" in file.value
            ? [{ kind: "rename", path: ["pipeline"], to: "tasks" }]
            : []
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError?.message).toContain(
        "Found both turbo.json and turbo.jsonc"
      );
      expect(result.changes).toEqual({});
      expect(fs.readFileSync(path.join(root, "turbo.json"), "utf8")).toBe(
        rootBefore
      );
    });

    it("aborts cleanly when root turbo.json contains invalid JSONC", () => {
      const root = scratchRoot();
      writeFiles(root, {
        "package.json": JSON.stringify({ name: "broken-json" }),
        "turbo.json": '{ "tasks": [ }'
      });

      const transform = defineTurboJsonTransform({
        name: "invalid-root-jsonc",
        description: "Invalid JSONC in root",
        introducedIn: "2.0.0",
        edits: () => []
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError?.message).toContain("Could not read turbo.json");
      expect(result.changes).toEqual({});
    });

    it("aborts cleanly when a workspace turbo.json contains invalid JSONC", () => {
      const root = scratchRoot();
      const rootBefore = '{\n  "pipeline": {\n    "build": {}\n  }\n}\n';
      writeFiles(root, {
        "package.json": JSON.stringify({
          name: "broken-workspace",
          workspaces: ["packages/*"]
        }),
        "turbo.json": rootBefore,
        "packages/broken/package.json": JSON.stringify({ name: "broken" }),
        "packages/broken/turbo.json": '{ "extends": ["//"], "pipeline": [ }'
      });

      const transform = defineTurboJsonTransform<LegacyPipelineConfig>({
        name: "invalid-workspace-jsonc",
        description: "Invalid JSONC in workspace",
        introducedIn: "2.0.0",
        edits: ({ file }) =>
          "pipeline" in file.value
            ? [{ kind: "rename", path: ["pipeline"], to: "tasks" }]
            : []
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError?.message).toContain(
        `Could not read ${path.join("packages", "broken", "turbo.json")}`
      );
      expect(result.changes).toEqual({});
      expect(fs.readFileSync(path.join(root, "turbo.json"), "utf8")).toBe(
        rootBefore
      );
    });

    it("aborts atomically without writing root when a workspace edit fails", () => {
      const root = scratchRoot();
      const rootBefore = '{\n  "pipeline": {\n    "build": {}\n  }\n}\n';
      const pkgBefore = '{\n  "extends": ["//"],\n  "tasks": {}\n}\n';

      writeFiles(root, {
        "package.json": JSON.stringify({
          name: "monorepo",
          workspaces: ["packages/*"]
        }),
        "turbo.json": rootBefore,
        "packages/failing/package.json": JSON.stringify({ name: "failing" }),
        "packages/failing/turbo.json": pkgBefore
      });

      const transform = defineTurboJsonTransform({
        name: "failing-workspace-edit",
        description: "Unconditionally renames pipeline even when missing",
        introducedIn: "2.0.0",
        edits: () => [{ kind: "rename", path: ["pipeline"], to: "tasks" }]
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError?.message).toContain(
        `Failed to edit ${path.join("packages", "failing", "turbo.json")}`
      );
      expect(result.fatalError?.message).toContain("cannot rename pipeline");
      expect(result.changes).toEqual({});
      expect(fs.readFileSync(path.join(root, "turbo.json"), "utf8")).toBe(
        rootBefore
      );
      expect(
        fs.readFileSync(
          path.join(root, "packages", "failing", "turbo.json"),
          "utf8"
        )
      ).toBe(pkgBefore);
    });

    it("aborts atomically when the edits callback throws directly", () => {
      const root = scratchRoot();
      const rootBefore = '{\n  "pipeline": {}\n}\n';
      writeFiles(root, {
        "package.json": JSON.stringify({ name: "thrower" }),
        "turbo.json": rootBefore
      });

      const transform = defineTurboJsonTransform({
        name: "throwing-edits",
        description: "Throws inside edits callback",
        introducedIn: "2.0.0",
        edits: () => {
          throw new Error("unexpected failure");
        }
      });

      const result = transform.transformer({ root, options: DEFAULT_OPTIONS });

      expect(result.fatalError?.message).toBe(
        "Failed to edit turbo.json: unexpected failure"
      );
      expect(result.changes).toEqual({});
      expect(fs.readFileSync(path.join(root, "turbo.json"), "utf8")).toBe(
        rootBefore
      );
    });

    it("does not escape to a parent repo when target root turbo.json has extends", () => {
      const parentRoot = scratchRoot();
      const parentTurboBefore = '{\n  "pipeline": {\n    "build": {}\n  }\n}\n';
      const siblingTurboBefore =
        '{\n  "extends": ["//"],\n  "pipeline": {\n    "lint": {}\n  }\n}\n';
      const childTurboBefore =
        '{\n  "extends": ["//"],\n  "pipeline": {\n    "test": {}\n  }\n}\n';

      writeFiles(parentRoot, {
        "package.json": JSON.stringify({
          name: "parent-repo",
          workspaces: ["packages/*"]
        }),
        "turbo.json": parentTurboBefore,
        "packages/sibling/package.json": JSON.stringify({ name: "sibling" }),
        "packages/sibling/turbo.json": siblingTurboBefore,
        "packages/sibling/turbo.jsonc": siblingTurboBefore,
        "packages/child/package.json": JSON.stringify({ name: "child" }),
        "packages/child/turbo.json": childTurboBefore
      });

      const childRoot = path.join(parentRoot, "packages", "child");
      const visited: Array<{ filePath: string; isRoot: boolean }> = [];

      const transform = defineTurboJsonTransform<LegacyPipelineConfig>({
        name: "nested-child-transform",
        description: "Rename pipeline without escaping to parent",
        introducedIn: "2.0.0",
        edits: ({ file, filePath, isRoot }) => {
          visited.push({ filePath: path.resolve(filePath), isRoot });
          return "pipeline" in file.value
            ? [{ kind: "rename", path: ["pipeline"], to: "tasks" }]
            : [];
        }
      });

      const result = transform.transformer({
        root: childRoot,
        options: DEFAULT_OPTIONS
      });

      expect(result.fatalError).toBeUndefined();
      expect(visited).toEqual([
        {
          filePath: path.resolve(childRoot, "turbo.json"),
          isRoot: true
        }
      ]);
      expect(Object.keys(result.changes)).toEqual(["turbo.json"]);
      expect(result.changes["turbo.json"].action).toBe("modified");

      expect(fs.readFileSync(path.join(parentRoot, "turbo.json"), "utf8")).toBe(
        parentTurboBefore
      );
      expect(
        fs.readFileSync(
          path.join(parentRoot, "packages", "sibling", "turbo.json"),
          "utf8"
        )
      ).toBe(siblingTurboBefore);
      expect(
        fs.readFileSync(path.join(childRoot, "turbo.json"), "utf8")
      ).toContain('"tasks"');
    });
  });
});
