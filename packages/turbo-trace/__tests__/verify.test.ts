import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  symlinkSync,
  writeFileSync,
  rmSync
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  jest
} from "@jest/globals";
import { withTurboTrace } from "../src/jest";
import { commandLine, loadedJestConfig, switchedOn } from "../src/jest/host";
import { HARMLESS_PROJECT_KEYS, runDiffers } from "../src/jest/verify";
import type { JestTest } from "../src/jest/verify";
import { loadSelection } from "../src/selection";
import type { Selection } from "../src/selection";
import {
  canonical,
  codeImports,
  conditionsDiffer,
  differingKeys,
  importedByStrings,
  installed,
  named,
  namedPaths,
  nodeOptions,
  npmClosure,
  pnpmClosure,
  pnpmDocuments,
  processDiffers,
  readingOf,
  same,
  unread,
  unreadModule,
  words,
  yarnClosure
} from "../src/verify";
import {
  exportConditionsDiffer,
  readingDiffers as jestReadingDiffers,
  thresholdsChecked as jestThresholds,
  typesChecked
} from "../src/jest/verify";
import { turboTrace } from "../src/vitest";
import {
  comparable,
  configDiffers,
  HARMLESS_KEYS,
  readingDiffers as vitestReadingDiffers,
  thresholdsChecked as vitestThresholds,
  mainFieldsDiffer,
  viteConditions
} from "../src/vitest/verify";

// What a document of `turbo run` says of the run it was made for, and what
// the plugins do when the run they are in is another one: every test file
// is kept, and one line says which assumption does not hold.

jest.mock("../src/jest/host", () => ({
  ...jest.requireActual<object>("../src/jest/host"),
  defaultSequencer: () => join(__dirname, "..", "src", "jest", "host.ts"),
  loadedJestConfig: jest.fn(),
  // The words of jest's command: by default those of a program that starts
  // jest itself, which are not seen.
  commandLine: jest.fn()
}));

const reader = jest.mocked(loadedJestConfig);
const command = jest.mocked(commandLine);

let repo: string;
let stderr: jest.SpiedFunction<typeof process.stderr.write>;
let count = 0;

const document = (over: Record<string, unknown> = {}) => ({
  version: 3,
  runAll: false,
  runWhole: { jest: [], vitest: [] },
  files: ["packages/a/a.test.js"],
  unselected: ["packages/a/b.test.js"],
  total: 2,
  assumptions: {
    jest: {
      cwd: "packages/a",
      config: "packages/a/jest.config.js",
      preloads: [],
      inputs: ["packages/a/jest.config.js"],
      directories: ["packages/a"],
      conditions: ["node", "import", "require", "default"],
      conditionNames: []
    },
    vitest: {
      cwd: "packages/a",
      config: "packages/a/vitest.config.ts",
      preloads: [],
      inputs: ["packages/a/vitest.config.ts"],
      directories: [],
      conditions: ["node", "import", "require", "default"],
      conditionNames: [],
      mainFields: ["browser", "module", "jsnext:main", "jsnext", "main"]
    }
  },
  ...over
});

function select(runner: string, over: Record<string, unknown> = {}): Selection {
  count += 1;
  const path = join(repo, `selection-${count}.json`);
  writeFileSync(path, JSON.stringify(document(over)));
  process.env.TURBO_TRACE_SELECTION = path;
  const selection = loadSelection(runner);
  if (!selection) {
    throw new Error("no selection");
  }
  return selection;
}

const said = () =>
  stderr.mock.calls
    .map(([line]) => String(line))
    .filter((line) => line.includes("running every test"));

beforeEach(() => {
  repo = realpathSync(mkdtempSync(join(tmpdir(), "turbo-trace-")));
  mkdirSync(join(repo, "packages/a"), { recursive: true });
  for (const file of ["a.test.js", "b.test.js"]) {
    writeFileSync(join(repo, "packages/a", file), "");
  }
  jest.spyOn(process, "cwd").mockReturnValue(join(repo, "packages/a"));
  stderr = jest.spyOn(process.stderr, "write").mockReturnValue(true);
  delete process.env.NODE_OPTIONS;
  delete process.env.NODE_PATH;
});

afterEach(() => {
  delete process.env.TURBO_TRACE_SELECTION;
  delete process.env.NODE_OPTIONS;
  delete process.env.VITEST;
  jest.restoreAllMocks();
  reader.mockReset();
});

describe("the options node runs with", () => {
  const check = (options: string[], preloads: string[] = []) =>
    nodeOptions(options, preloads, "/repo", "/repo/packages/a");

  it.each([
    [[]],
    [["--max-old-space-size=4096"]],
    [["--experimental-vm-modules", "--no-warnings"]],
    [["--stack-trace-limit", "100", "--enable-source-maps"]]
  ])("are those of the run for %j", (options) => {
    expect(check(options)).toBeUndefined();
  });

  it.each([
    [["--require", "./pre.js"], "node preloads ./pre.js"],
    [["--require=./pre.js"], "node preloads ./pre.js"],
    [["-r", "ts-node/register"], "node preloads ts-node/register"],
    [["--import", "tsx"], "node preloads tsx"],
    [["--import=/repo/tools/hook.mjs"], "node preloads /repo/tools/hook.mjs"],
    // A loader changes how every module is found: no list accounts for it.
    [["--loader", "ts-node/esm"], "node runs with --loader"],
    [["--loader=./l.mjs"], "node runs with --loader=./l.mjs"],
    [
      ["--experimental-loader=./l.mjs"],
      "node runs with --experimental-loader=./l.mjs"
    ],
    [["--experimental-loader", "x"], "node runs with --experimental-loader"],
    [["--conditions", "development"], "node runs with --conditions"],
    [["--require"], "node runs with --require and no module"],
    [["--conditions=development"], "node runs with --conditions=development"],
    [["-C", "development"], "node runs with -C"],
    [["--preserve-symlinks"], "node runs with --preserve-symlinks"],
    [["-r./pre.js"], "node runs with -r./pre.js"],
    [["--no-warnings", "extra"], "node runs with extra"]
  ])("are not for %j", (options, why) => {
    expect(check(options)).toContain(why);
  });

  it("are those of the run with the preloads the document lists", () => {
    const listed = ["packages/a/pre.js", "tsx", "tools/hook.mjs"];
    expect(check(["--require", "./pre.js"], listed)).toBeUndefined();
    expect(check(["-r", "../a/pre.js"], listed)).toBeUndefined();
    // A package is not a file of the repository: the document cannot list it.
    expect(check(["--import=tsx"], listed)).toContain("node preloads tsx");
    expect(check(["--import", "/repo/tools/hook.mjs"], listed)).toBeUndefined();
    expect(check(["--require", "./other.js"], listed)).toContain("./other.js");
  });

  it("are read from NODE_OPTIONS only when its words can be told apart", () => {
    expect(words(undefined)).toEqual([]);
    expect(words("  ")).toEqual([]);
    expect(words("--require ./pre.js  --no-warnings")).toEqual([
      "--require",
      "./pre.js",
      "--no-warnings"
    ]);
    expect(words('--require "./my pre.js"')).toBeUndefined();
    expect(words("--require ./my\\ pre.js")).toBeUndefined();
  });
});

describe("a preloaded module of an installed package", () => {
  const cwd = () => join(repo, "packages/a");
  const file = (path: string) => {
    mkdirSync(join(repo, path, ".."), { recursive: true });
    writeFileSync(join(repo, path), "");
  };

  it("is one whose real path is inside node_modules", () => {
    file("node_modules/observe/register.js");
    file("node_modules/@scope/observe/index.js");
    // As pnpm installs: a link to the package in its store.
    file("node_modules/.pnpm/linked@1.0.0/node_modules/linked/index.js");
    symlinkSync(
      join(repo, "node_modules/.pnpm/linked@1.0.0/node_modules/linked"),
      join(repo, "node_modules/linked")
    );
    for (const value of [
      "observe/register",
      "observe",
      "@scope/observe",
      "linked",
      join(repo, "node_modules/observe/register.js"),
      "../../node_modules/observe/register.js"
    ]) {
      expect(installed(value, cwd())).toBe(true);
    }
  });

  // An installed package with a manifest, as a package manager leaves it.
  const install = (dir: string, name: string, version = "1.0.0") => {
    file(`${dir}/register.js`);
    writeFileSync(
      join(repo, dir, "package.json"),
      JSON.stringify({ name, version })
    );
  };
  const vouched = ["observe", "linked"];
  const refused = "which is not a package installed from a registry";

  it("is accepted when it is vouched for and npm's lockfile has it from a registry", () => {
    install("node_modules/observe", "observe");
    mkdirSync(cwd(), { recursive: true });
    const lock = (entry: Record<string, unknown>) =>
      writeFileSync(
        join(repo, "package-lock.json"),
        JSON.stringify({
          lockfileVersion: 3,
          packages: { "node_modules/observe": entry }
        })
      );
    const registry = {
      version: "1.0.0",
      resolved: "https://registry.npmjs.org/observe/-/observe-1.0.0.tgz",
      integrity: "sha512-x"
    };
    lock(registry);
    // By its name, and by the path a program resolved it to.
    for (const value of [
      "observe/register",
      join(repo, "node_modules/observe/register.js"),
      "../../node_modules/observe/register.js"
    ]) {
      const options = ["--import", value];
      // Nobody vouches for it: it can read any file of the repository.
      expect(nodeOptions(options, [], repo, cwd())).toContain(
        "the `preloads` option of the plugin can vouch for the installed package observe"
      );
      expect(nodeOptions(options, [], repo, cwd(), vouched)).toBeUndefined();
    }
    const options = ["-r", "observe/register"];
    for (const entry of [
      { ...registry, integrity: undefined },
      { ...registry, resolved: "file:vendor/observe-1.0.0.tgz" },
      { ...registry, link: true },
      { ...registry, version: "2.0.0" },
      {}
    ]) {
      lock(entry);
      expect(nodeOptions(options, [], repo, cwd(), vouched)).toContain(refused);
    }
    // No lockfile says where it came from.
    rmSync(join(repo, "package-lock.json"));
    expect(nodeOptions(options, [], repo, cwd(), vouched)).toContain(refused);
  });

  it("is accepted by pnpm's lockfile, whatever redirects the package", () => {
    const store = "node_modules/.pnpm/linked@1.0.0/node_modules/linked";
    install(store, "linked");
    symlinkSync(join(repo, store), join(repo, "node_modules/linked"));
    mkdirSync(cwd(), { recursive: true });
    const lock = (packages: string) =>
      writeFileSync(
        join(repo, "pnpm-lock.yaml"),
        `lockfileVersion: '9.0'\n\npackages:\n\n${packages}\nsnapshots:\n\n  linked@1.0.0: {}\n`
      );
    const registry =
      "  linked@1.0.0:\n    resolution: {integrity: sha512-x}\n    engines: {node: '>=18'}\n";
    lock(registry);
    for (const value of ["linked/register", join(repo, store, "register.js")]) {
      expect(
        nodeOptions(["-r", value], [], repo, cwd(), vouched)
      ).toBeUndefined();
    }
    const options = ["-r", "linked/register"];
    // An override (of a manifest, of `pnpm-workspace.yaml`, of a hook) to
    // a directory of the repository ends up in the lockfile.
    for (const packages of [
      "  linked@file:vendor/linked:\n    resolution: {directory: vendor/linked, type: directory}\n",
      `${registry}\n  linked@file:vendor/linked:\n    resolution: {directory: vendor/linked, type: directory}\n`,
      "  linked@1.0.0:\n    resolution: {integrity: sha512-x, tarball: file:vendor/linked.tgz}\n",
      "  linked@2.0.0:\n    resolution: {integrity: sha512-x}\n",
      "  other@1.0.0:\n    resolution: {integrity: sha512-x}\n"
    ]) {
      lock(packages);
      expect(nodeOptions(options, [], repo, cwd(), vouched)).toContain(refused);
    }
    // A copy of a directory in the store, under the version of a
    // registry package that the lockfile has too.
    lock(registry);
    const copied =
      "node_modules/.pnpm/linked@file+vendor+linked/node_modules/linked";
    install(copied, "linked");
    expect(
      nodeOptions(
        ["-r", join(repo, copied, "register.js")],
        [],
        repo,
        cwd(),
        vouched
      )
    ).toContain(refused);
    // Lockfiles of earlier versions of pnpm.
    lock(
      "  /linked@1.0.0(peer@2.0.0):\n    resolution: {integrity: sha512-x}\n"
    );
    expect(nodeOptions(options, [], repo, cwd(), vouched)).toBeUndefined();
    lock(
      "  /linked/1.0.0_peer@2.0.0:\n    resolution:\n      integrity: sha512-x\n    dev: true\n"
    );
    expect(nodeOptions(options, [], repo, cwd(), vouched)).toBeUndefined();
  });

  it("is looked up in the workspace's document of a pnpm lockfile with two", () => {
    const store = "node_modules/.pnpm/linked@1.0.0/node_modules/linked";
    install(store, "linked");
    symlinkSync(join(repo, store), join(repo, "node_modules/linked"));
    mkdirSync(cwd(), { recursive: true });
    const document = (importers: string, packages: string) =>
      `lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n${importers}\npackages:\n\n${packages}\nsnapshots:\n\n  linked@1.0.0: {}\n`;
    // The first document is the lockfile of pnpm's own tooling.
    const tooling = (packages: string) =>
      document(
        "    configDependencies: {}\n    packageManagerDependencies:\n      pnpm:\n        specifier: 11.0.0\n        version: 11.0.0\n",
        packages
      );
    const workspace = (packages: string) =>
      document(
        "    dependencies:\n      linked:\n        specifier: ^1.0.0\n        version: 1.0.0\n",
        packages
      );
    const lock = (first: string, second: string) =>
      writeFileSync(
        join(repo, "pnpm-lock.yaml"),
        `---\n${tooling(first)}\n---\n${workspace(second)}`
      );
    const pnpm = "  pnpm@11.0.0:\n    resolution: {integrity: sha512-p}\n";
    const registry = "  linked@1.0.0:\n    resolution: {integrity: sha512-x}\n";
    const directory =
      "  linked@file:vendor/linked:\n    resolution: {directory: vendor/linked, type: directory}\n";
    const options = ["-r", "linked/register"];
    const verdict = () => nodeOptions(options, [], repo, cwd(), vouched);

    lock(pnpm, registry);
    expect(
      pnpmDocuments(readFileSync(join(repo, "pnpm-lock.yaml"), "utf8"))
    ).toEqual({
      environment: tooling(pnpm),
      main: workspace(registry)
    });
    expect(verdict()).toBeUndefined();
    // With the line endings of Windows.
    writeFileSync(
      join(repo, "pnpm-lock.yaml"),
      readFileSync(join(repo, "pnpm-lock.yaml"), "utf8").replace(/\n/g, "\r\n")
    );
    expect(verdict()).toBeUndefined();
    // The entry of the tooling's document is not the one of this copy.
    lock(
      `${pnpm}\n${registry}`,
      "  other@1.0.0:\n    resolution: {integrity: sha512-x}\n"
    );
    expect(verdict()).toContain(refused);
    lock(pnpm, directory);
    expect(verdict()).toContain(refused);
    lock(pnpm, `${registry}\n${directory}`);
    expect(verdict()).toContain(refused);
    // A copy of a directory in the tooling's document: refused as well.
    lock(`${pnpm}\n${directory}`, registry);
    expect(verdict()).toContain(refused);
    // Only the tooling's document: nothing says what the workspace installed.
    writeFileSync(
      join(repo, "pnpm-lock.yaml"),
      `---\n${tooling(`${pnpm}\n${registry}`)}`
    );
    expect(verdict()).toContain(refused);
    // One document, as every lockfile before.
    writeFileSync(join(repo, "pnpm-lock.yaml"), workspace(registry));
    expect(pnpmDocuments(workspace(registry))).toEqual({
      main: workspace(registry)
    });
    expect(verdict()).toBeUndefined();
  });

  // pnpm applies a patch of the repository to the package
  // (`patchedDependencies`). The entry under `packages` stays a registry
  // one, the directory of the store is `<name>@<version>_patch_hash=...`,
  // and the code that is preloaded is the patched one.
  it("is refused when a patch of the repository changes the package", () => {
    const store =
      "node_modules/.pnpm/linked@1.0.0_patch_hash=abc/node_modules/linked";
    install(store, "linked");
    symlinkSync(join(repo, store), join(repo, "node_modules/linked"));
    mkdirSync(cwd(), { recursive: true });
    writeFileSync(
      join(repo, "pnpm-lock.yaml"),
      "lockfileVersion: '9.0'\n\npatchedDependencies:\n  linked@1.0.0:\n    hash: abc\n    path: tools/linked.patch\n\nimporters:\n\n  .:\n    dependencies:\n      linked:\n        specifier: 1.0.0\n        version: 1.0.0(patch_hash=abc)\n\npackages:\n\n  linked@1.0.0:\n    resolution: {integrity: sha512-x}\n\nsnapshots:\n\n  linked@1.0.0(patch_hash=abc): {}\n"
    );
    expect(
      nodeOptions(["-r", "linked/register"], [], repo, cwd(), vouched)
    ).toContain(refused);
  });

  // A dependency of the package that an override links to a directory of
  // the repository is code of the repository that the preload runs.
  it("is refused when a dependency of the package is a directory of the repository", () => {
    const store = "node_modules/.pnpm/linked@1.0.0/node_modules/linked";
    install(store, "linked");
    symlinkSync(join(repo, store), join(repo, "node_modules/linked"));
    file("vendor/helper/index.js");
    symlinkSync(
      join(repo, "vendor/helper"),
      join(repo, "node_modules/.pnpm/linked@1.0.0/node_modules/helper")
    );
    mkdirSync(cwd(), { recursive: true });
    writeFileSync(
      join(repo, "pnpm-lock.yaml"),
      "lockfileVersion: '9.0'\n\noverrides:\n  helper: link:./vendor/helper\n\nimporters:\n\n  .:\n    dependencies:\n      linked:\n        specifier: 1.0.0\n        version: 1.0.0\n\npackages:\n\n  linked@1.0.0:\n    resolution: {integrity: sha512-x}\n\nsnapshots:\n\n  linked@1.0.0:\n    dependencies:\n      helper: link:vendor/helper\n"
    );
    expect(
      nodeOptions(["-r", "linked/register"], [], repo, cwd(), vouched)
    ).toContain(refused);
  });

  it("is refused by pnpm's lockfile for a dependency, at any depth, that no registry answers for", () => {
    const registry = (key: string) =>
      `  ${key}:\n    resolution: {integrity: sha512-x}\n`;
    const lock = (packages: string[], snapshots: string) =>
      `lockfileVersion: '9.0'\n\npackages:\n\n${packages.map(registry).join("\n")}\nsnapshots:\n\n${snapshots}`;
    const all = ["linked@1.0.0", "helper@1.1.0", "'@scope/deep@2.0.0'"];
    const chain = (helper: string, deep = "      '@scope/deep': 2.0.0\n") =>
      `  linked@1.0.0:\n    dependencies:\n${helper}\n  helper@1.1.0(peer@3.0.0):\n    dependencies:\n${deep}    optionalDependencies:\n      peer: 3.0.0\n\n  '@scope/deep@2.0.0': {}\n\n  peer@3.0.0: {}\n`;
    const walk = (text: string) => pnpmClosure(text, ["linked"], "1.0.0");
    expect(
      walk(
        lock([...all, "peer@3.0.0"], chain("      helper: 1.1.0(peer@3.0.0)\n"))
      )?.sort()
    ).toEqual(["@scope/deep", "helper", "peer"]);
    // Another package under the name of a dependency.
    expect(
      walk(
        lock(
          [...all, "peer@3.0.0"],
          chain("      other: helper@1.1.0(peer@3.0.0)\n")
        )
      )?.sort()
    ).toEqual(["@scope/deep", "helper", "other", "peer"]);
    // No dependency at all.
    expect(walk(lock(["linked@1.0.0"], "  linked@1.0.0: {}\n"))).toEqual([]);
    for (const [helper, deep] of [
      // A directory of the repository, a file, a patch, a git repository,
      // the URL of an archive, straight below the package.
      ["      helper: link:vendor/helper\n"],
      ["      helper: file:vendor/helper\n"],
      ["      helper: file:vendor/helper.tgz\n"],
      ["      helper: workspace:*\n"],
      ["      helper: 1.1.0(patch_hash=abc)\n"],
      ["      helper: https://codeload.github.com/owner/helper/tar.gz/abc\n"],
      ["      helper: git+https://github.com/owner/helper.git#abc\n"],
      ["      helper: owner/helper#abc\n"],
      ["      helper: https://example.com/helper-1.1.0.tgz\n"],
      // An entry that is not there, and a line that names none.
      ["      helper: 1.2.0\n"],
      ["      - helper\n"],
      // The same further down.
      [
        "      helper: 1.1.0(peer@3.0.0)\n",
        "      '@scope/deep': link:../../vendor/deep\n"
      ],
      ["      helper: 1.1.0(peer@3.0.0)\n", "      '@scope/deep': 2.1.0\n"],
      ["      helper: 1.1.0(peer@3.0.0)\n", "      missing: 1.0.0\n"]
    ]) {
      expect(walk(lock([...all, "peer@3.0.0"], chain(helper, deep)))).toBe(
        undefined
      );
    }
    // An entry of the walk that is no registry's.
    expect(
      walk(
        `lockfileVersion: '9.0'\n\npackages:\n\n${registry("linked@1.0.0")}\n  helper@1.1.0:\n    resolution: {directory: vendor/helper, type: directory}\n\nsnapshots:\n\n  linked@1.0.0:\n    dependencies:\n      helper: 1.1.0\n\n  helper@1.1.0: {}\n`
      )
    ).toBeUndefined();
    // The package itself has no entry.
    expect(walk(lock(["other@1.0.0"], "  other@1.0.0: {}\n"))).toBeUndefined();
    // Lockfiles of earlier versions of pnpm: the dependencies are with the
    // entry of the package.
    for (const [linked, helper, named] of [
      ["/linked@1.0.0", "/helper@1.1.0(peer@3.0.0)", "1.1.0(peer@3.0.0)"],
      ["/linked/1.0.0", "/helper/1.1.0_peer@3.0.0", "1.1.0_peer@3.0.0"],
      ["/linked/1.0.0", "/helper/1.1.0", "/helper/1.1.0"]
    ]) {
      const old = (dependency: string) =>
        `lockfileVersion: '6.0'\n\npackages:\n\n  ${linked}:\n    resolution: {integrity: sha512-x}\n    dependencies:\n      helper: ${dependency}\n    dev: true\n\n  ${helper}:\n    resolution: {integrity: sha512-x}\n    dev: true\n`;
      expect(walk(old(named))).toEqual(["helper"]);
      expect(walk(old("link:vendor/helper"))).toBeUndefined();
      expect(walk(old("2.0.0"))).toBeUndefined();
    }
    // A walk without an end is given up.
    const many = Array.from({ length: 20002 }, (_, index) => index);
    expect(
      walk(
        lock(
          ["linked@1.0.0", ...many.map((index) => `p${index}@1.0.0`)],
          `  linked@1.0.0:\n    dependencies:\n      p0: 1.0.0\n\n${many
            .map(
              (index) =>
                `  p${index}@1.0.0:\n    dependencies:\n      p${index + 1}: 1.0.0\n`
            )
            .join("\n")}\n  p20002@1.0.0: {}\n`
        )
      )
    ).toBeUndefined();
  });

  it("is refused by npm's lockfile for a dependency, at any depth, that no registry answers for", () => {
    const registry = (name: string, rest: Record<string, unknown> = {}) => ({
      version: "1.0.0",
      resolved: `https://registry.npmjs.org/${name}/-/${name}-1.0.0.tgz`,
      integrity: "sha512-x",
      ...rest
    });
    const packages = (
      helper: Record<string, unknown> | undefined,
      deep: Record<string, unknown> | undefined = registry("deep")
    ) => ({
      "": { name: "root", workspaces: ["packages/*"] },
      "node_modules/observe": registry("observe", {
        dependencies: { helper: "^1.0.0" },
        optionalDependencies: { native: "^1.0.0" },
        peerDependencies: { peer: "*" }
      }),
      "node_modules/helper": registry("helper", { version: "2.0.0" }),
      // The copy that node finds from the package: its own.
      "node_modules/observe/node_modules/helper": helper,
      "node_modules/observe/node_modules/helper/node_modules/deep": deep,
      "node_modules/deep": registry("deep", { version: "3.0.0" })
    });
    const helper = registry("helper", { dependencies: { deep: "^1.0.0" } });
    expect(
      npmClosure(packages(helper), "node_modules/observe")?.sort()
    ).toEqual(["deep", "helper"]);
    // The copy above, when the package has none of its own.
    expect(
      npmClosure(packages(undefined, undefined), "node_modules/observe")
    ).toEqual(["helper"]);
    // A package inside the archive of another.
    expect(
      npmClosure(
        packages(helper, { version: "1.0.0", inBundle: true }),
        "node_modules/observe"
      )?.sort()
    ).toEqual(["deep", "helper"]);
    for (const [first, second] of [
      [{ resolved: "packages/helper", link: true }],
      [registry("helper", { resolved: "file:vendor/helper-1.0.0.tgz" })],
      [
        registry("helper", {
          resolved: "git+ssh://git@github.com/owner/helper.git#abc"
        })
      ],
      [{ version: "1.0.0" }],
      [helper, { resolved: "vendor/deep", link: true }],
      [helper, { version: "1.0.0" }]
    ] as [Record<string, unknown>, Record<string, unknown> | undefined][]) {
      expect(
        npmClosure(
          packages(first, second ?? registry("deep")),
          "node_modules/observe"
        )
      ).toBeUndefined();
    }
    // A dependency that is asked for by the URL of an archive.
    expect(
      npmClosure(
        {
          "node_modules/observe": registry("observe", {
            dependencies: { helper: "https://example.com/helper-1.0.0.tgz" }
          }),
          "node_modules/helper": registry("helper", {
            resolved: "https://example.com/helper-1.0.0.tgz"
          })
        },
        "node_modules/observe"
      )
    ).toBeUndefined();
    // A dependency without an entry.
    const all = packages(helper);
    expect(
      npmClosure(
        {
          ...all,
          "node_modules/observe/node_modules/helper/node_modules/deep":
            undefined,
          "node_modules/deep": undefined
        },
        "node_modules/observe"
      )
    ).toBeUndefined();

    // Through the options of node.
    install("node_modules/observe", "observe");
    mkdirSync(cwd(), { recursive: true });
    const verdict = (entries: Record<string, unknown>) => {
      writeFileSync(
        join(repo, "package-lock.json"),
        JSON.stringify({ lockfileVersion: 3, packages: entries })
      );
      return nodeOptions(["-r", "observe/register"], [], repo, cwd(), vouched);
    };
    expect(verdict(packages(helper))).toBeUndefined();
    expect(
      verdict(packages({ resolved: "packages/helper", link: true }))
    ).toContain(refused);
    // A patch of `patch-package` for a dependency of the package.
    mkdirSync(join(repo, "patches"));
    writeFileSync(join(repo, "patches/deep+1.0.0.patch"), "");
    expect(verdict(packages(helper))).toContain(refused);
  });

  it("is refused by yarn's lockfile for a dependency, at any depth, that no registry answers for", () => {
    const walk = (text: string) => yarnClosure(text, ["observe"], "1.0.0");
    const classic = (helper: string, deep: string) =>
      `# yarn lockfile v1\n\n\nobserve@^1.0.0:\n  version "1.0.0"\n  resolved "https://registry.yarnpkg.com/observe/-/observe-1.0.0.tgz#abc"\n  integrity sha512-x\n  dependencies:\n    helper "^1.1.0"\n\n${helper}\n${deep}`;
    const helper =
      'helper@^1.1.0, helper@^1.0.0:\n  version "1.1.0"\n  resolved "https://registry.yarnpkg.com/helper/-/helper-1.1.0.tgz#abc"\n  integrity sha512-x\n  optionalDependencies:\n    "@scope/deep" "~2.0.0"\n';
    const deep =
      '"@scope/deep@~2.0.0":\n  version "2.0.0"\n  resolved "https://registry.yarnpkg.com/@scope/deep/-/deep-2.0.0.tgz#abc"\n  integrity sha512-x\n';
    expect(walk(classic(helper, deep))?.sort()).toEqual([
      "@scope/deep",
      "helper"
    ]);
    for (const [first, second] of [
      // `resolutions` to a directory, to a file, to a git repository: the
      // entry keeps the range and has no archive of a registry.
      ['helper@^1.1.0:\n  version "1.1.0"\n', deep],
      [
        'helper@^1.1.0:\n  version "1.1.0"\n  resolved "file:vendor/helper"\n',
        deep
      ],
      [
        'helper@^1.1.0:\n  version "1.1.0"\n  resolved "git+ssh://git@github.com/owner/helper.git#abc"\n',
        deep
      ],
      // No entry for the range.
      ["", deep],
      [helper, ""],
      [helper, '"@scope/deep@~2.0.0":\n  version "2.0.0"\n']
    ]) {
      expect(walk(classic(first, second))).toBeUndefined();
    }

    const modern = (helper: string, rest: string) =>
      `__metadata:\n  version: 8\n\n"observe@npm:^1.0.0":\n  version: 1.0.0\n  resolution: "observe@npm:1.0.0"\n  dependencies:\n    helper: "npm:^1.1.0"\n  checksum: abc\n  languageName: node\n  linkType: hard\n\n${helper}\n${rest}`;
    const entry = (range: string, dependencies = "") =>
      `"helper@${range}":\n  version: 1.1.0\n  resolution: "helper@npm:1.1.0"\n${dependencies}  checksum: abc\n  languageName: node\n  linkType: hard\n`;
    const below =
      '"@scope/deep@npm:~2.0.0":\n  version: 2.0.0\n  resolution: "@scope/deep@npm:2.0.0"\n  checksum: abc\n  languageName: node\n  linkType: hard\n';
    expect(
      walk(
        modern(
          entry(
            "npm:^1.1.0, helper@npm:^1.0.0",
            '  dependencies:\n    "@scope/deep": "npm:~2.0.0"\n'
          ),
          below
        )
      )?.sort()
    ).toEqual(["@scope/deep", "helper"]);
    for (const [first, second] of [
      // `resolutions` write the entry under what they redirect to: a
      // directory, a patch (next to the entry of the registry).
      [
        '"helper@link:./vendor/helper::locator=root%40workspace%3A.":\n  version: 0.0.0-use.local\n  resolution: "helper@link:./vendor/helper::locator=root%40workspace%3A."\n  languageName: node\n  linkType: soft\n',
        ""
      ],
      [
        entry("npm:1.1.0"),
        '"helper@patch:helper@npm%3A1.1.0#./tools/helper.patch::locator=root%40workspace%3A.":\n  version: 1.1.0\n  resolution: "helper@patch:helper@npm%3A1.1.0#./tools/helper.patch::version=1.1.0&hash=abc&locator=root%40workspace%3A."\n  languageName: node\n  linkType: hard\n'
      ],
      // A package of the workspace, by the way it is asked for.
      [
        entry(
          "npm:^1.1.0",
          '  dependencies:\n    "@scope/deep": "workspace:*"\n'
        ),
        below
      ],
      // A patched package that the walk reaches by its registry entry.
      [
        entry(
          "npm:^1.1.0",
          '  dependencies:\n    "@scope/deep": "npm:~2.0.0"\n'
        ),
        `${below}\n"@scope/deep@patch:@scope/deep@npm%3A~2.0.0#./tools/deep.patch::locator=root%40workspace%3A.":\n  version: 2.0.0\n  resolution: "@scope/deep@patch:@scope/deep@npm%3A2.0.0#./tools/deep.patch::version=2.0.0&hash=abc&locator=root%40workspace%3A."\n  languageName: node\n  linkType: hard\n`
      ]
    ]) {
      expect(walk(modern(first, second))).toBeUndefined();
    }

    // Through the options of node.
    install("node_modules/observe", "observe");
    mkdirSync(cwd(), { recursive: true });
    const verdict = (text: string) => {
      writeFileSync(join(repo, "yarn.lock"), text);
      return nodeOptions(["-r", "observe/register"], [], repo, cwd(), vouched);
    };
    expect(verdict(classic(helper, deep))).toBeUndefined();
    expect(
      verdict(classic('helper@^1.1.0:\n  version "1.1.0"\n', deep))
    ).toContain(refused);
  });

  it("is refused by pnpm's lockfile of two documents for a linked dependency, and for a patched one", () => {
    const store = "node_modules/.pnpm/linked@1.0.0/node_modules/linked";
    install(store, "linked");
    symlinkSync(join(repo, store), join(repo, "node_modules/linked"));
    mkdirSync(cwd(), { recursive: true });
    const tooling =
      "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    configDependencies: {}\n\npackages:\n\n  pnpm@12.0.0:\n    resolution: {integrity: sha512-p}\n\nsnapshots:\n\n  pnpm@12.0.0: {}\n";
    const workspace = (helper: string, rest = "") =>
      `lockfileVersion: '9.0'\n\n${rest}packages:\n\n  helper@1.1.0:\n    resolution: {integrity: sha512-x}\n\n  linked@1.0.0:\n    resolution: {integrity: sha512-x}\n\nsnapshots:\n\n  helper@1.1.0: {}\n\n  linked@1.0.0:\n    dependencies:\n      helper: ${helper}\n`;
    const verdict = (text: string) => {
      writeFileSync(
        join(repo, "pnpm-lock.yaml"),
        `---\n${tooling}\n---\n${text}`
      );
      return nodeOptions(["-r", "linked/register"], [], repo, cwd(), vouched);
    };
    expect(verdict(workspace("1.1.0"))).toBeUndefined();
    expect(verdict(workspace("link:vendor/helper"))).toContain(refused);
    expect(
      verdict(
        workspace(
          "1.1.0",
          "patchedDependencies:\n  helper@1.1.0:\n    hash: abc\n    path: patches/helper@1.1.0.patch\n\n"
        )
      )
    ).toContain(refused);
    expect(verdict(workspace("1.1.0"))).toBeUndefined();
    writeFileSync(
      join(repo, "pnpm-workspace.yaml"),
      "patchedDependencies:\n  helper: patches/helper.patch\n"
    );
    expect(verdict(workspace("1.1.0"))).toContain(refused);
  });

  it("is refused for every way a patch is named", () => {
    const store = "node_modules/.pnpm/linked@1.0.0/node_modules/linked";
    install(store, "linked");
    symlinkSync(join(repo, store), join(repo, "node_modules/linked"));
    mkdirSync(cwd(), { recursive: true });
    const plain =
      "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      linked:\n        specifier: 1.0.0\n        version: 1.0.0\n\npackages:\n\n  linked@1.0.0:\n    resolution: {integrity: sha512-x}\n\nsnapshots:\n\n  linked@1.0.0: {}\n";
    const verdict = () =>
      nodeOptions(["-r", "linked/register"], [], repo, cwd(), vouched);
    const lock = (text: string) =>
      writeFileSync(join(repo, "pnpm-lock.yaml"), text);
    lock(plain);
    expect(verdict()).toBeUndefined();
    // The patch of another package refuses nothing.
    lock(
      `patchedDependencies:\n  other@1.0.0:\n    hash: abc\n    path: tools/other.patch\n\n${plain}`
    );
    expect(verdict()).toBeUndefined();

    // The lockfile: the list of patches (with a version, a range, or the
    // name alone), and a snapshot of the package with the patch's hash.
    for (const key of ["linked@1.0.0", "'linked@^1.0.0'", "linked"]) {
      lock(
        `patchedDependencies:\n  ${key}:\n    hash: abc\n    path: tools/linked.patch\n\n${plain}`
      );
      expect(verdict()).toContain(refused);
      lock(`patchedDependencies:\n  ${key}: abc\n\n${plain}`);
      expect(verdict()).toContain(refused);
    }
    lock(
      plain.replace("  linked@1.0.0: {}", "  linked@1.0.0(patch_hash=abc): {}")
    );
    expect(verdict()).toContain(refused);
    lock(plain);

    // The places pnpm reads the list from before the lockfile has it.
    const workspace = join(repo, "pnpm-workspace.yaml");
    writeFileSync(
      workspace,
      "packages:\n  - packages/*\n\npatchedDependencies:\n  # the patch\n  linked@1.0.0: tools/linked.patch\n"
    );
    expect(verdict()).toContain(refused);
    writeFileSync(
      workspace,
      "patchedDependencies: { 'linked@1.0.0': tools/linked.patch }\n"
    );
    expect(verdict()).toContain(refused);
    writeFileSync(
      workspace,
      "packages:\n  - packages/*\npatchedDependencies:\n  other: tools/other.patch\noverrides:\n  linked: 1.0.0\n"
    );
    expect(verdict()).toBeUndefined();
    rmSync(workspace);
    const manifest = join(repo, "package.json");
    writeFileSync(
      manifest,
      JSON.stringify({
        pnpm: { patchedDependencies: { "linked@1.0.0": "tools/linked.patch" } }
      })
    );
    expect(verdict()).toContain(refused);
    writeFileSync(manifest, JSON.stringify({ pnpm: {} }));
    expect(verdict()).toBeUndefined();

    // `patch-package`: a file named after the package, at the root or in
    // the package of the run.
    for (const [dir, name] of [
      ["patches", "linked+1.0.0.patch"],
      ["patches", "linked+1.0.0.dev.patch"],
      ["patches", "holder++linked+1.0.0.patch"],
      ["packages/a/patches", "linked+1.0.0.patch"],
      ["packages/patches", "linked+1.0.0.patch"]
    ]) {
      mkdirSync(join(repo, dir), { recursive: true });
      writeFileSync(join(repo, dir, name), "");
      expect(verdict()).toContain(refused);
      rmSync(join(repo, dir), { recursive: true });
    }
    // The patch of a package whose name starts the same way.
    mkdirSync(join(repo, "patches"));
    writeFileSync(join(repo, "patches/linked-more+1.0.0.patch"), "");
    writeFileSync(join(repo, "patches/linked+more++other+1.0.0.patch"), "");
    expect(verdict()).toBeUndefined();
  });

  it("is refused for a patch of patch-package with npm, and for yarn's patch protocol", () => {
    install("node_modules/observe", "observe");
    install("node_modules/@scope/observe", "@scope/observe");
    mkdirSync(cwd(), { recursive: true });
    const entry = {
      version: "1.0.0",
      resolved: "https://registry.npmjs.org/observe/-/observe-1.0.0.tgz",
      integrity: "sha512-x"
    };
    writeFileSync(
      join(repo, "package-lock.json"),
      JSON.stringify({
        lockfileVersion: 3,
        packages: {
          "node_modules/observe": entry,
          "node_modules/@scope/observe": entry
        }
      })
    );
    const verdict = (name: string) =>
      nodeOptions(["-r", `${name}/register`], [], repo, cwd(), [name]);
    expect(verdict("observe")).toBeUndefined();
    expect(verdict("@scope/observe")).toBeUndefined();
    mkdirSync(join(repo, "patches"));
    writeFileSync(join(repo, "patches/@scope+observe+1.0.0.patch"), "");
    expect(verdict("observe")).toBeUndefined();
    expect(verdict("@scope/observe")).toContain(refused);
    writeFileSync(join(repo, "patches/observe+1.0.0.patch"), "");
    expect(verdict("observe")).toContain(refused);
    rmSync(join(repo, "patches"), { recursive: true });
    rmSync(join(repo, "package-lock.json"));

    const registry =
      '"observe@npm:^1.0.0":\n  version: 1.0.0\n  resolution: "observe@npm:1.0.0"\n  checksum: abc\n  languageName: node\n  linkType: hard\n';
    const lock = (text: string) =>
      writeFileSync(
        join(repo, "yarn.lock"),
        `__metadata:\n  version: 8\n\n${text}`
      );
    lock(registry);
    expect(verdict("observe")).toBeUndefined();
    // Yarn keeps the registry's entry and adds one of the patched package.
    lock(
      `${registry}\n"observe@patch:observe@npm%3A^1.0.0#./tools/observe.patch::locator=root%40workspace%3A.":\n  version: 1.0.0\n  resolution: "observe@patch:observe@npm%3A1.0.0#./tools/observe.patch::version=1.0.0&hash=abc&locator=root%40workspace%3A."\n  checksum: abc\n  languageName: node\n  linkType: hard\n`
    );
    expect(verdict("observe")).toContain(refused);
    // Yarn 1 has no patches of its own: `patch-package` is what is used.
    lock("");
    writeFileSync(
      join(repo, "yarn.lock"),
      '# yarn lockfile v1\n\n\nobserve@^1.0.0:\n  version "1.0.0"\n  resolved "https://registry.yarnpkg.com/observe/-/observe-1.0.0.tgz#abc"\n  integrity sha512-x\n'
    );
    expect(verdict("observe")).toBeUndefined();
    mkdirSync(join(repo, "packages/a/patches"), { recursive: true });
    writeFileSync(join(repo, "packages/a/patches/observe+1.0.0.patch"), "");
    expect(verdict("observe")).toContain(refused);
  });

  it("is accepted by yarn's lockfile", () => {
    install("node_modules/observe", "observe");
    mkdirSync(cwd(), { recursive: true });
    const lock = (text: string) => writeFileSync(join(repo, "yarn.lock"), text);
    const options = ["-r", "observe/register"];
    lock(
      '# yarn lockfile v1\n\n\nobserve@^1.0.0, "observe@~1.0.0":\n  version "1.0.0"\n  resolved "https://registry.yarnpkg.com/observe/-/observe-1.0.0.tgz#abc"\n  integrity sha512-x\n'
    );
    expect(nodeOptions(options, [], repo, cwd(), vouched)).toBeUndefined();
    lock(
      '# yarn lockfile v1\n\n\n"observe@file:./vendor/observe":\n  version "1.0.0"\n'
    );
    expect(nodeOptions(options, [], repo, cwd(), vouched)).toContain(refused);
    lock(
      '__metadata:\n  version: 8\n\n"observe@npm:^1.0.0":\n  version: 1.0.0\n  resolution: "observe@npm:1.0.0"\n  checksum: abc\n  linkType: hard\n'
    );
    expect(nodeOptions(options, [], repo, cwd(), vouched)).toBeUndefined();
    lock(
      '__metadata:\n  version: 8\n\n"observe@file:./vendor/observe::locator=root":\n  version: 1.0.0\n  resolution: "observe@file:./vendor/observe#./vendor/observe::hash=1&locator=root"\n  linkType: hard\n'
    );
    expect(nodeOptions(options, [], repo, cwd(), vouched)).toContain(refused);
  });

  it("is not a package of the workspace, a file of it, or one that is not found", () => {
    file("packages/tools/pre.js");
    mkdirSync(join(repo, "node_modules"), { recursive: true });
    symlinkSync(join(repo, "packages/tools"), join(repo, "node_modules/tools"));
    file("packages/a/pre.js");
    for (const value of [
      "tools/pre.js",
      "tools",
      "./pre.js",
      join(repo, "packages/tools/pre.js"),
      "missing",
      "file:///x.mjs",
      "data:text/javascript,1"
    ]) {
      expect(installed(value, cwd())).toBe(false);
    }
    expect(nodeOptions(["-r", "tools/pre.js"], [], repo, cwd())).toContain(
      "node preloads tools/pre.js"
    );
  });

  it("is not one when another directory of its name on node's way is of the workspace", () => {
    file("node_modules/observe/register.js");
    file("packages/observe/register.js");
    mkdirSync(join(repo, "packages/a/node_modules"), { recursive: true });
    symlinkSync(
      join(repo, "packages/observe"),
      join(repo, "packages/a/node_modules/observe")
    );
    expect(installed("observe/register", cwd())).toBe(false);
    expect(installed("observe/register", repo)).toBe(true);
    // Where node looks last: a directory of installed packages, and one
    // of the workspace.
    process.env.NODE_PATH = join(repo, "node_modules/.pnpm/node_modules");
    expect(installed("observe/register", repo)).toBe(true);
    process.env.NODE_PATH = join(repo, "packages");
    expect(installed("observe/register", repo)).toBe(false);
    delete process.env.NODE_PATH;
  });
});

describe("the process of a run", () => {
  it("is the one the selection was made for", () => {
    expect(processDiffers(select("jest"), "jest")).toEqual({
      assumptions: {
        cwd: "packages/a",
        config: "packages/a/jest.config.js",
        preloads: [],
        inputs: ["packages/a/jest.config.js"],
        directories: ["packages/a"],
        conditions: ["node", "import", "require", "default"],
        conditionNames: []
      }
    });
  });

  it("is another one without an entry for the runner", () => {
    const only = { assumptions: { vitest: document().assumptions.vitest } };
    expect(processDiffers(select("jest", only), "jest").why).toBe(
      "the selection says nothing of a run of jest"
    );
  });

  it("is another one in another directory", () => {
    const selection = select("jest");
    mkdirSync(join(repo, "packages/a/sub"));
    jest.spyOn(process, "cwd").mockReturnValue(join(repo, "packages/a/sub"));
    expect(processDiffers(selection, "jest").why).toBe(
      "the selection was made for a run in packages/a, and this one is in packages/a/sub"
    );
    jest.spyOn(process, "cwd").mockReturnValue(repo);
    expect(processDiffers(selection, "jest").why).toContain(
      "and this one is in ."
    );
  });

  it("is another one with a preloaded module, and with options that cannot be read", () => {
    const selection = select("jest");
    process.env.NODE_OPTIONS = "--require ./pre.js";
    expect(processDiffers(selection, "jest").why).toBe(
      "node preloads ./pre.js, which the selection does not account for"
    );
    process.env.NODE_OPTIONS = "--require './pre.js'";
    expect(processDiffers(selection, "jest").why).toBe(
      "NODE_OPTIONS cannot be read"
    );
    process.env.NODE_OPTIONS = "--max-old-space-size=8192";
    expect(processDiffers(selection, "jest").why).toBeUndefined();
  });

  it("is the one with the preload the document lists", () => {
    const listed = {
      assumptions: {
        jest: {
          ...document().assumptions.jest,
          preloads: ["packages/a/pre.js"]
        }
      }
    };
    const selection = select("jest", listed);
    process.env.NODE_OPTIONS = "--require ./pre.js";
    expect(processDiffers(selection, "jest").why).toBeUndefined();
  });
});

describe("the comparison of two configurations", () => {
  it("is by content: key order, functions by source, patterns by text", () => {
    expect(
      same({ a: 1, b: [/x/g, () => 1] }, { b: [/x/g, () => 1], a: 1 })
    ).toBe(true);
    expect(same({ a: undefined }, {})).toBe(true);
    expect(same([/x/], [/x/i])).toBe(false);
    expect(same([() => 1], [() => 2])).toBe(false);
    expect(same(new Map([["a", 1]]), new Map([["a", 2]]))).toBe(false);
    expect(same({ a: [1, 2] }, { a: [2, 1] })).toBe(false);
  });

  it("ends at a value that holds itself, and fails for one that is too deep", () => {
    const loop: Record<string, unknown> = { a: 1 };
    loop.self = loop;
    expect(canonical(loop)).toEqual({ a: 1, self: "[circular]" });
    let deep: unknown = 1;
    for (let level = 0; level < 20; level += 1) {
      deep = [deep];
    }
    expect(() => canonical(deep)).toThrow("nested too deep");
  });

  it("names the keys that differ and are not ignored", () => {
    const ignored = new Set(["cache"]);
    const expected = { cache: true, roots: ["/a"], setupFiles: [] };
    expect(
      differingKeys(expected, { ...expected, cache: false }, ignored)
    ).toEqual([]);
    expect(
      differingKeys(expected, { ...expected, setupFiles: ["/x.js"] }, ignored)
    ).toEqual(["setupFiles"]);
    // A key only one side has, also one this never heard of.
    expect(differingKeys(expected, { ...expected, later: 1 }, ignored)).toEqual(
      ["later"]
    );
    expect(
      differingKeys(expected, { cache: true, setupFiles: ["/x.js"] }, ignored)
    ).toEqual(["roots", "setupFiles"]);
    expect(named(["a"])).toBe("`a`");
    expect(named(["a", "b", "c", "d", "e"])).toBe("`a`, `b`, `c` and 2 more");
  });
});

describe("a run of jest", () => {
  const project = (over: Record<string, unknown> = {}) => ({
    id: "one",
    rootDir: join(repo, "packages/a"),
    roots: [join(repo, "packages/a")],
    setupFiles: [],
    setupFilesAfterEnv: [],
    globalSetup: null,
    testEnvironment: "/jest/node.js",
    transform: [["\\.[jt]sx?$", "/jest/babel-jest.js", {}]],
    moduleNameMapper: [],
    cache: true,
    testMatch: ["**/*.test.js"],
    ...over
  });
  const tests = (config: Record<string, unknown>): JestTest[] =>
    ["a.test.js", "b.test.js"].map((file) => ({
      path: join(repo, "packages/a", file),
      context: { config }
    }));
  const global = { globalSetup: null, globalTeardown: null, rootDir: "/r" };

  // Jest's own binary started the run, with no option.
  beforeEach(() => {
    command.mockReturnValue([]);
  });
  afterEach(() => {
    command.mockReset();
  });

  it("is another run when a program started jest and the options are not shown (before jest 30)", async () => {
    reads([project()]);
    command.mockReturnValue(undefined);
    await expect(
      runDiffers(select("jest"), tests(project()), undefined)
    ).resolves.toContain("the options of a run that a program starts");
    // Jest 30 hands the sequencer the global configuration.
    await expect(
      runDiffers(select("jest"), tests(project()), global)
    ).resolves.toBeUndefined();
  });

  /** The configuration reader answers with `configs` for the document's file. */
  function reads(configs: object[], globalConfig: object = global) {
    const readConfigs = jest.fn(
      async (_argv: Record<string, unknown>, _projects: string[]) => ({
        configs,
        globalConfig
      })
    );
    reader.mockReturnValue({
      filename: "/jest/jest-config/build/index.js",
      exports: { readConfigs } as never
    });
    return readConfigs;
  }

  it("is the run of the selection when its projects resolve as the file alone", async () => {
    const readConfigs = reads([project()]);
    await expect(
      runDiffers(select("jest"), tests(project()), undefined)
    ).resolves.toBeUndefined();
    expect(readConfigs).toHaveBeenCalledWith(
      { $0: "jest", _: [], config: join(repo, "packages/a/jest.config.js") },
      [join(repo, "packages/a")]
    );
  });

  it.each([...HARMLESS_PROJECT_KEYS])(
    "is the run of the selection with another `%s`",
    async (key) => {
      reads([project()]);
      await expect(
        runDiffers(
          select("jest"),
          tests(project({ [key]: "other" })),
          undefined
        )
      ).resolves.toBeUndefined();
    }
  );

  it.each([
    ["setupFiles", ["/repo/x.js"]],
    ["setupFilesAfterEnv", ["/repo/x.js"]],
    ["globalSetup", "/repo/global.js"],
    ["globalTeardown", "/repo/global.js"],
    ["roots", ["/elsewhere"]],
    ["testMatch", ["**/*.spec.js"]],
    ["testRegex", [/spec/]],
    ["testPathIgnorePatterns", []],
    ["testEnvironment", "/jest/jsdom.js"],
    ["transform", []],
    ["moduleNameMapper", [["^@/(.*)$", "/src/$1"]]],
    ["moduleDirectories", ["node_modules", "vendor"]],
    ["resolver", "/repo/resolver.js"],
    ["snapshotResolver", "/repo/snapshots.js"],
    ["runner", "/repo/runner.js"],
    ["automock", true],
    ["globals", { FLAG: true }],
    ["anOptionOfALaterJest", 1]
  ])("is another run with another `%s`", async (key, value) => {
    reads([project()]);
    await expect(
      runDiffers(select("jest"), tests(project({ [key]: value })), undefined)
    ).resolves.toBe(
      `jest resolved another \`${key}\` than packages/a/jest.config.js alone gives`
    );
  });

  it("does not look at the options of a transformer that the configuration vouches for", async () => {
    mkdirSync(join(repo, "packages/b/src"), { recursive: true });
    mkdirSync(join(repo, "packages/a/test"), { recursive: true });
    writeFileSync(join(repo, "packages/a/test/transformer.cjs"), "");
    const one = project({
      transform: [
        [
          "\\.[jt]sx?$",
          join(repo, "packages/a/test/transformer.cjs"),
          { dir: join(repo, "packages/b/src") }
        ]
      ]
    });
    reads([one]);
    const selection = () =>
      select("jest", {
        assumptions: {
          jest: {
            ...document().assumptions.jest,
            inputs: [
              "packages/a/jest.config.js",
              "packages/a/test/transformer.cjs"
            ],
            changed: []
          }
        }
      });
    const configured = { rootDir: join(repo, "packages/a") };
    try {
      const chosen = selection();
      withTurboTrace(configured);
      await expect(runDiffers(chosen, tests(one), global)).resolves.toBe(
        "`transform` names packages/b/src, which the selection did not read from the configuration (the `transformers` option of the plugin can vouch for the transformer packages/a/test/transformer.cjs)"
      );
      withTurboTrace(configured, { transformers: ["test/other.cjs"] });
      await expect(runDiffers(chosen, tests(one), global)).resolves.toContain(
        "`transform` names packages/b/src"
      );
      withTurboTrace(configured, {
        transformers: ["<rootDir>/test/transformer.cjs"]
      });
      await expect(
        runDiffers(chosen, tests(one), global)
      ).resolves.toBeUndefined();
      // The configuration without the option takes it back.
      withTurboTrace(configured);
      await expect(runDiffers(chosen, tests(one), global)).resolves.toContain(
        "`transform` names packages/b/src"
      );
    } finally {
      delete process.env.TURBO_TRACE_JEST_TRANSFORMERS;
      delete process.env.TURBO_TRACE_JEST_PRELOADS;
    }
  });

  it("is another run with a project the file alone does not give", async () => {
    reads([project()]);
    // Another configuration file, or `--rootDir`: another id.
    await expect(
      runDiffers(select("jest"), tests(project({ id: "two" })), undefined)
    ).resolves.toBe(
      "jest runs a project in packages/a that packages/a/jest.config.js alone does not give"
    );
    reads([project({ id: undefined, name: "one" })]);
    await expect(
      runDiffers(
        select("jest"),
        tests(project({ id: undefined, name: "two" })),
        undefined
      )
    ).resolves.toContain("jest runs a project in packages/a");
  });

  it("is another run with another global setup, where jest shows it", async () => {
    reads([project()]);
    await expect(
      runDiffers(select("jest"), tests(project()), global)
    ).resolves.toBeUndefined();
    await expect(
      runDiffers(select("jest"), tests(project()), {
        ...global,
        globalSetup: "/repo/global.js"
      })
    ).resolves.toBe(
      "jest resolved another `globalSetup` than packages/a/jest.config.js alone gives"
    );
  });

  it("cannot be told with projects where jest does not show its global configuration", async () => {
    const two = [project(), project({ id: "two" })];
    reads(two);
    await expect(
      runDiffers(select("jest"), tests(two[0]), undefined)
    ).resolves.toContain(
      "does not show a plugin the configuration of a run with projects"
    );
    await expect(
      runDiffers(select("jest"), tests(two[0]), global)
    ).resolves.toBeUndefined();
    reads([project()], { ...global, projects: ["<rootDir>"] });
    await expect(
      runDiffers(select("jest"), tests(project()), undefined)
    ).resolves.toContain("a run with projects");
  });

  it("cannot be told without the configuration reader, or when it fails", async () => {
    reader.mockReturnValue(undefined);
    await expect(
      runDiffers(select("jest"), tests(project()), undefined)
    ).resolves.toBe("the configuration reader of this jest was not found");
    reader.mockReturnValue({
      filename: "/jest/jest-config/build/index.js",
      exports: {
        readConfigs: async () => {
          throw new Error("no such file");
        }
      }
    });
    await expect(
      runDiffers(select("jest"), tests(project()), undefined)
    ).resolves.toBe(
      "the configuration packages/a/jest.config.js cannot be read as the selection assumes (Error: no such file)"
    );
  });

  it("is checked for the process first", async () => {
    const readConfigs = reads([project()]);
    process.env.NODE_OPTIONS = "--require ./pre.js";
    await expect(
      runDiffers(select("jest"), tests(project()), undefined)
    ).resolves.toContain("node preloads ./pre.js");
    expect(readConfigs).not.toHaveBeenCalled();
  });
});

describe("a run of vitest", () => {
  const resolved = (
    test: Record<string, unknown> = {},
    vite: Record<string, unknown> = {}
  ) => ({
    vitestConfig: {
      root: "/repo/packages/a",
      setupFiles: [],
      globalSetup: [],
      environment: "node",
      globals: false,
      alias: [],
      server: { deps: { inline: [] } },
      poolOptions: {},
      reporters: ["default"],
      exclude: ["**/node_modules/**"],
      ...test
    },
    viteConfig: {
      configFile: "/repo/packages/a/vitest.config.ts",
      root: "/repo/packages/a",
      mode: "test",
      resolve: { alias: [], conditions: [] },
      define: {},
      plugins: [{ name: "vitest" }, { name: "turbo-trace" }],
      ...vite
    }
  });
  const config = "packages/a/vitest.config.ts";

  it("is the run of the selection when it resolves as the file alone", () => {
    expect(configDiffers(resolved(), resolved(), config)).toBeUndefined();
  });

  it.each([...HARMLESS_KEYS].filter((key) => key !== "resolvedProjects"))(
    "is the run of the selection with another `%s`",
    (key) => {
      expect(
        configDiffers(resolved(), resolved({ [key]: "other" }), config)
      ).toBeUndefined();
    }
  );

  it("is the run of the selection with harmless values below a compared key", () => {
    const real = resolved({
      server: { deps: { inline: [], cacheDir: "node_modules/.vite/vitest/x" } },
      poolOptions: { forks: { isolate: false, maxForks: 2 }, threads: {} },
      browser: { fileParallelism: false }
    });
    const expected = resolved({
      poolOptions: { forks: {}, threads: {} },
      browser: { fileParallelism: true }
    });
    expect(configDiffers(expected, real, config)).toBeUndefined();
  });

  it("compares each project where vitest resolves them with the root", () => {
    const projects = (setupFiles: string[]) => ({
      resolvedProjects: [
        {
          viteConfig: resolved().viteConfig,
          projectConfig: { ...resolved({ setupFiles }).vitestConfig }
        }
      ]
    });
    expect(
      configDiffers(resolved(projects([])), resolved(projects([])), config)
    ).toBeUndefined();
    expect(
      configDiffers(
        resolved(projects([])),
        resolved(projects(["/x.ts"])),
        config
      )
    ).toBe(`vitest resolved another \`setupFiles\` than ${config} alone gives`);
    expect(
      configDiffers(
        resolved(projects([])),
        resolved({ resolvedProjects: [] }),
        config
      )
    ).toBe(`vitest resolved other projects than ${config} alone gives`);
    expect(configDiffers(resolved(projects([])), resolved(), config)).toBe(
      `vitest resolved other projects than ${config} alone gives`
    );
  });

  it.each([
    ["setupFiles", ["/repo/x.ts"]],
    ["include", ["**/*.spec.ts"]],
    ["globalSetup", ["/repo/global.ts"]],
    ["environment", "jsdom"],
    ["globals", true],
    ["alias", [{ find: "@", replacement: "/src" }]],
    ["server", { deps: { inline: ["x"] } }],
    ["poolOptions", { forks: { execArgv: ["--require", "./pre.js"] } }],
    ["execArgv", ["--require", "./pre.js"]],
    ["root", "/repo/packages/b"],
    ["mode", "benchmark"],
    ["anOptionOfALaterVitest", 1]
  ])("is another run with another `%s`", (key, value) => {
    expect(configDiffers(resolved(), resolved({ [key]: value }), config)).toBe(
      `vitest resolved another \`${key}\` than ${config} alone gives`
    );
  });

  it.each([
    ["configFile", { configFile: "/repo/packages/a/vitest.ci.config.ts" }],
    ["root", { root: "/repo" }],
    ["mode", { mode: "staging" }],
    [
      "resolve.alias",
      { resolve: { alias: [{ find: "@", replacement: "/x" }], conditions: [] } }
    ],
    ["resolve.conditions", { resolve: { alias: [], conditions: ["dev"] } }],
    ["define", { define: { FLAG: "true" } }]
  ])("is another run with another `%s` of vite", (path, vite) => {
    expect(configDiffers(resolved(), resolved({}, vite), config)).toBe(
      `vitest resolved another \`${path}\` than ${config} alone gives`
    );
  });

  it("is another run with any other value of vite, known to the plugin or not", () => {
    const vite = (over: Record<string, unknown>) => ({
      vitestConfig: {},
      viteConfig: {
        configFile: "/r/vitest.config.ts",
        esbuild: { jsx: "automatic" },
        inlineConfig: { configFile: "/r/vitest.config.ts" },
        webSocketToken: "one",
        ...over
      }
    });
    const differs = (over: Record<string, unknown>) =>
      configDiffers(vite({}), vite(over), "vitest.config.ts");
    expect(differs({})).toBeUndefined();
    // What vite is handed, and a token of the server: not values of a run.
    expect(
      differs({ inlineConfig: { esbuild: false }, webSocketToken: "two" })
    ).toBeUndefined();
    expect(differs({ esbuild: { jsx: "preserve" } })).toBe(
      "vitest resolved another `vite esbuild` than vitest.config.ts alone gives"
    );
    expect(differs({ aKeyOfALaterVite: true })).toContain(
      "`vite aKeyOfALaterVite`"
    );
    expect(differs({ server: { fs: { allow: ["/"] } } })).toContain(
      "`vite server`"
    );
  });

  it("is another run with other plugins", () => {
    const more = { plugins: [{ name: "vitest" }, { name: "extra" }] };
    expect(configDiffers(resolved(), resolved({}, more), config)).toBe(
      `vitest runs with other plugins than ${config} alone gives`
    );
  });

  it("keeps every file where the plugin cannot compare, and says so once", async () => {
    process.env.VITEST = "true";
    select("vitest");
    const plugin = turboTrace();
    const project = {
      config: {
        dir: "",
        exclude: ["**/node_modules/**"],
        passWithNoTests: false,
        root: join(repo, "packages/a")
      }
    };
    // No vite server to read a configuration from.
    const vitest = { config: {} as Record<string, unknown> };
    await plugin.configureVitest({ project, vitest });
    await plugin.configureVitest({ project, vitest });
    expect(project.config.exclude).toEqual(["**/node_modules/**"]);
    expect(vitest.config).toEqual({});
    expect(said()).toEqual([
      "turbo trace: this vitest does not show a plugin its resolved configuration: running every test\n"
    ]);
  });

  it("leaves the configuration alone before it is resolved", () => {
    process.env.VITEST = "true";
    select("vitest");
    const config = { root: join(repo, "packages/a"), test: {} };
    turboTrace().config(config);
    expect(config.test).toEqual({});
  });
});

describe("what a resolved configuration names, against what the selection read", () => {
  const dir = () => join(repo, "packages/a");
  const file = (path: string) => {
    mkdirSync(join(repo, path, ".."), { recursive: true });
    writeFileSync(join(repo, path), "");
  };
  const reading = (inputs: string[] = [], directories: string[] = []) =>
    readingOf(
      select("jest"),
      {
        cwd: "packages/a",
        config: "packages/a/jest.config.js",
        preloads: [],
        inputs: ["packages/a/jest.config.js", ...inputs],
        directories: ["packages/a", ...directories],
        conditions: [],
        conditionNames: []
      },
      [dir(), dir()]
    );

  beforeEach(() => {
    file("packages/a/jest.config.js");
    file("packages/a/support/setup.js");
    file("packages/a/src/index.js");
    file("node_modules/babel-jest/index.js");
    file("packages/a/node_modules/local/index.js");
  });

  it("is a path that exists in the repository, however it is written", () => {
    const names = (text: string) => namedPaths(text, reading());
    const setup = [{ path: "packages/a/support/setup.js", directory: false }];
    expect(names(join(dir(), "support/setup.js"))).toEqual(setup);
    expect(names("./support/setup.js")).toEqual(setup);
    expect(names("support/setup.js")).toEqual(setup);
    // A word is a file that is there, and no directory: `mode: "test"` next
    // to a directory `test` names nothing.
    expect(names("jest.config.js")).toEqual([
      { path: "packages/a/jest.config.js", directory: false }
    ]);
    expect(names("support")).toEqual([]);
    expect(names("./support")).toEqual([
      { path: "packages/a/support", directory: true }
    ]);
    expect(names(`file://${join(dir(), "support/setup.js")}`)).toEqual(setup);
    expect(names(join(dir(), "support"))).toEqual([
      { path: "packages/a/support", directory: true }
    ]);
    // The target of an alias: the directory in front of the template.
    expect(names(`${join(dir(), "src")}/$1`)).toEqual([
      { path: "packages/a/src", directory: true }
    ]);
    expect(names(`${join(dir(), "src")}/**/*.js`)).toEqual([
      { path: "packages/a/src", directory: true }
    ]);
    // A link is the file it leads to.
    symlinkSync(join(dir(), "support"), join(dir(), "linked"));
    expect(names("./linked/setup.js")).toEqual(setup);
    // Installed code, a path outside the repository, a word, a pattern.
    for (const text of [
      join(repo, "node_modules/babel-jest/index.js"),
      "./node_modules/local/index.js",
      "/usr/lib",
      "node",
      "babel-jest",
      "^@/(.*)$",
      "\\.[jt]sx?$",
      "/node_modules/",
      "",
      "a\nb"
    ]) {
      expect(names(text)).toEqual([]);
    }
    // A package of the workspace that is linked into `node_modules`.
    mkdirSync(join(repo, "node_modules/@repo"), { recursive: true });
    symlinkSync(join(dir(), "support"), join(repo, "node_modules/@repo/s"));
    expect(names(join(repo, "node_modules/@repo/s/setup.js"))).toEqual(setup);
  });

  it("finds the first value at any depth that the document does not list", () => {
    const setup = join(dir(), "support/setup.js");
    const none = new Set<string>();
    for (const value of [
      setup,
      [setup],
      [["\\.js$", setup, {}]],
      { nested: { deeper: [new Map([["key", setup]])] } },
      new Set([setup]),
      new URL(`file://${setup}`)
    ]) {
      expect(unread({ key: value }, none, reading())).toEqual({
        key: "key",
        path: "packages/a/support/setup.js"
      });
      expect(
        unread({ key: value }, none, reading(["packages/a/support/setup.js"]))
      ).toBeUndefined();
      expect(
        unread({ key: value }, new Set(["key"]), reading())
      ).toBeUndefined();
    }
    // A directory covers itself, not the files in it; a file covers no
    // directory.
    expect(
      unread({ key: setup }, none, reading([], ["packages/a/support"]))
    ).toEqual({ key: "key", path: "packages/a/support/setup.js" });
    expect(
      unread(
        { key: join(dir(), "support") },
        none,
        reading(["packages/a/support"])
      )
    ).toEqual({ key: "key", path: "packages/a/support" });
    expect(
      unread(
        { key: join(dir(), "support") },
        none,
        reading([], ["packages/a/support"])
      )
    ).toBeUndefined();
    // A function, a pattern, a number and a value that holds itself are
    // not paths.
    const loop: Record<string, unknown> = { fn: () => setup, re: /x/, n: 1 };
    loop.self = loop;
    expect(unread(loop, none, reading())).toBeUndefined();
  });

  it("keeps a jest project whose configuration names what the selection did not read", () => {
    const base = {
      rootDir: dir(),
      cwd: dir(),
      roots: [dir()],
      cacheDirectory: join(repo, "packages/a/support"),
      coverageDirectory: join(dir(), "support"),
      testMatch: [join(dir(), "support/setup.js")],
      moduleDirectories: ["node_modules"],
      transform: [
        ["\\.js$", join(repo, "node_modules/babel-jest/index.js"), {}]
      ],
      testEnvironment: "node"
    };
    const differs = (over: Record<string, unknown>, inputs: string[] = []) =>
      jestReadingDiffers({ ...base, ...over }, reading(inputs));
    expect(differs({})).toBeUndefined();
    const setup = join(dir(), "support/setup.js");
    for (const key of [
      "setupFiles",
      "setupFilesAfterEnv",
      "snapshotSerializers",
      "globalSetup",
      "resolver",
      "testEnvironment",
      "runner",
      "someKeyOfALaterJest"
    ]) {
      expect(differs({ [key]: [setup] })).toBe(
        `\`${key}\` names packages/a/support/setup.js, which the selection did not read from the configuration`
      );
      expect(
        differs({ [key]: [setup] }, ["packages/a/support/setup.js"])
      ).toBeUndefined();
    }
    expect(differs({ modulePaths: [join(dir(), "support")] })).toContain(
      "jest finds modules in packages/a/support (`modulePaths`)"
    );
    // The root directory is a directory of modules like any other there.
    expect(
      jestReadingDiffers(
        { ...base, roots: [], modulePaths: [dir()] },
        readingOf(
          select("jest"),
          {
            cwd: "packages/a",
            config: "packages/a/jest.config.js",
            preloads: [],
            inputs: [],
            directories: [],
            conditions: [],
            conditionNames: []
          },
          [dir()]
        )
      )
    ).toContain("jest finds modules in packages/a (`modulePaths`)");
    expect(
      differs({ moduleNameMapper: [["^@/(.*)$", `${join(dir(), "src")}/$1`]] })
    ).toContain("`moduleNameMapper` names packages/a/src");
    expect(
      differs({ moduleDirectories: ["node_modules", "support"] })
    ).toContain("directories named support (`moduleDirectories`)");
    expect(
      differs({
        globals: { "ts-jest": { tsconfig: join(dir(), "jest.config.js") } }
      })
    ).toBeUndefined();
    expect(differs({ globals: { "ts-jest": { tsconfig: setup } } })).toContain(
      "`globals` names"
    );
  });

  it("keeps a vitest project whose configuration names what the selection did not read", () => {
    const setup = join(dir(), "support/setup.js");
    const base = {
      root: dir(),
      dir: dir(),
      include: ["support/setup.js"],
      exclude: ["support/**"],
      coverage: { reportsDirectory: join(dir(), "support") },
      cache: { dir: join(dir(), "support") },
      server: { deps: { cacheDir: join(dir(), "support") } },
      environment: "node",
      pool: "forks",
      setupFiles: []
    };
    const differs = (over: Record<string, unknown>, alias: unknown = []) =>
      vitestReadingDiffers(
        { ...base, ...over },
        { resolve: { alias } },
        reading()
      );
    expect(differs({})).toBeUndefined();
    for (const key of [
      "setupFiles",
      "globalSetup",
      "pool",
      "runner",
      "environment",
      "snapshotEnvironment",
      "snapshotSerializers",
      "someKeyOfALaterVitest"
    ]) {
      expect(differs({ [key]: setup })).toBe(
        `\`${key}\` names packages/a/support/setup.js, which the selection did not read from the configuration`
      );
    }
    expect(
      differs({ poolOptions: { forks: { execArgv: ["--require", setup] } } })
    ).toContain("`poolOptions` names");
    expect(
      differs({}, [{ find: "@", replacement: join(dir(), "src") }])
    ).toContain("`resolve.alias` names packages/a/src");
    expect(
      differs({}, [
        { find: /^@\/(.*)/, replacement: `${join(dir(), "src")}/$1` }
      ])
    ).toContain("`resolve.alias` names packages/a/src");
  });
});

describe("a run whose coverage is checked", () => {
  const why = "coverage is measured against a threshold";

  it("is one of jest with coverage and a threshold", () => {
    const threshold = { global: { lines: 80 } };
    // Jest 30 shows the resolved configuration.
    expect(
      jestThresholds(
        { collectCoverage: true, coverageThreshold: threshold },
        {}
      )
    ).toContain(why);
    for (const config of [
      { collectCoverage: false, coverageThreshold: threshold },
      { collectCoverage: true },
      { collectCoverage: true, coverageThreshold: {} }
    ]) {
      expect(jestThresholds(config, {})).toBeUndefined();
    }
    // Before that: a program that starts jest can measure coverage unseen.
    expect(
      jestThresholds(undefined, { coverageThreshold: threshold })
    ).toContain(why);
    expect(
      jestThresholds(undefined, { collectCoverage: true })
    ).toBeUndefined();
    // Jest's own command: coverage is measured when it or the configuration
    // says so.
    command.mockReturnValue(["--ci"]);
    expect(
      jestThresholds(undefined, { coverageThreshold: threshold })
    ).toBeUndefined();
    expect(
      jestThresholds(undefined, {
        coverageThreshold: threshold,
        collectCoverage: true
      })
    ).toContain(why);
    command.mockReturnValue(["--coverage"]);
    expect(
      jestThresholds(undefined, { coverageThreshold: threshold })
    ).toContain(why);
    expect(jestThresholds(undefined, {})).toBeUndefined();
    command.mockReturnValue([
      "--coverage",
      '--coverageThreshold={"global":{"lines":1}}'
    ]);
    expect(jestThresholds(undefined, {})).toContain(why);
    command.mockReset();
  });

  it("reads the options of jest's command as jest does", () => {
    const on = (words: string[]) =>
      switchedOn(words, ["coverage", "collectCoverage"], "o");
    for (const words of [
      ["--coverage"],
      ["--collectCoverage"],
      ["--collect-coverage"],
      ["--coverage=true"],
      ["-o"],
      ["-io"],
      ["--ci", "--coverage"]
    ]) {
      expect(on(words)).toBe(true);
    }
    for (const words of [
      [],
      ["--coverage=false"],
      ["--coverageDirectory=x"],
      ["coverage"],
      ["--", "--coverage"],
      ["-i"]
    ]) {
      expect(on(words)).toBe(false);
    }
  });

  it("is one of vitest with coverage and any threshold", () => {
    for (const thresholds of [
      { lines: 80 },
      { perFile: true },
      { autoUpdate: true },
      { 100: true },
      { "src/**": { lines: 1 } }
    ]) {
      expect(
        vitestThresholds({ coverage: { enabled: true, thresholds } })
      ).toContain(why);
      expect(
        vitestThresholds({ coverage: { enabled: false, thresholds } })
      ).toBeUndefined();
    }
    for (const coverage of [
      { enabled: true },
      { enabled: true, thresholds: {} },
      undefined
    ]) {
      expect(vitestThresholds({ coverage })).toBeUndefined();
    }
  });
});

describe("the lists of vitest that are sets", () => {
  it("are compared without their order", () => {
    const config = (inline: unknown[], inlineFiles: string[]) => ({
      server: { deps: { inline, external: [/b/, "a"], inlineFiles } },
      setupFiles: ["/x/one.ts", "/x/two.ts"]
    });
    const setup = join(repo, "packages/a/a.test.js");
    expect(
      same(
        comparable(config(["b", /a/, "c"], [setup])),
        comparable(config(["c", "b", /a/], [setup, `file://${setup}`]))
      )
    ).toBe(true);
    expect(
      same(
        comparable(config(["b"], [setup])),
        comparable(config(["b", "c"], [setup]))
      )
    ).toBe(false);
    // The order of setup files is the order they run in.
    expect(
      same(
        comparable({ setupFiles: ["/x/one.ts", "/x/two.ts"] }),
        comparable({ setupFiles: ["/x/two.ts", "/x/one.ts"] })
      )
    ).toBe(false);
  });
});

describe("what the selection does not follow, in a run", () => {
  const dir = () => join(repo, "packages/a");
  const file = (path: string, content = "") => {
    mkdirSync(join(repo, path, ".."), { recursive: true });
    writeFileSync(join(repo, path), content);
  };
  const assumed = (conditionNames: string[]) => ({
    cwd: "packages/a",
    config: "packages/a/jest.config.js",
    preloads: [],
    inputs: ["packages/a/jest.config.js"],
    directories: ["packages/a"],
    conditions: ["node", "import", "require", "default"],
    conditionNames
  });
  const reading = (
    inputs: string[] = [],
    directories: string[] = [],
    changed?: string[]
  ) =>
    readingOf(
      select("jest"),
      {
        ...assumed([]),
        inputs: [...assumed([]).inputs, ...inputs],
        directories: [...assumed([]).directories, ...directories],
        changed
      },
      [dir()]
    );

  it("is another run with NODE_PATH in the repository", () => {
    const selection = select("jest");
    jest.spyOn(process, "cwd").mockReturnValue(dir());
    mkdirSync(join(dir(), "src"), { recursive: true });
    mkdirSync(join(repo, "node_modules/.pnpm/node_modules"), {
      recursive: true
    });
    try {
      // The directories that pnpm's binaries put there, and one that is
      // not there.
      process.env.NODE_PATH = [
        join(repo, "node_modules/.pnpm/node_modules"),
        join(repo, "missing"),
        "/"
      ].join(":");
      expect(processDiffers(selection, "jest").why).toBeUndefined();
      process.env.NODE_PATH = "src";
      expect(processDiffers(selection, "jest").why).toBe(
        "NODE_PATH names packages/a/src, a directory of the repository that the selection does not look for modules in"
      );
    } finally {
      delete process.env.NODE_PATH;
    }
  });

  it("is a reporter of the repository, and not one that is installed or built in", () => {
    file("packages/a/tools/reporter.js");
    file("packages/a/reports/junit.xml");
    file("node_modules/jest-junit/index.js");
    const installedReporter = join(repo, "node_modules/jest-junit/index.js");
    expect(
      unreadModule(
        [
          ["default", {}],
          "summary",
          [installedReporter, { outputFile: join(dir(), "reports/junit.xml") }]
        ],
        reading()
      )
    ).toBeUndefined();
    expect(
      unreadModule(
        [
          ["default", {}],
          [join(dir(), "tools/reporter.js"), {}]
        ],
        reading()
      )
    ).toBe("packages/a/tools/reporter.js");
    expect(unreadModule("./tools/reporter.js", reading())).toBe(
      "packages/a/tools/reporter.js"
    );
    expect(unreadModule(undefined, reading())).toBeUndefined();
  });

  it("is a reporter that is a package of the workspace, by its name", () => {
    file("packages/reporter/package.json", '{"name":"@repo/reporter"}');
    file("packages/reporter/index.js");
    file("packages/reporter/dot.js");
    file("node_modules/jest-junit/package.json", '{"name":"jest-junit"}');
    file("node_modules/jest-junit/index.js");
    mkdirSync(join(repo, "node_modules/@repo"), { recursive: true });
    symlinkSync(
      join(repo, "packages/reporter"),
      join(repo, "node_modules/@repo/reporter")
    );
    // The runner finds the package through its link, in the repository.
    expect(unreadModule(["default", "@repo/reporter"], reading())).toBe(
      "packages/reporter/index.js"
    );
    expect(
      unreadModule([["@repo/reporter/dot.js", { file: "out.txt" }]], reading())
    ).toBe("packages/reporter/dot.js");
    // A file of the package that is not there: the package.
    expect(unreadModule("@repo/reporter/other", reading())).toBe(
      "packages/reporter"
    );
    // The selection read it; an installed package; a name of the runner.
    expect(
      unreadModule(
        ["@repo/reporter", "jest-junit", "default", "dot", "verbose"],
        reading(["packages/reporter/index.js"])
      )
    ).toBeUndefined();
  });

  it("is a module that code in a string of the configuration imports", () => {
    expect(codeImports("React")).toBeUndefined();
    expect(codeImports("important: from here on")).toBeUndefined();
    expect(codeImports('import React from "react"')).toEqual(["react"]);
    expect(
      codeImports("import '../src/shim';\nconst x = require('./y')")
    ).toEqual(["../src/shim", "./y"]);
    expect(codeImports("await import(name)")).toEqual([]);
    file("node_modules/react/index.js");
    file("packages/ui/index.js");
    symlinkSync(join(repo, "packages/ui"), join(repo, "node_modules/ui"));
    const imported = (jsxInject: string) =>
      importedByStrings({ esbuild: { jsxInject }, define: { A: "1" } }, dir());
    expect(imported('import React from "react"')).toBeUndefined();
    expect(imported('import "node:fs"')).toBeUndefined();
    expect(imported('import "../src/shim"')).toEqual({
      key: "esbuild",
      module: "../src/shim"
    });
    // A package of the workspace is code of the repository.
    expect(imported('import "ui"')).toEqual({ key: "esbuild", module: "ui" });
    expect(imported("import(name)")).toEqual({
      key: "esbuild",
      module: "a module that cannot be read"
    });
  });

  it("is a condition of `exports` that the run and the selection take differently", () => {
    const node = new Set(["node", "node-addons"]);
    // No manifest of the repository names a condition that matters.
    for (const names of [[], ["default", "import", "require", "types"]]) {
      expect(conditionsDiffer(assumed(names), undefined)).toBeUndefined();
      expect(
        conditionsDiffer(assumed(names), new Set(["browser"]))
      ).toBeUndefined();
    }
    expect(
      conditionsDiffer(assumed(["node", "default"]), node)
    ).toBeUndefined();
    expect(conditionsDiffer(assumed(["browser"]), node)).toBeUndefined();
    expect(conditionsDiffer(assumed(["node"]), new Set(["browser"]))).toContain(
      "the condition `node` in its `exports`, which this run resolves without"
    );
    expect(
      conditionsDiffer(assumed(["browser"]), new Set(["browser"]))
    ).toContain(
      "the condition `browser` in its `exports`, which this run resolves with"
    );
    expect(conditionsDiffer(assumed(["node-addons"]), node)).toContain(
      "`node-addons`"
    );
    // A selection that followed every branch differs from no run, also
    // from one whose conditions cannot be told.
    for (const active of [node, new Set(["browser", "special"]), undefined]) {
      expect(
        conditionsDiffer(
          { ...assumed(["browser", "special"]), conditions: "all" },
          active
        )
      ).toBeUndefined();
    }
    expect(conditionsDiffer(assumed(["browser"]), undefined)).toContain(
      "the conditions of this run cannot be told"
    );
  });

  it("is the condition set of vite for the environment of a vitest project", () => {
    const of = (
      config: Record<string, unknown>,
      vite: Record<string, unknown> = {}
    ) => {
      const names = viteConditions(config, vite);
      return names && [...names].sort();
    };
    // Before vite 6: the conditions of the configuration, added to vite's.
    expect(of({ environment: "node" })).toEqual([
      "development",
      "module",
      "node"
    ]);
    expect(of({})).toEqual(["development", "module", "node"]);
    expect(
      of({ environment: "jsdom" }, { resolve: { conditions: ["special"] } })
    ).toEqual(["browser", "development", "module", "special"]);
    // Vite 6 and later: those of the environment, resolved.
    const environments = {
      ssr: {
        resolve: { conditions: ["module", "node", "development|production"] }
      },
      client: { resolve: { conditions: ["browser", "development|production"] } }
    };
    expect(of({ environment: "node" }, { environments })).toEqual([
      "development",
      "module",
      "node"
    ]);
    expect(
      of({ environment: "happy-dom" }, { environments, isProduction: true })
    ).toEqual(["browser", "production"]);
    expect(of({ environment: "node", browser: { enabled: true } })).toContain(
      "browser"
    );
    // An environment the plugin does not know, or one by the file's path.
    expect(of({ environment: "./env.js" })).toBeUndefined();
    expect(
      of({
        environment: "node",
        environmentMatchGlobs: [["**/*.dom.*", "jsdom"]]
      })
    ).toBeUndefined();
    // `node` and `browser` in a manifest are taken as the selection takes
    // them by tests that run in node, and `module` is not.
    const node = viteConditions({ environment: "node" }, {});
    expect(
      conditionsDiffer(assumed(["node", "browser"]), node)
    ).toBeUndefined();
    expect(conditionsDiffer(assumed(["module"]), node)).toContain("`module`");
  });

  it("is a main field of vite that the selection does not follow", () => {
    const followed = {
      ...assumed([]),
      mainFields: ["browser", "module", "jsnext:main", "jsnext", "main"]
    };
    // The lists of vite 5 and of vite 6 and later, and one of the user.
    for (const vite of [
      {},
      {
        resolve: { mainFields: ["browser", "module", "jsnext:main", "jsnext"] }
      },
      {
        resolve: { mainFields: ["module", "jsnext:main", "jsnext"] },
        ssr: { resolve: { mainFields: ["browser", "module", "main"] } },
        environments: {
          client: { resolve: { mainFields: ["browser", "module"] } },
          ssr: { resolve: { mainFields: ["module"] } }
        }
      }
    ]) {
      expect(mainFieldsDiffer(followed, vite)).toBeUndefined();
    }
    expect(
      mainFieldsDiffer(followed, {
        resolve: { mainFields: ["source", "main"] }
      })
    ).toBe(
      "vite enters packages through the field `source` of their manifests (`resolve.mainFields`), which the selection does not follow for the packages of the repository"
    );
    expect(
      mainFieldsDiffer(followed, {
        ssr: { resolve: { mainFields: ["svelte"] } }
      })
    ).toContain("`svelte` of their manifests (`ssr.resolve.mainFields`)");
    expect(
      mainFieldsDiffer(followed, {
        environments: { edge: { resolve: { mainFields: ["worker"] } } }
      })
    ).toContain("(`environments.edge.resolve.mainFields`)");
    // A document that names no field: the selection went by `main` alone.
    expect(
      mainFieldsDiffer(assumed([]), { resolve: { mainFields: ["main"] } })
    ).toBeUndefined();
    expect(
      mainFieldsDiffer(assumed([]), {
        resolve: { mainFields: ["module", "main"] }
      })
    ).toContain("`module`");
  });

  it("is the condition set of a jest environment, also one a test file names", () => {
    const plain = join(dir(), "a.test.js");
    const environment = (name: string, options = {}) => ({
      testEnvironment: `/x/node_modules/jest-environment-${name}/build/index.js`,
      testEnvironmentOptions: options
    });
    const differs = (
      names: string[],
      config: Record<string, unknown>,
      paths = [plain]
    ) => exportConditionsDiffer(assumed(names), config, paths);
    expect(differs(["browser"], environment("node"))).toBeUndefined();
    expect(differs(["node"], environment("node"))).toBeUndefined();
    expect(differs(["browser"], environment("jsdom"))).toContain("`browser`");
    expect(differs(["node"], environment("jsdom"))).toContain("`node`");
    expect(differs([], environment("jsdom"))).toBeUndefined();
    expect(
      differs(
        ["special"],
        environment("node", { customExportConditions: ["special"] })
      )
    ).toContain("`special`");
    expect(
      differs(["special"], { testEnvironment: join(dir(), "env.js") })
    ).toContain("cannot be told");
    expect(
      differs([], { testEnvironment: join(dir(), "env.js") })
    ).toBeUndefined();
    // A comment of a test file that names an environment.
    file(
      "packages/a/dom.test.js",
      "/** @jest-environment jsdom */\ntest('x', () => {});\n"
    );
    const dom = join(dir(), "dom.test.js");
    expect(differs(["browser"], environment("node"), [plain, dom])).toContain(
      "a test file names a test environment of its own"
    );
    expect(differs([], environment("node"), [plain, dom])).toBeUndefined();
  });

  it("is every file a tsconfig includes, when ts-jest checks types", () => {
    file("node_modules/ts-jest/package.json", '{ "version": "29.2.0" }');
    file("node_modules/ts-jest/dist/index.js");
    const transformer = join(repo, "node_modules/ts-jest/dist/index.js");
    const config = (options?: Record<string, unknown>, globals = {}) => ({
      rootDir: dir(),
      globals,
      transform: [["\\.ts$", transformer, options]]
    });
    expect(typesChecked(config())).toContain("ts-jest checks the types");
    expect(
      typesChecked(config({ diagnostics: { warnOnly: false } }))
    ).toContain("ts-jest checks the types");
    for (const options of [
      { diagnostics: false },
      { isolatedModules: true },
      { transpilation: true },
      { tsconfig: { isolatedModules: true } }
    ]) {
      expect(typesChecked(config(options))).toBeUndefined();
    }
    expect(
      typesChecked(config(undefined, { "ts-jest": { diagnostics: false } }))
    ).toBeUndefined();
    // Another transformer compiles without checking.
    expect(
      typesChecked({
        rootDir: dir(),
        transform: [["\\.ts$", "/x/node_modules/babel-jest/build/index.js", {}]]
      })
    ).toBeUndefined();
  });

  it("is not what the transformer of Next.js is told of the project's directories", () => {
    mkdirSync(join(dir(), "pages"), { recursive: true });
    const options = { pagesDir: join(dir(), "pages"), serverComponents: false };
    const transform = (module: string) => ({
      rootDir: dir(),
      roots: [dir()],
      transform: [["\\.tsx?$", module, options]]
    });
    expect(
      jestReadingDiffers(
        transform("/x/node_modules/next/dist/build/swc/jest-transformer.js"),
        reading()
      )
    ).toBeUndefined();
    // The same options of a transformer of the repository are looked at.
    expect(
      jestReadingDiffers(
        transform(join(dir(), "next/dist/build/swc/jest-transformer.js")),
        reading()
      )
    ).toContain("`transform` names packages/a/pages");
  });

  it("is not an unchanged directory of the package in the options of a transformer that the selection read", () => {
    mkdirSync(join(dir(), "pages"), { recursive: true });
    mkdirSync(join(repo, "packages/b/pages"), { recursive: true });
    mkdirSync(join(repo, "schema"), { recursive: true });
    file("packages/a/tools/transformer.js");
    file("packages/a/tools/plugin.js");
    const transformer = join(dir(), "tools/transformer.js");
    const config = (
      options: Record<string, unknown>,
      module = transformer
    ) => ({
      rootDir: dir(),
      roots: [dir()],
      transform: [["\\.tsx?$", module, options]]
    });
    const directories = {
      pagesDir: join(dir(), "pages"),
      jsConfig: { compilerOptions: { paths: { "@/*": ["./pages/*"] } } },
      resolvedBaseUrl: { baseUrl: dir(), isImplicit: true }
    };
    const listed = ["packages/a/tools/transformer.js"];
    const read = (changed?: string[], more: string[] = []) =>
      reading(listed, more, changed);
    // No file at or below the directory changed: what the transformer
    // reads there is what it read before. The directory of the package
    // itself is one the document lists.
    for (const changed of [
      [],
      ["packages/a/src/index.js", "packages/a/pages-old/a.js"]
    ]) {
      expect(
        jestReadingDiffers(config(directories), read(changed))
      ).toBeUndefined();
    }
    // A file below it changed, is new or is deleted: every test is kept,
    // and the line names the directory.
    for (const changed of [
      ["packages/a/pages/index.js"],
      ["packages/a/pages/deep/er/data.graphql"],
      ["packages/a/pages"]
    ]) {
      expect(jestReadingDiffers(config(directories), read(changed))).toBe(
        `the options of the transformer packages/a/tools/transformer.js name the directory packages/a/pages, and ${changed[0]} below it changed`
      );
    }
    // A directory of the package that is deleted with what it held.
    expect(
      jestReadingDiffers(
        config({ dir: join(dir(), "macros") }),
        read(["packages/a/macros/m.js"])
      )
    ).toBe(
      "the options of the transformer packages/a/tools/transformer.js name packages/a/macros, and packages/a/macros/m.js changed"
    );
    expect(
      jestReadingDiffers(config({ dir: join(dir(), "macros") }), read([]))
    ).toBeUndefined();
    // A directory written as a word, or from the project's root: the
    // transformer joins it to the root, so it is the directory, with a
    // change below it and without one.
    mkdirSync(join(dir(), "macros/deep"), { recursive: true });
    for (const written of ["macros", "./macros", "macros/", "macros/deep"]) {
      const named = written === "macros/deep" ? "macros/deep" : "macros";
      expect(
        jestReadingDiffers(
          config({ dir: written }),
          read(["packages/a/macros/deep/m.js"])
        )
      ).toBe(
        `the options of the transformer packages/a/tools/transformer.js name the directory packages/a/${named}, and packages/a/macros/deep/m.js below it changed`
      );
      expect(
        jestReadingDiffers(
          config({ dir: written }),
          read(["packages/a/src/index.js"])
        )
      ).toBeUndefined();
      // A document that does not say what changed accepts no directory.
      expect(jestReadingDiffers(config({ dir: written }), read())).toContain(
        `\`transform\` names packages/a/${named}`
      );
    }
    // A relative path of the package that is deleted with what it held.
    for (const written of ["gone", "./gone", "gone/deep"]) {
      expect(
        jestReadingDiffers(
          config({ dir: written }),
          read(["packages/a/gone/deep/m.js"])
        )
      ).toBe(
        `the options of the transformer packages/a/tools/transformer.js name packages/a/${written.replace("./", "")}, and packages/a/gone/deep/m.js changed`
      );
      expect(
        jestReadingDiffers(config({ dir: written }), read([]))
      ).toBeUndefined();
    }
    // A word that is no directory, a pattern, a URL and code name nothing.
    expect(
      jestReadingDiffers(
        config({
          mode: "test",
          target: "node",
          match: "^.+\\.tsx?$",
          url: "https://example.com/macros",
          banner: "first line\nmacros"
        }),
        read(["packages/a/macros/deep/m.js", "packages/a/src/index.js"])
      )
    ).toBeUndefined();
    // A document that does not say what changed accepts no directory.
    expect(jestReadingDiffers(config(directories), read())).toContain(
      "`transform` names packages/a/pages"
    );
    // A directory outside the package must be listed, changed or not: of
    // another package, at the root of the repository.
    for (const [outside, path] of [
      [join(repo, "packages/b/pages"), "packages/b/pages"],
      [join(repo, "schema"), "schema"],
      [realpathSync(repo), "."]
    ]) {
      expect(jestReadingDiffers(config({ dir: outside }), read([]))).toContain(
        `\`transform\` names ${path}, which the selection did not read`
      );
      if (path !== ".") {
        expect(
          jestReadingDiffers(config({ dir: outside }), read([], [path]))
        ).toBeUndefined();
      }
    }
    // The selection did not read the transformer: its options are looked at
    // like every string, and it is named itself.
    expect(
      jestReadingDiffers(config(directories), reading([], [], []))
    ).toContain("`transform` names packages/a/");
    expect(jestReadingDiffers(config({}), reading([], [], []))).toContain(
      "`transform` names packages/a/tools/transformer.js"
    );
    // A file that the options name is read by someone: it must be listed,
    // whatever changed.
    const plugin = { plugins: [join(dir(), "tools/plugin.js")] };
    expect(
      jestReadingDiffers(config({ ...directories, ...plugin }), read([]))
    ).toContain("`transform` names packages/a/tools/plugin.js");
    expect(
      jestReadingDiffers(
        config(plugin),
        reading([...listed, "packages/a/tools/plugin.js"], [], [])
      )
    ).toBeUndefined();
    // An installed transformer that is not the one of Next.js: looked at
    // as before.
    file("node_modules/other/index.js");
    expect(
      jestReadingDiffers(
        config(directories, join(repo, "node_modules/other/index.js")),
        read([])
      )
    ).toContain("`transform` names packages/a/pages");
    // Other keys of the configuration with the same directory: code is
    // found there, and no list of changes accepts it.
    for (const [key, value] of [
      ["modulePaths", [join(dir(), "pages")]],
      ["setupFiles", [join(dir(), "pages")]],
      ["resolver", join(dir(), "pages")],
      ["testEnvironment", join(dir(), "pages")],
      ["globals", { dir: join(dir(), "pages") }]
    ] as const) {
      expect(
        jestReadingDiffers({ ...config(directories), [key]: value }, read([]))
      ).toContain(`\`${key}\``);
    }
  });

  // Jest does not replace `<rootDir>` in the options of a transformer; the
  // transformer does (as ts-jest does for `tsconfig`).
  it("is a changed directory that the options of a transformer name from `<rootDir>`", () => {
    mkdirSync(join(dir(), "macros"), { recursive: true });
    file("packages/a/tools/transformer.js");
    const config = (written: string) => ({
      rootDir: dir(),
      roots: [dir()],
      transform: [
        ["\\.js$", join(dir(), "tools/transformer.js"), { dir: written }]
      ]
    });
    const listed = ["packages/a/tools/transformer.js"];
    for (const written of ["<rootDir>/macros", "<rootDir>/macros/*.js"]) {
      expect(
        jestReadingDiffers(
          config(written),
          reading(listed, [], ["packages/a/macros/m.js"])
        )
      ).toBe(
        "the options of the transformer packages/a/tools/transformer.js name the directory packages/a/macros, and packages/a/macros/m.js below it changed"
      );
      expect(
        jestReadingDiffers(
          config(written),
          reading(listed, [], ["packages/a/src/index.js"])
        )
      ).toBeUndefined();
    }
  });

  // The same for a file that the options name from `<rootDir>`: it must be
  // one the selection read.
  it("is a file that the options of a transformer name from `<rootDir>`", () => {
    file("packages/a/tools/transformer.js");
    file("packages/a/tools/plugin.js");
    const config = {
      rootDir: dir(),
      roots: [dir()],
      transform: [
        [
          "\\.js$",
          join(dir(), "tools/transformer.js"),
          { plugin: "<rootDir>/tools/plugin.js" }
        ]
      ]
    };
    expect(
      jestReadingDiffers(
        config,
        reading(["packages/a/tools/transformer.js"], [], [])
      )
    ).toContain("`transform` names packages/a/tools/plugin.js");
  });

  // A changed path that holds the directory: the document lists a
  // submodule by the path of the submodule alone, and the directory of the
  // options is inside it.
  it("is a directory of the options inside a changed submodule of the package", () => {
    mkdirSync(join(dir(), "vendor/macros"), { recursive: true });
    file("packages/a/tools/transformer.js");
    const config = {
      rootDir: dir(),
      roots: [dir()],
      transform: [
        [
          "\\.js$",
          join(dir(), "tools/transformer.js"),
          { dir: join(dir(), "vendor/macros") }
        ]
      ]
    };
    expect(
      jestReadingDiffers(
        config,
        reading(["packages/a/tools/transformer.js"], [], ["packages/a/vendor"])
      )
    ).toContain("packages/a/vendor");
  });

  it("is nothing in the options of a transformer that the configuration vouches for and the selection read", () => {
    mkdirSync(join(dir(), "components"), { recursive: true });
    mkdirSync(join(repo, "packages/b/src"), { recursive: true });
    file("packages/a/test/transformer.cjs");
    file("packages/a/test/other.cjs");
    file("packages/a/test/plugin.js");
    const transformer = join(dir(), "test/transformer.cjs");
    const options = {
      pagesDir: join(dir(), "components"),
      jsConfig: {
        compilerOptions: {
          paths: { "@b/*": [join(repo, "packages/b/src/*")] }
        }
      },
      resolvedBaseUrl: { baseUrl: realpathSync(repo), isImplicit: false },
      plugin: join(dir(), "test/plugin.js")
    };
    const config = (module = transformer) => ({
      rootDir: dir(),
      roots: [dir()],
      transform: [["\\.tsx?$", module, options]]
    });
    const listed = ["packages/a/test/transformer.cjs"];
    // Every change: in a directory of the package that the options name,
    // elsewhere, none.
    const changes = [
      [],
      ["packages/a/src/index.js"],
      ["packages/a/components/button.js"]
    ];
    // Not vouched for: the directory of another package keeps every test,
    // and the line says what can be done.
    for (const changed of changes) {
      expect(
        jestReadingDiffers(config(), reading(listed, [], changed))
      ).toMatch(
        /^`transform` names (packages\/b\/src|\.|packages\/a\/test\/plugin\.js), which the selection did not read from the configuration \(the `transformers` option of the plugin can vouch for the transformer packages\/a\/test\/transformer\.cjs\)$|^the options of the transformer packages\/a\/test\/transformer\.cjs name the directory packages\/a\/components, and packages\/a\/components\/button\.js below it changed$/
      );
    }
    // Vouched for, however the path is written, and listed: nothing of the
    // options is looked at, whatever changed.
    symlinkSync(transformer, join(dir(), "test/link.cjs"));
    for (const vouched of [
      "<rootDir>/test/transformer.cjs",
      "test/transformer.cjs",
      "./test/transformer.cjs",
      transformer,
      "<rootDir>/test/link.cjs"
    ]) {
      for (const changed of [...changes, undefined]) {
        expect(
          jestReadingDiffers(config(), reading(listed, [], changed), [vouched])
        ).toBeUndefined();
      }
    }
    // Vouched for, but the selection did not read it as a transformer: a
    // change of its code would run no test. Its options and the file itself
    // are looked at.
    expect(
      jestReadingDiffers(config(), reading([], [], []), [
        "<rootDir>/test/transformer.cjs"
      ])
    ).toMatch(
      /^`transform` names packages\/a\/[a-z/.]+, which the selection did not read from the configuration$/
    );
    // Another file than the transformer jest resolved, a file that is not
    // there, a directory, the name of a package: nothing is vouched for.
    for (const vouched of [
      "<rootDir>/test/other.cjs",
      "<rootDir>/test/missing.cjs",
      "<rootDir>/test",
      "<rootDir>",
      "transformer.cjs",
      "next"
    ]) {
      expect(
        jestReadingDiffers(config(), reading(listed, [], []), [vouched])
      ).toContain("`transform` names ");
      expect(
        jestReadingDiffers(
          config(),
          reading(listed, [], ["packages/a/components/button.js"]),
          [vouched]
        )
      ).toBeDefined();
    }
    // The transformer that is vouched for is not the one of this entry:
    // the options of the other one are looked at.
    expect(
      jestReadingDiffers(
        config(join(dir(), "test/other.cjs")),
        reading([...listed, "packages/a/test/other.cjs"], [], []),
        ["<rootDir>/test/transformer.cjs"]
      )
    ).toContain(
      "(the `transformers` option of the plugin can vouch for the transformer packages/a/test/other.cjs)"
    );
    // Only the options of the transformer: the same directory under
    // another key is looked at.
    expect(
      jestReadingDiffers(
        { ...config(), modulePaths: [join(repo, "packages/b/src")] },
        reading(listed, [], []),
        ["<rootDir>/test/transformer.cjs"]
      )
    ).toContain("`modulePaths`");
    expect(
      jestReadingDiffers(
        { ...config(), setupFiles: [join(dir(), "test/plugin.js")] },
        reading(listed, [], []),
        ["<rootDir>/test/transformer.cjs"]
      )
    ).toBe(
      "`setupFiles` names packages/a/test/plugin.js, which the selection did not read from the configuration"
    );
  });

  it("is not the directory of the run in the options of the test environment", () => {
    file("packages/a/support/setup.js");
    file("packages/a/src/index.js");
    const config = (options: unknown) => ({
      rootDir: dir(),
      roots: [dir()],
      testEnvironmentOptions: options
    });
    jest.spyOn(process, "cwd").mockReturnValue(dir());
    try {
      for (const options of [
        { repositoryRoot: realpathSync(repo) },
        { rootDir: dir(), nested: { cwd: process.cwd() } },
        { url: "http://localhost", where: "." },
        { where: `file://${dir()}` }
      ]) {
        expect(jestReadingDiffers(config(options), reading())).toBeUndefined();
      }
      // Another directory, a file, a directory in front of a template.
      for (const [options, path] of [
        [{ fixtures: join(dir(), "support") }, "packages/a/support"],
        [
          { setup: join(dir(), "support/setup.js") },
          "packages/a/support/setup.js"
        ],
        [{ sources: `${join(dir(), "src")}/$1` }, "packages/a/src"],
        [{ other: join(repo, "packages") }, "packages"]
      ] as const) {
        expect(jestReadingDiffers(config(options), reading())).toContain(
          `\`testEnvironmentOptions\` names ${path}`
        );
      }
      // The same directories below a key that modules are found through.
      expect(
        jestReadingDiffers(
          { ...config({}), modulePaths: [realpathSync(repo)] },
          reading()
        )
      ).toContain("`modulePaths`");
      expect(
        jestReadingDiffers(
          { ...config({}), globals: { root: realpathSync(repo) } },
          reading()
        )
      ).toContain("`globals` names .");
    } finally {
      jest.restoreAllMocks();
    }
  });
});
