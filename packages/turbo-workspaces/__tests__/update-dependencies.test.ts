import os from "node:os";
import path from "node:path";
import fs from "fs-extra";
import semver from "semver";
import { describe, it, expect, jest } from "@jest/globals";
import { Logger } from "../src/logger";
import { getWorkspaceDetails } from "../src/get-workspace-details";
import { MANAGERS } from "../src/managers";
import type { PackageManager } from "../src/types";

jest.mock("execa", () => jest.fn());

interface PackageJson {
  name: string;
  version?: string;
  private?: boolean;
  workspaces?: Array<string>;
  packageManager?: string;
  dependencies?: Record<string, string>;
  devDependencies?: Record<string, string>;
}

const VERSIONS = {
  npm: "10.5.0",
  pnpm: "9.12.3",
  yarn: "4.5.0",
  bun: "1.2.0"
} as const;

const YARN_1 = "1.22.22";

type TestManager = keyof typeof VERSIONS;

function makeProject({ from, range }: { from: TestManager; range: string }) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-workspaces-"));
  const write = (dir: string, packageJson: PackageJson) => {
    const file = path.join(root, dir, "package.json");
    fs.outputFileSync(file, `${JSON.stringify(packageJson, null, 4)}\n`);
    return file;
  };

  write(".", {
    name: "root",
    private: true,
    packageManager: `${from}@${VERSIONS[from]}`,
    ...(from === "pnpm" ? {} : { workspaces: ["packages/*"] }),
    devDependencies: { ui: range }
  });
  if (from === "pnpm") {
    fs.writeFileSync(
      path.join(root, "pnpm-workspace.yaml"),
      'packages:\n  - "packages/*"\n'
    );
  }
  const ui = write("packages/ui", { name: "ui", version: "1.2.3" });
  const web = write("packages/web", {
    name: "web",
    version: "0.0.0",
    dependencies: { ui: range, "is-number": "^7.0.0" }
  });

  return { root, ui, web };
}

async function convert(
  root: string,
  from: PackageManager,
  to: TestManager,
  version: string = VERSIONS[to]
) {
  const project = await getWorkspaceDetails({ root });
  await MANAGERS[to].create({
    project,
    to: { name: to, version },
    logger: new Logger({ interactive: false }),
    options: { interactive: false }
  });
}

describe("updateDependencies", () => {
  it.each([
    { from: "yarn", to: "npm", version: VERSIONS.npm },
    { from: "bun", to: "npm", version: VERSIONS.npm },
    { from: "bun", to: "yarn", version: YARN_1 },
    { from: "pnpm", to: "npm", version: VERSIONS.npm },
    { from: "pnpm", to: "yarn", version: YARN_1 }
  ] as const)(
    "removes the workspace protocol when converting $from to $to $version",
    async ({ from, to, version }) => {
      const { root, web } = makeProject({ from, range: "workspace:*" });

      await convert(root, from, to, version);

      expect((fs.readJsonSync(web) as PackageJson).dependencies).toEqual({
        ui: "*",
        "is-number": "^7.0.0"
      });
      expect(
        (fs.readJsonSync(path.join(root, "package.json")) as PackageJson)
          .devDependencies
      ).toEqual({ ui: "*" });
    }
  );

  it.each([
    { range: "workspace:^", uiVersion: "1.2.3", expected: "^1.2.3" },
    { range: "workspace:~", uiVersion: "1.2.3", expected: "~1.2.3" },
    {
      range: "workspace:^",
      uiVersion: "2.0.0-beta.1",
      expected: "^2.0.0-beta.1"
    },
    { range: "workspace:^1.0.0", uiVersion: "1.2.3", expected: "^1.0.0" },
    { range: "workspace:^", uiVersion: undefined, expected: "*" },
    { range: "workspace:~", uiVersion: "not-semver", expected: "*" }
  ])(
    "converts $range to $expected when the workspace version is $uiVersion",
    async ({ range, uiVersion, expected }) => {
      const { root, ui, web } = makeProject({ from: "pnpm", range });
      fs.writeJsonSync(ui, { name: "ui", version: uiVersion });

      await convert(root, "pnpm", "npm");

      const converted = (fs.readJsonSync(web) as PackageJson).dependencies?.ui;
      expect(converted).toEqual(expected);
      expect(semver.validRange(converted)).not.toBeNull();
    }
  );

  it.each([
    { from: "bun", to: "yarn", range: "workspace:*", version: "4.5.0" },
    { from: "bun", to: "yarn", range: "workspace:^", version: "4.5.0" },
    { from: "bun", to: "yarn", range: "workspace:^1.0.0", version: "4.5.0" },
    { from: "bun", to: "yarn", range: "workspace:*", version: "2.0.0" },
    { from: "bun", to: "yarn", range: "workspace:*", version: "4.0.0-rc.1" },
    { from: "pnpm", to: "yarn", range: "workspace:*", version: "4.5.0" },
    { from: "pnpm", to: "yarn", range: "workspace:~", version: "4.5.0" },
    { from: "pnpm", to: "bun", range: "workspace:*", version: "1.2.0" },
    { from: "pnpm", to: "bun", range: "workspace:^", version: "1.2.0" },
    { from: "yarn", to: "bun", range: "workspace:*", version: "1.2.0" }
  ] as const)(
    "keeps $range when converting $from to $to $version",
    async ({ from, to, range, version }) => {
      const { root, ui, web } = makeProject({ from, range });
      // without the protocol, `*` does not match a prerelease in yarn, which
      // looks for the package in the registry instead
      fs.writeJsonSync(ui, {
        name: "ui",
        version: "1.0.0-beta.1",
        private: true
      });

      await convert(root, from, to, version);

      expect((fs.readJsonSync(web) as PackageJson).dependencies).toEqual({
        ui: range,
        "is-number": "^7.0.0"
      });
      expect(
        (fs.readJsonSync(path.join(root, "package.json")) as PackageJson)
          .devDependencies
      ).toEqual({ ui: range });
    }
  );

  it("keeps workspace:^ when converting between managers that support it", async () => {
    const { root, web } = makeProject({ from: "yarn", range: "workspace:^" });

    await convert(root, "yarn", "bun");

    expect((fs.readJsonSync(web) as PackageJson).dependencies?.ui).toEqual(
      "workspace:^"
    );
  });

  it("keeps the workspace protocol when the package manager is unchanged", async () => {
    const { root, web } = makeProject({ from: "yarn", range: "workspace:^" });

    await convert(root, "yarn", "yarn");

    expect((fs.readJsonSync(web) as PackageJson).dependencies?.ui).toEqual(
      "workspace:^"
    );
  });

  it("does not rewrite package.json files that need no changes", async () => {
    const { root, web } = makeProject({ from: "npm", range: "*" });
    const before = fs.readFileSync(web, "utf8");

    await convert(root, "npm", "yarn");

    expect(fs.readFileSync(web, "utf8")).toEqual(before);
  });
});
