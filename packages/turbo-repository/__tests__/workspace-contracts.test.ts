import { describe, it, type TestContext } from "node:test";
import { strict as assert } from "node:assert";
import * as fs from "node:fs";
import { cp, mkdtemp, realpath, rm } from "node:fs/promises";
import * as os from "node:os";
import * as path from "node:path";
import {
  StaticWorkspace,
  Workspace,
  type Package,
  type StaticPackage
} from "../js/dist/index.js";

const CONFORMANCE_TABLE = path.resolve(
  __dirname,
  "../../../crates/turborepo-repository/tests/fixtures/repository-conformance/cases.json"
);

const WORKSPACES_FIXTURES = path.resolve(
  __dirname,
  "../../turbo-workspaces/__fixtures__"
);

type Family = "npm" | "pnpm" | "yarn" | "bun" | "vlt" | "nub" | "aube";
type Answer = Family | "unresolved";

interface ConformanceCase {
  name: string;
  files: Record<string, string | object>;
  expected?: Answer;
  divergence?: {
    rust: Answer;
    typescript: Answer;
    policy: string;
  };
  rust: {
    manager?: string;
    display?: string;
    error?: unknown;
    declaration_error?: unknown;
    detect?: string | { error: unknown };
    lockfile?: string;
  };
}

interface NativeExpectation {
  workspaceManager: string;
  staticKind: Family;
}

function configName(manager: string): string {
  if (manager.startsWith("nub:")) {
    return "nub";
  }
  if (manager.startsWith("aube:")) {
    return "aube";
  }
  return manager;
}

function familyName(manager: string): Family {
  const name = configName(manager);
  if (name === "pnpm6" || name === "pnpm9") {
    return "pnpm";
  }
  if (name === "berry") {
    return "yarn";
  }
  return name as Family;
}

function detectFallbackFromFiles(
  files: Record<string, string | object>
): string | null {
  const detected: string[] = [];
  if ("package-lock.json" in files) {
    detected.push("npm");
  }
  if ("pnpm-lock.yaml" in files) {
    detected.push("pnpm");
  }
  if ("vlt-lock.json" in files) {
    detected.push("vlt");
  }
  if ("bun.lock" in files) {
    detected.push("bun");
  }
  if ("aube-lock.yaml" in files) {
    detected.push("aube:pnpm9");
  }
  if ("yarn.lock" in files) {
    const content = files["yarn.lock"];
    if (
      typeof content === "string" &&
      (content.includes("yarn lockfile v1") || content.includes("__metadata:"))
    ) {
      detected.push(content.includes("__metadata:") ? "berry" : "yarn");
    } else {
      return null;
    }
  }
  return detected.length === 1 ? detected[0]! : null;
}

function expectedNativeOutcome(
  rawCase: ConformanceCase
): NativeExpectation | "rejected" {
  const answer = rawCase.expected ?? rawCase.divergence?.rust;
  if (answer === undefined) {
    throw new Error(`${rawCase.name} states no expected answer`);
  }
  if (answer !== "unresolved") {
    if (!rawCase.rust.manager) {
      throw new Error(`${rawCase.name} is resolved without rust.manager`);
    }
    return {
      workspaceManager: configName(rawCase.rust.manager),
      staticKind: familyName(rawCase.rust.manager)
    };
  }

  // @turbo/repository applies DetectKeepingDeclaration when strict declaration
  // resolution fails, falling back to an unambiguous lockfile on disk.
  if (typeof rawCase.rust.detect === "string") {
    return {
      workspaceManager: configName(rawCase.rust.detect),
      staticKind: familyName(rawCase.rust.detect)
    };
  }
  if (rawCase.rust.detect && typeof rawCase.rust.detect === "object") {
    return "rejected";
  }

  const fallback = detectFallbackFromFiles(rawCase.files);
  if (fallback === null) {
    return "rejected";
  }
  return {
    workspaceManager: configName(fallback),
    staticKind: familyName(fallback)
  };
}

function materialize(
  baseDir: string,
  files: Record<string, string | object>
): string {
  for (const [relativePath, contents] of Object.entries(files)) {
    const filePath = path.join(baseDir, relativePath);
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
    const text =
      typeof contents === "string"
        ? contents
        : JSON.stringify(contents, null, 2);
    fs.writeFileSync(filePath, text);
  }
  return baseDir;
}

function packageIdentities(
  packages: ReadonlyArray<
    Pick<Package | StaticPackage, "name" | "relativePath">
  >
) {
  return packages.map(({ name, relativePath }) => ({ name, relativePath }));
}

const JS_MANAGER_FIXTURES = [
  { manager: "bun", lockfile: "bun.lockb" },
  { manager: "npm", lockfile: "package-lock.json" },
  { manager: "pnpm", lockfile: "pnpm-lock.yaml" },
  { manager: "vlt", lockfile: "vlt-lock.json" },
  { manager: "yarn", lockfile: "yarn.lock" }
] as const;

const EXPECTED_MONOREPO_PACKAGES = [
  { name: "docs", relativePath: path.join("apps", "docs") },
  { name: "web", relativePath: path.join("apps", "web") },
  { name: "tsconfig", relativePath: path.join("packages", "tsconfig") },
  { name: "ui", relativePath: path.join("packages", "ui") }
];

const EXPECTED_MONOREPO_GRAPH: Record<
  string,
  { dependencies: string[]; dependents: string[] }
> = {
  [path.join("apps", "docs")]: {
    dependencies: [
      path.join("packages", "tsconfig"),
      path.join("packages", "ui")
    ],
    dependents: []
  },
  [path.join("apps", "web")]: {
    dependencies: [
      path.join("packages", "tsconfig"),
      path.join("packages", "ui")
    ],
    dependents: []
  },
  [path.join("packages", "tsconfig")]: {
    dependencies: [],
    dependents: [
      path.join("apps", "docs"),
      path.join("apps", "web"),
      path.join("packages", "ui")
    ]
  },
  [path.join("packages", "ui")]: {
    dependencies: [path.join("packages", "tsconfig")],
    dependents: [path.join("apps", "docs"), path.join("apps", "web")]
  }
};

describe("native discovery and JS workspace contracts", () => {
  it("aligns Workspace and StaticWorkspace with the shared repository-conformance matrix", async (t: TestContext) => {
    const table = JSON.parse(fs.readFileSync(CONFORMANCE_TABLE, "utf8")) as {
      cases: ConformanceCase[];
    };
    const rootBase = await realpath(
      await mkdtemp(path.join(os.tmpdir(), "turbo-repo-conformance-"))
    );
    t.after(() => rm(rootBase, { recursive: true, force: true }));

    for (const [index, rawCase] of table.cases.entries()) {
      const dir = materialize(
        path.join(rootBase, `case-${index}`),
        rawCase.files
      );
      const expected = expectedNativeOutcome(rawCase);

      if (expected === "rejected") {
        await assert.rejects(
          () => Workspace.find(dir, { skipPackageGraph: true }),
          `${rawCase.name}: Workspace.find should reject`
        );
        await assert.rejects(
          () => StaticWorkspace.find(dir),
          `${rawCase.name}: StaticWorkspace.find should reject`
        );
        continue;
      }

      const workspace = await Workspace.find(dir, { skipPackageGraph: true });
      const staticWorkspace = await StaticWorkspace.find(dir);

      assert.equal(
        workspace.packageManager.name,
        expected.workspaceManager,
        `${rawCase.name}: Workspace.packageManager.name`
      );
      assert.deepEqual(
        staticWorkspace.workspaceRoots(),
        [
          {
            toolchain: "javascript",
            kind: expected.staticKind,
            relativePath: ""
          }
        ],
        `${rawCase.name}: StaticWorkspace.workspaceRoots()`
      );
    }
  });

  for (const { manager, lockfile } of JS_MANAGER_FIXTURES) {
    it(`matches JS workspace identities, public ordering, and change classification for ${manager} monorepo`, async () => {
      const dir = path.join(WORKSPACES_FIXTURES, manager, "monorepo");
      const workspace = await Workspace.find(dir);
      const staticWorkspace = await StaticWorkspace.find(dir);

      assert.equal(workspace.isMultiPackage, true);
      assert.equal(workspace.packageManager.name, manager);
      assert.equal(staticWorkspace.dependencyGraphComplete, true);
      assert.equal(staticWorkspace.affectednessComplete, true);
      assert.deepEqual(staticWorkspace.unloadedToolchains, []);
      assert.deepEqual(staticWorkspace.workspaceRoots(), [
        { toolchain: "javascript", kind: manager, relativePath: "" }
      ]);

      const workspacePackages = await workspace.findPackages();
      const staticPackages = await staticWorkspace.findPackages();

      assert.deepEqual(
        packageIdentities(workspacePackages),
        EXPECTED_MONOREPO_PACKAGES
      );
      assert.deepEqual(
        packageIdentities(staticPackages),
        EXPECTED_MONOREPO_PACKAGES
      );
      assert.deepEqual(
        staticPackages,
        EXPECTED_MONOREPO_PACKAGES.map(({ name, relativePath }) => ({
          name,
          absolutePath: path.join(dir, relativePath),
          relativePath,
          manifestPath: path.join(relativePath, "package.json"),
          toolchain: "javascript"
        }))
      );

      const graph = await workspace.findPackagesWithGraph();
      const normalizedGraph = Object.fromEntries(
        Object.entries(graph)
          .sort(([left], [right]) => left.localeCompare(right))
          .map(([pkgPath, details]) => [
            pkgPath,
            {
              dependencies: [...details.dependencies].sort(),
              dependents: [...details.dependents].sort()
            }
          ])
      );
      assert.deepEqual(normalizedGraph, EXPECTED_MONOREPO_GRAPH);

      const changeCases: ReadonlyArray<{
        label: string;
        files: string[];
        workspaceExpected: ReadonlyArray<{
          name: string;
          relativePath: string;
        }>;
        staticExpected: ReadonlyArray<{ name: string; relativePath: string }>;
        conservative: boolean;
      }> = [
        {
          label: "empty change set",
          files: [],
          workspaceExpected: [],
          staticExpected: [],
          conservative: false
        },
        {
          label: "leaf app file",
          files: [path.join("apps", "web", "index.ts")],
          workspaceExpected: [EXPECTED_MONOREPO_PACKAGES[1]!],
          staticExpected: [EXPECTED_MONOREPO_PACKAGES[1]!],
          conservative: false
        },
        {
          label: "internal ui library file",
          files: [path.join("packages", "ui", "index.ts")],
          workspaceExpected: [EXPECTED_MONOREPO_PACKAGES[3]!],
          staticExpected: [
            EXPECTED_MONOREPO_PACKAGES[0]!,
            EXPECTED_MONOREPO_PACKAGES[1]!,
            EXPECTED_MONOREPO_PACKAGES[3]!
          ],
          conservative: false
        },
        {
          label: "root shared tsconfig package file",
          files: [path.join("packages", "tsconfig", "base.json")],
          workspaceExpected: [EXPECTED_MONOREPO_PACKAGES[2]!],
          staticExpected: EXPECTED_MONOREPO_PACKAGES,
          conservative: false
        },
        {
          label: "root package.json",
          files: ["package.json"],
          workspaceExpected: EXPECTED_MONOREPO_PACKAGES,
          staticExpected: EXPECTED_MONOREPO_PACKAGES,
          conservative: false
        },
        {
          label: `lockfile (${lockfile})`,
          files: [lockfile],
          workspaceExpected: EXPECTED_MONOREPO_PACKAGES,
          staticExpected: EXPECTED_MONOREPO_PACKAGES,
          conservative: false
        },
        {
          label: "unowned root file",
          files: [path.join("unowned", "file.txt")],
          workspaceExpected: EXPECTED_MONOREPO_PACKAGES,
          staticExpected: EXPECTED_MONOREPO_PACKAGES,
          conservative: false
        },
        {
          label: "package manifest topology edit",
          files: [path.join("apps", "web", "package.json")],
          workspaceExpected: [EXPECTED_MONOREPO_PACKAGES[1]!],
          staticExpected: EXPECTED_MONOREPO_PACKAGES,
          conservative: true
        }
      ];

      for (const {
        label,
        files,
        workspaceExpected,
        staticExpected,
        conservative
      } of changeCases) {
        assert.deepEqual(
          packageIdentities(await workspace.affectedPackages(files)),
          workspaceExpected,
          `${manager} Workspace.affectedPackages(${label})`
        );

        const candidates = await staticWorkspace.affectedCandidates(files);
        assert.equal(
          candidates.conservative,
          conservative,
          `${manager} StaticWorkspace.affectedCandidates(${label}).conservative`
        );
        assert.deepEqual(
          packageIdentities(candidates.packages),
          staticExpected,
          `${manager} StaticWorkspace.affectedCandidates(${label}).packages`
        );
      }
    });

    it(`matches JS single-package workspace contract for ${manager} non-monorepo`, async (t: TestContext) => {
      // Copy outside the enclosing Turborepo repository so root inference
      // resolves the standalone fixture rather than walking up into this repo.
      const dir = await realpath(
        await mkdtemp(path.join(os.tmpdir(), `turbo-repo-${manager}-single-`))
      );
      t.after(() => rm(dir, { recursive: true, force: true }));
      await cp(path.join(WORKSPACES_FIXTURES, manager, "non-monorepo"), dir, {
        recursive: true
      });

      const workspace = await Workspace.find(dir);
      const staticWorkspace = await StaticWorkspace.find(dir);

      assert.equal(workspace.isMultiPackage, false);
      assert.equal(workspace.packageManager.name, manager);
      assert.deepEqual(await workspace.findPackages(), []);

      assert.equal(staticWorkspace.dependencyGraphComplete, true);
      assert.equal(staticWorkspace.affectednessComplete, true);
      assert.deepEqual(staticWorkspace.unloadedToolchains, []);
      assert.deepEqual(staticWorkspace.workspaceRoots(), [
        { toolchain: "javascript", kind: manager, relativePath: "" }
      ]);
      assert.deepEqual(await staticWorkspace.findPackages(), []);
    });
  }
});
