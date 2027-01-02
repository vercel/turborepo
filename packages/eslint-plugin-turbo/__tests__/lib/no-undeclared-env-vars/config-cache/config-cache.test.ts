import path from "node:path";
import fs from "node:fs";
import os from "node:os";
import { Linter } from "eslint";
import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  jest
} from "@jest/globals";
import { setupTestFixtures } from "@turbo/test-utils";
import { RULES } from "../../../../lib/constants";
import rule, { clearCache } from "../../../../lib/rules/no-undeclared-env-vars";
import { Project } from "../../../../lib/utils/calculate-inputs";

const FIXTURE = "workspace-configs";

const linter = new Linter();

interface FsSnapshot {
  configExistsSync: number;
  configStatSync: number;
  configReadFileSync: number;
}

function isTurboConfigPath(filePath: fs.PathLike | number): boolean {
  return (
    typeof filePath === "string" &&
    /turbo\.jsonc?$/.test(path.basename(filePath))
  );
}

function instrumentFs() {
  const counts: FsSnapshot = {
    configExistsSync: 0,
    configStatSync: 0,
    configReadFileSync: 0
  };
  const originals = {
    existsSync: fs.existsSync,
    statSync: fs.statSync,
    readFileSync: fs.readFileSync
  };
  const mutableFs = fs as unknown as {
    existsSync: typeof fs.existsSync;
    statSync: typeof fs.statSync;
    readFileSync: typeof fs.readFileSync;
  };

  mutableFs.existsSync = ((
    ...args: Parameters<typeof fs.existsSync>
  ): ReturnType<typeof fs.existsSync> => {
    if (isTurboConfigPath(args[0])) {
      counts.configExistsSync++;
    }
    return originals.existsSync(...args);
  }) as typeof fs.existsSync;

  mutableFs.statSync = ((
    ...args: Parameters<typeof fs.statSync>
  ): ReturnType<typeof fs.statSync> => {
    if (isTurboConfigPath(args[0])) {
      counts.configStatSync++;
    }
    return originals.statSync(...args);
  }) as typeof fs.statSync;

  mutableFs.readFileSync = ((
    ...args: Parameters<typeof fs.readFileSync>
  ): ReturnType<typeof fs.readFileSync> => {
    if (isTurboConfigPath(args[0])) {
      counts.configReadFileSync++;
    }
    return originals.readFileSync(...args);
  }) as typeof fs.readFileSync;

  return {
    snapshot: (): FsSnapshot => ({ ...counts }),
    restore: () => {
      mutableFs.existsSync = originals.existsSync;
      mutableFs.statSync = originals.statSync;
      mutableFs.readFileSync = originals.readFileSync;
    }
  };
}

describe("turbo config cache in no-undeclared-env-vars", () => {
  const { useFixture } = setupTestFixtures({
    directory: path.join(__dirname, "../../../../")
  });

  let mockNow: number;

  const lintFile = (
    filename: string,
    code: string,
    cwd: string
  ): Array<{ message: string }> =>
    linter.verify(
      code,
      {
        plugins: {
          turbo: { rules: { [RULES.noUndeclaredEnvVars]: rule } }
        },
        languageOptions: { ecmaVersion: 2020, sourceType: "module" },
        rules: {
          "turbo/no-undeclared-env-vars": ["error", { cwd }]
        }
      },
      { filename }
    );

  beforeEach(() => {
    clearCache();
    mockNow = 1_700_000_000_000;
    jest.spyOn(Date, "now").mockImplementation(() => mockNow);
  });

  afterEach(() => {
    jest.restoreAllMocks();
    clearCache();
  });

  it("does not re-validate turbo configs for every file in a batch", () => {
    const { root: cwd } = useFixture({ fixture: FIXTURE });
    const files = [
      path.join(cwd, "apps/web/index.js"),
      path.join(cwd, "apps/docs/index.js"),
      path.join(cwd, "packages/ui/index.js")
    ];
    const code = "const { ENV_1 } = process.env;";

    const instrument = instrumentFs();
    try {
      lintFile(files[0], code, cwd);
      const afterFirstFile = instrument.snapshot();

      for (let i = 0; i < 24; i++) {
        lintFile(files[i % files.length], code, cwd);
      }
      const afterBatch = instrument.snapshot();

      expect(
        afterBatch.configExistsSync - afterFirstFile.configExistsSync
      ).toBe(0);
      expect(afterBatch.configStatSync - afterFirstFile.configStatSync).toBe(0);
      expect(
        afterBatch.configReadFileSync - afterFirstFile.configReadFileSync
      ).toBe(0);
    } finally {
      instrument.restore();
    }
  });

  it("validates via stat metadata without reading config contents", () => {
    const { root: cwd } = useFixture({ fixture: FIXTURE });
    const webFile = path.join(cwd, "apps/web/index.js");
    const code = "const { ENV_2 } = process.env;";

    const instrument = instrumentFs();
    try {
      lintFile(webFile, code, cwd);
      const afterInit = instrument.snapshot();

      mockNow += 1_500;
      lintFile(webFile, code, cwd);
      const afterValidation = instrument.snapshot();

      expect(
        afterValidation.configStatSync - afterInit.configStatSync
      ).toBeGreaterThan(0);
      expect(
        afterValidation.configReadFileSync - afterInit.configReadFileSync
      ).toBe(0);

      expect(lintFile(webFile, code, cwd)).toEqual([]);
    } finally {
      instrument.restore();
    }
  });

  it("serves cached configs within the interval and picks up same-size edits on the next validation", () => {
    const { root: cwd } = useFixture({ fixture: FIXTURE });
    const webFile = path.join(cwd, "apps/web/index.js");
    const webConfigPath = path.join(cwd, "apps/web/turbo.json");
    const original = fs.readFileSync(webConfigPath, "utf8");

    expect(lintFile(webFile, "const { ENV_2 } = process.env;", cwd)).toEqual(
      []
    );

    const edited = original.replace('"ENV_2"', '"ENV_4"');
    expect(edited).not.toBe(original);
    expect(edited).toHaveLength(original.length);
    fs.writeFileSync(webConfigPath, edited);

    expect(lintFile(webFile, "const { ENV_4 } = process.env;", cwd)).toEqual([
      expect.objectContaining({
        message: expect.stringContaining("ENV_4 is not listed")
      })
    ]);

    mockNow += 1_500;
    expect(lintFile(webFile, "const { ENV_4 } = process.env;", cwd)).toEqual(
      []
    );
    expect(lintFile(webFile, "const { ENV_2 } = process.env;", cwd)).toEqual([
      expect.objectContaining({
        message: expect.stringContaining("ENV_2 is not listed")
      })
    ]);
  });

  it("detects removed and newly added workspace configs", () => {
    const { root: cwd } = useFixture({ fixture: FIXTURE });
    const docsFile = path.join(cwd, "apps/docs/index.js");
    const docsConfigPath = path.join(cwd, "apps/docs/turbo.json");
    const original = fs.readFileSync(docsConfigPath, "utf8");

    expect(lintFile(docsFile, "const { ENV_3 } = process.env;", cwd)).toEqual(
      []
    );

    fs.rmSync(docsConfigPath);
    mockNow += 1_500;
    expect(lintFile(docsFile, "const { ENV_3 } = process.env;", cwd)).toEqual([
      expect.objectContaining({
        message: "ENV_3 is not listed as a dependency in root turbo.json"
      })
    ]);

    fs.writeFileSync(docsConfigPath, original.replace('"ENV_3"', '"ENV_5"'));
    mockNow += 1_500;
    expect(lintFile(docsFile, "const { ENV_5 } = process.env;", cwd)).toEqual(
      []
    );
    expect(lintFile(docsFile, "const { ENV_3 } = process.env;", cwd)).toEqual([
      expect.objectContaining({
        message: expect.stringContaining("ENV_3 is not listed")
      })
    ]);
  });

  it("detects edits to the root config on the next validation", () => {
    const { root: cwd } = useFixture({ fixture: FIXTURE });
    const docsFile = path.join(cwd, "apps/docs/index.js");
    const rootConfigPath = path.join(cwd, "turbo.json");
    const original = fs.readFileSync(rootConfigPath, "utf8");

    expect(lintFile(docsFile, "const { CI } = process.env;", cwd)).toEqual([]);

    const edited = original.replace('"CI"', '"CI_2"');
    expect(edited).not.toBe(original);
    fs.writeFileSync(rootConfigPath, edited);

    mockNow += 1_500;
    expect(lintFile(docsFile, "const { CI_2 } = process.env;", cwd)).toEqual(
      []
    );
    expect(lintFile(docsFile, "const { CI } = process.env;", cwd)).toEqual([
      expect.objectContaining({
        message: expect.stringContaining("CI is not listed")
      })
    ]);
  });

  it("handles invalid workspace turbo.json on reload and recovers after it is fixed", () => {
    const { root: cwd } = useFixture({ fixture: FIXTURE });
    const webFile = path.join(cwd, "apps/web/index.js");
    const webConfigPath = path.join(cwd, "apps/web/turbo.json");
    const original = fs.readFileSync(webConfigPath, "utf8");

    expect(
      lintFile(webFile, "const { CI, ENV_2 } = process.env;", cwd)
    ).toEqual([]);

    fs.writeFileSync(webConfigPath, "invalid json");
    mockNow += 1_500;
    expect(lintFile(webFile, "const { CI } = process.env;", cwd)).toEqual([]);
    expect(lintFile(webFile, "const { ENV_2 } = process.env;", cwd)).toEqual([
      expect.objectContaining({
        message: "ENV_2 is not listed as a dependency in root turbo.json"
      })
    ]);

    fs.writeFileSync(webConfigPath, original);
    mockNow += 1_500;
    expect(
      lintFile(webFile, "const { CI, ENV_2 } = process.env;", cwd)
    ).toEqual([]);
  });

  it("produces identical findings with a warm cache as with a cold cache", () => {
    const { root: cwd } = useFixture({ fixture: FIXTURE });
    const files = [
      {
        file: path.join(cwd, "apps/web/index.js"),
        code: "const { ENV_2, ENV_9 } = process.env;"
      },
      {
        file: path.join(cwd, "apps/docs/index.js"),
        code: "const { ENV_3, ENV_9 } = process.env;"
      },
      {
        file: path.join(cwd, "packages/ui/index.js"),
        code: "const { IS_SERVER, ENV_9 } = process.env;"
      }
    ];

    const warm = files.map(({ file, code }) => lintFile(file, code, cwd));

    const cold = files.map(({ file, code }) => {
      clearCache();
      mockNow += 1_500;
      return lintFile(file, code, cwd);
    });

    expect(warm).toEqual(cold);
  });
});

describe("Project.reload", () => {
  const { useFixture } = setupTestFixtures({
    directory: path.join(__dirname, "../../../../")
  });

  afterEach(() => {
    clearCache();
  });

  it("updates key() and test() after turbo.json and .env edits", () => {
    const { root: cwd } = useFixture({ fixture: FIXTURE });
    const project = new Project(cwd);
    const initialDotEnvHash =
      project.key().workspaceTasks.web.build.dotEnv?.hashes[".env"];

    expect(project.test("web", "ENV_2")).toBe(true);
    expect(project.test("web", "ENV_4")).toBe(false);
    expect(project.test("web", "ADDED_DOT_ENV")).toBe(false);

    const webConfigPath = path.join(cwd, "apps/web/turbo.json");
    const webDotEnvPath = path.join(cwd, "apps/web/.env");
    fs.writeFileSync(
      webConfigPath,
      fs.readFileSync(webConfigPath, "utf8").replace('"ENV_2"', '"ENV_4"')
    );
    fs.appendFileSync(webDotEnvPath, "\nADDED_DOT_ENV=1\n");

    project.reload();

    expect(project.test("web", "ENV_4")).toBe(true);
    expect(project.test("web", "ENV_2")).toBe(false);
    expect(project.test("web", "ADDED_DOT_ENV")).toBe(true);
    expect(project.key().workspaceTasks.web.build.env).toContain("ENV_4");
    expect(project.key().workspaceTasks.web.build.env).not.toContain("ENV_2");
    expect(
      project.key().workspaceTasks.web.build.dotEnv?.hashes[".env"]
    ).not.toBe(initialDotEnvHash);
  });

  it("handles invalid turbo.json without throwing and recovers on next valid reload", () => {
    // Isolate outside the enclosing checkout so root discovery cannot walk up to the repo's turbo.json.
    const cwd = fs.mkdtempSync(
      path.join(os.tmpdir(), "eslint-plugin-turbo-invalid-root-")
    );
    try {
      fs.cpSync(
        path.join(__dirname, "../../../../__fixtures__", FIXTURE),
        cwd,
        { recursive: true }
      );
      const rootConfigPath = path.join(cwd, "turbo.json");
      const original = fs.readFileSync(rootConfigPath, "utf8");
      const project = new Project(cwd);

      expect(project.test("web", "CI")).toBe(true);
      expect(project.test("web", "ENV_2")).toBe(true);

      fs.writeFileSync(rootConfigPath, "invalid json");
      expect(() => {
        project.reload();
      }).not.toThrow();

      expect(project.test("web", "CI")).toBe(false);
      expect(project.test("web", "ENV_2")).toBe(true);

      fs.writeFileSync(rootConfigPath, original);
      project.reload();
      expect(project.test("web", "CI")).toBe(true);
      expect(project.test("web", "ENV_2")).toBe(true);
    } finally {
      fs.rmSync(cwd, { recursive: true, force: true });
    }
  });

  it("keeps key() and test() stable across repeated reloads without file changes", () => {
    const { root: cwd } = useFixture({ fixture: FIXTURE });
    const project = new Project(cwd);
    const initialKey = structuredClone(project.key());

    project.reload();
    project.reload();

    expect(project.key()).toEqual(initialKey);
    expect(project.test("web", "ENV_2")).toBe(true);
    expect(project.test("web", "ENV_3")).toBe(false);
  });
});
